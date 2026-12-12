# rfs：反向文件挂载

让服务器上的程序（比如 Claude Code）像访问本地磁盘一样读写**你电脑上**的项目文件，但文件不放在服务器上；你不用的时候一条命令（或 Ctrl-C）断开，服务器立刻拿不到任何东西。

```
你的电脑                              Linux 服务器
rfs-provider  ── iroh：打洞直连，不通走中继 ──▶  rfs-mounter ──FUSE──▶ 和你电脑上相同的路径
                                                                       （做不到时 ~/rfs/<你的名字>）
(真正读写磁盘)                                   (发请求)               (Claude Code 在这里工作)
```

**全部命令、参数、日志和环境变量的速查见 [docs/USAGE.md](docs/USAGE.md)。**

**默认挂在和你电脑上相同的路径**：你电脑上的 `/Users/coffee/proj`，在服务器上也是 `/Users/coffee/proj`，路径不用换算；做不到时自动退回 `~/rfs/<名字>`（见“挂载位置”）。

一台服务器可以同时服务多个用户：每个本地端用 `--name` 指定自己的名字，互不影响（见下面的“多用户”一节）。

连接方向：本地端连服务器，连上之后角色对调：服务器端发请求，本地端应答。
默认用内置的 [iroh](https://iroh.computer)：**两端都不需要公网 IP、不需要开放端口**，能打洞就直连，打不通自动走中继（可以自建）。
原来的直连方式（QUIC，需要服务器有本地电脑能访问的 UDP 端口）仍然保留，用 `rfs-mounter -q` 启用。
服务器只接受**配对过的电脑**（凭 iroh 公钥 / 客户端证书识别），见“连接与配对”。

## 状态

**协议是 v9，与旧版本不兼容：两端要一起升级。** 旧版本连上来会收到“请把两端升级到同一版本”的提示。

在 Linux（x86_64）上编译并真实运行过：`cargo test` 全部单元测试，`scripts/test-hook.sh`、`scripts/verify-*.sh`（iroh 和直连两种方式各跑一遍），
以及用编译出来的程序做的端到端测试（两种连接方式、本机自建中继、只走中继、断线重连、四个安全修复、`rfs-run` 在本地执行命令）。
结果和没能跑的部分见 [docs/TEST-REPORT.md](docs/TEST-REPORT.md)。

**没有验证过的部分：** macOS 和 Windows 上的一切（rfs-mounter 的 macOS / Windows 版本、C 钩子的 macOS 分支和“接力”、Windows 的多用户和权限、命名管道和 PowerShell 集成）；musl。
Windows 请按 `BUILD-WINDOWS.md` 末尾的清单，macOS 请按 `BUILD-MACOS.md` 的清单。

## 三个平台，两个程序

每个平台的发布包里都有同样的两个程序：`rfs-provider`（运行在**你的电脑**上）、`rfs-mounter`（运行在**服务器**上）。
**服务器上只需要 `rfs-mounter` 这一个程序**：让命令在你的电脑上执行的命令入口 `rfs-run` 已经合并进去了（以前是单独的程序），
`rfs-mounter` 按被调用时的名字切换身份——叫 `rfs-mounter` 时是服务器，叫 `rfs-run` 时是命令入口，叫 `cargo`、`npm` 这些名字（代理）时就是那条命令。
自动设置会把它以 `rfs-run` 的名字放进代理目录，所以之后照样敲 `rfs-run doctor`、`rfs-run history`；还没设置时用 `rfs-mounter run doctor`（参数完全一样）。
三个平台的功能尽量一致；操作系统本身限制了的地方，下表如实列出：

| | Linux | macOS | Windows |
| --- | --- | --- | --- |
| `rfs-provider`（你的电脑） | ✓ | ✓ | ✓ |
| `rfs-mounter`（服务器） | FUSE（`fuse3`） | macFUSE 或 FUSE-T（**未验证**） | WinFsp |
| 命令入口 `rfs-run`（合并在 `rfs-mounter` 里） | ✓ | ✓ | ✓ |
| 多个用户同时用 | ✓ | ✓ | ✓ 一个卷，每人一个目录（`R:\alice`），按账号分权限 |
| 默认挂在和本地相同的路径（`--mount-at`） | ✓ | ✓（**未验证**） | ✗ 总是 `R:\<名字>`（`--mount-at same` 会被拒绝） |
| 在本地执行任何命令（按名字敲的） | LD_PRELOAD 钩子，**不用任何代理** | 自动生成的代理 + `command_not_found`；钩子可选 | 自动生成的代理 |
| 在本地执行挂载目录里的程序（`./gradlew`、`target/debug/app`） | ✓ 钩子 | ✓ 钩子（装了 Homebrew 的 zsh 或 bash 时，见“macOS 服务端”） | PowerShell 里 ✓（profile 里的命令查找回调）；cmd、Git Bash、Claude Code 的 PowerShell 工具里要写 `rfs-run .\app.exe` |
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
cargo test -p rfs-proto -p rfs-provider -p rfs-mounter
```

服务器上的依赖：Linux 需要 fuse3（提供 fusermount3），例如 `sudo apt install fuse3`；macOS 需要 macFUSE 或 FUSE-T；Windows 需要 WinFsp。
`scripts/build.sh` 在各系统上打出包含两个程序的发布包（见“打包与流水线”）。

## 运行

**服务器**（先启动）。什么参数都不用给：挂载根目录是 `~/rfs`（Windows 是盘符 `R:`），不存在会自动创建：

```
rfs-mounter
```

它启动后会打印一行命令（里面是**连接码**，带着一个 10 分钟内有效的一次性配对口令）：

```
rfs-provider rfs1q3x…（一串字母数字）
```

**你的电脑**：进入要共享的项目目录，把那一行粘贴运行就行（项目目录省略 = 当前目录，名字省略 = 你的系统用户名）：

```
cd 我的项目
rfs-provider rfs1q3x…
```

就这两步。**以后在这个目录里直接运行 `rfs-provider`**：它记得连接码（不含口令）和选项（存在 `~/.rfs/provider/`，`rfs-provider --forget` 忘掉，`--no-save` 不记），
服务器也记得这台电脑，不用再配对。

## 连接与配对

**两种连接方式**

| | 默认：iroh | 直连：`rfs-mounter -q`（`--quic`） |
| --- | --- | --- |
| 服务器要公网 IP / 开端口吗 | 不用 | 要：本地电脑能访问服务器的 UDP 端口（默认 7000） |
| 你的电脑要吗 | 不用 | 不用 |
| 怎么连 | 先打洞直连；打不通（对称 NAT、UDP 被封）走中继，之后继续尝试升级成直连 | 直接连服务器的地址 |
| 服务器打印的 | `rfs-provider rfs1…`（连接码） | `rfs-provider rfs://主机:7000#指纹.口令`（连接地址） |
| 怎么确认服务器是真的 | 连接码里有服务器的公钥 | 连接地址里有服务器证书的指纹 |

iroh 的中继只转发加密过的数据，看不到内容。中继用 `--relay` 选：
- `--relay default`（默认）：n0 公司的公共中继，零配置；服务器的地址变了（换网络）时也能通过它的地址发现服务找到。
- `--relay https://relay.example.com`：自建的 [iroh-relay](https://github.com/n0-computer/iroh/tree/main/iroh-relay)（`cargo install iroh-relay`），地址写进连接码，本地端自动用它；这时不使用任何第三方服务。
- `--relay none`：不用中继，只能直连（同一内网、Tailscale，或服务器有公网 IP）。

服务器的公网地址或域名可以用 `--public-host`（或 `RFS_PUBLIC_HOST`）告诉它：直连方式写进连接地址；iroh 方式作为额外的直连地址写进连接码。
UDP 端口默认 7000（两种方式都是），`--port` 可改。

**配对**：服务器只接受配对过的电脑。电脑的身份是它自己生成的私钥（iroh 方式在 `~/.rfs/endpoint.key`，直连方式在 `~/.rfs/client-cert.der`、`client-key.der`），
第一次用连接码里的一次性口令配对，服务器把这台电脑的公钥和名字记在 `~/.rfs-mounter/authorized`（`RFS_IDENTITY_DIR` 可改）。

```
rfs-mounter pair                       # 再配对一台电脑：打印一个新的连接码（服务器要在运行）
rfs-mounter pair --name bob --owner bob --ttl 30
                                       # 只能用名字 bob；挂载点归服务器上的用户 bob；30 分钟内有效
rfs-mounter paired                     # 列出配对过的电脑
rfs-mounter unpair bob                 # 取消用过 bob 这个名字的电脑的配对
```

- 口令只能用一次，过期作废；口令文件只存口令的哈希。没配对的电脑连上来会被拒绝，并被告知去服务器上运行 `rfs-mounter pair`。
- 配对过的电脑共享第二个目录（换一个名字）不用再配对；但不能用**另一台电脑**的名字（会被拒绝，而不是把对方挤掉）。同一台电脑重复启动，新的连接顶掉旧的。
- 原来的直连写法仍然可用：`rfs-mounter -q 0.0.0.0:7000 ~/rfs`、`rfs-provider 主机:7000 /项目目录 --name alice --pin 指纹`（后者只能用于已经配对过的电脑，因为它不带口令）。
- 连不上时：iroh 方式先看服务器日志里有没有“已连上中继”；直连方式最常见的原因是服务器的防火墙或云服务商的安全组没有放行 **UDP** 7000（不是 TCP）。
  连上后两端的日志都会打印实际走的路径（直连还是中继）。

连上之后，服务器上和你电脑**相同的路径**就是你电脑上那个目录（本地端和服务器的日志都会说挂在了哪里）。下面的例子按退回的位置 `~/rfs/alice` 写，
同路径时把它换成你的项目路径就行。试试：

```
ls ~/rfs/alice
cat ~/rfs/alice/某个文件
echo hi > ~/rfs/alice/new.txt        # 你电脑上应该立刻出现 new.txt
```

注意：挂载点是在你的本地端**第一次连上来时才创建并挂载**的，所以要先启动本地端，再在服务器上进入这个目录工作。

不用时：在你电脑上按 Ctrl-C。服务器端会立即清空**你这个名字**的缓存，之后对 `~/rfs/alice` 的访问全部失败（ENOTCONN），直到你再次连上；别人的目录不受影响。
在服务器上按 Ctrl-C 则会锁住所有人、清缓存，并逐个卸载（卸载后会删掉自己创建的空目录）。
如果服务器端进程被 `kill -9`，挂载点会卡住，用 `fusermount3 -u ~/rfs/alice`（macOS 是 `umount -f`）逐个手动卸载；残留时再次启动会报 `Transport endpoint is not connected`，处理方式相同。

## 挂载位置：默认和你电脑上的路径相同

项目在你电脑上是 `/Users/coffee/proj`，服务器上默认也挂在 `/Users/coffee/proj`。这样编译器、测试、日志、Claude Code 记下的路径在两边完全一样，
不用换算，命令转发到你电脑上执行时也不用改参数里的路径。

做不到时自动退回 `<挂载根目录>/<名字>`（默认 `~/rfs/<名字>`），服务器日志写明原因，本地端也会打印一行“服务器：已挂载在……（没有用和你电脑相同的路径：原因）”。会退回的情况：

- 你的电脑是 Windows（`C:\work\proj` 在 Linux 服务器上没有对应路径），或服务器是 Windows（总是 `R:\<名字>`）。
- rfs-provider 和 rfs-mounter 在同一台机器上：同一路径就是源目录本身（服务器按设备号和 inode 认出来，空目录也不会挂上去）。想在一台机器上也用同路径，要把 rfs-mounter 放进单独的 mount 命名空间或容器（`scripts/verify-samepath.sh` 就是这么测的）。
- 路径已经被别的名字占用、和挂载根目录或别人的挂载点重叠、已经是一个挂载点，或者那里有个**不是空的**目录或文件。
- 建不了目录：服务器上没有 `/Users/coffee` 而 rfs-mounter 又不能创建，或者要建的位置不归这个名字的主人。
- 路径里有以 `.` 开头的部分（`.ssh`、`.config` 这类），或者经过一个不属于 root 的符号链接。

用参数选择（两端都有，也可以用环境变量 `RFS_MOUNT_AT`）：

| 值 | 效果 |
| --- | --- |
| `auto`（默认） | 先试同路径，不行就退回 `<挂载根目录>/<名字>` |
| `same` | 只用同路径，做不到就拒绝连接并说明原因（本地端退出） |
| `name` | 总是 `<挂载根目录>/<名字>`，和以前一样 |

```
rfs-provider rfs1… --mount-at name      # 这台电脑总用 ~/rfs/<名字>（会被记住）
rfs-mounter --mount-at name              # 服务器上所有人都用 ~/rfs/<名字>
```

两端意见不同时：任一端是 `name` 就用 `name`；否则任一端是 `same` 就用 `same`。

安全上的限制（同路径的目录是本地端说了算，所以服务器只在“本来就是这个人的地方”建目录）：

- 新建目录只能在名字主人自己的目录里，或者在 `/Users`、`/home` 这两个根下（`RFS_SAME_PATH_ROOTS=/a:/b` 可改）。
  rfs-mounter 不以 root 运行、又想在 `/Users` 下用同路径时，可以请管理员先建一次：`sudo mkdir -p /Users/coffee && sudo chown coffee /Users/coffee`。
- 已经存在的目标必须是空目录、归主人（或 root）所有、不是挂载点；退出时只删除自己建的、仍然是空的目录。
- 同一个名字重连会复用原来的挂载点；本地项目路径换了也照旧挂在原来的位置（日志会提醒），重启 rfs-mounter 后才换。

命令转发在两种位置下都能用：rfs-mounter 把当前所有挂载点写进 `/tmp/rfs-exec-<uid>.sock.mounts`（跟着 `RFS_EXEC_SOCK` 走），钩子和 shell 集成据此判断“当前目录在不在挂载里”；
退回 `~/rfs/<名字>` 时照旧把参数和输出里的路径在两边之间替换。

## macOS 服务端

`rfs-mounter` 也可以跑在 Mac 上（比如一台放在办公室的 Mac mini），用 macFUSE 或 FUSE-T 挂载。**这条路径我没有在真实的 macOS 上编译或运行过。**

- 安装：[macFUSE](https://macfuse.github.io)（需要在“系统设置”里批准内核扩展）或 FUSE-T（`brew install --cask fuse-t`，不需要内核扩展）；编译还需要 `brew install pkgconf`。`scripts/build.sh` 默认优先 FUSE-T，可用 `RFS_MACOS_FUSE=fuse-t|macfuse` 显式指定；它会生成 FUSE-T 所需的 pkg-config 兼容层，并清理可能复用错后端的 `fuser` 缓存（详见 `BUILD-MACOS.md`）。
- 挂载选项和 Linux 不同：卷名显示为 `rfs-<名字>`；加了 `noappledouble`、`noapplexattr`，免得生成 `._` 文件污染你的项目目录；
  `allow_other` 默认不开（macFUSE 需要先在系统里放开），所以只有运行 `rfs-mounter` 的这个用户能访问挂载点；需要别的用户时设置 `RFS_ALLOW_OTHER=1`。
- **命令转发（钩子“接力”）**：macOS 的 SIP 会让系统自带的程序（`/bin/zsh`、`/bin/bash`、`/bin/sh`、`/usr/bin/env`）丢掉 `DYLD_INSERT_LIBRARIES`，
  钩子一碰到它们就断了。所以只要装了 Homebrew（或 MacPorts）的 zsh / bash（`brew install zsh bash`），`setup` 就默认打开钩子，并让钩子“接力”：
  - 钩子要启动 `/bin/sh`、`/bin/bash`、`/bin/zsh` 时，改为启动 Homebrew 的同名 shell（`/bin/sh` 用 bash）；要启动 `/usr/bin/env` 时改为 rfs 自带的 `rfs-env`（和 env 用法一样）。
    `#!/bin/sh`、`#!/usr/bin/env bash` 开头的脚本也照此处理。这样钩子一路传下去，挂载目录里的 `./gradlew`、`target/debug/app` 不论隔了几层 shell 都能拦截。
  - 终端、Claude Code 启动的第一层 shell 是系统的 `/bin/zsh`（它不带钩子）：`~/.rfs/init.zsh` / `init.bash` 发现钩子没加载时，换成 Homebrew 的同一个 shell 重新执行一次
    （交互式 shell 总是换；`zsh -c` / `bash -c` 只在当前目录在挂载目录里时才换），之后就和 Linux 一样了。
  - 管不到的：带“强化运行时”签名、又不允许注入的程序（多数是苹果和部分商业软件自己的程序）启动的子进程。`rfs-run doctor` 会告诉你当前 shell 的钩子是否生效。
  - 没装 Homebrew 的 shell 时，`setup` 不打开钩子，退回以前的做法（下面的代理），并提示可以 `brew install zsh bash`。`--no-hook` 可以强制关掉。
  另外 `rfs-mounter` 照旧按你电脑上的命令清单自动生成同名符号链接（放在 `~/.rfs/bin`，自动设置时会把它加进 PATH），再加上 zsh 的 `command_not_found_handler`。
  你电脑上卸载了的命令，代理也会被删掉（只删它自己生成的，记在 `~/.rfs/bin/.rfs-auto-shims`；你用 `rfs-run setup --add` 建的、目录里别的文件不动）。
  位于系统目录（`/bin`、`/usr/bin`、`/sbin`、`/usr/sbin`）里的命令默认不生成代理，免得盖掉系统命令；想让其中某些也走本地：`RFS_SHIM_FORCE=git,python3`；`RFS_NO_PROXIES=1` 完全关掉。
  `setup` 会尽量把钩子编成 arm64 + x86_64 通用库（架构对不上的进程会被 dyld 直接终止），并先在一个临时目录里自测一次接力，失败就不打开。
- 命令历史接进 zsh（`~/.rfs/init.zsh`）。

## 多用户

服务端（Linux、macOS、Windows）支持多个用户同时使用，每个用户的“配置路径”由客户端指定：

```
# 服务器
rfs-mounter /srv/rfs
rfs-mounter pair --name alice --owner alice     # 给 Alice 的连接码
rfs-mounter pair --name bob --owner bob         # 给 Bob 的连接码

# Alice 的电脑                                  # Bob 的电脑
cd ~/work/app && rfs-provider rfs1…（Alice 的）  cd ~/code/site && rfs-provider rfs1…（Bob 的）
```

按默认的同路径，两个人分别挂在 `/home/alice/work/app` 和 `/home/bob/code/site`（服务器上要有这两个用户的家目录，见“挂载位置”）；
用 `--mount-at name` 或同路径做不到时是 `/srv/rfs/alice` 和 `/srv/rfs/bob`。各自独立：连接、块缓存、写序号、锁定状态都是分开的，
一个人断开、Ctrl-C 或网络抖动不会影响另一个人。同一个名字重连会复用原来的挂载点，正在里面工作的程序不会被打断。

名字规则（两端都会检查）：1–64 个字符，只能含字母、数字、`-`、`_`、`.`，且以字母或数字开头。
刻意限制为**单层名字**：退回时它会被直接当作 `<mount-root>/<名字>` 的目录名，这样不可能出现 `..` 之类的路径穿越，也不会出现“一个挂载点嵌套在另一个里面”的情况。

服务端的环境变量：

| 变量 | 默认 | 作用 |
| --- | --- | --- |
| `RFS_ALLOW` | 不限制 | 名字白名单，逗号分隔，例如 `alice,bob`。名单外的名字会被拒绝，且不会创建挂载点 |
| `RFS_MAX_MOUNTS` | 16 | 名字数量上限，防止被灌满挂载点 |
| `RFS_CACHE_MB` | 256 | **每个名字**的块缓存上限。总占用 = 上限 × 同时使用的名字数，内存小的机器请调小 |
| `RFS_ATTR_TTL` | 60 | 本地端推送开着时，属性和目录列表可信任的秒数 |
| `RFS_QUIC_IW` | 1048576 | QUIC 初始拥塞窗口（字节），两端都读。调大让高延迟下每次写入少等一个往返；`0` 用库的默认值（约 12 KB） |
| `RFS_QUIC_REORDER_T` | 1.5 | QUIC 判丢包的时间阈值（往返时间的倍数），两端都读。网络会让包乱序时，默认值（QUIC 标准的 1.125 和 3 个包）会把乱序当丢包，写入慢十几倍 |

被服务器拒绝时（没有配对、名字不在白名单、数量超限、名字被另一台电脑占用、协议版本不一致、被同一台电脑的新连接顶掉），本地端会打印原因并**退出**，不会无限重连。

Windows 服务端也支持多用户：只有一个 WinFsp 卷（盘符 `R:` 或一个目录，见“Windows 服务器”），每个名字是卷上的一个目录 `R:\<名字>`，和 Linux 的 `~/rfs/<名字>` 一样。

**多用户须知：**

- 名字和电脑绑定：配对时服务器记下“哪台电脑（公钥）用哪个名字”，别的电脑用不了这个名字。
- **挂载点只有它的主人（和 root）能访问**：服务器上的其他账号访问会得到“权限不够”。主人是配对时 `--owner` 指定的用户；
  没指定就用服务器的默认主人（`rfs-mounter --owner` / `RFS_OWNER`；都没给时，以 root 运行是挂载根目录的主人，否则是运行 rfs-mounter 的用户）。
  文件在服务器上都显示为主人所有。挂载仍然带 `AllowOther`（否则 root 运行时别的账号连主人自己都进不去），访问控制由 rfs 自己做。

## 在本地执行命令（rfs-run）

（这一节是整个项目的核心用途；只想共享文件的话，前面的内容已经够了。）

目标：文件和环境都在你的电脑上，服务器上在挂载目录里敲的**任何命令**——`cargo build`、`./gradlew test`、`zig build`、`python manage.py test`、`git status`、项目里的 `./build.sh`、刚在本地编出来的 `target/debug/app`——
**命令本身也在你的电脑上跑**，输出和退出码原样回到服务器。Claude Code 在服务器上照常工作，不需要改任何习惯，也不需要事先告诉系统“有哪些命令”（开发环境是多变的）。

### 原理：拦截“启动程序”，而不是维护一份命令清单

**能不用代理的地方，就不用代理。** 代理（在 PATH 里放一个同名的假命令）只能覆盖“按名字敲的命令”，而且每个命令都要有一份。所以每个平台用的是**该系统允许的最直接的办法**：

- **Linux：LD_PRELOAD 钩子，零代理。**（`rfs-mounter/hook/rfs_hook.c`，`rfs-run setup` 用服务器上的 cc 编译）：钩住 `execve`、`execvp`、`posix_spawn` 这一族。
  只要一个进程的**当前目录在挂载目录里**，它启动的任何程序——不论是按名字、绝对路径还是 `./x` 相对路径——都先交给 `rfs-run` 判断。覆盖 shell、Node、Python、Rust 等一切会启动子进程的程序。
  再加上 **command_not_found 处理**（bash 的 `command_not_found_handle`、zsh 的 `command_not_found_handler`）：服务器上根本没装、只有你的电脑上才有的命令（`zig`、`bazel`、公司内部工具）找不到时，转给 `rfs-run`。
- **macOS：同一个钩子（DYLD_INSERT_LIBRARIES），加上“接力”。** 系统自带的 shell 受 SIP 保护会丢掉钩子，所以钩子把它们换成 Homebrew 的同名 shell 再启动（见“macOS 服务端”）。
  没装 Homebrew 的 shell 时退回 `command_not_found` 加**自动生成**的代理。
- **Windows：** 没有和 LD_PRELOAD 等价、又不需要往别的进程里注入代码的办法。按名字敲的命令用**自动生成**的代理；PowerShell 里按路径启动的程序用 PowerShell 自带的命令查找回调转发（见“Windows 服务器”）。
  没有用“往进程里注入 DLL 钩住 CreateProcess”的办法：这正是杀毒软件和 EDR 重点拦截的行为，会和 Git Bash（MSYS）的进程模型冲突，而且一旦出错会让服务器上的所有程序都启动不了。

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

服务器：只要启动 `rfs-mounter`（只有这一个程序，命令入口 `rfs-run` 就在它里面）。
Linux 上需要有 C 编译器来编译钩子：Alpine `apk add gcc musl-dev`，Debian/Ubuntu `apt install gcc`；macOS 是 `xcode-select --install`。

```
rfs-mounter            # 它会打印连接码
```

你的电脑：把 rfs-mounter 打印的那一行粘贴过来，再加一个 `--exec`（任何命令）：

```
rfs-provider rfs1q3x… --exec
```

（直连方式也一样：`rfs-provider rfs://…#指纹.口令 --exec`，指纹在连接地址里已经有了。）

**连上之后服务器这边自动完成设置**：第一个带 `--exec` 的本地端连上来时，`rfs-mounter` 运行一次 `rfs-mounter run setup --auto`——
把自己以 `rfs-run` 的名字放进代理目录（Linux / macOS 同一个文件系统上用硬链接，不占空间；否则复制一份，Windows 是复制一份），Linux 编译并启用钩子，三个平台都会建好代理目录、写好 PATH 和 shell 集成脚本；macOS / Windows 随后按你电脑上的命令清单生成代理。
过程写在 rfs-mounter 的日志里。内容没变时（同一个版本、同样的目录）什么都不做，所以每次重启都可以放心地自动运行。
- 设置写进的是**运行 rfs-mounter 的那个用户**的配置（`~/.profile`、`~/.bashrc`、`~/.zshrc`；Windows 是 PATH 和 PowerShell profile）。
  你在服务器上用另一个用户工作的话，用那个用户手动运行一次 `rfs-mounter run setup`。
- 从旧版本升级：以前单独的 `rfs-run` 不用再放在 rfs-mounter 旁边（放着也不会再用）。新的 rfs-mounter 第一次自动设置时会把代理目录里旧的 `rfs-run` 换成自己，
  已有的代理和 shell 配置保持原样。
- 改名：`rfs-mounter` 可以改成 `rfs-mounter-x86_64` 这样以 `rfs-mounter` 开头的名字；改成别的名字，它会以为自己是那条命令的代理。
- 不想让它改配置：`RFS_AUTO_SETUP=0`，之后手动运行 `rfs-mounter run setup`。运行过 `rfs-run remove` 也会停止自动设置（手动 `rfs-mounter run setup` 恢复）。
- Windows：自动设置时 rfs-mounter.exe 是什么身份就写哪个 PATH。代理要排在 `C:\Program Files` 里的命令前面，必须写**系统 PATH**，
  所以请用管理员身份启动 rfs-mounter.exe，或者用管理员身份手动运行一次 `rfs-mounter.exe run setup`。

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
- **工作目录对应**：同路径时两边一样；退回时服务器上的 `~/rfs/alice/sub` ↔ 你电脑上的 `<项目目录>/sub`。
- **路径替换**（只在退回 `~/rfs/<名字>` 时有事可做）：命令参数里的服务器路径（`~/rfs/alice/...`，含 `--manifest-path=...` 这种）会换成本地路径；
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
rfs-mounter.exe C:\rfs  # 也可以挂到一个还不存在的目录：服务器上多个 Windows 账号都要用时推荐这样
```

**多用户**：每个名字是卷上的一个目录，`X:\alice`、`X:\bob`，第一次连上来时出现，`rfs-mounter.exe` 退出时消失；卷根目录只读，只列出名字。
- 每个名字的目录只有它的**主人**、SYSTEM 和（以管理员身份运行的）Administrators 能访问。主人是配对时 `rfs-mounter.exe pair --owner alice`
  （也可以写 `DOMAIN\alice`、`alice@corp.example` 或 SID）指定的 Windows 账号；没指定时是 `--owner` / `RFS_OWNER`，再没有就是运行 `rfs-mounter.exe` 的账号。
  以 SYSTEM 等服务账号运行、又没有指定主人时不限制访问（和以前的版本一样）。
- **盘符只在当前登录会话里可见**（Windows 的规定）：别的账号登录后看不到你挂的 `X:`。多个 Windows 账号都要用时，挂到目录（`C:\rfs`），大家都能看到 `C:\rfs\<自己的名字>`。
- 名字之间不能移动文件（会提示“不在同一个设备上”，程序一般会自动改成复制）；`RFS_MAX_MOUNTS`、`RFS_ALLOW`、`RFS_CACHE_MB` 和 Linux 一样。

你的电脑上的命令一样（粘贴连接地址，加 `--exec`）。Windows 没有 LD_PRELOAD 这样的机制，所以做法不同：

- **按你电脑上的命令清单自动生成代理**：`rfs-mounter.exe` 收到你电脑的命令清单（并随着你装新工具持续更新）后，给每个命令在代理目录里生成一个 `rfs-run.exe` 的同名硬链接
  （`rfs-run.exe` 是自动设置复制进代理目录的 `rfs-mounter.exe`，按文件名切换身份；它不调用 WinFsp，旁边不需要 `winfsp-x64.dll`）
  （`zig.exe`、`bazel.exe` ……，几乎不占空间）。Windows 自带的命令（System32 里已有的）不生成，免得盖掉系统命令；shell 和上面的“只在服务器上运行”清单同样不生成。
  代理目录（默认 `%USERPROFILE%\.rfs\bin`，`RFS_SHIM_DIR` 可改）由自动设置（或手动 `rfs-mounter.exe run setup`）建好并加进 PATH。
  你电脑上卸载了的命令，代理也会被删掉；`rfs-mounter.exe` 升级后，自动设置会把代理目录里的 `rfs-run.exe` 和旧代理换成新版本（正在运行的那几个下次再换）。
- **PATH**：Windows 的 PATH 是“系统在前、用户在后”。代理要排在 `C:\Program Files\dotnet`、`nodejs` 这些系统级安装之前，就必须写进**系统 PATH**，所以 `setup` 需要管理员身份；
  不是管理员时它会退而写用户 PATH，并明确提醒你（那种情况下系统级安装的命令仍会排在前面，代理不生效）。新开的终端、重新连接的 VS Code 才会看到新的 PATH。
- **路径替换**：服务器路径是 `X:\<名字>\...`。参数里的 `X:\alice\src\a.rs`、`x:/alice/src/a.rs`（不区分大小写）会换成本地路径；输出里的本地路径会换成 `X:\alice\...`（反斜杠），所以报错点得开。
- **本机通道**：命名管道 `\\.\pipe\rfs-exec-<用户名>`，只接受本机连接，默认权限下只有同一用户、管理员和 SYSTEM 能写入。
- **退回服务器**：不在挂载盘里、本地没有这个命令等情况，`rfs-run.exe` 会找到 PATH 里真正的命令（跳过代理目录）启动它，等它结束并带回退出码。
- **挂载盘里按路径启动的程序**（`.\app.exe`、`.\build.bat`、`X:\alice\tools\x.exe`）：
  - **PowerShell 里**：自动设置往 PowerShell 的 profile 里写了一个“命令查找之后”的回调（`$ExecutionContext.InvokeCommand.PostCommandLookupAction`，PowerShell 自带的功能）。
    PowerShell 找到的程序在挂载盘里时，改成 `rfs-run.exe -- <完整路径> 参数...`，在你的电脑上运行对应的那个文件；不在挂载盘里的、按名字找到的命令不受影响。`$env:RFS_HOOK_DISABLE='1'` 暂时关掉。
  - **cmd.exe、Git Bash，以及不加载 profile 的 PowerShell**（包括 Claude Code 的 PowerShell 工具：它启动 PowerShell 时不加载 profile）：拦截不到，仍在服务器上运行。
    需要时显式写 `rfs-run .\app.exe`：它会把程序的绝对路径交给 rfs-mounter，在你的电脑上运行对应的那个文件。按名字敲的命令（`cargo`、`npm`）在哪里都能覆盖。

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
  这一点不会因为确认了服务器身份而改变：它只保证连上的是你的服务器，不保证服务器上跑的东西可信。
  已有的防护（都在你的电脑上、由 rfs-provider 自己检查，不信任服务器）：
  默认关闭；必须用 `--exec-allow` 明确开启；必须能确认服务器身份（iroh 连接码，或直连方式的指纹），否则拒绝启动；`--exec-deny` 优先于一切；
  明确清单模式下只能按命令名启动（不接受 `./x`、`/bin/x`），`*` 模式下带路径的程序必须在共享目录之内；工作目录必须在共享目录内；环境变量只放行固定清单；并发数有上限（`--exec-max`，默认 4）；
  服务器那条流一断，命令连同子进程立刻被终止。
- **服务器身份**：`rfs-mounter` 第一次启动会生成身份，保存在 `~/.rfs-mounter/`（`RFS_IDENTITY_DIR` 可改），之后每次启动沿用：
  iroh 方式是 `endpoint.key`（公钥就在连接码里），直连方式是 `cert.der`、`key.der`（指纹在连接地址里）。本地端只连持有对应私钥的服务器，中间人冒充不了。
  想换：删掉对应文件重启，再重新配对。
- **服务器只接受配对过的电脑**：见“连接与配对”。一次性口令只在连接码里出现一次，用过或过期就作废；之后凭电脑自己的私钥识别。
  `RFS_ALLOW` 仍然可以进一步限制允许的名字。
- **命令执行**：iroh 方式下连接码本身就能确认服务器身份；直连方式开启 `--exec` 时必须有服务器证书的指纹（连接地址里自带），否则拒绝启动。
- 本地端只导出你指定的目录。含 `..` 的路径、以及解析后跑到导出目录之外的符号链接，一律拒绝；指向目录之外的符号链接在目录列表里直接隐藏。
- **服务器创建符号链接有额外限制**（防止它在你的电脑上布下会把你带出导出目录的链接）：目标必须是相对路径；只允许开头的 `..`（`../x` 可以，`a/../x` 不行）；按字面解析后不能离开导出目录。所以绝对路径的链接会被拒绝——例如 Python venv 里的 `python3 -> /usr/bin/python3`，venv 在挂载目录里创建会失败；`node_modules/.bin`、git 里常见的相对链接都没问题。
- **chmod 只取低 9 位**：setuid、setgid、sticky 一律丢弃，服务器上的程序不能借此在你的电脑上造出可提权的文件。不能改导出根目录自身的权限。chown 被忽略（所有文件在服务器上都显示为挂载点的主人所有）。
- **重命名不会让符号链接越界**：如果一个相对链接（或目录里的链接）挪到新位置后会指到导出目录之外，这次重命名被拒绝（应用程序看到“权限不够”）。
- 已知限制：检查路径和实际打开文件之间有一个极小的时间窗口（符号链接竞态）。要彻底解决需要改用 `openat` 一类的接口，目前没做。
- 缓存只在服务器内存里，不写服务器磁盘。
- **Claude 读过的文件内容，会作为对话上下文发送给模型服务。** 挂载方案管不到这一层，这是使用 AI 编程工具本身的性质。

## 行为与取舍（和之前设计文档的差别）

- **写入是直写（write-through）**：每次写入都等本地端确认后才返回。好处是服务器崩溃不会丢你已经“写成功”的数据；代价是每次写多一次往返。
  之前文档里的“先写内存、异步回写”暂时不做，等稳定后再作为可选项加回来。
- **没有内存日志了**：断线时，正在进行的请求会用同一个序号反复重发（最长 60 秒），直到成功或超时报错。
  本地端对已处理过的序号只确认、不重复执行，所以重发不会写两遍。
- **`applied_seq` 已落盘**：本地端把已处理的最大序号存在导出目录之外（默认 `~/.rfs`），重启后恢复。
- **冲突检测**：服务器端写入和截断时带上它认为的文件版本（修改时间）。如果你在本地改过这个文件，写入或截断会被拒绝（应用程序看到 `ESTALE`），
  本地文件保持原样，被拒绝的写入内容放在**原文件旁边**的 `文件名.rfs-conflict-时间`（UTC，你在本地、服务器上都能直接看到；
  服务器日志里也写明了路径），`~/.rfs/conflicts/` 里另留一份。所以服务器上 `> 文件` 这种“先截断再写”不会清掉你在本地刚做的修改。
- **读取按 128 KiB 分块缓存**，缺的块按 1 MiB 分段同时取（多条 QUIC 流并行），顺序读时在后台预读最多 8 MiB；缓存上限 256 MiB（LRU）。
  网络很差（读一段要好几秒）时自动少预读，免得几段抢带宽、每段都慢到超时。
- **本地端主动推送改动**（协议 v8，默认开启，不用设置）：连上后先把整棵目录树的名字和属性发给服务器，之后本地有改动就推送
  （Linux 用 inotify，macOS 用 FSEvents，Windows 用 ReadDirectoryChangesW）。所以 `git status`、`find` 这类扫描大多不用走网络，
  属性和目录列表可以信任 60 秒（`RFS_ATTR_TTL` 可调）。内容仍然按需读取，服务器上不存磁盘副本。
  推送没开（`--no-watch`）、目录太大（超过 30 万项）或系统监视数用完时，自动退回“属性只信任 1 秒”，日志里会说明。
- **忽略规则**：`.git/objects`、`node_modules`、`target`、`.venv`、`__pycache__`、`.gradle`、`.next`、`.cache` 默认不推送改动、不预读
  （照样能读写，只是每次都确认）。`--ignore a,b` 追加，`--ignore none` 去掉默认规则；`--exclude a,b` 则让这些路径在服务器上完全看不到。
- **同时缺的多个属性合成一个请求**（`StatMany`），列目录时一次带回所有子项的属性。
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

- 命令执行的伪终端（交互程序、REPL）。
- 本地文件变化主动推送缓存失效。
- 写入合并与可选的异步回写。
- 在真实的 macOS / Windows 上验证服务端（rfs-mounter 的 macOS、Windows 版本已写好，但都没在真机上跑过；本地端 provider 三个平台都能编译运行）。
- 把导出目录的真实容量传给 `statfs`。
- 用 `openat` 彻底消除符号链接竞态。

## 打包与流水线

`scripts/build.sh` 是唯一的打包脚本：在哪个系统上运行，就编译该系统能产出的平台。**每个平台的包里都有两个程序**：`rfs-provider`、`rfs-mounter`（Windows 是 `.exe`；命令入口 `rfs-run` 已经合并在 `rfs-mounter` 里）：

| 包 | 在哪里编 | 条件 |
| --- | --- | --- |
| `linux-x86_64-musl` | 任何装了 Docker 的系统 | 静态链接，Alpine 和普通 Linux 都能用 |
| `macos-arm64` / `macos-x86_64` | macOS | 编 `rfs-mounter` 需要 macFUSE 或 FUSE-T 的开发文件 + pkg-config；缺少时直接报错并告诉你怎么装（`RFS_ALLOW_MISSING_MOUNTER=1` 可以先跳过，但这个包就不完整了） |
| `windows-x86_64` | Windows（Git Bash） | MSVC 生成工具 + LLVM；运行 `rfs-mounter.exe` 的机器要装 WinFsp |

你的电脑上用的是 `rfs-provider`，服务器上用的是 `rfs-mounter`，所以“你的电脑”和“服务器”可以是任意组合（比如 Mac 上的 provider 连 Linux 服务器）。

`azure-pipelines.yml` 是对应的 Azure Pipelines 流水线：

1. **检查**（Linux）：`cargo test -p rfs-proto -p rfs-provider -p rfs-mounter`，并编译 rfs-mounter / rfs-provider。
   同一步里还会运行 `bash scripts/test-hook.sh`（只需要 cc 和 bash，测 LD_PRELOAD 钩子和 shell 集成）。
2. **打包**：Linux、macOS、Windows 各开一个 agent，都执行 `bash scripts/build.sh`，产物作为流水线 artifact。macOS 的打包步骤设置了 `RFS_INSTALL_DEPS=1`：`build.sh` 找不到 FUSE 时会用 brew 安装 pkgconf、macFUSE / FUSE-T，并自动生成 pkg-config 要找的 `osxfuse.pc`；仍然失败时产物里的 `rfs-mounter-build.log` 有完整输出和诊断。
   Windows 默认要求 rfs-mounter.exe 必须编过（`RFS_REQUIRE_WINDOWS_MOUNTER=1`），完整编译输出 `rfs-mounter-build.log` 始终随产物上传。
3. **发布**：推送 `v*` tag 时，汇总各平台产物、压缩并生成 `SHA256SUMS`。

流水线要求仓库根目录有 workspace 的 `Cargo.toml`，并建议提交 `Cargo.lock`。Windows 构建细节见 `BUILD-WINDOWS.md`。

## 测试脚本

`scripts/` 下的脚本在装有 cargo、能使用 FUSE 的 Linux 里运行（以 root 运行时不需要 fusermount3）。它们共用 `scripts/lib-rfs.sh`：
用绝对路径找 `target/release/` 下的程序，用 `rfs-mounter pair` 给每个本地端拿连接码；`RFS_TEST_MODE=iroh`（默认，`--relay none`，只走本机）或 `RFS_TEST_MODE=quic`（`-q`）选连接方式。

- `verify-conflicts.sh`、`verify-meta.sh`、`net-perf.sh`、`bench-cold-read.sh`、`diag-write-latency.sh`：挂载点是 `/mnt/rfs`。
- `verify-multiuser.sh`：多用户隔离、名字归属（另一台电脑不能抢名字、同一台电脑新的顶掉旧的）、白名单、名字校验、没配对的电脑被拒绝、连接码只能用一次。
- `verify-exec.sh`（固定用直连方式，因为它检查指纹规则）：在本地执行命令，含“任何命令”、`--exec-deny`、退出码和 stdin/stdout/stderr、Ctrl-C、指纹不对连不上、命令历史。
- `verify-net.sh`：连接和这次修的安全问题，端到端：自建 iroh-relay 上只走中继（设置 `IROH_RELAY=iroh-relay 的路径`，没有就跳过这一节）、断线重连（不带参数重新运行 rfs-provider、服务器重启后自动连回）、没配对的电脑被拒绝、只有所有者能访问、截断不覆盖本地改动、改名不让符号链接逃出项目、`paired` / `unpair`、直连方式（`-q`）。
- `test-hook.sh`：LD_PRELOAD 钩子和 shell 集成（只要 cc 和 bash，不需要 Rust 和 FUSE）。
