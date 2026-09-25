//! 占位符身份 blob:随占位符一起存进 NTFS(cldapi 硬限制 ≤4KB),
//! 回调发生时直接从 [Request::file_blob] 拿,免打一次 API。
//!
//! 紧凑 JSON `{id,fid,d,s,m}` = 后端条目 id / 内容 fid / is_dir / size / mtime。
//! 故意不存路径:路径由同步根相对位置推出,远端改名也不会让 blob 失效。
//! id 为空串(秒传拿不到新 id)是合法值,水合/回传时按父目录列表回查。
//! 百度两个 id 相同(fs_id);联通 id 是条目 id、fid 是内容实体 id

use crate::pan::NetFile;
use serde::{Deserialize, Serialize};

/// cldapi 身份 blob 上限(我们的紧凑 JSON 一两百字节,余量巨大)
pub const MAX_BLOB: usize = 4096;

/// 占位符身份
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    /// 远端条目 id;空串 = 未知(秒传产物,用前按路径回查)
    pub id: String,
    /// 下载用标识(百度与 id 相同;联通是内容 fid)
    #[serde(default)]
    pub fid: String,
    /// 是否目录
    pub d: u8,
    /// 字节大小(目录为 0)
    pub s: u64,
    /// mtime(epoch 秒)
    pub m: i64,
}

impl From<&NetFile> for Identity {
    fn from(f: &NetFile) -> Self {
        Self {
            id: f.id.clone(),
            fid: f.fid.clone(),
            d: u8::from(f.is_dir),
            s: f.size,
            m: f.mtime,
        }
    }
}

impl Identity {
    /// 还原成 NetFile(路径/名字由调用方按本地路径补齐)
    pub fn to_netfile(&self, path: &str, name: &str) -> NetFile {
        NetFile {
            id: self.id.clone(),
            fid: self.fid.clone(),
            path: path.to_string(),
            name: name.to_string(),
            is_dir: self.d != 0,
            size: self.s,
            mtime: self.m,
        }
    }
}

/// 编码成 blob(JSON;纯标量字段,序列化不会失败,长度必在限制内)
pub fn encode(nf: &NetFile) -> Vec<u8> {
    let v = serde_json::to_vec(&Identity::from(nf)).expect("纯标量字段序列化不会失败");
    debug_assert!(v.len() <= MAX_BLOB);
    v
}

/// 解码;坏 blob(旧版本/被改过)当没有处理
pub fn decode(blob: &[u8]) -> Option<Identity> {
    serde_json::from_slice(blob).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nf() -> NetFile {
        NetFile {
            id: "1234567890123".into(),
            fid: "a1b2c3d4e5f6".into(),
            path: "/apps/x/a/b.bin".into(),
            name: "b.bin".into(),
            is_dir: false,
            size: 1 << 40,
            mtime: 1758300000,
        }
    }

    #[test]
    fn blob往返() {
        let blob = encode(&nf());
        assert!(blob.len() <= MAX_BLOB);
        assert_eq!(decode(&blob), Some(Identity::from(&nf())));
    }

    #[test]
    fn 老格式blob兼容() {
        // 旧版(百度单网盘)blob 没有 fid 字段:serde(default) 兜住,fid 为空
        let old = br#"{"id":"123","d":0,"s":10,"m":1758300000}"#;
        let id = decode(old).expect("老 blob 应能解");
        assert_eq!(id.id, "123");
        assert_eq!(id.fid, "");
        assert_eq!(id.s, 10);
    }

    #[test]
    fn 坏blob当空() {
        assert_eq!(decode(&[]), None);
        assert_eq!(decode(b"{oops"), None);
        // 半截 JSON 解不出来
        assert_eq!(decode(&encode(&nf())[..5]), None);
    }
}
