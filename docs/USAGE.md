# rfs 命令使用说明

两个程序：**rfs-mounter**（服务器，先启动）、**rfs-provider**（你的电脑）。
服务器上的命令代理 **rfs-run** 合并在 rfs-mounter 里：rfs-mounter 以 `rfs-run` 的名字被调用时就是它（自动设置会把它以这个名字放进 PATH）；
还没设置时用 `rfs-mounter run …`，参数和 `rfs-run …` 完全一样。
原理和安全须知见 [README](../README.md)，这里只讲怎么用。

## 1. 最快上手

```bash
# 服务器
rfs-mounter                                   # 打印一行 rfs-provider rfs1…（连接码，10 分钟内有效）
# 你的电脑（进入项目目录）
rfs-provider rfs1q3x…  --exec                 # 粘贴那一行；--exec：服务器上的命令在你的电脑上执行
rfs-provider                                  # 以后在这个目录直接运行即可（沿用上次的设置）
```

两端都不需要公网 IP：默认用 iroh，能打洞就直连，打不通走中继。服务器要求有本地电脑能访问的 UDP 端口的老办法用 `rfs-mounter -q`。
服务器上 `~/rfs/<名字>`（Windows 是 `R:`）就是你的项目目录。带 `--exec` 的本地端第一次连上时，服务器会自动设置好命令转发。
之后要**新开终端，并在新终端里重新启动 Claude Code / VS Code 服务端**，它们才拿得到新的环境变量。

## 2. rfs-mounter（服务器）

```
rfs-mounter [挂载根目录] [-q] [--mount-at auto|same|name] [--relay default|none|URL] [--owner 用户] [--port N] [--bind IP[:端口]] [--public-host 主机]
rfs-mounter pair [--name 名字] [--owner 用户] [--ttl 分钟]    # 再配对一台电脑，打印新的连接码（服务器要在运行）
rfs-mounter paired                                           # 列出配对过的电脑
rfs-mounter unpair <名字>                                    # 取消用过这个名字的电脑的配对
rfs-mounter <地址:端口> <挂载根目录>                           # 旧写法
```

| 参数 | 默认 | 说明 |
| --- | --- | --- |
| `挂载根目录` | `~/rfs`；Windows `R:` | 退回时每个本地端挂在 `<根目录>/<名字>`。Windows 是盘符或目录，每个名字一个子目录 |
| `--mount-at` | `auto` | 挂在哪里（同 `RFS_MOUNT_AT`）：`auto` 先试和本地电脑相同的路径，不行退回 `<根目录>/<名字>`；`same` 只用同路径，做不到拒绝连接；`name` 总是 `<根目录>/<名字>`。Windows 服务器只有 `<根目录>\<名字>` |
| `-q`, `--quic` | 关 | 用原来的直连方式：打印 `rfs://主机:端口#指纹.口令`，本地电脑要能访问服务器的 UDP 端口 |
| `--relay` | `default` | iroh 的中继：`default`（n0 的公共中继）、`none`（只直连）、自建 iroh-relay 的地址 `https://…`。不能和 `-q` 一起用 |
| `--owner 用户` | 见说明 | 挂载点归谁（用户名或 uid），只有他和 root 能访问。默认：`RFS_OWNER`；以 root 运行时是挂载根目录的主人；否则是运行 rfs-mounter 的用户。`pair --owner` 可以给每台电脑单独指定 |
| `--port N` | 7000 | **UDP** 端口（两种方式都用） |
| `--bind IP[:端口]` | `0.0.0.0` | 监听地址 |
| `--public-host 主机` | 自动检测 | 公网 IP 或域名（同 `RFS_PUBLIC_HOST`）：直连方式写进连接地址；iroh 方式作为额外的直连地址写进连接码 |
| `pair --ttl 分钟` | 10 | 连接码的有效期（1 分钟到 7 天） |
| `pair --name 名字` | 不限 | 这个连接码只能用于这个名字 |

身份和配对记录在 `~/.rfs-mounter/`（`RFS_IDENTITY_DIR`）：`endpoint.key`（iroh 私钥）、`cert.der` / `key.der`（直连证书）、`authorized`（配对过的电脑，一行一台：公钥 名字 主人）、
`pair/`（还没用掉的一次性口令，只存哈希）、`endpoint.addr`（运行中的服务器写的连接方式，`pair` 用）。

停止：按 Ctrl-C，服务器会锁住访问、清空缓存并卸载；再按一次强制退出。进程被 `kill -9` 后的残留挂载，用 `fusermount3 -u <挂载点>`（macOS 用 `umount -f`）清理。

## 3. rfs-provider（你的电脑）

```
rfs-provider <连接码> [项目目录] [选项]   # 连接码：rfs1…（iroh）或 rfs://…（直连），原样粘贴
rfs-provider                         # 沿用这个目录上次的设置
rfs-provider history [条数]          # 服务器让你的电脑执行过的命令
rfs-provider rerun [序号]            # 在本地重新运行其中一条（不给 = 最后一条，-2 = 倒数第二条）
rfs-provider <主机:端口> <项目目录> --name 名字 [--pin 指纹] [状态目录]   # 旧写法（直连，已配对过的电脑）
```

| 选项 | 说明 |
| --- | --- |
| `项目目录` | 要共享的目录，省略 = 当前目录 |
| `-n`, `--name 名字` | 你在服务器上的名字（或用 `RFS_NAME`），退回时也是目录名；默认是连接码里的名字或你的系统用户名 |
| `--mount-at auto\|same\|name` | 服务器挂在哪里（或用 `RFS_MOUNT_AT`），默认 `auto` = 和这台电脑相同的路径，做不到退回 `~/rfs/<名字>`。会被记住。两端不一样时 `name` 优先，其次 `same` |
| `--pin 指纹` | 直连方式的服务器证书指纹（地址里已带就不用给；也可用 `RFS_PIN`）。直连方式开启命令执行时必须有 |
| `--exec` | 允许执行**任何**命令，等同 `--exec-allow '*'` |
| `--exec-allow a,b` | 只允许这些命令（只能按名字启动，`./x` 这种带路径的不行） |
| `--exec-deny a,b` | 拒绝这些命令，优先于一切 |
| `--exec-env A,B` | 额外放行这些环境变量给本地命令（默认只放行 `CI`、`NO_COLOR`、`RUST_LOG`、`NODE_ENV` 等） |
| `--exec-max N` | 同时执行的命令数上限，默认 4 |
| `--ignore a,b` | 这些目录 / 文件不推送改动、不预读（默认已有 `.git/objects`、`node_modules`、`target` 等；`none` = 去掉默认规则） |
| `--exclude a,b` | 这些路径在服务器上完全看不到（读写都不行），比如 `secrets` |
| `--no-watch` | 不推送本地改动，服务器退回“属性只信任 1 秒” |
| `--no-save` | 不记住这次的设置 |
| `--forget` | 忘掉这个目录记住的设置，然后退出 |

这台电脑的身份在 `~/.rfs/endpoint.key`（iroh）或 `~/.rfs/client-cert.der`、`client-key.der`（直连），第一次运行时生成，不要拷给别人。
设置按目录保存在 `~/.rfs/provider/`。状态（已处理的写序号）和冲突文件（`conflicts/`）默认放在 `~/.rfs/`，不能放在项目目录里。
本地执行的命令会带上环境变量 `RFS_EXEC=1`，脚本可以据此判断自己是不是被服务器调起的。

## 4. rfs-run（服务器上的命令代理，合并在 rfs-mounter 里）

平时不用直接调用：钩子、代理和 `command_not_found` 会自动把挂载目录里的命令交给它。
下面的 `rfs-run` 都可以写成 `rfs-mounter run`（PATH 里还没有 rfs-run 时用这个，比如 `rfs-mounter run doctor`）。

```
rfs-run setup [选项]        # 设置（通常由 rfs-mounter 自动完成，可重复运行）
rfs-run remove [--dir 目录] # 撤销设置（保留命令历史；rfs-mounter 也不再自动设置，手动 setup 可恢复）
rfs-run doctor              # 检查：socket/管道、钩子环境变量、PATH、当前目录是否在挂载里
rfs-run history [条数]      # 最近的命令（L = 在你的电脑上执行，S = 在挂载目录里但留在服务器上执行）
rfs-run again [序号]        # 重新运行一条（不给 = 最后一条，-2 = 倒数第二条），在记录时的目录里运行
rfs-run [--] <命令> [参数]  # 显式交给你的电脑执行；Windows 上挂载盘里的程序用这个：rfs-run .\app.exe
```

`setup` 的选项：

| 选项 | 说明 |
| --- | --- |
| `--mount-root 目录` | 挂载根目录（rfs-mounter 运行时可省略，会自动读取） |
| `--dir 目录` | 代理目录；默认普通用户 `~/.rfs/bin`，root 用 `/usr/local/bin`，Windows `%USERPROFILE%\.rfs\bin` |
| `--hook` / `--no-hook` | 是否启用钩子（Linux 默认启用；macOS 默认不启用，Homebrew 的 bash/zsh 可以打开） |
| `--proxies` | 额外建立一批常用命令的代理（cargo、npm、python……） |
| `--add a,b` / `--only a,b` | 追加代理 / 只建这些代理 |
| `--no-rc`（Windows `--no-path`） | 不修改 shell 配置 / PATH |
| `--auto` | 内容没变就什么都不做（rfs-mounter 自动设置时用） |

## 5. 日志

| 程序 | 输出到哪里 | 调整 |
| --- | --- | --- |
| rfs-mounter | 终端（stderr）**和**文件 `~/.rfs-mounter/rfs-mounter.log`（追加写） | `RFS_LOG=debug`、`trace`、`warn`、`error`（默认 info）；`RFS_LOG_FILE=路径` 换文件位置 |
| rfs-provider | 终端（stderr） | `RFS_LOG=debug` 等，同上；要存文件：`rfs-provider … 2>&1 \| tee provider.log` |
| rfs-run | 不写日志；出错信息以 `rfs:` 开头打在 stderr | 查链路用 `rfs-run doctor`；看执行记录用 `rfs-run history` |
| rfs-run setup（自动） | 输出逐行写进 rfs-mounter 的日志，行首是 `rfs-run setup:` | — |

常见用法：

```bash
RFS_LOG=debug rfs-mounter                 # 排查挂载问题：每个 FUSE 请求一行，卡住时最后一行就是出事的请求
tail -f ~/.rfs-mounter/rfs-mounter.log    # 另开终端看服务器日志
grep -E "WARN|ERROR" ~/.rfs-mounter/rfs-mounter.log
RFS_LOG=debug rfs-provider 2>&1 | tee provider.log
```

日志里值得留意的几类信息：`provider connected` / `connection lost`（连接）、`rfs-run setup:`（自动设置的结果）、
`本地命令的代理：新增 … 删除 …`（macOS / Windows 的代理）、`进程 X（pid N）… 没有加载 rfs 钩子`（Linux：这个进程要重启）。

## 6. 环境变量速查

**rfs-mounter**

| 变量 | 默认 | 作用 |
| --- | --- | --- |
| `RFS_LOG` / `RFS_LOG_FILE` | info / `~/.rfs-mounter/rfs-mounter.log` | 日志级别 / 日志文件 |
| `RFS_PUBLIC_HOST` | 自动检测 | 同 `--public-host` |
| `HTTPS_PROXY` / `NO_PROXY` | — | 有代理时 iroh 经代理连中继（两端都一样）；自建中继的地址在 `NO_PROXY` 里（如内网地址、`127.0.0.1`）就不经代理 |
| `RFS_IDENTITY_DIR` | `~/.rfs-mounter` | 身份（`endpoint.key`、`cert.der` / `key.der`）和配对记录的目录。删掉身份文件重启会换身份，之前的连接码作废 |
| `RFS_OWNER` | 见 `--owner` | 挂载点默认的主人 |
| `RFS_MOUNT_AT` | `auto` | 同 `--mount-at` |
| `RFS_SAME_PATH_ROOTS` | `/Users:/home` | 同路径时允许新建目录的根（冒号分隔）；主人自己的目录里总是可以 |
| `RFS_ALLOW` | 不限制 | 名字白名单，例如 `alice,bob` |
| `RFS_MAX_MOUNTS` | 16 | 名字数量上限 |
| `RFS_CACHE_MB` | 256 | 每个名字的块缓存上限（MB） |
| `RFS_ATTR_TTL` | 60 | 本地端推送开着时，属性和目录列表可信任的秒数（推送没开时固定 1 秒） |
| `RFS_QUIC_IW` | 1048576 | QUIC 初始拥塞窗口（字节，两端都读）；`0` 用库默认值（约 12 KB），高延迟下每次写入会多等一个往返 |
| `RFS_QUIC_REORDER_T` | 1.5 | QUIC 判丢包的时间阈值（往返的倍数，两端都读）；按包数判丢包的阈值 `RFS_QUIC_REORDER` 默认 1000，最小 3 |
| `RFS_ALLOW_OTHER` | 不开 | macOS：允许其他用户访问挂载点 |
| `RFS_MOUNT_OPTS` | — | macOS：额外的挂载选项（逗号分隔，试验用） |
| `RFS_EXEC_SOCK` / `RFS_EXEC_SOCK_MODE` | `/tmp/rfs-exec-<uid>.sock` / `600` | 命令转发 socket 的路径和权限（root 运行、别的用户用时设 `666`）。旁边的 `<socket>.mounts` 是当前所有挂载点的清单，钩子用它认出同路径的挂载 |
| `RFS_EXEC_PIPE` | `\\.\pipe\rfs-exec-<用户名>` | Windows：命令转发的命名管道 |
| `RFS_EXEC_STRICT` | 关 | `1`：挂载目录里本该在本地执行的命令，本地端不可用时报错，不退回服务器 |
| `RFS_SERVER_ONLY` | — | 追加“只在服务器上运行”的命令 |
| `RFS_AUTO_SETUP` | 开 | `0`：不自动运行 `rfs-mounter run setup` |
| `RFS_HOOK_WATCH` | 开 | Linux：`0` 关闭“没加载钩子的进程”提醒 |
| `RFS_SHIM_DIR` | `~/.rfs/bin` | macOS / Windows：代理目录 |
| `RFS_SHIM_FORCE` | — | macOS：给系统目录里的这些命令也生成代理（如 `git,python3`） |
| `RFS_NO_PROXIES` | — | macOS / Windows：不生成代理 |

**rfs-provider**：`RFS_LOG`（日志级别）、`RFS_NAME`（同 `--name`）、`RFS_MOUNT_AT`（同 `--mount-at`）、`RFS_PIN`（同 `--pin`，直连方式）、`RFS_QUIC_IW`、`RFS_QUIC_REORDER_T`（同上）。
`RFS_TEST_RELAY_ONLY=1` 只用于测试：强制只走中继，不打洞。

**服务器上的 rfs-run 和 shell**

| 变量 | 作用 |
| --- | --- |
| `RFS_RUN_BYPASS=1` | 这条命令强制在服务器上运行 |
| `RFS_HOOK_DISABLE=1` | 暂时关掉钩子（Linux / macOS） |
| `RFS_HOOK_SKIP=a,b` | 这些命令永远不拦截 |
| `RFS_RUN_ENV=A,B` | 额外把这些环境变量传给本地命令（本地端还要 `--exec-env` 放行） |
| `RFS_HISTORY=0` / `RFS_HISTORY_FILE` | 关闭命令历史 / 历史文件位置（默认 `~/.rfs/history`） |
| `RFS_HISTORY_IMPORT` | shell 启动时放进历史的条数，默认 20 |
| `RFS_EXEC_SOCK` / `RFS_EXEC_PIPE` | 与 rfs-mounter 不一致时，指定同一个 socket / 管道 |
| `RFS_HOOK_ROOT`、`RFS_RUN_BIN`、`LD_PRELOAD`、`RFS_SHELL_REEXEC` | 由 setup 写进 shell 配置，内部使用，不需要手动设置 |

**构建（scripts/build.sh）**：`RFS_MACOS_FUSE=fuse-t|macfuse`、`RFS_INSTALL_DEPS=1`（用 brew 补装依赖）、
`RFS_ALLOW_MISSING_MOUNTER=1`（macOS 先跳过 mounter）、`RFS_REQUIRE_WINDOWS_MOUNTER=0|1`、`RUST_IMAGE`（Linux 编译用的镜像）。

## 7. 常见问题

| 现象 | 处理 |
| --- | --- |
| 本地端连不上（iroh） | 看服务器日志里有没有“已连上中继”；公司网络封了 UDP 和中继时，可以自建中继（`--relay https://…`） |
| 本地端连不上（`-q` 直连） | 服务器放行 **UDP** 端口；SSH 端口转发（TCP）代替不了 |
| “还没有和服务器配对” | 在服务器上 `rfs-mounter pair`，把打印的那一行在你的电脑上运行一次 |
| “配对口令无效或已经用过” / “已过期” | 连接码只能用一次、默认 10 分钟内有效：`rfs-mounter pair` 拿新的 |
| “名字已经配给了另一台电脑” | 换个名字（`--name`），或在服务器上 `rfs-mounter unpair <名字>` 后重新配对 |
| 服务器上别的账号访问挂载点报“权限不够” | 设计如此：只有挂载点的主人（`--owner`）和 root 能访问 |
| 命令还是在服务器上跑 | `rfs-run doctor`；确认本地端带了 `--exec`；在新终端里重启 Claude Code；Linux 上看日志里的“没有加载 rfs 钩子”提醒 |
| 想确保一定在本地跑 | 服务器上 `RFS_EXEC_STRICT=1 rfs-mounter` |
| `Transport endpoint is not connected` | 上次异常退出的残留挂载：`fusermount3 -u <挂载点>` |
| 写入报 `ESTALE` | 你在本地改过这个文件；被拒的内容在原文件旁边的 `文件名.rfs-conflict-时间`（`~/.rfs/conflicts/` 另有一份） |
| 自动设置没生效 | 看 rfs-mounter 日志里的 `rfs-run setup:` 行；运行过 `rfs-run remove` 的话要手动 `rfs-mounter run setup` |
