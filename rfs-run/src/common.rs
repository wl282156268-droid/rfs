//! rfs-run 里与平台无关的部分：和 rfs-mounter 的会话、环境变量收集、setup 的参数解析。

use anyhow::{anyhow, Result};
use rfs_proto::{
    read_frame, write_frame, ExecIn, ExecOut, ExecSignal, ShimRequest, EXEC_CHUNK, EXEC_ENV_DEFAULT,
    PROTO_VERSION,
};
use std::ffi::OsString;
use std::io::IsTerminal;
use std::path::PathBuf;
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

/// 和 rfs-mounter 的一次会话（`stream` 是已经连上的 unix socket 或命名管道）。
/// `spawn_signals` 由各平台实现：监听 Ctrl-C 等信号，把它们作为 `ExecIn::Signal` 发进通道。
///
/// 返回 `Ok(Some(退出码))`：命令已在本地执行完；`Ok(None)`：不走本地，请在服务器上照常运行。
pub async fn session<S>(
    stream: S,
    name: &str,
    args: Vec<String>,
    cwd: String,
    spawn_signals: fn(mpsc::UnboundedSender<ExecIn>),
) -> Result<Option<i32>>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (mut sr, mut sw) = tokio::io::split(stream);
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

// ------------------------------------------------------------------ setup 的参数

pub struct SetupArgs {
    pub dir: PathBuf,
    pub cmds: Vec<String>,
    /// 是否修改 PATH（Linux：shell 配置文件；Windows：环境变量）。
    pub rc: bool,
    /// Linux：rfs 挂载根目录（要拦截的目录）。不给就从 rfs-mounter 记下的文件里读。
    pub mount_root: Option<PathBuf>,
    /// Linux：是否启用 LD_PRELOAD 钩子（拦截该目录里启动的任何程序）。
    pub hook: bool,
}

/// 解析 `rfs-run setup` 的参数。`default_cmds` 是默认代理的命令，`default_dir` 是各平台的默认目录。
pub fn parse_setup(
    args: &[OsString],
    default_cmds: &[&str],
    default_dir: impl FnOnce() -> Result<PathBuf>,
    usage: &str,
) -> Result<SetupArgs> {
    let mut dir: Option<PathBuf> = None;
    let mut add: Vec<String> = Vec::new();
    let mut only: Option<Vec<String>> = None;
    let mut rc = true;
    let mut mount_root: Option<PathBuf> = None;
    let mut hook = true;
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
            "--no-rc" | "--no-path" => rc = false,
            "--mount-root" => mount_root = Some(PathBuf::from(value(&mut it)?)),
            "--no-hook" => hook = false,
            other => return Err(anyhow!("不认识的参数 {other}\n{usage}")),
        }
    }
    let mut cmds: Vec<String> = match only {
        Some(o) => o,
        None => default_cmds.iter().map(|s| s.to_string()).collect(),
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
    Ok(SetupArgs { dir, cmds, rc, mount_root, hook })
}
