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

## 命令转发（rfs-run.exe）在 Windows 上的检查清单

发布包里只有 `rfs-provider.exe`、`rfs-mounter.exe`（和 `winfsp-x64.dll`）：命令代理 `rfs-run.exe` 合并进了 `rfs-mounter.exe`，
`setup` 会把 `rfs-mounter.exe` 复制进代理目录并命名为 `rfs-run.exe`，它按文件名切换身份。

没有自动化测试覆盖命名管道和 PATH 设置，请在装了 WinFsp 的 Windows 上手工过一遍（本地端可以是同一台机器，也可以是另一台 Mac / Linux / Windows）：

1. `rfs-mounter.exe 0.0.0.0:7000 X:`，日志里应有 `server certificate fingerprint` 和 `exec pipe: \\.\pipe\rfs-exec-<用户名>`。
2. 本地端：`rfs-provider 服务器:7000 <项目目录> --name alice --pin <指纹> --exec-allow *`（PowerShell 里写 `'*'`）。
3. 管理员 PowerShell：`rfs-mounter.exe run setup`，输出应写“已把它加到系统 PATH 的最前面”；`%USERPROFILE%\.rfs\bin\rfs-run.exe` 应当和 `rfs-mounter.exe` 一样大。新开一个终端，`rfs-run.exe doctor` 应显示：连接 rfs-mounter 成功；`where cargo（第一个）` 是代理，生效。
4. `cd X:\` 后执行 `rfs-run.exe cmd /c "echo %RFS_EXEC%"`，应输出 `1`（只有本地端启动的命令才有这个变量）。
5. `cd X:\` 后执行 `rfs-run.exe cmd /c exit 7`，再 `echo %ERRORLEVEL%` 应为 7；`rfs-run.exe cmd /c "echo err 1>&2" 2>NUL` 应当什么都不显示（stderr 是单独回来的）。
6. 本地端是 Mac/Linux 时：`cd X:\sub` 后 `rfs-run.exe pwd`（需把 pwd 加进 `--exec-allow`），输出应是 `X:\sub` 而不是本地路径。
7. 本地命令生成的文件，在 `X:\` 里 1～2 秒内能看到。
8. `cd C:\` 后运行代理命令，应当和没装一样（直接运行服务器上的命令）。
9. 运行一个长命令（如 `rfs-run.exe ping -n 100 127.0.0.1`，需在白名单里），按 Ctrl-C，本地的进程应当被结束。
10. 本地端按 Ctrl-C 退出后再运行代理命令，应报“你的电脑已经主动断开”，而不是在服务器上悄悄运行。
11. `rfs-run.exe remove` 之后 PATH 里不再有代理目录，目录里的代理文件被清掉。
12. **动态代理**：本地端 PATH 里有一个服务器上没有的命令（比如在本地装好 `zig`，或放一个 `onlylocal.cmd` 进 PATH）。等不超过 30 秒后，代理目录（默认 `%USERPROFILE%\.rfs\bin`）里应出现 `zig.exe` / `onlylocal.exe`，
    在 `X:\` 里直接敲它，应当在本地执行；rfs-mounter.exe 日志里有“为本地的 N 个命令生成了代理”。System32 里已有的名字（`ping`、`where` ……）不应出现在代理目录里。
13. 在 `X:\` 里敲 `cmd`、`powershell`、`pwsh`：不应被代理（它们留在服务器上）。
14. **一行连接地址**：`rfs-mounter.exe`（不带参数，挂载点默认 `R:`）启动后应打印一行 `rfs-provider rfs://…#指纹`；在另一台电脑上粘贴它就能连上。
15. **命令历史**：用 `--exec` 连接后，在 `X:\` 里运行几个命令。`rfs-run.exe history` 应列出它们（`L` = 在本地执行）；`rfs-run.exe again` 重新运行最后一条；
    新开的 PowerShell 里按 ↑ 应当能找回这些命令（`rfs-run.exe setup` 把集成脚本写进了 `文档\WindowsPowerShell\profile.ps1` 和 `文档\PowerShell\profile.ps1`）。cmd.exe 没有这个能力。
16. `rfs-run.exe remove` 之后，上面两个 profile.ps1 里的 `# >>> rfs-run >>>` 段应当被去掉，原有内容不受影响。
17. **一个程序**：代理目录里的 `rfs-run.exe` 和代理（`cargo.exe` 等）旁边没有 `winfsp-x64.dll` 也能正常运行（WinFsp 是延迟加载的，代理用不到它）；
    `rfs-mounter.exe run doctor` 和 `rfs-run.exe doctor` 输出一样；`rfs-mounter.exe`（不带 run）仍然是服务器。
18. **从旧版本升级**：以前装过单独的 `rfs-run.exe` 的机器，换成新的 `rfs-mounter.exe` 后用 `--exec` 连一次，代理目录里的 `rfs-run.exe` 应当被换成新的（和 `rfs-mounter.exe` 一样大），旧代理随后也换掉。
