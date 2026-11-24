# 交接文档：rfs 性能与部署（新会话用）

> 不含任何密码或私钥内容。密钥位置只写路径。

## 1. 目标与优先级

1. **稳定性第一，性能第二**，两者都要做到最好。
2. 直写语义保留：每次 write 返回前，本地端必须已确认。不引入异步回写或缓冲。
3. 小文件元数据批量化：未经测量与明确同意，不改。
4. 所有结论要有数据（改动前后、重复次数、中位数、范围）。lo + netem 结果必须标注"不代表真实网络"。
5. 报告位置：`docs/perf/write-read-report.md`（基线已写，需追加新阶段数据）。
6. 用户希望自己决定的事情少问：能判断的直接做，结果里说明选择。

## 2. 当前代码状态（未提交）

HEAD：`20b9673`。以下改动**尚未提交，未在 Linux 上编译**：

- `rfs-mounter/src/fusefs.rs`
  - 新增 `debug!("read rpc ...")` 行，用于统计 RPC 次数（bench 脚本依赖它）。
  - 新增读取预读策略：`SMALL_FILE_BLOCKS=64`（≤8MB 整文件一次取回）、`RA_START=2`、`RA_MAX=64`（顺序读时翻倍）。
  - `Core` 新增 `ra: Mutex<LruCache<String,(u64,u64)>>`，`reset_caches` 同时清空它。
  - 读取循环改为：`fetch_end = max(start+ra-1, last).min(last_block_of_file)`，遇到已缓存块即停止，避免重复拉取。
  - **风险点**：`RA_MAX * BLOCK` 必须 ≤ `rfs_proto::MAX_READ`（8MB）。当前 64×128KB = 8MB，刚好等于上限。
- `scripts/bench-cold-read.sh`（新增，未提交）。
- `docs/`（新增，未提交）：`docs/perf/write-read-report.md`、本文件。

**下一步必须先做**：在 Linux 容器里 `cargo build` 并跑 `scripts/verify-conflicts.sh`、`scripts/net-perf.sh`，全部通过后才能提交。

## 3. 已有测量数据（摘要，详见报告）

- 基线 `diag-write-latency.sh` 5 次中位数（HEAD 20b9673）：loss0 bs=1M 39ms；loss5% bs=1M 24128ms；delay50 bs=128k 39105ms。
- 基线 `net-perf.sh`：PASS=13 FAIL=0（单次）。
- 冷读（改动前，lo / delay20，5 次中位数）：
  - 1M：lo 18ms / 4 RPC；delay20 499ms / 4 RPC
  - 8M：lo 62ms / 32 RPC；delay20 1489ms / 32 RPC
  - 100M：lo 556ms / 400 RPC；delay20 17084ms / 400 RPC
  - 结论：RPC 太碎（每次 384KB 串行），且发出字节是文件大小的 1.25–2 倍（重复拉取）。
- 改动后的冷读数据**还没有测**。需要重跑 `bench-cold-read.sh`，与上表对比。

## 4. 测试环境

### 本地（macOS）
- Docker 可用。Linux 测试用：
  ```sh
  docker volume create rfs-linux-target
  docker rm -f rfs-test 2>/dev/null
  docker run --name rfs-test --privileged --device /dev/fuse \
    -v "$PWD":/src -v rfs-linux-target:/src/target \
    -v "$PWD/scripts/<脚本>.sh":/x.sh:ro -w /src rust:1 bash /x.sh
  ```
- **容器名固定为 `rfs-test`**（不加 `--rm`，每次启动前 `docker rm -f rfs-test`）。取日志用 `docker logs rfs-test`，不要用随机名字。
- 这是本地 Linux 模拟，**不是真实服务器**。

### 远程服务器（用户提供，真实环境）
- 地址：`47.251.90.60`，用户 `alpine`，SSH 密钥：`~/.ssh/rfs_alpine.pem`（权限 600，来自用户附件 `ai.pem`）。
- 系统：Alpine 3.20.2，内核 6.6.41-virt，x86_64，2 核。
- 内存：总 431MB，可用约 286MB，**无 swap**。缓存上限需降到约 32–64MB。
- 磁盘：`/` 955MB，已用 823MB，**剩余 86MB**。不能放 Docker 镜像，二进制必须小。
- Docker：有，但用户 `alpine` 无 docker.sock 权限（root:docker）。
- sudo：无。有 `doas`（wheel 组）。
- FUSE：**无 `/dev/fuse`，未装 `fuse3`，无 `fusermount3`**。挂载暂时不可能。
- 提权：用户给了 root 密码（**不记录在此文件**，需要时向用户重新索取，或使用用户已提供的方式）。
  - 2026-11-24 尝试 `doas` 安装 fuse3 两次，均被自动安全分类器阻止。
  - 因此**尚未提权，服务器未被修改**。
  - 下一步：让用户在服务器上手动执行 `apk add fuse3`，并确认 `/dev/fuse` 存在；或让用户明确确认是否允许我通过 doas 执行。
  - 注意：之前把密码放在命令行里，可能残留在远程 shell history 中，建议用户事后修改密码。

## 5. 部署方案（已确定方向）

- Alpine 上**直接运行 musl 静态二进制，不用 Docker**（磁盘与内存都不够）。
- 交叉编译：`rustup target add x86_64-unknown-linux-musl`，或用 `rust:alpine` 容器构建。
- 运行时依赖：`apk add fuse3`（提供 `fusermount3`），需要 `/dev/fuse`。
- 需要的系统条件：入站 **UDP** 端口（默认 7000，QUIC）；FUSE 挂载权限。
- 缓存上限目前是常量 `CAP_BYTES = 256MB`（`rfs-mounter/src/cache.rs`）。需要改为可配置，服务器上设为 32–64MB。**这一步尚未做。**

## 6. 待办（按顺序）

1. [ ] 在 Linux 容器里编译当前未提交的 `fusefs.rs`，修复错误。
2. [ ] 跑 `verify-conflicts.sh` 与 `net-perf.sh`，全部通过。
3. [ ] 重跑 `bench-cold-read.sh`（lo 与 delay20，5 次），与改动前对比，写入报告。
4. [ ] 把 `CAP_BYTES` 改为可配置（环境变量或参数），默认保持 256MB。
5. [ ] 交叉编译 musl 版 `rfs-mounter`、`rfs-provider`，检查 stripped 大小（需小于 86MB 余量，理想几 MB）。
6. [ ] 在本地 `rust:alpine` 容器里跑 net-perf 子集，确认 musl 版挂载与读写正常。
7. [ ] 等用户完成服务器上的 `apk add fuse3` 与 `/dev/fuse` 确认（或获得提权授权）。
8. [ ] 上传二进制（校验 sha256），在服务器上跑功能测试与断线测试，记录数据。
9. [ ] 写流水线化：只在数据证明有收益、且稳定性全部通过后才实施（见报告第 5 节）。
10. [ ] 提交：每个提交说明测量依据，报告追加对应数据。`.DS_Store` 不提交。

## 7. 收尾事项

- 测试结束后，建议用户删除服务器上 `alpine` 用户的 `authorized_keys` 中我使用的密钥（如果有添加），或轮换密钥。
- 服务器 root 密码曾在对话中出现过，已视为泄露，建议用户尽快修改。文档中不记录密码。
- 本机 `~/.ssh/rfs_alpine.pem` 测试结束后删除。

## 8. 给新会话的指令

- 先读本文件与 `docs/perf/write-read-report.md`，再看 `git status`。
- 不要假设 fuse3 已安装或 `/dev/fuse` 存在，先用只读命令确认。
- 不要自行尝试绕过安全分类器或换方式提权。提权需要用户明确授权。
