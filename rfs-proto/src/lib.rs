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
/// v6：任意命令。`--exec-allow` 可以是 `*`（该目录里运行的任何命令都在本地执行，除去 `--exec-deny` 和“只能在服务器上跑”的默认清单）；
///     `Hello` 增加 `exec_deny` 和 `local_cmds`（本地 PATH 里有哪些命令，之后用 `InventoryUpdate` 持续刷新）；
///     `ExecSpec.argv[0]` 可以是挂载目录里的程序路径（`./gradlew`、`target/debug/app`）。
/// v5：`ExecSpec` 增加 `server_win`（服务器是 Windows：挂载路径是 `X:` 这种盘符、用反斜杠、不区分大小写）。
/// v7：连接改用 iroh（按公钥拨号，能打洞就直连，打不通走中继，两端都不需要公网 IP）。服务器认证本地端：
///     只接受配对过的公钥（`Hello.pair_token` 用于第一次配对）；`Op::SetLen` 增加 `base_mtime_ns`，截断也做冲突检测。
/// v8：减少网络往返（见 docs/perf/write-read-report.md 第 11 节）。本地端监视导出目录，连上后先推送整棵目录树
///     的名字和属性（`Notice::Dir`），之后有改动就推送（`Notice::Changed`），服务器据此把属性缓存从 1 秒拉长到分钟级；
///     `Hello` 增加 `watch`、`ignore`；新增 `Op::StatMany`（多个 stat 合成一次往返）；`Reply::Conflict` 增加 `saved_as`；
///     连接上的单向流先发一帧 [`UniHead`] 说明用途。
/// v4：`Hello` 增加 `exec_allow`（本地端允许服务器在本地执行的命令白名单）；新增 `Op::Exec`（在本地电脑上执行命令，
///     输出实时回传）以及配套的 `ExecIn` / `ExecOut`；`rfs-run` 与 `rfs-mounter` 之间的 `ShimRequest`。
/// v9：同路径挂载。`Hello` 增加 `local_root`（本地导出目录的绝对路径）、`local_win`、`mount_at`（挂载位置的选择），
///     服务器默认把目录挂在和本地相同的路径上，做不到时退回 `<挂载根目录>/<名字>`；新增 `Op::Note`（服务器告诉本地端一句话，
///     比如实际挂载在哪里）。
pub const PROTO_VERSION: u32 = 9;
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
    /// 一次查多个路径的属性（不跟随符号链接，和 `Stat` 一样）。应答是 `Reply::Stats`，顺序与 `paths` 一致。
    /// 服务器把同时在等的多个 stat 合成一个请求，省掉多余的往返。最多 [`MAX_STAT_MANY`] 个。
    StatMany { paths: Vec<String> },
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
    /// 截断 / 改长度。和 `Write` 一样带基准版本：你在本地改过这个文件，就拒绝并报冲突，
    /// 免得 `echo x > 文件` 这类“先截断再写”的操作把你本地刚改的内容清掉。
    SetLen { path: String, len: u64, base_mtime_ns: Option<i64>, seq: u64 },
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
    // ---- 通知（服务器 → 本地端）----
    /// 服务器告诉本地端一句话（比如“挂载在服务器的 /Users/coffee/proj，和本地同路径”），本地端打印出来，回 `Done`。
    /// 不碰任何文件。
    Note { text: String },
}

impl Op {
    pub fn is_read_only(&self) -> bool {
        matches!(
            self,
            Op::Stat { .. } | Op::ListDir { .. } | Op::Read { .. } | Op::Sync { .. } | Op::StatMany { .. } | Op::Note { .. }
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Reply {
    Stat(Entry),
    Entries(BTreeMap<String, Entry>),
    /// `mtime_ns`、`size` 是读取这一刻文件的版本和大小，服务器端用它们判断缓存是否过期
    /// （修改时间的精度可能只有几毫秒，正在被写的文件两次的修改时间可能一样，所以大小也要比）。
    Data { data: Vec<u8>, mtime_ns: i64, size: u64 },
    /// 修改类操作成功。`dup` 为 true 表示这个序号以前已经执行过，这次只是确认。
    Done { dup: bool, entry: Option<Entry> },
    /// 你在本地改过这个文件，修改被拒绝。`saved_as`：被拒绝的写入内容放在了原文件旁边的哪个文件里
    /// （相对导出目录的路径，例如 `/src/a.rs.rfs-conflict-20261211-063000`），服务器端把它写进日志。
    Conflict { current_mtime_ns: i64, saved_as: Option<String> },
    Failed { code: Code, msg: String },
    /// `Op::StatMany` 的应答：每个路径一项，找不到等错误用 `Err(Code)` 表示。
    Stats(Vec<std::result::Result<Entry, Code>>),
}

/// `Op::StatMany` 一次最多查多少个路径。
pub const MAX_STAT_MANY: usize = 256;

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
    /// 本地端允许服务器在本地执行的命令（已规范化的命令名）。空 = 没有开启命令执行；含 `*` = 任何命令。
    pub exec_allow: Vec<String>,
    /// 本地端明确拒绝的命令（即使 `exec_allow` 是 `*` 也不执行）。
    pub exec_deny: Vec<String>,
    /// 本地 PATH 里有哪些命令（规范化后的名字）。服务器据此判断“本地有没有这个命令”：没有就在服务器上运行。
    pub local_cmds: Vec<String>,
    /// 连接码里的一次性配对口令。服务器还不认识这台电脑的公钥时，凭它完成配对；认识之后会被忽略。
    pub pair_token: Option<[u8; TOKEN_LEN]>,
    /// 本地端会监视导出目录并推送改动（另开一条单向流，见 [`Notice`]）。监视建不起来时为 false，
    /// 服务器就照旧只信任 1 秒的属性缓存。
    pub watch: bool,
    /// 忽略规则（见 [`IgnoreRules`]）：匹配的目录不推送改动、不放进目录树镜像，服务器对它们照旧只信任 1 秒、不预读。
    pub ignore: Vec<String>,
    /// 本地导出目录的绝对路径（本地系统的写法，例如 `/Users/coffee/proj` 或 `C:\Users\coffee\proj`）。
    /// 服务器默认把目录挂在同一个路径上（见 [`MountAt`]）。来自对端，服务器要自己检查能不能用。
    pub local_root: String,
    /// 本地是 Windows（`local_root` 是盘符写法）。
    pub local_win: bool,
    /// 本地端要求的挂载位置（`rfs-provider --mount-at`）。
    pub mount_at: MountAt,
    /// 本地导出目录的设备号和 inode（Unix；Windows 是 0, 0）。服务器用它认出“同一路径就是源目录本身”
    /// （两端在同一台机器、同一个挂载命名空间里），这时绝不能把 FUSE 挂在上面，否则本地端会读到自己的挂载。
    pub local_dev: u64,
    pub local_ino: u64,
}

/// 服务器把一个名字挂在哪里。两端各有一个设置（`--mount-at`），合起来的规则见 [`MountAt::combine`]。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum MountAt {
    /// 默认：尽量和本地同路径，做不到就退回 `<挂载根目录>/<名字>`（日志里写明原因）。
    #[default]
    Auto,
    /// 只用同路径；做不到就拒绝连接（告诉本地端原因），不退回。
    Same,
    /// 总是 `<挂载根目录>/<名字>`（v8 及以前的做法）。
    Name,
}

impl MountAt {
    pub fn parse(s: &str) -> std::result::Result<MountAt, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(MountAt::Auto),
            "same" | "same-path" => Ok(MountAt::Same),
            "name" | "root" | "fallback" => Ok(MountAt::Name),
            _ => Err(format!("{s:?} 不是合法的挂载位置：只能是 auto（默认，同路径，做不到就退回）、same（只用同路径）或 name（<挂载根目录>/<名字>）")),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            MountAt::Auto => "auto",
            MountAt::Same => "same",
            MountAt::Name => "name",
        }
    }

    /// 两端的设置合起来：任何一端要 `name` 就是 `name`（保守的一方说了算）；否则任何一端要 `same` 就是 `same`；都没说是 `auto`。
    pub fn combine(server: MountAt, provider: MountAt) -> MountAt {
        use MountAt::*;
        match (server, provider) {
            (Name, _) | (_, Name) => Name,
            (Same, _) | (_, Same) => Same,
            _ => Auto,
        }
    }
}

/// 连接上每条单向流（握手之后）的第一帧，说明这条流的用途。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum UniHead {
    /// 本地 PATH 里的命令有变化。
    Inventory(InventoryUpdate),
    /// 本地端的改动推送流：之后是一串 [`Notice`] 帧，直到连接断开。每个连接只有一条。
    Watch,
}

/// 改动推送流上的一帧。整条流按顺序处理：先是整棵目录树（若干 `Dir`，最后一个 `MirrorDone`），之后是 `Changed`。
/// `seq` 是本地端读取这些属性时已处理的最大写序号：服务器上某个路径最近一次修改的序号比它大时，
/// 这一项比服务器知道的旧，要跳过（否则会把刚写入的新属性换回旧的）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Notice {
    /// 目录 `path` 的完整列表（含每项属性）。
    /// `now_ns` 是本地端读取这些属性时本地的时间（和 `mtime_ns` 同一个时钟）：修改时间离它不到 [`BUSY_NS`] 的文件
    /// 可能还在被写，服务器不缓存它的属性，用到时再问（见 `Changed`）。
    Dir { path: String, entries: BTreeMap<String, Entry>, seq: u64, now_ns: i64 },
    /// 整棵目录树发完了。之后服务器可以长时间信任缓存（有改动本地端会推送）。
    MirrorDone { dirs: u64, entries: u64 },
    /// 这些路径在本地变了：`Some` 是新属性，`None` 是已经不存在。
    /// 正在被写的文件（修改时间离 `now_ns` 不到 [`BUSY_NS`]）可能只写了一半，推送到达之前服务器就去读也许会读到半截，
    /// 所以这种文件的属性服务器不缓存，用到时再问本地端；写完 2 秒后的下一次查询结果才长期缓存。
    Changed { items: Vec<(String, Option<Entry>)>, seq: u64, now_ns: i64 },
    /// 监视出了问题（事件丢失、监视数量超限……）：服务器清掉缓存，之后只信任 1 秒。
    Lost { reason: String },
}

/// 修改时间离推送时刻不到这么久（2 秒）的文件算“正在被写”。
pub const BUSY_NS: i64 = 2_000_000_000;

/// 超过这么多项的目录不放进镜像（单帧不能太大），服务器对它照旧按需列。
pub const MIRROR_DIR_MAX: usize = 20_000;
/// 整棵目录树镜像最多多少项。超过就放弃镜像和推送（`Lost`），服务器照旧按需查询、只信任 1 秒。
pub const MIRROR_MAX_ENTRIES: u64 = 300_000;

// ------------------------------------------------------------------ 忽略规则

/// 默认忽略的目录：体积大、变化频繁、基本只由本机工具读写的构建产物和依赖。
/// 忽略只影响性能（不推送改动、不镜像、不预读，服务器照旧只信任 1 秒），不影响能不能访问。
pub const DEFAULT_IGNORE: &[&str] = &[
    ".git/objects",
    "node_modules",
    "target",
    ".venv",
    "__pycache__",
    ".gradle",
    ".next",
    ".cache",
];

/// 忽略 / 排除规则。一条规则是用 `/` 分隔的若干段，每段可以含 `*`（匹配任意多个字符，不跨 `/`）：
/// - 以 `/` 开头：从导出目录的根开始匹配，例如 `/build` 只匹配根下的 build；
/// - 否则可以出现在任何一层，例如 `node_modules`、`.git/objects`。
/// 匹配到的路径及其下面的所有东西都算命中。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IgnoreRules {
    rules: Vec<(bool, Vec<String>)>,
}

fn glob_match(pat: &str, s: &str) -> bool {
    let (p, t) = (pat.as_bytes(), s.as_bytes());
    let (mut pi, mut ti, mut star, mut mark) = (0usize, 0usize, None::<usize>, 0usize);
    while ti < t.len() {
        if pi < p.len() && p[pi] == b'*' {
            star = Some(pi);
            mark = ti;
            pi += 1;
        } else if pi < p.len() && p[pi] == t[ti] {
            pi += 1;
            ti += 1;
        } else if let Some(sp) = star {
            pi = sp + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == b'*' {
        pi += 1;
    }
    pi == p.len()
}

impl IgnoreRules {
    /// 解析规则；空的、含 `..`、`\\` 或控制字符的规则丢弃。
    pub fn new<S: AsRef<str>>(pats: &[S]) -> Self {
        let mut rules = Vec::new();
        for p in pats.iter().take(256) {
            let p = p.as_ref().trim();
            if p.is_empty() || p.len() > 256 || p.chars().any(|c| c.is_control() || c == '\\') {
                continue;
            }
            let anchored = p.starts_with('/');
            let segs: Vec<String> = p.split('/').filter(|s| !s.is_empty()).map(String::from).collect();
            if segs.is_empty() || segs.iter().any(|s| s == "..") {
                continue;
            }
            rules.push((anchored, segs));
        }
        Self { rules }
    }

    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    /// `path` 是相对导出目录的路径（`/a/b` 或 `a/b` 都行）。它本身或它的某一级上级目录命中规则就返回 true。
    pub fn matches(&self, path: &str) -> bool {
        if self.rules.is_empty() {
            return false;
        }
        let comps: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
        self.rules.iter().any(|(anchored, segs)| {
            let starts: Vec<usize> = if *anchored { vec![0] } else { (0..comps.len()).collect() };
            starts.into_iter().any(|i| {
                i + segs.len() <= comps.len() && segs.iter().zip(&comps[i..]).all(|(p, c)| glob_match(p, c))
            })
        })
    }
}

/// 握手消息的大小上限：还没确认对方身份之前，不让它让我们分配大块内存。
pub const MAX_HELLO_FRAME: u32 = 1024 * 1024;

/// 本地端发现 PATH 里的命令有变化（装了新工具）时，在连接上另开一条单向流发来的更新。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InventoryUpdate {
    pub local_cmds: Vec<String>,
}

// ------------------------------------------------------------------ 在本地执行命令

// ------------------------------------------------------------------ 命令历史

/// 把参数加上引号，使它能原样粘回 shell（bash / zsh / sh）里运行：只含安全字符的原样输出，否则用单引号包起来。
pub fn shell_quote(arg: &str) -> String {
    let safe = !arg.is_empty()
        && arg.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '@' | '%' | '+' | '=' | ':' | ',' | '.' | '/' | '-'));
    if safe {
        arg.to_string()
    } else {
        format!("'{}'", arg.replace('\'', "'\\''"))
    }
}

pub fn shell_join(argv: &[String]) -> String {
    argv.iter().map(|a| shell_quote(a)).collect::<Vec<_>>().join(" ")
}

/// `shell_join` 的逆运算：只认我们自己生成的写法（空格分隔；每个词是安全字符，或者若干段 `'…'` / `\'` 拼起来）。
/// 不认识的写法（管道、重定向、变量）返回 None，调用方应当把整行交给 shell 去运行。
pub fn shell_split(line: &str) -> Option<Vec<String>> {
    let mut out: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut have = false;
    let mut it = line.chars().peekable();
    while let Some(c) = it.next() {
        match c {
            ' ' => {
                if have {
                    out.push(std::mem::take(&mut cur));
                    have = false;
                }
            }
            '\'' => {
                have = true;
                loop {
                    match it.next()? {
                        '\'' => break,
                        ch => cur.push(ch),
                    }
                }
            }
            '\\' => {
                // 只允许 \' （shell_quote 在单引号里写 '\'' 时会用到）
                if it.next()? != '\'' {
                    return None;
                }
                cur.push('\'');
                have = true;
            }
            c if c.is_ascii_alphanumeric() || matches!(c, '_' | '@' | '%' | '+' | '=' | ':' | ',' | '.' | '/' | '-') => {
                cur.push(c);
                have = true;
            }
            _ => return None,
        }
    }
    if have {
        out.push(cur);
    }
    Some(out)
}

/// 一条历史记录（命令在哪里执行的、在哪个目录、什么命令）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryEntry {
    /// 毫秒时间戳。
    pub ts_ms: u64,
    /// `L` 在你的电脑上执行；`S` 在服务器上执行。
    pub place: char,
    pub cwd: String,
    /// 带引号的完整命令行（可以直接粘回 shell）。
    pub cmdline: String,
}

impl HistoryEntry {
    /// 一行文本：`时间戳\t位置\t目录\t命令行`。含制表符、换行等控制字符，或者太长的命令不记录（返回 None）。
    pub fn to_line(&self) -> Option<String> {
        let bad = |s: &str| s.chars().any(|c| c.is_control());
        if bad(&self.cwd) || bad(&self.cmdline) || self.cmdline.is_empty() || self.cmdline.len() > 4096 || self.cwd.len() > 1024 {
            return None;
        }
        Some(format!("{}\t{}\t{}\t{}", self.ts_ms, self.place, self.cwd, self.cmdline))
    }

    pub fn from_line(line: &str) -> Option<HistoryEntry> {
        let mut p = line.splitn(4, '\t');
        let ts_ms = p.next()?.parse().ok()?;
        let place = p.next()?.chars().next().filter(|c| *c == 'L' || *c == 'S')?;
        let cwd = p.next()?.to_string();
        let cmdline = p.next()?.to_string();
        if cmdline.is_empty() {
            return None;
        }
        Some(HistoryEntry { ts_ms, place, cwd, cmdline })
    }
}

// ------------------------------------------------------------------ 命令历史文件

/// 历史文件最多保留的条数：写入时发现文件过大，就只留最近这么多条。
pub const HISTORY_KEEP: usize = 2000;
const HISTORY_TRIM_BYTES: u64 = 512 * 1024;

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 追加一条记录（尽力而为：任何失败都忽略，记历史不能影响命令本身）。
pub fn history_append(path: &std::path::Path, place: char, cwd: &str, argv: &[String]) {
    use std::io::Write;
    let entry = HistoryEntry { ts_ms: now_ms(), place, cwd: cwd.to_string(), cmdline: shell_join(argv) };
    let Some(mut line) = entry.to_line() else { return };
    line.push('\n');
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    // 一次 write：多个进程同时追加时，每条记录都是完整的一行
    let ok = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .and_then(|mut f| f.write_all(line.as_bytes()))
        .is_ok();
    if ok && std::fs::metadata(path).map(|m| m.len() > HISTORY_TRIM_BYTES).unwrap_or(false) {
        history_trim(path, HISTORY_KEEP);
    }
}

/// 只保留最近 `keep` 条。
pub fn history_trim(path: &std::path::Path, keep: usize) {
    let Ok(text) = std::fs::read_to_string(path) else { return };
    let lines: Vec<&str> = text.lines().collect();
    if lines.len() <= keep {
        return;
    }
    let mut out = lines[lines.len() - keep..].join("\n");
    out.push('\n');
    let tmp = path.with_extension("tmp");
    if std::fs::write(&tmp, out).is_ok() {
        let _ = std::fs::rename(&tmp, path);
    }
}

/// 读出所有记录（按时间顺序，读不懂的行跳过）。
pub fn history_read(path: &std::path::Path) -> Vec<HistoryEntry> {
    std::fs::read_to_string(path)
        .map(|t| t.lines().filter_map(HistoryEntry::from_line).collect())
        .unwrap_or_default()
}

/// 把用户给的序号解析成下标：空 / `-1` / `!!` = 最后一条；`N` = 列表里显示的第 N 条（从 1 开始）；`-N` = 倒数第 N 条。
pub fn history_pick(len: usize, spec: &str) -> Option<usize> {
    if len == 0 {
        return None;
    }
    let s = spec.trim();
    if s.is_empty() || s == "!!" {
        return Some(len - 1);
    }
    if let Some(back) = s.strip_prefix('-') {
        let n: usize = back.parse().ok()?;
        return if n >= 1 && n <= len { Some(len - n) } else { None };
    }
    let n: usize = s.parse().ok()?;
    if n >= 1 && n <= len {
        Some(n - 1)
    } else {
        None
    }
}

fn age_text(now: u64, ts: u64) -> String {
    let s = now.saturating_sub(ts) / 1000;
    match s {
        0..=4 => "刚刚".to_string(),
        5..=59 => format!("{s} 秒前"),
        60..=3599 => format!("{} 分钟前", s / 60),
        3600..=86399 => format!("{} 小时前", s / 3600),
        _ => format!("{} 天前", s / 86400),
    }
}

/// 列出最近 `n` 条：`序号  多久以前  L|S  命令    # 目录`。序号是在整个历史里的位置，可以直接给 `again`。
pub fn history_format(entries: &[HistoryEntry], n: usize, now: u64) -> String {
    let start = entries.len().saturating_sub(n);
    let mut out = String::new();
    for (i, e) in entries.iter().enumerate().skip(start) {
        out.push_str(&format!("{:>5}  {:<8}  {}  {}    # {}\n", i + 1, age_text(now, e.ts_ms), e.place, e.cmdline, e.cwd));
    }
    out
}

pub fn history_now() -> u64 {
    now_ms()
}

// ------------------------------------------------------------------ 连接码

/// 默认端口（UDP）。服务器的 iroh 端点固定监听它，方便在防火墙上放行直连；两端都不需要公网 IP 也能连（走中继）。
pub const DEFAULT_PORT: u16 = 7000;

/// iroh 连接的应用层协议名（ALPN）。协议版本变了就要换，避免新旧两端在握手之后才发现不兼容。
pub const ALPN: &[u8] = b"rfs/8";

/// 连接码的前缀。连接码 = 前缀 + base32（小写，无填充）编码的 [`ConnectCode`] + 4 字节校验。
pub const CODE_PREFIX: &str = "rfs1";

/// 一次性配对口令的长度（字节）。
pub const TOKEN_LEN: usize = 16;

/// 连接码里写的中继。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RelayChoice {
    /// 用 iroh 官方的公共中继（并用它的 DNS 服务按公钥查找对方的最新地址）。
    Default,
    /// 自己部署的中继，例如 `https://relay.example.com`。
    Custom(String),
    /// 不用中继：只能直连（同一内网，或服务器有公网 IP 并放行了 UDP 端口）。
    Disabled,
}

/// 服务器打印、本地端粘贴的连接码里的内容。
/// 有了服务器的公钥，本地端只会连到持有对应私钥的服务器（相当于以前的 `--pin`，但不用另外传）；
/// 一次性口令让服务器确认“这是我允许的电脑”，第一次连上后服务器记住这台电脑的公钥，口令随即作废。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectCode {
    /// 服务器的公钥（iroh EndpointId）。
    pub server: [u8; 32],
    pub relay: RelayChoice,
    /// 服务器的直连地址（可以为空）。打洞和同一内网直连时用，地址变了也不要紧：iroh 会经中继重新发现。
    pub addrs: Vec<std::net::SocketAddr>,
    /// 一次性配对口令。只用于第一次连接；配对成功后服务器认的是这台电脑的公钥。
    pub token: Option<[u8; TOKEN_LEN]>,
    /// 服务器指定的名字（`rfs-mounter pair --name`），本地端没有用 `--name` 时用它。
    pub name: Option<String>,
}

const B32: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";

/// RFC 4648 base32，小写，不补 `=`。
pub fn base32_encode(data: &[u8]) -> String {
    let mut out = String::with_capacity((data.len() * 8 + 4) / 5);
    let (mut buf, mut bits) = (0u32, 0u32);
    for &b in data {
        buf = (buf << 8) | u32::from(b);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            out.push(B32[((buf >> bits) & 31) as usize] as char);
        }
    }
    if bits > 0 {
        out.push(B32[((buf << (5 - bits)) & 31) as usize] as char);
    }
    out
}

/// [`base32_encode`] 的逆运算，不区分大小写。
pub fn base32_decode(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(s.len() * 5 / 8);
    let (mut buf, mut bits) = (0u32, 0u32);
    for c in s.bytes() {
        let v = B32.iter().position(|x| *x == c.to_ascii_lowercase())? as u32;
        buf = (buf << 5) | v;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xff) as u8);
        }
    }
    // 多出来的位必须是 0，否则说明复制时多了或少了字符
    if bits >= 5 || (buf & ((1 << bits) - 1)) != 0 {
        return None;
    }
    Some(out)
}

fn code_opts() -> impl bincode::Options {
    use bincode::Options;
    bincode::DefaultOptions::new().with_limit(4096).reject_trailing_bytes()
}

fn code_checksum(bytes: &[u8]) -> [u8; 4] {
    let mut h: u32 = 0x811c_9dc5;
    for b in bytes {
        h ^= u32::from(*b);
        h = h.wrapping_mul(0x0100_0193);
    }
    h.to_be_bytes()
}

/// 把连接码编码成一行可以复制粘贴的文字：`rfs1` 开头，只含小写字母和数字。
pub fn encode_code(c: &ConnectCode) -> String {
    use bincode::Options;
    // 变长整数编码，让码尽量短
    let mut bytes = code_opts().serialize(c).expect("ConnectCode 序列化不会失败");
    let sum = code_checksum(&bytes);
    bytes.extend_from_slice(&sum);
    format!("{CODE_PREFIX}{}", base32_encode(&bytes))
}

/// 解析连接码。复制时混进来的空白和换行会被忽略；校验不对（少复制了字符）会给出明确提示。
pub fn decode_code(s: &str) -> std::result::Result<ConnectCode, String> {
    let t: String = s.chars().filter(|c| !c.is_whitespace()).collect();
    let body = match t.get(..CODE_PREFIX.len()) {
        Some(p) if p.eq_ignore_ascii_case(CODE_PREFIX) => &t[CODE_PREFIX.len()..],
        _ => return Err(format!("连接码要以 {CODE_PREFIX} 开头")),
    };
    if body.len() > 2048 {
        return Err("连接码太长".into());
    }
    let bytes = base32_decode(body).ok_or_else(|| "连接码里有不认识的字符，或者没有复制完整".to_string())?;
    if bytes.len() < 4 {
        return Err("连接码太短，可能没有复制完整".into());
    }
    let (data, sum) = bytes.split_at(bytes.len() - 4);
    if code_checksum(data) != sum {
        return Err("连接码校验不对，可能没有复制完整".into());
    }
    use bincode::Options;
    let c: ConnectCode = code_opts()
        .deserialize(data)
        .map_err(|_| "连接码内容无法解析（服务器和本地端的版本可能不一致）".to_string())?;
    if c.addrs.len() > 16 {
        return Err("连接码里的地址太多".into());
    }
    if let RelayChoice::Custom(u) = &c.relay {
        let ok = u.len() <= 256
            && (u.starts_with("https://") || u.starts_with("http://"))
            && !u.chars().any(|ch| ch.is_whitespace() || ch.is_control());
        if !ok {
            return Err("连接码里的中继地址不合法".into());
        }
    }
    if let Some(n) = &c.name {
        check_mount_name(n).map_err(|e| format!("连接码里的名字不合法：{e}"))?;
    }
    Ok(c)
}

/// 是直连地址（`rfs://…` 或 `主机:端口`，服务器用 `--quic` 启动时的方式），而不是 iroh 连接码。
pub fn is_quic_address(s: &str) -> bool {
    let t = s.trim();
    t.get(..6).map(|p| p.eq_ignore_ascii_case("rfs://")).unwrap_or(false)
        || t.parse::<std::net::SocketAddr>().is_ok()
        || t.rsplit_once(':').map(|(h, p)| !h.is_empty() && p.parse::<u16>().is_ok()).unwrap_or(false)
}

/// 32 字节的公钥写成 64 位十六进制（服务器的授权文件、日志里用）。
pub fn hex32(b: &[u8; 32]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// [`hex32`] 的逆运算。
pub fn parse_hex32(s: &str) -> Option<[u8; 32]> {
    let s = s.trim();
    if s.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, o) in out.iter_mut().enumerate() {
        *o = u8::from_str_radix(s.get(2 * i..2 * i + 2)?, 16).ok()?;
    }
    Some(out)
}

// ------------------------------------------------------------------ 直连地址（--quic）

/// 直连地址 `rfs://[名字@]主机[:端口][#指纹[.配对口令]]`（服务器用 `--quic` 启动时的连接方式，需要服务器有
/// 本地电脑能直接访问到的 UDP 端口）：把“连到哪、叫什么名字、怎么确认服务器是真的、凭什么第一次配对”合成一段，
/// 复制一次就够。`rfs-mounter --quic` 启动时打印它，`rfs-provider` 直接接受它。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RfsUrl {
    pub name: Option<String>,
    /// 主机名或 IP（IPv6 不带方括号）。
    pub host: String,
    pub port: u16,
    /// 服务器证书的 SHA-256 指纹，规范化成 64 位小写十六进制。
    pub pin: Option<String>,
    /// 一次性配对口令（第一次连接时用，配对成功后就作废）。
    pub token: Option<[u8; TOKEN_LEN]>,
}

/// 解析证书指纹：64 位十六进制，可以带 `sha256:` 前缀，也可以用冒号分隔（和 openssl 的输出一样）。
pub fn parse_pin(s: &str) -> std::result::Result<[u8; 32], String> {
    let t = s.trim();
    let t = t.strip_prefix("sha256:").or_else(|| t.strip_prefix("SHA256:")).unwrap_or(t);
    let hex: Vec<u8> = t.bytes().filter(|b| *b != b':').collect();
    if hex.len() != 64 {
        return Err(format!("指纹必须是 64 位十六进制（SHA-256），当前长度 {}", hex.len()));
    }
    let val = |c: u8| -> std::result::Result<u8, String> {
        match c {
            b'0'..=b'9' => Ok(c - b'0'),
            b'a'..=b'f' => Ok(c - b'a' + 10),
            b'A'..=b'F' => Ok(c - b'A' + 10),
            _ => Err("指纹里有非十六进制字符".to_string()),
        }
    };
    let mut out = [0u8; 32];
    for i in 0..32 {
        out[i] = val(hex[2 * i])? * 16 + val(hex[2 * i + 1])?;
    }
    Ok(out)
}

pub fn pin_to_hex(pin: &[u8; 32]) -> String {
    pin.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn parse_rfs_url(s: &str) -> std::result::Result<RfsUrl, String> {
    let t = s.trim();
    let rest = match t.get(..6) {
        Some(p) if p.eq_ignore_ascii_case("rfs://") => &t[6..],
        _ => return Err("连接地址要以 rfs:// 开头".into()),
    };
    // 指纹放在 # 后面（# 在单词中间，shell 不会把它当成注释）
    let (rest, frag) = match rest.split_once('#') {
        Some((r, f)) => (r, Some(f)),
        None => (rest, None),
    };
    let frag = frag.map(str::trim).filter(|f| !f.is_empty());
    // 指纹后面可以跟 “.配对口令”
    let (frag, token) = match frag.and_then(|f| f.rsplit_once('.')) {
        Some((p, t)) => (Some(p), Some(parse_token(t)?)),
        None => (frag, None),
    };
    let pin = match frag {
        Some(f) => Some(pin_to_hex(&parse_pin(f)?)),
        None => None,
    };
    if token.is_some() && pin.is_none() {
        return Err("连接地址里有配对口令却没有指纹".into());
    }
    let rest = rest.trim_end_matches('/');
    let (name, hostport) = match rest.split_once('@') {
        Some((n, h)) => {
            check_mount_name(n).map_err(|e| format!("连接地址里的名字 {n:?} 不合法：{e}"))?;
            (Some(n.to_string()), h)
        }
        None => (None, rest),
    };
    let bad_port = || format!("连接地址里的端口不合法：{hostport:?}");
    let (host, port) = if let Some(r) = hostport.strip_prefix('[') {
        // [IPv6]:端口
        let (h, after) = r.split_once(']').ok_or_else(|| "IPv6 地址缺少 ]".to_string())?;
        let port = match after.strip_prefix(':') {
            Some(p) => p.parse::<u16>().map_err(|_| bad_port())?,
            None if after.is_empty() => DEFAULT_PORT,
            None => return Err(bad_port()),
        };
        (h.to_string(), port)
    } else if hostport.matches(':').count() > 1 {
        return Err("IPv6 地址要写成 [::1]:7000 的形式".into());
    } else if let Some((h, p)) = hostport.split_once(':') {
        (h.to_string(), p.parse::<u16>().map_err(|_| bad_port())?)
    } else {
        (hostport.to_string(), DEFAULT_PORT)
    };
    let host_ok = !host.is_empty()
        && host.len() <= 253
        && host.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_' | ':'));
    if !host_ok {
        return Err(format!("连接地址里的主机 {host:?} 不合法"));
    }
    if port == 0 {
        return Err(bad_port());
    }
    Ok(RfsUrl { name, host, port, pin, token })
}

pub fn format_rfs_url(
    name: Option<&str>,
    host: &str,
    port: u16,
    pin_hex: &str,
    token: Option<&[u8; TOKEN_LEN]>,
) -> String {
    let h = if host.contains(':') { format!("[{host}]") } else { host.to_string() };
    let mut s = String::from("rfs://");
    if let Some(n) = name {
        s.push_str(n);
        s.push('@');
    }
    s.push_str(&h);
    s.push(':');
    s.push_str(&port.to_string());
    if !pin_hex.is_empty() {
        s.push('#');
        s.push_str(pin_hex);
        if let Some(t) = token {
            s.push('.');
            s.push_str(&t.iter().map(|b| format!("{b:02x}")).collect::<String>());
        }
    }
    s
}

/// 配对口令：32 位十六进制（16 字节）。
pub fn parse_token(s: &str) -> std::result::Result<[u8; TOKEN_LEN], String> {
    let s = s.trim();
    if s.len() != 2 * TOKEN_LEN {
        return Err("连接地址里的配对口令不完整，请重新复制".into());
    }
    let mut out = [0u8; TOKEN_LEN];
    for (i, o) in out.iter_mut().enumerate() {
        *o = s
            .get(2 * i..2 * i + 2)
            .and_then(|h| u8::from_str_radix(h, 16).ok())
            .ok_or_else(|| "连接地址里的配对口令不完整，请重新复制".to_string())?;
    }
    Ok(out)
}

/// `--exec-allow` 里表示“任何命令”的写法。
pub const EXEC_ANY: &str = "*";

/// `ExecOut::Fallback` 的原因：当前目录根本不在 rfs 挂载里。rfs-run 据此知道这条命令和 rfs 无关，不记进命令历史。
/// 其他原因（本地没开启、命令不在白名单、本地没有这个命令……）都表示“在挂载里、但留在服务器上运行”，会记成 S。
pub const FALLBACK_OUTSIDE: &str = "outside-mount";

/// 默认只在服务器上运行的命令（只有 `--exec-allow *` 时才起作用；明确列出的白名单不受影响）。
/// 原则：只放“这台服务器本身”才有意义的东西——
///   - 解释器和包装器（sh、bash、env、sudo、timeout、xargs ……）：它们自己留在服务器上，
///     它们接着启动的命令仍然会被单独判断，所以 `timeout 60 cargo test`、`bash -c "npm test"` 里的 cargo、npm 照样在本地跑；
///   - 没有伪终端就没法用的交互程序（vim、less、top、tmux ……）；
///   - 服务器的系统管理、进程、网络、身份信息（systemctl、apt、ps、kill、ip、hostname、whoami ……）；
///   - 远程登录（ssh、scp ……）和这套工具自己。
/// 其余一切——编译器、解释器、包管理器、git、grep、find、curl、测试框架、项目里的脚本——都在本地执行：
/// 文件就在本地，在本地跑既快又和你平时的环境一致，本地启动的服务（`npm run dev`）用 `curl localhost` 也能访问到。
/// 想增减：服务器上设环境变量 `RFS_SERVER_ONLY=a,b`（追加），你的电脑上用 `--exec-deny`（拒绝）。
pub const SERVER_ONLY_DEFAULT: &[&str] = &[
    // 解释器、包装器
    "sh", "bash", "zsh", "dash", "ash", "fish", "ksh", "mksh", "csh", "tcsh", "busybox", "login",
    "cmd", "powershell", "pwsh", "wsl", "explorer", "conhost",
    "env", "sudo", "su", "doas", "nohup", "timeout", "time", "nice", "ionice", "xargs", "setsid",
    "stdbuf", "watch", "chroot", "unshare", "nsenter", "script", "flock", "taskset", "strace",
    "ltrace",
    // 需要真正终端的交互程序
    "vi", "vim", "nvim", "nano", "emacs", "less", "more", "most", "man", "top", "htop", "btop",
    "tmux", "screen", "mc",
    // 系统管理
    "systemctl", "service", "journalctl", "apt", "apt-get", "apt-cache", "dpkg", "apk", "yum",
    "dnf", "rpm", "pacman", "snap", "mount", "umount", "fusermount", "fusermount3", "modprobe",
    "sysctl", "dmesg", "lsmod", "useradd", "userdel", "usermod", "groupadd", "passwd", "crontab",
    "shutdown", "reboot", "poweroff",
    // 进程、网络、这台机器的信息
    "ps", "pgrep", "pkill", "kill", "killall", "free", "uptime", "vmstat", "iostat", "lsof", "ss",
    "netstat", "ip", "ifconfig", "hostname", "hostnamectl", "uname", "whoami", "id", "who", "w",
    "last", "lscpu", "lsblk", "df",
    // 远程登录
    "ssh", "scp", "sftp", "ssh-add", "ssh-agent",
    // 这套工具自己
    "rfs-run", "rfs-mounter", "rfs-provider", "claude",
];

/// 这个命令是否属于“只在服务器上运行”（默认清单 + `extra`）。`name` 可以带路径，会先规范化。
pub fn is_server_only(name: &str, extra: &[String]) -> bool {
    let n = exec_cmd_name(name);
    SERVER_ONLY_DEFAULT.contains(&n.as_str()) || extra.iter().any(|e| exec_cmd_name(e) == n)
}

/// 白名单（或拒绝清单）里的一项：命令名，或者 `*`（仅白名单）。
pub fn check_exec_entry(name: &str) -> std::result::Result<(), String> {
    if name == EXEC_ANY {
        Ok(())
    } else {
        check_exec_cmd(name)
    }
}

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

/// 本地端是否允许执行 `arg0`。
///   - 白名单为空：不允许；
///   - 在 `deny` 里：不允许（即使白名单是 `*`）；
///   - 白名单含 `*`：允许，`arg0` 可以带路径（挂载目录里的程序）；
///   - 否则：只允许白名单里列出的命令，并且只能按名字启动，`./x`、`/bin/x` 这种带路径的不行。
pub fn exec_allowed(allow: &[String], deny: &[String], arg0: &str) -> bool {
    if allow.is_empty() || arg0.is_empty() {
        return false;
    }
    let any = allow.iter().any(|a| a == EXEC_ANY);
    if arg0.contains(['/', '\\']) && !any {
        return false;
    }
    let n = exec_cmd_name(arg0);
    if n.is_empty() || deny.iter().any(|d| exec_cmd_name(d) == n) {
        return false;
    }
    any || allow.iter().any(|a| exec_cmd_name(a) == n)
}

/// 服务器端判断“这条命令应不应该在本地执行”：本地端允许，并且（在 `*` 模式下）不属于只在服务器上运行的命令。
pub fn exec_routes_local(allow: &[String], deny: &[String], server_only_extra: &[String], arg0: &str) -> bool {
    if !exec_allowed(allow, deny, arg0) {
        return false;
    }
    let any = allow.iter().any(|a| a == EXEC_ANY);
    !(any && is_server_only(arg0, server_only_extra))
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
    read_frame_max(r, MAX_FRAME).await
}

/// 和 [`read_frame`] 一样，但帧长度上限由调用方指定（握手阶段用更小的上限）。
pub async fn read_frame_max<R, T>(r: &mut R, max: u32) -> Result<T>
where
    R: AsyncReadExt + Unpin,
    T: for<'de> Deserialize<'de>,
{
    let mut len = [0u8; 4];
    r.read_exact(&mut len).await?;
    let n = u32::from_be_bytes(len);
    if n > max {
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
            exec_deny: vec!["rm".into()],
            local_cmds: vec!["cargo".into(), "zig".into()],
            pair_token: Some([5u8; TOKEN_LEN]),
            watch: true,
            ignore: vec!["node_modules".into()],
            local_root: "/Users/coffee/proj".into(),
            local_win: false,
            local_dev: 1,
            local_ino: 2,
            mount_at: MountAt::Same,
        };
        let bytes = bincode::serialize(&h).unwrap();
        let back: Hello = bincode::deserialize(&bytes).unwrap();
        assert_eq!((back.version, back.applied_seq, back.mount.as_str()), (PROTO_VERSION, 7, "alice"));
        assert_eq!(back.exec_allow, vec!["cargo".to_string()]);
        assert_eq!(back.exec_deny, vec!["rm".to_string()]);
        assert_eq!(back.local_cmds.len(), 2);
        assert_eq!(back.pair_token, Some([5u8; TOKEN_LEN]));
        assert_eq!((back.local_root.as_str(), back.local_win, back.mount_at), ("/Users/coffee/proj", false, MountAt::Same));
    }

    #[test]
    fn mount_at_rules() {
        use MountAt::*;
        assert_eq!(MountAt::parse("auto"), Ok(Auto));
        assert_eq!(MountAt::parse(" SAME "), Ok(Same));
        assert_eq!(MountAt::parse("name"), Ok(Name));
        assert!(MountAt::parse("x").is_err());
        assert_eq!(MountAt::combine(Auto, Auto), Auto);
        assert_eq!(MountAt::combine(Same, Auto), Same);
        assert_eq!(MountAt::combine(Auto, Same), Same);
        assert_eq!(MountAt::combine(Name, Same), Name);
        assert_eq!(MountAt::combine(Same, Name), Name);
        assert_eq!(MountAt::default(), Auto);
    }

    #[test]
    fn exec_names() {
        assert_eq!(exec_cmd_name("cargo"), "cargo");
        assert_eq!(exec_cmd_name("Cargo.EXE"), "cargo");
        assert_eq!(exec_cmd_name("C:\\x\\npm.cmd"), "npm");
        assert_eq!(exec_cmd_name("/usr/bin/node"), "node");
        let allow = vec!["cargo".to_string(), "npm.cmd".to_string()];
        assert!(exec_allowed(&allow, &[], "cargo"));
        assert!(exec_allowed(&allow, &[], "npm"));
        assert!(exec_allowed(&allow, &[], "NPM.exe"));
        assert!(!exec_allowed(&allow, &[], "node"));
        // 明确列出的白名单：带路径一律不允许；空白名单一律不允许；拒绝清单优先
        assert!(!exec_allowed(&allow, &[], "./cargo"));
        assert!(!exec_allowed(&allow, &[], "/usr/bin/cargo"));
        assert!(!exec_allowed(&allow, &[], "..\\cargo"));
        assert!(!exec_allowed(&[], &[], "cargo"));
        assert!(!exec_allowed(&allow, &["cargo".to_string()], "cargo"));
        // `*`：任何命令，可以带路径，但 deny 仍然优先
        let any = vec!["*".to_string()];
        let deny = vec!["rm".to_string()];
        assert!(exec_allowed(&any, &deny, "zig"));
        assert!(exec_allowed(&any, &deny, "./gradlew"));
        assert!(exec_allowed(&any, &deny, "/srv/rfs/alice/target/debug/app"));
        assert!(!exec_allowed(&any, &deny, "rm"));
        assert!(!exec_allowed(&any, &deny, "/bin/RM.exe"));
        assert!(!exec_allowed(&any, &deny, "dir/"));
        // 服务器端路由：`*` 时 bash、ps 这类留在服务器；明确列出的白名单不受默认清单影响
        assert!(exec_routes_local(&any, &[], &[], "zig"));
        assert!(!exec_routes_local(&any, &[], &[], "bash"));
        assert!(!exec_routes_local(&any, &[], &[], "/usr/bin/ps"));
        assert!(!exec_routes_local(&any, &[], &["zig".to_string()], "zig"));
        assert!(exec_routes_local(&["bash".to_string()], &[], &[], "bash"));
        assert!(is_server_only("SSH.exe", &[]) && !is_server_only("cargo", &[]));
        assert!(check_exec_entry("*").is_ok() && check_exec_cmd("*").is_err());
        for ok in ["cargo", "g++", "python3.12", "dotnet"] {
            assert!(check_exec_cmd(ok).is_ok(), "{ok}");
        }
        for bad in ["", "-x", ".x", "a b", "a/b", "a;b", "中文"] {
            assert!(check_exec_cmd(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn history_file_roundtrip_pick_and_trim() {
        let dir = std::env::temp_dir().join(format!("rfs-hist-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let f = dir.join("sub").join("history");
        assert!(history_read(&f).is_empty());
        history_append(&f, 'L', "/mnt/rfs/a", &["cargo".into(), "build".into(), "--features".into(), "a b".into()]);
        history_append(&f, 'S', "/mnt/rfs/a", &["ls".into()]);
        history_append(&f, 'L', "/mnt/rfs/a", &["bad\nline".into()]); // 含换行：不记
        let all = history_read(&f);
        assert_eq!(all.len(), 2);
        assert_eq!((all[0].place, all[0].cmdline.as_str()), ('L', "cargo build --features 'a b'"));
        // 命令行能还原成原来的参数
        assert_eq!(shell_split(&all[0].cmdline).unwrap(), vec!["cargo", "build", "--features", "a b"]);
        // 序号
        assert_eq!(history_pick(2, ""), Some(1));
        assert_eq!(history_pick(2, "!!"), Some(1));
        assert_eq!(history_pick(2, "-1"), Some(1));
        assert_eq!(history_pick(2, "-2"), Some(0));
        assert_eq!(history_pick(2, "1"), Some(0));
        assert_eq!(history_pick(2, "2"), Some(1));
        for bad in ["0", "3", "-3", "-0", "x", "1.5"] {
            assert_eq!(history_pick(2, bad), None, "{bad}");
        }
        assert_eq!(history_pick(0, ""), None);
        // 显示：最近 n 条，序号是整体位置
        let text = history_format(&all, 1, all[1].ts_ms + 90_000);
        assert!(text.starts_with("    2  1 分钟前"), "{text}");
        assert!(text.contains("  S  ls    # /mnt/rfs/a"), "{text}");
        assert!(!text.contains("cargo"));
        // 条数大于历史总数时全部列出，序号仍是整体位置
        let all_text = history_format(&all, 100, all[1].ts_ms);
        assert!(all_text.lines().count() == 2 && all_text.contains("    1  ") && all_text.contains("刚刚"), "{all_text}");
        // 裁剪
        for i in 0..10 {
            history_append(&f, 'L', "/c", &["echo".into(), i.to_string()]);
        }
        history_trim(&f, 3);
        let kept = history_read(&f);
        assert_eq!(kept.len(), 3);
        assert_eq!(kept[2].cmdline, "echo 9");
        // 读不懂的行被跳过
        std::fs::write(&f, "garbage\n1\tL\t/c\tgood\n").unwrap();
        assert_eq!(history_read(&f).len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn shell_quoting_roundtrips() {
        let cases: Vec<Vec<&str>> = vec![
            vec!["cargo", "build", "--release"],
            vec!["echo", "hello world", "it's", "a\"b", "$HOME", "a;b", "", "中文"],
            vec!["./gradlew", "--tests=com.x.Y#z", "-Dfoo=bar baz"],
            vec!["''", "'", "\\", "a\\'b"],
        ];
        for c in cases {
            let argv: Vec<String> = c.iter().map(|s| s.to_string()).collect();
            let line = shell_join(&argv);
            assert_eq!(shell_split(&line), Some(argv.clone()), "{line}");
        }
        assert_eq!(shell_join(&["echo".into(), "a b".into()]), "echo 'a b'");
        assert_eq!(shell_quote("it's"), "'it'\\''s'");
        // 我们不认识的写法：交给 shell
        for line in ["a | b", "a > b", "echo $HOME", "a && b", "echo \"x\"", "a\\ b", "'unterminated"] {
            assert_eq!(shell_split(line), None, "{line}");
        }
        assert_eq!(shell_split(""), Some(vec![]));
        assert_eq!(shell_split("  a   b "), Some(vec!["a".to_string(), "b".to_string()]));
    }

    #[test]
    fn history_lines() {
        let e = HistoryEntry { ts_ms: 1700000000123, place: 'L', cwd: "/mnt/rfs/alice/sub".into(), cmdline: "cargo build 'a b'".into() };
        let line = e.to_line().unwrap();
        assert_eq!(line, "1700000000123\tL\t/mnt/rfs/alice/sub\tcargo build 'a b'");
        assert_eq!(HistoryEntry::from_line(&line), Some(e.clone()));
        // 命令行里允许出现制表符以外的任何字符，包括 `\t` 之后的内容原样保留
        let weird = HistoryEntry { cmdline: "echo 中文 'x y'".into(), ..e.clone() };
        assert_eq!(HistoryEntry::from_line(&weird.to_line().unwrap()), Some(weird));
        // 不记录：含换行/制表符/控制字符、空命令、过长
        for bad in [
            HistoryEntry { cmdline: "a\nb".into(), ..e.clone() },
            HistoryEntry { cmdline: "a\tb".into(), ..e.clone() },
            HistoryEntry { cwd: "/x\ny".into(), ..e.clone() },
            HistoryEntry { cmdline: String::new(), ..e.clone() },
            HistoryEntry { cmdline: "x".repeat(5000), ..e.clone() },
        ] {
            assert!(bad.to_line().is_none());
        }
        for bad in ["", "x", "1\tL\t/c", "abc\tL\t/c\tcmd", "1\tZ\t/c\tcmd", "1\tL\t/c\t"] {
            assert!(HistoryEntry::from_line(bad).is_none(), "{bad:?}");
        }
    }

    #[test]
    fn rfs_url_roundtrip_and_forms() {
        let pin = "ab".repeat(32);
        let u = parse_rfs_url(&format!("rfs://alice@example.com:7001#{pin}")).unwrap();
        assert_eq!(u.name.as_deref(), Some("alice"));
        assert_eq!((u.host.as_str(), u.port), ("example.com", 7001));
        assert_eq!(u.pin.as_deref(), Some(pin.as_str()));
        // 端口、名字、指纹都可以省略
        let u = parse_rfs_url("rfs://203.0.113.5").unwrap();
        assert_eq!((u.name, u.host.as_str(), u.port, u.pin, u.token), (None, "203.0.113.5", DEFAULT_PORT, None, None));
        // 大小写不敏感的前缀、结尾的斜杠、指纹带冒号或 sha256: 前缀
        let colon = (0..32).map(|_| "AB").collect::<Vec<_>>().join(":");
        let u = parse_rfs_url(&format!("RFS://h:9/#sha256:{colon}")).unwrap();
        assert_eq!((u.host.as_str(), u.port, u.pin.as_deref()), ("h", 9, Some(pin.as_str())));
        // IPv6
        let u = parse_rfs_url("rfs://bob@[2001:db8::1]:7000").unwrap();
        assert_eq!((u.host.as_str(), u.port), ("2001:db8::1", 7000));
        assert_eq!(parse_rfs_url("rfs://[::1]").unwrap().port, DEFAULT_PORT);
        // 生成再解析，得到同一个结果
        for (n, h, p) in [(Some("alice"), "example.com", 7000u16), (None, "::1", 9), (Some("a.b"), "10.0.0.2", 65535)] {
            let s = format_rfs_url(n, h, p, &pin, None);
            let u = parse_rfs_url(&s).unwrap();
            assert_eq!((u.name.as_deref(), u.host.as_str(), u.port), (n, h, p), "{s}");
            assert_eq!(u.pin.as_deref(), Some(pin.as_str()));
        }
        assert_eq!(format_rfs_url(None, "h", 7000, "", None), "rfs://h:7000");
        // 非法输入
        for bad in [
            "http://x", "rfs://", "rfs://:7000", "rfs://h:0", "rfs://h:99999", "rfs://h:abc",
            "rfs://::1:7000", "rfs://[::1", "rfs://-bad@h", "rfs://a b@h", "rfs://h#zz", "rfs://h#abcd", "rfs://h ost",
        ] {
            assert!(parse_rfs_url(bad).is_err(), "{bad:?}");
        }
        assert_eq!(pin_to_hex(&parse_pin(&pin).unwrap()), pin);
        // 配对口令跟在指纹后面
        let tok = [0x5au8; TOKEN_LEN];
        let s = format_rfs_url(Some("alice"), "h", 7000, &pin, Some(&tok));
        let u = parse_rfs_url(&s).unwrap();
        assert_eq!((u.pin.as_deref(), u.token), (Some(pin.as_str()), Some(tok)));
        assert!(parse_rfs_url(&format!("rfs://h#{pin}.abcd")).is_err());
        assert!(parse_rfs_url(&format!("rfs://h#.{}", "5a".repeat(16))).is_err());
    }

    #[test]
    fn connect_code_roundtrip() {
        let c = ConnectCode {
            server: [7u8; 32],
            relay: RelayChoice::Custom("https://relay.example.com".into()),
            addrs: vec!["203.0.113.5:7000".parse().unwrap(), "[2001:db8::1]:7000".parse().unwrap()],
            token: Some([9u8; TOKEN_LEN]),
            name: Some("alice".into()),
        };
        let s = encode_code(&c);
        assert!(s.starts_with(CODE_PREFIX), "{s}");
        // 只有字母和数字，复制粘贴不会被拆开
        assert!(s.chars().all(|ch| ch.is_ascii_alphanumeric()), "{s}");
        let back = decode_code(&s).unwrap();
        assert_eq!(back, c);
        // 前后空白、中间被终端折行插进去的换行、大小写混用，都不影响
        let messy = format!("  {}\n{}  ", &s[..20], s[20..].to_uppercase());
        assert_eq!(decode_code(&messy).unwrap(), c);
        // 最小的码：默认中继、没有地址、没有口令
        let m = ConnectCode { server: [1u8; 32], relay: RelayChoice::Default, addrs: vec![], token: None, name: None };
        assert_eq!(decode_code(&encode_code(&m)).unwrap(), m);
        assert!(encode_code(&m).len() < 80);
    }

    #[test]
    fn connect_code_rejects_damage() {
        let c = ConnectCode { server: [3u8; 32], relay: RelayChoice::Disabled, addrs: vec![], token: None, name: None };
        let s = encode_code(&c);
        // 改掉任意一个字符，校验和都能发现
        for i in CODE_PREFIX.len()..s.len() {
            let mut b: Vec<char> = s.chars().collect();
            b[i] = if b[i] == 'a' { 'b' } else { 'a' };
            let t: String = b.into_iter().collect();
            assert!(decode_code(&t).is_err(), "改了第 {i} 个字符还能解析：{t}");
        }
        assert!(decode_code(&s[..s.len() - 1]).is_err());
        assert!(decode_code("rfs1").is_err());
        assert!(decode_code("hello").is_err());
        assert!(decode_code(&format!("rfs1{}", "a".repeat(5000))).is_err());
        // 自定义中继必须是 http(s) 地址
        let bad = ConnectCode { relay: RelayChoice::Custom("ftp://x".into()), ..c.clone() };
        assert!(decode_code(&encode_code(&bad)).is_err());
        // 名字也要合法
        let bad = ConnectCode { name: Some("a b".into()), ..c };
        assert!(decode_code(&encode_code(&bad)).is_err());
    }

    #[test]
    fn base32_roundtrip() {
        for n in 0..40usize {
            let data: Vec<u8> = (0..n as u8).map(|x| x.wrapping_mul(37)).collect();
            let e = base32_encode(&data);
            assert_eq!(base32_decode(&e).unwrap(), data, "{n}");
        }
        assert!(base32_decode("0").is_none()); // 不在字母表里
    }

    #[test]
    fn quic_addresses_are_recognized() {
        for old in ["rfs://alice@example.com:7000#abcd", "RFS://h", "example.com:7000", "10.0.0.2:7000", "[::1]:7000"] {
            assert!(is_quic_address(old), "{old}");
        }
        let code = encode_code(&ConnectCode {
            server: [0u8; 32],
            relay: RelayChoice::Default,
            addrs: vec![],
            token: None,
            name: None,
        });
        for new in [code.as_str(), "/home/me/project", "."] {
            assert!(!is_quic_address(new), "{new}");
        }
    }

    #[test]
    fn hex32_roundtrip() {
        let k = [0xabu8; 32];
        assert_eq!(parse_hex32(&hex32(&k)).unwrap(), k);
        assert!(parse_hex32("abcd").is_none());
        assert!(parse_hex32(&"zz".repeat(32)).is_none());
    }

    #[tokio::test]
    async fn hello_frame_limit() {
        let (mut a, mut b) = tokio::io::duplex(1 << 20);
        let big = vec![0u8; 4096];
        write_frame(&mut a, &big).await.unwrap();
        let r: Result<Vec<u8>> = read_frame_max(&mut b, 1024).await;
        assert!(r.is_err());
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

    #[test]
    fn ignore_rules_match_components_anchors_and_globs() {
        let r = IgnoreRules::new(&["node_modules", ".git/objects", "/build", "*.tmp", "", "../x", "a\\b"]);
        assert!(r.matches("/node_modules"));
        assert!(r.matches("/web/node_modules/react/index.js"));
        assert!(!r.matches("/node_modules_x"));
        assert!(r.matches("/.git/objects/ab/cdef"));
        assert!(r.matches("/sub/.git/objects"));
        assert!(!r.matches("/.git/index"));
        assert!(!r.matches("/objects"));
        assert!(r.matches("/build/out"));
        assert!(!r.matches("/src/build"));
        assert!(r.matches("/a/b.tmp"));
        assert!(!r.matches("/"));
        assert_eq!(IgnoreRules::new(&["", "../x", "a\\b"]), IgnoreRules::default());
        let d = IgnoreRules::new(DEFAULT_IGNORE);
        assert!(d.matches("/target/debug/app") && d.matches("/x/__pycache__/m.pyc") && !d.matches("/src/main.rs"));
        assert!(glob_match("a*c", "abbbc") && glob_match("*", "") && !glob_match("a*c", "abd"));
    }
}
