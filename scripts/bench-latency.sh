#!/usr/bin/env bash
# scripts/bench-latency.sh —— 在模拟的网络延迟下测 rfs 的冷读、目录扫描、git status 和写入耗时。
#
# 本机没有 tc netem 时也能跑：网络延迟由 scripts/udp-delay.rs（测试用的 UDP 延迟代理）模拟，
# 本地端经代理连服务器，每个方向的每个包都延迟 DELAY 毫秒（往返增加 2×DELAY）。不代表真实跨机器网络。
# DELAY 不为 0 时本地端放进单独的网络命名空间（rfst，veth 10.77.0.2 ↔ 10.77.0.1），服务器只监听 127.0.0.1，
# 本地端只能经代理到达服务器：否则 iroh 会自己找到不经代理的直连路径。
#
# 用法（root，项目根目录，先 cargo build --release）：
#   DELAY=20 RFS_TEST_MODE=quic bash scripts/bench-latency.sh
#   DELAY=20 RFS_TEST_MODE=iroh CODEFIX=/path/to/codefix bash scripts/bench-latency.sh
#     iroh 方式的连接码里是服务器的真实地址；CODEFIX 是一个把连接码里的地址换成代理地址的小工具
#     （参数：<连接码> <地址>，输出新连接码；用 rfs_proto::decode_code / encode_code 几行就能写）。
#   REPS=3（每项重复次数）  OUT=结果文件（追加 TSV：模式 延迟 项目 毫秒）
#   ONLY=cold,scan,visible,write（只测其中几组，默认全测）  COLD_SIZES="1 8"（冷读哪几种大小，MB）
set -u
. "$(dirname "$0")/lib-rfs.sh"
need_fuse
DELAY=${DELAY:-0}   # 单向延迟毫秒；JITTER=毫秒：每个包的延迟在 DELAY±JITTER 之间随机（会乱序，类似 netem）；LOSS=丢包百分比
REPS=${REPS:-3}
OUT=${OUT:-/tmp/bench-latency.tsv}
W=/tmp/bl; PORT=7311; PROXY=7312
pkill -f "rfs-mounter.*$W" 2>/dev/null; pkill -f "rfs-provider.*$W" 2>/dev/null; pkill -f "udp-delay $PROXY" 2>/dev/null
sleep 0.5; unmount_under $W/mnt 2>/dev/null
rm -rf $W; mkdir -p $W/exp $W/mnt $W/state
export RFS_IDENTITY_DIR=$W/id

want(){ [ -z "${ONLY:-}" ] || [[ ",$ONLY," == *",$1,"* ]]; }
ms(){ echo $(( ($(date +%s%N) - $1) / 1000000 )); }
rec(){ printf '%s\t%s\t%s\t%s\n' "$RFS_TEST_MODE" "$DELAY" "$1" "$2" | tee -a "$OUT"; }

# ---- 测试数据：大文件若干份（每份只冷读一次）、一个像代码仓库的目录树 ----
want cold && for r in $(seq $REPS); do
  for s in ${COLD_SIZES:-1 8 100}; do head -c ${s}M /dev/urandom > $W/exp/f${s}M.$r; done
done
mkdir -p $W/exp/repo && (
  cd $W/exp/repo && git init -q && git config user.email t@t && git config user.name t
  for d in $(seq 60); do
    mkdir -p src/m$d/sub
    for f in $(seq 25); do echo "fn f$f() { /* $d */ }" > src/m$d/f$f.rs; done
    for f in $(seq 10); do echo "x$f" > src/m$d/sub/g$f.txt; done
  done
  mkdir -p target/debug/deps && for f in $(seq 300); do echo o > target/debug/deps/o$f.o; done
  echo target/ > .gitignore
  # 隔 2 秒再提交：否则文件和索引在同一时刻写成，git 认为它们“可能改过”（racy），第一次 status 要把每个文件都读一遍，
  # 这和网络无关，真实仓库里很少见
  sleep 2
  git add -A && git commit -qm init
)
git config --global --add safe.directory '*' 2>/dev/null

rustc -O "$REPO/scripts/udp-delay.rs" -o /tmp/udp-delay 2>/dev/null || { echo "编译 udp-delay 失败"; exit 1; }
NS=""
if [ "$DELAY" != 0 ]; then
  # 机器重启后命名空间的名字可能还在、但已经失效：先删掉
  ip netns exec rfst true 2>/dev/null || ip netns del rfst 2>/dev/null
  if ! ip netns exec rfst ip link show veth-p >/dev/null 2>&1; then
    ip link del veth-h 2>/dev/null; ip netns del rfst 2>/dev/null
    ip netns add rfst && ip link add veth-h type veth peer name veth-p && ip link set veth-p netns rfst &&
    ip addr add 10.77.0.1/24 dev veth-h && ip link set veth-h up &&
    ip netns exec rfst ip addr add 10.77.0.2/24 dev veth-p && ip netns exec rfst ip link set veth-p up &&
    ip netns exec rfst ip link set lo up || { echo "建网络命名空间失败（需要 root 和 iproute2）"; exit 2; }
  fi
  NS="ip netns exec rfst"
fi
"$MOUNTER" $MFLAGS 127.0.0.1:$PORT $W/mnt > $W/m.log 2>&1 &
code=$(pair_code --name b) || { cat $W/m.log; exit 1; }
if [ "$DELAY" != 0 ]; then
  /tmp/udp-delay $PROXY 127.0.0.1:$PORT "$DELAY" "${LOSS:-0}" "${JITTER:-0}" > /dev/null 2>&1 &
  if [ "$RFS_TEST_MODE" = quic ]; then
    code=$(echo "$code" | sed "s#rfs://\([^@]*@\)\?[^/:\#]*:$PORT#rfs://\110.77.0.1:$PROXY#")
  else
    [ -n "${CODEFIX:-}" ] || { echo "iroh 方式加延迟需要 CODEFIX"; exit 2; }
    code=$("$CODEFIX" "$code" 10.77.0.1:$PROXY)
  fi
fi
$NS "$PROVIDER" "$code" $W/exp $W/state --name b --no-save > $W/p.log 2>&1 &
for _ in $(seq 200); do [ -d $W/mnt/b/repo ] && break; sleep 0.1; done
[ -d $W/mnt/b/repo ] || { echo "挂载没有出现"; tail -20 $W/m.log $W/p.log; exit 1; }
sleep 1
M=$W/mnt/b

# ---- 冷读 ----
want cold && for r in $(seq $REPS); do
  for s in ${COLD_SIZES:-1 8 100}; do
    t=$(date +%s%N); cat $M/f${s}M.$r > /dev/null; rec "cold-read-${s}M" "$(ms $t)"
    cmp -s $M/f${s}M.$r $W/exp/f${s}M.$r || rec "cold-read-${s}M-MISMATCH" 1
  done
done

# ---- 目录扫描与 git status ----
if want scan; then
t=$(date +%s%N); n=$(find $M/repo -type f | wc -l); rec "find-first($n files)" "$(ms $t)"
for r in $(seq $REPS); do
  sleep 2   # 超过旧版本的 1 秒属性有效期
  t=$(date +%s%N); find $M/repo -type f > /dev/null; rec "find-again" "$(ms $t)"
done
# 只扫源代码目录（推送来的目录树能直接回答；上面的 find 还包括默认不推送的 .git/objects 和 target）
for r in $(seq $REPS); do
  sleep 2
  t=$(date +%s%N); find $M/repo/src -type f > /dev/null; rec "find-src-again" "$(ms $t)"
done
t=$(date +%s%N); git -C $M/repo status --porcelain > $W/gs.txt; rec "git-status-first" "$(ms $t)"
for r in $(seq $REPS); do
  sleep 2
  t=$(date +%s%N); git -C $M/repo status --porcelain > $W/gs.txt; rec "git-status-again" "$(ms $t)"
done
[ -s $W/gs.txt ] && rec "git-status-NOT-CLEAN" 1
fi

# ---- 本地修改多久能在服务器上看到 ----
want visible && for r in $(seq $REPS); do
  cat $M/repo/src/m1/f1.rs > /dev/null; sleep 2
  echo "changed $r" > $W/exp/repo/src/m1/f1.rs
  t=$(date +%s%N)
  for _ in $(seq 500); do grep -q "changed $r" $M/repo/src/m1/f1.rs 2>/dev/null && break; sleep 0.01; done
  rec "local-change-visible" "$(ms $t)"
done
git -C $W/exp/repo checkout -q -- src/m1/f1.rs

# ---- 写入 ----
if want write; then
for r in $(seq $REPS); do
  t=$(date +%s%N); dd if=/dev/urandom of=$M/w5M.$r bs=128k count=40 status=none; rec "write-5M-bs128k" "$(ms $t)"
  cmp -s $M/w5M.$r $W/exp/w5M.$r || rec "write-5M-MISMATCH" 1
done
for r in $(seq $REPS); do
  t=$(date +%s%N); for i in $(seq 20); do echo "line $i" >> $M/app.$r; done; rec "append-20x" "$(ms $t)"
done
t=$(date +%s%N); for i in $(seq 100); do echo $i > $M/repo/new$i.txt; done; rec "create-100-small" "$(ms $t)"
fi

grep -ciE "lost|timed out" $W/m.log | sed 's/^/mounter lost|timed out: /'
pkill -f "rfs-provider.*$W"; sleep 1; pkill -f "rfs-mounter.*$W"; pkill -f "udp-delay $PROXY"
sleep 0.5; unmount_under $W/mnt 2>/dev/null
true
