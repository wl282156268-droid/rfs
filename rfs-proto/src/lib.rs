//! 反向文件挂载：两端共用的协议定义与帧编解码。
//!
//! 方向：本地端（provider）主动连出，服务器端（mounter）监听。
//! 连上之后角色对调：服务器端发请求，本地端应答。
//! 每个请求使用一条独立的 QUIC 双向流：写入一帧 Request，对端回一帧 Response。

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

pub const PROTO_VERSION: u32 = 1;
/// 单帧上限，防止对端发巨大的帧耗尽内存。
pub const MAX_FRAME: u32 = 64 * 1024 * 1024;
/// 单次读取上限。
pub const MAX_READ: u32 = 8 * 1024 * 1024;
/// 本地端主动退出（比如按 Ctrl-C）时使用的 QUIC 应用层关闭码。
/// 服务器端看到这个码，会立刻清空缓存并拒绝所有访问，而不是等待重连。
pub const BYE_CODE: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Entry {
    pub size: u64,
    /// 修改时间，纳秒。同时充当文件的“版本号”，用于冲突检测。
    pub mtime_ns: i64,
    pub is_dir: bool,
    /// Unix 权限位（低 12 位）。非 Unix 的本地端用固定值。
    pub mode: u32,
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
