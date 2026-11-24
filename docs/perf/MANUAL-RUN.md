# rfs 手动运行手册

本文档说明如何手动启动 rfs 的两个程序：`rfs-provider`（服务端，导出目录）和 `rfs-mounter`（客户端，FUSE 挂载）。所有命令均为手动执行，不依赖测试脚本。

## 1. 组件与参数

| 程序 | 运行位置 | 作用 | 参数 |
|---|---|---|---|
| `rfs-provider` | 服务端（导出文件所在机器） | 把 `<导出目录>` 提供给客户端 | `rfs-provider <监听地址:端口> <导出目录> [state 目录]` |
| `rfs-mounter` | 客户端（要挂载的机器，Linux） | 通过 FUSE 把远端目录挂到本地 | `rfs-mounter <本地监听地址:端口> <挂载点>` |

环境变量：

- `RFS_CACHE_MB`（仅 mounter）：块缓存上限，单位 MB，默认 256。内存小的机器设为 32–64。
- `RUST_LOG`：日志级别，例如 `rfs_mounter=info` 或 `rfs_mounter=debug`。debug 会打印每次 `read rpc`。

注意：

- 启动顺序：先启动 mounter，再启动 provider（mounter 会等待 provider 连上）。
- `state` 目录保存冲突副本（`state/conflicts/`），不要和导出目录混用。
- 客户端需要 `/dev/fuse` 和 `fusermount3`（Alpine 上为 `apk add fuse3`）。
- 关闭时先停 provider，再停 mounter，最后卸载挂载点。

## 2. 服务器端（provider 所在机器）

以测试环境为例，服务器为 `47.251.90.60`，用户 `alpine`，工作目录 `~/rfs-test`。

### 2.1 准备目录

```sh
cd ~/rfs-test
mkdir -p export state
```

`export/` 是要共享的目录，`state/` 保存状态与冲突副本。

### 2.2 启动 provider

```sh
cd ~/rfs-test
./bin/rfs-provider 127.0.0.1:7000 ~/rfs-test/export ~/rfs-test/state > p.log 2>&1 &
```

监听地址为 `127.0.0.1:7000`（与客户端同机的 loopback 测试）。如果客户端在另一台机器，需要改为可被访问的地址，并确保 UDP 端口开放（QUIC）。

### 2.3 检查 provider 是否在运行

```sh
ps -eo pid,args | grep "[r]fs-provider"
tail -5 ~/rfs-test/p.log
```

## 3. 客户端（mounter 所在机器）

这里的客户端就是服务器上运行的 mounter（loopback 测试）。如果你有另一台 Linux 机器作为客户端，把地址换成 provider 所在机器的地址即可。

### 3.1 准备挂载点

```sh
mkdir -p ~/rfs-test/mnt
```

### 3.2 启动 mounter

```sh
cd ~/rfs-test
RFS_CACHE_MB=32 RUST_LOG=rfs_mounter=info ./bin/rfs-mounter 127.0.0.1:7000 ~/rfs-test/mnt > m.log 2>&1 &
```

注意：`rfs-mounter` 的第一个参数是 **provider 的地址**（它要连上的地址），第二个参数是挂载点。如果 mounter 与 provider 在不同机器，这里要写 provider 的地址。

确认缓存上限已生效：

```sh
grep "block cache limit" ~/rfs-test/m.log
# 应输出：block cache limit 32 MB
```

### 3.3 检查挂载

```sh
grep rfs /proc/mounts
ls ~/rfs-test/mnt
```

## 4. 服务器本地验证

在挂载点上写一个文件，并确认导出端内容一致：

```sh
echo "hello" > ~/rfs-test/mnt/hello.txt
sleep 1
cat ~/rfs-test/export/hello.txt   # 应输出 hello
```

## 5. 停止

顺序：先 provider，再 mounter，最后卸载。

```sh
pkill -f "^/home/alpine/rfs-test/bin/rfs-provider"
pkill -f "^/home/alpine/rfs-test/bin/rfs-mounter"
sleep 2
fusermount3 -u ~/rfs-test/mnt
```

清理测试数据（可选）：

```sh
rm -rf ~/rfs-test/export ~/rfs-test/state ~/rfs-test/mnt
```

## 6. 常见问题

- **挂载点是 `Transport endpoint is not connected`**：mounter 已退出但挂载仍存在，执行 `fusermount3 -u <挂载点>` 后重启 mounter。
- **写入返回 `Stale file handle`（ESTALE）**：远端写入被拒绝，这是冲突保护的正常行为。被拒的数据在 `state/conflicts/`。
- **provider 日志反复出现 `session ended: timed out`**：说明没有 mounter 连上，属于正常等待。
- **挂载后读大文件很慢或停住**：先看 `m.log` 中 `read rpc` 是否持续出现（需 `RUST_LOG=rfs_mounter=debug`）。已知并发冷读在 2026-11-24 的测试中出现过卡住，尚未查明原因。
