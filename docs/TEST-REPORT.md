# 测试报告：四个安全修复 + 内置 iroh 连接（协议 v7）

日期：2026-12-11　　代码：`00d28e4`（测试前推送）及其后的修复提交

## 结论

在 Linux 上用 `cargo build --release` 编出来的 rfs-mounter / rfs-provider / rfs-run 实际运行测试，**全部通过**。
测试中发现 3 个问题（2 个是以前就有的），都已修好并重新测过，见下面“测试中发现并修好的问题”。
macOS、Windows、真实的跨网络打洞、n0 公共中继没能测（原因见最后一节）。

## 测试环境

- Ubuntu 24.04.5，Linux 6.18 x86_64，以 root 运行（fuser 直接用 mount 系统调用挂载，不需要 fusermount3）
- rustc 1.97.0，iroh 1.7.0，自建中继用 `iroh-relay 1.7.0 --dev`（只监听 127.0.0.1:3340）
- 服务器和“你的电脑”在同一台机器上，用 127.0.0.1 通信；“只走中继”用 `RFS_TEST_RELAY_ONLY=1` 让本地端不用任何直连路径

## 结果

| 测试 | iroh（默认） | 直连（`-q`） |
|---|---|---|
| `cargo test --workspace`（单元测试） | 75 个全过（mounter 18、rfs-net 1、proto 17、provider 34、rfs-run 5） | 同左 |
| `scripts/test-hook.sh`（钩子和 shell 集成） | 38 过 / 0 失败 | — |
| `scripts/verify-multiuser.sh`（多用户、名字归属、配对） | 24 / 0 | 24 / 0 |
| `scripts/verify-meta.sh`（元数据、符号链接、权限位） | 26 / 0 | 26 / 0 |
| `scripts/verify-conflicts.sh`（写冲突） | 通过 | 通过 |
| `scripts/verify-exec.sh`（在你的电脑上执行命令；固定用直连） | — | 39 / 0 |
| `scripts/verify-net.sh`（新：连接和四个修复的端到端） | 30 / 0（含直连一节） | 含在左边 |

### 四个问题逐个验证（verify-net.sh）

1. **服务器不认证本地端** → 修好。拿模板连接码（不带一次性口令）的陌生电脑被拒绝，提示“请在服务器上运行 rfs-mounter pair”，没有为它创建挂载；
   新的连接码能让一台电脑配对，同一个连接码再给第三台电脑用会被拒绝；`rfs-mounter unpair` 之后那台电脑连不上，并提示重新配对。
2. **服务器上任何账号都能读写挂载** → 修好。挂载里的文件显示为挂载根目录所有者的；`nobody` 账号读文件得到 Permission denied、写文件被拒绝；所有者照常读写。
3. **“> 文件”截断会覆盖你电脑上刚改的内容** → 修好。你的电脑上改过之后，服务器上的 `: > t.txt` 报错（Stale file handle），你电脑上的内容原样保留，被拒绝的写入存进 `conflicts/`。
4. **改名让相对符号链接指到项目外面** → 修好。`a/link -> ../x` 挪到根目录被拒绝（Permission denied），同一层里改名照常可以。

### 连接（verify-net.sh）

- 自建中继、只走中继：配对、读、写都正常，日志显示 `via relay`；8 MB 文件经中继读回内容一致（本机约 90 ms）。
- iroh 本机直连：日志显示 `direct`。
- 断线重连：本地端被 `kill -9` 后，在项目目录里不带参数运行 `rfs-provider` 就连回来（沿用上次的设置）；服务器重启后本地端自己连回来，不用重新配对。
- 直连方式（`-q`）：连接地址是 `rfs://…#指纹.口令`，配对、读文件正常，日志显示 `direct QUIC`；不带参数重新运行能连回来；指纹不对连不上并说明原因。

## 测试中发现并修好的问题

1. **rfs-run 在已经加载钩子的 shell 里会无限重启自己（以前就有）**。在挂载目录里运行留在服务器上的命令（例如 `printenv`）时，
   rfs-run 自己 exec 真正的命令又被钩子拦回 rfs-run，循环不停（命令历史里一下子多了几千条）。只影响动态链接的 rfs-run（`cargo build` 编出来的）；
   发布用的静态版不受影响。修法：钩子发现当前进程就是 rfs-run 时一律放行。
   旧的 `verify-exec.sh` 用的是没加载钩子的 `bash -c`，所以以前测不出来，也让 `./hello.sh` 等 6 项一直失败；现在改成在已加载钩子的 shell 里测（和真实终端一样）。
2. **rfs-mounter 退出时挂载点被占用会留下坏挂载（以前就有）**。有进程的当前目录还在挂载点里时卸载失败（设备忙），rfs-mounter 退出后留下
   “Transport endpoint is not connected”，下次启动直接失败。修法：卸载失败时改为延迟卸载，占用的进程离开后自动释放。
3. **有代理环境变量时连不上 NO_PROXY 里的自建中继（这次新加的代码）**。iroh 的 `proxy_from_env` 不看 `NO_PROXY`，
   设置了 `HTTPS_PROXY` 的机器连 127.0.0.1 或内网的自建中继也会被送到代理上。修法：自建中继的地址在 `NO_PROXY` 里时不走代理。

另外：命令历史里，shell 按 PATH 找到的命令现在记成用户敲的名字（`grep`），不再是完整路径（`/usr/bin/grep`）。

## 没能测的

- **macOS、Windows**：这台测试机只有 Linux。两个平台的代码这次改动不多（连接层是同一份），但没有实际编译和运行过。
- **真实的跨网络打洞**：服务器和本地端在同一台机器上，测到的是本机直连和“只走中继”两种极端，没有测两端各自在 NAT 后面的打洞。
- **n0 公共中继和地址查找**：这台测试机的网络不允许访问 `*.relay.n0.iroh.link` 和 `dns.iroh.link`。rfs-mounter 的提示是对的（“还没连上中继”），但没能用公共中继走通一次。
- **普通用户（非 root）运行 rfs-mounter**：需要 fusermount3，测试机以 root 运行，没有测。
- `net-perf.sh`、`bench-cold-read.sh`、`diag-write-latency.sh` 是性能脚本，这次没有跑。

## 怎么复现

```sh
cargo build --release
cargo test --workspace
bash scripts/test-hook.sh
for m in iroh quic; do for s in multiuser meta conflicts; do RFS_TEST_MODE=$m bash scripts/verify-$s.sh; done; done
bash scripts/verify-exec.sh
IROH_RELAY=$(command -v iroh-relay) bash scripts/verify-net.sh   # cargo install iroh-relay；没有就跳过中继那一节
```

---

# 2026-12-11：rfs-run 合并进 rfs-mounter（5b3b0df）

服务器上现在只需要 `rfs-mounter` 一个程序。以 `rfs-run` 或被代理的命令名（`ls`、`cargo`……）调用它，就是原来的 rfs-run；
`rfs-mounter run <参数>` 等于 `rfs-run <参数>`，没 setup 时也能用（例如 `rfs-mounter run doctor`）。
setup 把它自己以 `rfs-run` 的名字放进代理目录；rfs-mounter 自动设置时运行的是自己（`rfs-mounter run setup --auto`），不再要求旁边有 rfs-run。

测试机：Linux x86_64，root，用 `cargo build --release` 编出来的程序（glibc 动态链接版）。

| 测试 | iroh（默认） | `-q` 直连 |
|---|---|---|
| `cargo test`（proto、net、provider、mounter，共 77 项，含 7 项新的调用名分流测试） | 全部通过 | — |
| `test-hook.sh`（钩子 + shell 集成，新增“改名成 rfs-mounter-* 的程序不被拦截”） | 39/39 | — |
| `verify-exec.sh`（新增第 12 节：单程序） | — | 49/49 |
| `verify-multiuser.sh` | 24/24 | 24/24 |
| `verify-meta.sh` | 26/26 | 26/26 |
| `verify-conflicts.sh` | 正常结束，内容一致 | 正常结束，内容一致 |
| `verify-net.sh`（自建 iroh-relay 1.7.0，含直连方式那一节） | 30/30，没有跳过 | （同一个脚本里） |

`verify-exec.sh` 第 12 节测了：`rfs-mounter run ./hello.sh` 在挂载目录里走本地、在外面留在服务器上；`rfs-mounter run --help` 是代理的用法，
`rfs-mounter --help` 还是服务器的用法；代理目录里的 `rfs-run` 和 rfs-mounter 内容相同；自动设置的日志是 `run setup --auto`，
没有“找不到 rfs-run”的警告；`setup --auto` 第二次运行什么都不做；以别的名字调用时找不到真命令照常报 `command not found`，不会调用自己。

**老用户升级**：先用旧版 rfs-run 在一个目录里 setup，再运行新版 `rfs-mounter run setup --auto` 指向同一个目录：
目录里的 `rfs-run` 换成了新程序（和 rfs-mounter 内容相同），`~/.profile` 里的设置块没有重复，`rfs-run doctor` 正常。不需要手动做什么。

**命令代理的启动开销**：在挂载目录外，经代理运行 `true` 2000 次取平均（同一台机器，glibc 动态链接的 release 版）：
直接运行约 1.8 ms，旧 rfs-run 约 3.2–3.6 ms，新的合并版约 3.7–3.9 ms，也就是每条经代理的命令多 0.3–0.7 ms。
差别来自程序变大（1.6 MB → 26 MB）后加载时要处理的重定位更多；分流在 main 的第一行，tokio、iroh 都不会初始化
（strace 看两者的系统调用数一样，约 142–144 个）。只影响代理目录里那几个命令名，人感觉不到。

调试中改了一处测试本身：第 12 节最初用 `rfs-mounter run sh -c …` 测本地执行，但 shell 本身按设计留在服务器上，所以改成用项目里的脚本 `./hello.sh`。程序本身没有因为测试再改。

## 这次没能测的

- **Windows、macOS 实际运行**：测试机只有 Linux。新的分流模块（`rfs-mounter/src/run/`）单独对 `x86_64-pc-windows-gnu` 和 `aarch64-apple-darwin` 做了 `cargo check`，能编译；
  整个 rfs-mounter 没能交叉编译（winfsp-sys 只支持 MSVC 工具链，macOS 的 FUSE 需要 SDK）。
- **Windows 代理副本的启动**：rfs-mounter.exe 对 WinFsp 是延迟加载，代理副本不该需要 winfsp-x64.dll，但没有在 Windows 上验证。
- **macOS 代理的启动开销**：macOS 的 rfs-mounter 动态链接 FUSE-T 或 macFUSE，每条经代理的命令启动时会加载这个库，开销没有量过。
- **发布用的 musl 静态版**：这次测的是 glibc 动态链接版，没有用 `scripts/build.sh` 打包后再跑一遍。

---

# 2026-12-12：macOS 钩子接力 + Windows 多用户和 PowerShell 转发（4d72d5b、4468a13）

改了什么：
- **macOS**：系统自带的 `/bin/sh`、`bash`、`zsh`、`/usr/bin/env` 受 SIP 保护，会丢掉 `DYLD_INSERT_LIBRARIES`，所以以前钩子在默认 shell 里不生效。
  现在钩子把这些路径换成 Homebrew 的 shell（或 `rfs-env`）再启动，init 脚本在钩子没加载时也会换到 Homebrew 的 shell。没装 Homebrew 的 bash/zsh 时钩子不开，`rfs-run doctor` 会说明原因。
- **Windows 多用户**：一个 WinFsp 卷，第一层目录就是名字，每个名字按所有者账号设权限（所有者、SYSTEM、管理员可访问，别人看不到内容）。
  挂到盘符时是 `R:\alice`，挂到文件夹时是 `C:\rfs\alice`。`--owner` 和 `RFS_OWNER` 可以写 Windows 账号名或 SID。
- **Windows 按路径启动的程序**：PowerShell profile 里用官方的 `PostCommandLookupAction`，把挂载目录里的程序改成经 `rfs-run.exe` 转发到本地。
  没有用 DLL 注入：杀毒软件和 EDR 常会拦，和 Git Bash（MSYS）冲突，出错时会让所有程序都起不来，也没法在云端测。

测试机：Linux x86_64，root，用 `cargo build --release` 编出来的程序（4468a13，glibc 动态链接版）。`scripts/build.sh` 需要 Docker，测试机没有，所以没有打包版。

| 测试 | iroh（默认，`--relay none`） | `-q` 直连 |
|---|---|---|
| `cargo test`（mounter 33 项，provider 34 项，其余照常） | 全部通过 | — |
| `test-hook.sh`（含在 Linux 上模拟 macOS 接力） | 61/61 | — |
| `verify-exec.sh` | 49/49 | 49/49 |
| `verify-multiuser.sh` | 24/24 | 24/24 |
| `verify-meta.sh` | 26/26 | 26/26 |
| `verify-conflicts.sh` | 正常结束，34 项一致 | 正常结束，34 项一致 |
| `verify-net.sh` | 25/25，跳过 1 项（测试机没有 iroh-relay） | 25/25，跳过 1 项 |
| `cargo check` 交叉编译到 `aarch64-apple-darwin`（mounter、provider，含测试） | 通过，没有警告 | — |
| `cargo check` 交叉编译到 `x86_64-pc-windows-msvc`（mounter、provider，含测试） | 通过，没有警告 | — |

Linux 的行为没有变：上面所有 Linux 脚本的结果和上一次一样。

## 这次没能测的

- **Windows、macOS 实际运行**：只能在你的电脑上测。步骤在 `BUILD-WINDOWS.md` 第 19–27 项和 `BUILD-MACOS.md` 第 9 项。
- **PowerShell profile 那段转发逻辑没有运行过**：测试机上安装 PowerShell 没有被允许，只检查了生成 profile 的 Rust 代码（单元测试 `ps_block_has_root`）。
- **转发覆盖不到的地方**：Claude Code 的 PowerShell 工具不加载 profile，Git Bash 和 cmd 也没有这个钩子，在这些地方要写 `rfs-run .\app.exe`。
  以后可以考虑用 Claude Code 的 PreToolUse 钩子改写命令，这次没有做。
- **Windows 整体交叉编译出可执行文件**：交叉检查用的是 clang-cl 和 mingw 头文件做 `cargo check`，没有链接出 .exe（链接要用微软的 SDK）。
- **iroh 中继那一项**：测试机没有 iroh-relay，`verify-net.sh` 里跳过了，和这次改动无关。

---

# 2026-12-12：协议 v8，按对比文档做的 6 项性能改进（`fdc45e3`、`6233826`、`6354323`、`199cc6f`）

改了什么（第 7 项“服务器上存磁盘副本”按要求不做）：
1. **本地端主动推送改动**：连上后先发整棵目录树的名字和属性，之后有改动就推送；服务器因此可以把属性和目录列表信任 60 秒（以前 1 秒）。不用设置，默认开启。
2. **批量元数据**：同时缺的多个属性合成一个请求；列目录时一次带回所有子项的属性。
3. **只镜像元数据**：文件内容仍然按需读取，服务器上不存副本。
4. **多个读请求同时在途**：缺的块按 1 MiB 分段同时取；网络很差时自动少取几段，免得每段都慢到超时。
5. **忽略规则**：`.git/objects`、`node_modules`、`target` 等默认不推送、不预读；`--ignore` 追加，`--exclude` 完全隐藏。
6. **冲突文件放在原文件旁边**：`文件名.rfs-conflict-时间`，服务器日志写明路径。

另外两处传输层的改动：QUIC 初始拥塞窗口 1 MiB（高延迟下每次写入少等将近一个往返），以及判丢包主要按时间（包乱序时不再把乱序当丢包）。
原因和数据见 `docs/perf/write-read-report.md` 第 11 节。

测试机：Linux x86_64，root，`cargo build --release` 编出来的程序（glibc 动态链接版）。没有 `tc netem`，延迟用 `scripts/udp-delay.rs` 模拟（见下）。

## 验证脚本（最终版本 `199cc6f`）

| 测试 | iroh（默认，`--relay none`） | `-q` 直连 |
|---|---|---|
| `cargo test`（proto 18、net 1、provider 34、mounter 34） | 全部通过 | — |
| `test-hook.sh` | 55/55 | — |
| `verify-multiuser.sh` | 24/24 | 24/24 |
| `verify-meta.sh` | 26/26 | 26/26 |
| `verify-conflicts.sh` | 正常结束，内容一致；冲突文件出现在原文件旁边 | 同左 |
| `verify-exec.sh` | — | 第一次 48/49，之后连跑 4 次都是 49/49 |
| `verify-net.sh`（自建 iroh-relay 1.7.0，含直连那一节） | 30/30，没有跳过 | （同一个脚本里） |

`verify-exec.sh` 那次失败的一项是“项目里的脚本 `./hello.sh` 在本地执行”：同一项里第一次调用结果不对、第二次对，之后没再出现，原因没找到。
脚本改成失败时打印第一次调用的输出，下次出现能看到是什么。

`verify-net.sh` 第一次跑是 29/30：经中继读一个刚在本地复制好的 8 MB 文件，内容不一致。原因是推送了“写了一半”的文件属性。
修法：推送时修改时间离当时不到 2 秒的文件先不用推送的属性（满 2 秒后照常用），读到的数据带文件大小和修改时间、和缓存不符就重新查。
测试本身也改了：等服务器上看到完整大小再比较（实测 7 ms 就看到了）。

## 改动前后（`scripts/bench-latency.sh`）

本地端放在单独的网络命名空间里，只能经 UDP 延迟代理到达服务器；每个方向每个包延迟同样的时间（不乱序）。
“旧”是这次改动之前的 v7 版本，“新”是 `199cc6f`，同一台机器、同一个脚本。测试仓库 60 个目录、2100 个源文件、300 个 `target` 文件，
`.git/objects` 里约 2100 个对象。三组延迟、两种连接方式都没有出现内容不一致、`git status` 不干净或断线。

**单向延迟 0 ms（往返 +0 ms）**，单位毫秒（超过 10 秒写成秒），两次的中位数

| 项目 | iroh 旧 | iroh 新 | `-q` 旧 | `-q` 新 | 快了 |
|---|---|---|---|---|---|
| 冷读 1 MB | 13 | 12 | 16 | 10 | 1.6× |
| 冷读 8 MB | 60 | 36 | 53 | 35 | 1.5× |
| 冷读 100 MB | 660 | 307 | 668 | 336 | 2.0× |
| find 整个仓库，第一次（3999 个文件） | 249 | 185 | 193 | 157 | 1.2× |
| find 整个仓库，再次（含 .git/objects） | 224 | 183 | 208 | 154 | 1.3× |
| find 源代码目录 src，再次（2100 个文件） | 74 | 37 | 70 | 30 | 2.3× |
| git status，第一次 | 123 | 87 | 112 | 81 | 1.4× |
| git status，再次 | 412 | 82 | 314 | 86 | 3.7× |
| 本地改了文件，服务器上看到 | 8 | 35 | 8 | 34 | 0.2× |
| 写 5 MB（dd bs=128k） | 75 | 82 | 74 | 74 | 1.0× |
| 追加 20 次 | 22 | 22 | 22 | 20 | 1.1× |
| 新建 100 个小文件 | 231 | 173 | 201 | 160 | 1.3× |

**单向延迟 20 ms（往返 +40 ms）**，单位毫秒（超过 10 秒写成秒），两次的中位数

| 项目 | iroh 旧 | iroh 新 | `-q` 旧 | `-q` 新 | 快了 |
|---|---|---|---|---|---|
| 冷读 1 MB | 282 | 94 | 272 | 94 | 2.9× |
| 冷读 8 MB | 722 | 278 | 728 | 285 | 2.6× |
| 冷读 100 MB | 8670 | 3122 | 9011 | 3096 | 2.9× |
| find 整个仓库，第一次（3999 个文件） | 29.3 s | 21.4 s | 29.3 s | 21.3 s | 1.4× |
| find 整个仓库，再次（含 .git/objects） | 29.3 s | 24.1 s | 29.3 s | 24.0 s | 1.2× |
| find 源代码目录 src，再次（2100 个文件） | 7390 | 52 | 7390 | 54 | 137× |
| git status，第一次 | 39.8 s | 1857 | 39.7 s | 1864 | 21× |
| git status，再次 | 39.4 s | 648 | 39.3 s | 656 | 60× |
| 本地改了文件，服务器上看到 | 254 | 141 | 254 | 140 | 1.8× |
| 写 5 MB（dd bs=128k） | 3222 | 1922 | 3294 | 1952 | 1.7× |
| 追加 20 次 | 946 | 927 | 950 | 925 | 1.0× |
| 新建 100 个小文件 | 13.6 s | 8426 | 13.6 s | 8369 | 1.6× |

**单向延迟 50 ms（往返 +100 ms）**，单位毫秒（超过 10 秒写成秒），两次的中位数

| 项目 | iroh 旧 | iroh 新 | `-q` 旧 | `-q` 新 | 快了 |
|---|---|---|---|---|---|
| 冷读 1 MB | 680 | 199 | 652 | 194 | 3.4× |
| 冷读 8 MB | 1875 | 449 | 1940 | 436 | 4.4× |
| 冷读 100 MB | 25.9 s | 4638 | 24.5 s | 4682 | 5.2× |
| find 整个仓库，第一次（3999 个文件） | 78.1 s | 70.1 s | 78.1 s | 70.0 s | 1.1× |
| find 整个仓库，再次（含 .git/objects） | 78.2 s | 70.7 s | 78.2 s | 70.7 s | 1.1× |
| find 源代码目录 src，再次（2100 个文件） | 19.8 s | 84 | 19.8 s | 84 | 234× |
| git status，第一次 | 117.9 s | 4664 | 118.4 s | 4661 | 25× |
| git status，再次 | 117.6 s | 1705 | 116.8 s | 1708 | 68× |
| 本地改了文件，服务器上看到 | 615 | 289 | 612 | 290 | 2.1× |
| 写 5 MB（dd bs=128k） | 7792 | 4896 | 7588 | 4922 | 1.5× |
| 追加 20 次 | 2454 | 2254 | 2451 | 2252 | 1.1× |
| 新建 100 个小文件 | 37.4 s | 20.5 s | 37.3 s | 20.4 s | 1.8× |


怎么读这几张表：
- **git status 和扫描源代码**快得最多：推送来的目录树直接回答，不用一个个去问。50 ms 下 git status 从将近 2 分钟变成 1.7 秒。
- **find 整个仓库**只快了 10–25%：大部分时间在默认不推送的 `.git/objects`（约 260 个目录，每个一个往返）。经常要扫它的话可以 `--ignore none`（没有测）。
- **冷读**快 3–5 倍，写入和新建文件快 1.5–1.8 倍；追加写本来就是一次一个往返，没有变化。
- **本地改动多久能在服务器上看到**：有延迟时更快（推送只要单程）；不加延迟时从 8 ms 变成 35 ms（监视器攒一小会儿再发）。

## 包乱序和丢包（`JITTER`、`LOSS`）

50±10 ms（每个包的延迟单独随机，包大量乱序，和 `tc netem delay 50ms 10ms` 一样），`-q`：

| | 写 5 MB | 冷读 1 MB | 冷读 8 MB | 新建 100 个小文件 |
|---|---|---|---|---|
| 旧版本 | 82–84 s，有一次出错（EIO） | 15.1 s | 197–268 s，有一次出错 | 36.4 s |
| 新版本 | 4.9–5.0 s | 0.3 s | 1.5–1.6 s | 20.4 s |

iroh 方式新版本一样（写 4.9–5.0 s，冷读 8 MB 1.3–1.4 s）。这就是以前报告里“延迟 50±10 ms 时每次写约 1 秒”的原因：QUIC 把乱序当成丢包。

真丢包 1%（50 ms）：新旧版本差不多（写 5 MB 33–37 s，新建 100 个文件 32–40 s），这时瓶颈是丢包下单条连接的吞吐。
修之前新版本在这里会读超时出错（多段同时取，每段都太慢），改成按耗时自动减少预读后不再出错。

## 这次没能测的

- **需要 `tc netem` 的脚本**（`net-perf.sh`、`bench-cold-read.sh`、`diag-write-latency.sh`）：这台机器没有 netem，用 `udp-delay` 代替。
- **真实跨机器网络**、Wi‑Fi、移动网络。
- **macOS、Windows 上的改动推送**（FSEvents、ReadDirectoryChangesW）没有实际运行；`winfs.rs` 这台机器编不了，只确认了它用到的接口没变。
- **大目录树**：超过 30 万项时自动退回 1 秒有效期，逻辑有，没有实测。
- **打包版**：`scripts/build.sh` 需要 Docker，这台机器没有，测的是 `cargo build --release` 的程序。
