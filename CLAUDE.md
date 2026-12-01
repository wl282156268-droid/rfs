# rfs 项目约定

## 构建

- 唯一构建脚本是 `scripts/build.sh`。在哪个系统上运行，就编译该系统能产出的全部平台。不要再新增按平台拆分的脚本。
- 产物按平台分目录：`dist/linux-x86_64-musl/`、`dist/macos-<arch>/`、`dist/windows-x86_64/`。`dist/` 已加入 `.gitignore`，不提交二进制。
- 平台能力边界：
  - Linux x86_64 musl 产物只能通过 Docker 生成（`rust:alpine`，`--platform linux/amd64`），任何宿主都走同一个容器。
  - `rfs-mounter` 在 Linux 上用 FUSE（`fuser` 只在 `target_os = "linux"` 下声明），在 Windows 上用 WinFsp（`winfs.rs`）；macOS 上直接报错退出，不编译。
  - Windows 服务端（rfs-mounter.exe）编译需要 MSVC + LLVM(libclang)；**不需要**预装 WinFsp（winfsp-rs 默认自带导入库）。运行时要装 WinFsp，且 `winfsp-x64.dll` 在 exe 旁边（build.sh 会放进产物）。
  - `RFS_REQUIRE_WINDOWS_MOUNTER=1`：mounter 编译失败即报错（流水线默认）；`0`：只警告并继续产出 `rfs-provider.exe`。完整编译输出写进 `dist/windows-x86_64/rfs-mounter-build.log`。
  - `winfs.rs` 已按 winfsp 0.12.6 真实 trait 核对（`read/write` 返回 `u32`，`FILE_ACCESS_RIGHTS` 等是 `u32`，不依赖 `windows` crate）；仍未在真实 Windows 上验证，升级 winfsp 大版本要重新核对。
  - Windows 服务端只有一个盘符，同一时间只服务一个名字。
- 不能在 macOS 上交叉编译 Windows 产物，必须在 Windows 宿主（Git Bash / MSYS2）上运行。

## 流水线

- 使用微软流水线 Azure Pipelines，配置文件是仓库根目录的 `azure-pipelines.yml`。
- 流水线约定：每个系统各开一个 agent，都执行 `bash scripts/build.sh`，再收集各自的 `dist/` 子目录。
- Linux 打包时源码以只读方式挂进容器，`build.sh` 会先复制到容器内再编译；建议提交 `Cargo.lock`。

## 在本地执行命令

- **设计原则：不维护命令清单，拦截“启动程序”。** Linux 上用 `LD_PRELOAD` 钩子（`rfs-run/hook/rfs_hook.c`，C，由 `rfs-run setup` 用服务器的 cc 编译，源码用 `include_str!` 内置）；
  钩子只看“进程工作目录是否在挂载里”，命中就改成 `rfs-run __hook <p|x> <file> <argv0> args...`，**判断去哪里执行的逻辑全在 Rust 里**（`rfs-mounter/src/exec.rs::plan`），钩子里不放策略。
  钩子必须保持：不 malloc（可能在 fork 后的子进程里）、拿不准就放行原调用、shell 和包装器（sh/bash/env/sudo…）永远不拦截——否则 Claude Code 的 `bash -c` 会被整个搬到本地而失效。
  钩子改动后必须跑 `bash scripts/test-hook.sh`（只要 cc 和 bash，流水线里也跑）。
  **`rfs-run` 自己必须在进程里设 `RFS_HOOK_DISABLE=1`，并在启动真正的命令前 `env_remove` 它**（`unix.rs::restore_hook_env`）：
  动态链接的开发版 rfs-run 会被 LD_PRELOAD 拦截自己的 exec，造成无限递归；musl 静态的发布版不会，所以只在开发版上才暴露。
- 服务器上没装的命令靠 bash/zsh 的 `command_not_found_handle(r)` → `rfs-run --nf`；PATH 里的同名符号链接是没有 LD_PRELOAD 环境时的补充。
- 本地端用 `Hello.local_cmds`（本地 PATH 里的命令清单，每 30 秒通过 `InventoryUpdate` 刷新）让服务器知道“本地有没有这个命令”；`--exec-allow '*'` = 任何命令；`--exec-deny` 优先；
  `*` 模式下 `SERVER_ONLY_DEFAULT`（shell、包装器、交互 TUI、系统管理、ssh、这套工具自己）留在服务器上。改这份清单要想清楚：留在服务器 = 失去“本地环境”，放到本地 = 可能破坏服务器侧的工具链。
- 组成：服务器上的 `rfs-run`（以 cargo、npm 等同名符号链接出现在 PATH 里）→ 本机 unix socket → `rfs-mounter`（`exec.rs`）→ QUIC 新开一条流 → `rfs-provider`（`exec.rs`）在本地启动进程。
- 协议里的 `Op::Exec` 是长流（持续收发 `ExecIn` / `ExecOut`），不是一问一答，也**不能重试**（命令不是幂等的）；流断了本地端必须终止命令。
- 能不能在本地执行，只由本地端握手里的 `exec_allow`（`--exec-allow`）决定；服务器端和 `rfs-run` 都不做授权，本地端对每个请求自己再校验（白名单、工作目录、环境变量）。
- **开启 `--exec-allow` 必须同时有 `--pin`**（本地端启动时检查）。不要放宽这条：没有它，冒充服务器的人就能在用户的电脑上执行命令。
- `rfs-run` 在“不在挂载目录 / 没开启 / 不在白名单 / socket 不可用”时必须退回服务器上运行真正的命令（`Fallback`），保证没开这个功能时和以前完全一样。收到 `Accepted` 之前不要读 stdin。
- Windows 服务端没有 LD_PRELOAD 的等价物：`rfs-mounter.exe` 按 `local_cmds` 在代理目录里动态生成同名 `rfs-run.exe` 硬链接（`exec.rs::sync_shims`），跳过 System32 里已有的名字；挂载盘里按路径启动的程序拦截不到（README 里写明了）。
- Windows 服务端也支持：`rfs-run.exe` ↔ `rfs-mounter.exe` 用命名管道（`rfs_proto::exec_pipe_name`），代理是 rfs-run.exe 的同名副本（硬链接），程序按自己的文件名决定身份；
  `ExecSpec.server_win` 让本地端按 `X:\...` 的写法做路径替换（不区分大小写、反斜杠）。服务器的 PATH 里系统目录在用户目录之前，所以 setup 优先写系统 PATH。
- `exec.rs`（mounter）里的转发逻辑是平台无关的泛型（`handle` / `run`），只有“监听”部分分 unix socket / 命名管道；`rfs-run` 同理，会话逻辑在 `common.rs`。
- 不要在 `rfs-run` 里直接丢弃 tokio 运行时（会等阻塞的 stdin 读取线程）；用 `shutdown_background()`。

## 运行注意

- 启动顺序：先启动 `rfs-mounter`（服务器端，Linux），再启动 `rfs-provider`（本地端）。
- QUIC 走 UDP，SSH 端口转发（TCP）无法代替，本地端必须能用 UDP 直连服务器的监听端口。
- 当前没有身份认证。监听地址不要直接暴露到公网，见 `README.md` 的安全章节。

## 协作偏好

- 提交时直接在当前分支提交，不要擅自切换或新建分支，除非用户明确要求。
- 用户要求的 Pipeline 相关内容，要求一个脚本覆盖所有平台，而不是每个平台一个脚本。
