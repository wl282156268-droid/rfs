//! 反向文件挂载：两端共用的协议定义与帧编解码。
//!
//! 方向：本地端（provider）主动连出，服务器端（mounter）监听。
//! 连上之后角色对调：服务器端发请求，本地端应答。
//! 每个请求使用一条独立的 QUIC 双向流：写入一帧 Request，对端回一帧 Response。

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// 协议版本。
/// v2：Hello 增加 `mount`（本地端指定的名字），支持一台服务器同时服务多个用户。
/// v3：`Entry` 增加 `link_target`；新增 `SetMode`（chmod）、`SetTimes`（改时间戳）、`Symlink`（创建符号链接）。
///     与旧版本不兼容：服务器端和本地端要一起升级。
pub const PROTO_VERSION: u32 = 3;
/// 单帧上限，防止对端发巨大的帧耗尽内存。
pub const MAX_FRAME: u32 = 64 * 1024 * 1024;
/// 单次读取上限。
pub const MAX_READ: u32 = 8 * 1024 * 1024;
/// 本地端主动退出（比如按 Ctrl-C）时使用的 QUIC 应用层关闭码。
/// 服务器端看到这个码，会立刻清空缓存并拒绝所有访问，而不是等待重连。
pub const BYE_CODE: u32 = 1;
/// 服务器端因为协议版本不一致而关闭连接。本地端看到后不再重试。
pub const VERSION_CODE: u32 = 2;
/// 另一个使用同一名字的连接顶掉了这条连接。本地端看到后不再重试，
/// 否则两个人用了同一个名字时会不停地互相顶掉。
pub const REPLACED_CODE: u32 = 3;
/// 服务器端拒绝了这个名字（不合法、不在白名单、数量超限、挂载失败……）。原因写在关闭信息里。
pub const REFUSED_CODE: u32 = 4;
/// 挂载名的最大长度（字节）。
pub const MAX_NAME_LEN: usize = 64;

/// 检查本地端指定的挂载名。服务器会把它直接当作 `<mount-root>/<名字>` 的目录名，
/// 所以只允许单层、简单的名字：不含 `/`、`\\`、空格、`..`，也不能以 `.` 或 `-` 开头。
/// 两端都用这个函数：本地端启动时先检查，服务器端收到后再检查一次（不信任对端）。
pub fn check_mount_name(name: &str) -> std::result::Result<(), String> {
    if name.is_empty() {
        return Err("名字不能为空".into());
    }
    if name.len() > MAX_NAME_LEN {
        return Err(format!("名字不能超过 {MAX_NAME_LEN} 个字符"));
    }
    if !name.starts_with(|c: char| c.is_ascii_alphanumeric()) {
        return Err("名字必须以字母或数字开头".into());
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        return Err("名字只能包含字母、数字、-、_、.（不能含 / 空格或中文）".into());
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Entry {
    pub size: u64,
    /// 修改时间，纳秒。同时充当文件的“版本号”，用于冲突检测。
    pub mtime_ns: i64,
    pub is_dir: bool,
    /// Unix 权限位（低 12 位）。非 Unix 的本地端用固定值。
    pub mode: u32,
    /// 这一项是符号链接时，是它的目标（原样的相对路径）；否则是 `None`。
    /// 符号链接的 `size` 是目标字符串的字节数，`is_dir` 恒为 false。
    /// 把目标放在属性里，`readlink` 就可以直接用属性缓存，不需要额外的请求。
    pub link_target: Option<String>,
}

impl Entry {
    pub fn is_symlink(&self) -> bool {
        self.link_target.is_some()
    }
}

/// 改时间戳时某一个时间的取法。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SetTime {
    /// 不改。
    Omit,
    /// 用本地端此刻的时间（`touch` 不带 `-d` 时）。让本地端取，避免两台机器时钟不一致。
    Now,
    /// 指定的时间，自 1970-01-01 起的纳秒数（可以是负数）。
    At(i64),
}
/// 错误类别。两端不直接传操作系统错误码，因为 Windows 与 Linux 的错误码不通用。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Code {
    NotFound,
    Exists,
    Denied,
    NotEmpty,
    Invalid,
    Io,
}

/// 服务器端发给本地端的请求。
/// 带 `seq` 的是会修改文件的操作：序号严格递增，本地端据此去重（幂等）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Op {
    // ---- 只读 ----
    Stat { path: String },
    ListDir { path: String },
    Read { path: String, offset: u64, len: u32 },
    Sync { path: String },
    // ---- 修改 ----
    /// `base_mtime_ns`：服务器端认为文件当前所处的版本。
    /// 本地文件的修改时间与它不一致，说明你在本地改过这个文件，写入会被拒绝并报冲突。
    Write {
        path: String,
        offset: u64,
        data: Vec<u8>,
        base_mtime_ns: Option<i64>,
        seq: u64,
    },
    Create { path: String, mode: u32, seq: u64 },
    Mkdir { path: String, mode: u32, seq: u64 },
    Unlink { path: String, seq: u64 },
    Rmdir { path: String, seq: u64 },
    Rename { from: String, to: String, seq: u64 },
    SetLen { path: String, len: u64, seq: u64 },
    /// chmod。本地端只取低 9 位（rwxrwxrwx），setuid / setgid / sticky 一律丢弃，
    /// 免得服务器上的程序借此在你的电脑上制造可提权的文件。
    SetMode { path: String, mode: u32, seq: u64 },
    /// 改访问时间 / 修改时间。
    /// 修改时间同时是冲突检测的“版本号”：`mtime` 不是 `Omit` 且带了 `base_mtime_ns` 时，
    /// 本地文件的修改时间与它不一致（说明你在本地改过），会被拒绝并报冲突，和 `Write` 一致。
    SetTimes {
        path: String,
        atime: SetTime,
        mtime: SetTime,
        base_mtime_ns: Option<i64>,
        seq: u64,
    },
    /// 创建符号链接 `path -> target`。本地端会检查：必须是相对路径，
    /// 只允许开头的 `..`（之后不能再出现 `..`），并且按字面解析后不能离开导出目录。
    Symlink { path: String, target: String, seq: u64 },
}

impl Op {
    pub fn is_read_only(&self) -> bool {
        matches!(
            self,
            Op::Stat { .. } | Op::ListDir { .. } | Op::Read { .. } | Op::Sync { .. }
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Reply {
    Stat(Entry),
    Entries(BTreeMap<String, Entry>),
    /// `mtime_ns` 是读取这一刻文件的版本，服务器端用它判断缓存是否过期。
    Data { data: Vec<u8>, mtime_ns: i64 },
    /// 修改类操作成功。`dup` 为 true 表示这个序号以前已经执行过，这次只是确认。
    Done { dup: bool, entry: Option<Entry> },
    Conflict { current_mtime_ns: i64 },
    Failed { code: Code, msg: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Request {
    pub id: u64,
    pub op: Op,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Response {
    pub id: u64,
    pub reply: Reply,
}

/// 本地端连上后，在一条单向流上发的第一条消息。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Hello {
    pub version: u32,
    /// 本地端已处理的最大写序号（从磁盘恢复），服务器端据此让自己的序号继续往后走。
    pub applied_seq: u64,
    /// 本地端指定的名字（`rfs-provider --name`）。服务器端把这个本地端挂载到 `<mount-root>/<名字>`，
    /// 不同名字互不影响（各自独立的连接、缓存和序号）。规则见 [`check_mount_name`]。
    pub mount: String,
}

pub async fn write_frame<W, T>(w: &mut W, msg: &T) -> Result<()>
where
    W: AsyncWriteExt + Unpin,
    T: Serialize,
{
    let bytes = bincode::serialize(msg)?;
    if bytes.len() as u64 > MAX_FRAME as u64 {
        bail!("frame too large");
    }
    w.write_all(&(bytes.len() as u32).to_be_bytes()).await?;
    w.write_all(&bytes).await?;
    w.flush().await?;
    Ok(())
}

pub async fn read_frame<R, T>(r: &mut R) -> Result<T>
where
    R: AsyncReadExt + Unpin,
    T: for<'de> Deserialize<'de>,
{
    let mut len = [0u8; 4];
    r.read_exact(&mut len).await?;
    let n = u32::from_be_bytes(len);
    if n > MAX_FRAME {
        bail!("frame too large: {n}");
    }
    let mut buf = vec![0u8; n as usize];
    r.read_exact(&mut buf).await?;
    Ok(bincode::deserialize(&buf)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn good_names() {
        for n in ["alice", "Bob-2", "proj_1", "a.b", "0", "x".repeat(MAX_NAME_LEN).as_str()] {
            assert!(check_mount_name(n).is_ok(), "{n} 应该合法");
        }
    }

    #[test]
    fn bad_names() {
        let long = "x".repeat(MAX_NAME_LEN + 1);
        for n in [
            "", ".", "..", "../x", "a/b", "a\\b", ".hidden", "-rf", "a b", "中文", "a\0b", "a\nb",
            long.as_str(),
        ] {
            assert!(check_mount_name(n).is_err(), "{n:?} 应该被拒绝");
        }
    }

    #[test]
    fn v3_ops_roundtrip() {
        let ops = vec![
            Op::SetMode { path: "/a".into(), mode: 0o755, seq: 1 },
            Op::SetTimes {
                path: "/a".into(),
                atime: SetTime::Now,
                mtime: SetTime::At(-5),
                base_mtime_ns: Some(7),
                seq: 2,
            },
            Op::Symlink { path: "/l".into(), target: "../a".into(), seq: 3 },
        ];
        for op in ops {
            let bytes = bincode::serialize(&op).unwrap();
            let back: Op = bincode::deserialize(&bytes).unwrap();
            assert_eq!(format!("{op:?}"), format!("{back:?}"));
            assert!(!back.is_read_only());
        }
        let e = Entry { size: 3, mtime_ns: 9, is_dir: false, mode: 0o777, link_target: Some("a".into()) };
        let back: Entry = bincode::deserialize(&bincode::serialize(&e).unwrap()).unwrap();
        assert!(back.is_symlink() && back.link_target.as_deref() == Some("a"));
    }

    #[test]
    fn hello_roundtrip() {
        let h = Hello { version: PROTO_VERSION, applied_seq: 7, mount: "alice".into() };
        let bytes = bincode::serialize(&h).unwrap();
        let back: Hello = bincode::deserialize(&bytes).unwrap();
        assert_eq!((back.version, back.applied_seq, back.mount.as_str()), (PROTO_VERSION, 7, "alice"));
    }
}
