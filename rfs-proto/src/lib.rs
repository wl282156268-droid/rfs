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
/// v5：`ExecSpec` 增加 `server_win`（服务器是 Windows：挂载路径是 `X:` 这种盘符、用反斜杠、不区分大小写）。
/// v4：`Hello` 增加 `exec_allow`（本地端允许服务器在本地执行的命令白名单）；新增 `Op::Exec`（在本地电脑上执行命令，
///     输出实时回传）以及配套的 `ExecIn` / `ExecOut`；`rfs-run` 与 `rfs-mounter` 之间的 `ShimRequest`。
pub const PROTO_VERSION: u32 = 5;
/// 命令输出每一帧的最大字节数。
pub const EXEC_CHUNK: usize = 32 * 1024;
/// 本地端默认放行的环境变量（其余一律丢弃，PATH、LD_PRELOAD、NODE_OPTIONS 这类能改变程序行为的绝不在内）。
/// 本地端可以用 `--exec-env` 追加。
pub const EXEC_ENV_DEFAULT: &[&str] = &[
    "CI",
    "NO_COLOR",
    "FORCE_COLOR",
    "CLICOLOR_FORCE",
    "CARGO_TERM_COLOR",
    "RUST_BACKTRACE",
    "RUST_LOG",
    "NODE_ENV",
    "PYTHONUNBUFFERED",
    "PYTHONDONTWRITEBYTECODE",
];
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
    // ---- 执行命令（不带序号：命令不是幂等的，不重试）----
    /// 在本地电脑上执行命令。和其他请求不同，这条流不是一问一答：
    /// 本地端持续回 `ExecOut`，服务器端持续发 `ExecIn`，直到 `ExecOut::Exit` 或 `ExecOut::Error`。
    /// 服务器端这条流断了（含 reset），本地端立刻终止命令。
    Exec(ExecSpec),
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
    /// 本地端允许服务器在本地执行的命令（白名单，已规范化的命令名）。空 = 没有开启命令执行。
    pub exec_allow: Vec<String>,
}

// ------------------------------------------------------------------ 在本地执行命令

/// 检查白名单里的一项命令名：1–64 个字符，只能含字母、数字、`-`、`_`、`.`、`+`，且以字母或数字开头。
pub fn check_exec_cmd(name: &str) -> std::result::Result<(), String> {
    if name.is_empty() || name.len() > MAX_NAME_LEN {
        return Err(format!("命令名长度必须在 1–{MAX_NAME_LEN} 之间"));
    }
    if !name.starts_with(|c: char| c.is_ascii_alphanumeric()) {
        return Err("命令名必须以字母或数字开头".into());
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '+'))
    {
        return Err("命令名只能包含字母、数字、-、_、.、+".into());
    }
    Ok(())
}

/// 命令名规范化：只取最后一段、转小写、去掉 .exe/.cmd/.bat/.com。两端用同一个函数比较。
pub fn exec_cmd_name(arg0: &str) -> String {
    let base = arg0.rsplit(['/', '\\']).next().unwrap_or(arg0);
    let lower = base.to_ascii_lowercase();
    for ext in [".exe", ".cmd", ".bat", ".com"] {
        if let Some(stem) = lower.strip_suffix(ext) {
            if !stem.is_empty() {
                return stem.to_string();
            }
        }
    }
    lower
}

/// `arg0` 是否在白名单里。白名单为空、`arg0` 带路径（`./x`、`/bin/x`）都不允许：只能按名字启动。
pub fn exec_allowed(allow: &[String], arg0: &str) -> bool {
    if allow.is_empty() || arg0.is_empty() || arg0.contains(['/', '\\']) {
        return false;
    }
    let n = exec_cmd_name(arg0);
    allow.iter().any(|a| exec_cmd_name(a) == n)
}

/// 服务器端让本地端执行的命令。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecSpec {
    /// 命令和参数；`argv[0]` 只能是命令名（不带路径）。
    pub argv: Vec<String>,
    /// 工作目录，相对共享目录，以 `/` 开头（`/` 表示共享目录本身）。
    pub cwd: String,
    /// 服务器希望传给命令的环境变量；本地端只会放行白名单里的。
    pub env: Vec<(String, String)>,
    /// 这个名字在服务器上的挂载路径（如 `/srv/rfs/alice`，不带结尾的 `/`）。
    /// 本地端据此把参数里的服务器路径换成本地路径，并把输出里的本地路径换回服务器路径。
    pub server_prefix: String,
    /// 服务器是 Windows：`server_prefix` 形如 `X:`，路径用反斜杠，比较时不区分大小写。
    pub server_win: bool,
}

/// Windows 服务端：判断 `cwd`（`rfs-run.exe` 报上来的当前目录）是否在挂载点 `mountpoint`（`X:` 或某个目录）之内，
/// 是的话返回相对挂载点的路径（以 `/` 开头，挂载点本身是 `/`）。盘符和目录名不区分大小写，`/` 和 `\\` 都认。
pub fn locate_windows(mountpoint: &str, cwd: &str) -> Option<String> {
    let mp = mountpoint.trim_end_matches(['/', '\\']);
    if mp.is_empty() {
        return None;
    }
    let cwd = cwd.strip_prefix(r"\\?\").unwrap_or(cwd);
    if cwd.len() < mp.len() || !cwd.is_char_boundary(mp.len()) {
        return None;
    }
    let (head, rest) = cwd.split_at(mp.len());
    if !head.eq_ignore_ascii_case(mp) {
        return None;
    }
    // 只是前缀相同（X:foo、C:\\mnt\\rfs2）不算
    if !(rest.is_empty() || rest.starts_with(['/', '\\'])) {
        return None;
    }
    let mut rel = String::new();
    for part in rest.split(['/', '\\']).filter(|p| !p.is_empty() && *p != ".") {
        if part == ".." {
            return None;
        }
        rel.push('/');
        rel.push_str(part);
    }
    if rel.is_empty() {
        rel.push('/');
    }
    Some(rel)
}

/// Windows 上 `rfs-run.exe` 和 `rfs-mounter.exe` 之间的命名管道名。环境变量 `RFS_EXEC_PIPE` 可以改。
/// 默认带上用户名；管道的默认权限只允许创建者、管理员和 SYSTEM 写入，别的用户连不进来。
pub fn exec_pipe_name() -> String {
    if let Ok(n) = std::env::var("RFS_EXEC_PIPE") {
        if !n.is_empty() {
            return n;
        }
    }
    let user: String = std::env::var("USERNAME")
        .unwrap_or_default()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        .collect();
    format!(r"\\.\pipe\rfs-exec-{}", if user.is_empty() { "default" } else { user.as_str() })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ExecSignal {
    Int,
    Term,
}

/// 服务器端 → 本地端：命令运行期间的输入。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ExecIn {
    Stdin(Vec<u8>),
    StdinEof,
    Signal(ExecSignal),
}

/// 本地端 → 服务器端：命令运行期间的输出；`rfs-mounter` → `rfs-run` 也用同一种消息。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ExecOut {
    /// 只由 rfs-mounter 发给 rfs-run：已经接手，命令会在本地电脑上执行。
    Accepted,
    /// 只由 rfs-mounter 发给 rfs-run：不走本地（不在挂载目录里、没有开启、不在白名单里……），请在服务器上照常运行。
    Fallback(String),
    Stdout(Vec<u8>),
    Stderr(Vec<u8>),
    /// 命令结束，退出码。
    Exit(i32),
    /// 没能执行或中途出错，原因给人看。
    Error(String),
}

/// `rfs-run` 在服务器上通过本机 socket 发给 `rfs-mounter` 的第一条消息。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShimRequest {
    pub version: u32,
    /// 服务器上的当前目录（绝对路径）。
    pub cwd: String,
    pub argv: Vec<String>,
    pub env: Vec<(String, String)>,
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
        let h = Hello {
            version: PROTO_VERSION,
            applied_seq: 7,
            mount: "alice".into(),
            exec_allow: vec!["cargo".into()],
        };
        let bytes = bincode::serialize(&h).unwrap();
        let back: Hello = bincode::deserialize(&bytes).unwrap();
        assert_eq!((back.version, back.applied_seq, back.mount.as_str()), (PROTO_VERSION, 7, "alice"));
        assert_eq!(back.exec_allow, vec!["cargo".to_string()]);
    }

    #[test]
    fn exec_names() {
        assert_eq!(exec_cmd_name("cargo"), "cargo");
        assert_eq!(exec_cmd_name("Cargo.EXE"), "cargo");
        assert_eq!(exec_cmd_name("C:\\x\\npm.cmd"), "npm");
        assert_eq!(exec_cmd_name("/usr/bin/node"), "node");
        let allow = vec!["cargo".to_string(), "npm.cmd".to_string()];
        assert!(exec_allowed(&allow, "cargo"));
        assert!(exec_allowed(&allow, "npm"));
        assert!(exec_allowed(&allow, "NPM.exe"));
        assert!(!exec_allowed(&allow, "node"));
        // 带路径一律不允许，空白名单一律不允许
        assert!(!exec_allowed(&allow, "./cargo"));
        assert!(!exec_allowed(&allow, "/usr/bin/cargo"));
        assert!(!exec_allowed(&allow, "..\\cargo"));
        assert!(!exec_allowed(&[], "cargo"));
        for ok in ["cargo", "g++", "python3.12", "dotnet"] {
            assert!(check_exec_cmd(ok).is_ok(), "{ok}");
        }
        for bad in ["", "-x", ".x", "a b", "a/b", "a;b", "中文"] {
            assert!(check_exec_cmd(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn locates_windows_mount() {
        assert_eq!(locate_windows("X:", r"X:\"), Some("/".into()));
        assert_eq!(locate_windows("X:", r"X:"), Some("/".into()));
        assert_eq!(locate_windows("X:", r"x:\src\app"), Some("/src/app".into()));
        assert_eq!(locate_windows(r"X:\", r"X:\a/b"), Some("/a/b".into()));
        assert_eq!(locate_windows("X:", r"\\?\X:\a"), Some("/a".into()));
        assert_eq!(locate_windows(r"C:\mnt\rfs", r"c:\MNT\rfs\p"), Some("/p".into()));
        // 别的盘符 / 只是前缀相同 / 含 ..
        assert_eq!(locate_windows("X:", r"Y:\a"), None);
        assert_eq!(locate_windows("X:", "X:foo"), None);
        assert_eq!(locate_windows(r"C:\mnt\rfs", r"C:\mnt\rfs2\a"), None);
        assert_eq!(locate_windows("X:", r"X:\a\..\b"), None);
        assert_eq!(locate_windows("", r"X:\a"), None);
        assert!(exec_pipe_name().starts_with(r"\\.\pipe\"));
    }

    #[test]
    fn exec_messages_roundtrip() {
        let spec = ExecSpec {
            argv: vec!["cargo".into(), "build".into()],
            cwd: "/sub".into(),
            env: vec![("CI".into(), "1".into())],
            server_prefix: "/srv/rfs/alice".into(),
            server_win: false,
        };
        let op = Op::Exec(spec);
        assert!(!op.is_read_only());
        let back: Op = bincode::deserialize(&bincode::serialize(&op).unwrap()).unwrap();
        assert_eq!(format!("{op:?}"), format!("{back:?}"));
        for m in [
            ExecOut::Accepted,
            ExecOut::Fallback("x".into()),
            ExecOut::Stdout(vec![1, 2]),
            ExecOut::Stderr(vec![]),
            ExecOut::Exit(-1),
            ExecOut::Error("e".into()),
        ] {
            let b: ExecOut = bincode::deserialize(&bincode::serialize(&m).unwrap()).unwrap();
            assert_eq!(format!("{m:?}"), format!("{b:?}"));
        }
        for m in [ExecIn::Stdin(vec![9]), ExecIn::StdinEof, ExecIn::Signal(ExecSignal::Int)] {
            let b: ExecIn = bincode::deserialize(&bincode::serialize(&m).unwrap()).unwrap();
            assert_eq!(format!("{m:?}"), format!("{b:?}"));
        }
    }
}
