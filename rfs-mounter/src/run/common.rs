//! rfs-run 里与平台无关的部分：和 rfs-mounter 的会话、环境变量收集、setup 的参数解析。

use anyhow::{anyhow, Result};
use rfs_proto::{
    history_append, history_format, history_now, history_pick, history_read, read_frame, shell_split, write_frame,
    ExecIn, ExecOut, ExecSignal, HistoryEntry, ShimRequest, EXEC_CHUNK, EXEC_ENV_DEFAULT, FALLBACK_OUTSIDE,
    PROTO_VERSION,
};
use std::ffi::OsString;
use std::io::IsTerminal;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;

/// 要传给本地命令的环境变量（本地端还会再按白名单过滤一遍）。
pub fn collect_env() -> Vec<(String, String)> {
    let mut v: Vec<(String, String)> = Vec::new();
    for k in EXEC_ENV_DEFAULT {
        if let Ok(val) = std::env::var(k) {
            v.push((k.to_string(), val));
        }
    }
    if let Ok(extra) = std::env::var("RFS_RUN_ENV") {
        for k in extra.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            if let Ok(val) = std::env::var(k) {
                v.push((k.to_string(), val));
            }
        }
    }
    // 你在终端里敲命令时，本地命令的输出是管道，工具默认会关掉颜色：这里替你打开
    if std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none() {
        for (k, val) in [("CARGO_TERM_COLOR", "always"), ("FORCE_COLOR", "1"), ("CLICOLOR_FORCE", "1")] {
            if !v.iter().any(|(kk, _)| kk == k) {
                v.push((k.to_string(), val.to_string()));
            }
        }
    }
    v
}

/// 一次会话的结果。
pub enum Remote {
    /// 命令已在你的电脑上执行完，退出码。
    Done(i32),
    /// 不走本地，请在服务器上照常运行。`in_mount`：当前目录确实在 rfs 挂载里（只是这条命令留在服务器上）。
    Fallback { in_mount: bool },
}

// ------------------------------------------------------------------ 命令历史

/// 历史文件：`RFS_HISTORY_FILE`，默认 `~/.rfs/history`（Windows 是 `%USERPROFILE%\.rfs\history`）。`RFS_HISTORY=0` 关闭记录。
pub fn history_file() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("RFS_HISTORY_FILE") {
        return Some(PathBuf::from(p));
    }
    if std::env::var("RFS_HISTORY").map(|v| v == "0").unwrap_or(false) {
        return None;
    }
    let vars = if cfg!(windows) { ["USERPROFILE", "HOME"] } else { ["HOME", "USERPROFILE"] };
    let home = vars.iter().find_map(|v| std::env::var_os(v))?;
    Some(PathBuf::from(home).join(".rfs").join("history"))
}

/// 记一条命令历史（`L` 在你的电脑上执行，`S` 在服务器上执行）。尽力而为，永远不会影响命令本身。
pub fn record(place: char, cwd: &str, argv: &[String]) {
    if std::env::var("RFS_HISTORY").map(|v| v == "0").unwrap_or(false) {
        return;
    }
    if let Some(f) = history_file() {
        history_append(&f, place, cwd, argv);
    }
}

/// 历史里显示的命令：在当前目录里的程序写成 `./相对路径`，其他保持原样。
#[cfg_attr(windows, allow(dead_code))] // Windows 版按名字记录，不需要它
pub fn display_argv(cwd: &str, argv0: &str, args: &[String]) -> Vec<String> {
    // 当前目录未知（空）时不能当成前缀：否则任何绝对路径都会被写成 ./...
    let under_cwd = if cwd.is_empty() { None } else { argv0.strip_prefix(cwd).and_then(|r| r.strip_prefix('/')) };
    let first = match under_cwd {
        Some(rest) if !rest.is_empty() => format!("./{rest}"),
        _ => short_name(argv0, std::env::var_os("PATH").as_deref()).unwrap_or_else(|| argv0.to_string()),
    };
    let mut v = vec![first];
    v.extend(args.iter().cloned());
    v
}

/// shell 按 PATH 找到命令后，启动的是完整路径（/usr/bin/grep）。如果按名字在 PATH 里查找找到的正是这个文件，
/// 历史里就写成用户敲的名字（grep），重新运行时也照样按名字查找。
fn short_name(argv0: &str, path: Option<&std::ffi::OsStr>) -> Option<String> {
    if !argv0.starts_with('/') {
        return None;
    }
    let p = std::path::Path::new(argv0);
    let name = p.file_name()?.to_str()?;
    for dir in std::env::split_paths(path?) {
        let cand = dir.join(name);
        if cand.is_file() {
            return (cand == p).then(|| name.to_string());
        }
    }
    None
}

/// `rfs-run history [N]`：列出最近 N 条（默认 30）。
pub fn history_main(args: &[OsString]) -> i32 {
    let n = match args.first().map(|a| a.to_string_lossy().into_owned()) {
        None => 30,
        Some(s) => match s.parse::<usize>() {
            Ok(n) if n > 0 => n,
            _ => {
                eprintln!("用法：rfs-run history [条数]");
                return 2;
            }
        },
    };
    let Some(f) = history_file() else {
        eprintln!("命令历史已关闭（RFS_HISTORY=0）。");
        return 0;
    };
    let entries = history_read(&f);
    if entries.is_empty() {
        println!("还没有命令历史（{}）。", f.display());
        return 0;
    }
    print!("{}", history_format(&entries, n, history_now()));
    println!("（L = 在你的电脑上执行，S = 在服务器上执行；重新运行：rfs-run again [序号]，或者在终端里按 ↑）");
    0
}

/// `rfs-run again [序号]` 要重新运行的那一条。
pub struct Again {
    pub index: usize,
    pub cmdline: String,
    pub cwd: String,
    /// 能还原成参数列表就是 Some；命令行里有我们不认识的写法时是 None，由调用方交给 shell。
    pub argv: Option<Vec<String>>,
}

pub fn find_again(spec: &str) -> std::result::Result<Again, String> {
    let f = history_file().ok_or_else(|| "命令历史已关闭（RFS_HISTORY=0）".to_string())?;
    let entries: Vec<HistoryEntry> = history_read(&f);
    let i = history_pick(entries.len(), spec).ok_or_else(|| {
        format!("没有这一条历史（共 {} 条）。先用 rfs-run history 看看序号。", entries.len())
    })?;
    let e = &entries[i];
    Ok(Again { index: i + 1, cmdline: e.cmdline.clone(), cwd: e.cwd.clone(), argv: shell_split(&e.cmdline) })
}

/// 和 rfs-mounter 的一次会话（`stream` 是已经连上的 unix socket 或命名管道）。
/// `spawn_signals` 由各平台实现：监听 Ctrl-C 等信号，把它们作为 `ExecIn::Signal` 发进通道。
///
/// `on_accepted` 在 rfs-mounter 确认“命令会在本地执行”时调用一次（用来记命令历史，这样长时间运行的命令一开始就在历史里）。
pub async fn session<S>(
    stream: S,
    name: &str,
    args: Vec<String>,
    cwd: String,
    spawn_signals: fn(mpsc::UnboundedSender<ExecIn>),
    on_accepted: impl FnOnce(),
) -> Result<Remote>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (mut sr, mut sw) = tokio::io::split(stream);
    let mut argv = vec![name.to_string()];
    argv.extend(args);
    let req = ShimRequest { version: PROTO_VERSION, cwd, argv, env: collect_env() };
    let out = Remote::Fallback { in_mount: false };
    if write_frame(&mut sw, &req).await.is_err() {
        return Ok(out);
    }

    // 第一条消息一定是 Accepted（已接手）或 Fallback（不走本地）。
    // 在收到 Accepted 之前不碰 stdin，免得退回服务器时把输入吃掉。
    let first: ExecOut = match tokio::time::timeout(Duration::from_secs(20), read_frame(&mut sr)).await {
        Ok(Ok(m)) => m,
        _ => return Ok(out),
    };
    match first {
        ExecOut::Accepted => on_accepted(),
        ExecOut::Fallback(reason) => return Ok(Remote::Fallback { in_mount: reason != FALLBACK_OUTSIDE }),
        ExecOut::Error(msg) => {
            eprintln!("rfs: {msg}");
            return Ok(Remote::Done(1));
        }
        _ => return Err(anyhow!("收到意料之外的消息，rfs-run 与 rfs-mounter 的版本可能不一致")),
    }

    // 所有要发给本地电脑的消息（stdin、信号）汇到一个写任务
    let (wtx, mut wrx) = mpsc::unbounded_channel::<ExecIn>();
    tokio::spawn(async move {
        while let Some(m) = wrx.recv().await {
            if write_frame(&mut sw, &m).await.is_err() {
                break;
            }
        }
    });

    // stdin
    {
        let wtx = wtx.clone();
        tokio::spawn(async move {
            let mut si = tokio::io::stdin();
            let mut buf = vec![0u8; EXEC_CHUNK];
            loop {
                match si.read(&mut buf).await {
                    Ok(0) | Err(_) => {
                        let _ = wtx.send(ExecIn::StdinEof);
                        break;
                    }
                    Ok(n) => {
                        if wtx.send(ExecIn::Stdin(buf[..n].to_vec())).is_err() {
                            break;
                        }
                    }
                }
            }
        });
    }

    // Ctrl-C / kill：由各平台转发给本地的命令
    spawn_signals(wtx.clone());

    let mut so = tokio::io::stdout();
    let mut se = tokio::io::stderr();
    let mut told_stop = false;
    loop {
        let m: ExecOut = match read_frame(&mut sr).await {
            Ok(m) => m,
            Err(_) => {
                eprintln!("rfs: 与 rfs-mounter 的连接中断，命令可能没有执行完");
                return Ok(Remote::Done(1));
            }
        };
        match m {
            ExecOut::Stdout(d) => {
                let failed = so.write_all(&d).await.is_err() | so.flush().await.is_err();
                if failed && !told_stop {
                    // 下游关了（比如 `| head`）：让本地的命令也停下来
                    told_stop = true;
                    let _ = wtx.send(ExecIn::Signal(ExecSignal::Int));
                }
            }
            ExecOut::Stderr(d) => {
                let _ = se.write_all(&d).await;
                let _ = se.flush().await;
            }
            ExecOut::Exit(c) => return Ok(Remote::Done(c)),
            ExecOut::Error(msg) => {
                eprintln!("rfs: {msg}");
                return Ok(Remote::Done(1));
            }
            ExecOut::Accepted | ExecOut::Fallback(_) => {}
        }
    }
}

// ------------------------------------------------------------------ setup 的参数

pub struct SetupArgs {
    pub dir: PathBuf,
    pub cmds: Vec<String>,
    /// 是否修改 PATH（Linux：shell 配置文件；Windows：环境变量）。
    pub rc: bool,
    /// Linux / macOS：rfs 挂载根目录（要拦截的目录）。不给就从 rfs-mounter 记下的文件里读。Windows 上不用。
    #[cfg_attr(windows, allow(dead_code))]
    pub mount_root: Option<PathBuf>,
    /// Linux / macOS：是否启用“钩子”（Linux 的 LD_PRELOAD、macOS 的 DYLD_INSERT_LIBRARIES），拦截该目录里启动的任何程序。
    #[cfg_attr(windows, allow(dead_code))]
    pub hook: bool,
    /// `--auto`：rfs-mounter 在第一个开启了命令执行的本地端连上来时自动调用。内容和上次一样就什么都不做；
    /// 你运行过 `rfs-run remove` 的话也不做（手动 `rfs-run setup` 会恢复自动设置）。
    pub auto: bool,
}

/// 解析 `rfs-run setup` 的参数。`default_cmds` 是默认代理的命令，`default_dir` 是各平台的默认目录。
/// `default_cmds`：加了 `--proxies` 时建立代理的那份常用命令清单（默认不建立任何代理）；`hook_default`：不写 `--hook`/`--no-hook` 时是否启用钩子。
pub fn parse_setup(
    args: &[OsString],
    default_cmds: &[&str],
    default_dir: impl FnOnce() -> Result<PathBuf>,
    hook_default: bool,
    usage: &str,
) -> Result<SetupArgs> {
    let mut dir: Option<PathBuf> = None;
    let mut add: Vec<String> = Vec::new();
    let mut only: Option<Vec<String>> = None;
    let mut rc = true;
    let mut mount_root: Option<PathBuf> = None;
    let mut hook = hook_default;
    let mut proxies = false;
    let mut auto = false;
    let split = |v: &str| -> Vec<String> {
        v.split(',').map(str::trim).filter(|s| !s.is_empty()).map(String::from).collect()
    };
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let a = a.to_string_lossy().into_owned();
        let value = |it: &mut std::slice::Iter<OsString>| -> Result<String> {
            it.next()
                .map(|v| v.to_string_lossy().into_owned())
                .ok_or_else(|| anyhow!("{a} 后面需要一个值"))
        };
        match a.as_str() {
            "--dir" => dir = Some(PathBuf::from(value(&mut it)?)),
            "--add" => add.extend(split(&value(&mut it)?)),
            "--only" => only = Some(split(&value(&mut it)?)),
            "--no-rc" | "--no-path" => rc = false,
            "--mount-root" => mount_root = Some(PathBuf::from(value(&mut it)?)),
            "--no-hook" => hook = false,
            "--hook" => hook = true,
            "--proxies" => proxies = true,
            "--auto" => auto = true,
            other => return Err(anyhow!("不认识的参数 {other}\n{usage}")),
        }
    }
    // 默认不建立任何固定的代理（钩子和 command_not_found 已经覆盖了任意命令）；--proxies 加上常用命令清单，--only 只要指定的
    let mut cmds: Vec<String> = match only {
        Some(o) => o,
        None if proxies => default_cmds.iter().map(|s| s.to_string()).collect(),
        None => Vec::new(),
    };
    cmds.extend(add);
    cmds.sort();
    cmds.dedup();
    for c in &cmds {
        rfs_proto::check_exec_cmd(c).map_err(|e| anyhow!("命令名 {c:?} 不合法：{e}"))?;
        if c == "rfs-run" {
            return Err(anyhow!("不能代理 rfs-run 自己"));
        }
    }
    let dir = match dir {
        Some(d) => d,
        None => default_dir()?,
    };
    Ok(SetupArgs { dir, cmds, rc, mount_root, hook, auto })
}

// ------------------------------------------------------------------ 自动设置的记录

/// `~/.rfs`（Windows 是 `%USERPROFILE%\.rfs`）。
pub fn rfs_home() -> Result<PathBuf> {
    let vars = if cfg!(windows) { ["USERPROFILE", "HOME"] } else { ["HOME", "USERPROFILE"] };
    let home = vars.iter().find_map(|v| std::env::var_os(v)).ok_or_else(|| anyhow!("找不到用户主目录"))?;
    Ok(PathBuf::from(home).join(".rfs"))
}

/// 上一次设置的内容摘要：内容没变（同一个版本的 rfs-run、同样的目录和选项）时，`setup --auto` 不用再做一遍。
const STAMP: &str = "setup.stamp";
/// `rfs-run remove` 留下的标记：你明确撤销过，rfs-mounter 就不再自动设置。
const OPT_OUT: &str = "no-auto-setup";

/// 把这些内容压成一个摘要（FNV-1a，只用来判断“有没有变化”，不涉及安全）。
pub fn digest(parts: &[&[u8]]) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for p in parts {
        for b in p.iter().chain(std::iter::once(&0xffu8)) {
            h ^= u64::from(*b);
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    format!("{h:016x}")
}

/// 这份 rfs-run 自身的标识：版本 + 文件大小 + 修改时间（升级或重新编译后就不同）。
pub fn self_identity() -> String {
    let md = std::env::current_exe().and_then(std::fs::metadata);
    let (len, mtime) = match md {
        Ok(m) => (
            m.len(),
            m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs()).unwrap_or(0),
        ),
        Err(_) => (0, 0),
    };
    format!("{}:{len}:{mtime}", env!("CARGO_PKG_VERSION"))
}

pub fn stamp_matches(want: &str) -> bool {
    rfs_home()
        .ok()
        .and_then(|d| std::fs::read_to_string(d.join(STAMP)).ok())
        .map(|s| s.trim() == want)
        .unwrap_or(false)
}

pub fn write_stamp(want: &str) {
    if let Ok(d) = rfs_home() {
        let _ = std::fs::create_dir_all(&d);
        let _ = std::fs::write(d.join(STAMP), want);
    }
}

/// `remove`：删掉记录，并记下“不要再自动设置”；`opt_out = false`（手动 setup）：清掉这个标记。
pub fn set_opt_out(opt_out: bool) {
    let Ok(d) = rfs_home() else { return };
    let _ = std::fs::remove_file(d.join(STAMP));
    if opt_out {
        let _ = std::fs::create_dir_all(&d);
        let _ = std::fs::write(
            d.join(OPT_OUT),
            "你运行过 rfs-run remove，所以 rfs-mounter 不再自动设置。手动运行 rfs-mounter run setup 会删掉这个文件并恢复。\n",
        );
    } else {
        let _ = std::fs::remove_file(d.join(OPT_OUT));
    }
}

pub fn opted_out() -> bool {
    rfs_home().map(|d| d.join(OPT_OUT).exists()).unwrap_or(false)
}

// ------------------------------------------------------------------ 路径

/// 把路径变成绝对路径并去掉 `.` 和 `..`（只做字符串层面的处理，不解析符号链接）。两个平台通用：
/// Linux 上 `./gradlew` → `/srv/rfs/alice/gradlew`，Windows 上 `.\app.exe` → `X:\app.exe`。
pub fn abs_lexical(cwd: &Path, file: &str) -> String {
    let p = cwd.join(file);
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out.to_string_lossy().into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn programs_found_on_path_are_shown_by_name() {
        let dir = std::env::temp_dir().join(format!("rfs-shortname-{}", std::process::id()));
        let other = dir.join("other");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(dir.join("tool"), b"").unwrap();
        std::fs::write(other.join("tool"), b"").unwrap();
        let path = std::env::join_paths([&dir, &other]).unwrap();
        let first = dir.join("tool").display().to_string();
        let second = other.join("tool").display().to_string();
        assert_eq!(short_name(&first, Some(&path)).as_deref(), Some("tool"));
        // PATH 里排在前面的是另一个同名程序：按名字运行会运行错的，保留完整路径
        assert_eq!(short_name(&second, Some(&path)), None);
        assert_eq!(short_name("./tool", Some(&path)), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
