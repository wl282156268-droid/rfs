//! rfs-run 的实现（Linux 和 macOS 服务器）。
//!
//! 让“挂载目录里的任何命令”走到这里：
//!   Linux  1. LD_PRELOAD 钩子（`hook/rfs_hook.c`）：进程的工作目录在挂载目录里时，启动任何程序都改为启动
//!             `rfs-run __hook ...`。不用任何代理，覆盖一切：只装在你电脑上的工具、./gradlew、刚在本地编出来的程序，
//!             以及它们启动的子命令。
//!          2. command_not_found_handle：服务器上根本没有的命令，bash 找不到时转给 `rfs-run --nf`。
//!   macOS  系统自带的 shell 受 SIP 保护，会丢掉 DYLD_INSERT_LIBRARIES，钩子管不到它们启动的命令，所以默认的做法是：
//!          rfs-mounter 按你电脑上的命令清单自动生成同名符号链接（代理），加上 zsh 的 command_not_found_handler。
//!          钩子仍然可以用 `rfs-run setup --hook` 打开（适合用 Homebrew 的 bash / zsh 的人），但默认不开：
//!          架构对不上的进程会被 dyld 直接终止，风险比收益大。
//! 不管哪条路，`rfs-run` 都会先问 rfs-mounter：这条命令该不该在本地执行？不该就原样在服务器上运行。
//! 每条经过 rfs-run 的命令都会记进命令历史（~/.rfs/history），shell 集成脚本把它放进 shell 的历史里，按 ↑ 就能重新运行。

use super::common::{self, Remote, SetupArgs};
use anyhow::{anyhow, Result};
use rfs_proto::{ExecIn, ExecSignal};
use std::ffi::OsString;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::net::UnixStream;
use tokio::signal::unix::{signal, SignalKind};
use tokio::sync::mpsc;

/// 钩子的 C 源码，内置在 rfs-mounter 里，`rfs-run setup` 用服务器上的 cc 编译它（这样不用为每种 libc 预编译）。
const HOOK_C: &str = include_str!("../../hook/rfs_hook.c");
/// shell 集成脚本：`rfs-run setup` 把它们装到 ~/.rfs/，`rfs-run remove` 删掉。
const INIT_BASH: &str = include_str!("../../shell/init.bash");
const INIT_ZSH: &str = include_str!("../../shell/init.zsh");

/// 预加载库用的环境变量：Linux 是 LD_PRELOAD，macOS 是 DYLD_INSERT_LIBRARIES。
#[cfg(target_os = "macos")]
const PRELOAD_VAR: &str = "DYLD_INSERT_LIBRARIES";
#[cfg(not(target_os = "macos"))]
const PRELOAD_VAR: &str = "LD_PRELOAD";
#[cfg(target_os = "macos")]
const HOOK_LIB_NAME: &str = "librfs_hook.dylib";
#[cfg(not(target_os = "macos"))]
const HOOK_LIB_NAME: &str = "librfs_hook.so";

/// 加了 `rfs-run setup --proxies` 才会建立的常用命令代理。默认不建立任何代理：Linux 上钩子已经覆盖任意命令。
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
（rfs-run 是 rfs-mounter 以这个名字被调用时的身份，不是单独的程序；还没 setup、PATH 里没有 rfs-run 时，
  用 rfs-mounter run 加同样的参数，例如 rfs-mounter run doctor）

用法：
  rfs-run setup [--mount-root 目录] [--dir 目录] [--hook | --no-hook] [--proxies] [--add a,b] [--only a,b] [--no-rc]
        一次性设置（需要的话重复运行也没关系）：
          1. 钩子（Linux 默认启用）：编译并启用 LD_PRELOAD 钩子，之后在 rfs 挂载目录里启动的【任何】程序，都会先问
             rfs-mounter 该不该在你的电脑上执行。需要服务器上有 cc / gcc；--mount-root 是 rfs-mounter 的挂载根目录，
             rfs-mounter 在运行时可以省略。macOS 默认不启用（见下），--hook 可以打开；
          2. 给 bash / zsh 装上集成脚本：服务器上没有、只装在你电脑上的命令也能直接敲；
             把 rfs-run 记下的命令放进 shell 的历史，按 ↑ 就能找回并重新运行；
          3. 代理：默认不建立。macOS 上 rfs-mounter 会按你电脑上的命令清单自动生成；--proxies 额外建立一批常用命令的代理，
             --add 追加、--only 只要指定的。
        目录默认：root 用 /usr/local/bin，普通用户用 ~/.rfs/bin。环境变量写进 ~/.profile、~/.bashrc、~/.zshrc
        里已有的那些（--no-rc 不修改），新开终端后生效。
        rfs-mounter 在第一个开启了命令执行（--exec）的本地端连上来时会自动运行 `rfs-mounter run setup --auto`，通常不用手动运行；
        --auto 在内容没变时什么都不做。
  rfs-run remove [--dir 目录]     撤销 setup（命令历史会保留；之后 rfs-mounter 也不再自动设置）
  rfs-run doctor                  检查当前环境：socket、钩子、PATH、当前目录是否在挂载里
  rfs-run history [条数]          列出最近运行过的命令（默认 30 条）
  rfs-run again [序号]            重新运行历史里的一条（不给序号 = 最后一条；-2 = 倒数第二条）
  rfs-run [--] <命令> [参数...]    显式地让一条命令在你的电脑上执行

环境变量：RFS_EXEC_SOCK 指定 rfs-mounter 的本机 socket；RFS_RUN_BYPASS=1 强制在服务器上运行；
          RFS_HOOK_DISABLE=1 暂时关掉钩子；RFS_HOOK_SKIP=a,b 这些命令永远不拦截；
          RFS_HISTORY=0 不记命令历史；RFS_HISTORY_FILE 指定历史文件；
          RFS_RUN_ENV=A,B 额外把这些环境变量传给本地命令（本地端要用 --exec-env 放行）。";

/// 启动时环境里是不是已经有 RFS_HOOK_DISABLE（用户自己设的）。
static HOOK_WAS_DISABLED: AtomicBool = AtomicBool::new(false);

/// 启动真正的命令之前，把我们为自己设的 RFS_HOOK_DISABLE 去掉（用户自己设的则保留），
/// 这样被启动的命令和它的子进程仍然受钩子管。
fn restore_hook_env(cmd: &mut std::process::Command) {
    if !HOOK_WAS_DISABLED.load(Ordering::SeqCst) {
        cmd.env_remove("RFS_HOOK_DISABLE");
    }
}

/// `args[0]` 是调用名（rfs-run 或代理的命令名），`invoked` 是分流时认出的名字（见 `run::dispatch`）。
pub fn main(args: Vec<OsString>, invoked: String) -> ! {
    // macOS 接力用的 env（见 env_main）：必须在设置 RFS_HOOK_DISABLE 之前分流，它启动的程序要照常受钩子管
    if invoked == ENV_NAME || is_env_exe() {
        std::process::exit(env_main(&args[1..]));
    }
    // 以 glibc 动态链接的开发版会被 LD_PRELOAD 拦截自己的 exec（发布用的 musl 静态版不受影响），
    // 变成无限递归地启动自己。所以在自己的进程里先关掉钩子；启动真正的命令时再把这个开关去掉（见 restore_hook_env）。
    HOOK_WAS_DISABLED.store(std::env::var_os("RFS_HOOK_DISABLE").is_some(), Ordering::SeqCst);
    std::env::set_var("RFS_HOOK_DISABLE", "1");

    // 以别的名字被调用（比如符号链接 cargo -> rfs-run）：它就是那条命令的代理
    if invoked != super::RUN_NAME {
        std::process::exit(launch(true, &invoked, &OsString::from(&invoked), args[1..].to_vec()));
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
        Some("__hook") => hook_main(&args[2..]),
        Some("--nf") => nf_main(&args[2..]),
        Some("--") => match args.get(2) {
            Some(cmd) => explicit(cmd, args[3..].to_vec()),
            None => {
                eprintln!("{USAGE}");
                2
            }
        },
        Some(_) => explicit(&args[1], args[2..].to_vec()),
    };
    std::process::exit(code);
}

/// macOS 接力用的 env 的名字：setup 在代理目录里放一个 rfs-run 的硬链接（或副本）叫这个名字。
const ENV_NAME: &str = "rfs-env";

/// 钩子把 /usr/bin/env 换成 rfs-env 时，argv[0] 保持原样（还是 env），所以 macOS 上要看程序文件本身的名字。
fn is_env_exe() -> bool {
    #[cfg(target_os = "macos")]
    {
        std::env::current_exe()
            .ok()
            .and_then(|p| p.file_name().map(|n| n == ENV_NAME))
            .unwrap_or(false)
    }
    #[cfg(not(target_os = "macos"))]
    false
}

/// rfs-env：macOS 的 /usr/bin/env 受 SIP 保护，启动时会丢掉钩子（DYLD_INSERT_LIBRARIES），
/// `#!/usr/bin/env python3` 这样的脚本就断了链。钩子把它换成 rfs-env（不受保护，钩子能传下去）。
/// 只实现脚本第一行和日常用到的写法：-i / -、-u 名字、-S 字符串、名字=值、--；别的选项和不带命令的用法交回系统的 /usr/bin/env。
fn env_main(args: &[OsString]) -> i32 {
    use std::os::unix::process::CommandExt;
    let system_env = || -> i32 {
        let e = std::process::Command::new("/usr/bin/env").args(args).exec();
        eprintln!("env: {e}");
        126
    };
    let mut items: std::collections::VecDeque<OsString> = args.iter().cloned().collect();
    let (mut clear, mut unset, mut set) = (
        false,
        Vec::<OsString>::new(),
        Vec::<(OsString, OsString)>::new(),
    );
    while let Some(a) = items.front().cloned() {
        let s = a.to_string_lossy().into_owned();
        items.pop_front();
        if s == "-" || s == "-i" || s == "--ignore-environment" {
            clear = true;
        } else if s == "-u" || s == "--unset" {
            match items.pop_front() {
                Some(n) => unset.push(n),
                None => return system_env(),
            }
        } else if let Some(n) = s.strip_prefix("--unset=") {
            unset.push(n.into());
        } else if s.len() > 2 && s.starts_with("-u") {
            unset.push(s[2..].into());
        } else if s == "-S"
            || s == "--split-string"
            || s.starts_with("--split-string=")
            || (s.len() > 2 && s.starts_with("-S"))
        {
            let text = if s == "-S" || s == "--split-string" {
                match items.pop_front() {
                    Some(t) => t.to_string_lossy().into_owned(),
                    None => return system_env(),
                }
            } else if let Some(t) = s.strip_prefix("--split-string=") {
                t.to_string()
            } else {
                s[2..].to_string()
            };
            let Some(parts) = split_env_string(&text) else {
                return system_env();
            };
            for p in parts.into_iter().rev() {
                items.push_front(p.into());
            }
        } else if s == "--" {
            break;
        } else if s.starts_with('-') {
            return system_env();
        } else {
            items.push_front(a);
            break;
        }
    }
    while let Some(a) = items.front() {
        let s = a.to_string_lossy();
        match s.find('=') {
            Some(i) if i > 0 => {
                set.push((s[..i].into(), s[i + 1..].into()));
                items.pop_front();
            }
            _ => break,
        }
    }
    let Some(prog) = items.pop_front() else {
        return system_env();
    };
    let mut cmd = std::process::Command::new(&prog);
    cmd.args(items);
    if clear {
        cmd.env_clear();
    }
    for u in &unset {
        cmd.env_remove(u);
    }
    for (k, v) in &set {
        cmd.env(k, v);
    }
    let e = cmd.exec();
    eprintln!("env: {}: {e}", prog.to_string_lossy());
    if e.kind() == std::io::ErrorKind::NotFound {
        127
    } else {
        126
    }
}

/// `env -S` 的拆分：按空白分开，支持单引号、双引号和反斜杠转义（不展开变量）。引号不配对返回 None。
fn split_env_string(s: &str) -> Option<Vec<String>> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut have = false;
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        match c {
            ' ' | '\t' | '\n' => {
                if have {
                    out.push(std::mem::take(&mut cur));
                    have = false;
                }
            }
            '\'' => {
                have = true;
                loop {
                    match chars.next()? {
                        '\'' => break,
                        c => cur.push(c),
                    }
                }
            }
            '"' => {
                have = true;
                loop {
                    match chars.next()? {
                        '"' => break,
                        '\\' => cur.push(chars.next()?),
                        c => cur.push(c),
                    }
                }
            }
            '\\' => {
                have = true;
                cur.push(chars.next()?);
            }
            c => {
                have = true;
                cur.push(c);
            }
        }
    }
    if have {
        out.push(cur);
    }
    Some(out)
}

/// macOS 的“接力”：受 SIP 保护的 shell / env 和替换它们的不受保护的程序（见 hook/rfs_hook.c 开头）。
#[derive(Debug, Clone, PartialEq)]
struct Relay {
    zsh: Option<PathBuf>,
    bash: Option<PathBuf>,
    /// 受保护的路径 → 替换它的程序
    map: Vec<(&'static str, PathBuf)>,
}

/// 到哪里找不受保护的 shell：Homebrew（Apple 芯片、Intel）和 MacPorts。
#[cfg(target_os = "macos")]
const RELAY_DIRS: &[&str] = &["/opt/homebrew/bin", "/usr/local/bin", "/opt/local/bin"];

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
impl Relay {
    /// 在 `dirs` 里找 zsh / bash / dash。至少要有 zsh 或 bash，否则返回 None（那就没法接力）。
    /// `env_bin` 是代理目录里的 rfs-env（还不一定存在）。
    fn find(dirs: &[PathBuf], env_bin: &Path) -> Option<Relay> {
        let me = std::env::current_exe()
            .ok()
            .and_then(|p| std::fs::canonicalize(p).ok());
        let find = |name: &str| -> Option<PathBuf> {
            dirs.iter().map(|d| d.join(name)).find(|p| {
                let Ok(real) = std::fs::canonicalize(p) else {
                    return false;
                };
                // 指回系统自带的（/bin、/usr/bin）那份，或者是我们自己的代理：都不算
                is_executable(p)
                    && !real.starts_with("/bin")
                    && !real.starts_with("/usr/bin")
                    && !real.starts_with("/System")
                    && Some(&real) != me.as_ref()
                    && !p.to_string_lossy().contains([':', '='])
            })
        };
        let (zsh, bash, dash) = (find("zsh"), find("bash"), find("dash"));
        if zsh.is_none() && bash.is_none() {
            return None;
        }
        let mut map: Vec<(&'static str, PathBuf)> = Vec::new();
        if let Some(z) = &zsh {
            map.push(("/bin/zsh", z.clone()));
        }
        if let Some(b) = &bash {
            map.push(("/bin/bash", b.clone()));
        }
        if let Some(d) = &dash {
            map.push(("/bin/dash", d.clone()));
        }
        // /bin/sh：bash 以 sh 的名字运行时进入 POSIX 模式，和 macOS 自带的 /bin/sh 一样；没有 bash 就用 dash，再不行用 zsh（它也会模拟 sh）
        if let Some(sh) = bash.clone().or(dash).or_else(|| zsh.clone()) {
            map.push(("/bin/sh", sh));
        }
        if !env_bin.to_string_lossy().contains([':', '=']) {
            map.push(("/usr/bin/env", env_bin.to_path_buf()));
        }
        Some(Relay { zsh, bash, map })
    }

    /// 写进 RFS_HOOK_SHELLS 的对照表
    fn shells_var(&self) -> String {
        self.map
            .iter()
            .map(|(k, v)| format!("{k}={}", v.display()))
            .collect::<Vec<_>>()
            .join(":")
    }

    /// 要写进 shell 配置的环境变量
    fn env_lines(&self) -> Vec<(String, String)> {
        let mut v = vec![("RFS_HOOK_SHELLS".to_string(), self.shells_var())];
        if let Some(z) = &self.zsh {
            v.push(("RFS_ZSH".into(), z.display().to_string()));
        }
        if let Some(b) = &self.bash {
            v.push(("RFS_BASH".into(), b.display().to_string()));
        }
        v
    }
}

/// 这台 macOS 上的接力设置（其他系统总是 None）。
fn find_relay(dir: &Path) -> Option<Relay> {
    #[cfg(target_os = "macos")]
    {
        let dirs: Vec<PathBuf> = RELAY_DIRS.iter().map(PathBuf::from).collect();
        Relay::find(&dirs, &dir.join(ENV_NAME))
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = dir;
        None
    }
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

fn is_tty(fd: i32) -> bool {
    unsafe { libc::isatty(fd) == 1 }
}

// ------------------------------------------------------------------ 运行命令

/// 显式调用 `rfs-run <命令> ...`：带斜杠的当成路径，否则按名字。
fn explicit(cmd: &OsString, args: Vec<OsString>) -> i32 {
    let s = cmd.to_string_lossy().into_owned();
    if s.contains('/') {
        launch(false, &s, cmd, args)
    } else {
        launch(true, &s, cmd, args)
    }
}

/// 启动一条命令：能在本地执行就在本地，否则（或者不该在本地）原样在服务器上运行。
/// `search`：`file` 是命令名，需要按 PATH 查找；否则 `file` 是路径（相对当前目录）。
fn launch(search: bool, file: &str, argv0: &OsString, args: Vec<OsString>) -> i32 {
    // 发给 rfs-mounter 的“命令”：裸命令名原样发，路径发绝对路径（它会判断是不是在挂载目录里）
    let remote_argv0 = if file.contains('/') {
        match std::env::current_dir() {
            Ok(cwd) => common::abs_lexical(&cwd, file),
            Err(_) => file.to_string(),
        }
    } else {
        file.to_string()
    };
    run_with(&remote_argv0, args, |a| exec_real(search, file, argv0, a))
}

/// 先问 rfs-mounter；能在本地执行就返回本地的退出码，否则调用 `real`（它通常会 exec，不再返回）。
/// 过程中把命令记进命令历史：在你的电脑上执行的记 L（命令一开始就记，长时间运行的命令也马上能在历史里找到），
/// 在挂载目录里但留在服务器上的记 S，和 rfs 无关的（当前目录不在挂载里）不记。
fn run_with(remote_argv0: &str, args: Vec<OsString>, real: impl FnOnce(&[OsString]) -> i32) -> i32 {
    if std::env::var_os("RFS_RUN_BYPASS").is_some() {
        return real(&args);
    }
    // 参数不是合法 UTF-8、或者是不带参数的交互式 REPL（没有伪终端，远程跑会很难用）：直接在服务器上运行
    let sargs: Option<Vec<String>> = args.iter().map(|a| a.to_str().map(String::from)).collect();
    if let Some(sargs) = sargs {
        let bare_repl = sargs.is_empty() && is_tty(0);
        if !bare_repl {
            let cwd = std::env::current_dir()
                .ok()
                .and_then(|c| c.to_str().map(String::from))
                .unwrap_or_default();
            let shown = common::display_argv(&cwd, remote_argv0, &sargs);
            let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                Ok(rt) => rt,
                Err(_) => return real(&args),
            };
            let res = rt.block_on(remote(remote_argv0, sargs, &cwd, &shown));
            // 不能直接丢弃运行时：它会等待还卡在读 stdin 的阻塞线程，命令明明结束了却退不出来
            rt.shutdown_background();
            match res {
                Ok(Remote::Done(code)) => return code,
                Ok(Remote::Fallback { in_mount }) => {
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
    real(&args)
}

/// 钩子入口：`rfs-run __hook <p|x> <file> <argv0> [参数...]`（由 librfs_hook.so 在拦截 exec 时构造）。
fn hook_main(args: &[OsString]) -> i32 {
    if args.len() < 3 {
        eprintln!("rfs-run: __hook 参数不足（这是给 librfs_hook.so 内部使用的）");
        return 2;
    }
    let search = args[0] == "p";
    let argv0 = &args[2];
    let rest = args[3..].to_vec();
    match args[1].to_str() {
        Some(file) => launch(search, file, argv0, rest),
        // 路径不是合法 UTF-8：没法发给 rfs-mounter，直接照原样运行
        None => exec_real(false, &args[1].to_string_lossy(), argv0, &rest),
    }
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
            explicit(&OsString::from(&argv[0]), rest)
        }
        // 命令行里有我们不认识的写法：整行交给 sh
        _ => explicit(&OsString::from("sh"), vec![OsString::from("-c"), OsString::from(a.cmdline)]),
    }
}

/// command_not_found 入口：`rfs-run --nf <命令> [参数...]`（bash 的 command_not_found_handle 调用它）。
/// 服务器上找不到这个命令；如果你的电脑上有，就在本地执行，否则报和平时一样的错误。
fn nf_main(args: &[OsString]) -> i32 {
    let Some(cmd) = args.first() else {
        return 127;
    };
    let name = cmd.to_string_lossy().into_owned();
    let not_found = |_: &[OsString]| -> i32 {
        eprintln!("{name}: command not found");
        127
    };
    if name.contains('/') {
        return not_found(&[]);
    }
    run_with(&name, args[1..].to_vec(), not_found)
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

/// 问 rfs-mounter：这条命令该不该在本地执行？`shown` 是要记进历史的那一行。
async fn remote(argv0: &str, args: Vec<String>, cwd: &str, shown: &[String]) -> Result<Remote> {
    let fallback = Remote::Fallback { in_mount: false };
    let Some(sock_path) = find_socket() else {
        return Ok(fallback);
    };
    let stream = match UnixStream::connect(&sock_path).await {
        Ok(s) => s,
        Err(_) => return Ok(fallback),
    };
    if cwd.is_empty() {
        return Ok(fallback);
    }
    common::session(stream, argv0, args, cwd.to_string(), spawn_signals, || {
        common::record('L', cwd, shown)
    })
    .await
}

/// Ctrl-C / kill：转发给本地的命令。连按三次 Ctrl-C 直接放弃等待。
fn spawn_signals(wtx: mpsc::UnboundedSender<ExecIn>) {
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

// ------------------------------------------------------------------ 在服务器上运行真正的命令

fn is_executable(p: &Path) -> bool {
    std::fs::metadata(p)
        .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

/// 在服务器上运行真正的命令，用 exec 替换当前进程，所以 argv[0]、环境变量、工作目录都和没拦截时一样。
/// `search` 为真且 `file` 是命令名时，在 PATH 里查找，跳过指向 rfs-run 自己的代理；否则 `file` 就是路径。
fn exec_real(search: bool, file: &str, argv0: &OsString, args: &[OsString]) -> i32 {
    if file.contains('/') || !search {
        let mut cmd = std::process::Command::new(file);
        cmd.arg0(argv0).args(args);
        restore_hook_env(&mut cmd);
        let err = cmd.exec();
        eprintln!("rfs-run: {file}: {err}");
        return if err.kind() == std::io::ErrorKind::NotFound { 127 } else { 126 };
    }
    let me = std::env::current_exe().ok().and_then(|p| std::fs::canonicalize(p).ok());
    let me_id = me.as_ref().and_then(|p| std::fs::metadata(p).ok()).map(|m| (m.dev(), m.ino()));
    let path = std::env::var_os("PATH").unwrap_or_default();
    for dir in std::env::split_paths(&path) {
        let cand = dir.join(file);
        if !is_executable(&cand) {
            continue;
        }
        if let Ok(c) = std::fs::canonicalize(&cand) {
            // 这是代理自己：指向 rfs-run 的符号链接，或者就是这个程序（含硬链接）。
            // 用 `rfs-mounter run <命令>` 调用时 me 是 rfs-mounter，代理指向的是代理目录里的 rfs-run，所以也要按名字认。
            let same_file = std::fs::metadata(&c).ok().map(|m| (m.dev(), m.ino())) == me_id && me_id.is_some();
            if Some(&c) == me.as_ref() || same_file || c.file_name().map(|n| n == super::RUN_NAME).unwrap_or(false) {
                continue;
            }
        }
        let shown = cand.display().to_string();
        let mut cmd = std::process::Command::new(&cand);
        cmd.arg0(argv0).args(args);
        restore_hook_env(&mut cmd);
        let err = cmd.exec(); // 成功就不会返回
        eprintln!("rfs-run: 无法执行 {shown}：{err}");
        return 126;
    }
    eprintln!("{file}: command not found");
    127
}

// ------------------------------------------------------------------ setup / remove / doctor

const RC_BEGIN: &str = "# >>> rfs-run >>>";
const RC_END: &str = "# <<< rfs-run <<<";

fn home() -> Result<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| anyhow!("找不到 HOME"))
}

fn is_root() -> bool {
    unsafe { libc::geteuid() == 0 }
}

/// 代理默认放的目录：root 用 /usr/local/bin（在默认 PATH 里排在 /usr/bin 之前，不用改 shell 配置）；
/// 普通用户用 ~/.rfs/bin（需要写进 PATH）。
fn default_dir() -> Result<PathBuf> {
    if is_root() {
        Ok(PathBuf::from("/usr/local/bin"))
    } else {
        Ok(home()?.join(".rfs").join("bin"))
    }
}

/// 钩子库放的位置：root 用 /usr/local/lib，普通用户用 ~/.rfs/lib。
fn hook_lib_path() -> Result<PathBuf> {
    if is_root() {
        Ok(PathBuf::from("/usr/local/lib").join(HOOK_LIB_NAME))
    } else {
        Ok(home()?.join(".rfs").join("lib").join(HOOK_LIB_NAME))
    }
}

/// 这些目录在系统默认的 PATH 里本来就排在真正的命令前面，不需要再改 shell 配置里的 PATH。
fn is_system_front_dir(d: &Path) -> bool {
    d == Path::new("/usr/local/bin")
}

fn parse_setup(args: &[OsString]) -> Result<SetupArgs> {
    // Linux 默认启用钩子；macOS 在找到不受 SIP 保护的 shell（Homebrew 的 zsh / bash）时默认启用（见 Relay）
    let mut a = common::parse_setup(args, DEFAULT_CMDS, default_dir, cfg!(target_os = "linux"), USAGE)?;
    if cfg!(target_os = "macos") && !args.iter().any(|x| x == "--hook" || x == "--no-hook") {
        a.hook = find_relay(&a.dir).is_some();
    }
    Ok(a)
}

fn is_our_link(p: &Path) -> bool {
    std::fs::read_link(p)
        .map(|t| t == Path::new("rfs-run"))
        .unwrap_or(false)
}

/// rfs-mounter 启动时把挂载根目录记在 socket 旁边的 .root 文件里。
fn discover_mount_root() -> Option<PathBuf> {
    for sock in socket_candidates() {
        let f = PathBuf::from(format!("{}.root", sock.display()));
        if let Ok(s) = std::fs::read_to_string(&f) {
            let t = s.trim();
            if t.starts_with('/') && !t.is_empty() {
                return Some(PathBuf::from(t));
            }
        }
    }
    None
}

/// 用服务器上的 C 编译器编译钩子，并做一次自检：带着钩子启动 sh 能正常退出，才算成功。
fn build_hook(lib: &Path, relay: Option<&Relay>) -> Result<()> {
    let libdir = lib.parent().ok_or_else(|| anyhow!("钩子路径不合法"))?;
    std::fs::create_dir_all(libdir)?;
    let src = libdir.join(format!("rfs_hook.{}.c", std::process::id()));
    std::fs::write(&src, HOOK_C)?;
    let tmp = libdir.join(format!("{HOOK_LIB_NAME}.{}.tmp", std::process::id()));
    // 编译参数：macOS 先试通用二进制（arm64 + x86_64，这样 Rosetta 下的 x86_64 进程也能加载），不行再退回本机架构
    #[cfg(target_os = "macos")]
    let variants: Vec<Vec<&str>> = vec![
        vec!["-O2", "-dynamiclib", "-arch", "arm64", "-arch", "x86_64"],
        vec!["-O2", "-dynamiclib"],
    ];
    #[cfg(not(target_os = "macos"))]
    let variants: Vec<Vec<&str>> = vec![vec!["-O2", "-fPIC", "-shared"]];
    let mut compiled = false;
    let mut last_err = String::new();
    'outer: for cc in ["cc", "gcc", "clang"] {
        for flags in &variants {
            let mut cmd = std::process::Command::new(cc);
            cmd.args(flags).arg("-o").arg(&tmp).arg(&src);
            #[cfg(not(target_os = "macos"))]
            cmd.arg("-ldl");
            match cmd.output() {
                Ok(o) if o.status.success() => {
                    compiled = true;
                    break 'outer;
                }
                Ok(o) => last_err = format!("{cc}: {}", String::from_utf8_lossy(&o.stderr).trim()),
                Err(e) => {
                    last_err = format!("{cc}: {e}");
                    continue 'outer; // 没有这个编译器：换下一个
                }
            }
        }
    }
    let _ = std::fs::remove_file(&src);
    if !compiled {
        return Err(anyhow!(
            "编译钩子失败（{last_err}）。服务器上需要 C 编译器：macOS 运行 `xcode-select --install`，Alpine 用 `apk add gcc musl-dev`，\
             Debian/Ubuntu 用 `apt install gcc`。\n或者加 --no-hook 先不启用钩子（那样只有 command_not_found 和代理生效）。"
        ));
    }
    // 自检：带着钩子启动 sh，必须正常退出（RFS_HOOK_ROOT 指向不存在的目录，所以不会拦截任何东西）。
    // macOS 上系统的 sh 会丢掉钩子，自检就没有意义：用接力用的 shell
    let shell = relay.and_then(|r| r.zsh.clone().or_else(|| r.bash.clone())).unwrap_or_else(|| PathBuf::from("sh"));
    let ok = std::process::Command::new(&shell)
        .args(["-c", "true && ls / >/dev/null"])
        .env(PRELOAD_VAR, &tmp)
        .env("RFS_HOOK_ROOT", "/nonexistent-rfs-hook-selftest")
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !ok {
        let _ = std::fs::remove_file(&tmp);
        return Err(anyhow!("钩子编译成功但自检没通过（带着它启动 sh 失败），没有启用"));
    }
    if let Some(r) = relay {
        if let Err(e) = relay_selftest(&tmp, &shell, r) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
    }
    std::fs::rename(&tmp, lib)?;
    Ok(())
}

/// macOS 接力的自检：在一个假的“挂载目录”里，经过系统的 /bin/sh 启动 /bin/date，钩子要能一路传下去并拦截到它。
fn relay_selftest(lib: &Path, shell: &Path, r: &Relay) -> Result<()> {
    let t = std::env::temp_dir().join(format!("rfs-relay-test.{}", std::process::id()));
    let _ = std::fs::create_dir_all(t.join("m").join("x"));
    let out = std::process::Command::new(shell)
        .args(["-c", "/bin/sh -c 'cd \"$0\" && /bin/date'"])
        .arg(t.join("m").join("x"))
        .env(PRELOAD_VAR, lib)
        .env("RFS_HOOK_ROOT", t.join("m"))
        .env("RFS_RUN_BIN", "/bin/echo")
        .env("RFS_HOOK_SHELLS", r.shells_var())
        .env_remove("RFS_HOOK_DISABLE")
        .output();
    let _ = std::fs::remove_dir_all(&t);
    let out = out.map_err(|e| anyhow!("接力自检启动 {} 失败：{e}", shell.display()))?;
    let text = String::from_utf8_lossy(&out.stdout);
    if text.starts_with("__hook x /bin/date") {
        Ok(())
    } else {
        Err(anyhow!(
            "钩子编译成功，但接力自检没通过（经过 /bin/sh 启动的程序没被拦截，输出：{}），没有启用",
            text.trim()
        ))
    }
}

/// 写进 shell 配置的那一段：PATH（需要时）、钩子的环境变量、加载 shell 集成脚本。
/// 注意这一段会被 sh / dash 也读到：bash、zsh 专用的内容全部放在 ~/.rfs/init.bash、init.zsh 里，只在对应的 shell 里加载。
fn rc_block(dir: &Path, path_needed: bool, hook: Option<(&Path, &Path)>, extra: &[(String, String)]) -> String {
    let mut b = String::new();
    b.push_str(RC_BEGIN);
    b.push('\n');
    if path_needed {
        b.push_str(&format!("export PATH=\"{}:$PATH\"\n", dir.display()));
    }
    b.push_str(&format!("export RFS_RUN_BIN=\"{}\"\n", dir.join("rfs-run").display()));
    if let Some((lib, root)) = hook {
        b.push_str(&format!("export RFS_HOOK_ROOT=\"{}\"\n", root.display()));
        b.push_str(&format!(
            "case \":${{{var}:-}}:\" in *\":{lib}:\"*) ;; *) export {var}=\"{lib}${{{var}:+:${var}}}\" ;; esac\n",
            var = PRELOAD_VAR,
            lib = lib.display()
        ));
    }
    for (k, v) in extra {
        b.push_str(&format!("export {k}=\"{v}\"\n"));
    }
    // 非交互的 bash（Claude Code 的 Bash 工具之类）不读 rc 文件，但会读 BASH_ENV：让它们也有 command_not_found 处理
    b.push_str("[ -n \"${BASH_ENV:-}\" ] || export BASH_ENV=\"$HOME/.rfs/init.bash\"\n");
    b.push_str("if [ -n \"${BASH_VERSION:-}\" ] && [ -r \"$HOME/.rfs/init.bash\" ]; then . \"$HOME/.rfs/init.bash\"; fi\n");
    b.push_str("if [ -n \"${ZSH_VERSION:-}\" ] && [ -r \"$HOME/.rfs/init.zsh\" ]; then . \"$HOME/.rfs/init.zsh\"; fi\n");
    b.push_str(RC_END);
    b.push('\n');
    b
}

fn rfs_home() -> Result<PathBuf> {
    common::rfs_home()
}

fn write_init_files() -> Result<()> {
    let d = rfs_home()?;
    std::fs::create_dir_all(&d)?;
    std::fs::write(d.join("init.bash"), INIT_BASH)?;
    std::fs::write(d.join("init.zsh"), INIT_ZSH)?;
    Ok(())
}

/// 这次设置的内容摘要（见 `common::stamp_matches`）。
fn setup_stamp(a: &SetupArgs, root: Option<&Path>, relay: Option<&Relay>) -> String {
    let root = root.map(|r| r.to_string_lossy().into_owned()).unwrap_or_default();
    let dir = a.dir.to_string_lossy().into_owned();
    let cmds = a.cmds.join(",");
    let relay = relay.map(|r| r.shells_var()).unwrap_or_default();
    common::digest(&[
        relay.as_bytes(),
        common::self_identity().as_bytes(),
        dir.as_bytes(),
        root.as_bytes(),
        cmds.as_bytes(),
        &[a.hook as u8, a.rc as u8],
        HOOK_C.as_bytes(),
        INIT_BASH.as_bytes(),
        INIT_ZSH.as_bytes(),
    ])
}

fn setup(args: &[OsString]) -> Result<()> {
    let a = parse_setup(args)?;
    let root = a.mount_root.clone().or_else(discover_mount_root);
    let relay = if a.hook { find_relay(&a.dir) } else { None };
    let stamp = setup_stamp(&a, root.as_deref(), relay.as_ref());
    if a.auto {
        if common::opted_out() {
            println!("你运行过 rfs-run remove，所以不自动设置（手动运行 rfs-mounter run setup 可以恢复）。");
            return Ok(());
        }
        let hook_ok = !a.hook || hook_lib_path().map(|l| l.is_file()).unwrap_or(false);
        if common::stamp_matches(&stamp) && a.dir.join("rfs-run").is_file() && hook_ok {
            println!("服务器这边已经设置好了（{}），内容没有变化。", a.dir.display());
            return Ok(());
        }
    } else {
        common::set_opt_out(false);
    }
    if setup_with(&a, root, relay.as_ref())? {
        common::write_stamp(&stamp);
    }
    Ok(())
}

/// 真正的设置。返回 true = 要求的都做到了（钩子编译失败时返回 false，下次自动设置会再试）。
fn setup_with(a: &SetupArgs, root: Option<PathBuf>, relay: Option<&Relay>) -> Result<bool> {
    let mut complete = true;
    std::fs::create_dir_all(&a.dir)?;
    let exe = std::fs::canonicalize(std::env::current_exe()?)?;
    let target = a.dir.join("rfs-run");
    let same = std::fs::canonicalize(&target).map(|t| t == exe).unwrap_or(false);
    if !same {
        // 把自己（rfs-mounter）以 rfs-run 这个名字放进目录：之后符号链接用相对路径指向它，整个目录自包含，
        // 删掉或挪走下载的 rfs-mounter 也不影响。同一个文件系统上用硬链接（不占空间），否则复制一份。
        let _ = std::fs::remove_file(&target);
        if !linkable(&exe) || std::fs::hard_link(&exe, &target).is_err() {
            std::fs::copy(&exe, &target)?;
            std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755))?;
        }
    }

    // 1. PATH 里的同名代理（只在你明确要求时）
    if !a.cmds.is_empty() {
        let (mut made, mut skipped) = (0, Vec::new());
        for c in &a.cmds {
            let link = a.dir.join(c);
            if std::fs::symlink_metadata(&link).is_ok() {
                if is_our_link(&link) {
                    made += 1;
                } else {
                    skipped.push(c.clone()); // 目录里已经有别的同名文件：不覆盖
                }
                continue;
            }
            std::os::unix::fs::symlink("rfs-run", &link)?;
            made += 1;
        }
        println!("已在 {} 里为 {made} 个命令建立 PATH 代理。", a.dir.display());
        if !skipped.is_empty() {
            println!("跳过（目录里已有同名的其他文件）：{}", skipped.join(", "));
        }
    } else if cfg!(target_os = "macos") {
        println!("macOS：rfs-mounter 会按你电脑上的命令清单自动生成代理（放在 {}），不需要在这里建立。", a.dir.display());
    } else {
        println!("没有建立任何 PATH 代理（钩子直接拦截“启动程序”，不需要代理；想要的话加 --proxies）。");
    }

    // 2. 钩子
    let mut hook_info: Option<(PathBuf, PathBuf)> = None;
    let mut relay_on = false;
    if a.hook {
        match root {
            None => {
                complete = false;
                println!(
                    "没有启用钩子：不知道 rfs 挂载根目录。请先启动 rfs-mounter 再运行 setup，或者加 --mount-root <目录>。"
                )
            }
            Some(root) => {
                let lib = hook_lib_path()?;
                if relay.is_some() {
                    install_env_link(&a.dir, &target)?;
                }
                match build_hook(&lib, relay) {
                    Ok(()) => {
                        println!(
                            "已编译并启用钩子 {}：在 {} 里启动的任何程序，都会先问 rfs-mounter 该不该在你的电脑上执行。",
                            lib.display(),
                            root.display()
                        );
                        if let Some(r) = relay {
                            let names: Vec<String> = r.map.iter().map(|(k, v)| format!("{k} → {}", v.display())).collect();
                            println!("macOS：系统自带的 shell 受 SIP 保护会丢掉钩子，改用不受保护的同类程序接力：{}", names.join("，"));
                        }
                        hook_info = Some((lib, root));
                        relay_on = relay.is_some();
                    }
                    Err(e) => {
                        complete = false;
                        println!("没有启用钩子：{e:#}")
                    }
                }
            }
        }
    } else if cfg!(target_os = "macos") {
        println!("macOS：没有启用钩子：系统自带的 shell 受 SIP 保护会丢掉它，而这台电脑上没找到 Homebrew / MacPorts 的 zsh 或 bash。");
        println!("  现在靠自动生成的代理（按名字敲的命令）。想让 ./gradlew、./build.sh 这样按路径启动的程序也转发：");
        println!("  brew install zsh bash，然后再运行一次 rfs-mounter run setup。");
    }

    // 3. shell 集成脚本和 shell 配置
    if a.rc {
        write_init_files()?;
        let path_needed = !is_system_front_dir(&a.dir);
        let mut extra = Vec::new();
        if let (true, Some(r), Some((lib, _))) = (relay_on, relay, hook_info.as_ref()) {
            extra = r.env_lines();
            extra.push(("RFS_HOOK_LIB".to_string(), lib.display().to_string()));
        }
        let block = rc_block(&a.dir, path_needed, hook_info.as_ref().map(|(l, r)| (l.as_path(), r.as_path())), &extra);
        let touched = update_rc_files(Some(&block))?;
        println!("已安装 shell 集成脚本（~/.rfs/init.bash、init.zsh）并写入配置：{}", touched.join(", "));
        println!("它们提供：服务器上没有的命令也能直接敲；按 ↑ 就能找回并重新运行 rfs-run 记下的命令。");
        println!("新开一个终端（或重新登录）后生效；Claude Code、VS Code 服务端要在新的终端里重新启动，让它们继承新的环境。");
        println!("在已经打开的终端里想立刻生效，可以执行：  . ~/.profile");
    } else {
        println!("没有修改 shell 配置。需要自己把 {} 加进 PATH，并加载 ~/.rfs/init.bash / init.zsh（rfs-run setup 不带 --no-rc 会生成它们）。", a.dir.display());
    }
    println!("检查：运行 rfs-run doctor；看历史：rfs-run history。");
    Ok(complete)
}

/// 在代理目录里放 rfs-env（rfs-run 的硬链接，不行就复制）：必须是普通文件，不能是符号链接——
/// 钩子靠“程序文件和 RFS_RUN_BIN 不是同一个”来区分它和 rfs-run 本身。
fn install_env_link(dir: &Path, run: &Path) -> Result<()> {
    let p = dir.join(ENV_NAME);
    let same = match (std::fs::metadata(&p), std::fs::metadata(run)) {
        (Ok(a), Ok(b)) => a.ino() == b.ino() && a.dev() == b.dev(),
        _ => false,
    };
    if !same {
        let _ = std::fs::remove_file(&p);
        if std::fs::hard_link(run, &p).is_err() {
            std::fs::copy(run, &p)?;
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755))?;
        }
    }
    Ok(())
}

/// 能不能用硬链接代替复制：文件得是自己的、别人改不了。否则（比如 root 设置时 rfs-mounter 是普通用户的文件），
/// 那个用户改了它就等于改了 root PATH 里的程序，所以复制一份归自己所有的。
fn linkable(exe: &Path) -> bool {
    std::fs::metadata(exe)
        .map(|m| m.uid() == unsafe { libc::geteuid() } && m.permissions().mode() & 0o022 == 0)
        .unwrap_or(false)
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
    let _ = std::fs::remove_file(dir.join(ENV_NAME));
    let _ = std::fs::remove_dir(&dir); // 空了才会删掉
    if let Ok(lib) = hook_lib_path() {
        let _ = std::fs::remove_file(&lib);
    }
    if let Ok(d) = rfs_home() {
        let _ = std::fs::remove_file(d.join("init.bash"));
        let _ = std::fs::remove_file(d.join("init.zsh"));
    }
    let touched = update_rc_files(None)?;
    common::set_opt_out(true);
    println!(
        "已删除 {n} 个代理、钩子和 shell 集成脚本（rfs-mounter 也不会再自动设置，手动 rfs-mounter run setup 可恢复）；清理了：{}（命令历史 ~/.rfs/history 保留）",
        if touched.is_empty() { "（没有需要清理的配置）".to_string() } else { touched.join(", ") }
    );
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
    // macOS：默认 shell 是 zsh，`zsh -c 命令`（Claude Code 这样运行命令）只读 ~/.zshenv；登录的 bash 只读 ~/.bash_profile。
    // ~/.zshenv 不存在也新建，这样不管从哪里启动的 zsh 都能接上钩子（见 init.zsh 的 0b）
    let files: &[&str] = if cfg!(target_os = "macos") {
        if block.is_some() && !h.join(".zshenv").exists() {
            std::fs::write(h.join(".zshenv"), "")?;
        }
        &[".profile", ".bashrc", ".bash_profile", ".zshrc", ".zshenv"]
    } else {
        &[".profile", ".bashrc", ".zshrc"]
    };
    for f in files {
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
    for p in &socket_candidates() {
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
    let cwd = std::env::current_dir().ok();
    if let Some(c) = &cwd {
        println!("  当前目录：{}", c.display());
    }

    // 钩子
    let root = std::env::var("RFS_HOOK_ROOT").ok();
    let preload = std::env::var(PRELOAD_VAR).unwrap_or_default();
    let bin = std::env::var("RFS_RUN_BIN").ok();
    println!("  钩子：RFS_HOOK_ROOT = {}", root.as_deref().unwrap_or("（未设置）"));
    println!(
        "  钩子：{PRELOAD_VAR} {}包含 librfs_hook",
        if preload.contains("librfs_hook") { "" } else { "不" }
    );
    println!(
        "  RFS_RUN_BIN = {}",
        match &bin {
            Some(b) if Path::new(b).is_file() => format!("{b}（存在）"),
            Some(b) => format!("{b}（不存在！）"),
            None => "（未设置）".to_string(),
        }
    );
    if let (Some(r), Some(c)) = (&root, &cwd) {
        let inside = c.starts_with(r) && c != Path::new(r);
        println!(
            "  当前目录{}在挂载目录里：{}",
            if inside { "" } else { "不" },
            if inside { "这里启动的任何程序都会被钩子拦截并判断" } else { "钩子在这里不起作用" }
        );
    }
    if cfg!(target_os = "macos") {
        // 这个进程（rfs-run 不受 SIP 保护）加载了钩子，钩子会把自己的进程号写进 RFS_HOOK_PID
        let loaded = std::env::var("RFS_HOOK_PID").map(|p| p == std::process::id().to_string()).unwrap_or(false);
        let shells = std::env::var("RFS_HOOK_SHELLS").unwrap_or_default();
        if loaded && !shells.is_empty() {
            println!("  macOS：钩子已经一路传到这里（接力：{}）。", shells.replace(':', "，"));
        } else if !shells.is_empty() {
            println!("  macOS：接力已经设置，但这个终端还没加载钩子：新开一个终端再试（Claude Code 也要在新终端里重新启动）。");
        } else {
            println!("  macOS：没有启用钩子，靠自动生成的代理（按名字敲的命令）。装上 Homebrew 的 zsh / bash（brew install zsh bash）");
            println!("    再运行 rfs-mounter run setup，./gradlew 这样按路径启动的程序也会转发。");
        }
        println!("  macOS：系统自带的程序（/usr/bin 下的 make、python3……）和带“强化运行时”签名的程序收不到钩子，它们启动的程序不会被拦截；");
        println!("    按名字敲的命令仍然由代理转发。");
    } else if root.is_none() || !preload.contains("librfs_hook") {
        println!("  → 钩子没有在当前进程的环境里生效。rfs-mounter 在带 --exec 的本地端连上时会自动设置（也可以手动 rfs-mounter run setup）；");
        println!("    设置之后请新开终端（或 `. ~/.profile`），并在新终端里重新启动 Claude Code / VS Code 服务端。");
    }
    match common::history_file() {
        Some(f) => println!("  命令历史：{}（{} 条）", f.display(), rfs_proto::history_read(&f).len()),
        None => println!("  命令历史：已关闭（RFS_HISTORY=0）"),
    }

    let me = std::env::current_exe().ok().and_then(|p| std::fs::canonicalize(p).ok());
    for name in ["cargo", "npm", "dotnet"] {
        let path = std::env::var_os("PATH").unwrap_or_default();
        let first = std::env::split_paths(&path).map(|d| d.join(name)).find(|c| is_executable(c));
        let st = match (&first, &me) {
            (Some(f), Some(me)) if std::fs::canonicalize(f).map(|c| &c == me).unwrap_or(false) => {
                format!("{}（rfs-run 代理，生效）", f.display())
            }
            (Some(f), _) => format!("{}（不是代理：代理目录不在 PATH 前面，或还没 setup）", f.display()),
            (None, _) => "服务器上没有这个命令".to_string(),
        };
        println!("  command -v {name}：{st}");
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
    fn rc_block_is_idempotent_and_removable() {
        let lib = Path::new("/lib/librfs_hook.so");
        let block = rc_block(Path::new("/x"), true, Some((lib, Path::new("/mnt/rfs"))), &[]);
        assert!(block.contains("export PATH=\"/x:$PATH\""));
        assert!(block.contains("RFS_RUN_BIN=\"/x/rfs-run\""));
        assert!(block.contains("RFS_HOOK_ROOT=\"/mnt/rfs\""));
        assert!(block.contains(PRELOAD_VAR));
        // bash / zsh 专用的内容不能直接写进会被 sh 读到的配置里，只能通过加载集成脚本
        assert!(block.contains("init.bash") && block.contains("init.zsh"));
        assert!(!block.contains("command_not_found") && !block.contains("PROMPT_COMMAND"));
        let base = "alias a=b\nexport FOO=1\n";
        let once = replace_block(base, Some(&block));
        let twice = replace_block(&once, Some(&block));
        assert_eq!(once, twice);
        assert!(once.contains("export FOO=1") && once.contains(RC_BEGIN));
        assert_eq!(replace_block(&once, None).trim_end(), base.trim_end());
        assert_eq!(replace_block("", None), "");
        // 没有钩子、系统目录：不写 PATH，也没有钩子的环境变量
        let plain = rc_block(Path::new("/usr/local/bin"), false, None, &[]);
        assert!(!plain.contains("export PATH") && !plain.contains("RFS_HOOK_ROOT"));
        assert!(plain.contains("RFS_RUN_BIN"));
    }

    #[test]
    fn setup_args() {
        let v = |a: &[&str]| a.iter().map(OsString::from).collect::<Vec<_>>();
        // 默认不建立任何代理
        let a = parse_setup(&v(&["--dir", "/tmp/x", "--no-rc"])).unwrap();
        assert!(a.cmds.is_empty() && !a.rc && a.dir == PathBuf::from("/tmp/x") && a.mount_root.is_none());
        // Linux 默认启用钩子；macOS 看有没有 Homebrew 的 shell（见 Relay），这里不判断
        if !cfg!(target_os = "macos") {
            assert_eq!(a.hook, cfg!(target_os = "linux"));
        }
        // --proxies 才有常用命令清单；--add 追加
        let a = parse_setup(&v(&["--dir", "/d", "--proxies", "--add", "git, zig"])).unwrap();
        assert!(a.cmds.contains(&"cargo".to_string()) && a.cmds.contains(&"git".to_string()) && a.cmds.contains(&"zig".to_string()));
        let a = parse_setup(&v(&["--dir", "/d", "--add", "git"])).unwrap();
        assert_eq!(a.cmds, vec!["git".to_string()]);
        let a = parse_setup(&v(&["--only", "cargo,npm", "--dir", "/d", "--mount-root", "/mnt/rfs", "--no-hook"])).unwrap();
        assert_eq!(a.cmds, vec!["cargo".to_string(), "npm".to_string()]);
        assert!(!a.hook && a.mount_root == Some(PathBuf::from("/mnt/rfs")));
        assert!(parse_setup(&v(&["--hook", "--dir", "/d"])).unwrap().hook);
        assert!(parse_setup(&v(&["--only", "a/b", "--dir", "/d"])).is_err());
        assert!(parse_setup(&v(&["--only", "rfs-run", "--dir", "/d"])).is_err());
        assert!(parse_setup(&v(&["--bogus"])).is_err());
        assert!(parse_setup(&v(&["--dir"])).is_err());
    }

    #[test]
    fn env_split_string() {
        let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            split_env_string(" python3  -u ").unwrap(),
            v(&["python3", "-u"])
        );
        assert_eq!(
            split_env_string("a 'b c' \"d \\\"e\\\"\" f\\ g").unwrap(),
            v(&["a", "b c", "d \"e\"", "f g"])
        );
        assert_eq!(split_env_string("x ''").unwrap(), v(&["x", ""]));
        assert!(split_env_string("a 'b").is_none());
        assert_eq!(split_env_string("").unwrap(), Vec::<String>::new());
    }

    #[test]
    fn relay_finds_unprotected_shells() {
        use std::os::unix::fs::PermissionsExt;
        let t = std::env::temp_dir().join(format!("rfs-relay-unit.{}", std::process::id()));
        let (a, b) = (t.join("a"), t.join("b"));
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        let mk = |p: &Path| {
            std::fs::write(p, "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        let env = t.join("bin").join("rfs-env");
        // 什么都没有：不能接力
        assert!(Relay::find(&[a.clone(), b.clone()], &env).is_none());
        // 只有 zsh：/bin/sh 也用它
        mk(&b.join("zsh"));
        let r = Relay::find(&[a.clone(), b.clone()], &env).unwrap();
        assert_eq!(r.zsh, Some(b.join("zsh")));
        assert_eq!(r.bash, None);
        let sv = r.shells_var();
        assert!(sv.contains(&format!("/bin/zsh={}", b.join("zsh").display())));
        assert!(sv.contains(&format!("/bin/sh={}", b.join("zsh").display())));
        assert!(sv.contains(&format!("/usr/bin/env={}", env.display())));
        assert!(!sv.contains("/bin/bash="));
        // 有 bash 时 /bin/sh 用 bash；前面的目录优先；指回 /bin 的符号链接不算
        mk(&a.join("bash"));
        std::os::unix::fs::symlink("/bin/sh", a.join("zsh")).unwrap();
        let r = Relay::find(&[a.clone(), b.clone()], &env).unwrap();
        assert_eq!(r.zsh, Some(b.join("zsh")));
        assert_eq!(r.bash, Some(a.join("bash")));
        assert!(r
            .shells_var()
            .contains(&format!("/bin/sh={}", a.join("bash").display())));
        let lines = r.env_lines();
        assert!(lines.iter().any(|(k, _)| k == "RFS_HOOK_SHELLS"));
        assert!(lines
            .iter()
            .any(|(k, v)| k == "RFS_BASH" && v == &a.join("bash").display().to_string()));
        // 写进配置的那一段带上这些变量
        let block = rc_block(
            Path::new("/x"),
            true,
            Some((Path::new("/l"), Path::new("/m"))),
            &lines,
        );
        assert!(block.contains("export RFS_HOOK_SHELLS=\""));
        assert!(block.contains("export RFS_ZSH=\""));
        let _ = std::fs::remove_dir_all(&t);
    }

    #[test]
    fn lexical_absolute_paths() {
        let cwd = Path::new("/mnt/rfs/alice/sub");
        assert_eq!(common::abs_lexical(cwd, "./gradlew"), "/mnt/rfs/alice/sub/gradlew");
        assert_eq!(common::abs_lexical(cwd, "../build.sh"), "/mnt/rfs/alice/build.sh");
        assert_eq!(common::abs_lexical(cwd, "target/debug/app"), "/mnt/rfs/alice/sub/target/debug/app");
        assert_eq!(common::abs_lexical(cwd, "/usr/bin/python3"), "/usr/bin/python3");
        assert_eq!(common::abs_lexical(cwd, "/a/./b/../c"), "/a/c");
    }

    #[test]
    fn history_display_of_commands() {
        let cwd = "/mnt/rfs/alice/sub";
        let a = |s: &str| s.to_string();
        // 当前目录里的程序写成 ./相对路径，别的原样
        assert_eq!(common::display_argv(cwd, "/mnt/rfs/alice/sub/gradlew", &[a("test")]), vec!["./gradlew", "test"]);
        assert_eq!(common::display_argv(cwd, "/mnt/rfs/alice/sub/a/b", &[]), vec!["./a/b"]);
        assert_eq!(common::display_argv(cwd, "/mnt/rfs/alice/other/x", &[]), vec!["/mnt/rfs/alice/other/x"]);
        assert_eq!(common::display_argv(cwd, "cargo", &[a("build")]), vec!["cargo", "build"]);
        assert_eq!(common::display_argv("", "/x", &[]), vec!["/x"]);
    }
}
