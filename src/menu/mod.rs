//! bdfs 交互控制台(平台共享骨架):不带子命令直接运行时进入。
//! 定位是"新机器上手"——按菜单提示完成登录、挂载/同步、开机自启;
//! 脚本化/自动化场景请继续用子命令(bdfs --backend <网盘> login / mount / sync …)。
//!
//! 多网盘:控制台永远操作"当前网盘"(设置里的 backend),
//! 「1. 切换网盘」换目标;各网盘的登录方式/凭据文件/挂载点/服务名互相独立。
//! 菜单 4-8 按平台分派:unix.rs(FUSE 挂载 + systemd)/ windows.rs(按需同步 + 注册表自启)。

#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

#[cfg(unix)]
use unix as platform;
#[cfg(windows)]
use windows as platform;

use crate::pan::{self, PanKind};
use crate::settings::Config;
use anyhow::Result;
use std::io::{self, Write};

pub fn run() -> Result<()> {
    println!("bdfs 控制台(脚本化请用子命令:bdfs --backend <网盘> login / mount / sync / info / ls …)");
    // unix:已登录未挂载时自动后台挂载;windows:托盘才是日常入口,这里不动
    #[cfg(unix)]
    platform::startup();
    loop {
        let cfg = Config::load();
        let kind = cfg.current_kind();
        let st = cfg.settings_for(kind).clone();
        println!();
        println!("════════════ bdfs ════════════");
        println!(
            "当前网盘:{}  凭据:{}  {}  自启:{}",
            kind.label(),
            cred_state(kind),
            platform::status(kind, &st),
            platform::autostart_status()
        );
        println!("──────────────────────────────");
        println!("  1. 切换网盘    当前:{},可在百度网盘/联通云盘之间切换", kind.label());
        println!("  2. 登录        {}", login_hint(kind));
        println!("  3. 账号信息    验证登录、看容量");
        platform::print_items();
        println!("  9. 传输进度    挂载/同步进程正在/最近的下载与上传");
        println!("  0. 退出");
        let Some(choice) = ask("选择") else { break };
        match choice.as_str() {
            "1" => switch_pan(),
            "2" => login(kind),
            "3" => info(kind),
            "9" => progress_view(kind),
            "0" => break,
            c @ ("4" | "5" | "6" | "7" | "8") => platform::dispatch(c, kind, &st),
            _ => println!("没有这个选项,输数字 0-9。"),
        }
    }
    Ok(())
}

// ---------- 共享菜单项 ----------

/// 切换网盘:列出所有后端选一个,写进设置
fn switch_pan() {
    let kinds = PanKind::all();
    for (i, k) in kinds.iter().enumerate() {
        println!("  {}. {}", i + 1, k.label());
    }
    let Some(s) = ask("选择网盘") else { return };
    let Some(k) = s.trim().parse::<usize>().ok().and_then(|i| kinds.get(i - 1)) else {
        println!("没有这个选项。");
        return;
    };
    let mut cfg = Config::load();
    cfg.backend = k.id().into();
    if let Err(e) = cfg.save() {
        println!("保存失败:{e:#}");
    }
    println!("已切换到 {}。", k.label());
}

fn login_hint(kind: PanKind) -> &'static str {
    match kind {
        PanKind::Baidu => "填 AppKey/SecretKey,浏览器拿授权码",
        PanKind::Wopan => "手机号 + 短信验证码(或手动粘贴 token)",
    }
}

/// 登录:按当前网盘走各自流程
fn login(kind: PanKind) {
    match kind {
        PanKind::Baidu => login_baidu(),
        PanKind::Wopan => login_wopan(),
    }
}

/// 百度:先问应用凭据(回车沿用已保存的),再走 oob 授权码流程
fn login_baidu() {
    println!("-- 百度网盘登录 --");
    let saved = pan::baidu::AppConfig::load().ok();
    let Some(ak) = ask_default("AppKey", saved.as_ref().map(|c| c.app_key.as_str())) else {
        return;
    };
    if ak.is_empty() {
        println!("AppKey 不能为空。");
        return;
    }
    let Some(sk) = ask_default("AppSecret", saved.as_ref().map(|c| c.app_secret.as_str())) else {
        return;
    };
    if sk.is_empty() {
        println!("AppSecret 不能为空。");
        return;
    }
    if let Err(e) = (
        pan::baidu::AppConfig {
            app_key: ak.clone(),
            app_secret: sk.clone(),
        }
        .save()
    ) {
        println!("保存应用凭据失败:{e:#}");
        return;
    }
    println!("应用凭据已保存。开始授权:浏览器打开网址 → 同意 → 把页面上的授权码粘回来");
    match pan::baidu::authcode_login(&ak, &sk) {
        Ok(_) => println!("\n登录完成。可用「3. 账号信息」验证。"),
        Err(e) => println!("登录失败:{e:#}"),
    }
}

/// 联通:默认手机号+短信验证码;抓包党可以改用手动粘 token
fn login_wopan() {
    println!("-- 联通云盘登录 --");
    let Some(phone) = ask_default("手机号(输 t 改用手动粘贴 token)", None) else {
        return;
    };
    if phone.eq_ignore_ascii_case("t") {
        let Some(at) = ask("accessToken(pan.wo.cn 抓包)") else { return };
        if at.is_empty() {
            println!("accessToken 不能为空。");
            return;
        }
        let rt = ask("refreshToken(可空,没有就不能自动续期)").unwrap_or_default();
        if let Err(e) = pan::wopan::token_login(&at, &rt) {
            println!("保存失败:{e:#}");
        }
        return;
    }
    if let Err(e) = pan::wopan::send_sms_code(&phone) {
        println!("发送验证码失败:{e:#}");
        return;
    }
    println!("验证码已发送到 {phone}。");
    let Some(code) = ask("输入短信验证码") else { return };
    match pan::wopan::sms_login(&phone, &code) {
        Ok(()) => println!("登录完成。可用「3. 账号信息」验证。"),
        Err(e) => println!("登录失败:{e:#}(验证码错误可重试,注意别把两个 client 的密钥搞混)"),
    }
}

/// 账号信息:统一走 trait 的 account/quota
fn info(kind: PanKind) {
    let mut c = match pan::client_for(kind) {
        Ok(c) => c,
        Err(e) => {
            println!("凭据不可用({e:#}),先选「2. 登录」。");
            return;
        }
    };
    match c.account() {
        Ok(acc) => println!("{acc}"),
        Err(e) => {
            println!("查询失败:{e:#}(token 可能已失效,重新登录试试)");
            return;
        }
    }
    match c.quota() {
        Ok((total, used)) => println!(
            "容量:总 {:.2} GB,已用 {:.2} GB",
            total as f64 / 1e9,
            used as f64 / 1e9
        ),
        Err(e) => println!("容量查询失败:{e:#}"),
    }
}

// ---------- 小工具(平台子模块共用) ----------

/// 自启 Run 键是否存在(托盘勾选项初始态用)
#[cfg(windows)]
pub(crate) fn autostart_exists() -> bool {
    windows::autostart_exists()
}

/// 写自启 Run 键(纯注册表操作无打印——托盘脱离控制台后也要能调)
#[cfg(windows)]
pub(crate) fn autostart_enable() -> anyhow::Result<String> {
    windows::autostart_enable()
}

/// 删自启 Run 键(同上,纯操作)
#[cfg(windows)]
pub(crate) fn autostart_disable() -> anyhow::Result<()> {
    windows::autostart_disable()
}

/// 传输进度:读挂载/同步进程写的进度文件(按网盘区分)
pub(crate) fn progress_view(kind: PanKind) {
    use crate::progress::ProgressFile;
    let p = pan::progress_file(kind);
    let raw = match std::fs::read_to_string(&p) {
        Ok(r) => r,
        Err(_) => {
            println!("没有进度记录(挂载/同步没在跑,或还没传过文件)。");
            return;
        }
    };
    let v: ProgressFile = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(e) => {
            println!("进度文件解析失败:{e}");
            return;
        }
    };
    if v.running.is_empty() && v.recent.is_empty() {
        println!("还没有传输活动。");
        return;
    }
    let now = crate::progress::now_ms();
    // 进度停更多半是挂载/同步进程没了/卡住,提示而不是干等
    let stale = now.saturating_sub(v.updated_ms);
    if stale > 5000 {
        println!("(注意:进度已 {} 秒没更新,进程可能没在跑)", stale / 1000);
    }
    for e in &v.running {
        let pct = if e.total > 0 {
            e.done as f64 / e.total as f64 * 100.0
        } else {
            0.0
        };
        let secs = now.saturating_sub(e.started_ms).max(1) as f64 / 1000.0;
        let speed = e.done as f64 / secs / 1e6;
        println!(
            "[进行] {} {} @{} {}/{} ({:.0}%) {:.1}MB/s",
            e.path,
            e.kind,
            crate::humansize(e.offset),
            crate::humansize(e.done),
            crate::humansize(e.total),
            pct,
            speed
        );
    }
    for d in v.recent.iter().take(10) {
        let speed = d.bytes as f64 / d.ms.max(1) as f64 / 1e3;
        println!(
            "[{}] {} {} {} 耗时 {:.1}s({:.1}MB/s)",
            if d.ok { "完成" } else { "失败" },
            d.path,
            d.kind,
            crate::humansize(d.bytes),
            d.ms as f64 / 1000.0,
            speed
        );
    }
}

/// 所有网盘的进度各打一段(托盘「传输进度…」不指定盘时用)
#[cfg(windows)]
pub(crate) fn progress_view_all() {
    for k in PanKind::all() {
        println!("──── {} ────", k.label());
        progress_view(k);
        println!();
    }
}

/// 读一行输入(去空白),None = EOF(Ctrl-D)。默认值非空时显示 [默认]
pub(crate) fn ask_default(prompt: &str, default: Option<&str>) -> Option<String> {
    let def = default.filter(|d| !d.is_empty());
    match def {
        Some(d) => print!("{prompt} [{d}]: "),
        None => print!("{prompt}: "),
    }
    let _ = io::stdout().flush();
    let mut line = String::new();
    if io::stdin().read_line(&mut line).unwrap_or(0) == 0 {
        return None;
    }
    let t = line.trim().to_string();
    Some(if t.is_empty() {
        def.unwrap_or("").to_string()
    } else {
        t
    })
}

pub(crate) fn ask(prompt: &str) -> Option<String> {
    ask_default(prompt, None)
}

/// 读正整数,输错重问,回车保持默认(Windows 的设置走 GUI,只有 unix 问答用)
#[cfg(unix)]
pub(crate) fn ask_num(prompt: &str, default: u64) -> Option<u64> {
    loop {
        let s = ask_default(prompt, Some(&default.to_string()))?;
        if s.is_empty() {
            return Some(default);
        }
        if let Ok(n) = s.parse::<u64>() {
            if n > 0 {
                return Some(n);
            }
        }
        println!("要一个正整数。");
    }
}

/// 凭据状态:看各网盘自己的凭据文件在不在(不实际调 API)
pub(crate) fn creds_saved(kind: PanKind) -> bool {
    let dir = pan::config_dir();
    match kind {
        PanKind::Baidu => dir.join("token.json").is_file() && dir.join("config.json").is_file(),
        PanKind::Wopan => pan::wopan::token_saved(),
    }
}

fn cred_state(kind: PanKind) -> String {
    if creds_saved(kind) { "已保存".into() } else { "未配置".into() }
}
