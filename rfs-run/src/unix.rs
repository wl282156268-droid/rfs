//! rfs-run 的实现（Unix）。

use anyhow::{anyhow, Result};
use rfs_proto::{
    read_frame, write_frame, ExecIn, ExecOut, ExecSignal, ShimRequest, EXEC_CHUNK, EXEC_ENV_DEFAULT,
    PROTO_VERSION,
};
use std::ffi::OsString;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::signal::unix::{signal, SignalKind};
use tokio::sync::mpsc;

/// `rfs-run setup` 默认为这些命令建立代理。你可以用 `--add` 追加（比如 git），用 `--only` 整个替换。
/// 在服务器上、挂载目录之外，这些命令都会直接转去运行真正的命令，不受影响。
const DEFAULT_CMDS: &[&str] = &[
    // Rust
    "cargo", "rustc",
    // Node.js
    "node", "npm", "npx", "yarn", "pnpm", "bun", "deno", "tsc",
    // Python
    "python", "python3", "pip", "pip3", "pytest", "uv", "poetry",
    // .NET / Go / Java
    "dotnet", "go", "java", "javac", "mvn", "gradle",
    // C / C++
    "make", "cmake", "ninja", "gcc", "g++", "cc", "c++", "clang", "clang++",
];

const USAGE: &str = "\
rfs-run —— 把服务器上的命令交给你的电脑执行

用法：
  rfs-run setup [--dir 目录] [--add a,b] [--only a,b] [--no-rc]
        一次性设置：为 cargo、npm、dotnet ... 建立代理。目录默认：root 用 /usr/local/bin
        （本来就排在系统目录之前，不需要改任何配置，VS Code / Claude Code 从哪里启动都生效），
        普通用户用 ~/.rfs/bin，并把它加到 PATH 的最前面（写进 ~/.profile、~/.bashrc、~/.zshrc 里已有的那些）。
        --add 追加命令（例如 git），--only 只代理你指定的命令，--no-rc 不修改 shell 配置文件。
  rfs-run remove [--dir 目录]     撤销 setup
  rfs-run doctor                  检查当前环境：socket、PATH、当前目录是否在挂载里
  rfs-run [--] <命令> [参数...]    显式地让一条命令在你的电脑上执行

设置之后不需要再做任何事：在 rfs 挂载目录里直接敲 cargo build、npm test 即可。
环境变量：RFS_EXEC_SOCK 指定 rfs-mounter 的本机 socket；RFS_RUN_BYPASS=1 强制在服务器上运行；
          RFS_RUN_ENV=A,B 额外把这些环境变量传给本地命令（本地端要用 --exec-env 放行）。";

pub fn main() {
    let args: Vec<OsString> = std::env::args_os().collect();
    let invoked = args
        .first()
        .map(|a| base_name(a))
        .unwrap_or_else(|| "rfs-run".to_string());

    // 以别的名字被调用（比如符号链接 cargo -> rfs-run）：它就是那条命令的代理
    if invoked != "rfs-run" {
        std::process::exit(run_command(&invoked, args[1..].to_vec()));
    }

    let code = match args.get(1).and_then(|a| a.to_str()) {
        None | Some("-h") | Some("--help") | Some("help") => {
            println!("{USAGE}");
            0
        }
        Some("setup") => report(setup(&args[2..])),
        Some("remove") => report(remove(&args[2..])),
        Some("doctor") => doctor(),
        Some("--") => match args.get(2) {
            Some(cmd) => run_command(&base_or_path(cmd), args[3..].to_vec()),
            None => {
                eprintln!("{USAGE}");
                2
            }
        },
        Some(_) => run_command(&base_or_path(&args[1]), args[2..].to_vec()),
    };
    std::process::exit(code);
}

fn report(r: Result<()>) -> i32 {
    match r {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("rfs-run: {e:#}");
            1
        }
    }
}

fn base_name(a: &OsString) -> String {
    Path::new(a)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// 显式调用时，带斜杠的当成路径原样用；否则按名字。
fn base_or_path(a: &OsString) -> String {
    let s = a.to_string_lossy().into_owned();
    if s.contains('/') {
        s
    } else {
        base_name(a)
    }
}

fn is_tty(fd: i32) -> bool {
    unsafe { libc::isatty(fd) == 1 }
}

// ------------------------------------------------------------------ 运行命令

fn run_command(name: &str, args: Vec<OsString>) -> i32 {
    if std::env::var_os("RFS_RUN_BYPASS").is_some() {
        return exec_real(name, &args);
    }
    // 参数不是合法 UTF-8、或者是不带参数的交互式 REPL（没有伪终端，远程跑会很难用）：直接在服务器上运行
    let sargs: Option<Vec<String>> = args.iter().map(|a| a.to_str().map(String::from)).collect();
    if let Some(sargs) = sargs {
        let bare_repl = sargs.is_empty() && is_tty(0);
        if !bare_repl && !name.contains('/') {
            let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                Ok(rt) => rt,
                Err(_) => return exec_real(name, &args),
            };
            let res = rt.block_on(remote(name, sargs));
            // 不能直接丢弃运行时：它会等待还卡在读 stdin 的阻塞线程，命令明明结束了却退不出来
            rt.shutdown_background();
            match res {
                Ok(Some(code)) => return code,
                Ok(None) => {} // 不走本地：往下在服务器上运行
                Err(e) => {
                    eprintln!("rfs: {e:#}");
                    return 1;
                }
            }
        }
    }
    exec_real(name, &args)
}

/// 本机 socket 的候选路径：`RFS_EXEC_SOCK`；否则先找自己用户 id 的，再找 root 的（rfs-mounter 以 root 运行时）。
fn socket_candidates() -> Vec<PathBuf> {
    if let Some(p) = std::env::var_os("RFS_EXEC_SOCK") {
        return vec![PathBuf::from(p)];
    }
    let me = unsafe { libc::geteuid() };
    let mut v = vec![PathBuf::from(format!("/tmp/rfs-exec-{me}.sock"))];
    if me != 0 {
        v.push(PathBuf::from("/tmp/rfs-exec-0.sock"));
    }
    v
}

/// 只信任 socket、并且属于自己或 root 的文件：/tmp 里别的用户抢先建一个同名 socket，就能偷看你的命令行和输出。
fn socket_trusted(p: &Path) -> bool {
    let me = unsafe { libc::geteuid() };
    match std::fs::symlink_metadata(p) {
        Ok(md) => md.file_type().is_socket() && (md.uid() == me || md.uid() == 0),
        Err(_) => false,
    }
}

fn find_socket() -> Option<PathBuf> {
    socket_candidates().into_iter().find(|p| socket_trusted(p))
}

fn collect_env() -> Vec<(String, String)> {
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
    if is_tty(1) && std::env::var_os("NO_COLOR").is_none() {
        for (k, val) in [("CARGO_TERM_COLOR", "always"), ("FORCE_COLOR", "1"), ("CLICOLOR_FORCE", "1")] {
            if !v.iter().any(|(kk, _)| kk == k) {
                v.push((k.to_string(), val.to_string()));
            }
        }
    }
    v
}

/// 返回 `Ok(Some(退出码))`：命令已在本地执行完；`Ok(None)`：不走本地，请在服务器上照常运行。
async fn remote(name: &str, args: Vec<String>) -> Result<Option<i32>> {
    let Some(sock_path) = find_socket() else {
        return Ok(None);
    };
    let stream = match UnixStream::connect(&sock_path).await {
        Ok(s) => s,
        Err(_) => return Ok(None),
    };
    let cwd = match std::env::current_dir().ok().and_then(|c| c.to_str().map(String::from)) {
        Some(c) => c,
        None => return Ok(None),
    };
    let (mut sr, mut sw) = stream.into_split();
    let mut argv = vec![name.to_string()];
    argv.extend(args);
    let req = ShimRequest { version: PROTO_VERSION, cwd, argv, env: collect_env() };
    if write_frame(&mut sw, &req).await.is_err() {
        return Ok(None);
    }

    // 第一条消息一定是 Accepted（已接手）或 Fallback（不走本地）。
    // 在收到 Accepted 之前不碰 stdin，免得退回服务器时把输入吃掉。
    let first: ExecOut = match tokio::time::timeout(Duration::from_secs(20), read_frame(&mut sr)).await {
        Ok(Ok(m)) => m,
        _ => return Ok(None),
    };
    match first {
        ExecOut::Accepted => {}
        ExecOut::Fallback(_) => return Ok(None),
        ExecOut::Error(msg) => {
            eprintln!("rfs: {msg}");
            return Ok(Some(1));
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

    // Ctrl-C / kill：转发给本地的命令。连按三次 Ctrl-C 直接放弃等待。
    {
        let wtx = wtx.clone();
        tokio::spawn(async move {
            let (Ok(mut int), Ok(mut term), Ok(mut hup)) = (
                signal(SignalKind::interrupt()),
                signal(SignalKind::terminate()),
                signal(SignalKind::hangup()),
            ) else {
                return;
            };
            let mut count = 0;
            loop {
                let sig = tokio::select! {
                    _ = int.recv() => {
                        count += 1;
                        if count >= 3 {
                            std::process::exit(130);
                        }
                        if count == 1 { ExecSignal::Int } else { ExecSignal::Term }
                    }
                    _ = term.recv() => ExecSignal::Term,
                    _ = hup.recv() => ExecSignal::Term,
                };
                let _ = wtx.send(ExecIn::Signal(sig));
            }
        });
    }

    let mut so = tokio::io::stdout();
    let mut se = tokio::io::stderr();
    let mut told_stop = false;
    loop {
        let m: ExecOut = match read_frame(&mut sr).await {
            Ok(m) => m,
            Err(_) => {
                eprintln!("rfs: 与 rfs-mounter 的连接中断，命令可能没有执行完");
                return Ok(Some(1));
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
            ExecOut::Exit(c) => return Ok(Some(c)),
            ExecOut::Error(msg) => {
                eprintln!("rfs: {msg}");
                return Ok(Some(1));
            }
            ExecOut::Accepted | ExecOut::Fallback(_) => {}
        }
    }
}

// ------------------------------------------------------------------ 在服务器上运行真正的命令

fn is_executable(p: &Path) -> bool {
    std::fs::metadata(p)
        .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

/// 在 PATH 里找到真正的命令（跳过指向 rfs-run 自己的代理），用 exec 替换当前进程。
fn exec_real(name: &str, args: &[OsString]) -> i32 {
    let me = std::env::current_exe().ok().and_then(|p| std::fs::canonicalize(p).ok());
    let mut candidates: Vec<PathBuf> = Vec::new();
    if name.contains('/') {
        candidates.push(PathBuf::from(name));
    } else {
        let path = std::env::var_os("PATH").unwrap_or_default();
        for dir in std::env::split_paths(&path) {
            candidates.push(dir.join(name));
        }
    }
    for cand in candidates {
        if !is_executable(&cand) {
            continue;
        }
        if let (Some(me), Ok(c)) = (&me, std::fs::canonicalize(&cand)) {
            if &c == me {
                continue; // 这是代理自己
            }
        }
        let shown = cand.display().to_string();
        let mut cmd = std::process::Command::new(&cand);
        cmd.arg0(base_name(&OsString::from(name))).args(args);
        let err = cmd.exec(); // 成功就不会返回
        eprintln!("rfs-run: 无法执行 {shown}：{err}");
        return 126;
    }
    eprintln!("{name}: command not found");
    127
}

// ------------------------------------------------------------------ setup / remove / doctor

const RC_BEGIN: &str = "# >>> rfs-run >>>";
const RC_END: &str = "# <<< rfs-run <<<";

/// 代理默认放的目录：root 用 /usr/local/bin（在默认 PATH 里排在 /usr/bin 之前，不用改 shell 配置）；
/// 普通用户用 ~/.rfs/bin（需要写进 PATH）。
fn default_dir() -> Result<PathBuf> {
    if unsafe { libc::geteuid() } == 0 {
        Ok(PathBuf::from("/usr/local/bin"))
    } else {
        Ok(home()?.join(".rfs").join("bin"))
    }
}

/// 这些目录在系统默认的 PATH 里本来就排在真正的命令前面，不需要再改 shell 配置。
fn is_system_front_dir(d: &Path) -> bool {
    d == Path::new("/usr/local/bin")
}

fn home() -> Result<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| anyhow!("找不到 HOME"))
}

struct SetupArgs {
    dir: PathBuf,
    cmds: Vec<String>,
    rc: bool,
}

fn parse_setup(args: &[OsString]) -> Result<SetupArgs> {
    let mut dir: Option<PathBuf> = None;
    let mut add: Vec<String> = Vec::new();
    let mut only: Option<Vec<String>> = None;
    let mut rc = true;
    let split = |v: &str| -> Vec<String> {
        v.split(',').map(str::trim).filter(|s| !s.is_empty()).map(String::from).collect()
    };
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let a = a.to_string_lossy().into_owned();
        let mut value = |it: &mut std::slice::Iter<OsString>| -> Result<String> {
            it.next()
                .map(|v| v.to_string_lossy().into_owned())
                .ok_or_else(|| anyhow!("{a} 后面需要一个值"))
        };
        match a.as_str() {
            "--dir" => dir = Some(PathBuf::from(value(&mut it)?)),
            "--add" => add.extend(split(&value(&mut it)?)),
            "--only" => only = Some(split(&value(&mut it)?)),
            "--no-rc" => rc = false,
            other => return Err(anyhow!("不认识的参数 {other}\n{USAGE}")),
        }
    }
    let mut cmds: Vec<String> = match only {
        Some(o) => o,
        None => DEFAULT_CMDS.iter().map(|s| s.to_string()).collect(),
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
    Ok(SetupArgs { dir, cmds, rc })
}

fn is_our_link(p: &Path) -> bool {
    std::fs::read_link(p)
        .map(|t| t == Path::new("rfs-run"))
        .unwrap_or(false)
}

fn setup(args: &[OsString]) -> Result<()> {
    let a = parse_setup(args)?;
    std::fs::create_dir_all(&a.dir)?;
    let exe = std::fs::canonicalize(std::env::current_exe()?)?;
    let target = a.dir.join("rfs-run");
    let same = std::fs::canonicalize(&target).map(|t| t == exe).unwrap_or(false);
    if !same {
        // 复制一份放到目录里：之后符号链接用相对路径指向它，整个目录自包含
        let _ = std::fs::remove_file(&target);
        std::fs::copy(&exe, &target)?;
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755))?;
    }
    let (mut made, mut skipped) = (0, Vec::new());
    for c in &a.cmds {
        let link = a.dir.join(c);
        if std::fs::symlink_metadata(&link).is_ok() {
            if is_our_link(&link) {
                made += 1;
                continue;
            }
            skipped.push(c.clone()); // 目录里已经有别的同名文件：不覆盖
            continue;
        }
        std::os::unix::fs::symlink("rfs-run", &link)?;
        made += 1;
    }
    println!("已在 {} 里为 {made} 个命令建立代理。", a.dir.display());
    if !skipped.is_empty() {
        println!("跳过（目录里已有同名的其他文件）：{}", skipped.join(", "));
    }
    if is_system_front_dir(&a.dir) {
        println!("{} 在系统默认的 PATH 里排在真正的命令之前，不需要修改 shell 配置，现在就生效。", a.dir.display());
        println!("（已经在运行的 VS Code / Claude Code 进程里，新建一个终端或重新连接即可。）");
    } else if a.rc {
        let block = format!("{RC_BEGIN}\nexport PATH=\"{}:$PATH\"\n{RC_END}\n", a.dir.display());
        let touched = update_rc_files(Some(&block))?;
        println!("已把它加到 PATH 的最前面，写入：{}", touched.join(", "));
        println!("新开一个终端（或重新登录）后生效；在已经打开的终端里可以先执行：");
    } else {
        println!("没有修改 shell 配置。请自己把它加到 PATH 的最前面，例如：");
    }
    println!("  export PATH=\"{}:$PATH\"", a.dir.display());
    println!("检查：运行 rfs-run doctor；在 Claude Code 里让它执行 `command -v cargo`，应当指向 {}", a.dir.display());
    Ok(())
}

fn remove(args: &[OsString]) -> Result<()> {
    let mut dir = default_dir()?;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == "--dir" {
            dir = PathBuf::from(it.next().ok_or_else(|| anyhow!("--dir 后面需要一个目录"))?);
        } else {
            return Err(anyhow!("不认识的参数 {}\n{USAGE}", a.to_string_lossy()));
        }
    }
    let mut n = 0;
    if let Ok(rd) = std::fs::read_dir(&dir) {
        for e in rd.flatten() {
            if is_our_link(&e.path()) {
                std::fs::remove_file(e.path())?;
                n += 1;
            }
        }
    }
    let _ = std::fs::remove_file(dir.join("rfs-run"));
    let _ = std::fs::remove_dir(&dir); // 空了才会删掉
    let touched = update_rc_files(None)?;
    println!("已删除 {n} 个代理；清理了：{}", if touched.is_empty() { "（没有需要清理的配置）".to_string() } else { touched.join(", ") });
    Ok(())
}

/// 去掉文件里我们管理的那一段，再（可选地）追加新的一段。
fn replace_block(content: &str, block: Option<&str>) -> String {
    let mut out = String::new();
    let mut skipping = false;
    for line in content.lines() {
        if line.trim() == RC_BEGIN {
            skipping = true;
            continue;
        }
        if skipping {
            if line.trim() == RC_END {
                skipping = false;
            }
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    if let Some(b) = block {
        if !out.is_empty() && !out.ends_with("\n\n") {
            out.push('\n');
        }
        out.push_str(b);
    }
    out
}

/// 更新 ~/.profile、~/.bashrc、~/.zshrc（只改已经存在的）；`block` 为 None 表示只清理。
/// 一个都不存在时，设置模式会新建 ~/.profile。
fn update_rc_files(block: Option<&str>) -> Result<Vec<String>> {
    let h = home()?;
    let mut touched = Vec::new();
    for f in [".profile", ".bashrc", ".zshrc"] {
        let p = h.join(f);
        let Ok(old) = std::fs::read_to_string(&p) else { continue };
        let new = replace_block(&old, block);
        if new != old {
            std::fs::write(&p, new)?;
            touched.push(p.display().to_string());
        }
    }
    if touched.is_empty() {
        if let Some(b) = block {
            let p = h.join(".profile");
            if !p.exists() {
                std::fs::write(&p, b)?;
                touched.push(p.display().to_string());
            }
        }
    }
    Ok(touched)
}

fn doctor() -> i32 {
    println!("rfs-run doctor");
    let cands = socket_candidates();
    for p in &cands {
        let st = if !p.exists() {
            "不存在"
        } else if socket_trusted(p) {
            "存在，可信（socket，属于你或 root）"
        } else {
            "存在，但不可信（不是 socket，或属于别的用户）"
        };
        println!("  socket {}：{st}", p.display());
    }
    match find_socket() {
        Some(p) => match std::os::unix::net::UnixStream::connect(&p) {
            Ok(_) => println!("  连接 rfs-mounter：成功"),
            Err(e) => println!("  连接 rfs-mounter：失败（{e}）——rfs-mounter 没在运行，或没有权限（试试 RFS_EXEC_SOCK_MODE=666）"),
        },
        None => println!("  没有找到可用的 socket：rfs-mounter 没在运行，或它的 socket 路径不同（RFS_EXEC_SOCK）"),
    }
    if let Ok(cwd) = std::env::current_dir() {
        println!("  当前目录：{}", cwd.display());
    }
    let me = std::env::current_exe().ok().and_then(|p| std::fs::canonicalize(p).ok());
    for name in ["cargo", "npm", "dotnet"] {
        let path = std::env::var_os("PATH").unwrap_or_default();
        let first = std::env::split_paths(&path)
            .map(|d| d.join(name))
            .find(|c| is_executable(c));
        let st = match (&first, &me) {
            (Some(f), Some(me)) if std::fs::canonicalize(f).map(|c| &c == me).unwrap_or(false) => {
                format!("{}（rfs-run 代理，生效）", f.display())
            }
            (Some(f), _) => format!("{}（不是代理：PATH 里代理目录不在前面，或还没 setup）", f.display()),
            (None, _) => "服务器上没有这个命令".to_string(),
        };
        println!("  command -v {name}：{st}");
    }
    println!("  能否在本地执行，还取决于你的电脑：rfs-provider 要带 --exec-allow（并设置 --pin）。");
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rc_block_is_idempotent_and_removable() {
        let block = format!("{RC_BEGIN}\nexport PATH=\"/x:$PATH\"\n{RC_END}\n");
        let base = "alias a=b\nexport FOO=1\n";
        let once = replace_block(base, Some(&block));
        let twice = replace_block(&once, Some(&block));
        assert_eq!(once, twice);
        assert!(once.contains("export FOO=1") && once.contains(RC_BEGIN));
        assert_eq!(replace_block(&once, None).trim_end(), base.trim_end());
        assert_eq!(replace_block("", None), "");
    }

    #[test]
    fn setup_args() {
        let v = |a: &[&str]| a.iter().map(OsString::from).collect::<Vec<_>>();
        let a = parse_setup(&v(&["--dir", "/tmp/x", "--add", "git, zig", "--no-rc"])).unwrap();
        assert!(a.cmds.contains(&"cargo".to_string()) && a.cmds.contains(&"git".to_string()));
        assert!(!a.rc && a.dir == PathBuf::from("/tmp/x"));
        let a = parse_setup(&v(&["--only", "cargo,npm", "--dir", "/d"])).unwrap();
        assert_eq!(a.cmds, vec!["cargo".to_string(), "npm".to_string()]);
        assert!(parse_setup(&v(&["--only", "a/b", "--dir", "/d"])).is_err());
        assert!(parse_setup(&v(&["--only", "rfs-run", "--dir", "/d"])).is_err());
        assert!(parse_setup(&v(&["--bogus"])).is_err());
        assert!(parse_setup(&v(&["--dir"])).is_err());
    }
}
