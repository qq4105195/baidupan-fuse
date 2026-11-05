//! Windows 模式:把网盘做成 OneDrive 式按需文件夹(Cloud Files API / cldapi)。
//!
//! 形态:每个网盘一个同步根(百度默认 %USERPROFILE%\BaiduNetdisk、
//! 联通 %USERPROFILE%\Wopan),里面的文件是云图标占位符;打开时按需水合
//! (下载),右键"始终保留在此设备"= pin 全量落地,"释放空间"= 脱水回占位符;
//! 本地增删改改名回传网盘(后台队列)。百度/联通可同时各跑一个 sync 进程
//! (单实例互斥按网盘区分)。
//!
//! 模块布局:
//! - mod.rs        同步根注册/注销(幂等)、生命周期 run()、停止信号
//! - identity.rs   占位符身份 blob 编解码(id/fid/is_dir/size/mtime,≤4KB)
//! - provider.rs   WinProvider:cloud_filter SyncFilter 回调实现
//! - hydrate.rs    fetch_data 水合管线(分块下载 + 取消)(M3)
//! - syncback.rs   本地变更回传队列(防抖/重试/自触抑制)(M4)
//! - tray.rs       系统托盘:管理隐藏 sync 子进程的日常入口(M6)
//! - config_gui.rs 旧设置窗口:原生 Win32 对话框(`bdfs config`,M7;功能被管理中心覆盖,保留作后备)
//! - manager.rs    管理中心(M10):WebView2 + 内嵌 HTML,总览/盘详情/传输/日志/登录向导

pub(crate) mod config_gui;
mod hydrate;
pub(crate) mod manager;
mod identity;
mod provider;
mod syncback;

pub(crate) mod tray;

use crate::pan::PanKind;
use crate::settings::Settings;
use anyhow::{anyhow, Result};
use std::path::{Path, PathBuf};

/// 同步根提供方标识(SyncRootId 的第一段,格式 bdfs!<用户SID>!<账号>)
pub const PROVIDER: &str = "bdfs";

/// UTF-16 + 结尾 NUL(windows-sys 的 PCWSTR 要这种)
pub(crate) fn wstr(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 单实例互斥名(Local\ 会话命名空间,每个用户一套)。按网盘区分:
/// 百度/联通各允许一个 sync 进程,互不打架(同步根不同,回调各连各的)
fn single_mutex(kind: PanKind) -> String {
    format!(r"Local\bdfs-sync-single-{}", kind.id())
}

/// 停止事件名(同上按网盘区分)
fn stop_event(kind: PanKind) -> String {
    format!(r"Local\bdfs-sync-stop-{}", kind.id())
}

/// 同步根是否已注册(Explorer 是否已认下这个提供方)
pub fn is_registered(sync_root: &str) -> bool {
    let p = resolve_sync_root(sync_root);
    cloud_filter::root::SyncRootId::from_path(&p)
        .and_then(|id| id.is_registered())
        .unwrap_or(false)
}

/// 启动按需同步:检查支持 → 建目录 → 注册(幂等)→ 连接回调 → 前台跑到 Ctrl-C。
/// 退出时只断开连接、不注销:占位符在离线状态仍可见(OneDrive 同款行为)
pub fn run(st: &Settings, kind: PanKind) -> Result<()> {
    let supported = cloud_filter::root::is_supported().map_err(|e| anyhow!("检查 Cloud Files API:{e}"))?;
    if !supported {
        anyhow::bail!("这台 Windows 不支持 Cloud Files API(需 Win10 1709+ / NTFS)");
    }
    claim_single_instance(kind)?;
    let sync_root = resolve_sync_root(&st.sync_root);
    std::fs::create_dir_all(&sync_root)?;
    register(&sync_root, kind)?;
    println!("同步根:{}(远端根 {})", sync_root.display(), st.root);

    let prov = provider::WinProvider::new(st, sync_root.clone(), kind)?;
    // 启动扫(都在连接后异步动工——update/convert 是 provider-only 调用,
    // 连接本身毫秒级,线程先睡 1s 兜底):
    // 1) 修复上次进程暴死留下的撕裂目录 2) 脏扫补传断网改动/没传完的
    prov.syncback.scan_after_connect(sync_root.clone());
    // 启动对账:补建根目录缺失的占位符(cldapi"已填充"目录不会重新回调,
    // 远端新增的条目只能主动补;见 provider.rs reconcile_root)
    prov.reconcile_root();
    let repair_root = sync_root.clone();
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(1));
        provider::repair_torn_dirs(&repair_root);
    });
    // 注意:不能开 block_implicit_hydration——实测它把 pin("始终保留在此设备")
    // 触发的后台水合也拦了(13s 无回调),杀软误触发下载的代价认了
    let connection = cloud_filter::root::Session::new()
        .connect(&sync_root, prov)
        .map_err(|e| anyhow!("连接同步根失败:{e}"))?;
    println!("按需同步运行中(双击/右键\"始终保留在此设备\"触发下载)。Ctrl-C 退出。");

    // Ctrl-C / 控制台关闭 → 收到信号断开;ctrlc 在 Windows 上走 SetConsoleCtrlHandler。
    // 「停止同步」菜单/其它进程也往同一通道发(命名事件),谁先到都一样
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    ctrlc::set_handler({
        let tx = tx.clone();
        move || {
            let _ = tx.send(());
        }
    })
    .map_err(|e| anyhow!("装 Ctrl-C 处理器失败:{e}"))?;
    let stop_watcher = spawn_stop_watcher(kind, tx);
    let _ = rx.recv();
    println!("正在断开(不注销,占位符保持可见)…");
    drop(stop_watcher);
    drop(connection);
    Ok(())
}

/// 监听命名停止事件,触发时往 tx 发(与 Ctrl-C 同一通道);返回句柄 keep-alive
fn spawn_stop_watcher(kind: PanKind, tx: std::sync::mpsc::Sender<()>) -> StopEvent {
    use windows_sys::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
    let name = wstr(&stop_event(kind));
    let evt = unsafe { CreateEventW(std::ptr::null(), 0, 0, name.as_ptr()) };
    if evt.is_null() {
        tracing::warn!(
            "建停止事件失败(菜单停止不可用,Ctrl-C 仍可):{}",
            std::io::Error::last_os_error()
        );
        return StopEvent(std::ptr::null_mut());
    }
    // 句柄转 usize 带进等待线程(裸指针 !Send,usize 是普通整数)
    let h = evt as usize;
    std::thread::spawn(move || {
        // INFINITE;进程退出时线程随进程销毁
        unsafe { WaitForSingleObject(h as *mut core::ffi::c_void, 0xFFFF_FFFF) };
        let _ = tx.send(());
    });
    StopEvent(evt)
}

/// 停止事件句柄包装(裸指针非 Send,包一层;空句柄=没建成,Ctrl-C 仍可用)。
/// 主线程持有到退出前 drop:此时等待线程要么已醒(进程马上退出)要么被
/// close 打断(WaitForSingleObject 返回失败,无害)
struct StopEvent(*mut core::ffi::c_void);
unsafe impl Send for StopEvent {}
impl Drop for StopEvent {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { windows_sys::Win32::Foundation::CloseHandle(self.0) };
        }
    }
}

/// 注册同步根(幂等:已注册直接返回)。策略:
/// Hydration::Full(打开=整文件下载)+ Population::Full(展开目录时才回调填充)
/// + 允许 pin("始终保留在此设备"/"释放空间"两个右键项)
pub fn register(sync_root: &Path, kind: PanKind) -> Result<()> {
    let id = sync_root_id(kind)?;
    if id.is_registered().map_err(|e| anyhow!("查询注册状态:{e}"))? {
        tracing::info!("同步根已注册,跳过");
        return Ok(());
    }
    use cloud_filter::root::{HydrationType, PopulationType, SupportedAttribute, SyncRootInfo};
    let info = SyncRootInfo::default()
        .with_path(sync_root)
        .map_err(|e| anyhow!("同步根路径不可用:{e}"))?
        .with_display_name(kind.label())
        // 图标资源串:先借系统的云图标,Explorer 不识别就回落默认文件夹图标
        .with_icon(r"%SystemRoot%\System32\imageres.dll,-1043")
        .with_version("1.0.0")
        .with_hydration_type(HydrationType::Full)
        .with_population_type(PopulationType::Full)
        .with_allow_pinning(true)
        // InSyncPolicy 声明"哪些本地改动算把文件弄脏":内容/时间/属性全算。
        // 内核据此自动把 in-sync 清掉,M3 的脱水拒绝、M4 的脏文件回传都靠它
        .with_supported_attribute(
            SupportedAttribute::FileSystem
                | SupportedAttribute::FileCreationTime
                | SupportedAttribute::FileLastWriteTime
                | SupportedAttribute::FileReadonly
                | SupportedAttribute::FileHidden
                | SupportedAttribute::DirectoryCreationTime
                | SupportedAttribute::DirectoryLastWriteTime
                | SupportedAttribute::DirectoryReadonly
                | SupportedAttribute::DirectoryHidden,
        );
    id.register(info)
        .map_err(|e| anyhow!("注册同步根失败:{e}"))?;
    println!("已注册同步根(Explorer 侧边栏会出现「{}」)", kind.label());
    Ok(())
}

/// 注销同步根(菜单兜底用:进程崩了残留注册、或不想用了)。
/// 已注销时按成功处理(幂等;0x80070490 = ERROR_NOT_FOUND)
pub fn unregister(kind: PanKind) -> Result<()> {
    match sync_root_id(kind)?.unregister() {
        Ok(()) => {
            println!("已注销同步根(本地文件保留为普通文件/占位符)");
            Ok(())
        }
        Err(e) if e.code().0 == 0x8007_0490u32 as i32 => {
            println!("同步根本就未注册,视为已注销");
            Ok(())
        }
        Err(e) => Err(anyhow!("注销失败:{e}")),
    }
}

/// 同步根 ID:bdfs!<当前用户SID>!<网盘id>。
/// 百度沿用老版的 "baidu"(老装机注册直接幂等命中);联通是 "wopan"
fn sync_root_id(kind: PanKind) -> Result<cloud_filter::root::SyncRootId> {
    use cloud_filter::root::{SecurityId, SyncRootIdBuilder};
    Ok(SyncRootIdBuilder::new(PROVIDER)
        .user_security_id(
            SecurityId::current_user().map_err(|e| anyhow!("取当前用户 SID:{e}"))?,
        )
        .account_name(kind.id())
        .build())
}

/// 把设置里的 sync_root 解析成绝对路径:相对名按用户主目录(%USERPROFILE%)
pub fn resolve_sync_root(s: &str) -> PathBuf {
    let p = PathBuf::from(s);
    if p.is_absolute() {
        p
    } else {
        let home = std::env::var_os("USERPROFILE")
            .map(PathBuf::from)
            .unwrap_or_default();
        home.join(p)
    }
}

/// 单实例:命名互斥(按网盘),第二个 `bdfs --backend X sync` 直接提示退出
/// (两个提供方连同一个同步根会互相打架,回调随机被其中一个抢走)。
/// 互斥句柄进程存活期间持有,故意 leak(进程退出系统自动回收)
fn claim_single_instance(kind: PanKind) -> Result<()> {
    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::System::Threading::CreateMutexW;
    let name = wstr(&single_mutex(kind));
    let m = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
    // ERROR_ALREADY_EXISTS(183):句柄有效但互斥已有人持有
    if !m.is_null() && unsafe { GetLastError() } == 183 {
        anyhow::bail!(
            "{} 同步已在运行(单实例保护)。要停掉它:菜单 5 停止同步,或 Ctrl-C 那个窗口。",
            kind.label()
        );
    }
    if m.is_null() {
        // 建互斥失败不拦运行(极少见;事件/Ctrl-C 退出仍可用)
        tracing::warn!("建单实例互斥失败:{}", std::io::Error::last_os_error());
    }
    // 持有互斥:句柄故意不 CloseHandle(裸指针无 RAII,不关即持有),
    // 进程退出系统自动回收
    Ok(())
}

/// 通知正在跑的该网盘同步进程退出(命名事件);返回是否有进程被通知。
pub fn stop(kind: PanKind) -> bool {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{OpenEventW, SetEvent};
    const EVENT_MODIFY_STATE: u32 = 0x0002;
    let evt = unsafe { OpenEventW(EVENT_MODIFY_STATE, 0, wstr(&stop_event(kind)).as_ptr()) };
    if evt.is_null() {
        return false; // 事件不存在 = 没有同步进程在跑
    }
    let ok = unsafe { SetEvent(evt) } != 0;
    unsafe { CloseHandle(evt) };
    ok
}

/// 该网盘是否有同步进程在跑(OpenMutexW 探单实例互斥——互斥从进程启动就持有,
/// 比停止事件准:事件要到 Session::connect 之后才建,有盲区。
/// OpenMutexW 只开不建,绝不会误持有、挡住后续启动)
pub(crate) fn sync_running(kind: PanKind) -> bool {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::OpenMutexW;
    const SYNCHRONIZE: u32 = 0x0010_0000;
    let m = unsafe { OpenMutexW(SYNCHRONIZE, 0, wstr(&single_mutex(kind)).as_ptr()) };
    if m.is_null() {
        return false;
    }
    unsafe { CloseHandle(m) };
    true
}
