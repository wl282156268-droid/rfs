# 在 Windows 上使用 rfs

## 产物（流水线 `dist/windows-x86_64/`）
- `rfs-provider.exe`：本地端（把你电脑上的目录共享出去）
- `rfs-mounter.exe`：Windows 服务端（用 WinFsp 挂成一个盘符）
- `winfsp-x64.dll`：rfs-mounter.exe 运行时要用，**必须和 exe 放在同一目录**
- `rfs-mounter-build.log`：rfs-mounter 的完整编译输出（失败时也会上传，排错就看它）

## 构建
### 用流水线
Windows agent 执行 `bash scripts/build.sh`。构建机需要：Rust（MSVC）和 LLVM（libclang，winfsp-sys 的 bindgen 用）。
**不需要**预先安装 WinFsp。流水线默认要求 rfs-mounter.exe 必须编译成功，失败时 Windows job 会变红，
并且产物里仍然有 `rfs-mounter-build.log`。

### 本机
1. 安装 Rust（https://rustup.rs，按提示装“Visual Studio C++ 生成工具”）和 LLVM：`winget install LLVM.LLVM`。
2. 在 Git Bash 里：`bash scripts/build.sh`（要求 mounter 必须成功：`RFS_REQUIRE_WINDOWS_MOUNTER=1 bash scripts/build.sh`）。
   或只编译：`cargo build --release -p rfs-provider -p rfs-mounter`。

## rfs-provider.exe（本地端）
```
rfs-provider.exe <服务器IP:端口> <要导出的目录> --name <你的名字>
```
状态目录默认是 `%USERPROFILE%\.rfs`，必须在导出目录之外。
Ctrl-C、Ctrl-Break、关闭控制台窗口、注销、关机，都会先通知服务器“我是主动离开的”，服务器立刻锁住访问。
Windows 防火墙只涉及出站 UDP，一般不用额外设置。

差异：文件权限位固定（文件 0644、目录 0755），收到服务器的 chmod 时接受并忽略；Windows 上不能创建符号链接（服务器要求创建时会被拒绝），已有的符号链接按链接本身列出；改时间戳只对文件生效（目录接受并忽略）；Windows 不区分大小写；含 `: * ? " < > | \`、设备名（`CON`、`NUL`…）、以点或空格结尾的名字会被拒绝。

## rfs-mounter.exe（Windows 服务端）
> ⚠️ `winfs.rs` 已按 winfsp 0.12.6 的真实接口核对过签名，但**还没有在真实 Windows 上编译或运行过**。
> 若流水线仍然失败，请把 `rfs-mounter-build.log` 发给我。

### 运行
1. 在运行它的机器上安装 WinFsp：https://winfsp.dev
2. 把 `winfsp-x64.dll` 放在 `rfs-mounter.exe` 旁边（流水线产物里已经带上；程序启动时也会尝试把 WinFsp 安装目录加进 PATH）。
3. 运行：
   ```
   rfs-mounter.exe 0.0.0.0:4433 X:
   ```
   `X:` 是盘符。环境变量 `RFS_CACHE_MB` 调整块缓存（默认 256）。

**防火墙**：放行入站 UDP（例子是 4433）；云服务器还要在安全组放行同一 UDP 端口。SSH/RDP 的 TCP 转发代替不了，QUIC 走 UDP。

**多用户**：Windows 服务端只有一个盘符，只服务第一个连上来的名字，其他名字会被拒绝（Linux 服务端才支持多个名字）。
Ctrl-C、关闭窗口、注销、关机都会先锁住访问、清空缓存，再卸载。

### 与 Linux 版的差异
- 看不到权限位、可执行位，chmod 不适用。
- 支持修改访问/修改时间（资源管理器、robocopy 等设置的时间会传到本地端）；创建时间和文件属性被忽略，不报错。
- **看不到符号链接**：本地端目录里的符号链接在 Windows 服务端上当作不存在，也不能创建。
- 文件名区分大小写，但很多 Windows 程序不区分，`Foo` 和 `foo` 同时存在会混淆；本地端 Linux 上含 `: * ? " < > | \` 的名字在这里无法访问。
- 重命名一个已被多个句柄打开的文件时，只有发起重命名的句柄会更新路径。
- 磁盘容量显示为固定的假值。
