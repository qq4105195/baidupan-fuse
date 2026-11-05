//! 系统托盘(M6):OneDrive 式日常入口——右下角图标,右键菜单开/关同步、
//! 开机自启、设置、进度、退出,日常使用不用开终端。
//!
//! M9 起是**双盘同挂**:托盘不再绑单个网盘,而是给每个网盘(PanKind::all())
//! 开一个 SyncSlot——**已登录的网盘自动开始同步**,登录完一个盘(设置窗口里
//! 完成授权)下一个轮询周期它自己就挂上了,这就是"开启之后自己同时挂载"。
//!
//! 形态是**子进程模型**:托盘进程管理隐藏的 `bdfs --backend <盘> sync` 子进程
//! ——同步崩溃不连坐托盘;托盘被杀,子进程孤儿但继续工作(互斥+停止事件仍在),
//! 下次 `bdfs tray` 用 OpenMutexW 探到"外部同步"就接管显示。
//!
//! 每个槽的状态机:
//! - Stopped --(已登录且未 park)--> Ours(自动拉起;设置窗口登录新盘也走这)
//! - Ours 退出:活了 ≥60s 按"自然退出"回到 Stopped(轮询会再拉,守护语义);
//!   秒退(<60s)判为起不来,**park 住不再自动拉**,菜单手动启动才解除——
//!   防止凭据坏了的盘无限崩溃循环
//! - 用户点「停止」→ park,不再自动拉;点「启动」解除 park
//! - 任何时刻外部进程占着该盘互斥 → 显示为 External(能停,不管退出)
//!
//! 两条硬规则:
//! - **FreeConsole 之后本进程零 println**(写已脱离的控制台句柄会 panic),
//!   失败要么吞掉要么追加写 tray.log
//! - 托盘/菜单/消息泵全在主线程(tray-icon 的对象全 !Send;它的隐藏窗口
//!   靠本线程的 PeekMessageW 泵驱动,不泵图标就死)

use super::{sync_running, wstr};
use crate::pan::{self, PanKind};
use crate::settings::Config;
use anyhow::anyhow;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// 托盘自己的单实例互斥(与 sync 的分开:允许"托盘在跑 + 别处又起 sync")
const TRAY_MUTEX: &str = r"Local\bdfs-tray-single";
// 菜单项 id(muda 的 MenuId 直接与 &str 比较)
const ID_OPEN_BAIDU: &str = "open-baidu";
const ID_OPEN_WOPAN: &str = "open-wopan";
const ID_TOGGLE_BAIDU: &str = "toggle-baidu";
const ID_TOGGLE_WOPAN: &str = "toggle-wopan";
const ID_AUTOSTART: &str = "autostart";
const ID_MANAGER: &str = "manager";
const ID_PROGRESS: &str = "progress";
const ID_QUIT: &str = "quit";
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;
/// 状态轮询间隔:子进程退出/外部同步出现/新登录的盘,2s 内反映出来
const POLL: Duration = Duration::from_secs(2);
/// 子进程活满这个时长才算"起得来",短于此退出视为秒退(park,防崩溃循环)
const MIN_UPTIME: Duration = Duration::from_secs(60);

/// 单个同步子进程的状态
enum SyncState {
    Stopped,
    /// 我们拉起的隐藏子进程(生命周期归我们管)
    Ours(Child),
    /// 别处起的同步(控制台/上次托盘残留的孤儿):能停,管不到退出
    External,
}

/// 管理中心发来的启停意图(命名事件,watcher 线程转成消息进主循环)。
/// 暂停必须走托盘:park 住自动拉起是托盘的状态;管理中心直接发停止事件的话,
/// 下个轮询周期托盘会把同步又拉起来,变成"暂停无效"。
/// Restart 是「刷新远端」:重启同步进程,启动对账会补全根目录占位符
enum SyncCmd {
    Start(PanKind),
    Park(PanKind),
    Restart(PanKind),
}

/// 一个网盘一个槽:托盘对每个网盘独立开/停/显示
struct SyncSlot {
    kind: PanKind,
    state: SyncState,
    /// 用户手动停过(或秒退保护)后不再自动拉起;菜单「启动」解除
    parked: bool,
    /// 上次拉起时刻(秒退判定用)
    started_at: Instant,
    /// 同步根(打开文件夹用;设置变更重启时刷新)
    sync_root: PathBuf,
}

impl SyncSlot {
    fn running(&self) -> bool {
        !matches!(self.state, SyncState::Stopped)
    }
}

/// 托盘入口:单实例 → 建 UI(还在控制台上,报错可见)→ 脱离控制台 →
/// 把已登录的网盘全部自动挂上 → 消息循环。次序承重,别调换。
///
/// `quiet = false`(手点/双击桌面图标):给每个**已登录**的网盘开一个资源
/// 管理器窗口——OneDrive 式语义,双击桌面图标永远"打开网盘"。
/// `quiet = true`(登录自启):只起托盘,别每次登录都弹文件夹。
pub(crate) fn run(quiet: bool) -> anyhow::Result<()> {
    let first = claim_tray_instance()?;
    let cfg = Config::load();
    let slots: Vec<SyncSlot> = PanKind::all()
        .into_iter()
        .map(|k| {
            let st = cfg.settings_for(k);
            SyncSlot {
                kind: k,
                state: SyncState::Stopped,
                parked: false,
                started_at: Instant::now(),
                sync_root: super::resolve_sync_root(&st.sync_root),
            }
        })
        .collect();
    if !quiet {
        // 只开已登录的盘(没凭据的盘同步根都还没注册,开出来是空目录没意义)
        for s in &slots {
            if crate::menu::creds_saved(s.kind) {
                // explorer 即使成功也常返回 1,忽略状态
                let _ = Command::new("explorer").arg(&s.sync_root).spawn();
            }
        }
    }
    if !first {
        // 已有托盘:开完文件夹就退(这就是"双击打不开"的正解——不是失败)
        return Ok(());
    }
    let ui = TrayUi::build()?;
    println!("bdfs 托盘已启动,右键图标操作,退出用托盘菜单。");
    println!("已登录的网盘会自动开始同步;日志:%APPDATA%\\baidupan-fuse\\sync-<网盘>.log");
    use std::io::Write;
    let _ = std::io::stdout().flush();
    // 从这行起本进程不能再 println(见模块注释)
    unsafe { windows_sys::Win32::System::Console::FreeConsole() };

    let mut app = TrayApp {
        slots,
        ui,
        settings_fp: settings_fingerprint(),
        cmd_rx: spawn_cmd_watchers(),
    };
    app.adopt_or_start_all();
    app.paint_status();
    app.message_loop();
    app.stop_all_ours();
    Ok(())
}

// ---------- 托盘应用 ----------

struct TrayApp {
    /// 每个网盘一个槽(双盘同挂)
    slots: Vec<SyncSlot>,
    ui: TrayUi,
    /// 子进程拉起时的 settings.json 指纹(轮询对比发现变更就全部重启)
    settings_fp: u64,
    /// 管理中心的启停请求(watcher 线程 → 主循环)
    cmd_rx: std::sync::mpsc::Receiver<SyncCmd>,
}

impl TrayApp {
    /// 主线程单循环:Win32 消息泵 + 菜单事件 + 状态轮询,150ms 一拍
    fn message_loop(&mut self) {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            DispatchMessageW, PeekMessageW, TranslateMessage, MSG, PM_REMOVE, WM_QUIT,
        };
        let mut msg: MSG = unsafe { std::mem::zeroed() };
        let mut last_poll = Instant::now();
        'outer: loop {
            unsafe {
                while PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                    if msg.message == WM_QUIT {
                        break 'outer;
                    }
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
            while let Ok(ev) = tray_icon::menu::MenuEvent::receiver().try_recv() {
                if let Some(kind) = kind_of(&ev.id.0) {
                    if ev.id.0.starts_with("open-") {
                        self.open_folder(kind);
                    } else {
                        self.toggle(kind);
                    }
                    self.paint_status();
                } else if ev.id == ID_AUTOSTART {
                    // CheckMenuItem 点击时平台已把勾翻好:is_checked() 是新值,
                    // 照它写注册表,再以注册表为准回填(写失败勾会弹回去)
                    let on = self.ui.autostart.is_checked();
                    let r = if on {
                        crate::menu::autostart_enable().map(|_| ())
                    } else {
                        crate::menu::autostart_disable()
                    };
                    if let Err(e) = r {
                        tray_log(&format!("写开机自启注册表失败:{e:#}"));
                    }
                    let _ = self
                        .ui
                        .autostart
                        .set_checked(crate::menu::autostart_exists());
                } else if ev.id == ID_MANAGER {
                    // 管理中心是 WebView2 窗口,纯 GUI 不带控制台
                    spawn_sub("manager", false);
                } else if ev.id == ID_PROGRESS {
                    spawn_sub("progress", true);
                } else if ev.id == ID_QUIT {
                    self.stop_all_ours();
                    // 管理窗口关窗只是隐藏,退出得点名叫它
                    crate::win::manager::request_quit();
                    break 'outer;
                }
            }
            // 左键单击/双击托盘图标 = 打开管理中心(OneDrive 语义;菜单仍只认右键)
            while let Ok(ev) = tray_icon::TrayIconEvent::receiver().try_recv() {
                let open = match &ev {
                    tray_icon::TrayIconEvent::Click {
                        button: tray_icon::MouseButton::Left,
                        button_state: tray_icon::MouseButtonState::Up,
                        ..
                    } => true,
                    tray_icon::TrayIconEvent::DoubleClick { .. } => true,
                    _ => false,
                };
                if open {
                    spawn_sub("manager", false);
                }
            }
            // 管理中心的启停请求:暂停 = stop + park(不再自动拉);启动 = 解除 park 并拉起
            while let Ok(cmd) = self.cmd_rx.try_recv() {
                match cmd {
                    SyncCmd::Park(k) => {
                        let i = self.slots.iter().position(|s| s.kind == k);
                        if let Some(i) = i {
                            if self.slots[i].running() {
                                super::stop(k);
                                self.wait_ours(i);
                            }
                            self.slots[i].parked = true;
                        }
                    }
                    SyncCmd::Start(k) => {
                        let i = self.slots.iter().position(|s| s.kind == k);
                        if let Some(i) = i {
                            self.slots[i].parked = false;
                            if matches!(self.slots[i].state, SyncState::Stopped) {
                                self.start_slot(i);
                            }
                        }
                    }
                    SyncCmd::Restart(k) => {
                        let i = self.slots.iter().position(|s| s.kind == k);
                        if let Some(i) = i {
                            if self.slots[i].running() {
                                super::stop(k);
                                self.wait_ours(i);
                            }
                            self.slots[i].parked = false;
                            if matches!(self.slots[i].state, SyncState::Stopped) {
                                self.start_slot(i);
                            }
                        }
                    }
                }
                self.paint_status();
            }
            if last_poll.elapsed() >= POLL {
                self.refresh_all();
                // 守护语义:停着的盘只要"已登录且没 park"就(重新)拉起——
                // 覆盖两件事:设置窗口刚登录的新盘;活满 MIN_UPTIME 后退出的老进程
                self.start_eligible();
                // 设置文件变了 → 优雅重启子进程吃新配置(设置窗口保存后自动生效;
                // 只管自己拉起的,外部同步让主人自己重启)
                if self.settings_fp != settings_fingerprint() {
                    tray_log("settings.json 变更,重启同步子进程");
                    self.restart_all_for_settings();
                }
                last_poll = Instant::now();
            }
            std::thread::sleep(Duration::from_millis(150));
        }
    }

    /// 启动时的接管/拉起:外部已跑的显示 External,其余已登录的拉自己的
    fn adopt_or_start_all(&mut self) {
        for i in 0..self.slots.len() {
            if sync_running(self.slots[i].kind) {
                self.slots[i].state = SyncState::External;
            }
        }
        self.start_eligible();
    }

    /// 把所有"已登录且未 park 且停着"的盘拉起来(自动同挂的核心)
    fn start_eligible(&mut self) {
        for i in 0..self.slots.len() {
            let eligible = !self.slots[i].parked
                && matches!(self.slots[i].state, SyncState::Stopped)
                && crate::menu::creds_saved(self.slots[i].kind);
            if eligible {
                self.start_slot(i);
            }
        }
    }

    /// 拉一个槽的同步子进程(隐藏窗口,stdout/stderr 进 sync-<网盘>.log)
    fn start_slot(&mut self, i: usize) {
        if !matches!(self.slots[i].state, SyncState::Stopped) {
            return;
        }
        match spawn_sync(self.slots[i].kind) {
            Ok(c) => {
                let s = &mut self.slots[i];
                s.state = SyncState::Ours(c);
                s.started_at = Instant::now();
                s.parked = false;
            }
            Err(e) => tray_log(&format!("起同步子进程失败:{e}")),
        }
    }

    /// 每槽状态机:子进程退出/外部同步出现或消失。秒退(<MIN_UPTIME)park 住
    fn refresh_all(&mut self) {
        for i in 0..self.slots.len() {
            // 先算迁移再赋值(避免持有 state 可变借用的同时改 state)
            let (to_stopped, died_fast) = match &mut self.slots[i].state {
                SyncState::Ours(c) => {
                    let exited = c.try_wait().ok().flatten().is_some();
                    (exited, exited && self.slots[i].started_at.elapsed() < MIN_UPTIME)
                }
                SyncState::External => (!sync_running(self.slots[i].kind), false),
                SyncState::Stopped => (false, false),
            };
            if to_stopped {
                if died_fast {
                    self.slots[i].parked = true;
                    tray_log(&format!(
                        "{}同步子进程启动后很快退出,暂停自动拉起(菜单可手动启动,通常要重新登录)",
                        self.slots[i].kind.label()
                    ));
                }
                self.slots[i].state = SyncState::Stopped;
            } else if matches!(self.slots[i].state, SyncState::Stopped)
                && sync_running(self.slots[i].kind)
            {
                self.slots[i].state = SyncState::External;
            }
        }
    }

    /// 菜单"停止/启动"二合一:运行中就停(park),停着就拉(解除 park)
    fn toggle(&mut self, kind: PanKind) {
        let Some(i) = self.slots.iter().position(|s| s.kind == kind) else {
            return;
        };
        if self.slots[i].running() {
            super::stop(kind);
            self.wait_ours(i);
            self.slots[i].parked = true; // 用户点的停止:别下个轮询又自己拉起来
        } else {
            self.start_slot(i); // start_slot 里清 parked
        }
    }

    /// 设置变更:优雅重启所有自己拉起的子进程 + 刷新全部同步根,再按规则拉起
    fn restart_all_for_settings(&mut self) {
        for i in 0..self.slots.len() {
            if matches!(self.slots[i].state, SyncState::Ours(_)) {
                super::stop(self.slots[i].kind);
                self.wait_ours(i);
            }
        }
        let cfg = Config::load();
        for s in &mut self.slots {
            s.sync_root = super::resolve_sync_root(&cfg.settings_for(s.kind).sync_root);
        }
        self.start_eligible(); // 手动停过的(parked)保持停
        self.settings_fp = settings_fingerprint();
        self.paint_status();
    }

    /// 退出路径:只停自己拉起的子进程(外部起的 sync 不归托盘管)
    fn stop_all_ours(&mut self) {
        for i in 0..self.slots.len() {
            if matches!(self.slots[i].state, SyncState::Ours(_)) {
                super::stop(self.slots[i].kind);
                self.wait_ours(i);
            }
        }
    }

    /// 等第 i 个槽的子进程退(200ms 步进 ≤5s,超时 kill+wait——Child drop
    /// 既不杀也不收尸,必须显式 reap 防僵尸)
    fn wait_ours(&mut self, i: usize) {
        let SyncState::Ours(mut c) =
            std::mem::replace(&mut self.slots[i].state, SyncState::Stopped)
        else {
            return;
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match c.try_wait() {
                Ok(Some(_)) | Err(_) => break,
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(200))
                }
                Ok(None) => {
                    let _ = c.kill();
                    let _ = c.wait();
                    break;
                }
            }
        }
    }

    /// 把状态刷到各盘菜单项文案 + 托盘 tooltip
    fn paint_status(&self) {
        for s in &self.slots {
            let text = if s.running() {
                format!("{}同步:运行中(点击停止)", s.kind.label())
            } else {
                format!("{}同步:已停止(点击启动)", s.kind.label())
            };
            let _ = self.ui.set_toggle(s.kind, &text);
        }
        let tip = format!(
            "bdfs:{}",
            self.slots
                .iter()
                .map(|s| format!(
                    "{} {}",
                    s.kind.label(),
                    if s.running() { "运行中" } else { "已停止" }
                ))
                .collect::<Vec<_>>()
                .join(" · ")
        );
        let _ = self.ui.tray.set_tooltip(Some(&tip));
    }

    fn open_folder(&self, kind: PanKind) {
        let Some(s) = self.slots.iter().find(|s| s.kind == kind) else {
            return;
        };
        // explorer 即使成功也常返回 1,忽略状态
        let _ = Command::new("explorer").arg(&s.sync_root).spawn();
    }
}

/// 菜单项 id → 网盘(open-* / toggle-* 两组)
fn kind_of(id: &str) -> Option<PanKind> {
    match id {
        ID_OPEN_BAIDU | ID_TOGGLE_BAIDU => Some(PanKind::Baidu),
        ID_OPEN_WOPAN | ID_TOGGLE_WOPAN => Some(PanKind::Wopan),
        _ => None,
    }
}

// ---------- 托盘 UI ----------

/// 托盘图标 + 需要动态更新的菜单项句柄(其余项建完由 Menu 保活)
struct TrayUi {
    tray: tray_icon::TrayIcon,
    /// 各盘开关项(文案随状态变)
    toggle_baidu: tray_icon::menu::MenuItem,
    toggle_wopan: tray_icon::menu::MenuItem,
    /// 自启勾选项
    autostart: tray_icon::menu::CheckMenuItem,
}

impl TrayUi {
    fn set_toggle(&self, kind: PanKind, text: &str) {
        match kind {
            PanKind::Baidu => self.toggle_baidu.set_text(text),
            PanKind::Wopan => self.toggle_wopan.set_text(text),
        }
    }

    fn build() -> anyhow::Result<Self> {
        use tray_icon::menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem};
        let open_baidu = MenuItem::with_id(ID_OPEN_BAIDU, "打开「百度网盘」文件夹", true, None);
        let open_wopan = MenuItem::with_id(ID_OPEN_WOPAN, "打开「联通云盘」文件夹", true, None);
        let toggle_baidu = MenuItem::with_id(
            ID_TOGGLE_BAIDU,
            "百度网盘同步:已停止(点击启动)",
            true,
            None,
        );
        let toggle_wopan = MenuItem::with_id(
            ID_TOGGLE_WOPAN,
            "联通云盘同步:已停止(点击启动)",
            true,
            None,
        );
        let autostart = CheckMenuItem::with_id(
            ID_AUTOSTART,
            "开机自动同步(托盘)",
            true,
            crate::menu::autostart_exists(),
            None,
        );
        let manager = MenuItem::with_id(ID_MANAGER, "管理中心", true, None);
        let progress = MenuItem::with_id(ID_PROGRESS, "传输进度…", true, None);
        let quit = MenuItem::with_id(ID_QUIT, "退出", true, None);

        let menu = Menu::new();
        menu.append(&open_baidu)
            .and_then(|_| menu.append(&open_wopan))
            .and_then(|_| menu.append(&PredefinedMenuItem::separator()))
            .and_then(|_| menu.append(&toggle_baidu))
            .and_then(|_| menu.append(&toggle_wopan))
            .and_then(|_| menu.append(&PredefinedMenuItem::separator()))
            .and_then(|_| menu.append(&autostart))
            .and_then(|_| menu.append(&manager))
            .and_then(|_| menu.append(&progress))
            .and_then(|_| menu.append(&PredefinedMenuItem::separator()))
            .and_then(|_| menu.append(&quit))
            .map_err(|e| anyhow!("托盘菜单拼装失败:{e}"))?;

        let tray = tray_icon::TrayIconBuilder::new()
            .with_icon(build_icon())
            .with_tooltip("bdfs 同步")
            .with_menu(Box::new(menu))
            // 左键不弹菜单(默认会弹),只认右键
            .with_menu_on_left_click(false)
            .build()
            .map_err(|e| anyhow!("建托盘图标失败:{e}"))?;
        Ok(Self {
            tray,
            toggle_baidu,
            toggle_wopan,
            autostart,
        })
    }
}

/// 32×32 蓝云朵,纯代码画(零资源文件):三圆并集 + 底部拉平
fn build_icon() -> tray_icon::Icon {
    const W: i32 = 32;
    let mut buf = vec![0u8; (W * W * 4) as usize]; // 全 0 = 全透明
    let discs: [(f32, f32, f32); 3] =
        [(11.0, 20.0, 6.0), (17.0, 14.0, 6.5), (23.0, 20.0, 5.0)];
    for y in 0..W {
        for x in 0..W {
            let in_disc = discs.iter().any(|&(cx, cy, rad)| {
                let dx = x as f32 - cx;
                let dy = y as f32 - cy;
                dx * dx + dy * dy <= rad * rad
            });
            let in_base = (11..=24).contains(&x) && (19..=25).contains(&y);
            if in_disc || in_base {
                let i = ((y * W + x) * 4) as usize;
                buf[i] = 59; // #3B82F6,深浅任务栏上都读得清
                buf[i + 1] = 130;
                buf[i + 2] = 246;
                buf[i + 3] = 255;
            }
        }
    }
    tray_icon::Icon::from_rgba(buf, W as u32, W as u32).expect("32×32×4 构造即合法")
}

// ---------- 子进程与工具 ----------

/// 托盘进程是否在跑(管理中心据此决定启停走事件还是自己兜底)
pub(crate) fn tray_running() -> bool {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::OpenMutexW;
    const SYNCHRONIZE: u32 = 0x0010_0000;
    let m = unsafe { OpenMutexW(SYNCHRONIZE, 0, wstr(TRAY_MUTEX).as_ptr()) };
    if m.is_null() {
        return false;
    }
    unsafe { CloseHandle(m) };
    true
}

/// 管理中心启停请求的命名事件名(act = start / park)
fn sync_cmd_event(kind: PanKind, act: &str) -> String {
    format!(r"Local\bdfs-sync-{act}-{}", kind.id())
}

/// 请求托盘暂停某盘同步(stop + park,不再自动拉起);false = 托盘不在场
pub(crate) fn request_park(kind: PanKind) -> bool {
    set_named_event(&sync_cmd_event(kind, "park"))
}

/// 请求托盘启动某盘同步(解除 park 并拉起);false = 托盘不在场
pub(crate) fn request_start(kind: PanKind) -> bool {
    set_named_event(&sync_cmd_event(kind, "start"))
}

/// 请求托盘重启某盘同步(「刷新远端」用:重启触发启动对账补全根目录);false = 托盘不在场
pub(crate) fn request_restart(kind: PanKind) -> bool {
    set_named_event(&sync_cmd_event(kind, "restart"))
}

fn set_named_event(name: &str) -> bool {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{OpenEventW, SetEvent};
    const EVENT_MODIFY_STATE: u32 = 0x0002;
    let evt = unsafe { OpenEventW(EVENT_MODIFY_STATE, 0, wstr(name).as_ptr()) };
    if evt.is_null() {
        return false; // 事件不存在 = 托盘没在跑
    }
    let ok = unsafe { SetEvent(evt) } != 0;
    unsafe { CloseHandle(evt) };
    ok
}

/// 托盘侧 watcher:每个盘 × {start,park} 一条常驻线程,等命名事件 →
/// mpsc 送给主循环处理。事件由本托盘 CreateEventW 创建(先于管理中心
/// 发信号才有接收方;托盘没跑时管理中心走兜底路径)
fn spawn_cmd_watchers() -> std::sync::mpsc::Receiver<SyncCmd> {
    use windows_sys::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
    let (tx, rx) = std::sync::mpsc::channel::<SyncCmd>();
    for kind in PanKind::all() {
        for act in ["start", "park", "restart"] {
            let tx = tx.clone();
            let name = wstr(&sync_cmd_event(kind, act));
            std::thread::spawn(move || {
                // 自动复位事件;句柄随进程回收,不 CloseHandle
                let evt = unsafe { CreateEventW(std::ptr::null(), 0, 0, name.as_ptr()) };
                if evt.is_null() {
                    return;
                }
                let h = evt as usize;
                loop {
                    unsafe { WaitForSingleObject(h as *mut core::ffi::c_void, 0xFFFF_FFFF) };
                    let _ = tx.send(match act {
                        "start" => SyncCmd::Start(kind),
                        "park" => SyncCmd::Park(kind),
                        _ => SyncCmd::Restart(kind),
                    });
                }
            });
        }
    }
    rx
}

/// 起隐藏同步子进程:`--backend <网盘> sync`(子进程自己读设置,托盘改设置后
/// 重启即生效);stdout/stderr 截断写 sync-<网盘>.log(每次启动翻新)。
/// 与外部 sync 撞车 → 子进程撞单实例互斥退 1,refresh 自愈成 External
pub(crate) fn spawn_sync(kind: PanKind) -> std::io::Result<Child> {
    use std::os::windows::process::CommandExt;
    let dir = pan::config_dir();
    std::fs::create_dir_all(&dir)?;
    let log = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(dir.join(format!("sync-{}.log", kind.id())))?;
    Command::new(std::env::current_exe()?)
        .arg("--backend")
        .arg(kind.id())
        .arg("sync")
        .stdin(Stdio::null())
        .stdout(Stdio::from(log.try_clone()?))
        .stderr(Stdio::from(log))
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
}

/// 托盘拉子命令:设置是 GUI 窗口(不带控制台,免闪黑框);进度仍是控制台窗口。
/// 不带 --backend:设置窗口管所有盘,进度不指定盘时显示全部
fn spawn_sub(sub: &str, console: bool) {
    use std::os::windows::process::CommandExt;
    let flags = if console {
        CREATE_NEW_CONSOLE
    } else {
        CREATE_NO_WINDOW
    };
    let r = Command::new(std::env::current_exe().unwrap_or_default())
        .arg(sub)
        .creation_flags(flags)
        .spawn();
    if let Err(e) = r {
        tray_log(&format!("拉起 bdfs {sub} 失败:{e}"));
    }
}

/// settings.json 内容指纹:设置窗口保存后托盘发现变更,自动重启同步生效
fn settings_fingerprint() -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    std::fs::read(pan::config_dir().join("settings.json"))
        .unwrap_or_default()
        .hash(&mut h);
    h.finish()
}

/// 托盘没有 stdout(FreeConsole 后 println 会 panic),出错追加写这
fn tray_log(line: &str) {
    use std::io::Write;
    let dir = pan::config_dir();
    let _ = std::fs::create_dir_all(&dir);
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("tray.log"))
    {
        let _ = writeln!(f, "{line}");
    }
}

/// 托盘单实例(命名互斥)。false = 已经有一个在跑(不是错误,见 run);
/// 报错在 FreeConsole 前打,用户看得见
fn claim_tray_instance() -> anyhow::Result<bool> {
    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::System::Threading::CreateMutexW;
    let m = unsafe { CreateMutexW(std::ptr::null(), 0, wstr(TRAY_MUTEX).as_ptr()) };
    if !m.is_null() && unsafe { GetLastError() } == 183 {
        return Ok(false);
    }
    if m.is_null() {
        anyhow::bail!("建托盘互斥失败:{}", std::io::Error::last_os_error());
    }
    // 句柄故意不 CloseHandle(裸指针无 RAII,不关即持有),进程退出系统回收
    Ok(true)
}
