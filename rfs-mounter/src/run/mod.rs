//! 命令代理（原来单独的 rfs-run 程序，现在合并在 rfs-mounter 里）。
//!
//! 服务器上只需要 rfs-mounter 一个程序，它按被调用时的名字决定身份（类似 busybox）：
//!   - `rfs-mounter`（以及 `rfs-mounter-*` 这样改过名的）：服务器本身；`rfs-mounter run …` 等同于 `rfs-run …`；
//!   - `rfs-run`：命令代理的命令行工具（setup / remove / doctor / history / again / `-- <命令>`）；
//!   - 其他任何名字（符号链接 cargo -> rfs-run、Windows 上的 cargo.exe 硬链接……）：那条命令的代理。
//!
//! 代理会在每条被拦截的命令前运行，所以这条路径必须很轻：在这里分流，不初始化日志、多线程运行时、iroh 和 FUSE。
//!
//! 把它以 `cargo`、`npm`、`dotnet` ……这些名字放进 PATH（`rfs-run setup`，rfs-mounter 会自动做），
//! 之后在 rfs 挂载目录里敲这些命令，会被透明地交给你的电脑去执行，输出和退出码原样回来；
//! 在挂载目录之外、或者你的电脑没开启命令执行时，它会直接运行服务器上真正的命令，和没装过一样。
//!
//! Linux / macOS：符号链接 + unix socket；Windows：同名的 .exe 硬链接 + 命名管道。

use std::ffi::OsString;

#[cfg(any(unix, windows))]
mod common;
#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod win;

/// 命令代理的命令行工具的名字（setup 装进代理目录的那一份就叫这个名字）。
pub const RUN_NAME: &str = "rfs-run";

/// 这个名字是不是服务器本身（`rfs-mounter`，或者 `rfs-mounter-x86_64` 这样改过名的）。
pub fn is_mounter_name(name: &str) -> bool {
    name.starts_with("rfs-mounter")
}

/// 程序被调用时的名字：Unix 看 argv[0]（符号链接代理的名字只在这里），Windows 看 exe 的文件名（不含 .exe，小写）。
fn invoked_name(args: &[OsString]) -> String {
    #[cfg(windows)]
    {
        if let Some(n) = std::env::current_exe()
            .ok()
            .and_then(|p| p.file_stem().map(|s| s.to_string_lossy().to_ascii_lowercase()))
        {
            return n;
        }
    }
    args.first()
        .and_then(|a| std::path::Path::new(a).file_name())
        .map(|n| {
            let n = n.to_string_lossy();
            if cfg!(windows) {
                n.trim_end_matches(".exe").trim_end_matches(".EXE").to_ascii_lowercase()
            } else {
                n.into_owned()
            }
        })
        .unwrap_or_else(|| RUN_NAME.to_string())
}

/// 按调用名字分流：是命令代理（或 `rfs-mounter run …`）就在这里跑完并退出进程；是服务器本身就返回，继续启动服务器。
pub fn dispatch() {
    let args: Vec<OsString> = std::env::args_os().collect();
    let name = invoked_name(&args);
    if is_mounter_name(&name) {
        if args.get(1).map(|a| a == "run").unwrap_or(false) {
            // `rfs-mounter run <rfs-run 的参数>`：还没 setup、PATH 里还没有 rfs-run 时也能用
            let mut rest = vec![OsString::from(RUN_NAME)];
            rest.extend_from_slice(&args[2..]);
            run_main(rest, RUN_NAME.to_string());
        }
        return;
    }
    run_main(args, name);
}

#[cfg(unix)]
fn run_main(args: Vec<OsString>, name: String) -> ! {
    unix::main(args, name)
}

#[cfg(windows)]
fn run_main(args: Vec<OsString>, name: String) -> ! {
    win::main(args, name)
}

#[cfg(not(any(unix, windows)))]
fn run_main(_args: Vec<OsString>, _name: String) -> ! {
    eprintln!("rfs-run 只支持 Linux、macOS 和 Windows（它是 rfs-mounter 的一部分，在服务器上使用）。");
    std::process::exit(1);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mounter_names() {
        for n in ["rfs-mounter", "rfs-mounter-x86_64", "rfs-mounter.new"] {
            assert!(is_mounter_name(n), "{n}");
        }
        for n in ["rfs-run", "cargo", "npm", "rfs-provider", "mounter"] {
            assert!(!is_mounter_name(n), "{n}");
        }
    }

    #[test]
    fn names_from_argv0() {
        let a = |s: &str| vec![OsString::from(s)];
        if cfg!(unix) {
            assert_eq!(invoked_name(&a("/home/u/.rfs/bin/cargo")), "cargo");
            assert_eq!(invoked_name(&a("rfs-run")), "rfs-run");
            assert_eq!(invoked_name(&a("./rfs-mounter")), "rfs-mounter");
        }
        #[cfg(unix)]
        assert_eq!(invoked_name(&[]), RUN_NAME);
    }
}
