# rfs：反向文件挂载

让服务器上的程序（比如 Claude Code）像访问本地磁盘一样读写**你电脑上**的项目文件，但文件不放在服务器上；你不用的时候一条命令（或 Ctrl-C）断开，服务器立刻拿不到任何东西。

```
你的电脑                              Linux 服务器
rfs-provider  ── 主动连出 (QUIC) ──▶  rfs-mounter ──FUSE──▶ ~/rfs/<你的名字>
(真正读写磁盘)                         (监听端口，发请求)     (Claude Code 在这里工作)
```

**全部命令、参数、日志和环境变量的速查见 [docs/USAGE.md](docs/USAGE.md)。**

一台服务器可以同时服务多个用户：每个本地端用 `--name` 指定自己的目录名，互不影响（见下面的“多用户”一节）。

连接方向：本地端连服务器，所以你的电脑不需要公网 IP、不需要开放端口。
连上之后角色对调：服务器端发请求，本地端应答。

## 状态

**Rust 代码没有经过编译验证。** 这些代码是在没有 Rust 工具链、没有外网的环境里写的，没有 `cargo build` 过，第一次编译很可能要修几处小错误，请把报错贴给我。
**协议是 v6，与旧版本不兼容：三个程序要一起升级。**

真实运行过的部分（在沙箱里）：
- **LD_PRELOAD 钩子**（C）：`bash scripts/test-hook.sh`，35 项检查，只需要 cc 和 bash。覆盖 `execl/execlp/execle/execv/execvp/execve/execvpe/posix_spawn/posix_spawnp`、真实的 bash 和 Python `subprocess`，
  以及 shell 集成脚本（`command_not_found`、命令历史能在交互式 bash 里按 ↑ 找回、不重复你亲手敲的命令）。musl/Alpine 上请在你的服务器上也跑一遍。
- 引号处理、历史记录格式、序号解析这些纯算法：用 Python 复刻后核对过逻辑。

**没有验证过的部分：** 全部 Rust 代码；macOS 上的一切（C 钩子的 macOS 分支只通过了语法检查）；Windows 的命名管道、PATH 写入、PowerShell 集成；musl。
编译后请依次运行：`cargo test -p rfs-proto -p rfs-provider -p rfs-mounter -p rfs-run`、`bash scripts/test-hook.sh`、`bash scripts/verify-exec.sh`（需要 FUSE 环境）；
Windows 请按 `BUILD-WINDOWS.md` 末尾的清单，macOS 请按 `BUILD-MACOS.md` 的清单。

## 三个平台，三个程序

每个平台的发布包里都有同样的三个程序：`rfs-provider`（运行在**你的电脑**上）、`rfs-mounter`（运行在**服务器**上）、`rfs-run`（服务器上的命令入口，让命令在你的电脑上执行）。
三个平台的功能尽量一致；操作系统本身限制了的地方，下表如实列出：

| | Linux | macOS | Windows |
| --- | --- | --- | --- |
| `rfs-provider`（你的电脑） | ✓ | ✓ | ✓ |
| `rfs-mounter`（服务器） | FUSE（`fuse3`） | macFUSE 或 FUSE-T（**未验证**） | WinFsp |
| `rfs-run` | ✓ | ✓ | ✓ |
| 多个用户同时用 | ✓ | ✓ | 只有一个盘符，单用户 |
| 在本地执行任何命令（按名字敲的） | LD_PRELOAD 钩子，**不用任何代理** | 自动生成的代理 + `command_not_found`；钩子可选 | 自动生成的代理 |
| 在本地执行挂载目录里的程序（`./gradlew`、`target/debug/app`） | ✓ 钩子 | 开启钩子时（Homebrew 的 shell）；系统 shell 受 SIP 限制 | 拦截不到，需要显式写 `rfs-run.exe .\app.exe` |
| 本地端（`--exec`）连上后自动完成服务器设置 | ✓ 编译钩子 + shell 集成 | ✓ 代理目录 + shell 集成 | ✓ 代理目录 + PATH（写系统 PATH 要管理员身份） |
| 代理随本地的命令清单自动增删 | 不需要代理 | ✓ | ✓ |
| 严格模式 `RFS_EXEC_STRICT=1`（本地端不可用时报错，不退回服务器） | ✓ | ✓ | ✓ |
| 提醒“在挂载里工作、但没拿到新环境”的进程 | ✓ 扫描 `/proc`，日志里点名 | ✗ 用 `rfs-run doctor` 自查 | ✗ 用 `rfs-run doctor` 自查 |
| 命令历史，按 ↑ 找回 | bash、zsh | zsh、bash | PowerShell（cmd 用 `rfs-run history`） |
| 一行连接地址、记住连接 | ✓ | ✓ | ✓ |

## 构建

要求：Rust 稳定版（最新的即可）。

```
cargo build --release
cargo test -p rfs-proto -p rfs-provider -p rfs-mounter -p rfs-run
```

服务器上的依赖：Linux 需要 fuse3（提供 fusermount3），例如 `sudo apt install fuse3`；macOS 需要 macFUSE 或 FUSE-T；Windows 需要 WinFsp。
`scripts/build.sh` 在各系统上打出包含三个程序的发布包（见“打包与流水线”）。

## 运行

**服务器**（先启动）。什么参数都不用给：监听 UDP 7000，挂载根目录是 `~/rfs`（Windows 是盘符 `R:`），不存在会自动创建：

```
rfs-mounter
```

它启动后会打印一行**连接地址**（要的话再加一个 `--exec`，见下）：

```
rfs-provider rfs://203.0.113.5:7000#3f9a…（64 位指纹）
```

**你的电脑**：进入要共享的项目目录，把那一行粘贴过来就行（项目目录省略 = 当前目录，名字省略 = 你的系统用户名）：

```
cd 我的项目
rfs-provider rfs://203.0.113.5:7000#3f9a…
```

连接地址 `rfs://[名字@]主机[:端口]#指纹` 把“连到哪、叫什么名字、怎么确认服务器是真的”合成一段，只需要复制一次：
- **主机**可以是 IP 也可以是域名，每次重连都会重新解析，服务器换了 IP 也能连上；
- 要换个名字：`rfs://alice@203.0.113.5:7000#…`，或者 `--name alice`；
- **以后在这个目录里直接运行 `rfs-provider`**，它记得上次的连接地址和选项（存在 `~/.rfs/provider/`，`rfs-provider --forget` 忘掉，`--no-save` 不记）；
- 服务器只检测到内网地址时，横幅里照用它（同一内网、Tailscale 里能直接连）并提醒你从外网连接要换成公网地址；什么都检测不到时写 `<服务器地址>` 让你自己换。用 `--public-host 域名`（或环境变量 `RFS_PUBLIC_HOST`）可以让它直接打印对的。
- 连不上时，最常见的原因是服务器的防火墙或云服务商的安全组没有放行 **UDP** 7000（不是 TCP）。

旧写法仍然可用：`rfs-mounter 0.0.0.0:7000 ~/rfs`、`rfs-provider 主机:7000 /项目目录 --name alice --pin 指纹`。

连上之后，服务器上的 `~/rfs/alice` 就是你电脑上那个目录。试试：

```
ls ~/rfs/alice
cat ~/rfs/alice/某个文件
echo hi > ~/rfs/alice/new.txt        # 你电脑上应该立刻出现 new.txt
```

注意：`~/rfs/alice` 是在你的本地端**第一次连上来时才创建并挂载**的，所以要先启动本地端，再在服务器上进入这个目录工作。

不用时：在你电脑上按 Ctrl-C。服务器端会立即清空**你这个名字**的缓存，之后对 `~/rfs/alice` 的访问全部失败（ENOTCONN），直到你再次连上；别人的目录不受影响。
在服务器上按 Ctrl-C 则会锁住所有人、清缓存，并逐个卸载（卸载后会删掉自己创建的空目录）。
如果服务器端进程被 `kill -9`，挂载点会卡住，用 `fusermount3 -u ~/rfs/alice`（macOS 是 `umount -f`）逐个手动卸载；残留时再次启动会报 `Transport endpoint is not connected`，处理方式相同。

## macOS 服务端

`rfs-mounter` 也可以跑在 Mac 上（比如一台放在办公室的 Mac mini），用 macFUSE 或 FUSE-T 挂载。**这条路径我没有在真实的 macOS 上编译或运行过。**

- 安装：[macFUSE](https://macfuse.github.io)（需要在“系统设置”里批准内核扩展）或 FUSE-T（`brew install --cask fuse-t`，不需要内核扩展）；编译还需要 `brew install pkgconf`。`scripts/build.sh` 默认优先 FUSE-T，可用 `RFS_MACOS_FUSE=fuse-t|macfuse` 显式指定；它会生成 FUSE-T 所需的 pkg-config 兼容层，并清理可能复用错后端的 `fuser` 缓存（详见 `BUILD-MACOS.md`）。
- 挂载选项和 Linux 不同：卷名显示为 `rfs-<名字>`；加了 `noappledouble`、`noapplexattr`，免得生成 `._` 文件污染你的项目目录；
  `allow_other` 默认不开（macFUSE 需要先在系统里放开），所以只有运行 `rfs-mounter` 的这个用户能访问挂载点；需要别的用户时设置 `RFS_ALLOW_OTHER=1`。
- **命令转发**：macOS 的 SIP 会让系统自带的 shell（`/bin/zsh`、`/bin/bash`）丢掉 `DYLD_INSERT_LIBRARIES`，钩子管不到它们启动的命令。所以默认的做法是：
  `rfs-mounter` 按你电脑上的命令清单自动生成同名符号链接（放在 `~/.rfs/bin`，自动设置时会把它加进 PATH），再加上 zsh 的 `command_not_found_handler`。
  你电脑上卸载了的命令，代理也会被删掉（只删它自己生成的，记在 `~/.rfs/bin/.rfs-auto-shims`；你用 `rfs-run setup --add` 建的、目录里别的文件不动）。
  位于系统目录（`/bin`、`/usr/bin`、`/sbin`、`/usr/sbin`）里的命令默认不生成代理，免得盖掉系统命令；想让其中某些也走本地：`RFS_SHIM_FORCE=git,python3`；`RFS_NO_PROXIES=1` 完全关掉。
  用 Homebrew 的 bash / zsh 的话，可以 `rfs-run setup --hook` 打开钩子，这时挂载目录里的 `./gradlew` 之类也能拦截。钩子默认不开，是因为：架构对不上的进程会被 dyld 直接终止，风险比收益大（`setup` 会尽量编成 arm64 + x86_64 通用库）。
- 命令历史接进 zsh（`~/.rfs/init.zsh`）。

## 多用户

服务端（Linux）支持多个用户同时使用，每个用户的“配置路径”由客户端指定：

```
# 服务器（监听地址请按上面的安全建议选择，例如 Tailscale 地址）
./rfs-mounter 100.x.y.z:7000 /srv/rfs

# Alice 的电脑                                    # Bob 的电脑
./rfs-provider host:7000 ~/work/app --name alice   ./rfs-provider host:7000 ~/code/site --name bob
```

得到 `/srv/rfs/alice` 和 `/srv/rfs/bob`，各自独立：连接、块缓存、写序号、锁定状态都是分开的，
一个人断开、Ctrl-C 或网络抖动不会影响另一个人。同一个名字重连会复用原来的挂载点，正在里面工作的程序不会被打断。

名字规则（两端都会检查）：1–64 个字符，只能含字母、数字、`-`、`_`、`.`，且以字母或数字开头。
刻意限制为**单层名字**：它会被直接当作 `<mount-root>/<名字>` 的目录名，这样不可能出现 `..` 之类的路径穿越，也不会出现“一个挂载点嵌套在另一个里面”的情况。

服务端的环境变量：

| 变量 | 默认 | 作用 |
| --- | --- | --- |
| `RFS_ALLOW` | 不限制 | 名字白名单，逗号分隔，例如 `alice,bob`。名单外的名字会被拒绝，且不会创建挂载点 |
| `RFS_MAX_MOUNTS` | 16 | 名字数量上限，防止被灌满挂载点 |
| `RFS_CACHE_MB` | 256 | **每个名字**的块缓存上限。总占用 = 上限 × 同时使用的名字数，内存小的机器请调小 |

被服务器拒绝时（名字不在白名单、数量超限、协议版本不一致、被同名的另一个本地端顶掉），本地端会打印原因并**退出**，不会无限重连。

Windows 服务端（WinFsp 只有一个盘符）是单用户：第一个连上来的名字占用它，其他名字会被拒绝。Linux 和 macOS 服务端支持多用户。

**多用户安全须知（请读）：**

- 名字只是目录名，**不是身份**。目前没有认证，谁都可以用任何名字连进来；同名的新连接会顶掉旧连接。
  在加上认证之前，请用 `RFS_ALLOW` 加防火墙/Tailscale/SSH 转发限制谁能连上来，并且只让互相信任的人共用一台服务器。
- 挂载使用了 `AllowOther`，服务器上**所有**系统用户都能访问 `<mount-root>` 下的所有名字目录（受文件权限位约束，但权限位来自各自的本地文件）。
  这套机制隔离的是“各个本地端的连接和缓存”，不是服务器上的系统账号。需要账号级隔离的话，请为每个用户单独运行一个 rfs-mounter（不同端口、不同挂载根目录、不同系统账号）。

## 在本地执行命令（rfs-run）

（这一节是整个项目的核心用途；只想共享文件的话，前面的内容已经够了。）

目标：文件和环境都在你的电脑上，服务器上在挂载目录里敲的**任何命令**——`cargo build`、`./gradlew test`、`zig build`、`python manage.py test`、`git status`、项目里的 `./build.sh`、刚在本地编出来的 `target/debug/app`——
**命令本身也在你的电脑上跑**，输出和退出码原样回到服务器。Claude Code 在服务器上照常工作，不需要改任何习惯，也不需要事先告诉系统“有哪些命令”（开发环境是多变的）。

### 原理：拦截“启动程序”，而不是维护一份命令清单

**能不用代理的地方，就不用代理。** 代理（在 PATH 里放一个同名的假命令）只能覆盖“按名字敲的命令”，而且每个命令都要有一份。所以每个平台用的是**该系统允许的最直接的办法**：

- **Linux：LD_PRELOAD 钩子，零代理。**（`rfs-run/hook/rfs_hook.c`，`rfs-run setup` 用服务器上的 cc 编译）：钩住 `execve`、`execvp`、`posix_spawn` 这一族。
  只要一个进程的**当前目录在挂载目录里**，它启动的任何程序——不论是按名字、绝对路径还是 `./x` 相对路径——都先交给 `rfs-run` 判断。覆盖 shell、Node、Python、Rust 等一切会启动子进程的程序。
  再加上 **command_not_found 处理**（bash 的 `command_not_found_handle`、zsh 的 `command_not_found_handler`）：服务器上根本没装、只有你的电脑上才有的命令（`zig`、`bazel`、公司内部工具）找不到时，转给 `rfs-run`。
- **macOS：** 系统自带的 shell 受 SIP 保护，会丢掉 `DYLD_INSERT_LIBRARIES`，钩子管不到它们启动的命令。所以默认用 `command_not_found` 加**自动生成**的代理（见“macOS 服务端”）；用 Homebrew 的 shell 时可以打开钩子。
- **Windows：** 没有任何和 LD_PRELOAD 等价的、不需要内核驱动的办法，用**自动生成**的代理（见“Windows 服务器”）。

“自动生成”的意思是：你不需要维护任何清单。`rfs-mounter` 从你的电脑收到它 PATH 里所有命令的清单（装了新工具 30 秒内就更新），自己生成和删除代理。Linux 上想要代理（比如某些进程拿不到 LD_PRELOAD 的环境）可以 `rfs-run setup --proxies`。

`rfs-run` 拿到命令后问 `rfs-mounter`，由它按下面的条件决定去向。**不满足任何一条，命令都原样在服务器上运行**（`exec`，argv、环境、工作目录都不变），所以没开这个功能、或者你的电脑没连上时，体验和以前完全一样。

```
命令 ──钩子──▶ rfs-run ──本机通道──▶ rfs-mounter ──判断──▶ 本地：QUIC ──▶ rfs-provider ──▶ 你电脑上执行
                                                    └────▶ 服务器：原样 exec（什么都没变）
```

在本地执行，当且仅当：
- 当前目录在某个挂载目录里；
- 你的电脑连着，并且开启了执行（`--exec-allow`）；
- 命令没有被你的 `--exec-deny` 拒绝；
- 在 `*` 模式下，命令不属于“只在服务器上运行”的默认清单（见下）；
- 按名字找的命令，你的电脑 PATH 里真的有它（本地没有就留在服务器上）；挂载目录里的程序（`./gradlew`）则直接用你电脑上的那个文件。

### 设置

服务器：只要启动 `rfs-mounter`（`rfs-run` 要和它放在同一个目录，发布的包里本来就是这样）。
Linux 上需要有 C 编译器来编译钩子：Alpine `apk add gcc musl-dev`，Debian/Ubuntu `apt install gcc`；macOS 是 `xcode-select --install`。

```
rfs-mounter            # 它会打印连接地址
```

你的电脑：把 rfs-mounter 打印的那一行粘贴过来，再加一个 `--exec`（任何命令；必须带指纹，连接地址里已经有了）：

```
rfs-provider rfs://203.0.113.5:7000#3f9a… --exec
```

**连上之后服务器这边自动完成设置**：第一个带 `--exec` 的本地端连上来时，`rfs-mounter` 运行一次 `rfs-run setup --auto`——
Linux 编译并启用钩子，三个平台都会建好代理目录、写好 PATH 和 shell 集成脚本；macOS / Windows 随后按你电脑上的命令清单生成代理。
过程写在 rfs-mounter 的日志里。内容没变时（同一个版本、同样的目录）什么都不做，所以每次重启都可以放心地自动运行。
- 设置写进的是**运行 rfs-mounter 的那个用户**的配置（`~/.profile`、`~/.bashrc`、`~/.zshrc`；Windows 是 PATH 和 PowerShell profile）。
  你在服务器上用另一个用户工作的话，用那个用户手动运行一次 `rfs-run setup`。
- 不想让它改配置：`RFS_AUTO_SETUP=0`，之后手动运行 `rfs-run setup`。运行过 `rfs-run remove` 也会停止自动设置（手动 `rfs-run setup` 恢复）。
- Windows：自动设置时 rfs-mounter.exe 是什么身份就写哪个 PATH。代理要排在 `C:\Program Files` 里的命令前面，必须写**系统 PATH**，
  所以请用管理员身份启动 rfs-mounter.exe，或者用管理员身份手动运行一次 `rfs-run.exe setup`。

`--exec` 就是 `--exec-allow '*'`，意思是“任何命令”。想收紧就用明确的清单（`--exec-allow cargo,npm,dotnet`：只允许按名字启动清单里的命令，`./x` 这类带路径的不行），
或者 `--exec` 加拒绝清单（`--exec-deny rm,git`）。选项只需要给一次，之后在这个目录里直接运行 `rfs-provider` 就会沿用。

**唯一要你动手的一步**：第一次设置之后，**新开一个终端**（或 `. ~/.profile`），**在新终端里重新启动 Claude Code / VS Code 服务端**——
已经在运行的进程拿不到新的环境（LD_PRELOAD、RFS_HOOK_ROOT、PATH），这是操作系统决定的，没法替它们改。
Linux 上 rfs-mounter 每 30 秒检查一次：哪个进程在挂载目录里工作、却没有加载钩子，就在日志里点名提醒（`RFS_HOOK_WATCH=0` 关闭）。
macOS / Windows 上没有这项检查，用 `rfs-run doctor` 自查。之后再连接、重启 rfs-mounter，都不需要再做任何事。
`rfs-run doctor` 检查整条链路：socket、钩子环境变量是否生效、当前目录是否在挂载里、命令历史。

**确保在你的电脑上执行（严格模式）**：默认情况下，本地端没连上、或者连上了但没带 `--exec` 时，挂载目录里的命令会照常在服务器上运行（和没装这套工具一样）。
如果你希望“在挂载目录里，该在本地跑的命令就一定在本地跑，跑不了就报错”，在服务器上启动 rfs-mounter 时设置 `RFS_EXEC_STRICT=1`：
- 本地端还没连上 / 没开启命令执行时，命令报错退出（`rfs: … 命令没有执行`），不会悄悄在服务器上运行；
- 本地端断线、主动退出时本来就报错，不受影响；
- 有意留在服务器上的仍然留在服务器上：shell 和包装器（不然 `bash -c` 都跑不了）、“只在服务器上运行”的清单、你的 `--exec-deny`、明确白名单之外的命令，以及你电脑上根本没有的命令。

### 哪些在本地、哪些留在服务器

`*` 模式下，**默认全部在本地**——文件就在本地，在本地跑既快（`git status`、`grep -r`、`find` 不再经过网络文件系统）又和你平时的环境一致，
而且你在本地启动的服务（`npm run dev`）用 `curl localhost:3000` 也能访问到。只有这几类留在服务器上（`rfs_proto::SERVER_ONLY_DEFAULT`）：

- **shell 和包装器**：sh、bash、zsh、env、sudo、timeout、xargs、nohup ……它们自己留在服务器上，**它们接着启动的命令仍然会被单独判断**，
  所以 `timeout 60 cargo test`、`bash -c "npm test | tee log"` 里的 cargo、npm、tee 照样在本地跑。
  这一点很重要：Claude Code 的 Bash 工具用 `bash -c` 加载服务器上的 shell 快照文件、把当前目录写进服务器的 /tmp，整个搬到你电脑上会直接失效。
- **需要真正终端的交互程序**（没有伪终端）：vim、nano、less、man、top、tmux ……
- **这台服务器本身的东西**：systemctl、apt/apk、mount、ps、kill、ip、hostname、whoami、df ……
- **远程登录**：ssh、scp、sftp；以及这套工具自己、claude。

调整：服务器上设环境变量 `RFS_SERVER_ONLY=a,b` 追加；你的电脑上用 `--exec-deny` 拒绝（拒绝清单优先于一切）。
明确列出的白名单（不用 `*`）不受默认清单影响：你写了 `--exec-allow bash`，bash 就会在本地跑。

### 其他行为

- **新装的工具自动发现**：`rfs-provider` 把你电脑 PATH 里有哪些命令告诉服务器，并且每 30 秒看一眼，装了新工具不用重启任何东西；卸载了的，macOS / Windows 上的代理也会跟着删掉。
- **工作目录对应**：服务器上的 `~/rfs/alice/sub` ↔ 你电脑上的 `<项目目录>/sub`。
- **路径替换**：命令参数里的服务器路径（`~/rfs/alice/...`，含 `--manifest-path=...` 这种）会换成本地路径；
  输出里出现的本地项目路径（编译错误、Python/Node 的堆栈）会换成服务器路径，Claude Code 才能顺着报错找到文件。
- **输入输出**：stdout、stderr 分开实时回传，stdin 会传给本地命令，退出码原样返回；Ctrl-C（SIGINT / SIGTERM）会转给本地的命令及其子进程，连按三次 Ctrl-C 直接放弃等待。
- **本地的环境**：命令用你电脑上的 PATH、工具链、缓存、凭据运行。服务器传来的环境变量只放行 `CI`、`NO_COLOR`、`FORCE_COLOR`、`CARGO_TERM_COLOR`、`RUST_BACKTRACE`、`RUST_LOG`、`NODE_ENV` 等少数几个，可以用 `--exec-env A,B` 追加。
- **命令结束后**：服务器会丢掉这个名字的缓存（本地文件可能变了很多），之后重新读取。
- **断线**：命令执行中连接断了，本地的命令会被终止（不会留下无人看管的进程）。命令不是幂等的，所以**不会自动重试**。
- **你的电脑离线或已主动退出**：命令会报清楚的错并失败，**不会**悄悄退回服务器上运行。
- **性能**：挂载目录里每启动一个程序，钩子会多一次进程启动和一次本机通道往返（几毫秒）。不在挂载目录里的进程只多一次 `getcwd`。
- **随时关掉**：`RFS_HOOK_DISABLE=1` 暂时关掉钩子；`RFS_HOOK_SKIP=a,b` 让某些命令永远不拦截；`rfs-run remove` 撤销全部设置。

### Windows 服务器

```
rfs-mounter.exe X:      # X: 是挂载出来的盘符（不给就是 R:）；启动后打印一行连接地址。建议用管理员身份启动（自动设置要写系统 PATH）
```

你的电脑上的命令一样（粘贴连接地址，加 `--exec`）。Windows 没有 LD_PRELOAD 这样的机制，所以做法不同：

- **按你电脑上的命令清单自动生成代理**：`rfs-mounter.exe` 收到你电脑的命令清单（并随着你装新工具持续更新）后，给每个命令在代理目录里生成一个 `rfs-run.exe` 的同名硬链接
  （`zig.exe`、`bazel.exe` ……，几乎不占空间）。Windows 自带的命令（System32 里已有的）不生成，免得盖掉系统命令；shell 和上面的“只在服务器上运行”清单同样不生成。
  代理目录（默认 `%USERPROFILE%\.rfs\bin`，`RFS_SHIM_DIR` 可改）由自动设置（或手动 `rfs-run.exe setup`）建好并加进 PATH。
  你电脑上卸载了的命令，代理也会被删掉；`rfs-run.exe` 升级后，旧代理会换成新版本（正在运行的那几个下次再换）。
- **PATH**：Windows 的 PATH 是“系统在前、用户在后”。代理要排在 `C:\Program Files\dotnet`、`nodejs` 这些系统级安装之前，就必须写进**系统 PATH**，所以 `setup` 需要管理员身份；
  不是管理员时它会退而写用户 PATH，并明确提醒你（那种情况下系统级安装的命令仍会排在前面，代理不生效）。新开的终端、重新连接的 VS Code 才会看到新的 PATH。
- **路径替换**：服务器路径是 `X:\...`。参数里的 `X:\src\a.rs`、`x:/src/a.rs`（不区分大小写）会换成本地路径；输出里的本地路径会换成 `X:\...`（反斜杠），所以报错点得开。
- **本机通道**：命名管道 `\\.\pipe\rfs-exec-<用户名>`，只接受本机连接，默认权限下只有同一用户、管理员和 SYSTEM 能写入。
- **退回服务器**：不在挂载盘里、本地没有这个命令等情况，`rfs-run.exe` 会找到 PATH 里真正的命令（跳过代理目录）启动它，等它结束并带回退出码。
- **做不到的**：Windows 上没法在“启动进程”这一步拦截，所以**挂载盘里按路径启动的程序**（`.\app.exe`、`.\build.bat`）仍在服务器上运行；按名字敲的命令都能覆盖。
  需要时显式写 `rfs-run.exe .\app.exe`：它会把程序的绝对路径（`X:\...`）交给 rfs-mounter，在你的电脑上运行对应的那个文件。

### 限制

- **没有伪终端**：stdout 不是终端，所以彩色输出靠 `rfs-run` 在你于终端里敲命令时自动加上 `CARGO_TERM_COLOR=always` 之类的变量来保留；
  需要真正终端的交互程序（vim、`python` 无参数进入的 REPL）留在服务器上，不带参数且 stdin 是终端的命令也直接在服务器上运行。
- **钩子的边界**（Linux）：对**静态链接**的程序自己启动子进程（比如 Go 编译出来的工具直接用系统调用）无效，对 setuid 程序无效，对没有继承 LD_PRELOAD 环境的进程无效
  （这种环境里可以用 `rfs-run setup --proxies` 补上代理）。注意只有**本机上启动的程序**才受影响：被拦截的命令一旦在你的电脑上跑起来，它的子进程当然也都在你的电脑上，不再经过钩子。
- **只看当前目录**：钩子判断的是进程的工作目录。在 `/tmp` 里运行 `~/rfs/alice/target/debug/app`（程序在挂载里、工作目录不在）不会被拦截。
- **物理限制**：挂载目录里如果是在服务器上编出来的 Linux 程序，而你的电脑是 macOS / Windows，它在你的电脑上当然跑不了（`exec format error`）。反过来，在你电脑上编出来的程序现在能直接在本地跑，这正是目的。
- 路径替换按“完整的路径段”匹配；路径里含空格时，Windows 项目路径里空格之后的反斜杠不会换成正斜杠。
- 本机 socket 默认 `/tmp/rfs-exec-<用户id>.sock`、权限 0600，只有运行 rfs-mounter 的用户（和 root）能用。
  rfs-mounter 以 root 运行、你用别的用户登录时，给 rfs-mounter 设置 `RFS_EXEC_SOCK_MODE=666`（或 660 加合适的组）。

## 命令历史：按 ↑ 重新运行

每条经过 `rfs-run` 的命令都会记进历史，**包括 Claude Code 等工具替你运行的**，所以你在终端里按 ↑ 就能找回它们，回车重新运行——就像它们是你自己敲的一样。

- **记录**：`~/.rfs/history`（Windows 是 `%USERPROFILE%\.rfs\history`），一行一条：时间、`L`/`S`、目录、命令。`L` = 在你的电脑上执行的，`S` = 在挂载目录里、但留在服务器上执行的；和 rfs 无关的命令（当前目录不在挂载里）不记。
  命令一开始就记，所以长时间运行的命令（`npm run dev`）也能马上在历史里找到。文件超过 512 KB 时只保留最近 2000 条。含换行的命令不记。`RFS_HISTORY=0` 关闭，`RFS_HISTORY_FILE` 换位置。
- **按 ↑**：`rfs-run setup` 安装的 shell 集成脚本（`~/.rfs/init.bash`、`init.zsh`）会在每次出现提示符时，把新记下的命令放进这个 shell 自己的历史里；刚打开 shell 时先放进最近 20 条（`RFS_HISTORY_IMPORT` 可改）。
  你亲手敲的命令不会被重复放进去。PowerShell 的集成脚本写进 `profile.ps1`，放进 PSReadLine 的历史；cmd.exe 做不到这一点，用下面的命令。
- **命令**（所有平台都有）：
  - `rfs-run history [条数]` 列出最近的（默认 30 条）：`序号  多久以前  L|S  命令    # 目录`；
  - `rfs-run again [序号]` 重新运行一条：不给序号 = 最后一条，`-2` = 倒数第二条；在记录时的目录里运行；
  - 你的电脑上同样有：`rfs-provider history` 列出服务器让你的电脑执行过的所有命令，`rfs-provider rerun [序号]` 在本地、在记录时的目录里重新运行其中一条。

## 安全：请先读这一段

- **在本地执行命令 = 让服务器以你的身份、在你共享的目录里运行代码。** 这是本功能的本质。
  **`--exec-allow '*'`（任何命令）是最大的授权**：服务器上的任何进程，只要工作目录在挂载里，就能在你的电脑上运行任何程序——包括 `rm`、`curl ... | sh`、读你家目录里的东西。
  它不是“白名单”，而是“信任这台服务器和它上面跑的一切（包括 Claude Code 和它调用的工具）”。如果你不能完全信任，请改用明确的清单（`--exec-allow cargo,npm`）或者 `*` 加 `--exec-deny`。
  即使是明确的清单，cargo / npm / python 这类工具本身也会执行项目里的任意代码（build.rs、npm scripts、setup.py），所以清单只限制“服务器能直接启动什么”，不是沙箱。
  这一点不会因为设置了 `--pin` 而改变：`--pin` 只保证连上的是你的服务器，不保证服务器上跑的东西可信。
  已有的防护（都在你的电脑上、由 rfs-provider 自己检查，不信任服务器）：
  默认关闭；必须用 `--exec-allow` 明确开启；**必须同时给 `--pin`**，否则拒绝启动（防止有人冒充服务器）；`--exec-deny` 优先于一切；
  明确清单模式下只能按命令名启动（不接受 `./x`、`/bin/x`），`*` 模式下带路径的程序必须在共享目录之内；工作目录必须在共享目录内；环境变量只放行固定清单；并发数有上限（`--exec-max`，默认 4）；
  服务器那条流一断，命令连同子进程立刻被终止。
- **服务器身份**：`rfs-mounter` 第一次启动会生成一份证书，保存在 `~/.rfs-mounter/`（`RFS_IDENTITY_DIR` 可改），之后每次启动沿用，所以指纹不变。
  本地端用 `--pin <指纹>`（或环境变量 `RFS_PIN`）固定它：指纹不一致就连不上，握手签名照常校验，只有持有私钥的真服务器才能通过。
  想换证书：删掉那个目录里的 `cert.der`、`key.der` 重启，再把新指纹告诉本地端。
- **服务器还不校验谁连进来。** 链路是 QUIC（TLS 1.3）加密的，`--pin` 解决的是“你的电脑确认对面是真服务器”，
  反方向（服务器确认对面是你）还没有做：任何能连到监听端口的人，都可以用任意名字连上来，给服务器喂假文件。
  所以：监听地址请绑定到 `127.0.0.1`（配合 SSH 端口转发）、Tailscale 地址，或用防火墙只允许你自己的 IP，**不要直接暴露到公网**。
  多用户时尤其如此：任何能连上端口的人都可以用任意名字创建挂载点（`RFS_ALLOW` 只能限制名字，不能证明对方是谁）。
  这个方向的认证（共享密钥或双向 TLS）是下一步。
- 本地端只导出你指定的目录。含 `..` 的路径、以及解析后跑到导出目录之外的符号链接，一律拒绝；指向目录之外的符号链接在目录列表里直接隐藏。
- **服务器创建符号链接有额外限制**（防止它在你的电脑上布下会把你带出导出目录的链接）：目标必须是相对路径；只允许开头的 `..`（`../x` 可以，`a/../x` 不行）；按字面解析后不能离开导出目录。所以绝对路径的链接会被拒绝——例如 Python venv 里的 `python3 -> /usr/bin/python3`，venv 在挂载目录里创建会失败；`node_modules/.bin`、git 里常见的相对链接都没问题。
- **chmod 只取低 9 位**：setuid、setgid、sticky 一律丢弃，服务器上的程序不能借此在你的电脑上造出可提权的文件。不能改导出根目录自身的权限。chown 被忽略（所有文件在服务器上都显示为访问者所有）。
- 已知限制：检查路径和实际打开文件之间有一个极小的时间窗口（符号链接竞态）。要彻底解决需要改用 `openat` 一类的接口，目前没做。
- 缓存只在服务器内存里，不写服务器磁盘。
- **Claude 读过的文件内容，会作为对话上下文发送给模型服务。** 挂载方案管不到这一层，这是使用 AI 编程工具本身的性质。

## 行为与取舍（和之前设计文档的差别）

- **写入是直写（write-through）**：每次写入都等本地端确认后才返回。好处是服务器崩溃不会丢你已经“写成功”的数据；代价是每次写多一次往返。
  之前文档里的“先写内存、异步回写”暂时不做，等稳定后再作为可选项加回来。
- **没有内存日志了**：断线时，正在进行的请求会用同一个序号反复重发（最长 60 秒），直到成功或超时报错。
  本地端对已处理过的序号只确认、不重复执行，所以重发不会写两遍。
- **`applied_seq` 已落盘**：本地端把已处理的最大序号存在导出目录之外（默认 `~/.rfs`），重启后恢复。
- **冲突检测**：服务器端写入时带上它认为的文件版本（修改时间）。如果你在本地改过这个文件，写入会被拒绝（应用程序看到 `ESTALE`），
  本地文件保持原样，被拒绝的数据另存到 `~/.rfs/conflicts/`。
- **读取按 128 KiB 分块缓存**，缺的块合并成一次请求，顺带预读后面 2 块；缓存上限 256 MiB（LRU）。
- **文件属性、目录列表只信任 1 秒**，读文件时还会核对版本，所以你在本地改了文件，服务器大约 1 秒内就能看到。
  这是在没有“变更主动推送”的情况下的折中；有了推送之后可以把时间拉长，速度会更好。
- **所有修改类操作都是幂等的**，包括创建、删除、重命名、截断。
- **已支持**：chmod、修改访问/修改时间（`touch`、`cp -p`、`tar`、`rsync -t`）、创建和读取符号链接（受上面的规则限制）。
  - 修改时间同时是冲突检测的“版本号”：服务器改时间后，基准版本会同步更新，不会让下一次写入被误判为冲突；
    反过来，你在本地改过文件后服务器再去改它的修改时间，会被拒绝（`ESTALE`），和写入一致。
  - 符号链接按链接本身显示（`ls -l`、`readlink` 正常），目标在属性里，不增加请求次数。
  - 不能对符号链接本身 chmod 或改时间（`touch -h`、`chmod -h`）。
- **暂不支持**：硬链接、扩展属性、`RENAME_EXCHANGE`。
- **协议版本号**（`rfs_proto::PROTO_VERSION`）变化时，服务器端和本地端必须一起升级（旧版本连上来会收到版本不匹配的提示）。
- `statfs` 返回的是假容量。

## 还没做的事

- 服务器对本地端的身份认证（共享密钥或双向 TLS），并把“名字”和身份绑定起来（现在名字只是目录名）。服务器身份已经可以用 `--pin` 固定。
- 命令执行的伪终端（交互程序、REPL）。
- Windows 服务端的多用户（需要每个用户一个盘符或挂载到目录）。
- 本地文件变化主动推送缓存失效。
- 写入合并与可选的异步回写。
- 在真实的 macOS / Windows 上验证服务端（rfs-mounter 的 macOS、Windows 版本已写好，但都没在真机上跑过；本地端 provider 三个平台都能编译运行）。
- 把导出目录的真实容量传给 `statfs`。
- 用 `openat` 彻底消除符号链接竞态。

## 打包与流水线

`scripts/build.sh` 是唯一的打包脚本：在哪个系统上运行，就编译该系统能产出的平台。**每个平台的包里都有三个程序**：`rfs-provider`、`rfs-mounter`、`rfs-run`（Windows 是 `.exe`）：

| 包 | 在哪里编 | 条件 |
| --- | --- | --- |
| `linux-x86_64-musl` | 任何装了 Docker 的系统 | 静态链接，Alpine 和普通 Linux 都能用 |
| `macos-arm64` / `macos-x86_64` | macOS | 编 `rfs-mounter` 需要 macFUSE 或 FUSE-T 的开发文件 + pkg-config；缺少时直接报错并告诉你怎么装（`RFS_ALLOW_MISSING_MOUNTER=1` 可以先跳过，但这个包就不完整了） |
| `windows-x86_64` | Windows（Git Bash） | MSVC 生成工具 + LLVM；运行 `rfs-mounter.exe` 的机器要装 WinFsp |

你的电脑上用的是 `rfs-provider`，服务器上用的是 `rfs-mounter` 和 `rfs-run`，所以“你的电脑”和“服务器”可以是任意组合（比如 Mac 上的 provider 连 Linux 服务器）。

`azure-pipelines.yml` 是对应的 Azure Pipelines 流水线：

1. **检查**（Linux）：`cargo test -p rfs-proto -p rfs-provider -p rfs-mounter -p rfs-run`，并编译 rfs-mounter / rfs-provider / rfs-run。
   同一步里还会运行 `bash scripts/test-hook.sh`（只需要 cc 和 bash，测 LD_PRELOAD 钩子和 shell 集成）。
2. **打包**：Linux、macOS、Windows 各开一个 agent，都执行 `bash scripts/build.sh`，产物作为流水线 artifact。macOS 的打包步骤设置了 `RFS_INSTALL_DEPS=1`：`build.sh` 找不到 FUSE 时会用 brew 安装 pkgconf、macFUSE / FUSE-T，并自动生成 pkg-config 要找的 `osxfuse.pc`；仍然失败时产物里的 `rfs-mounter-build.log` 有完整输出和诊断。
   Windows 默认要求 rfs-mounter.exe 必须编过（`RFS_REQUIRE_WINDOWS_MOUNTER=1`），完整编译输出 `rfs-mounter-build.log` 始终随产物上传。
3. **发布**：推送 `v*` tag 时，汇总各平台产物、压缩并生成 `SHA256SUMS`。

流水线要求仓库根目录有 workspace 的 `Cargo.toml`，并建议提交 `Cargo.lock`。Windows 构建细节见 `BUILD-WINDOWS.md`。

## 测试脚本

`scripts/` 下的 `verify-conflicts.sh`、`net-perf.sh`、`bench-cold-read.sh`、`diag-write-latency.sh` 都在装有 cargo 并能使用 FUSE 的 Linux 里运行
（它们以 `mounter ... /mnt` + `provider ... --name rfs` 启动，所以挂载点仍是 `/mnt/rfs`）。
新增的 `verify-multiuser.sh` 验证多用户隔离、同名顶替、白名单和名字校验。
`test-hook.sh` 测试 LD_PRELOAD 钩子和 shell 集成（命令历史、command_not_found，只要 cc 和 bash，不需要 Rust 和 FUSE，35 项检查）。
`verify-exec.sh` 验证在本地执行命令（含“任何命令”：项目脚本、只装在本地的命令、新装工具自动发现、shell 留在服务器、`--exec-deny`）：`--pin` 强制、命令确实在本地跑、退出码和 stdin/stdout/stderr、路径改写、不在白名单或挂载目录之外时退回服务器、符号链接代理、Ctrl-C 终止、指纹不对连不上、本地端离开后报错、命令历史（`history`、`again`、provider 的 `history` / `rerun`）。
