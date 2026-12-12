# macOS 上的构建与检查清单

macOS 的发布包里有 `rfs-provider`、`rfs-mounter` 两个程序，和 Linux、Windows 一样（命令代理 `rfs-run` 合并在 `rfs-mounter` 里，按调用名字切换身份）。
其中 **`rfs-mounter`（服务端）这条路径没有在真实的 macOS 上编译或运行过**，下面的清单就是为了让你第一次跑起来时逐项确认。

## 准备

1. Xcode 命令行工具：`xcode-select --install`（提供 `cc`，`rfs-run setup` 编译钩子要它）；想让挂载目录里按路径启动的程序也转发，再 `brew install zsh bash`（见检查清单第 9 项）。
2. `rfs-mounter` 依赖 FUSE，二选一：
   - **macFUSE**：<https://macfuse.github.io>，安装后在“系统设置 → 隐私与安全性”里批准系统扩展，需要重启；
   - **FUSE-T**：`brew install --cask fuse-t`，不需要内核扩展（用本地 NFS 实现），更省事。
3. 编译：`brew install pkgconf`。`fuser` 在 macOS 上用的是 `libfuse` 特性，它的构建脚本会先探测 `fuse`，
   失败后再探测 `osxfuse >= 2.6.0`：
   - macFUSE 自带 `osxfuse.pc`，一般直接可用；
   - FUSE-T 只有 `fuse-t.pc`，**没有** `fuse.pc` / `osxfuse.pc`。`scripts/build.sh` 会在临时目录同时生成指向
     `libfuse-t.dylib` 的 `fuse.pc` 和 `osxfuse.pc`，避免误链接机器上残留的 macFUSE。
   自己排查时：`pkg-config --list-all | grep -i fuse` 看有哪些包；`ls /usr/local/lib | grep -i fuse` 看动态库在不在。
4. `bash scripts/build.sh`，产物在 `dist/macos-<arch>/`（附带本文档 `README-MACOS.md`）。
   默认 `auto` 会优先使用已安装的 FUSE-T；也可以显式指定：

   ```bash
   RFS_MACOS_FUSE=fuse-t bash scripts/build.sh
   # 或
   RFS_MACOS_FUSE=macfuse bash scripts/build.sh
   ```

   脚本会记录实际使用的后端到 `dist/macos-<arch>/FUSE-BACKEND.txt`，并在后端变化时清理 `fuser` 构建缓存。
   在干净的机器 / CI 上加 `RFS_INSTALL_DEPS=1`，找不到 FUSE 时脚本会用 brew 安装 pkgconf 和 FUSE-T / macFUSE
   （装的是编译需要的库文件；挂载还要按上面第 2 步批准系统扩展）。
   编译失败时，完整输出和 FUSE 诊断信息在 `dist/macos-<arch>/rfs-mounter-build.log`；
   只想先要 `rfs-provider` 时设置 `RFS_ALLOW_MISSING_MOUNTER=1`（这个包就缺少 `rfs-mounter`，也就没有命令代理）。

## 检查清单

在 Mac 上依次确认（`rfs-provider` 可以在同一台 Mac 上，也可以在别的电脑上）：

1. `rfs-mounter`：什么参数都不用，应当打印一行 `rfs-provider rfs://…#指纹` 的连接地址，并创建 `~/rfs`。
2. 在另一个终端 / 另一台电脑上：进入一个项目目录，粘贴那一行；`ls ~/rfs/<名字>` 应当列出项目文件；`echo hi > ~/rfs/<名字>/new.txt` 本地应立刻出现 `new.txt`。
3. Finder 里该卷显示为 `rfs-<名字>`；项目目录里**没有** `._*` 文件（`noappledouble` 生效）。
4. 按 Ctrl-C 退出 `rfs-provider` 后，`ls ~/rfs/<名字>` 应当失败；再次连上后恢复。
5. `rfs-mounter` 被强杀后，残留的挂载用 `umount -f ~/rfs/<名字>` 清理。
6. `rfs-mounter run setup`（之后 PATH 里就有 `rfs-run`）：`~/.rfs/bin/rfs-run` 应当是 `rfs-mounter` 的硬链接或副本（`cmp` 一致，`codesign -v` 通过）；应当安装 `~/.rfs/init.zsh`，把 `~/.rfs/bin` 加进 `~/.zprofile` 或 `~/.zshrc`（`rfs-run` 只改已经存在的 `~/.profile`、`~/.bashrc`、`~/.zshrc`，一个都没有时才新建 `~/.profile`；zsh 用户请确认 `~/.zshrc` 存在）。
7. 本地端用 `--exec` 连接后，等不超过 30 秒，`~/.rfs/bin` 里应当出现指向 `rfs-run` 的符号链接（日志里有“为本地的 N 个命令生成了代理”）；位于 `/usr/bin` 等系统目录里的命令默认不生成。
8. 新开终端，在 `~/rfs/<名字>` 里敲一个只装在“你的电脑”上的命令，应当在本地执行；`rfs-run history` 里应当有记录，按 ↑ 能找回。
9. **钩子接力**（这一版新增，云端只在 Linux 上模拟测试过，**没有在 Mac 上跑过**）：
   - 先 `brew install zsh bash`，再 `rfs-mounter run setup`（或等本地端用 `--exec` 连上后自动设置）。输出应当有一行“macOS：系统自带的 shell 受 SIP 保护会丢掉钩子，改用不受保护的同类程序接力：…”，列出 `/bin/sh`、`/bin/zsh`、`/usr/bin/env` 各换成了什么（`/usr/bin/env` 换成 `~/.rfs/bin/rfs-env`），
     并且没有“接力自检没通过”；`~/.rfs/bin/rfs-env` 存在（和 `rfs-run` 是同一个文件的硬链接或副本）；`~/.zshenv` 存在。
   - 新开一个终端（系统的 `/bin/zsh`），`echo $RFS_HOOK_PID $$` 两个数应当相同，`ps -p $$ -o comm=` 应当是 Homebrew 的 zsh；`rfs-run doctor` 应当说“钩子已经一路传到这里”。
   - 在 `~/rfs/<名字>` 里放一个本地才能运行的程序或脚本（比如本地编出来的 `target/debug/app`，或 `#!/bin/sh` 开头的 `tools/hi.sh`），直接 `./tools/hi.sh a "b c"`：应当在本地执行，参数原样到达，`rfs-run history` 里是 `L`。
   - 隔几层也应当被拦截：`/bin/sh -c './tools/hi.sh'`、`/usr/bin/env bash -c './tools/hi.sh'`、`zsh -c 'cd sub && ../tools/hi.sh'`、`python3 -c 'import subprocess; subprocess.run(["./tools/hi.sh"])'`（python3 用 Homebrew 的）。
   - Claude Code 在挂载目录里执行 `./tools/hi.sh` 也应当在本地执行（它启动的是 `/bin/zsh -c …`，由 `~/.zshenv` 里的接力换成 Homebrew 的 zsh）。
   - 挂载目录之外（`cd ~`）一切照旧；`RFS_HOOK_DISABLE=1 zsh` 里不再换 shell、不再拦截。
   - 没装 Homebrew 的 zsh / bash 的机器上，`setup` 应当提示“没有打开钩子”并给出 `brew install zsh bash`，其余功能（代理、历史）照常。
10. **一个程序的启动开销**：代理现在就是 `rfs-mounter`，它在 macOS 上动态链接 FUSE 的库（libfuse-t / macFUSE），每次启动代理都要加载它。
    在挂载目录之外运行 `time ~/.rfs/bin/rfs-run -- true` 几次，应当在几毫秒内；如果明显变慢，请记下数字反馈。

## 排查

- `RFS_LOG=debug ./rfs-mounter`：把 fuser 收到的每个 FUSE 请求都记进日志（也写入 `~/.rfs-mounter/rfs-mounter.log`）。挂载卡死时，日志最后一行就是出事的请求。
- 日志里有 `fuser 补丁已生效` 说明这个 rfs-mounter 带了 FUSE-T 请求重组补丁；没有这一行说明是旧的二进制。

- `RFS_MOUNT_OPTS=...`：给 FUSE-T / macFUSE 传额外的挂载选项（逗号分隔，原样传入），仅用于试验。注意：`backend=smb` 在这套实现上不能用（只有 OPENDIR、没有 READDIR，`ls` 报 Permission denied）。
- 挂载卡死时，同时看 rfs-mounter 和 rfs-provider 两个终端的输出：provider 处理请求时出错或 panic，mounter 这边只会看到“请求失败，每 200 毫秒重试一次”。

## 已知限制

- 同一台 Mac 上自己连自己时，provider 导出的目录**不要包含挂载根目录**（默认 `~/rfs`）。例如把项目放在 `~/rfs` 里并导出它，挂载点 `~/rfs/<名字>` 就会出现在导出目录里，访达一浏览就递归、卡死。provider 现在会隐藏导出目录里位于其他设备上的目录，但最好还是分开放。

- SIP 保护的程序（`/bin/*`、`/usr/bin/*` 里的 shell 和命令）会丢掉 `DYLD_INSERT_LIBRARIES`。钩子把 `sh`、`bash`、`zsh`、`env` 换成 Homebrew 的同类程序接力（见第 9 项），
  其他系统程序（比如 `/usr/bin/xcrun`、`/usr/bin/make`）启动的子进程仍然管不到；带“强化运行时”签名、不允许注入的程序也一样。
- 没装 Homebrew 的 zsh / bash 时没有钩子：挂载目录里按路径启动的程序（`./gradlew`）不会被拦截，需要时写 `rfs-run ./gradlew`；按名字的命令靠自动生成的代理 + `command_not_found_handler`。
- macFUSE 的 `allow_other` 需要先放开系统设置，所以默认只有运行 `rfs-mounter` 的用户能访问挂载点。
