//! rfs-run：服务器上的命令代理。
//!
//! 把它以 `cargo`、`npm`、`dotnet` ……这些名字放进 PATH（`rfs-run setup` 一条命令搞定），
//! 之后在 rfs 挂载目录里敲这些命令，会被透明地交给你的电脑去执行，输出和退出码原样回来；
//! 在挂载目录之外、或者你的电脑没开启命令执行时，它会直接运行服务器上真正的命令，和没装过一样。

#[cfg(unix)]
mod unix;

#[cfg(unix)]
fn main() {
    unix::main();
}

#[cfg(not(unix))]
fn main() {
    eprintln!("rfs-run 只在 Linux / macOS 上使用（它安装在 rfs-mounter 所在的服务器上）。");
    std::process::exit(1);
}
