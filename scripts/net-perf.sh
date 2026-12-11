set -u
export DEBIAN_FRONTEND=noninteractive
apt-get update -qq >/dev/null 2>&1; apt-get install -y -qq fuse3 libfuse3-dev pkg-config iproute2 >/dev/null 2>&1
. "$(dirname "$0")/lib-rfs.sh"
cargo build --release -p rfs-mounter -p rfs-provider 2>&1 | grep -E "^error|Finished"
strip(){ sed 's/\x1b\[[0-9;]*m//g'; }
PASS=0; FAIL=0
ok(){ echo "  PASS: $1"; PASS=$((PASS+1)); }
bad(){ echo "  FAIL: $1"; FAIL=$((FAIL+1)); }
now(){ date +%s%3N; }
start(){ rm -rf /tmp/export /tmp/state; mkdir -p /tmp/export /tmp/state /mnt/rfs
  rm -rf "$RFS_IDENTITY_DIR"; $MOUNTER $MFLAGS 127.0.0.1:7000 /mnt > /tmp/m.log 2>&1 & MPID=$!; wait_mounter; CODE=$(pair_code)
  $PROVIDER "$CODE" /tmp/export /tmp/state --name rfs > /tmp/p.log 2>&1 & PPID2=$!; sleep 3; }
stop(){ kill -INT $PPID2 2>/dev/null; sleep 1; kill -INT $MPID 2>/dev/null; sleep 2; umountt; }
umountt(){ mountpoint -q /mnt/rfs && fusermount3 -u /mnt/rfs 2>/dev/null; true; }
netem(){ tc qdisc replace dev lo root netem "$@"; }
netclear(){ tc qdisc del dev lo root 2>/dev/null; true; }

echo "===== 1. 基础功能 + 大文件完整性 ====="
start
dd if=/dev/urandom of=/tmp/big.bin bs=1M count=20 status=none
cp /tmp/big.bin /mnt/rfs/big.bin && cmp /tmp/big.bin /tmp/export/big.bin && ok "20MB 写入后导出端内容一致" || bad "20MB 写入内容不一致"
cmp /tmp/big.bin /mnt/rfs/big.bin && ok "20MB 经挂载读回一致" || bad "20MB 读回不一致"
stop

echo "===== 2. 丢包 5% + 延迟 50ms±10ms 下的完整性 ====="
start
netem loss 5% delay 50ms 10ms
dd if=/dev/urandom of=/tmp/mid.bin bs=1M count=5 status=none
t0=$(now); cp /tmp/mid.bin /mnt/rfs/mid.bin; echo "  写 5MB 耗时 $(( $(now)-t0 )) ms"
cmp /tmp/mid.bin /tmp/export/mid.bin && ok "丢包下写入内容一致" || bad "丢包下写入内容不一致"
cmp /tmp/mid.bin /mnt/rfs/mid.bin && ok "丢包下读回一致" || bad "丢包下读回不一致"
fails=0; for i in $(seq 1 30); do echo "line $i" >> /mnt/rfs/append.txt || fails=$((fails+1)); done
[ $fails -eq 0 ] && ok "丢包下 30 次追加全部成功" || bad "丢包下 $fails/30 次追加失败"
[ "$(wc -l < /tmp/export/append.txt)" -eq 30 ] && ok "丢包下追加行数正确(30)" || bad "丢包下追加行数错误: $(wc -l < /tmp/export/append.txt)"
netclear; stop

echo "===== 3. 短暂断网 10s（小于 QUIC 空闲超时），写入应重试成功 ====="
start
netem loss 100%
( echo "during outage" > /mnt/rfs/outage10.txt; echo "$?" > /tmp/out10.rc ) & WPID=$!
sleep 10; netclear
wait $WPID; rc=$(cat /tmp/out10.rc)
[ "$rc" = "0" ] && ok "断网 10s 期间的写入重试后成功" || bad "断网 10s 写入失败 rc=$rc"
[ "$(cat /tmp/export/outage10.txt 2>/dev/null)" = "during outage" ] && ok "断网后数据落盘正确" || bad "断网后数据缺失或错误"
stop

echo "===== 4. 长时间断网 45s（超过空闲超时）：应上锁、恢复后自动重连 ====="
start
netem loss 100%
sleep 45
netclear
sleep 5
echo "after reconnect" > /mnt/rfs/long.txt 2>/tmp/long.err && ok "断网 45s 后自动重连，写入恢复" || bad "断网 45s 后未恢复: $(cat /tmp/long.err)"
[ "$(cat /tmp/export/long.txt 2>/dev/null)" = "after reconnect" ] && ok "重连后数据落盘正确" || bad "重连后数据不对"
strip < /tmp/m.log | grep -E "lost|connected|locked" | tail -4
stop

echo "===== 5. provider 重启（断线重连）后，断线期间本地修改应被冲突检测拦下 ====="
start
echo "v1" > /tmp/export/rc.txt; sleep 2; cat /mnt/rfs/rc.txt >/dev/null
kill -INT $PPID2; sleep 2
echo "v2 local-while-offline" > /tmp/export/rc.txt
$PROVIDER "$CODE" /tmp/export /tmp/state --name rfs > /tmp/p2.log 2>&1 & PPID2=$!; sleep 4
echo "remote while back" >> /mnt/rfs/rc.txt 2>/dev/null; rc=$?
[ $rc -ne 0 ] && ok "断线期间本地修改被拒绝远端写入(ESTALE)" || bad "断线期间本地修改被覆盖"
[ "$(cat /tmp/export/rc.txt)" = "v2 local-while-offline" ] && ok "本地修改保留" || bad "本地修改被覆盖"
stop

echo "===== 6. 网络抖动：丢包 2% 下的小文件循环 ====="
start
netem loss 2% delay 20ms 15ms
f=0; t0=$(now)
for i in $(seq 1 100); do echo "f$i" > /mnt/rfs/s$i.txt 2>/dev/null || f=$((f+1)); done
echo "  100 个小文件写入耗时 $(( $(now)-t0 )) ms，失败 $f"
[ $f -eq 0 ] && ok "抖动下 100 个小文件全部写入" || bad "抖动下 $f 个小文件写入失败"
netclear; stop

echo "===== 性能（无人为干扰）====="
start
echo "--- 顺序写 100MB（直写，每次等确认）"
t0=$(now); dd if=/dev/zero of=/mnt/rfs/perf_w.bin bs=128k count=800 status=none; t=$(( $(now)-t0 ))
echo "  mount: $(( 100*1000 / (t>0?t:1) )) MB/s  ($t ms)"
echo "--- 顺序写 100MB 本地基线"
t0=$(now); dd if=/dev/zero of=/tmp/export/base_w.bin bs=128k count=800 status=none; t=$(( $(now)-t0 ))
echo "  local: $(( 100*1000 / (t>0?t:1) )) MB/s  ($t ms)"
echo "--- 冷读 100MB（导出端生成，挂载端首次读）"
dd if=/dev/urandom of=/tmp/export/cold.bin bs=1M count=100 status=none; sleep 2
t0=$(now); dd if=/mnt/rfs/cold.bin of=/dev/null bs=128k status=none; t=$(( $(now)-t0 ))
echo "  cold read mount: $(( 100*1000 / (t>0?t:1) )) MB/s  ($t ms)"
t0=$(now); dd if=/mnt/rfs/cold.bin of=/dev/null bs=128k status=none; t=$(( $(now)-t0 ))
echo "  warm read mount: $(( 100*1000 / (t>0?t:1) )) MB/s  ($t ms)"
t0=$(now); dd if=/tmp/export/cold.bin of=/dev/null bs=128k status=none; t=$(( $(now)-t0 ))
echo "  local read baseline: $(( 100*1000 / (t>0?t:1) )) MB/s  ($t ms)"
echo "--- 小文件：创建 500 个 1KB"
t0=$(now); for i in $(seq 1 500); do head -c 1024 /dev/zero > /mnt/rfs/small_$i; done; t=$(( $(now)-t0 ))
echo "  mount create: $(( t*1000/500 )) us/file  (total $t ms)"
t0=$(now); for i in $(seq 1 500); do head -c 1024 /dev/zero > /tmp/export/lsmall_$i; done; t=$(( $(now)-t0 ))
echo "  local create: $(( t*1000/500 )) us/file  (total $t ms)"
echo "--- 元数据：stat 500 个文件"
t0=$(now); for i in $(seq 1 500); do stat /mnt/rfs/small_$i >/dev/null; done; t=$(( $(now)-t0 ))
echo "  mount stat: $(( t*1000/500 )) us/op"
echo "--- 单次小写 RTT（延迟 20ms 注入）"
netem delay 20ms
t0=$(now); for i in $(seq 1 50); do echo x >> /mnt/rfs/rtt.txt; done; t=$(( $(now)-t0 ))
echo "  50 次追加 with 20ms one-way delay: $(( t/50 )) ms/op"
netclear; stop

echo ""
echo "RESULT: PASS=$PASS FAIL=$FAIL"
