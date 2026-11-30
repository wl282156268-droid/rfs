#!/usr/bin/env bash
# ============================================================================
# verify-exec.sh —— 验证“在本地电脑上执行服务器的命令”（rfs-run + --exec-allow + --pin）。
#
# 运行方式：和其他 verify 脚本一样，在装有 cargo、且能使用 FUSE 的 Linux 里
#           （例如 docker run --privileged，或带 /dev/fuse 的容器），于仓库根目录执行：
#             bash scripts/verify-exec.sh
#
# 一台机器模拟“服务器 + 你的电脑”：/tmp/ea 是你电脑上的项目目录，挂载到 /mnt/rfs-exec/alice。
# “命令是在本地执行的”靠环境变量 RFS_EXEC=1 判断：只有 rfs-provider 启动的本地命令才有它。
#
# 检查项：
#   1. 开启 --exec-allow 却不给 --pin：本地端拒绝启动
#   2. 在挂载目录里：命令在“本地”执行（RFS_EXEC=1），退出码、stdout、stderr、stdin 都正确
#   3. 输出里的本地路径被改写成服务器路径；参数里的服务器路径被换成本地路径
#   4. 命令在本地写的文件，服务器马上能看到
#   5. 不在白名单里的命令 / 不在挂载目录里：退回服务器照常运行
#   6. 符号链接代理（rfs-run setup）：直接敲命令名就走本地，在挂载目录之外不受影响
#   7. Ctrl-C 会终止本地的命令
#   8. 指纹不对：本地端连不上（防冒充）
#   9. 本地端主动离开后：命令报清楚的错，不会悄悄退回服务器
# ============================================================================
set -u
export DEBIAN_FRONTEND=noninteractive
apt-get update -qq >/dev/null 2>&1; apt-get install -y -qq fuse3 libfuse3-dev pkg-config >/dev/null 2>&1
cargo build --release -p rfs-mounter -p rfs-provider -p rfs-run 2>&1 | grep -E "^error|Finished"
cargo test -p rfs-proto -p rfs-provider -p rfs-mounter -p rfs-run 2>&1 | grep "test result"

strip(){ sed 's/\x1b\[[0-9;]*m//g'; }
PASS=0; FAIL=0
ok(){ echo "  PASS: $1"; PASS=$((PASS+1)); }
bad(){ echo "  FAIL: $1"; FAIL=$((FAIL+1)); }

ROOT=/mnt/rfs-exec
MOUNTER=./target/release/rfs-mounter
PROVIDER=./target/release/rfs-provider
RUN=./target/release/rfs-run
ADDR=127.0.0.1:7000
ALLOW=sh,cat,echo,sleep,env,pwd

rm -rf /tmp/ea /tmp/sa /tmp/rfs-id /tmp/rfsbin "$ROOT"; mkdir -p /tmp/ea /tmp/sa /tmp/rfsbin
echo "hello" > /tmp/ea/a.txt
export RFS_IDENTITY_DIR=/tmp/rfs-id

$MOUNTER $ADDR $ROOT > /tmp/m.log 2>&1 & MPID=$!
sleep 2
FP=$(strip < /tmp/m.log | grep -o 'fingerprint[^:]*: [0-9a-f]\{64\}' | grep -o '[0-9a-f]\{64\}' | head -1)
[ -n "$FP" ] && echo "指纹：$FP" || { echo "没有从 mounter 日志里找到指纹"; cat /tmp/m.log; exit 1; }

cleanup(){
  kill -INT ${PA:-0} 2>/dev/null; sleep 1
  kill -INT $MPID 2>/dev/null; sleep 2
  for d in "$ROOT"/*; do mountpoint -q "$d" 2>/dev/null && fusermount3 -u "$d" 2>/dev/null; done
}
trap cleanup EXIT

echo "===== 1. 开启 --exec-allow 必须同时给 --pin ====="
OUT=$(timeout 5 $PROVIDER $ADDR /tmp/ea /tmp/sa --name alice --exec-allow $ALLOW 2>&1 | strip)
echo "$OUT" | grep -q "必须同时设置 --pin" && ok "没有 --pin 时拒绝启动，并说明了原因" || bad "没有 --pin 也启动了：$OUT"

echo "===== 8(先做). 指纹不对：连不上 ====="
WRONG=$(printf 'ab%.0s' $(seq 32))
timeout 6 $PROVIDER $ADDR /tmp/ea /tmp/sa --name alice --pin "$WRONG" --exec-allow $ALLOW > /tmp/pw.log 2>&1
sleep 1
[ ! -e $ROOT/alice/a.txt ] && ok "指纹不一致时没有挂载成功" || bad "指纹不对居然连上了"

$PROVIDER $ADDR /tmp/ea /tmp/sa --name alice --pin "$FP" --exec-allow $ALLOW > /tmp/p.log 2>&1 & PA=$!
sleep 4
[ "$(cat $ROOT/alice/a.txt 2>/dev/null)" = "hello" ] && ok "指纹正确时连接并挂载成功" || bad "指纹正确却没有挂载（见 /tmp/p.log）"

echo "===== 2. 在本地执行：RFS_EXEC、退出码、stdout / stderr / stdin ====="
cd $ROOT/alice
[ "$($RUN sh -c 'echo ${RFS_EXEC:-none}')" = "1" ] && ok "命令确实在本地端执行（RFS_EXEC=1）" || bad "命令没有在本地执行"
$RUN sh -c 'exit 7'; [ $? -eq 7 ] && ok "退出码原样回传" || bad "退出码不对"
[ "$($RUN sh -c 'echo to-err >&2' 2>&1 >/dev/null)" = "to-err" ] && ok "stderr 分开回传" || bad "stderr 不对"
[ "$(echo piped-in | $RUN cat)" = "piped-in" ] && ok "stdin 传到本地命令" || bad "stdin 没传过去"

echo "===== 3. 路径改写 ====="
[ "$($RUN pwd)" = "$ROOT/alice" ] && ok "输出里的本地路径被改成服务器路径" || bad "pwd 输出：$($RUN pwd)"
[ "$($RUN cat $ROOT/alice/a.txt)" = "hello" ] && ok "参数里的服务器路径被换成本地路径" || bad "参数路径没有换"
mkdir -p sub; [ "$(cd sub && $RUN pwd)" = "$ROOT/alice/sub" ] && ok "子目录里运行，工作目录对应正确" || bad "子目录工作目录不对"

echo "===== 4. 本地写的文件，服务器马上看得到 ====="
$RUN sh -c 'echo built > out.txt'
sleep 1.2
[ "$(cat /tmp/ea/out.txt 2>/dev/null)" = "built" ] && [ "$(cat $ROOT/alice/out.txt 2>/dev/null)" = "built" ] && ok "本地命令生成的文件在服务器上可见" || bad "文件没出现在服务器上"

echo "===== 5. 不在白名单 / 不在挂载目录：退回服务器 ====="
[ "$($RUN id -u)" = "$(id -u)" ] && ok "不在白名单里的命令在服务器上照常运行" || bad "白名单外的命令行为异常"
[ "$(cd /tmp && $RUN sh -c 'echo ${RFS_EXEC:-none}')" = "none" ] && ok "不在挂载目录里：在服务器上运行" || bad "挂载目录之外也走了本地"

echo "===== 6. 符号链接代理（rfs-run setup） ====="
$RUN setup --dir /tmp/rfsbin --only sh,cat --no-rc >/dev/null
[ -L /tmp/rfsbin/sh ] && ok "setup 建立了符号链接" || bad "setup 没有建立链接"
[ "$(cd $ROOT/alice && PATH=/tmp/rfsbin:$PATH sh -c 'echo ${RFS_EXEC:-none}')" = "1" ] && ok "挂载目录里直接敲 sh：走本地（无需 rfs-run 前缀）" || bad "代理没有生效"
[ "$(cd /tmp && PATH=/tmp/rfsbin:$PATH sh -c 'echo ${RFS_EXEC:-none}')" = "none" ] && ok "挂载目录之外直接敲 sh：和没装一样" || bad "代理影响了挂载目录之外"
[ "$(cd /tmp && PATH=/tmp/rfsbin:$PATH cat /tmp/ea/a.txt)" = "hello" ] && ok "代理在服务器上找得到真正的命令" || bad "代理找不到真正的命令"

echo "===== 7. Ctrl-C 终止本地命令 ====="
cd $ROOT/alice
$RUN sleep 31 & RP=$!
sleep 2
pgrep -f "^sleep 31" >/dev/null && ok "本地 sleep 已启动" || bad "本地 sleep 没启动"
kill -INT $RP; T0=$(date +%s); wait $RP 2>/dev/null
sleep 1
pgrep -f "^sleep 31" >/dev/null && bad "Ctrl-C 之后本地命令还在跑" || ok "Ctrl-C 之后本地命令已被终止"
[ $(( $(date +%s) - T0 )) -le 6 ] && ok "rfs-run 很快就退出了" || bad "rfs-run 退出太慢"

echo "===== 9. 本地端主动离开后：报清楚的错，不退回服务器 ====="
kill -INT $PA; wait $PA 2>/dev/null; PA=; sleep 2
ERR=$($RUN sh -c 'echo ran' 2>&1); CODE=$?
[ $CODE -ne 0 ] && echo "$ERR" | grep -q "主动断开" && ok "断开后命令失败并说明原因：$ERR" || bad "断开后的行为不对（退出码 $CODE，输出 $ERR）"

echo
echo "通过 $PASS 项，失败 $FAIL 项"
[ $FAIL -eq 0 ]
