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

**多用户**：一个卷（盘符或目录），每个名字是卷上的一个目录 `X:\<名字>`，按配对时的 `--owner`（Windows 账号）分权限，见 README“Windows 服务器”。
多个 Windows 账号都要用时挂到目录（`rfs-mounter.exe C:\rfs`）：盘符只在挂载它的那个登录会话里可见。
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
4. `cd X:\alice` 后执行 `rfs-run.exe cmd /c "echo %RFS_EXEC%"`，应输出 `1`（只有本地端启动的命令才有这个变量）。
5. `cd X:\alice` 后执行 `rfs-run.exe cmd /c exit 7`，再 `echo %ERRORLEVEL%` 应为 7；`rfs-run.exe cmd /c "echo err 1>&2" 2>NUL` 应当什么都不显示（stderr 是单独回来的）。
6. 本地端是 Mac/Linux 时：`cd X:\alice\sub` 后 `rfs-run.exe pwd`（需把 pwd 加进 `--exec-allow`），输出应是 `X:\alice\sub` 而不是本地路径。
7. 本地命令生成的文件，在 `X:\alice` 里 1～2 秒内能看到。
8. `cd C:\` 后运行代理命令，应当和没装一样（直接运行服务器上的命令）。
9. 运行一个长命令（如 `rfs-run.exe ping -n 100 127.0.0.1`，需在白名单里），按 Ctrl-C，本地的进程应当被结束。
10. 本地端按 Ctrl-C 退出后再运行代理命令，应报“你的电脑已经主动断开”，而不是在服务器上悄悄运行。
11. `rfs-run.exe remove` 之后 PATH 里不再有代理目录，目录里的代理文件被清掉。
12. **动态代理**：本地端 PATH 里有一个服务器上没有的命令（比如在本地装好 `zig`，或放一个 `onlylocal.cmd` 进 PATH）。等不超过 30 秒后，代理目录（默认 `%USERPROFILE%\.rfs\bin`）里应出现 `zig.exe` / `onlylocal.exe`，
    在 `X:\alice` 里直接敲它，应当在本地执行；rfs-mounter.exe 日志里有“为本地的 N 个命令生成了代理”。System32 里已有的名字（`ping`、`where` ……）不应出现在代理目录里。
13. 在 `X:\alice` 里敲 `cmd`、`powershell`、`pwsh`：不应被代理（它们留在服务器上）。
14. **一行连接地址**：`rfs-mounter.exe`（不带参数，挂载点默认 `R:`）启动后应打印一行 `rfs-provider rfs://…#指纹`；在另一台电脑上粘贴它就能连上。
15. **命令历史**：用 `--exec` 连接后，在 `X:\alice` 里运行几个命令。`rfs-run.exe history` 应列出它们（`L` = 在本地执行）；`rfs-run.exe again` 重新运行最后一条；
    新开的 PowerShell 里按 ↑ 应当能找回这些命令（`rfs-run.exe setup` 把集成脚本写进了 `文档\WindowsPowerShell\profile.ps1` 和 `文档\PowerShell\profile.ps1`）。cmd.exe 没有这个能力。
16. `rfs-run.exe remove` 之后，上面两个 profile.ps1 里的 `# >>> rfs-run >>>` 段应当被去掉，原有内容不受影响。
17. **一个程序**：代理目录里的 `rfs-run.exe` 和代理（`cargo.exe` 等）旁边没有 `winfsp-x64.dll` 也能正常运行（WinFsp 是延迟加载的，代理用不到它）；
    `rfs-mounter.exe run doctor` 和 `rfs-run.exe doctor` 输出一样；`rfs-mounter.exe`（不带 run）仍然是服务器。
18. **从旧版本升级**：以前装过单独的 `rfs-run.exe` 的机器，换成新的 `rfs-mounter.exe` 后用 `--exec` 连一次，代理目录里的 `rfs-run.exe` 应当被换成新的（和 `rfs-mounter.exe` 一样大），旧代理随后也换掉。

### 这一版新增：多用户和 PowerShell 里按路径启动的程序

这些在云端只做过 Windows 交叉编译检查（类型检查通过、没有警告），**没有在真的 Windows 上跑过**，请按顺序过一遍。准备两个本地端（同一台电脑开两个也行，用不同的项目目录）。

19. `rfs-mounter.exe C:\rfs`（目录事先不存在）。两个本地端分别用 `--name alice`、`--name bob` 连上（`rfs-mounter.exe pair --name bob` 给第二个连接码）。
    资源管理器打开 `C:\rfs`：应当看到 `alice`、`bob` 两个目录，里面分别是两个项目；在 `C:\rfs` 里新建文件或文件夹应当失败（拒绝访问），删除或改名 `alice` 也应当失败。
20. 把 `C:\rfs\alice` 里的一个文件拖到 `C:\rfs\bob`：资源管理器应当改成复制（或提示复制），不应报错到无法完成；`alice` 本地端停掉后，`bob` 里照常读写。
21. **权限**：服务器上新建一个普通账号 `tester`。`rfs-mounter.exe pair --name t1 --owner tester` 生成连接码，第三个本地端用它连上。
    用 `tester` 登录（或 `runas /user:tester powershell`）：能打开 `C:\rfs\t1`，打不开 `C:\rfs\alice`（拒绝访问）；用你自己的账号：打不开 `C:\rfs\t1`，以管理员身份运行的程序能打开。
    `icacls C:\rfs\t1` 应当显示 tester、SYSTEM、Administrators 三条完全控制。
22. 不带 `--owner` 连上来的名字，主人是运行 `rfs-mounter.exe` 的账号（日志里有 `default owner: S-1-5-21-…` 和每个名字的 `access: …`）。
23. `rfs-mounter.exe X:`（盘符）也能用，`X:\alice` 正常；用另一个账号登录看不到 `X:` 是正常现象（Windows 的盘符按登录会话区分）。
24. **PowerShell 里按路径启动的程序**：`alice` 用 `--exec-allow '*'` 连上，等自动设置完成（日志里有 `rfs-run setup:` 几行，其中一行说“PowerShell 里在 C:\rfs 下按路径启动的程序……”）。
    新开一个 PowerShell，`$env:RFS_HOOK_ROOT` 应为 `C:\rfs`。在本地项目里放一个本地才能运行的程序（本地是 Windows：`hello.exe`；本地是 Mac/Linux：放一个 `hello.cmd` 不行，改用一个本地脚本，比如 `tools/hello`，并确认它有执行权限），
    在 `C:\rfs\alice` 里运行 `.\hello.exe a "b c"`（或 `.\tools\hello a "b c"`）：应当在本地执行（输出本地的主机名之类），参数原样到达；`rfs-run history` 里记为 `L`。
    `$env:RFS_HOOK_DISABLE='1'` 之后再运行，应当在服务器上运行；`Remove-Item Env:RFS_HOOK_DISABLE` 恢复。
    管道：`'x' | .\hello.exe` 的 stdin 应当收到 `x`。退出码：本地程序 `exit 3` 时，`$LASTEXITCODE` 应为 3。
25. 同一个 PowerShell 里运行不在挂载目录里的程序（`C:\Windows\System32\whoami.exe`）和按名字的命令（`git --version`）：行为和没装 rfs 时一样。
26. 打开 cmd.exe 和 Git Bash，在 `C:\rfs\alice` 里运行 `.\hello.exe`：仍在服务器上运行（这是已知限制）；`rfs-run .\hello.exe` 应当在本地执行。
27. 本地端用 Windows、服务器是 Linux 或 macOS 时，`rfs-provider` 的路径替换不受这次改动影响；服务器是 Windows 时，参数里写 `C:/rfs/alice/src/a.rs`（正斜杠）也应当被换成本地路径。
