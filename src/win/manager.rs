//! 管理中心(v3 设计稿的真实实现):原生 Win32 窗口 + WebView2(wry)渲染
//! 内嵌 HTML,JS ↔ Rust 走 wry IPC(JSON 命令)。
//!
//! 与旧设置窗(config_gui)的关键差别:
//! - **慢操作全部在后台线程**:登录换 token / 短信 / 查容量(60s 超时的阻塞
//!   HTTP)不再冻住窗口 —— 应答经 OUTBOX 队列,由 WM_TIMER 在 UI 线程回灌
//!   `evaluate_script`,窗口永远可点
//! - 数据与托盘同源:互斥锁探测运行、progress-*.json、settings.json、日志 tail
//! - 「暂停/启动同步」不直接管进程,发命名事件给托盘执行(park 语义只有托盘
//!   持有);托盘不在场才兜底:启动 = 拉隐藏子进程,暂停 = 发停止事件
//!
//! 生命周期:托盘菜单「管理中心」/单击托盘图标拉起 `bdfs manager`
//! (CREATE_NO_WINDOW,纯 GUI);单实例互斥,第二次点把已有窗口提到前台。
//! 关窗 = 只关窗口(同步在托盘子进程里,不受影响)。

use super::{is_registered, resolve_sync_root, stop, sync_running};
use crate::menu;
use crate::pan::{self, PanKind};
use crate::progress::ProgressFile;
use crate::settings::Config;
use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::sync::{Mutex, OnceLock};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForSystem};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetClassNameW,
    GetClientRect, GetMessageW, LoadCursorW, LoadIconW, PostMessageW, PostQuitMessage,
    RegisterClassW, SetForegroundWindow, SetTimer, ShowWindow, SystemParametersInfoW,
    TranslateMessage, EnumWindows, IDC_ARROW, IDI_APPLICATION, KillTimer, MSG,
    SPI_GETWORKAREA, SW_HIDE, SW_SHOW, WM_APP, WM_CLOSE, WM_DESTROY, WM_DPICHANGED, WM_ENDSESSION,
    WM_SHOWWINDOW, WM_SIZE, WM_TIMER, WNDCLASSW, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
};

/// 管理窗口渲染的整套 UI(设计稿 v3 的工程化版本,JS 侧轮询 state)
const HTML: &str = include_str!("manager.html");

const CLASS: &str = "bdfs_manager_wnd";
const TITLE: &str = "bdfs 管理中心";
const MANAGER_MUTEX: &str = r"Local\bdfs-manager-single";
/// 托盘「退出」叫管理窗口退出的命名事件(管理进程创建并等待)
const QUIT_EVT: &str = r"Local\bdfs-manager-quit";
/// 退出消息(quite watcher → DestroyWindow);match 臂要常量模式,提出来
const WM_QUIT_MSG: u32 = WM_APP + 1;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
/// UI 窗口逻辑尺寸(客户区,96DPI 基准)
const WIN_W: i32 = 1120;
const WIN_H: i32 = 760;
/// WM_TIMER 周期:回灌 JS 应答
const TIMER_ID: usize = 1;
const TIMER_MS: u32 = 100;

/// JS 应答队列:工作线程 push,UI 线程 WM_TIMER drain 后 evaluate_script
static OUTBOX: OnceLock<Mutex<VecDeque<String>>> = OnceLock::new();
fn outbox() -> &'static Mutex<VecDeque<String>> {
    OUTBOX.get_or_init(|| Mutex::new(VecDeque::new()))
}

/// 窗口用户数据:WebView(只在 UI 线程碰,wry 的 WebView !Send)
struct State {
    webview: wry::WebView,
}

/// 裸 HWND 包一层,给 wry 提供 raw-window-handle
struct HwndWrap(isize);
impl raw_window_handle::HasWindowHandle for HwndWrap {
    fn window_handle(
        &self,
    ) -> std::result::Result<raw_window_handle::WindowHandle<'_>, raw_window_handle::HandleError>
    {
        use raw_window_handle::{RawWindowHandle, Win32WindowHandle};
        let raw = Win32WindowHandle::new(
            std::num::NonZeroIsize::new(self.0).expect("HWND 非 null"),
        );
        Ok(unsafe { raw_window_handle::WindowHandle::borrow_raw(RawWindowHandle::Win32(raw)) })
    }
}

/// 管理中心入口:单实例 → 建 Win32 窗口 → 内嵌 WebView2 → 消息循环
pub(crate) fn run() -> Result<()> {
    dpi_aware();
    if !claim_manager_instance() {
        // 已开着:显示 + 提到前台就走(可能正隐藏在托盘里,得先 Show)
        if let Some(hwnd) = find_existing() {
            unsafe {
                ShowWindow(hwnd, SW_SHOW);
                SetForegroundWindow(hwnd);
            }
        }
        return Ok(());
    }

    // 托盘不在场就顺手静默带起:打开程序 = 托盘(自动同步已登录盘)+ 管理窗口
    // 一起就位;托盘在跑(本窗口就是它拉的)就什么都不做
    if !crate::win::tray::tray_running() {
        use std::os::windows::process::CommandExt;
        let _ = std::process::Command::new(
            std::env::current_exe().unwrap_or_else(|_| "bdfs.exe".into()),
        )
        .args(["tray", "--quiet"])
        .creation_flags(CREATE_NO_WINDOW)
        .spawn();
    }

    unsafe {
        let hinst = GetModuleHandleW(std::ptr::null());
        let class = super::wstr(CLASS);
        let wc = WNDCLASSW {
            style: 0,
            lpfnWndProc: Some(wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinst,
            hIcon: LoadIconW(std::ptr::null_mut(), IDI_APPLICATION),
            hCursor: LoadCursorW(std::ptr::null_mut(), IDC_ARROW),
            hbrBackground: std::ptr::null_mut(), // WebView 全遮,不用刷背景
            lpszMenuName: std::ptr::null(),
            lpszClassName: class.as_ptr(),
        };
        if RegisterClassW(&wc) == 0 && windows_sys::Win32::Foundation::GetLastError() != 1410 {
            // 1410 = ERROR_CLASS_ALREADY_EXISTS(前次进程注册的类残留,可复用)
            bail!("注册窗口类失败:{}", std::io::Error::last_os_error());
        }

        let style = WS_OVERLAPPEDWINDOW | WS_VISIBLE;
        // 尺寸三步走:96DPI 基准 × 系统缩放 → 夹进工作区 → 居中。
        // (拿 CW_USEDEFAULT 的话高分屏上 1120 物理像素 = 很小的逻辑窗口)
        let dpi = GetDpiForSystem();
        let scale = dpi as f64 / 96.0;
        let mut cw = (WIN_W as f64 * scale).round() as i32;
        let mut ch = (WIN_H as f64 * scale).round() as i32;
        let mut wa = RECT { left: 0, top: 0, right: 0, bottom: 0 };
        SystemParametersInfoW(
            SPI_GETWORKAREA,
            0,
            &mut wa as *mut RECT as *mut core::ffi::c_void,
            0,
        );
        let aw = (wa.right - wa.left).max(400);
        let ah = (wa.bottom - wa.top).max(300);
        cw = cw.min(aw - 24);
        ch = ch.min(ah - 24);
        let mut rc = RECT { left: 0, top: 0, right: cw, bottom: ch };
        AdjustWindowRectExForDpi(&mut rc, style, 0, 0, dpi);
        let ow = rc.right - rc.left;
        let oh = rc.bottom - rc.top;
        let hwnd = CreateWindowExW(
            0,
            class.as_ptr(),
            super::wstr(TITLE).as_ptr(),
            style,
            wa.left + (aw - ow) / 2,
            wa.top + (ah - oh) / 2,
            ow,
            oh,
            std::ptr::null_mut(),
            0 as windows_sys::Win32::UI::WindowsAndMessaging::HMENU,
            hinst,
            std::ptr::null(),
        );
        if hwnd.is_null() {
            bail!("创建窗口失败:{}", std::io::Error::last_os_error());
        }
        // 托盘是 CREATE_NO_WINDOW 拉的,得自己抢前台才看得见(连打两次防 STARTUPINFO 顶掉)
        ShowWindow(hwnd, 1 /* SW_SHOW */);
        ShowWindow(hwnd, 1);
        SetForegroundWindow(hwnd);

        let webview = wry::WebViewBuilder::new()
            .with_html(HTML)
            .with_ipc_handler(handle_ipc)
            .build_as_child(&HwndWrap(hwnd as isize))
            .map_err(|e| anyhow!("创建 WebView2 失败:{e}。未装运行时的话,装 Microsoft Edge WebView2 Runtime 后重试"))?;
        let state = Box::new(State { webview });
        windows_sys::Win32::UI::WindowsAndMessaging::SetWindowLongPtrW(
            hwnd,
            windows_sys::Win32::UI::WindowsAndMessaging::GWLP_USERDATA,
            Box::into_raw(state) as isize,
        );
        resize_webview(hwnd);
        SetTimer(hwnd, TIMER_ID, TIMER_MS, None);
        // 托盘「退出」叫我退出的通道(关窗只是隐藏,进程常驻等唤醒)
        spawn_quit_watcher(hwnd);

        // WebView2 的输入走自己的子窗口;本进程的消息泵照常跑
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    Ok(())
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        // 关窗 = 隐藏到托盘(不是退出):恢复走托盘单击/再开 exe,瞬时;
        // 退出只走托盘菜单(命名事件 → WM_APP+1)或注销
        WM_CLOSE => {
            ShowWindow(hwnd, SW_HIDE);
            0
        }
        // 退出消息(quit watcher / 托盘退出):真正销毁
        WM_QUIT_MSG => {
            DestroyWindow(hwnd);
            0
        }
        // 注销/关机:别僵着
        WM_ENDSESSION if wp != 0 => {
            DestroyWindow(hwnd);
            0
        }
        WM_SIZE => {
            resize_webview(hwnd);
            0
        }
        WM_SHOWWINDOW if wp != 0 => {
            // 从隐藏恢复:Chromium 会把隐藏页的定时器节流到 ~1 次/分钟,
            // 显式叫醒 JS 立刻拉一次状态,别让页面显示旧数据
            if let Some(st) = state_of(hwnd) {
                let _ = st.webview.evaluate_script("window.__wake&&window.__wake()");
            }
            DefWindowProcW(hwnd, msg, wp, lp)
        }
        WM_TIMER if wp == TIMER_ID => {
            drain_outbox(hwnd);
            0
        }
        WM_DPICHANGED => {
            // 每 DPI 变更后 webview 边界重算一次(窗口尺寸由 DefWindowProc 处理)
            resize_webview(hwnd);
            DefWindowProcW(hwnd, msg, wp, lp)
        }
        WM_DESTROY => {
            KillTimer(hwnd, TIMER_ID);
            let p = windows_sys::Win32::UI::WindowsAndMessaging::SetWindowLongPtrW(
                hwnd,
                windows_sys::Win32::UI::WindowsAndMessaging::GWLP_USERDATA,
                0,
            ) as *mut State;
            if !p.is_null() {
                drop(Box::from_raw(p));
            }
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

/// 等托盘的退出事件(Local\bdfs-manager-quit),收到后投 WM_APP+1 销毁窗口。
/// 事件由本进程创建(创建方在才有接收方);托盘不在场时永远等不到,无害
unsafe fn spawn_quit_watcher(hwnd: HWND) {
    use windows_sys::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
    let evt = CreateEventW(std::ptr::null(), 0, 0, super::wstr(QUIT_EVT).as_ptr());
    if evt.is_null() {
        return;
    }
    let h = (evt as usize, hwnd as usize);
    std::thread::spawn(move || loop {
        // INFINITE;进程退出时线程随进程销毁
        WaitForSingleObject(h.0 as *mut core::ffi::c_void, 0xFFFF_FFFF);
        let _ = PostMessageW(h.1 as HWND, WM_QUIT_MSG, 0, 0);
    });
}

unsafe fn state_of(hwnd: HWND) -> Option<&'static mut State> {
    let p = windows_sys::Win32::UI::WindowsAndMessaging::GetWindowLongPtrW(
        hwnd,
        windows_sys::Win32::UI::WindowsAndMessaging::GWLP_USERDATA,
    ) as *mut State;
    (!p.is_null()).then(|| &mut *p)
}

/// WebView 铺满客户区(物理像素;set_bounds 收的就是物理值)
unsafe fn resize_webview(hwnd: HWND) {
    let Some(st) = state_of(hwnd) else { return };
    let mut rc = RECT { left: 0, top: 0, right: 0, bottom: 0 };
    if GetClientRect(hwnd, &mut rc) == 0 {
        return;
    }
    let (w, h) = (rc.right - rc.left, rc.bottom - rc.top);
    if w <= 0 || h <= 0 {
        return; // 最小化
    }
    let _ = st.webview.set_bounds(wry::Rect {
        position: wry::dpi::Position::from(wry::dpi::PhysicalPosition::new(0, 0)),
        size: wry::dpi::Size::from(wry::dpi::PhysicalSize::new(w as u32, h as u32)),
    });
}

/// 把工作线程攒下的 JS 应答灌回页面
unsafe fn drain_outbox(hwnd: HWND) {
    let Some(st) = state_of(hwnd) else { return };
    let mut q = outbox().lock().expect("OUTBOX 中毒");
    while let Some(js) = q.pop_front() {
        if let Err(e) = st.webview.evaluate_script(&js) {
            // 页面关到一半/导航中偶发;真有 bug 时开着 RUST_LOG=debug 能看到
            tracing::debug!("evaluate_script 失败 {e}: {js}");
        }
    }
}

// ---------- IPC 分发 ----------

/// JS 请求体:{id, cmd, data};应答走 OUTBOX:`window.__bridge({id,ok,...})`
fn handle_ipc(request: wry::http::Request<String>) {
    let body = request.body().clone();
    let Ok(v) = serde_json::from_str::<Value>(&body) else {
        return;
    };
    let id = v["id"].as_u64().unwrap_or(0);
    let cmd = v["cmd"].as_str().unwrap_or("").to_string();
    let data = v["data"].clone();
    match cmd.as_str() {
        // ---- 即时应答(本地文件/注册表,毫秒级) ----
        "state" => ok(id, build_state()),
        "logs" => ok(id, build_logs()),
        "save" => ok_or(id, cmd_save(&data)),
        "baidu_auth_url" => ok_or(id, cmd_baidu_auth_url(&data)),
        "toggle" => ok_or(id, cmd_toggle(&data)),
        "refresh_remote" => spawn(id, move || {
            let kind = parse_kind(&data)?;
            if !sync_running(kind) {
                bail!("同步未在运行,先启动同步");
            }
            // 重启同步进程:启动对账(reconcile_root)会补全根目录缺失的占位符。
            // 深层目录的对账(已填充目录里的新增)在路线图第 6 条
            if crate::win::tray::tray_running() {
                crate::win::tray::request_restart(kind);
            } else {
                stop(kind);
                std::thread::sleep(std::time::Duration::from_millis(400));
                crate::win::tray::spawn_sync(kind)
                    .map_err(|e| anyhow!("重启同步进程失败:{e}"))?;
            }
            Ok(json!("已重启同步并补全根目录;几秒后重新打开文件夹即可"))
        }),
        "open" => ok_or(id, cmd_open(&data)),
        "autostart" => ok_or(id, cmd_autostart(&data)),
        "clear_progress" => ok_or(id, cmd_clear_progress()),
        "unregister" => ok_or(id, cmd_unregister(&data)),
        "logout" => ok_or(id, cmd_logout(&data)),
        "set_theme" => ok_or(id, cmd_set_theme(&data)),
        // ---- 慢操作(阻塞 HTTP,最长 60s):全部丢后台线程 ----
        "baidu_done" => spawn(id, move || {
            let cfg = pan::baidu::AppConfig::load().context("没有已保存的应用凭据")?;
            pan::baidu::authcode_exchange(&cfg.app_key, &cfg.app_secret, str_of(&data, "code"))
                .map(|_| json!("百度授权成功"))
        }),
        "wopan_sms" => spawn(id, move || {
            pan::wopan::send_sms_code(str_of(&data, "phone")).map(|_| json!("验证码已发送"))
        }),
        "wopan_done" => spawn(id, move || {
            pan::wopan::sms_login(str_of(&data, "phone"), str_of(&data, "code"))
                .map(|_| json!("联通云盘登录成功"))
        }),
        "account" => spawn(id, move || fetch_quota(parse_kind(&data)?)),
        "refresh_quota" => spawn(id, move || fetch_quota(parse_kind(&data)?)),
        "ls" => spawn(id, move || {
            let kind = parse_kind(&data)?;
            let mut c = pan::client_for(kind).context("凭据不可用,请先登录")?;
            let path = data["path"].as_str().unwrap_or("/").to_string();
            let list = c.list_dir(&path).context("列目录失败")?;
            Ok(json!(list
                .into_iter()
                .map(|f| json!({"name": f.name, "is_dir": f.is_dir, "size": f.size}))
                .collect::<Vec<_>>()))
        }),
        _ => err(id, &format!("未知命令 {cmd:?}")),
    }
}

fn spawn(id: u64, f: impl FnOnce() -> Result<Value> + Send + 'static) {
    std::thread::spawn(move || match f() {
        Ok(v) => ok(id, v),
        Err(e) => err(id, &format!("{e:#}")),
    });
}

fn ok(id: u64, result: Value) {
    let js = serde_json::to_string(&json!({"id": id, "ok": true, "result": result}))
        .unwrap_or_else(|_| "{}".into());
    outbox()
        .lock()
        .expect("OUTBOX 中毒")
        .push_back(format!("window.__bridge&&window.__bridge({js})"));
}

fn ok_or(id: u64, r: Result<Value>) {
    match r {
        Ok(v) => ok(id, v),
        Err(e) => err(id, &format!("{e:#}")),
    }
}

fn err(id: u64, msg: &str) {
    let js = serde_json::to_string(&json!({"id": id, "ok": false, "error": msg}))
        .unwrap_or_else(|_| "{}".into());
    outbox()
        .lock()
        .expect("OUTBOX 中毒")
        .push_back(format!("window.__bridge&&window.__bridge({js})"));
}

fn str_of<'a>(v: &'a Value, key: &str) -> &'a str {
    v[key].as_str().unwrap_or("").trim()
}

fn parse_kind(v: &Value) -> Result<PanKind> {
    PanKind::parse(str_of(v, "kind")).ok_or_else(|| anyhow!("不认识的网盘标识"))
}

// ---------- 命令实现 ----------

/// 全量状态:JS 每 2s 拉一次,驱动总览/传输/详情的活性区域
fn build_state() -> Value {
    let cfg = Config::load();
    let now = crate::progress::now_ms();
    let drives: Vec<Value> = PanKind::all()
        .into_iter()
        .map(|k| {
            let st = cfg.settings_for(k);
            let sync_root = resolve_sync_root(&st.sync_root).to_string_lossy().into_owned();
            let progress = read_progress(k);
            // 需关注信号:最近一条完成记录是失败,且进度文件 30 分钟内还在更新
            let attention = progress.as_ref().and_then(|p| {
                let fresh = now.saturating_sub(p.updated_ms) < 1800_000;
                let failed = p.recent.first().map(|d| !d.ok).unwrap_or(false);
                (fresh && failed).then(|| {
                    let d = &p.recent[0];
                    format!(
                        "最近一次{}失败:{} —— 已进入自动退避重试(30s → 1h),网络恢复会自动继续",
                        d.kind, d.path
                    )
                })
            });
            json!({
                "id": k.id(), "name": k.label(),
                "short": if k == PanKind::Baidu { "度" } else { "联" },
                "color": if k == PanKind::Baidu { "#2b6ad1" } else { "#d6403f" },
                "creds": menu::creds_saved(k),
                "running": sync_running(k),
                "registered": is_registered(&st.sync_root),
                "attention": attention,
                "settings": {
                    "sync_root": sync_root, "root": st.root,
                    "dir_ttl": st.dir_ttl, "dlink_ttl": st.dlink_ttl,
                },
                "progress": progress,
                "quota": load_quota_cache(k),
            })
        })
        .collect();
    json!({
        "version": env!("CARGO_PKG_VERSION"),
        "config_dir": pan::config_dir().to_string_lossy(),
        "tray_running": crate::win::tray::tray_running(),
        "autostart": menu::autostart_exists(),
        "theme": cfg.theme,
        "first_run": PanKind::all().into_iter().all(|k| !menu::creds_saved(k)),
        "drives": drives,
    })
}

/// 各网盘进度文件(写方原子写,读到半截 JSON 就当没有)
fn read_progress(kind: PanKind) -> Option<ProgressFile> {
    let raw = std::fs::read_to_string(pan::progress_file(kind)).ok()?;
    serde_json::from_str(&raw).ok()
}

// ---------- 账号/容量缓存(管理中心自动展示) ----------
// 磁盘缓存 + 30 分钟 TTL:管理中心打开/轮询时自动展示,过期才打 API。
// 不能每次开窗口都实时查——百度未过审应用全接口 10 次/小时,配额要省着用

fn quota_cache_path(kind: PanKind) -> std::path::PathBuf {
    pan::config_dir().join(format!("quota-{}.json", kind.id()))
}

fn load_quota_cache(kind: PanKind) -> Option<Value> {
    let raw = std::fs::read_to_string(quota_cache_path(kind)).ok()?;
    serde_json::from_str(&raw).ok()
}

fn save_quota_cache(kind: PanKind, v: &Value) {
    let _ = std::fs::write(quota_cache_path(kind), serde_json::to_string(v).unwrap_or_default());
}

/// 查账号 + 容量并落缓存(慢 HTTP,只能从后台线程调)
fn fetch_quota(kind: PanKind) -> Result<Value> {
    let mut c = pan::client_for(kind).context("凭据不可用,请先登录")?;
    let account = c.account().context("账号查询失败(token 可能已失效,请重新授权)")?;
    let (total, used) = c.quota().map_err(|e| anyhow!("容量查询失败:{e:#}"))?;
    let v = json!({"account": account, "total_gb": total as f64 / 1e9,
                   "used_gb": used as f64 / 1e9, "cached_at": crate::progress::now_ms()});
    save_quota_cache(kind, &v);
    Ok(v)
}

/// 日志尾部:sync-<盘>.log + tray.log 各取最后 ~400 行
fn build_logs() -> Value {
    let dir = pan::config_dir();
    let sources = [
        (PanKind::Baidu, "baidu", "百度网盘"),
        (PanKind::Wopan, "wopan", "联通云盘"),
    ]
    .iter()
    .map(|&(_kind, id, label)| {
        json!({"id": id, "label": label,
               "lines": tail_lines(&dir.join(format!("sync-{id}.log")), 400)})
    })
    .chain(std::iter::once(json!({
        "id": "tray", "label": "托盘",
        "lines": tail_lines(&dir.join("tray.log"), 200),
    })))
    .collect::<Vec<_>>();
    json!({ "sources": sources })
}

/// 读文件末尾 N 行(日志可能几 MB,不整读)
fn tail_lines(path: &std::path::Path, n: usize) -> Vec<String> {
    let raw = match std::fs::read(path) {
        Ok(r) => r,
        Err(_) => return Vec::new(),
    };
    let text = String::from_utf8_lossy(&raw);
    let mut lines: Vec<&str> = text.lines().collect();
    if lines.len() > n {
        lines.drain(..lines.len() - n);
    }
    lines.into_iter().map(|s| s.to_string()).collect()
}

/// 保存某盘同步配置(托盘 2s 内指纹对比发现,自动重启同步生效)
fn cmd_save(v: &Value) -> Result<Value> {
    let kind = parse_kind(v)?;
    let sync_root = str_of(v, "sync_root");
    if sync_root.is_empty() {
        bail!("同步根目录不能为空");
    }
    let root = str_of(v, "root");
    let root = if root.is_empty() { "/".into() } else { root.to_string() };
    let dir_ttl = num_of(v, "dir_ttl", 300)?;
    let dlink_ttl = num_of(v, "dlink_ttl", 600)?;
    let mut cfg = Config::load();
    {
        let st = cfg.settings_for_mut(kind);
        st.sync_root = sync_root.to_string();
        st.root = root;
        st.dir_ttl = dir_ttl;
        st.dlink_ttl = dlink_ttl;
    }
    cfg.save().context("写 settings.json 失败")?;
    Ok(json!("已保存;正在运行的同步会自动重启生效(几秒内)"))
}

/// 百度授权第一步:存应用凭据 + 生成授权网址 + 唤起浏览器(纯本地,无 HTTP)
fn cmd_baidu_auth_url(v: &Value) -> Result<Value> {
    let ak = str_of(v, "appkey");
    if ak.is_empty() {
        bail!("AppKey 不能为空");
    }
    let sk_typed = str_of(v, "secret");
    let secret = if !sk_typed.is_empty() {
        sk_typed.to_string()
    } else {
        // Secret 留空 = 沿用已保存的(只对同一个 AppKey 成立)
        match pan::baidu::AppConfig::load() {
            Ok(saved) if saved.app_key == ak => saved.app_secret,
            _ => bail!("AppSecret 为空,且没有可沿用的已保存凭据(AppKey 对不上)"),
        }
    };
    pan::baidu::AppConfig { app_key: ak.to_string(), app_secret: secret }
        .save()
        .context("保存应用凭据失败")?;
    let url = pan::baidu::authcode_url(ak);
    use std::os::windows::process::CommandExt;
    let _ = std::process::Command::new("cmd")
        .args(["/c", "start", "", &url])
        .creation_flags(CREATE_NO_WINDOW)
        .spawn();
    Ok(json!({"url": url}))
}

/// 暂停/启动同步:托盘在场走命名事件(park/start 语义归托盘),
/// 否则兜底 —— 启动拉隐藏子进程,暂停发停止事件
fn cmd_toggle(v: &Value) -> Result<Value> {
    let kind = parse_kind(v)?;
    if sync_running(kind) {
        if crate::win::tray::tray_running() {
            crate::win::tray::request_park(kind);
            Ok(json!({"msg": "已请求暂停;托盘会停掉子进程并不再自动拉起"}))
        } else {
            stop(kind);
            Ok(json!({"msg": "已通知同步进程退出"}))
        }
    } else if !menu::creds_saved(kind) {
        bail!("还没登录,先在「添加网盘」里完成授权")
    } else if crate::win::tray::tray_running() {
        crate::win::tray::request_start(kind);
        Ok(json!({"msg": "已请求启动;托盘马上拉起同步子进程"}))
    } else {
        crate::win::tray::spawn_sync(kind).map_err(|e| anyhow!("起同步子进程失败:{e}"))?;
        Ok(json!({"msg": "已启动同步(托盘未运行,由本窗口直接拉起)"}))
    }
}

fn cmd_open(v: &Value) -> Result<Value> {
    let path = str_of(v, "path");
    if path.is_empty() {
        bail!("路径为空");
    }
    // explorer 即使成功也常返回 1,忽略状态
    let _ = std::process::Command::new("explorer").arg(path).spawn();
    Ok(json!("已在资源管理器打开"))
}

fn cmd_autostart(v: &Value) -> Result<Value> {
    let on = v["on"].as_bool().unwrap_or(true);
    let msg = if on {
        menu::autostart_enable().map_err(|e| anyhow!("写注册表失败:{e:#}"))?
    } else {
        menu::autostart_disable().map_err(|e| anyhow!("删注册表失败:{e:#}"))?;
        "开机自启已关闭".into()
    };
    Ok(json!({"msg": msg}))
}

fn cmd_clear_progress() -> Result<Value> {
    for k in PanKind::all() {
        let _ = std::fs::remove_file(pan::progress_file(k));
    }
    Ok(json!("进度文件已清理(正在跑的同步会重新写)"))
}

fn cmd_unregister(v: &Value) -> Result<Value> {
    let kind = parse_kind(v)?;
    crate::win::unregister(kind)?;
    Ok(json!("已注销同步根(本地文件保留)"))
}

fn cmd_logout(v: &Value) -> Result<Value> {
    let kind = parse_kind(v)?;
    let dir = pan::config_dir();
    let files: Vec<&str> = match kind {
        PanKind::Baidu => vec!["config.json", "token.json"],
        PanKind::Wopan => vec!["wopan.json"],
    };
    let mut gone = 0;
    for f in files {
        if std::fs::remove_file(dir.join(f)).is_ok() {
            gone += 1;
        }
    }
    if gone == 0 {
        bail!("没有找到可删除的凭据文件");
    }
    // 同步还在跑就顺手停掉(凭据没了它也只能报错)
    if sync_running(kind) {
        stop(kind);
    }
    Ok(json!("已注销登录并停止该盘同步"))
}

fn cmd_set_theme(v: &Value) -> Result<Value> {
    let theme = str_of(v, "theme");
    if !matches!(theme, "system" | "light" | "dark") {
        bail!("不认识的主题 {theme:?}");
    }
    let mut cfg = Config::load();
    cfg.theme = theme.to_string();
    cfg.save().ok(); // 失败不影响 UI,下次保存会再写
    Ok(json!("ok"))
}

fn num_of(v: &Value, key: &str, default: u64) -> Result<u64> {
    match v[key].as_u64() {
        Some(n) if n > 0 => Ok(n),
        _ => Ok(default), // 空值/非法值回默认,别为这个拦保存
    }
}

// ---------- 单实例 / 工具 ----------

/// 托盘退出时叫管理窗口一起退(它关窗只是隐藏,进程还活着)。
/// 事件不在场(管理窗口没开过/已真退)就静默算了
pub(crate) fn request_quit() {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{OpenEventW, SetEvent};
    const EVENT_MODIFY_STATE: u32 = 0x0002;
    unsafe {
        let evt = OpenEventW(EVENT_MODIFY_STATE, 0, super::wstr(QUIT_EVT).as_ptr());
        if evt.is_null() {
            return;
        }
        let _ = SetEvent(evt);
        CloseHandle(evt);
    }
}

/// 单实例互斥:第二个管理窗口进程把已有窗口提前台后退出。
/// 句柄故意不 CloseHandle(不关即持有,进程退出系统回收)
fn claim_manager_instance() -> bool {
    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::System::Threading::CreateMutexW;
    let m = unsafe { CreateMutexW(std::ptr::null(), 0, super::wstr(MANAGER_MUTEX).as_ptr()) };
    if !m.is_null() && unsafe { GetLastError() } == 183 {
        // ERROR_ALREADY_EXISTS
        return false;
    }
    if m.is_null() {
        // 建互斥失败不拦运行(只是可能多开,无害)
        tracing::warn!("建管理窗口互斥失败:{}", std::io::Error::last_os_error());
    }
    true
}

/// 按窗口类找已有的管理窗口(EnumWindows 回填)
fn find_existing() -> Option<HWND> {
    let mut hwnd: HWND = std::ptr::null_mut();
    unsafe { EnumWindows(Some(enum_cb), &mut hwnd as *mut HWND as LPARAM) };
    (!hwnd.is_null()).then_some(hwnd)
}

unsafe extern "system" fn enum_cb(hwnd: HWND, lp: LPARAM) -> i32 {
    let out = lp as *mut HWND;
    let mut buf = [0u16; 64];
    let n = GetClassNameW(hwnd, buf.as_mut_ptr(), 64);
    let name = String::from_utf16_lossy(&buf[..n.max(0) as usize]);
    if name == CLASS {
        unsafe { *out = hwnd };
        return 0; // 停止枚举
    }
    1
}

/// 每显示器 DPI 感知:不清这个,高分屏上 WebView 会被系统位图拉伸发糊
fn dpi_aware() {
    use windows_sys::Win32::UI::HiDpi::{
        SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
    };
    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}
