# 在 Windows 上使用 rfs-provider

## 构建
1. 安装 Rust（https://rustup.rs），安装时按提示装 “Visual Studio C++ 生成工具”。
2. 在项目根目录执行：
   ```
   cargo build --release -p rfs-provider
   ```
   产物：`target\release\rfs-provider.exe`
3. 或者用仓库根目录的 `azure-pipelines.yml`（Azure Pipelines）：Windows agent 会执行 `bash scripts/build.sh`，产物在 `dist/windows-x86_64/`（`rfs-provider.exe`，以及 `rfs-mounter.exe` 和本说明）。打 `v*` tag 时会生成 `.zip` 和 `SHA256SUMS`。

## 运行
```
rfs-provider.exe <服务器IP:端口> <要导出的目录> [状态目录]
```
状态目录默认是 `%USERPROFILE%\.rfs`，必须在导出目录之外。
Ctrl-C、Ctrl-Break、直接关闭控制台窗口、注销、关机，都会先通知服务器“我是主动离开的”，服务器立刻锁住访问。
Windows 防火墙只涉及出站 UDP，一般不用额外设置。

## Windows 上的差异
- 文件权限位固定：文件 0644，目录 0755。服务器上看到的脚本不会有可执行位。
- Windows 不区分大小写：`Foo.txt` 和 `foo.txt` 在服务器端会被当成同一个文件。
- 服务器端传来的这类名字会被拒绝（返回 Invalid）：含 `: * ? " < > | \` 的名字、`CON` `NUL` `COM1` 等设备名、以点或空格结尾的名字。其中 `:` 在 NTFS 上会打开备用数据流，必须拦住。
- 文件被其他程序独占打开时，写入或删除会失败（服务器端看到 EIO）。

## 服务器端（rfs-mounter）在 Windows 上
> ⚠️ 这是新加的后端，**还没有在真实 Windows 上完整编译或运行验证过**。公共逻辑（缓存、预读、冲突检测）和 Linux 共用同一份代码，
> 只有 `winfs.rs` 里对 WinFsp 的调用是新的，第一次编译很可能要按报错微调。

### 准备
1. 安装 WinFsp：https://winfsp.dev （运行时必须）。
2. 构建机需要 Rust（MSVC）、**已安装的 WinFsp**（winfsp-sys 编译时要用）和 LLVM/clang（生成绑定时用）：`winget install LLVM.LLVM`。流水线里由 `azure-pipelines.yml` 用 choco 安装。
3. 构建：
   ```
   cargo build --release -p rfs-mounter
   ```
   如果报 `windows` crate 版本冲突，运行 `cargo tree -i windows`，把 `rfs-mounter/Cargo.toml` 里 `windows` 的版本改成 winfsp 用的那个。

### 运行
```
rfs-mounter.exe 0.0.0.0:4433 X:
```
`X:` 是要挂载成的盘符。可用环境变量 `RFS_CACHE_MB` 调整块缓存（默认 256）。

**防火墙**：服务端要放行入站 UDP（上面例子是 4433）。云服务器还要在安全组里放行同一个 UDP 端口；SSH/RDP 的 TCP 转发代替不了，QUIC 走 UDP。

**多用户**：Windows 服务端同一时间只有一个盘符，只服务第一个连上来的名字，其他名字会被拒绝（Linux 服务端才支持多个名字各挂一个目录）。
Ctrl-C、关闭窗口、注销、关机都会先锁住访问、清空缓存，再卸载。

### 与 Linux 版的差异
- 权限位不适用：Windows 看到的文件都是普通可读写文件，不显示可执行位。
- 文件名区分大小写（与本地端为 Linux 时一致）；但很多 Windows 程序默认不区分大小写，遇到 `Foo` 和 `foo` 同时存在会混淆。
- 本地端（Linux）上含 `: * ? " < > | \` 的文件名，或 `CON`、`NUL` 之类设备名，在 Windows 上无法正常显示或访问。
- 不支持符号链接，不支持修改时间戳和属性（设置时会被忽略，不报错）。
- 重命名一个已被多个句柄打开的文件时，只有发起重命名的那个句柄会跟着更新路径。
- 磁盘容量显示为固定的假值。
