//! rfs-run 的实现（Windows 服务器）。
//!
//! 和 Linux 版的区别：
//!   - 和 rfs-mounter.exe 之间用命名管道（`\\.\pipe\rfs-exec-<用户名>`）；
//!   - 代理不是符号链接，而是 rfs-run.exe 的同名副本（cargo.exe、npm.exe ……，优先用硬链接，几乎不占空间），
//!     程序按自己的文件名知道自己是哪条命令；
//!   - 退回服务器运行真正的命令时不能“替换进程”，而是启动它、等它结束、把退出码带回去；
//!   - Windows 的 PATH 是“系统 PATH 在前，用户 PATH 在后”：只有写进系统 PATH 才能排在
//!     `C:\Program Files\nodejs`、dotnet 这类系统级安装之前，所以 setup 优先写系统 PATH（需要管理员），
//!     不是管理员时退而写用户 PATH，并提醒你。

use super::common::{self, Remote, SetupArgs};
use anyhow::{anyhow, Result};
use rfs_proto::{ExecIn, ExecSignal};
use std::ffi::OsString;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient};
use tokio::sync::mpsc;

/// PowerShell 集成脚本：把命令历史放进 PSReadLine 的历史，按 ↑ 找回并重新运行；
/// 挂载目录里按路径启动的程序交给你的电脑运行（需要 `ps_block` 在前面写好 RFS_HOOK_ROOT / RFS_RUN_BIN）。
const PS_PROFILE: &str = include_str!("../../shell/profile.ps1");

/// 写进 PowerShell profile 的那一段：先是挂载目录和 rfs-run.exe 的位置（知道挂载目录时），再是 profile.ps1。
fn ps_block(a: &SetupArgs) -> String {
    let q = |p: &Path| p.to_string_lossy().replace('\'', "''");
    let mut b = String::new();
    if let Some(root) = &a.mount_root {
        b.push_str(&format!("$env:RFS_HOOK_ROOT = '{}'\n", q(root)));
        b.push_str(&format!("$env:RFS_RUN_BIN = '{}'\n", q(&a.dir.join("rfs-run.exe"))));
    }
    b.push_str(PS_PROFILE);
    b
}

/// 加了 `rfs-run setup --proxies` 才会预先建立的常用命令代理。其余命令的代理由 rfs-mounter 按你电脑上的命令清单自动生成。
const DEFAULT_CMDS: &[&str] = &[
    // Rust
    "cargo", "rustc",
    // Node.js
    "node", "npm", "npx", "yarn", "pnpm", "bun", "deno", "tsc",
    // Python
    "python", "python3", "py", "pip", "pip3", "pytest", "uv", "poetry",
    // .NET / Go / Java
    "dotnet", "msbuild", "go", "java", "javac", "mvn", "gradle",
    // C / C++
    "make", "cmake", "ninja", "gcc", "g++", "clang", "clang++",
];

const USAGE: &str = "\
rfs-run —— 把服务器上的命令交给你的电脑执行（Windows 服务器）
（rfs-run 是 rfs-mounter.exe 以这个名字被调用时的身份，不是单独的程序；还没 setup、PATH 里没有 rfs-run 时，
  用 rfs-mounter.exe run 加同样的参数，例如 rfs-mounter.exe run doctor）

用法：
  rfs-run setup [--dir 目录] [--proxies] [--add a,b] [--only a,b] [--no-path]
        一次性设置：建立代理目录（默认 %USERPROFILE%\\.rfs\\bin）并把它加到 PATH 的最前面；
        之后只要你的电脑允许（rfs-provider --exec-allow '*'），rfs-mounter.exe 会按你电脑上【所有】命令自动生成同名的 .exe 代理
        （装了新工具 30 秒内就有）。--proxies 额外预先建立一批常用命令的代理，--add 追加，--only 只要指定的。
        同时把命令历史接进 PowerShell：按 ↑ 就能找回并重新运行 rfs-run 记下的命令。用管理员身份运行时写进系统 PATH（才能排在 C:\\Program Files 里的
        dotnet、node 之前）；否则写进用户 PATH，系统级安装的命令可能仍然排在它前面。
        --add 追加命令（例如 git），--only 只代理你指定的命令，--no-path 不修改 PATH。
        rfs-mounter.exe 在第一个开启了命令执行（--exec）的本地端连上来时会自动运行 `rfs-mounter run setup --auto`，通常不用手动运行；
        自动运行时 rfs-mounter.exe 是什么身份就写哪个 PATH：想写系统 PATH，就用管理员身份启动 rfs-mounter.exe（或手动以管理员运行一次 setup）。
  rfs-run remove [--dir 目录]     撤销 setup（之后 rfs-mounter.exe 也不再自动设置）
  rfs-run doctor                  检查当前环境：管道、PATH、当前目录
  rfs-run history [条数]          列出最近运行过的命令（默认 30 条）
  rfs-run again [序号]            重新运行历史里的一条（不给序号 = 最后一条；-2 = 倒数第二条）
  rfs-run [--] <命令> [参数...]    显式地让一条命令在你的电脑上执行（挂载盘里的程序也行：rfs-run .\\app.exe）

设置之后不需要再做任何事：在 rfs 挂载盘里直接敲 cargo build、npm test 即可。
新开的终端、重新连接的 VS Code 才会看到新的 PATH。
环境变量：RFS_EXEC_PIPE 指定命名管道名；RFS_RUN_BYPASS=1 强制在服务器上运行；
          RFS_HISTORY=0 不记命令历史；RFS_HISTORY_FILE 指定历史文件；
          RFS_RUN_ENV=A,B 额外把这些环境变量传给本地命令（本地端要用 --exec-env 放行）。";

/// `args[0]` 是调用名，`invoked` 是 exe 的文件名（不含 .exe，小写；见 `run::dispatch`）。
/// 程序按自己的文件名决定身份：cargo.exe 就是 cargo 的代理，rfs-run.exe 才是命令行工具本身。
pub fn main(args: Vec<OsString>, invoked: String) -> ! {
    if invoked != super::RUN_NAME {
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
        Some("history") => common::history_main(&args[2..]),
        Some("again") => again_main(&args[2..]),
        Some("--") => match args.get(2) {
            Some(cmd) => run_command(&cmd.to_string_lossy(), args[3..].to_vec()),
            None => {
                eprintln!("{USAGE}");
                2
            }
        },
        Some(_) => run_command(&args[1].to_string_lossy(), args[2..].to_vec()),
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

// ------------------------------------------------------------------ 运行命令

fn run_command(name: &str, args: Vec<OsString>) -> i32 {
    if std::env::var_os("RFS_RUN_BYPASS").is_some() {
        return exec_real(name, &args);
    }
    // 参数不是合法 UTF-8、或者是不带参数的交互式 REPL（没有伪终端，远程跑会很难用）：直接在服务器上运行
    let sargs: Option<Vec<String>> = args.iter().map(|a| a.to_str().map(String::from)).collect();
    if let Some(sargs) = sargs {
        let bare_repl = sargs.is_empty() && std::io::stdin().is_terminal();
        if !bare_repl {
            let cwd = std::env::current_dir()
                .ok()
                .and_then(|c| c.to_str().map(String::from))
                .unwrap_or_default();
            // 带路径的程序（`rfs-run .\app.exe`）发绝对路径：rfs-mounter 据此判断它在不在挂载盘里
            let remote_name = if name.contains(['/', '\\']) && !cwd.is_empty() {
                common::abs_lexical(Path::new(&cwd), name)
            } else {
                name.to_string()
            };
            let mut shown = vec![name.to_string()];
            shown.extend(sargs.iter().cloned());
            let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                Ok(rt) => rt,
                Err(_) => return exec_real(name, &args),
            };
            let res = rt.block_on(remote(&remote_name, sargs, &cwd, &shown));
            // 不能直接丢弃运行时：它会等待还卡在读 stdin 的阻塞线程，命令明明结束了却退不出来
            rt.shutdown_background();
            match res {
                Ok(Remote::Done(code)) => return code,
                Ok(Remote::Fallback { in_mount }) => {
                    // 当前目录在挂载盘里、但这条命令留在服务器上：记成 S
                    if in_mount {
                        common::record('S', &cwd, &shown);
                    }
                }
                Err(e) => {
                    eprintln!("rfs: {e:#}");
                    return 1;
                }
            }
        }
    }
    exec_real(name, &args)
}

/// `rfs-run again [序号]`：重新运行历史里的一条。在记录时的目录里运行（目录不在了就用当前目录）。
fn again_main(args: &[OsString]) -> i32 {
    let spec = args.first().map(|a| a.to_string_lossy().into_owned()).unwrap_or_default();
    let a = match common::find_again(&spec) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("rfs-run: {e}");
            return 1;
        }
    };
    eprintln!("rfs: 重新运行 #{}：{}", a.index, a.cmdline);
    if Path::new(&a.cwd).is_dir() {
        let _ = std::env::set_current_dir(&a.cwd);
    }
    match a.argv {
        Some(argv) if !argv.is_empty() => {
            let rest: Vec<OsString> = argv[1..].iter().map(OsString::from).collect();
            run_command(&argv[0], rest)
        }
        // 命令行里有我们不认识的写法：整行交给 cmd
        _ => run_command("cmd", vec![OsString::from("/C"), OsString::from(a.cmdline)]),
    }
}

/// 连接 rfs-mounter 的命名管道。没有这个管道 = rfs-mounter 没运行；管道正忙（别的 rfs-run 正在连）时稍等重试。
async fn connect_pipe(name: &str) -> Option<NamedPipeClient> {
    for _ in 0..20 {
        match ClientOptions::new().open(name) {
            Ok(c) => return Some(c),
            Err(e) if e.raw_os_error() == Some(231) => {
                // ERROR_PIPE_BUSY
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            Err(_) => return None,
        }
    }
    None
}

/// 问 rfs-mounter：这条命令该不该在本地执行？`shown` 是要记进历史的那一行。
async fn remote(name: &str, args: Vec<String>, cwd: &str, shown: &[String]) -> Result<Remote> {
    let fallback = Remote::Fallback { in_mount: false };
    let Some(stream) = connect_pipe(&rfs_proto::exec_pipe_name()).await else {
        return Ok(fallback);
    };
    if cwd.is_empty() {
        return Ok(fallback);
    }
    common::session(stream, name, args, cwd.to_string(), spawn_signals, || common::record('L', cwd, shown)).await
}

/// Ctrl-C、Ctrl-Break、关闭窗口：转发给本地的命令（本地端会结束整棵进程树）。连按三次 Ctrl-C 直接放弃等待。
fn spawn_signals(wtx: mpsc::UnboundedSender<ExecIn>) {
    use tokio::signal::windows;
    tokio::spawn(async move {
        let (Ok(mut c), Ok(mut b), Ok(mut close)) =
            (windows::ctrl_c(), windows::ctrl_break(), windows::ctrl_close())
        else {
            return;
        };
        let mut count = 0;
        loop {
            let sig = tokio::select! {
                _ = c.recv() => {
                    count += 1;
                    if count >= 3 {
                        std::process::exit(130);
                    }
                    if count == 1 { ExecSignal::Int } else { ExecSignal::Term }
                }
                _ = b.recv() => ExecSignal::Term,
                _ = close.recv() => ExecSignal::Term,
            };
            let _ = wtx.send(ExecIn::Signal(sig));
        }
    });
}

// ------------------------------------------------------------------ 在服务器上运行真正的命令

fn pathext() -> Vec<String> {
    std::env::var("PATHEXT")
        .unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_string())
        .split(';')
        .filter(|e| !e.is_empty())
        .map(|e| e.to_ascii_lowercase())
        .filter(|e| matches!(e.as_str(), ".com" | ".exe" | ".bat" | ".cmd"))
        .collect()
}

/// 自己所在的目录（规范化后）：代理们都在这里，找真正的命令时要跳过它。
fn shim_dir() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    std::fs::canonicalize(exe.parent()?).ok()
}

/// 在 PATH 里按顺序找命令，`skip` 是要跳过的目录（代理目录）。
fn find_in_path(name: &str, skip: Option<&Path>) -> Option<PathBuf> {
    let exts = pathext();
    let path = std::env::var_os("PATH").unwrap_or_default();
    for dir in std::env::split_paths(&path) {
        if let (Some(skip), Ok(c)) = (skip, std::fs::canonicalize(&dir)) {
            if c == skip {
                continue;
            }
        }
        for ext in &exts {
            let cand = dir.join(format!("{name}{ext}"));
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    None
}

/// 启动服务器上真正的命令，等它结束，把退出码带回去。
fn exec_real(name: &str, args: &[OsString]) -> i32 {
    let program = if name.contains(['/', '\\']) {
        PathBuf::from(name)
    } else {
        match find_in_path(name, shim_dir().as_deref()) {
            Some(p) => p,
            None => {
                eprintln!("'{name}' 不是内部或外部命令，也不是可运行的程序。");
                return 127;
            }
        }
    };
    // Ctrl-C 会同时发给我们和子进程：让子进程自己处理，我们不能被它杀掉
    std::thread::spawn(|| {
        if let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_all().build() {
            rt.block_on(async { while tokio::signal::ctrl_c().await.is_ok() {} });
        }
    });
    match std::process::Command::new(&program).args(args).status() {
        Ok(s) => s.code().unwrap_or(1),
        Err(e) => {
            eprintln!("rfs-run: 无法运行 {}：{e}", program.display());
            126
        }
    }
}

// ------------------------------------------------------------------ setup / remove / doctor

fn default_dir() -> Result<PathBuf> {
    let home = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .ok_or_else(|| anyhow!("找不到 USERPROFILE"))?;
    Ok(PathBuf::from(home).join(".rfs").join("bin"))
}

fn parse_setup(args: &[OsString]) -> Result<SetupArgs> {
    // Windows 没有 LD_PRELOAD 那样的钩子（hook_default = false，--hook 被接受但忽略）；
    // --mount-root 用于 PowerShell 的命令查找回调（rfs-mounter.exe 自动 setup 时会传）
    common::parse_setup(args, DEFAULT_CMDS, default_dir, false, USAGE)
}

fn same_len(a: &Path, b: &Path) -> bool {
    match (std::fs::metadata(a), std::fs::metadata(b)) {
        (Ok(x), Ok(y)) => x.len() == y.len(),
        _ => false,
    }
}

/// 用 PowerShell 改注册表里的 PATH（保留 %SystemRoot% 这类未展开的写法），并广播环境变量变化。
/// `add`：true 把 `dir` 放到最前面；false 把它去掉。返回实际改了哪一边（machine / user）。
fn ps_update_path(dir: &Path, add: bool) -> Result<String> {
    let d = dir.to_string_lossy().replace('\'', "''");
    let script = format!(
        r#"
$d='{d}'
$add=${add}
function Upd($hive,$sub){{
  $k=$hive.OpenSubKey($sub,$true)
  if($null -eq $k){{ throw 'no key' }}
  $p=[string]$k.GetValue('Path','','DoNotExpandEnvironmentNames')
  $parts=@($p -split ';' | Where-Object {{ $_ -and ($_.TrimEnd('\') -ne $d.TrimEnd('\')) }})
  if($add){{ $parts=@($d)+$parts }}
  $k.SetValue('Path',($parts -join ';'),[Microsoft.Win32.RegistryValueKind]::ExpandString)
  $k.Close()
}}
$m=[Microsoft.Win32.Registry]::LocalMachine
$u=[Microsoft.Win32.Registry]::CurrentUser
$done=@()
if($add){{
  try {{ Upd $m 'SYSTEM\CurrentControlSet\Control\Session Manager\Environment'; $done+='machine' }}
  catch {{ try {{ Upd $u 'Environment'; $done+='user' }} catch {{ }} }}
}} else {{
  try {{ Upd $m 'SYSTEM\CurrentControlSet\Control\Session Manager\Environment'; $done+='machine' }} catch {{ }}
  try {{ Upd $u 'Environment'; $done+='user' }} catch {{ }}
}}
[Environment]::SetEnvironmentVariable('RFS_RUN_TOUCH','1','User')
[Environment]::SetEnvironmentVariable('RFS_RUN_TOUCH',$null,'User')
($done -join ' ')
"#,
        d = d,
        add = if add { "true" } else { "false" }
    );
    let out = std::process::Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command", &script])
        .output()
        .map_err(|e| anyhow!("无法运行 powershell：{e}"))?;
    if !out.status.success() {
        return Err(anyhow!("powershell 修改 PATH 失败：{}", String::from_utf8_lossy(&out.stderr).trim()));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

const RC_BEGIN: &str = "# >>> rfs-run >>>";
const RC_END: &str = "# <<< rfs-run <<<";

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
        out.push_str(RC_BEGIN);
        out.push('\n');
        out.push_str(b.trim_end());
        out.push('\n');
        out.push_str(RC_END);
        out.push('\n');
    }
    out
}

/// “文档”文件夹的真实位置（可能被 OneDrive 重定向）：问 PowerShell 要。
fn documents_dir() -> Result<PathBuf> {
    let out = std::process::Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", "[Environment]::GetFolderPath('MyDocuments')"])
        .output()
        .map_err(|e| anyhow!("无法运行 powershell：{e}"))?;
    let p = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if !out.status.success() || p.is_empty() {
        return Err(anyhow!("没能得到“文档”文件夹的位置"));
    }
    Ok(PathBuf::from(p))
}

/// 在 Windows PowerShell 5.1 和 PowerShell 7 的“所有主机”profile 里加上（或去掉）我们的那一段。
/// 去掉时只改已经存在的文件。返回改动过的文件。
fn update_ps_profiles(block: Option<&str>) -> Result<Vec<String>> {
    let docs = documents_dir()?;
    let mut touched = Vec::new();
    for sub in ["WindowsPowerShell", "PowerShell"] {
        let p = docs.join(sub).join("profile.ps1");
        let old = std::fs::read_to_string(&p).unwrap_or_default();
        if block.is_none() && !p.exists() {
            continue;
        }
        let new = replace_block(&old, block);
        if new != old {
            if let Some(d) = p.parent() {
                std::fs::create_dir_all(d)?;
            }
            std::fs::write(&p, new)?;
            touched.push(p.display().to_string());
        }
    }
    Ok(touched)
}

/// 这次设置的内容摘要（见 `common::stamp_matches`）。
fn setup_stamp(a: &SetupArgs) -> String {
    let dir = a.dir.to_string_lossy().into_owned();
    let cmds = a.cmds.join(",");
    common::digest(&[
        common::self_identity().as_bytes(),
        dir.as_bytes(),
        cmds.as_bytes(),
        &[a.rc as u8],
        ps_block(a).as_bytes(),
    ])
}

fn setup(args: &[OsString]) -> Result<()> {
    let a = parse_setup(args)?;
    let stamp = setup_stamp(&a);
    if a.auto {
        if common::opted_out() {
            println!("你运行过 rfs-run remove，所以不自动设置（手动运行 rfs-mounter run setup 可以恢复）。");
            return Ok(());
        }
        if common::stamp_matches(&stamp) && a.dir.join("rfs-run.exe").is_file() {
            println!("服务器这边已经设置好了（{}），内容没有变化。", a.dir.display());
            return Ok(());
        }
    } else {
        common::set_opt_out(false);
    }
    setup_with(&a)?;
    common::write_stamp(&stamp);
    Ok(())
}

fn setup_with(a: &SetupArgs) -> Result<()> {
    std::fs::create_dir_all(&a.dir)?;
    let exe = std::fs::canonicalize(std::env::current_exe()?)?;
    let target = a.dir.join("rfs-run.exe");
    let same = std::fs::canonicalize(&target).map(|t| t == exe).unwrap_or(false);
    if !same {
        let _ = std::fs::remove_file(&target);
        if let Err(e) = std::fs::copy(&exe, &target) {
            // 正在运行的 rfs-run.exe 删不掉也覆盖不了（Windows 的限制）：旧的还能用，下次再换
            if !target.is_file() {
                return Err(e.into());
            }
            println!("{} 正在使用，暂时没能换成新版本（{e}）；等它结束后重新运行 rfs-run setup。", target.display());
        }
    }
    let (mut made, mut skipped) = (0, Vec::new());
    for c in &a.cmds {
        let link = a.dir.join(format!("{c}.exe"));
        if link.exists() {
            if same_len(&link, &target) {
                made += 1; // 已经是我们的代理（和 rfs-run.exe 一样大）
                continue;
            }
            skipped.push(c.clone()); // 目录里已经有别的同名文件：不覆盖
            continue;
        }
        // 硬链接几乎不占空间；不在同一个卷、不支持硬链接时才复制
        if std::fs::hard_link(&target, &link).is_err() {
            std::fs::copy(&target, &link)?;
        }
        made += 1;
    }
    if made > 0 {
        println!("已在 {} 里为 {made} 个常用命令建立代理。", a.dir.display());
    }
    println!(
        "其余命令的代理由 rfs-mounter.exe 按你电脑上的命令清单自动生成到 {}（需要 rfs-provider 带 --exec-allow '*'）。",
        a.dir.display()
    );
    if !skipped.is_empty() {
        println!("跳过（目录里已有同名的其他文件）：{}", skipped.join(", "));
    }
    if a.rc {
        // PowerShell：命令历史放进 PSReadLine，按 ↑ 就能找回
        match update_ps_profiles(Some(&ps_block(a))) {
            Ok(files) if !files.is_empty() => println!(
                "已把命令历史接进 PowerShell（{}）：新开的 PowerShell 里按 ↑ 就能找回并重新运行 rfs-run 记下的命令。cmd.exe 没有这个能力，用 rfs-run history / again。",
                files.join(", ")
            ),
            Ok(_) => {}
            Err(e) => println!("没能写入 PowerShell 的 profile：{e:#}（不影响其他功能；rfs-run history / again 照样能用）"),
        }
        match &a.mount_root {
            Some(r) => println!(
                "PowerShell 里在 {} 下按路径启动的程序（.\\app.exe）也会交给你的电脑运行；cmd.exe、Git Bash 里请用 rfs-run .\\app.exe。",
                r.display()
            ),
            None => println!("没有给 --mount-root：PowerShell 里按路径启动的程序不会被转发（加 --mount-root R: 重新运行 setup 可以开启）。"),
        }
        let scope = ps_update_path(&a.dir, true)?;
        if scope.contains("machine") {
            println!("已把它加到系统 PATH 的最前面（排在 C:\\Program Files 里的 dotnet、node 之前）。");
        } else if scope.contains("user") {
            println!("已把它加到用户 PATH 的最前面。");
            println!("注意：你不是管理员，没能写系统 PATH。Windows 的 PATH 是系统在前、用户在后，");
            println!("安装在 C:\\Program Files 里的 dotnet、node 等仍会排在代理前面；请用管理员身份重新运行 rfs-run setup。");
        } else {
            return Err(anyhow!("没能修改 PATH，请手动把 {} 加到 PATH 的最前面", a.dir.display()));
        }
        println!("新开的终端、重新连接的 VS Code 才会看到新的 PATH。");
    } else {
        println!("没有修改 PATH。请自己把 {} 加到 PATH 的最前面。", a.dir.display());
    }
    println!("检查：运行 rfs-run doctor；在 Claude Code 里让它执行 `where cargo`，第一行应当在 {} 里。", a.dir.display());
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
    let me = dir.join("rfs-run.exe");
    let mut n = 0;
    if me.exists() {
        if let Ok(rd) = std::fs::read_dir(&dir) {
            for e in rd.flatten() {
                let p = e.path();
                let is_exe = p.extension().map(|x| x.eq_ignore_ascii_case("exe")).unwrap_or(false);
                if is_exe && p != me && same_len(&p, &me) && std::fs::remove_file(&p).is_ok() {
                    n += 1;
                }
            }
        }
        // 正在运行的就是它自己时删不掉（Windows 不允许删除运行中的 exe），忽略即可
        let _ = std::fs::remove_file(&me);
        let _ = std::fs::remove_file(dir.join(".rfs-auto-shims"));
    }
    let _ = std::fs::remove_dir(&dir); // 空了才会删掉
    let _ = update_ps_profiles(None);
    let scope = ps_update_path(&dir, false).unwrap_or_default();
    common::set_opt_out(true);
    println!(
        "已删除 {n} 个代理；已从 PATH 里去掉：{}（rfs-mounter.exe 也不会再自动设置，手动 rfs-mounter run setup 可恢复）",
        if scope.is_empty() { "（没有需要清理的）" } else { scope.as_str() }
    );
    Ok(())
}

fn doctor() -> i32 {
    println!("rfs-run doctor");
    let pipe = rfs_proto::exec_pipe_name();
    println!("  命名管道：{pipe}");
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build();
    match rt {
        Ok(rt) => {
            let ok = rt.block_on(connect_pipe(&pipe)).is_some();
            rt.shutdown_background();
            if ok {
                println!("  连接 rfs-mounter：成功");
            } else {
                println!("  连接 rfs-mounter：失败——rfs-mounter.exe 没在运行，或不是同一个用户（RFS_EXEC_PIPE 可指定管道名）");
            }
        }
        Err(e) => println!("  无法创建运行时：{e}"),
    }
    if let Ok(cwd) = std::env::current_dir() {
        println!("  当前目录：{}", cwd.display());
    }
    match std::env::var("RFS_HOOK_ROOT") {
        Ok(r) if !r.is_empty() => println!("  PowerShell 按路径启动的程序：{r} 下的会交给你的电脑运行（当前 shell 已加载 profile）"),
        _ => println!("  PowerShell 按路径启动的程序：当前 shell 没有加载 rfs 的 profile（cmd、Git Bash、或 setup 时没有挂载目录），请用 rfs-run .\\app.exe"),
    }
    let me = shim_dir();
    for name in ["cargo", "npm", "dotnet"] {
        let first = find_in_path(name, None);
        let st = match &first {
            Some(f) => {
                let in_shim = match (&me, f.parent().and_then(|p| std::fs::canonicalize(p).ok())) {
                    (Some(m), Some(c)) => &c == m,
                    _ => false,
                };
                if in_shim {
                    format!("{}（rfs-run 代理，生效）", f.display())
                } else {
                    format!("{}（不是代理：代理目录不在 PATH 前面，或还没 setup）", f.display())
                }
            }
            None => "服务器上没有这个命令".to_string(),
        };
        println!("  where {name}（第一个）：{st}");
    }
    match common::history_file() {
        Some(f) => println!("  命令历史：{}（{} 条）", f.display(), rfs_proto::history_read(&f).len()),
        None => println!("  命令历史：已关闭（RFS_HISTORY=0）"),
    }
    if common::opted_out() {
        println!("  自动设置：已停用（你运行过 rfs-run remove；手动 rfs-mounter run setup 可恢复）");
    }
    println!("  能否在本地执行，还取决于你的电脑：rfs-provider 要带 --exec（或 --exec-allow，并设置 --pin）。");
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setup_args() {
        let v = |a: &[&str]| a.iter().map(OsString::from).collect::<Vec<_>>();
        // 默认不预先建立任何代理（rfs-mounter 会按本地的命令清单自动生成）
        let a = parse_setup(&v(&["--dir", "C:\\x", "--no-path"])).unwrap();
        assert!(a.cmds.is_empty() && !a.rc && !a.hook);
        let a = parse_setup(&v(&["--dir", "C:\\x", "--proxies", "--add", "git"])).unwrap();
        assert!(a.cmds.contains(&"cargo".to_string()) && a.cmds.contains(&"git".to_string()));
        assert!(parse_setup(&v(&["--only", "a\\b", "--dir", "C:\\x"])).is_err());
    }

    #[test]
    fn ps_block_has_root() {
        let v = |a: &[&str]| a.iter().map(OsString::from).collect::<Vec<_>>();
        let a = parse_setup(&v(&["--dir", "C:\\Users\\o'k\\.rfs\\bin", "--mount-root", "R:"])).unwrap();
        let b = ps_block(&a);
        assert!(b.starts_with("$env:RFS_HOOK_ROOT = 'R:'\n"));
        assert!(b.contains("$env:RFS_RUN_BIN = 'C:\\Users\\o''k\\.rfs\\bin\\rfs-run.exe'"));
        assert!(b.contains("PostCommandLookupAction"));
        let a = parse_setup(&v(&["--dir", "C:\\x"])).unwrap();
        assert!(ps_block(&a).starts_with("# rfs-run"));
    }

    #[test]
    fn profile_block_roundtrip() {
        let block = PS_PROFILE;
        let base = "Set-Alias ll Get-ChildItem\n";
        let once = replace_block(base, Some(block));
        assert!(once.contains(RC_BEGIN) && once.contains("Sync-RfsHistory") && once.starts_with(base));
        assert_eq!(replace_block(&once, Some(block)), once);
        assert_eq!(replace_block(&once, None).trim_end(), base.trim_end());
    }
}
