# rfs 项目约定

## 构建

- 唯一构建脚本是 `scripts/build.sh`。在哪个系统上运行，就编译该系统能产出的全部平台。不要再新增按平台拆分的脚本。
- 产物按平台分目录：`dist/linux-x86_64-musl/`、`dist/macos-<arch>/`、`dist/windows-x86_64/`。`dist/` 已加入 `.gitignore`，不提交二进制。
- 平台能力边界：
  - Linux x86_64 musl 产物只能通过 Docker 生成（`rust:alpine`，`--platform linux/amd64`），任何宿主都走同一个容器。
  - `rfs-mounter` 在 Linux 上用 FUSE（`fuser` 只在 `target_os = "linux"` 下声明），在 Windows 上用 WinFsp（`winfs.rs`）；macOS 上直接报错退出，不编译。
  - Windows 服务端编译需要已安装 WinFsp + LLVM(libclang)；`build.sh` 默认在它编译失败时只警告并继续产出 `rfs-provider.exe`，设 `RFS_REQUIRE_WINDOWS_MOUNTER=1` 则失败即报错。
  - `rfs-provider` 可在 macOS 和 Windows 上原生编译。
  - Windows 分支（`rfs-provider.exe`、`rfs-mounter.exe`）尚未在真实 Windows 上验证过；`winfs.rs` 是对照 winfsp-rs 写的，第一次编译可能要按报错微调。
  - Windows 服务端只有一个盘符，同一时间只服务一个名字。
- 不能在 macOS 上交叉编译 Windows 产物，必须在 Windows 宿主（Git Bash / MSYS2）上运行。

## 流水线

- 使用微软流水线 Azure Pipelines，配置文件是仓库根目录的 `azure-pipelines.yml`。
- 流水线约定：每个系统各开一个 agent，都执行 `bash scripts/build.sh`，再收集各自的 `dist/` 子目录。
- Linux 打包时源码以只读方式挂进容器，`build.sh` 会先复制到容器内再编译；建议提交 `Cargo.lock`。

## 运行注意

- 启动顺序：先启动 `rfs-mounter`（服务器端，Linux），再启动 `rfs-provider`（本地端）。
- QUIC 走 UDP，SSH 端口转发（TCP）无法代替，本地端必须能用 UDP 直连服务器的监听端口。
- 当前没有身份认证。监听地址不要直接暴露到公网，见 `README.md` 的安全章节。

## 协作偏好

- 提交时直接在当前分支提交，不要擅自切换或新建分支，除非用户明确要求。
- 用户要求的 Pipeline 相关内容，要求一个脚本覆盖所有平台，而不是每个平台一个脚本。
