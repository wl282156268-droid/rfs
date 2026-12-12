//! 在本地电脑上执行服务器请求的命令（服务器上的 `rfs-run` → `rfs-mounter` → 这里）。
//!
//! 安全边界（都在本地端检查，不信任服务器）：
//!   - 必须用 `--exec-allow` 明确开启，并且只能按“命令名”启动白名单里的程序（不接受带路径的命令）；
//!   - 工作目录必须在共享目录之内；
//!   - 环境变量只放行固定的安全清单（外加 `--exec-env` 追加的），PATH、LD_PRELOAD、NODE_OPTIONS 等一律丢弃；
//!   - 同时执行的命令数有上限；
//!   - 服务器这条流断开（服务器退出、网络断开、`rfs-run` 被杀），命令立刻连同子进程一起被终止。
//!
//! 白名单只限制“服务器能直接启动什么”。cargo / npm / python 这类构建工具本身就会执行项目里的任意代码，
//! 所以开启本功能 = 允许服务器以你的身份、在共享目录里运行代码。请只在信任服务器的前提下开启。

use anyhow::Result;
use rfs_proto::{
    check_exec_cmd, exec_allowed, exec_cmd_name, read_frame, write_frame, ExecIn, ExecOut, ExecSignal, ExecSpec,
    EXEC_CHUNK, EXEC_ENV_DEFAULT,
};
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::sync::{mpsc, Semaphore};
use tracing::{info, warn};

/// 命令执行的配置。没有任何允许的命令 = 功能关闭。
pub struct ExecCfg {
    /// 白名单（命令名）；含 `*` 表示任何命令。
    pub allow: Vec<String>,
    /// 拒绝清单：即使白名单是 `*` 也不执行。
    pub deny: Vec<String>,
    /// 在默认清单之外额外放行的环境变量名。
    pub env_extra: Vec<String>,
    /// 规范化后的共享目录。
    pub root: PathBuf,
    /// 同时执行的命令数上限。
    slots: Arc<Semaphore>,
}

impl ExecCfg {
    pub fn new(allow: Vec<String>, deny: Vec<String>, env_extra: Vec<String>, root: PathBuf, max: usize) -> Self {
        Self { allow, deny, env_extra, root, slots: Arc::new(Semaphore::new(max.max(1))) }
    }

    pub fn enabled(&self) -> bool {
        !self.allow.is_empty()
    }

    /// 白名单是 `*`：共享目录里运行的任何命令都在本地执行。
    pub fn any(&self) -> bool {
        self.allow.iter().any(|a| a == rfs_proto::EXEC_ANY)
    }
}

// ------------------------------------------------------------------ 准备工作（纯函数，便于测试）

/// 校验通过、可以直接启动的命令。
#[derive(Debug)]
struct Prepared {
    /// 记进命令历史的程序：命令名，或者挂载目录里程序的本地路径（这样 `rfs-provider rerun` 能原样重新运行）。
    shown0: String,
    /// 用来启动的程序（Unix 上是命令名，由系统按 PATH 查找；Windows 上是查到的完整路径）。
    program: OsString,
    /// 用于显示和日志的命令名。
    name: String,
    args: Vec<String>,
    cwd: PathBuf,
    env: Vec<(String, String)>,
}

/// 组装要启动的进程。`via_sh`（Unix）：用 /bin/sh 运行这个文件（没有 #! 的脚本）。
fn make_cmd(prep: &Prepared, via_sh: bool) -> tokio::process::Command {
    let mut cmd = if via_sh {
        let mut c = tokio::process::Command::new("/bin/sh");
        c.arg(&prep.program);
        c
    } else {
        tokio::process::Command::new(&prep.program)
    };
    cmd.args(&prep.args)
        .current_dir(&prep.cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    for (k, v) in &prep.env {
        cmd.env(k, v);
    }
    cmd.env("RFS_EXEC", "1");
    #[cfg(unix)]
    cmd.process_group(0); // 自成一组：停止时可以把整棵进程树一起停掉
    cmd
}

/// Windows 的规范化路径带 `\\?\` 前缀，cmd.exe 不认（会把工作目录退回到系统目录），去掉它。
fn strip_verbatim(p: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        let s = p.to_string_lossy().into_owned();
        if let Some(rest) = s.strip_prefix(r"\\?\") {
            if !rest.starts_with("UNC\\") {
                return PathBuf::from(rest);
            }
        }
    }
    p
}

/// 把服务器给的相对工作目录解析成本地真实目录，必须在共享目录之内。
fn resolve_cwd(root: &Path, rel: &str) -> std::result::Result<PathBuf, String> {
    let rel = rel.trim_start_matches('/');
    let mut p = root.to_path_buf();
    for c in Path::new(rel).components() {
        match c {
            Component::Normal(n) => p.push(n),
            Component::CurDir => {}
            _ => return Err("工作目录不允许包含 .. 或绝对路径".into()),
        }
    }
    let real = std::fs::canonicalize(&p)
        .map_err(|e| format!("工作目录 /{rel} 在本地不存在或无法访问：{e}"))?;
    if !real.starts_with(root) {
        return Err("工作目录越出了共享目录".into());
    }
    if !real.is_dir() {
        return Err(format!("工作目录 /{rel} 不是目录"));
    }
    Ok(strip_verbatim(real))
}

/// 把一个字符串开头的服务器挂载路径换成本地共享目录路径；不是以挂载路径开头就返回 None。
/// 服务器是 Windows 时（`server_win`），挂载路径形如 `X:`：不区分大小写，`/` 和 `\` 都算分隔符。
fn map_one(s: &str, server_prefix: &str, root: &Path, server_win: bool) -> Option<String> {
    let rest = if server_win {
        // Windows 路径：不区分大小写，`/` 和 `\` 算同一个分隔符（R:/alice/x 和 R:\alice\x 是同一个地方）
        let same = |a: u8, b: u8| a.eq_ignore_ascii_case(&b) || (matches!(a, b'/' | b'\\') && matches!(b, b'/' | b'\\'));
        if s.len() < server_prefix.len()
            || !s.is_char_boundary(server_prefix.len())
            || !s.bytes().zip(server_prefix.bytes()).all(|(a, b)| same(a, b))
        {
            return None;
        }
        &s[server_prefix.len()..]
    } else {
        s.strip_prefix(server_prefix)?
    };
    let is_sep = |c: char| c == '/' || (server_win && c == '\\');
    if !(rest.is_empty() || rest.starts_with(is_sep)) {
        return None; // 例如 /srv/rfs/alice-2：只是前缀相同，不是同一个目录
    }
    let mut p = strip_verbatim(root.to_path_buf());
    for comp in rest.split(is_sep).filter(|c| !c.is_empty() && *c != ".") {
        if comp == ".." {
            return None;
        }
        p.push(comp);
    }
    Some(p.to_string_lossy().into_owned())
}

/// 参数里的服务器路径换成本地路径：整个参数，或者 `--flag=路径` 的等号右边。
fn map_arg(arg: &str, server_prefix: &str, root: &Path, server_win: bool) -> String {
    if server_prefix.is_empty() {
        return arg.to_string();
    }
    if let Some(x) = map_one(arg, server_prefix, root, server_win) {
        return x;
    }
    if let Some((k, v)) = arg.split_once('=') {
        if let Some(x) = map_one(v, server_prefix, root, server_win) {
            return format!("{k}={x}");
        }
    }
    arg.to_string()
}

#[cfg(not(windows))]
fn resolve_program(name: &str) -> std::result::Result<OsString, String> {
    Ok(OsString::from(name))
}

/// Windows：自己按 PATH + PATHEXT 查（std 的查找顺序里有“当前目录”，会被项目里的同名 exe 劫持）。
/// 查到 .cmd / .bat 时直接交给 std：新版 Rust 对批处理的参数有安全转义，转义不了会报错而不是执行。
#[cfg(windows)]
fn resolve_program(name: &str) -> std::result::Result<OsString, String> {
    let exts: Vec<String> = std::env::var("PATHEXT")
        .unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_string())
        .split(';')
        .filter(|e| !e.is_empty())
        .map(|e| e.to_ascii_lowercase())
        .filter(|e| matches!(e.as_str(), ".com" | ".exe" | ".bat" | ".cmd"))
        .collect();
    let path = std::env::var_os("PATH").unwrap_or_default();
    for dir in std::env::split_paths(&path) {
        if !dir.is_absolute() {
            continue;
        }
        for ext in &exts {
            let cand = dir.join(format!("{name}{ext}"));
            if cand.is_file() {
                return Ok(cand.into_os_string());
            }
        }
    }
    Err(format!("本地找不到命令 {name:?}（不在本地的 PATH 里）"))
}

fn filter_env(cfg: &ExecCfg, env: &[(String, String)]) -> Vec<(String, String)> {
    env.iter()
        .filter(|(k, v)| {
            !v.contains('\0')
                && (EXEC_ENV_DEFAULT.contains(&k.as_str()) || cfg.env_extra.iter().any(|e| e == k))
        })
        .cloned()
        .collect()
}

/// 挂载目录里的程序（`./gradlew`、`target/debug/app`）：服务器发来的是服务器上的绝对路径，换成本地路径。
/// 只检查“路径在共享目录之内”（不含 ..）；符号链接指到共享目录之外是正常的（比如 .venv/bin/python），照常执行。
fn resolve_mount_program(arg0: &str, spec: &ExecSpec, root: &Path) -> std::result::Result<OsString, String> {
    let mapped = map_one(arg0, &spec.server_prefix, root, spec.server_win)
        .ok_or_else(|| format!("程序路径 {arg0:?} 不在共享目录里"))?;
    let p = PathBuf::from(&mapped);
    if !p.is_file() {
        return Err(format!("本地没有这个程序：{mapped}"));
    }
    Ok(p.into_os_string())
}

fn prepare(cfg: &ExecCfg, spec: &ExecSpec) -> std::result::Result<Prepared, String> {
    if !cfg.enabled() {
        return Err("本地端没有开启命令执行（rfs-provider 需要加 --exec-allow）".into());
    }
    let Some(arg0) = spec.argv.first() else {
        return Err("空命令".into());
    };
    if !exec_allowed(&cfg.allow, &cfg.deny, arg0) {
        let n = exec_cmd_name(arg0);
        return Err(if cfg.deny.iter().any(|d| exec_cmd_name(d) == n) {
            format!("命令 {n:?} 在本地端的 --exec-deny 里")
        } else if cfg.any() {
            format!("命令 {arg0:?} 不能执行")
        } else {
            format!(
                "命令 {arg0:?} 不在本地端的 --exec-allow 白名单里（当前允许：{}）",
                cfg.allow.join(",")
            )
        });
    }
    let cwd = resolve_cwd(&cfg.root, &spec.cwd)?;
    let args: Vec<String> = spec.argv[1..]
        .iter()
        .map(|a| map_arg(a, &spec.server_prefix, &cfg.root, spec.server_win))
        .collect();
    let name = exec_cmd_name(arg0);
    // 带路径的只可能出现在 `*` 模式（exec_allowed 已经保证）：必须是共享目录里的程序
    let program = if arg0.contains(['/', '\\']) {
        resolve_mount_program(arg0, spec, &cfg.root)?
    } else {
        resolve_program(arg0)?
    };
    let shown0 = if arg0.contains(['/', '\\']) { program.to_string_lossy().into_owned() } else { arg0.clone() };
    Ok(Prepared { shown0, program, name, args, cwd, env: filter_env(cfg, &spec.env) })
}

/// 本地命令历史文件：`~/.rfs/provider/history`。
pub fn history_path() -> Option<PathBuf> {
    crate::profile::default_dir().map(|d| d.join("history"))
}

/// 本地 PATH 里有哪些命令（规范化后的名字），告诉服务器“这些命令本地有”：服务器据此决定哪些命令在本地跑，
/// 本地没有的（比如服务器上才有的程序）就留在服务器上。最多 8192 个。
pub fn inventory() -> Vec<String> {
    use std::collections::BTreeSet;
    let mut set: BTreeSet<String> = BTreeSet::new();
    let path = std::env::var_os("PATH").unwrap_or_default();
    #[cfg(windows)]
    let exts: Vec<String> = std::env::var("PATHEXT")
        .unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_string())
        .split(';')
        .filter(|e| !e.is_empty())
        .map(|e| e.to_ascii_lowercase())
        .filter(|e| matches!(e.as_str(), ".com" | ".exe" | ".bat" | ".cmd"))
        .collect();
    for dir in std::env::split_paths(&path) {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for e in rd.flatten() {
            let Ok(md) = std::fs::metadata(e.path()) else { continue }; // 跟随符号链接
            if !md.is_file() {
                continue;
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if md.permissions().mode() & 0o111 == 0 {
                    continue;
                }
            }
            let fname = e.file_name().to_string_lossy().into_owned();
            #[cfg(windows)]
            {
                let lower = fname.to_ascii_lowercase();
                if !exts.iter().any(|x| lower.ends_with(x.as_str())) {
                    continue;
                }
            }
            let n = exec_cmd_name(&fname);
            if check_exec_cmd(&n).is_ok() {
                set.insert(n);
                if set.len() >= 8192 {
                    return set.into_iter().collect();
                }
            }
        }
    }
    set.into_iter().collect()
}

// ------------------------------------------------------------------ 输出里的路径改写

/// 把输出里出现的本地共享目录路径改写成服务器上的挂载路径，
/// 这样编译器、测试框架报错里的 `/Users/me/proj/src/a.rs:10` 在服务器上也能被找到（Claude Code 会去打开它）。
/// Windows 上还会把路径剩余部分的反斜杠换成正斜杠。
pub struct Rewriter {
    pats: Vec<Vec<u8>>,
    prefix: Vec<u8>,
    /// 本地是 Windows：匹配本地路径时不区分大小写。
    win: bool,
    /// 服务器是 Windows：换出来的路径用 `X:\...` 的写法（反斜杠）。
    server_win: bool,
}

fn is_path_end(c: u8) -> bool {
    matches!(
        c,
        b' ' | b'\t' | b'\r' | b'\n' | b'"' | b'\'' | b'`' | b':' | b'(' | b')' | b'<' | b'>'
            | b'|' | b'*' | b'?' | b',' | b';' | b'[' | b']'
    )
}

impl Rewriter {
    pub fn new(root: &Path, server_prefix: &str, server_win: bool) -> Self {
        let local = strip_verbatim(root.to_path_buf()).to_string_lossy().into_owned();
        let mut pats = vec![local.as_bytes().to_vec()];
        if cfg!(windows) {
            let fwd = local.replace('\\', "/");
            if fwd != local {
                pats.push(fwd.into_bytes());
            }
        }
        Self::with(pats, server_prefix.as_bytes().to_vec(), cfg!(windows), server_win)
    }

    pub fn with(pats: Vec<Vec<u8>>, prefix: Vec<u8>, win: bool, server_win: bool) -> Self {
        let pats = pats.into_iter().filter(|p| !p.is_empty()).collect();
        Self { pats, prefix, win, server_win }
    }

    fn match_at(&self, d: &[u8], i: usize) -> Option<usize> {
        for p in &self.pats {
            if d.len() - i < p.len() {
                continue;
            }
            let seg = &d[i..i + p.len()];
            let eq = if self.win { seg.eq_ignore_ascii_case(p) } else { seg == p.as_slice() };
            if !eq {
                continue;
            }
            // 必须是完整的路径段：/Users/me/proj2 不能被当成 /Users/me/proj
            let ok = match d.get(i + p.len()).copied() {
                None => true,
                Some(b'/') | Some(b'\\') => true,
                Some(c) => is_path_end(c),
            };
            if ok {
                return Some(p.len());
            }
        }
        None
    }

    pub fn apply(&self, data: Vec<u8>) -> Vec<u8> {
        if self.pats.is_empty() || self.prefix.is_empty() {
            return data;
        }
        let mut out = Vec::with_capacity(data.len() + 64);
        let mut changed = false;
        // 两边只要有一边是 Windows，路径剩余部分的分隔符就统一成服务器那边的写法
        let conv = self.win || self.server_win;
        let out_sep = if self.server_win { b'\\' } else { b'/' };
        let mut i = 0;
        while i < data.len() {
            if let Some(plen) = self.match_at(&data, i) {
                changed = true;
                out.extend_from_slice(&self.prefix);
                i += plen;
                let mut rem = 0;
                while i < data.len() && !is_path_end(data[i]) {
                    let c = data[i];
                    out.push(if conv && (c == b'/' || c == b'\\') { out_sep } else { c });
                    i += 1;
                    rem += 1;
                }
                // 挂载点本身：`X:` 单独出现表示“X 盘的当前目录”，要写成 `X:\`
                if rem == 0 && self.server_win && self.prefix.ends_with(b":") {
                    out.push(b'\\');
                }
            } else {
                out.push(data[i]);
                i += 1;
            }
        }
        if changed {
            out
        } else {
            data
        }
    }
}

// ------------------------------------------------------------------ 进程控制

async fn kill_tree(pid: u32) {
    #[cfg(unix)]
    {
        unsafe {
            libc::killpg(pid as libc::pid_t, libc::SIGKILL);
        }
    }
    #[cfg(windows)]
    {
        let _ = tokio::process::Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
    }
}

async fn signal_tree(pid: u32, sig: ExecSignal) {
    #[cfg(unix)]
    {
        let s = match sig {
            ExecSignal::Int => libc::SIGINT,
            ExecSignal::Term => libc::SIGTERM,
        };
        unsafe {
            libc::killpg(pid as libc::pid_t, s);
        }
    }
    #[cfg(windows)]
    {
        // Windows 没有可以发给进程组的 SIGINT：直接结束整棵进程树
        let _ = sig;
        kill_tree(pid).await;
    }
}

fn exit_code(s: &std::process::ExitStatus) -> i32 {
    if let Some(c) = s.code() {
        return c;
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(sig) = s.signal() {
            return 128 + sig;
        }
    }
    1
}

async fn send_out(otx: &mpsc::Sender<ExecOut>, is_err: bool, data: Vec<u8>) -> bool {
    if data.is_empty() {
        return true;
    }
    let m = if is_err { ExecOut::Stderr(data) } else { ExecOut::Stdout(data) };
    otx.send(m).await.is_ok()
}

/// 读命令的 stdout / stderr，按“完整的行”改写路径后发出。
/// 40 毫秒内没有新数据时，把没有换行结尾的半行也发出去（进度条、提示符不会被卡住）。
async fn pump<R: AsyncRead + Unpin>(
    mut r: R,
    is_err: bool,
    otx: mpsc::Sender<ExecOut>,
    rw: Arc<Rewriter>,
) {
    let mut buf = vec![0u8; EXEC_CHUNK];
    let mut line: Vec<u8> = Vec::new();
    loop {
        let n = match tokio::time::timeout(Duration::from_millis(40), r.read(&mut buf)).await {
            Ok(Ok(0)) | Ok(Err(_)) => break,
            Ok(Ok(n)) => n,
            Err(_) => {
                if !line.is_empty() && !send_out(&otx, is_err, rw.apply(std::mem::take(&mut line))).await {
                    return;
                }
                continue;
            }
        };
        line.extend_from_slice(&buf[..n]);
        if let Some(last) = line.iter().rposition(|&b| b == b'\n') {
            let rest = line.split_off(last + 1);
            let complete = std::mem::replace(&mut line, rest);
            if !send_out(&otx, is_err, rw.apply(complete)).await {
                return;
            }
        }
        if line.len() > 256 * 1024 {
            // 一直没有换行（二进制输出之类）：不要无限攒，原样发出
            if !send_out(&otx, is_err, std::mem::take(&mut line)).await {
                return;
            }
        }
    }
    if !line.is_empty() {
        let _ = send_out(&otx, is_err, rw.apply(line)).await;
    }
}

// ------------------------------------------------------------------ 入口

/// 处理一条 `Op::Exec` 流。`tx` / `rx` 是服务器端开的那条双向流。
pub async fn run(
    cfg: Arc<ExecCfg>,
    spec: ExecSpec,
    mut tx: rfs_net::SendS,
    mut rx: rfs_net::RecvS,
) -> Result<()> {
    let prep = match prepare(&cfg, &spec) {
        Ok(p) => p,
        Err(msg) => {
            warn!("exec refused: {msg}");
            write_frame(&mut tx, &ExecOut::Error(msg)).await?;
            tx.finish()?;
            return Ok(());
        }
    };
    let permit = match cfg.slots.clone().try_acquire_owned() {
        Ok(p) => p,
        Err(_) => {
            write_frame(&mut tx, &ExecOut::Error("本地同时执行的命令已达上限（--exec-max）".into())).await?;
            tx.finish()?;
            return Ok(());
        }
    };

    let spawned = make_cmd(&prep, false).spawn();
    // 没有 #! 的脚本：execve 返回 ENOEXEC。shell 和 execvp 遇到这种情况会交给 /bin/sh 运行，这里保持一致，
    // 否则同一个脚本在服务器上能跑、在你的电脑上却报 Exec format error。
    #[cfg(unix)]
    let spawned = match spawned {
        Err(e) if e.raw_os_error() == Some(libc::ENOEXEC) => make_cmd(&prep, true).spawn(),
        other => other,
    };

    let mut child = match spawned {
        Ok(c) => c,
        Err(e) => {
            let msg = if e.kind() == std::io::ErrorKind::NotFound {
                format!("本地找不到命令 {:?}（不在本地的 PATH 里）", prep.name)
            } else {
                format!("无法启动 {:?}：{e}", prep.name)
            };
            write_frame(&mut tx, &ExecOut::Error(msg)).await?;
            tx.finish()?;
            return Ok(());
        }
    };
    info!("exec: {} (cwd {})", prep.name, prep.cwd.display());
    // 记进本地的命令历史：`rfs-provider history` 查看，`rfs-provider rerun` 在本地重新运行
    if let Some(f) = history_path() {
        let mut argv = vec![prep.shown0.clone()];
        argv.extend(prep.args.iter().cloned());
        rfs_proto::history_append(&f, 'L', &prep.cwd.to_string_lossy(), &argv);
    }

    let pid = child.id();
    let mut stdin = child.stdin.take();
    let stdout = child.stdout.take().expect("stdout is piped");
    let stderr = child.stderr.take().expect("stderr is piped");

    // 所有输出汇到一个写任务，保证帧不会交错
    let (otx, mut orx) = mpsc::channel::<ExecOut>(32);
    let writer = tokio::spawn(async move {
        while let Some(m) = orx.recv().await {
            let last = matches!(m, ExecOut::Exit(_) | ExecOut::Error(_));
            if write_frame(&mut tx, &m).await.is_err() {
                return;
            }
            if last {
                break;
            }
        }
        let _ = tx.finish();
    });

    let rw = Arc::new(Rewriter::new(&cfg.root, &spec.server_prefix, spec.server_win));
    let out_h = tokio::spawn(pump(stdout, false, otx.clone(), rw.clone()));
    let err_h = tokio::spawn(pump(stderr, true, otx.clone(), rw));

    // 服务器端发来的输入、信号；这条流一断（读到错误或对端 reset）就视为“服务器走了”
    let ctl = async move {
        loop {
            let m: Result<ExecIn> = read_frame(&mut rx).await;
            match m {
                Ok(ExecIn::Stdin(d)) => {
                    if let Some(s) = stdin.as_mut() {
                        if s.write_all(&d).await.is_err() {
                            stdin = None;
                        }
                    }
                }
                Ok(ExecIn::StdinEof) => stdin = None,
                Ok(ExecIn::Signal(sig)) => {
                    if let Some(pid) = pid {
                        signal_tree(pid, sig).await;
                    }
                }
                Err(_) => return,
            }
        }
    };

    let (status, gone) = tokio::select! {
        st = child.wait() => (st.ok(), false),
        _ = ctl => (None, true),
    };

    if gone {
        warn!("exec: server went away; killing {}", prep.name);
        if let Some(pid) = pid {
            kill_tree(pid).await;
        }
        let _ = child.wait().await;
    }

    // 等输出读完；有后台子进程还攥着管道时最多等 2 秒
    for mut h in [out_h, err_h] {
        if tokio::time::timeout(Duration::from_secs(2), &mut h).await.is_err() {
            h.abort();
        }
    }

    let code = status.as_ref().map(exit_code).unwrap_or(1);
    info!("exec: {} exited with {code}", prep.name);
    let _ = otx.send(ExecOut::Exit(code)).await;
    drop(otx);
    let _ = writer.await;
    drop(permit);
    Ok(())
}

// ------------------------------------------------------------------ 测试

#[cfg(test)]
mod tests {
    use super::*;

    fn rw(root: &str, prefix: &str, win: bool) -> Rewriter {
        Rewriter::with(vec![root.as_bytes().to_vec()], prefix.as_bytes().to_vec(), win, false)
    }

    fn rw_srv_win(root: &str, prefix: &str, win: bool) -> Rewriter {
        Rewriter::with(vec![root.as_bytes().to_vec()], prefix.as_bytes().to_vec(), win, true)
    }

    fn s(v: Vec<u8>) -> String {
        String::from_utf8(v).unwrap()
    }

    #[test]
    fn rewrites_local_paths_in_output() {
        let r = rw("/Users/me/proj", "/srv/rfs/alice", false);
        let out = s(r.apply(b"error at /Users/me/proj/src/main.rs:10:5\n".to_vec()));
        assert_eq!(out, "error at /srv/rfs/alice/src/main.rs:10:5\n");
        // 只是前缀相同的另一个目录，不改
        let same = b"see /Users/me/proj2/x\n".to_vec();
        assert_eq!(s(r.apply(same)), "see /Users/me/proj2/x\n");
        // 共享目录本身；一行里出现多次
        let out = s(r.apply(b"cwd=/Users/me/proj, file '/Users/me/proj/a b'\n".to_vec()));
        assert_eq!(out, "cwd=/srv/rfs/alice, file '/srv/rfs/alice/a b'\n");
        // 没有命中时原样返回；非 UTF-8 的字节不受影响
        let bin = vec![0xff, 0xfe, b'/', 0x00];
        assert_eq!(r.apply(bin.clone()), bin);
    }

    #[test]
    fn rewrites_windows_paths_and_slashes() {
        let r = rw(r"C:\Users\me\proj", "/srv/rfs/alice", true);
        let out = s(r.apply(b"  --> C:\\Users\\me\\proj\\src\\main.rs:3:1\n".to_vec()));
        assert_eq!(out, "  --> /srv/rfs/alice/src/main.rs:3:1\n");
        // 盘符大小写不敏感
        let out = s(r.apply(b"c:\\users\\me\\proj\\a\\b.js\n".to_vec()));
        assert_eq!(out, "/srv/rfs/alice/a/b.js\n");
        let out = s(r.apply(b"C:\\Users\\me\\proj2\\x\n".to_vec()));
        assert_eq!(out, "C:\\Users\\me\\proj2\\x\n");
    }

    #[test]
    fn maps_server_paths_in_args() {
        let root = Path::new("/Users/me/proj");
        let p = "/srv/rfs/alice";
        assert_eq!(map_arg("/srv/rfs/alice/Cargo.toml", p, root, false), "/Users/me/proj/Cargo.toml");
        assert_eq!(map_arg("--manifest-path=/srv/rfs/alice/x/Cargo.toml", p, root, false), "--manifest-path=/Users/me/proj/x/Cargo.toml");
        assert_eq!(map_arg("/srv/rfs/alice", p, root, false), "/Users/me/proj");
        assert_eq!(map_arg("/srv/rfs/alice-2/x", p, root, false), "/srv/rfs/alice-2/x");
        assert_eq!(map_arg("/srv/rfs/alice/../etc", p, root, false), "/srv/rfs/alice/../etc");
        assert_eq!(map_arg("build", p, root, false), "build");
        assert_eq!(map_arg("/srv/rfs/alice/x", "", root, false), "/srv/rfs/alice/x");
    }

    #[test]
    fn maps_windows_server_paths_in_args() {
        let root = Path::new("/Users/me/proj");
        // 服务器是 Windows：盘符不区分大小写，反斜杠、正斜杠都行
        assert_eq!(map_arg(r"X:\src\Cargo.toml", "X:", root, true), "/Users/me/proj/src/Cargo.toml");
        assert_eq!(map_arg("x:/src/a.rs", "X:", root, true), "/Users/me/proj/src/a.rs");
        assert_eq!(map_arg(r"--out=X:\target", "X:", root, true), "--out=/Users/me/proj/target");
        assert_eq!(map_arg("X:", "X:", root, true), "/Users/me/proj");
        assert_eq!(map_arg("X:other", "X:", root, true), "X:other");
        assert_eq!(map_arg(r"Y:\a", "X:", root, true), r"Y:\a");
        assert_eq!(map_arg(r"X:\a\..\b", "X:", root, true), r"X:\a\..\b");
        // 多用户：每个名字是卷上的一个目录（R:\alice）
        assert_eq!(map_arg(r"R:\alice\src\a.rs", r"R:\alice", root, true), "/Users/me/proj/src/a.rs");
        assert_eq!(map_arg("r:/alice/src/a.rs", r"R:\alice", root, true), "/Users/me/proj/src/a.rs");
        assert_eq!(map_arg(r"C:\rfs\alice", r"C:\rfs\alice", root, true), "/Users/me/proj");
        assert_eq!(map_arg(r"R:\alice2\x", r"R:\alice", root, true), r"R:\alice2\x");
        assert_eq!(map_arg(r"R:\bob\x", r"R:\alice", root, true), r"R:\bob\x");
    }

    #[test]
    fn rewrites_output_for_windows_server() {
        // 本地是 Mac/Linux，服务器是 Windows：换成 X:\ 写法，分隔符也换成反斜杠
        let r = rw_srv_win("/Users/me/proj", "X:", false);
        let out = s(r.apply(b"error at /Users/me/proj/src/main.rs:10:5\n".to_vec()));
        assert_eq!(out, "error at X:\\src\\main.rs:10:5\n");
        // 挂载点本身不能单独写成 X:（那是“X 盘当前目录”）
        let out = s(r.apply(b"cwd /Users/me/proj done\n".to_vec()));
        assert_eq!(out, "cwd X:\\ done\n");
        let out = s(r.apply(b"/Users/me/proj2/x\n".to_vec()));
        assert_eq!(out, "/Users/me/proj2/x\n");
        // 本地和服务器都是 Windows：盘符不同也行，大小写不敏感
        let r = rw_srv_win(r"C:\Users\me\proj", "X:", true);
        let out = s(r.apply(b"c:\\users\\me\\proj\\a\\b.js:3\n".to_vec()));
        assert_eq!(out, "X:\\a\\b.js:3\n");
    }

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("rfs-exec-test-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::canonicalize(&d).unwrap()
    }

    #[test]
    fn cwd_must_stay_inside_root() {
        let root = tmp("cwd");
        std::fs::create_dir_all(root.join("a/b")).unwrap();
        std::fs::write(root.join("f.txt"), "x").unwrap();
        assert!(resolve_cwd(&root, "/").is_ok());
        assert!(resolve_cwd(&root, "/a/b").is_ok());
        assert!(resolve_cwd(&root, "/a/../a/b").is_err());
        assert!(resolve_cwd(&root, "/../x").is_err());
        assert!(resolve_cwd(&root, "/nope").is_err());
        assert!(resolve_cwd(&root, "/f.txt").is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn prepare_enforces_allowlist_cwd_and_env() {
        let root = tmp("prep");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        let spec = |argv: &[&str], cwd: &str| ExecSpec {
            argv: argv.iter().map(|s| s.to_string()).collect(),
            cwd: cwd.into(),
            env: vec![
                ("CI".into(), "1".into()),
                ("PATH".into(), "/evil".into()),
                ("LD_PRELOAD".into(), "/evil.so".into()),
                ("MY_FLAG".into(), "yes".into()),
            ],
            server_prefix: "/srv/rfs/alice".into(),
            server_win: false,
        };
        // 功能关闭
        let off = ExecCfg::new(vec![], vec![], vec![], root.clone(), 2);
        assert!(prepare(&off, &spec(&["cargo", "build"], "/")).is_err());
        // 白名单
        let on = ExecCfg::new(vec!["cargo".into()], vec![], vec!["MY_FLAG".into()], root.clone(), 2);
        assert!(prepare(&on, &spec(&["node", "x.js"], "/")).is_err());
        assert!(prepare(&on, &spec(&["./cargo"], "/")).is_err());
        assert!(prepare(&on, &spec(&["/usr/bin/cargo"], "/")).is_err());
        assert!(prepare(&on, &spec(&[], "/")).is_err());
        assert!(prepare(&on, &spec(&["cargo", "build"], "/../..")).is_err());
        let ok = prepare(&on, &spec(&["cargo", "build", "--manifest-path=/srv/rfs/alice/sub/Cargo.toml"], "/sub")).unwrap();
        assert_eq!(ok.name, "cargo");
        assert_eq!(ok.cwd, root.join("sub"));
        assert_eq!(ok.args[1], format!("--manifest-path={}/sub/Cargo.toml", root.display()));
        let keys: Vec<&str> = ok.env.iter().map(|(k, _)| k.as_str()).collect();
        assert!(keys.contains(&"CI") && keys.contains(&"MY_FLAG"));
        assert!(!keys.contains(&"PATH") && !keys.contains(&"LD_PRELOAD"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn any_mode_runs_mount_programs_and_honors_deny() {
        let root = tmp("any");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("sub/run.sh"), "#!/bin/sh\n").unwrap();
        let spec = |argv: &[&str], cwd: &str| ExecSpec {
            argv: argv.iter().map(|s| s.to_string()).collect(),
            cwd: cwd.into(),
            env: vec![],
            server_prefix: "/srv/rfs/alice".into(),
            server_win: false,
        };
        let any = ExecCfg::new(vec!["*".into()], vec!["rm".into()], vec![], root.clone(), 2);
        // 任何命令名都行
        assert!(prepare(&any, &spec(&["zig", "build"], "/sub")).is_ok());
        // 共享目录里的程序：服务器路径换成本地路径
        let p = prepare(&any, &spec(&["/srv/rfs/alice/sub/run.sh", "x"], "/sub")).unwrap();
        assert_eq!(p.program, root.join("sub/run.sh").into_os_string());
        assert_eq!(p.name, "run.sh");
        // 拒绝清单优先；共享目录之外的路径、不存在的程序都不行
        assert!(prepare(&any, &spec(&["rm", "-rf", "x"], "/")).is_err());
        assert!(prepare(&any, &spec(&["/usr/bin/zig"], "/")).is_err());
        assert!(prepare(&any, &spec(&["/srv/rfs/alice/nope"], "/")).is_err());
        assert!(prepare(&any, &spec(&["/srv/rfs/alice/../x"], "/")).is_err());
        // 明确列出的白名单里不能带路径
        let on = ExecCfg::new(vec!["run.sh".into()], vec![], vec![], root.clone(), 2);
        assert!(prepare(&on, &spec(&["/srv/rfs/alice/sub/run.sh"], "/sub")).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn inventory_lists_commands_from_path() {
        let inv = inventory();
        assert!(inv.windows(2).all(|w| w[0] < w[1]), "应当有序且无重复");
        assert!(inv.iter().all(|n| check_exec_cmd(n).is_ok()));
    }
}
