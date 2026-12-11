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
