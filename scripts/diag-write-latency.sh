#!/usr/bin/env bash
# ============================================================================
# diag-write-latency.sh —— 诊断挂载端写入耗时（丢包 / 延迟 / 块大小 的影响）
#
# 用途
#   量化“经由 rfs 挂载写 5MB 文件”在不同网络条件下的耗时，定位写入慢的瓶颈。
#   例如：丢包 5% 时 5MB 写入曾耗时 217 秒，本脚本用来比较不同 dd 块大小、
#   不同丢包率下的耗时，判断是 QUIC 重传还是每次写请求的超时重试导致。
#
# 工作原理
#   1. 在容器里编译 rfs-mounter 和 rfs-provider（release）。
#   2. 本机回环 127.0.0.1:7000 上启动 mounter（挂载到 /mnt/rfs），
#      再启动 provider 导出 /tmp/export。
#   3. 用 tc netem 给 lo 接口加上丢包和延迟，用 dd 以不同块大小写 5MB，计时。
#   4. 每组结束后删除 netem 规则；最后统计日志里的超时/断线次数。
#
# 运行环境要求
#   - 必须在 Linux 容器里运行：需要 FUSE（/dev/fuse）和 tc（iproute2）。
#     macOS 本机无法运行，因为 rfs-mounter 只能在 Linux 上挂载 FUSE。
#   - 容器需要 --privileged（tc 和挂载都需要），并映射 /dev/fuse。
#   - 会自动安装 fuse3、libfuse3-dev、pkg-config、iproute2（需要联网）。
#   - 首次编译需要几分钟；丢包场景下单组可能很慢（这正是要测的现象），
#     整个脚本可能运行 10 分钟以上。
#
# 使用方法（在项目根目录执行）
#   docker rm -f rfs-test 2>/dev/null
#   docker run --name rfs-test --privileged --device /dev/fuse \
#     -v "$PWD":/src \
#     -v "$PWD/scripts/diag-write-latency.sh":/d.sh:ro \
#     -w /src rust:1 bash /d.sh
#
#   注意：脚本通过只读挂载传入容器（/d.sh），不要放在 /src 下直接执行宿主机路径。
#
# 输出说明
#   - "fuse max_write"：内核 FUSE 单次写入上限（字节），用于解释块大小的影响。
#   - 每行 "<场景> bs=<块大小> : <毫秒>"：该组写 5MB 的总耗时。
#   - 最后一行 "mounter timeouts/reconnects"：挂载端日志中出现 lost/timed out 的次数，
#     非零表示期间发生了请求超时或连接断开。
#
# 注意事项
#   - 所有网络都是 lo 上模拟的，不代表真实跨机器网络。
#   - 脚本退出前会尝试停止 provider 和 mounter，但若中途被强制中断，
#     挂载点可能残留，需手动执行 fusermount3 -u /mnt/rfs（在容器内）。
#   - 临时文件位于容器内 /tmp。容器固定命名为 rfs-test，不加 --rm；结束后用 docker logs rfs-test 查看，
#     下次运行前 docker rm -f rfs-test 清理。
# ============================================================================

set -u
export DEBIAN_FRONTEND=noninteractive
apt-get update -qq >/dev/null 2>&1; apt-get install -y -qq fuse3 libfuse3-dev pkg-config iproute2 >/dev/null 2>&1
. "$(dirname "$0")/lib-rfs.sh"
cargo build --release -p rfs-mounter -p rfs-provider 2>&1 | grep -E "^error|Finished"
now(){ date +%s%3N; }
rm -rf /tmp/export /tmp/state; mkdir -p /tmp/export /tmp/state /mnt/rfs
rm -rf "$RFS_IDENTITY_DIR"; $MOUNTER $MFLAGS 127.0.0.1:7000 /mnt > /tmp/m.log 2>&1 & MPID=$!; wait_mounter; CODE=$(pair_code)
$PROVIDER "$CODE" /tmp/export /tmp/state --name rfs > /tmp/p.log 2>&1 & PPID2=$!; sleep 3
sleep 1; echo "fuse max_write (from mounter log):"; sed 's/\x1b\[[0-9;]*m//g' /tmp/m.log | grep -o "fuse max_write set to [0-9]*" | sed 's/^/  /'
dd if=/dev/urandom of=/tmp/d5.bin bs=1M count=5 status=none

# run <场景名> <dd块大小> <netem 参数...>：设置网络条件，写 5MB，输出耗时，然后清除规则
run(){ label=$1; bs=$2; shift 2
  tc qdisc replace dev lo root netem "$@"
  t0=$(now); dd if=/tmp/d5.bin of=/mnt/rfs/t_$RANDOM.bin bs=$bs status=none; t=$(( $(now)-t0 ))
  tc qdisc del dev lo root 2>/dev/null
  echo "$label bs=$bs : ${t} ms"
}
run "loss0  " 1M  delay 0ms
run "loss0  " 128k delay 0ms
run "loss5% " 1M  loss 5% delay 50ms 10ms
run "loss5% " 128k loss 5% delay 50ms 10ms
run "delay50 " 128k delay 50ms 10ms
run "loss1% " 128k loss 1% delay 50ms 10ms
echo "--- mounter timeouts/reconnects during tests:"; sed 's/\x1b\[[0-9;]*m//g' /tmp/m.log | grep -c -E "lost|timed out"
kill -INT $PPID2; sleep 1; kill -INT $MPID; sleep 2
