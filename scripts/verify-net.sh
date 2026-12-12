#!/usr/bin/env bash
# scripts/verify-net.sh —— 用编译出来的 rfs-mounter / rfs-provider 端到端验证连接、配对和这次修的安全问题。
#
#   1. 只走中继：本机起一个自建 iroh-relay（--dev，http://127.0.0.1:3340），本地端强制只走中继，读写都正常
#   2. 断线重连：本地端被杀掉后在项目目录里直接运行 rfs-provider（不带参数）就能连回来；服务器重启后本地端自己连回来
#   3. 没配对的电脑连不上（问题 1）；同一个连接码不能给第二台电脑用
#   4. 只有所有者和 root 能进挂载目录（问题 2）
#   5. “> 文件”截断时你的电脑上的文件已经改过：拒绝，不覆盖（问题 3）
#   6. 改名会让相对符号链接指到项目外面：拒绝（问题 4）
#   7. rfs-mounter paired / unpair：取消配对后那台电脑连不上
#   8. 直连方式（-q）：配对、读写、指纹不对连不上
#
# 用法：sudo IROH_RELAY=/path/to/iroh-relay bash scripts/verify-net.sh
#   没有 iroh-relay 时跳过第 1 节（cargo install iroh-relay 可以装一个）。需要 root（FUSE 挂载、切换用户测权限）。
set -u
. "$(dirname "$0")/lib-rfs.sh"
need_fuse
PASS=0; FAIL=0; SKIP=0
ok(){ echo "  PASS: $1"; PASS=$((PASS+1)); }
bad(){ echo "  FAIL: $1"; FAIL=$((FAIL+1)); }
skip(){ echo "  SKIP: $1"; SKIP=$((SKIP+1)); }

W=/tmp/rfs-net
ROOT=$W/root
PROJ=$W/proj
PHOME=$W/home           # 本地端的 HOME：身份（~/.rfs/endpoint.key）和记住的设置都在这里
export RFS_IDENTITY_DIR=$W/id
PORT=7100
IROH_RELAY=${IROH_RELAY:-$(command -v iroh-relay || true)}

MPID=; PPID_=; RPID=
cleanup(){
  [ -n "$PPID_" ] && kill -INT $PPID_ 2>/dev/null; sleep 1
  [ -n "$MPID" ] && kill -INT $MPID 2>/dev/null; sleep 2
  [ -n "$RPID" ] && kill $RPID 2>/dev/null
  unmount_under "$ROOT"
}
trap cleanup EXIT
unmount_under "$ROOT"
rm -rf "$W"; mkdir -p "$ROOT" "$PROJ/a" "$PHOME"
echo hello > "$PROJ/hello.txt"
chmod 755 "$W" "$ROOT"

start_mounter(){ "$MOUNTER" "$@" "$ROOT" >> $W/m.log 2>&1 & MPID=$!; wait_mounter; }
stop_mounter(){ kill -INT $MPID 2>/dev/null; wait $MPID 2>/dev/null; MPID=; }
# 在项目目录里运行本地端；参数原样传给 rfs-provider
start_provider(){ ( cd "$PROJ" && HOME=$PHOME exec "$PROVIDER" "$@" ) >> $W/p.log 2>&1 & PPID_=$!; }
stop_provider(){ kill -INT $PPID_ 2>/dev/null; wait $PPID_ 2>/dev/null; PPID_=; }
wait_file(){ for _ in $(seq 150); do [ -e "$1" ] && return 0; sleep 0.1; done; return 1; }
export USER=tester            # 不给 --name 时本地端用系统用户名当名字
MNT=$ROOT/tester

echo "===== 1. 只走中继（自建 iroh-relay） ====="
if [ -n "$IROH_RELAY" ] && [ -x "$IROH_RELAY" ]; then
  # 只监听 IPv4，关掉 metrics（有的机器没有 IPv6，--dev 默认的 metrics 地址会启动失败）
  printf 'enable_relay = true\nhttp_bind_addr = "127.0.0.1:3340"\nenable_metrics = false\nenable_quic_addr_discovery = false\n' > $W/relay.toml
  "$IROH_RELAY" --dev -c $W/relay.toml > $W/relay.log 2>&1 & RPID=$!
  for _ in $(seq 50); do (exec 3<>/dev/tcp/127.0.0.1/3340) 2>/dev/null && break; sleep 0.1; done
  start_mounter --relay http://127.0.0.1:3340 --bind 127.0.0.1:$PORT
  CODE=$(pair_code)
  [ "${CODE#rfs1}" != "$CODE" ] && ok "rfs-mounter pair 打印了一行 rfs1… 连接码" || bad "没有拿到连接码：$CODE"
  RFS_TEST_RELAY_ONLY=1 start_provider "$CODE"
  wait_file "$MNT/hello.txt" && [ "$(cat $MNT/hello.txt)" = hello ] && ok "只走中继：挂载成功，读到了你电脑上的文件" || bad "只走中继时没有挂载成功（见 $W/p.log）"
  echo "written-via-relay" > $MNT/new.txt 2>/dev/null; sleep 1
  [ "$(cat $PROJ/new.txt 2>/dev/null)" = "written-via-relay" ] && ok "只走中继：服务器写的文件出现在你的电脑上" || bad "经中继写入失败"
  grep -q "via relay" $W/p.log && ok "日志显示连接经过中继" || bad "日志里没有 via relay"
  dd if=/dev/urandom of=$W/big bs=1M count=8 2>/dev/null; cp $W/big $PROJ/big
  # 你电脑上的改动靠推送（协议 v8）到达服务器：经中继要多等一会儿。最多等 5 秒看到完整大小
  T0=$(date +%s%N)
  for _ in $(seq 50); do [ "$(stat -c %s $MNT/big 2>/dev/null)" = 8388608 ] && break; sleep 0.1; done
  echo "  （本地新文件在服务器上看到完整大小用了 $(( ($(date +%s%N)-T0)/1000000 )) ms）"
  T0=$(date +%s%N); cmp -s $MNT/big $W/big && ok "只走中继：8 MB 文件读回来内容一致（$(( ($(date +%s%N)-T0)/1000000 )) ms）" || bad "经中继读大文件内容不一致"
  stop_provider; stop_mounter; kill $RPID 2>/dev/null; RPID=
else
  skip "没有 iroh-relay（设置 IROH_RELAY=路径）"
fi

echo "===== 2. 断线重连（iroh，本机直连） ====="
rm -rf "$RFS_IDENTITY_DIR" "$PHOME/.rfs"
start_mounter --relay none --bind 127.0.0.1:$PORT
start_provider "$(pair_code)"
wait_file "$MNT/hello.txt" && ok "配对并挂载" || bad "没有挂载（见 $W/p.log）"
grep -q "direct" $W/p.log && ok "本机直连（不经过中继）" || bad "日志里没有 direct"
kill -9 $PPID_; wait $PPID_ 2>/dev/null; PPID_=
start_provider                                          # 不带任何参数：沿用这个目录上次的设置
sleep 3; [ "$(cat $MNT/hello.txt 2>/dev/null)" = hello ] && ok "本地端被杀掉后，在项目目录里直接运行 rfs-provider 就连回来了" || bad "不带参数没能连回来（见 $W/p.log）"
grep -q "沿用这个目录上次的连接设置" $W/p.log && ok "提示了沿用上次的设置" || bad "没有提示沿用上次的设置"
stop_mounter
start_mounter --relay none --bind 127.0.0.1:$PORT
for _ in $(seq 40); do [ "$(cat $MNT/hello.txt 2>/dev/null)" = hello ] && break; sleep 0.5; done
[ "$(cat $MNT/hello.txt 2>/dev/null)" = hello ] && ok "服务器重启后，本地端自己连回来（不用重新配对）" || bad "服务器重启后没有连回来（见 $W/p.log）"

echo "===== 3. 没配对的电脑连不上（问题 1） ====="
TEMPLATE=$(cat "$RFS_IDENTITY_DIR/endpoint.addr")
OUT=$(cd "$PROJ" && HOME=$W/stranger timeout 20 "$PROVIDER" "$TEMPLATE" --name mallory --no-save 2>&1)
echo "$OUT" | grep -q "rfs-mounter pair" && ok "没带口令的陌生电脑被拒绝，并提示去服务器上运行 rfs-mounter pair" || bad "陌生电脑没有被拒绝：$(echo "$OUT" | tail -3)"
[ ! -d "$ROOT/mallory" ] && ok "没有为陌生电脑创建挂载" || bad "陌生电脑得到了挂载"
CODE=$(pair_code)
( cd "$PROJ" && HOME=$W/second exec timeout 60 "$PROVIDER" "$CODE" --name second --no-save ) > $W/second.log 2>&1 & SP=$!
for _ in $(seq 30); do mountpoint -q "$ROOT/second" && break; sleep 0.5; done
mountpoint -q "$ROOT/second" && ok "第二台电脑用新的连接码配对成功" || bad "新的连接码没能配对（见 $W/second.log）"
OUT2=$(cd "$PROJ" && HOME=$W/third timeout 20 "$PROVIDER" "$CODE" --name third --no-save 2>&1)
echo "$OUT2" | grep -q "rfs-mounter pair" && ! mountpoint -q "$ROOT/third" && ok "同一个连接码不能再给第三台电脑用" || bad "连接码被用了两次：$(echo "$OUT2" | tail -2)"
kill -INT $SP 2>/dev/null; wait $SP 2>/dev/null

echo "===== 4. 只有所有者和 root 能访问（问题 2） ====="
OWNER_UID=$(stat -c %u "$ROOT")
[ "$(stat -c %u $MNT/hello.txt)" = "$OWNER_UID" ] && ok "挂载里的文件显示为挂载根目录所有者的（uid $OWNER_UID）" || bad "文件所有者不对：$(stat -c %u $MNT/hello.txt)"
setpriv --reuid=65534 --regid=65534 --clear-groups cat $MNT/hello.txt > $W/nobody.out 2>&1
grep -q "Permission denied" $W/nobody.out && ok "别的账号（nobody）读文件：Permission denied" || bad "nobody 读到了：$(cat $W/nobody.out)"
setpriv --reuid=65534 --regid=65534 --clear-groups sh -c "echo x > $MNT/evil.txt" > $W/nobody.out 2>&1
[ ! -e "$PROJ/evil.txt" ] && ok "别的账号（nobody）写文件：被拒绝" || bad "nobody 写进去了"
[ "$(cat $MNT/hello.txt)" = hello ] && ok "所有者（这里是 root）照常访问" || bad "root 访问失败"

echo "===== 5. 截断时不覆盖你电脑上改过的文件（问题 3） ====="
echo "server-version" > $MNT/t.txt; sleep 1
cat $MNT/t.txt >/dev/null
sleep 1.1; echo "edited-on-your-computer" > $PROJ/t.txt                # 你在本地改了，服务器还不知道
ERR=$( { : > $MNT/t.txt; } 2>&1 ); RC=$?
sleep 1
[ "$(cat $PROJ/t.txt)" = "edited-on-your-computer" ] && ok "服务器的 > t.txt 没有清空你刚改的内容" || bad "你的修改被截断了：'$(cat $PROJ/t.txt)'"
[ $RC -ne 0 ] && ok "服务器那边的截断报错（$ERR）" || bad "截断没有报错"
ls "$PHOME/.rfs"/conflicts* >/dev/null 2>&1 || ls "$PHOME"/.rfs/*/conflicts >/dev/null 2>&1; true

echo "===== 6. 改名让相对符号链接逃出项目：拒绝（问题 4） ====="
mkdir -p $PROJ/a; echo x > $PROJ/x; ln -sfn ../x $PROJ/a/link; sleep 1
ERR=$(mv $MNT/a/link $MNT/link 2>&1); RC=$?
[ $RC -ne 0 ] && [ -L $PROJ/a/link ] && [ ! -e $PROJ/link ] && ok "a/link（../x）挪到根目录会指到项目外面：被拒绝（$ERR）" || bad "逃逸的改名成功了"
ERR=$(mv $MNT/a/link $MNT/a/link2 2>&1)
[ -L $PROJ/a/link2 ] && ok "同一层里改名照常可以" || bad "正常改名失败：$ERR"

echo "===== 7. paired / unpair ====="
L=$("$MOUNTER" paired 2>/dev/null)
echo "$L" | grep -q "^tester " && ok "rfs-mounter paired 列出了配对的电脑（tester）" || bad "paired 里没有 tester：$L"
"$MOUNTER" unpair tester > $W/unpair.out 2>&1
for _ in $(seq 20); do mountpoint -q $MNT || break; sleep 0.5; done
stop_provider; start_provider; sleep 5
mountpoint -q $MNT && bad "取消配对后还能连上" || ok "取消配对后，这台电脑连不上了"
tail -60 $W/p.log | grep -q "rfs-mounter pair" && ok "被拒绝时提示重新配对" || bad "被拒绝时没有提示：$(tail -2 $W/p.log)"
stop_provider; stop_mounter

echo "===== 8. 直连方式（-q） ====="
rm -rf "$RFS_IDENTITY_DIR" "$PHOME/.rfs"
start_mounter -q --bind 127.0.0.1:$PORT
URL=$(pair_code)
[ "${URL#rfs://}" != "$URL" ] && ok "直连方式的连接地址是 rfs://…#指纹.口令" || bad "直连方式的连接地址不对：$URL"
start_provider "$URL"
wait_file "$MNT/hello.txt" && [ "$(cat $MNT/hello.txt)" = hello ] && ok "直连方式：配对并读到文件" || bad "直连方式没有挂载（见 $W/p.log）"
grep -q "direct QUIC" $W/p.log && ok "日志显示 direct QUIC" || bad "日志里没有 direct QUIC"
stop_provider
start_provider; sleep 3
[ "$(cat $MNT/hello.txt 2>/dev/null)" = hello ] && ok "直连方式：不带参数重新运行也能连回来" || bad "直连方式不带参数没连回来"
stop_provider
BADPIN=$(printf '%064d' 0)
OUT=$(cd "$PROJ" && HOME=$PHOME timeout 10 "$PROVIDER" "127.0.0.1:$PORT" --pin $BADPIN --no-save 2>&1)
echo "$OUT" | grep -q "指纹" && ok "指纹不对：连不上，并说明原因" || bad "指纹不对时的提示不对：$(echo "$OUT" | tail -2)"

echo
echo "通过 $PASS 项，失败 $FAIL 项，跳过 $SKIP 项"
[ $FAIL -eq 0 ]
