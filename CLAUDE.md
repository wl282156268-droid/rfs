# rfs 项目约定

## 构建

- 唯一构建脚本是 `scripts/build.sh`。在哪个系统上运行，就编译该系统能产出的全部平台。不要再新增按平台拆分的脚本。
- 产物按平台分目录：`dist/linux-x86_64-musl/`、`dist/macos-<arch>/`、`dist/windows-x86_64/`。`dist/` 已加入 `.gitignore`，不提交二进制。
- 平台能力边界：
  - Linux x86_64 musl 产物只能通过 Docker 生成（`rust:alpine`，`--platform linux/amd64`），任何宿主都走同一个容器。
  - `rfs-mounter` 在 Linux 上用 FUSE（`fuser` 的 `target_os = "linux"` 依赖，不需要 libfuse 开发包），在 macOS 上用 macFUSE / FUSE-T（`fuser` 的 `libfuse` 特性），在 Windows 上用 WinFsp（`winfs.rs`）。
  - macOS 上 `fuser 0.14` 的 build.rs 先用 pkg-config 探测 `fuse`，失败后再探测 `osxfuse >= 2.6.0`：macFUSE 自带 `osxfuse.pc`，FUSE-T 只有 `fuse-t.pc`。
    `build.sh::ensure_macos_fuse_pc` 负责：`RFS_MACOS_FUSE=fuse-t|macfuse` 显式选后端（默认 auto 优先 FUSE-T）；FUSE-T 同时生成指向 `libfuse-t.dylib` 的 `fuse.pc` / `osxfuse.pc`，避免误链接残留的 macFUSE；后端变化时清理 `fuser` 缓存；`RFS_INSTALL_DEPS=1` 且什么都没有时用 brew 安装。
    fuser 只有手写 FFI、不编译 C，所以只要链接得到 dylib 即可。这条逻辑**不要**拆成单独的脚本，也不要在流水线里再放“尽力而为”的预装步骤（`|| true` 会吞掉真正的失败原因）。
    这条路径未在真实 macOS 上验证；`RFS_ALLOW_MISSING_MOUNTER=1` 可以先跳过 mounter，但包就不完整（流水线参数 `allowMissingMacMounter`）。
  - **macOS 上 fuser 必须打补丁**（`build.sh::prepare_patched_fuser`）：FUSE-T 的通道是流式的，一个请求会分几次 read 才到齐，而 fuser 0.14 假设一次 read 就是完整请求，遇到“半个请求”就报 `Short read of FUSE request` 并退出会话，挂载随之被拆掉；反过来几个请求挤在同一次 read 里时，后面的会被丢掉、永远得不到应答（日志里请求编号不连续）。补丁在通道是流式 socket 时按请求长度逐个读（访达里表现为“服务器连接已中断”/`Device not configured`）。补丁只改 `Channel::receive`（读到请求头里的长度为止），通过 `cargo --config` 临时替换，不改仓库依赖；升级 fuser 大版本时要重新核对。
  - **FUSE-T 会发 `LOOKUP ".."` / `LOOKUP "."`**（NFS 的 LOOKUPP），内核 FUSE 不会：`fusefs.rs::lookup` 必须把它们解析成上一级 / 自身，不能当普通文件名交给 provider（provider 会按“越界路径”回 EACCES，表现为访达进不去文件夹、`ls` 报 Permission denied）。
  - Windows 服务端（rfs-mounter.exe）编译需要 MSVC + LLVM(libclang)；**不需要**预装 WinFsp（winfsp-rs 默认自带导入库）。运行时要装 WinFsp，且 `winfsp-x64.dll` 在 exe 旁边（build.sh 会放进产物）。
  - `RFS_REQUIRE_WINDOWS_MOUNTER=1`：mounter 编译失败即报错（流水线默认）；`0`：只警告并继续产出 `rfs-provider.exe`。完整编译输出写进 `dist/windows-x86_64/rfs-mounter-build.log`。
  - `winfs.rs` 已按 winfsp 0.12.6 真实 trait 核对（`read/write` 返回 `u32`，`FILE_ACCESS_RIGHTS` 等是 `u32`，不依赖 `windows` crate）；仍未在真实 Windows 上验证，升级 winfsp 大版本要重新核对。
  - Windows 服务端多用户：一个 WinFsp 卷，卷上第一级目录是名字（`winfs.rs::Router`，Hub::multi 的挂载函数只是登记路由）；卷根目录虚拟只读；文件编号 `winutil::slot_index`（高 16 位是名字序号）。
    每个名字一个安全描述符（`winutil::owner_sddl` + `winacl.rs`）：Owner 在 Windows 上 uid = winacl 里 SID 表的序号 + 1，0 = 不限制（不给安全描述符，和旧版一样）。
    `get_security_by_name` 的缓冲区不够时返回拒绝访问，不能返回 STATUS_BUFFER_OVERFLOW（winfsp-rs 出错时不回写大小，WinFsp 会一直重试）。
- 不能在 macOS 上交叉编译 Windows 产物，必须在 Windows 宿主（Git Bash / MSYS2）上运行。

## 流水线

- 使用微软流水线 Azure Pipelines，配置文件是仓库根目录的 `azure-pipelines.yml`。
- 流水线约定：每个系统各开一个 agent，都执行 `bash scripts/build.sh`，再收集各自的 `dist/` 子目录。
- Linux 打包时源码以只读方式挂进容器，`build.sh` 会先复制到容器内再编译；建议提交 `Cargo.lock`。

## 在本地执行命令

- **设计原则：不维护命令清单，拦截“启动程序”。** Linux 上用 `LD_PRELOAD` 钩子（`rfs-mounter/hook/rfs_hook.c`，C，由 `rfs-run setup` 用服务器的 cc 编译，源码用 `include_str!` 内置）；
  钩子只看“进程工作目录是否在挂载里”，命中就改成 `rfs-run __hook <p|x> <file> <argv0> args...`，**判断去哪里执行的逻辑全在 Rust 里**（`rfs-mounter/src/exec.rs::plan`），钩子里不放策略。
  钩子必须保持：不 malloc（可能在 fork 后的子进程里）、拿不准就放行原调用、shell 和包装器（sh/bash/env/sudo…）永远不拦截——否则 Claude Code 的 `bash -c` 会被整个搬到本地而失效。
  进程本身就是 rfs-run（`/proc/self/exe` 和 `RFS_RUN_BIN` 是同一个文件，或者 exe 的名字以 `rfs-mounter` 开头，即 `rfs-mounter run …`）时钩子一律放行：只靠 `RFS_HOOK_DISABLE` 不够，Rust 的 exec 会先换掉 environ，钩子读到的新环境里没有它，会无限递归。
  钩子改动后必须跑 `bash scripts/test-hook.sh`（只要 cc 和 bash，流水线里也跑）。
  `verify-exec.sh` 的 `in_alice` 要在**已加载钩子的 shell** 里跑命令（像交互式终端重启后的样子），否则测不到真实情况。
  **`rfs-run` 自己必须在进程里设 `RFS_HOOK_DISABLE=1`，并在启动真正的命令前 `env_remove` 它**（`run/unix.rs::restore_hook_env`）：
  动态链接的开发版 rfs-run 会被 LD_PRELOAD 拦截自己的 exec，造成无限递归；musl 静态的发布版不会，所以只在开发版上才暴露。
- 服务器上没装的命令靠 bash/zsh 的 `command_not_found_handle(r)` → `rfs-run --nf`；PATH 里的同名符号链接是没有 LD_PRELOAD 环境时的补充。
- 本地端用 `Hello.local_cmds`（本地 PATH 里的命令清单，每 30 秒通过 `InventoryUpdate` 刷新）让服务器知道“本地有没有这个命令”；`--exec-allow '*'` = 任何命令；`--exec-deny` 优先；
  `*` 模式下 `SERVER_ONLY_DEFAULT`（shell、包装器、交互 TUI、系统管理、ssh、这套工具自己）留在服务器上。改这份清单要想清楚：留在服务器 = 失去“本地环境”，放到本地 = 可能破坏服务器侧的工具链。
- 组成：服务器上的 `rfs-run`（以 cargo、npm 等同名符号链接出现在 PATH 里）→ 本机 unix socket → `rfs-mounter`（`exec.rs`）→ 连接上新开一条流（iroh 或直连 QUIC，`rfs_net::Conn`）→ `rfs-provider`（`exec.rs`）在本地启动进程。
- 协议里的 `Op::Exec` 是长流（持续收发 `ExecIn` / `ExecOut`），不是一问一答，也**不能重试**（命令不是幂等的）；流断了本地端必须终止命令。
- 能不能在本地执行，只由本地端握手里的 `exec_allow`（`--exec-allow`）决定；服务器端和 `rfs-run` 都不做授权，本地端对每个请求自己再校验（白名单、工作目录、环境变量）。
- **开启 `--exec-allow` 必须能确认服务器身份**（本地端启动时检查）：iroh 方式下连接码里的服务器公钥就是确认；直连方式（`rfs://` / `主机:端口`）必须有证书指纹（`--pin`、地址里的 `#指纹` 或 `RFS_PIN`）。
  不要放宽这条：没有它，冒充服务器的人就能在用户的电脑上执行命令。
- `rfs-run` 在“不在挂载目录 / 没开启 / 不在白名单 / socket 不可用”时必须退回服务器上运行真正的命令（`Fallback`），保证没开这个功能时和以前完全一样。收到 `Accepted` 之前不要读 stdin。
- macOS 钩子“接力”（`rfs_hook.c` 里 `RFS_HOOK_SHELL_MAP` 的部分，只在 `__APPLE__` 编译；Linux 发布版不含，`scripts/test-hook.sh` 用 `-DRFS_HOOK_SHELL_MAP` 在 Linux 上模拟测试）：
  钩子按 `RFS_HOOK_SHELLS`（`/bin/sh=…:/usr/bin/env=…/rfs-env`）把 SIP 保护的程序换成 Homebrew 的；`#!` 脚本按 macOS 的规则拆参数。
  `init.zsh` / `init.bash` 的 0b 段：钩子没加载（`RFS_HOOK_PID` 不是自己的 pid）时 exec Homebrew 的同一个 shell。`rfs-env` 是 rfs-mounter 以这个名字被调用时的身份（`run/unix.rs::env_main`）。
- Windows 服务端没有 LD_PRELOAD 的等价物：`rfs-mounter.exe` 按 `local_cmds` 在代理目录里动态生成同名 `rfs-run.exe` 硬链接（`exec.rs::sync_shims`），跳过 System32 里已有的名字；挂载盘里按路径启动的程序只在加载了 profile 的 PowerShell 里转发（`shell/profile.ps1` 的 PostCommandLookupAction，setup 把 RFS_HOOK_ROOT / RFS_RUN_BIN 写在那段前面）；cmd、Git Bash、Claude Code 的 PowerShell 工具（不加载 profile）拦截不到（README 里写明了）。不用 DLL 注入（杀软 / EDR、MSYS 冲突、出错会让服务器上所有程序启动不了）。
- Windows 服务端也支持：`rfs-run.exe` ↔ `rfs-mounter.exe` 用命名管道（`rfs_proto::exec_pipe_name`），代理是 rfs-run.exe 的同名副本（硬链接），程序按自己的文件名决定身份；
  `ExecSpec.server_win` 让本地端按 `X:\...` 的写法做路径替换（不区分大小写、反斜杠）。服务器的 PATH 里系统目录在用户目录之前，所以 setup 优先写系统 PATH。
- `exec.rs`（mounter）里的转发逻辑是平台无关的泛型（`handle` / `run`），只有“监听”部分分 unix socket / 命名管道；`rfs-run`（`rfs-mounter/src/run/`）同理，会话逻辑在 `run/common.rs`。
- 代理路径（每条被拦截的命令都要走）必须轻：`main.rs::main` 先调用 `run::dispatch()`，以 rfs-run 或代理的名字被调用时在那里跑完退出，
  不初始化日志、多线程运行时、iroh、FUSE / WinFsp。不要把这些初始化挪到 `dispatch` 之前，也不要改回 `#[tokio::main]`。
- 不要在 `rfs-run` 里直接丢弃 tokio 运行时（会等阻塞的 stdin 读取线程）；用 `shutdown_background()`。
- **自动设置**：第一个 `exec_allow` 非空的本地端连上时，`rfs-mounter` 运行自己的 `run setup --auto`（`exec.rs::ensure_setup`，每个进程一次，三个平台都做），macOS / Windows 要等它完成后再 `sync_shims`。
  `--auto` 靠 `~/.rfs/setup.stamp`（版本 + 选项 + 内置源码的摘要）判断“没变就跳过”；`rfs-run remove` 写 `~/.rfs/no-auto-setup` 表示用户撤销过，`--auto` 必须尊重它，手动 `setup` 才清掉。`RFS_AUTO_SETUP=0` 关闭。
- **代理的增删**只针对清单 `<代理目录>/.rfs-auto-shims` 里记着的名字（`exec.rs::sync_dir`）；用户 `setup --add` 建的、目录里别的文件永远不动。Windows 上 rfs-run.exe 升级后旧的硬链接要换新（按大小 + 修改时间判断）。
- **严格模式** `RFS_EXEC_STRICT=1`（mounter 的环境变量，`exec.rs::unavailable`）：只把“本地端没连上 / 没开启执行”从 Fallback 改成报错；shell、包装器、`--exec-deny`、白名单之外、本地没有的命令仍然退回服务器。默认关闭，不能改成默认打开（会破坏“没开功能时和以前一样”）。
- Linux 上 `exec.rs::hook_watch` 每 30 秒扫 `/proc`，点名“工作目录在挂载里却没加载钩子”的动态链接进程（`RFS_HOOK_WATCH=0` 关闭）；macOS / Windows 读不到别的进程的环境，没有这项检查（README 平台表写明）。

## 平台一致性（不要破坏）

- **服务器上只有一个程序 rfs-mounter**：命令代理 rfs-run 合并在里面（`rfs-mounter/src/run/`），按调用名字分流（`run::dispatch`）：
  名字以 `rfs-mounter` 开头 = 服务器（`rfs-mounter run …` = `rfs-run …`），`rfs-run` = 命令行工具，其他名字 = 那条命令的代理。
  `setup` 把 rfs-mounter 以 `rfs-run` 的名字放进代理目录（Unix：自己的、别人改不了的文件用硬链接，否则复制；Windows 复制），钩子和代理都指向这一份。
  不要再拆出单独的 rfs-run 程序，也不要往包里放 rfs-run。
- **每个平台的包里必须有两个程序**：rfs-provider、rfs-mounter（含命令代理）。新增功能时三个平台都要考虑；做不到的地方（Windows 的 cmd / Git Bash 里拦截不到按路径启动的程序、macOS 上带强化运行时的程序）要在 README 的平台表里写明，不能悄悄缺失。
- **能不用代理就不用代理**：Linux 靠 LD_PRELOAD 钩子，零代理。macOS / Windows 的代理是 rfs-mounter 按 `Hello.local_cmds` **自动生成**的（`exec.rs::sync_shims`），不是人维护的清单；新增“固定命令清单”的做法要三思。
- **连接要尽量简单**：服务器启动后打印一行 `rfs-provider <连接码>`（`rfs-mounter/src/cli.rs::banner`），provider 粘贴即可，并且按目录记住（`rfs-provider/src/profile.rs`，不存一次性口令）。
  默认是 iroh 连接码 `rfs1…`（`rfs_proto::encode_code` / `decode_code`：base32 + 校验和，含服务器公钥、中继、直连地址、口令、名字）；`-q` 是原来的直连 `rfs://[名字@]主机[:端口]#指纹[.口令]`（`parse_rfs_url` / `format_rfs_url`）。
  这些都是两端共用的唯一实现，改格式要同时改测试和 `PROTO_VERSION`。
- **改动推送（v8）**：provider 的 `watch.rs` 每次连接新开监视，先发整棵树（`Notice::Dir` … `MirrorDone`），再发 `Changed`；
  帧里带 `applied_seq`，服务器用它跳过比自己修改旧的推送（`cache.rs` 的 `mut_seq`、`nseq`、`tick`），不要去掉这层判断，
  否则推送和写入应答交错时缓存会退回旧属性并被信任 60 秒。推送只缩短往返，不能成为正确性的唯一来源：出问题发 `Lost`，服务器退回 1 秒有效期。
  推送时修改时间离本地端当时不到 2 秒（`BUSY_NS`）的文件可能还在写：到修改时间满 2 秒前不拿推送的属性回答查询（`busy_until`），
  之后照常信任；读到的 `Reply::Data` 带大小和修改时间，和缓存不符就重新查属性。
  忽略规则（`rfs_proto::IgnoreRules`、`DEFAULT_IGNORE`）只影响推送和预读；`--exclude` 才是隐藏路径（provider 的 `join_checked`）。
- **连接层**在 `rfs-net`：`Conn` / `SendS` / `RecvS` 把 iroh 和 quinn 包成一样的接口，上层（`net.rs`、`exec.rs`、provider）不直接用 quinn 或 iroh。
  iroh 的 `proxy_from_env` 不看 `NO_PROXY`：自建中继在 `NO_PROXY` 里时不要开代理（`relay_bypasses_proxy`）。连接、配对、四个安全修复的端到端测试是 `scripts/verify-net.sh`。
- Linux 挂载点卸载时“设备忙”会留下 `Transport endpoint is not connected` 的残留挂载：`LinuxMount::drop` 之后再做一次延迟卸载（`lazy_unmount`），不要去掉。
  iroh 方式：`--relay default` 用 N0 预设（含 n0 的地址发现）；自建中继或 `none` 用 Minimal 预设，不碰任何第三方服务。
- **认证**（`rfs-mounter/src/auth.rs`）：服务器只接受配对过的电脑。身份 = iroh 公钥（直连方式是客户端证书 DER 的 SHA-256）。
  `<RFS_IDENTITY_DIR>/authorized` 一行一台：`<身份hex> <名字> <主人|->`，每次连接都重新读；一次性口令在 `pair/`，文件名是口令哈希，用 rename 占用保证只用一次。
  名字归属：另一台电脑不能用已配对给别人的名字（拒绝新连接，不挤掉旧的）；同一台电脑可以加新名字（主人沿用）。不要退回“名字即身份”。
- **挂载位置（v9，`--mount-at`）**：默认把每个名字挂在和本地相同的绝对路径（`Hello.local_root`），做不到退回 `<mount-root>/<名字>`。
  这个路径是**对端说了算**的，所有检查都在 `rfs-mounter/src/mountpath.rs::plan`：绝对路径、不含 `.`/`..`/以 `.` 开头的段、深度≥2、只跟随 root 的符号链接、
  已有目标必须是主人或 root 的空目录且不是挂载点、只在主人自己的目录或 `RFS_SAME_PATH_ROOTS`（默认 `/Users:/home`）下新建、不与根目录和别的挂载点重叠。放宽这些检查前要三思。
  钩子靠 `<RFS_EXEC_SOCK>.mounts`（`exec.rs::write_mounts`，hub 的挂载点一变就重写）认出散落各处的同路径挂载；`rfs_hook.c` 和 `shell/init.*` 的 `__rfs_in_mount` 读同一份清单，只信主人或 root 的普通文件。
  Windows 服务端不支持同路径（`same` 会被拒绝），已写进 README 平台表。
- **挂载点只给主人访问**（`fusefs.rs::may_access`）：除了 init/destroy/forget，每个 FUSE 操作开头都要检查 `req.uid()` 是主人或 root；属性里的 uid/gid 用主人的，不用请求者的。新增 FUSE 操作时别漏了这个检查。
- **修改类操作带基准版本**：写入、截断（`SetLen`）、改时间都带 `base_mtime_ns`，本地改过就返回 Conflict（服务器上是 ESTALE），不能覆盖用户的本地修改。
- **重命名检查符号链接**（provider `check_links_after_move`）：挪动后会指到导出目录外的相对链接（含目录里的），这次重命名拒绝。
- **命令历史**：`rfs-run` 在 `common::record` 里记（`L` = 本地执行，`S` = 在挂载里但留在服务器上，和 rfs 无关的不记）；格式和读写在 `rfs-proto`（`HistoryEntry`、`history_*`、`shell_quote` / `shell_split`）。
  shell 集成脚本是 `rfs-mounter/shell/` 下的真实文件（`include_str!` 内置），`scripts/test-hook.sh` 直接加载它们来测——不要在 Rust 里再复制一份。
  `init.bash` / `init.zsh` 只能由 bash / zsh 加载，会被 sh / dash 读到的配置（rc_block）里不能出现 bash 专用语法。

## 运行注意

- 启动顺序：先启动 `rfs-mounter`（服务器端，Linux），再启动 `rfs-provider`（本地端）。
- 默认的 iroh 方式两端都不需要公网 IP；`-q` 直连方式走 UDP，SSH 端口转发（TCP）无法代替，本地端必须能用 UDP 直连服务器的监听端口。
- 服务器只接受配对过的电脑（`rfs-mounter pair`）。测试脚本用 `scripts/lib-rfs.sh` 拿连接码，`RFS_TEST_MODE=iroh|quic` 选方式。

## 协作偏好

- 提交时直接在当前分支提交，不要擅自切换或新建分支，除非用户明确要求。
- 用户要求的 Pipeline 相关内容，要求一个脚本覆盖所有平台，而不是每个平台一个脚本。
