//! 平台无关内核:FUSE 层(unix)与 Windows 按需同步层(win/)共用的
//! 路径工具、TTL 缓存、共享客户端(锁粒度可控)、带重试下载、上传编排。
//!
//! 从 fs.rs 抽取,原则:这层不出现任何平台专属类型/导入,
//! fuser 概念(inode/Reply*)和 cldapi 概念(placeholder/pin)都不进这里。
//! 多网盘之后这层也只认 pan::{NetFile, PanClient, PanError}——
//! 是百度还是联通,由后端实现自己消化。

use crate::pan::{NetFile, PanClient, PanError, PanKind};
use crate::progress::Progress;
use anyhow::Result;
use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
#[cfg(windows)] // remote_to_local 的返回类型,unix 侧不用
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

// ---------- 远端路径工具 ----------

/// 路径拼接:父目录是 "/" 时不要出现 "//"
pub fn join_path(parent: &str, name: &str) -> String {
    if parent == "/" {
        format!("/{name}")
    } else {
        format!("{parent}/{name}")
    }
}

/// 父目录:"/" 的父还是 "/"
pub fn parent_of(path: &str) -> String {
    match path.rfind('/') {
        Some(0) => "/".to_string(),
        Some(i) => path[..i].to_string(),
        None => "/".to_string(),
    }
}

/// 目录路径规范化:以 / 开头、去掉末尾 /(根保留 "/")。
/// 后端拿它做 path→id 映射(wopan 的目录 id 缓存靠规范 key)
pub fn normalize_dir(dir: &str) -> String {
    let mut d = dir.trim_end_matches('/').to_string();
    if !d.starts_with('/') {
        d = format!("/{d}");
    }
    if d.is_empty() {
        d = "/".to_string();
    }
    d
}

/// 规范化远端根:必须以 / 开头,去掉末尾 /(根目录保留 "/")
pub fn normalize_root(root: &str) -> String {
    normalize_dir(root)
}

/// 本地同步根下的路径 → 远端绝对路径(相对部分同构挂在 root 下)。
/// 返回 None:local 不在 sync_root 下。Windows 磨掉路径大小写差异。
#[cfg(windows)]
pub fn local_to_remote(local: &Path, sync_root: &Path, root: &str) -> Option<String> {
    let rel = rel_under(local, sync_root)?;
    let root = normalize_root(root);
    if rel.is_empty() {
        Some(root)
    } else {
        Some(join_path(&root, &rel))
    }
}

/// 远端绝对路径 → 本地同步根下的路径(root 之下的相对部分同构映射回去)
#[cfg(windows)]
pub fn remote_to_local(remote: &str, root: &str, sync_root: &Path) -> PathBuf {
    let root = normalize_root(root);
    let rel = remote.strip_prefix(&root).unwrap_or(remote).trim_start_matches('/');
    let mut p = sync_root.to_path_buf();
    for seg in rel.split('/').filter(|s| !s.is_empty()) {
        p.push(seg);
    }
    p
}

/// local 相对 sync_root 的部分(统一 / 分隔,根本身返回空串)。
/// 前缀比较忽略大小写(Windows 文件系统不区分),但保留原始大小写返回
#[cfg(windows)]
fn rel_under(local: &Path, sync_root: &Path) -> Option<String> {
    let l = local.to_string_lossy().replace('\\', "/");
    let r = sync_root.to_string_lossy().replace('\\', "/");
    let r = r.trim_end_matches('/');
    if l.eq_ignore_ascii_case(r) {
        return Some(String::new());
    }
    // starts_with + 忽略大小写:eq_ignore_ascii_case 保证等长,字节切安全
    if l.len() > r.len() + 1 && l[..r.len()].eq_ignore_ascii_case(r) && l.as_bytes()[r.len()] == b'/' {
        return Some(l[r.len() + 1..].to_string());
    }
    None
}

// ---------- TTL 缓存 ----------

/// 目录列表缓存(带 TTL)。内核/Explorer 的一次目录浏览会触发几十次元数据
/// 查询,而未过审应用 10 次/小时——不打缓存配额秒光,这是生命线。
pub struct DirCache {
    ttl: Duration,
    inner: Mutex<HashMap<String, (Vec<NetFile>, Instant)>>,
}

impl DirCache {
    pub fn new(ttl_secs: u64) -> Self {
        Self {
            ttl: Duration::from_secs(ttl_secs.max(1)),
            inner: Mutex::new(HashMap::new()),
        }
    }

    /// 命中直接回;未命中拉一次(客户端锁只在 API 调用期间持有)。
    /// 并发未命中可能重复拉取,配额场景下概率低,可接受
    pub fn get_or_fetch(&self, client: &SharedClient, dir: &str) -> Result<Vec<NetFile>> {
        {
            let m = self.lock();
            if let Some((files, at)) = m.get(dir) {
                if at.elapsed() < self.ttl {
                    return Ok(files.clone());
                }
            }
        }
        let files = client.with(|c| c.list_dir(dir))?;
        tracing::debug!("拉取目录 {dir}: {} 条", files.len());
        self.lock().insert(dir.to_string(), (files.clone(), Instant::now()));
        Ok(files)
    }

    /// 拿一份可能过期的旧值:配额报错时兜底,别让已看过的目录整个消失
    /// (仅 Windows 按需枚举用;FUSE 路径配额报错直接向上抛)
    #[cfg(windows)]
    pub fn stale(&self, dir: &str) -> Option<Vec<NetFile>> {
        self.lock().get(dir).map(|(f, _)| f.clone())
    }

    pub fn remove(&self, dir: &str) {
        self.lock().remove(dir);
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, (Vec<NetFile>, Instant)>> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// 下载直链缓存(带 TTL)。百度 dlink 官方 8h 有效,保守 30 分钟;
/// wopan 时效不明(默认 600s)。实测顺序复用同一 dlink 没问题,
/// 403(LinkExpired)时弃缓存换新链
pub struct DLinkCache {
    ttl: Duration,
    inner: Mutex<HashMap<String, (String, Instant)>>,
}

impl DLinkCache {
    pub fn new(ttl_secs: u64) -> Self {
        Self {
            ttl: Duration::from_secs(ttl_secs.max(1)),
            inner: Mutex::new(HashMap::new()),
        }
    }

    /// 过期或没有都返回 None(重新获取的决定在调用方,配合 403 重试)
    pub fn get(&self, id: &str) -> Option<String> {
        let m = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        m.get(id)
            .filter(|(_, at)| at.elapsed() < self.ttl)
            .map(|(d, _)| d.clone())
    }

    pub fn put(&self, id: &str, dlink: String) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id.to_string(), (dlink, Instant::now()));
    }

    pub fn remove(&self, id: &str) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(id);
    }
}

// ---------- 共享客户端 ----------

/// 并发安全的客户端包装。cldapi 回调在 OS 线程池并发进来(FUSE 是单线程
/// 分发,不受影响):元数据/变更操作走短临界区 with();下载先在锁内拿
/// reader() 快照(pan::PanReader),放锁后再传输——网络传输不占客户端锁。
pub struct SharedClient {
    inner: Mutex<Box<dyn PanClient>>,
}

impl SharedClient {
    pub fn new(c: Box<dyn PanClient>) -> Self {
        Self {
            inner: Mutex::new(c),
        }
    }

    /// 后端种类(暂存/进度文件名用;unix 的 fs.rs 在用,windows 下没人调)
    #[cfg_attr(windows, allow(dead_code))]
    pub fn kind(&self) -> PanKind {
        self.with(|c| c.kind())
    }

    /// 短临界区操作(token 自愈/刷新都在锁内安全)
    pub fn with<R>(&self, f: impl FnOnce(&mut dyn PanClient) -> R) -> R {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        f(g.as_mut())
    }

    /// 统一的带重试拉取:直链 403(PanError::LinkExpired,dlink 失效/被限)
    /// 时弃缓存换新链再来,最多 2 次,带递增退避。
    /// path/kind 只用于进度展示。传输全程不持客户端锁
    pub fn fetch_range(
        &self,
        dlinks: &DLinkCache,
        f: &NetFile,
        path: &str,
        kind: &str,
        off: u64,
        len: u64,
        parallel: usize,
        prog: &Progress,
    ) -> Result<Vec<u8>> {
        let mut attempt = 0u32;
        loop {
            let dlink = match dlinks.get(&f.id) {
                Some(d) => d,
                None => {
                    let d = self.with(|c| c.get_dlink(f))?;
                    dlinks.put(&f.id, d.clone());
                    d
                }
            };
            // 锁内只做快照(dlink + reader),传输放锁外
            let reader = self.with(|c| c.reader());
            let id = prog.begin(path, kind, off, len);
            let r = reader.read_range(&dlink, off, len, parallel, prog, id);
            prog.end(id, r.is_ok());
            match r {
                Ok(d) => return Ok(d),
                Err(e) if attempt < 2 && is_pan_err(&e, |pe| matches!(pe, PanError::LinkExpired)) => {
                    attempt += 1;
                    // 403 多半意味着这条 dlink 已被限/失效,弃缓存下次换新链
                    dlinks.remove(&f.id);
                    tracing::warn!("下载 403,弃 dlink 缓存换新链重试(第 {attempt} 次)");
                    std::thread::sleep(Duration::from_millis(300 * attempt as u64));
                }
                Err(e) => return Err(e),
            }
        }
    }
}

/// 错误里能不能挖出 PanError 且满足谓词(各层判定"不存在/被拒/限流"用)
pub fn is_pan_err(e: &anyhow::Error, pred: impl FnOnce(&PanError) -> bool) -> bool {
    e.downcast_ref::<PanError>().map(pred).unwrap_or(false)
}

// ---------- 上传编排 ----------

/// 把一个本地文件整文件传回网盘(后端自行分段:百度 precreate 三段式+秒传,
/// wopan 8MB 分片直传,见 pan::PanClient::upload)。
/// 读文件用可移植的 seek+read,unix/Windows 通用。
/// 返回远端新条目;秒传拿不到标识时 id 为空串,由调用方按路径回查
pub fn upload_local_file(
    client: &SharedClient,
    prog: &Progress,
    local: &Path,
    remote: &str,
    size: u64,
) -> Result<NetFile> {
    let mut f = std::fs::File::open(local)?;
    let nf = client.with(|c| c.upload(remote, &mut f, size, prog))?;
    tracing::info!("上传完成:{remote}({size} 字节)");
    Ok(nf)
}

/// 便携的定位读(等价 unix FileExt::read_exact_at;std 无跨平台版本)
pub(crate) fn read_exact_at(f: &mut std::fs::File, buf: &mut [u8], off: u64) -> std::io::Result<()> {
    f.seek(SeekFrom::Start(off))?;
    f.read_exact(buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 路径拼接() {
        assert_eq!(join_path("/", "a"), "/a");
        assert_eq!(join_path("/apps/d", "x.txt"), "/apps/d/x.txt");
    }

    #[test]
    fn 父目录() {
        assert_eq!(parent_of("/"), "/");
        assert_eq!(parent_of("/a"), "/");
        assert_eq!(parent_of("/apps/d/f.txt"), "/apps/d");
    }

    #[test]
    fn 根规范化() {
        assert_eq!(normalize_root("/"), "/");
        assert_eq!(normalize_root(""), "/");
        assert_eq!(normalize_root("apps/x"), "/apps/x");
        assert_eq!(normalize_root("/apps/x/"), "/apps/x");
    }

    #[test]
    fn 目录规范化() {
        assert_eq!(normalize_dir("apps/x/"), "/apps/x");
        assert_eq!(normalize_dir(""), "/");
        assert_eq!(normalize_dir("/a//"), "/a"); // 尾部多个 / 全剥(规范 key),中间不动
    }

    #[test]
    fn 本地远端路径映射() {
        let root = Path::new(r"C:\Users\u\BaiduNetdisk");
        assert_eq!(
            local_to_remote(Path::new(r"C:\Users\u\BaiduNetdisk\a\b.txt"), root, "/"),
            Some("/a/b.txt".to_string())
        );
        assert_eq!(
            local_to_remote(
                Path::new(r"c:\users\u\baidunetdisk\a\B.TXT"),
                root,
                "/apps/x"
            ),
            Some("/apps/x/a/B.TXT".to_string())
        );
        // 根本身 → 远端根
        assert_eq!(local_to_remote(root, root, "/apps/x"), Some("/apps/x".to_string()));
        // 根外 → None
        assert_eq!(
            local_to_remote(Path::new(r"C:\Users\u\Desktop\f.txt"), root, "/"),
            None
        );

        // 期望值用 join 构造:PathBuf 拼接符随平台(/ vs \),断言才不偏科
        assert_eq!(
            remote_to_local("/apps/x/a/b.txt", "/apps/x", root),
            root.join("a").join("b.txt")
        );
        assert_eq!(remote_to_local("/", "/", root), root.to_path_buf());
    }
}
