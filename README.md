# rfs：反向文件挂载

让服务器上的程序（比如 Claude Code）像访问本地磁盘一样读写**你电脑上**的项目文件，但文件不放在服务器上；你不用的时候一条命令（或 Ctrl-C）断开，服务器立刻拿不到任何东西。

```
你的电脑                              Linux 服务器
rfs-provider  ── 主动连出 (QUIC) ──▶  rfs-mounter ──FUSE──▶ ~/rfs/<你的名字>
(真正读写磁盘)                         (监听端口，发请求)     (Claude Code 在这里工作)
```

一台服务器可以同时服务多个用户：每个本地端用 `--name` 指定自己的目录名，互不影响（见下面的“多用户”一节）。

连接方向：本地端连服务器，所以你的电脑不需要公网 IP、不需要开放端口。
连上之后角色对调：服务器端发请求，本地端应答。

## 状态

**没有经过编译验证。** 这份代码是在一个没有外网的环境里写的，只做了括号配平之类的静态检查，没有 `cargo build` 过。
第一次编译很可能要修几处小错误，请把报错贴给我。

v0.3（多用户支持、`--name` 参数、协议升到 v2）同样是在没有 Rust 工具链的环境里改的，**没有编译、没有运行过**，
只做了括号配平和 shell/YAML 语法检查。请先跑 `cargo test -p rfs-proto -p rfs-provider`，
再用 `scripts/verify-multiuser.sh` 验证服务端行为。
**v0.3 与旧版本的协议不兼容**：服务器端和本地端要一起升级。

v0.4（在本地电脑上执行服务器的命令：新增 `rfs-run`、`--exec-allow`、`--pin`，协议升到 v5；Linux 和 Windows 服务端都支持）也是在没有 Rust 工具链的环境里写的，
**没有编译、没有运行过**。请先跑 `cargo test -p rfs-proto -p rfs-provider -p rfs-mounter -p rfs-run`，
再用 `scripts/verify-exec.sh` 做端到端验证（它会逐项检查下面“在本地执行命令”一节里承诺的行为）。
Windows 服务端的命令转发没有任何自动化测试能在 Linux 上覆盖到命名管道和 PATH 设置的部分，请按 `BUILD-WINDOWS.md` 最后的检查清单在真实的 Windows 上过一遍。
**v0.4 与旧版本的协议不兼容**，三个程序要一起升级。

## 构建

要求：Rust 稳定版（最新的即可）。

```
cargo build --release
cargo test -p rfs-provider     # 本地端的单元测试：路径逃逸、符号链接逃逸、幂等、冲突、序号落盘
```

服务器上还需要安装 fuse3（提供 fusermount3），例如 `sudo apt install fuse3`，并保证当前用户可以使用 FUSE。

## 运行

服务器（先启动）。第二个参数是“挂载根目录”，不存在会自动创建，不需要为每个用户提前建目录：

```
./target/release/rfs-mounter 127.0.0.1:7000 ~/rfs
```

你的电脑。`--name` 是你的目录在服务器上的名字（必填，也可以用环境变量 `RFS_NAME`）：

```
./target/release/rfs-provider 服务器地址:7000 /要共享的/项目目录 --name alice
```

连上之后，服务器上的 `~/rfs/alice` 就是你电脑上那个目录。试试：

```
ls ~/rfs/alice
cat ~/rfs/alice/某个文件
echo hi > ~/rfs/alice/new.txt        # 你电脑上应该立刻出现 new.txt
```

注意：`~/rfs/alice` 是在你的本地端**第一次连上来时才创建并挂载**的，所以要先启动本地端，再在服务器上进入这个目录工作。

不用时：在你电脑上按 Ctrl-C。服务器端会立即清空**你这个名字**的缓存，之后对 `~/rfs/alice` 的访问全部失败（ENOTCONN），直到你再次连上；别人的目录不受影响。
在服务器上按 Ctrl-C 则会锁住所有人、清缓存，并逐个卸载（卸载后会删掉自己创建的空目录）。
如果服务器端进程被 `kill -9`，挂载点会卡住，用 `fusermount3 -u ~/rfs/alice` 逐个手动卸载；残留时再次启动会报 `Transport endpoint is not connected`，处理方式相同。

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

Windows 服务端（WinFsp 只有一个盘符）目前仍是单用户：第一个连上来的名字占用它，其他名字会被拒绝。

**多用户安全须知（请读）：**

- 名字只是目录名，**不是身份**。目前没有认证，谁都可以用任何名字连进来；同名的新连接会顶掉旧连接。
  在加上认证之前，请用 `RFS_ALLOW` 加防火墙/Tailscale/SSH 转发限制谁能连上来，并且只让互相信任的人共用一台服务器。
- 挂载使用了 `AllowOther`，服务器上**所有**系统用户都能访问 `<mount-root>` 下的所有名字目录（受文件权限位约束，但权限位来自各自的本地文件）。
  这套机制隔离的是“各个本地端的连接和缓存”，不是服务器上的系统账号。需要账号级隔离的话，请为每个用户单独运行一个 rfs-mounter（不同端口、不同挂载根目录、不同系统账号）。

## 在本地执行命令（rfs-run）

目标：文件和环境都在你的电脑上，服务器上敲 `cargo build`、`npm test`、`dotnet build` 时，**命令本身也在你的电脑上跑**，输出和退出码原样回到服务器，
Claude Code 在服务器上照常工作，不需要改任何习惯。

```
服务器：cargo build ──(PATH 里的代理 rfs-run)──▶ rfs-mounter ──QUIC──▶ rfs-provider ──▶ 你电脑上的 cargo build
                  ◀── stdout / stderr 实时回传、退出码 ◀──────────────────────────────────┘
```

### 设置（各做一次）

服务器：

```
rfs-mounter 0.0.0.0:7000 ~/rfs     # 启动日志里有 "server certificate fingerprint (rfs-provider --pin): <64 位十六进制>"
rfs-run setup                      # 为 cargo、npm、dotnet ... 建立代理。root：装进 /usr/local/bin，立即生效，不改任何配置；
                                   # 普通用户：装进 ~/.rfs/bin 并写进 PATH 最前面（新开终端后生效）
```

你的电脑（`--pin` 和 `--exec-allow` 必须一起给）：

```
rfs-provider 服务器地址:7000 /项目目录 --name alice \
    --pin <上面的指纹> --exec-allow cargo,rustc,npm,node,dotnet
```

之后在服务器的 `~/rfs/alice`（或它的子目录）里直接敲 `cargo build`，就是在你的电脑上编译；`cargo` 生成的 `target/` 也直接落在你的电脑上。
`rfs-run doctor` 可以检查整条链路；在 Claude Code 里让它执行 `command -v cargo`，应当指向代理（`/usr/local/bin/cargo` 或 `~/.rfs/bin/cargo`）。
（普通用户装在 `~/.rfs/bin` 时，PATH 要新开终端或重新登录才生效，已经在运行的 VS Code 服务端 / Claude Code 要重新连接或重启一次。）

### 行为

- **无感**：只有同时满足“当前目录在某个挂载目录里”“你的电脑开启了命令执行”“这个命令在你的 `--exec-allow` 里”才走本地；
  其余任何情况（在挂载目录之外、没开启、不在白名单里、rfs-mounter 没运行……）都直接在服务器上运行真正的命令，和没装代理一样。
- **工作目录对应**：服务器上的 `~/rfs/alice/sub` ↔ 你电脑上的 `<项目目录>/sub`。
- **路径改写**：命令参数里的服务器路径（`~/rfs/alice/...`，含 `--manifest-path=...` 这种）会换成本地路径；
  命令输出里出现的本地项目路径（编译错误、Python/Node 的堆栈）会换成服务器路径，Claude Code 才能顺着报错找到文件。Windows 路径的反斜杠也会换成正斜杠。
- **输入输出**：stdout、stderr 分开实时回传，stdin 会传给本地命令，退出码原样返回；Ctrl-C（SIGINT / SIGTERM）会转给本地的命令及其子进程，连按三次 Ctrl-C 直接放弃等待。
- **本地的环境**：命令用你电脑上的 PATH、工具链、缓存、凭据运行。服务器传来的环境变量只放行 `CI`、`NO_COLOR`、`FORCE_COLOR`、`CARGO_TERM_COLOR`、`RUST_BACKTRACE`、`RUST_LOG`、`NODE_ENV` 等少数几个，
  可以用 `--exec-env A,B` 追加。
- **命令结束后**：服务器会丢掉这个名字的缓存（本地文件可能变了很多），之后重新读取。
- **断线**：命令执行中连接断了，本地的命令会被终止（不会留下无人看管的进程）。命令不是幂等的，所以**不会自动重试**。
- **你的电脑离线或已主动退出**：命令会报清楚的错并失败，**不会**悄悄退回服务器上运行（那样会在一个断开的挂载里以很难懂的方式失败）。
- **VS Code**：不需要改 `tasks.json`，任务里写普通的 `cargo build`、`npm run build` 就行（在服务器上运行的 VS Code 里同样走 PATH 里的代理）。
  编译报错里的路径会被换成服务器上的路径，问题面板里点击即可跳转。`rfs-run cargo build` 这种显式写法只是备用，日常不需要。
- **默认代理的命令**：cargo、rustc、node、npm、npx、yarn、pnpm、bun、deno、tsc、python、python3、pip、pip3、pytest、uv、poetry、dotnet、go、java、javac、mvn、gradle、make、cmake、ninja、gcc、g++、cc、c++、clang、clang++。
  `rfs-run setup --add git` 追加（git 在本地运行很合适：`.git` 就在你电脑上），`--only` 只代理你指定的，`rfs-run remove` 撤销。

### 限制

- **没有伪终端**：stdout 不是终端，所以彩色输出靠 `rfs-run` 在你于终端里敲命令时自动加上 `CARGO_TERM_COLOR=always` 之类的变量来保留；
  需要真正终端的交互程序（vim、`python` 无参数进入的 REPL）不支持，不带参数且 stdin 是终端的命令会直接在服务器上运行。
- 路径改写按“完整的路径段”匹配；路径里含空格时，Windows 项目路径里空格之后的反斜杠不会换成正斜杠。
- 本机 socket 默认 `/tmp/rfs-exec-<用户id>.sock`、权限 0600，只有运行 rfs-mounter 的用户（和 root）能用。
  rfs-mounter 以 root 运行、你用别的用户登录时，给 rfs-mounter 设置 `RFS_EXEC_SOCK_MODE=666`（或 660 加合适的组）。
- 本地端可以是 Windows、macOS、Linux；服务端可以是 Linux 或 Windows（见下一节）。

### Windows 服务器

```
rfs-mounter.exe 0.0.0.0:7000 X:     # 启动日志里有指纹；X: 是挂载出来的盘符
rfs-run.exe setup                   # 建议用管理员身份运行
```

本地端的命令和 Linux 服务器一样（`--pin`、`--exec-allow`）。之后在 `X:\` 里（cmd、PowerShell、Git Bash、VS Code 终端和任务都行）直接敲 `cargo build`、`dotnet build`，就是在你的电脑上跑。

和 Linux 的不同之处：

- **代理**是 `rfs-run.exe` 的同名副本（`cargo.exe`、`dotnet.exe`……，用硬链接，几乎不占空间），程序按自己的文件名知道自己是哪条命令。
- **PATH**：Windows 的 PATH 是“系统在前、用户在后”。代理要排在 `C:\Program Files\dotnet`、`nodejs` 这些系统级安装之前，就必须写进**系统 PATH**，所以 `setup` 需要管理员身份；
  不是管理员时它会退而写用户 PATH，并明确提醒你（那种情况下系统级安装的命令仍会排在前面，代理不生效）。新开的终端、重新连接的 VS Code 才会看到新的 PATH。
- **路径替换**：服务器路径是 `X:\...`。参数里的 `X:\src\a.rs`、`x:/src/a.rs`（不区分大小写）会换成本地路径；输出里的本地路径会换成 `X:\...`（反斜杠），所以报错点得开。
- **本机通道**：命名管道 `\\.\pipe\rfs-exec-<用户名>`，只接受本机连接，默认权限下只有同一用户、管理员和 SYSTEM 能写入。
- **退回服务器**：没开启、不在白名单、不在挂载盘里时，`rfs-run.exe` 会找到 PATH 里真正的命令（跳过代理目录）启动它，等它结束并带回退出码。

## 安全：请先读这一段

- **在本地执行命令 = 让服务器以你的身份、在你共享的目录里运行代码。** 这是本功能的本质，白名单只限制“服务器能直接启动什么”，
  而 cargo / npm / python 这类工具本身就会执行项目里的任意代码（build.rs、npm scripts、setup.py）。所以只在信任服务器、信任服务器上的 Claude Code 时开启。
  已有的防护（都在你的电脑上、由 rfs-provider 自己检查，不信任服务器）：
  默认关闭；必须用 `--exec-allow` 逐个列出命令；**必须同时给 `--pin`**，否则拒绝启动（防止有人冒充服务器）；
  只能按命令名启动（不接受 `./x`、`/bin/x`）；工作目录必须在共享目录内；环境变量只放行固定清单；并发数有上限（`--exec-max`，默认 4）；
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
- **协议升到 v3**，服务器端和本地端必须一起升级（旧版本连上来会收到版本不匹配的提示）。
- `statfs` 返回的是假容量。

## 还没做的事

- 服务器对本地端的身份认证（共享密钥或双向 TLS），并把“名字”和身份绑定起来（现在名字只是目录名）。服务器身份已经可以用 `--pin` 固定。
- 命令执行的伪终端（交互程序、REPL）；Windows 服务端的命令转发。
- Windows 服务端的多用户（需要每个用户一个盘符或挂载到目录）。
- 本地文件变化主动推送缓存失效。
- 写入合并与可选的异步回写。
- macOS 的挂载端（Windows 挂载端 rfs-mounter.exe 已写好但尚未在真实 Windows 上验证；本地端 provider 三个平台都能编译运行）。
- 把导出目录的真实容量传给 `statfs`。
- 用 `openat` 彻底消除符号链接竞态。

## 打包与流水线

`scripts/build.sh` 是唯一的打包脚本：在哪个系统上运行，就编译该系统能产出的平台（Linux musl 需要 Docker，产出 rfs-mounter、rfs-provider、rfs-run；macOS 只编译 rfs-provider；Windows 编译 rfs-provider.exe 和 rfs-mounter.exe）。
`rfs-run` 只装在服务器（Linux）上，所以只打在 Linux 包里。

`azure-pipelines.yml` 是对应的 Azure Pipelines 流水线：

1. **检查**（Linux）：`cargo test -p rfs-proto -p rfs-provider -p rfs-mounter -p rfs-run`，并编译 rfs-mounter / rfs-provider / rfs-run。
2. **打包**：Linux、macOS、Windows 各开一个 agent，都执行 `bash scripts/build.sh`，产物作为流水线 artifact。
   Windows 默认要求 rfs-mounter.exe 必须编过（`RFS_REQUIRE_WINDOWS_MOUNTER=1`），完整编译输出 `rfs-mounter-build.log` 始终随产物上传。
3. **发布**：推送 `v*` tag 时，汇总各平台产物、压缩并生成 `SHA256SUMS`。

流水线要求仓库根目录有 workspace 的 `Cargo.toml`，并建议提交 `Cargo.lock`。Windows 构建细节见 `BUILD-WINDOWS.md`。

## 测试脚本

`scripts/` 下的 `verify-conflicts.sh`、`net-perf.sh`、`bench-cold-read.sh`、`diag-write-latency.sh` 都在装有 cargo 并能使用 FUSE 的 Linux 里运行
（它们以 `mounter ... /mnt` + `provider ... --name rfs` 启动，所以挂载点仍是 `/mnt/rfs`）。
新增的 `verify-multiuser.sh` 验证多用户隔离、同名顶替、白名单和名字校验。
`verify-exec.sh` 验证在本地执行命令：`--pin` 强制、命令确实在本地跑、退出码和 stdin/stdout/stderr、路径改写、不在白名单或挂载目录之外时退回服务器、符号链接代理、Ctrl-C 终止、指纹不对连不上、本地端离开后报错。
