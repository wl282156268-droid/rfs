#!/usr/bin/env bash
# ============================================================================
# bench-cold-read.sh —— 冷读的耗时与 RPC 次数，按文件大小分组
#
# 每个样本都是一个新文件（唯一名字），所以块缓存一定是冷的。
# RPC 次数来自挂载端 debug 日志中的 "read rpc" 行，每行对应一次发给本地端的 Read 请求。
#
# 用法（项目根目录）：
#   docker rm -f rfs-test 2>/dev/null
#   docker run --name rfs-test --privileged --device /dev/fuse \
#     -v "$PWD":/src -v rfs-linux-target:/src/target \
#     -v "$PWD/scripts/bench-cold-read.sh":/x.sh:ro -w /src rust:1 bash /x.sh
# 容器固定命名为 rfs-test（不加 --rm），结束后用 docker logs rfs-test 查看。
# 可选环境变量：N=重复次数（默认 5）
#
# 注意：所有网络都是 lo 上用 tc netem 模拟的，不代表真实跨机器网络。
#       netem 作用于 lo 上的每个包，RTT 大约增加 2×delay。
# ============================================================================

set -u
export DEBIAN_FRONTEND=noninteractive
apt-get update -qq >/dev/null 2>&1; apt-get install -y -qq fuse3 libfuse3-dev pkg-config iproute2 >/dev/null 2>&1
. "$(dirname "$0")/lib-rfs.sh"
cargo build --release -p rfs-mounter -p rfs-provider 2>&1 | grep -E "^error|Finished"
N=${N:-5}
now(){ date +%s%3N; }
# med / min / max 从标准输入读数字
med(){ sort -n | awk '{a[NR]=$1} END{if(NR) print a[int((NR+1)/2)]; else print "NA"}'; }
mn(){ sort -n | head -1; }
mx(){ sort -n | tail -1; }

rm -rf /tmp/export /tmp/state; mkdir -p /tmp/export /tmp/state /mnt/rfs
rm -rf "$RFS_IDENTITY_DIR"; RUST_LOG=rfs_mounter=debug $MOUNTER $MFLAGS 127.0.0.1:7000 /mnt > /tmp/m.log 2>&1 & MPID=$!; wait_mounter; CODE=$(pair_code)
$PROVIDER "$CODE" /tmp/export /tmp/state --name rfs > /tmp/p.log 2>&1 & PPID2=$!; sleep 3

echo "fuse max_write: $(sed 's/\x1b\[[0-9;]*m//g' /tmp/m.log | grep -o 'fuse max_write set to [0-9]*')"
echo "scenario,size,run,ms,rpcs,bytes"

SIZES="64k 1M 8M 100M"
for scen in lo delay20; do
  if [ "$scen" = delay20 ]; then tc qdisc replace dev lo root netem delay 20ms; else tc qdisc del dev lo root 2>/dev/null; fi
  for sz in $SIZES; do
    src=/tmp/src_$sz.bin
    [ -f "$src" ] || dd if=/dev/urandom of="$src" bs=1M count=0 status=none
    case $sz in 64k) dd if=/dev/urandom of="$src" bs=1024 count=64 status=none;; 1M) dd if=/dev/urandom of="$src" bs=1M count=1 status=none;; 8M) dd if=/dev/urandom of="$src" bs=1M count=8 status=none;; 100M) dd if=/dev/urandom of="$src" bs=1M count=100 status=none;; esac
    for r in $(seq 1 $N); do
      name=c_${scen}_${sz}_${r}_$$.bin
      cp "$src" /tmp/export/$name
      sleep 1
      mark=$(wc -l < /tmp/m.log)
      t0=$(now); dd if=/mnt/rfs/$name of=/dev/null bs=128k status=none; t=$(( $(now)-t0 ))
      new=$(tail -n +$((mark+1)) /tmp/m.log | sed 's/\x1b\[[0-9;]*m//g')
      rpcs=$(printf '%s\n' "$new" | grep -c "read rpc")
      bytes=$(printf '%s\n' "$new" | grep -o 'len=[0-9]*' | cut -d= -f2 | awk '{s+=$1} END{print s+0}')
      echo "$scen,$sz,$r,$t,$rpcs,$bytes"
      rm -f /tmp/export/$name
    done
  done
done
tc qdisc del dev lo root 2>/dev/null
echo "--- mounter timeouts/reconnects:"; sed 's/\x1b\[[0-9;]*m//g' /tmp/m.log | grep -c -E "lost|timed out"
kill -INT $PPID2; sleep 1; kill -INT $MPID; sleep 2
