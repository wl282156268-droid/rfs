#!/usr/bin/env bash
# ============================================================================
# verify-multiuser.sh —— 验证服务端的多用户支持（每个本地端用 --name 指定自己的目录名）。
#
# 运行方式：在装有 cargo、且能使用 FUSE 的 Linux 里（例如 docker run --privileged，或带 /dev/fuse 的容器），
#           于仓库根目录执行 `bash scripts/verify-multiuser.sh`。风格与其他 verify/perf 脚本一致。
#
# 检查项：
#   1. 两个用户同时连接：各自出现在 <root>/<名字>，内容互不可见，写入只落到各自的导出目录
#   2. 一个用户 Ctrl-C 离开：只有他的目录被锁住，另一个用户不受影响；之后同名重连可恢复
#   3. 两个本地端用了同一个名字：先到的被顶掉并带着原因退出（不会无限互相顶）
#   4. 服务端白名单 RFS_ALLOW：名单外的名字被拒绝，本地端带着原因退出，且不会创建挂载点
#   5. 本地端启动时的名字校验（../x、含斜杠、缺少 --name）
# ============================================================================
set -u
export DEBIAN_FRONTEND=noninteractive
apt-get update -qq >/dev/null 2>&1; apt-get install -y -qq fuse3 libfuse3-dev pkg-config >/dev/null 2>&1
cargo build --release -p rfs-mounter -p rfs-provider 2>&1 | grep -E "^error|Finished"
cargo test -p rfs-proto -p rfs-provider 2>&1 | grep "test result"

strip(){ sed 's/\x1b\[[0-9;]*m//g'; }
PASS=0; FAIL=0
ok(){ echo "  PASS: $1"; PASS=$((PASS+1)); }
bad(){ echo "  FAIL: $1"; FAIL=$((FAIL+1)); }

ROOT=/mnt/rfs-users
MOUNTER=./target/release/rfs-mounter
PROVIDER=./target/release/rfs-provider
ADDR=127.0.0.1:7000

reset_dirs(){ rm -rf /tmp/ea /tmp/eb /tmp/sa /tmp/sb /tmp/sc "$ROOT"; mkdir -p /tmp/ea /tmp/eb /tmp/sa /tmp/sb /tmp/sc; }
start_mounter(){ env "$@" $MOUNTER $ADDR $ROOT > /tmp/m.log 2>&1 & MPID=$!; sleep 2; }
stop_all(){
  for p in ${PA:-} ${PB:-} ${PC:-}; do kill -INT $p 2>/dev/null; done; sleep 1
  kill -INT ${MPID:-0} 2>/dev/null; sleep 2
  for d in "$ROOT"/*; do mountpoint -q "$d" 2>/dev/null && fusermount3 -u "$d" 2>/dev/null; done
  PA=; PB=; PC=
}

echo "===== 1. 两个用户同时连接，互相隔离 ====="
reset_dirs; PA=; PB=; PC=
echo "alice-secret" > /tmp/ea/a.txt; echo "bob-secret" > /tmp/eb/b.txt
start_mounter
$PROVIDER $ADDR /tmp/ea /tmp/sa --name alice > /tmp/pa.log 2>&1 & PA=$!
$PROVIDER $ADDR /tmp/eb /tmp/sb --name bob   > /tmp/pb.log 2>&1 & PB=$!
sleep 4
[ "$(cat $ROOT/alice/a.txt 2>/dev/null)" = "alice-secret" ] && ok "alice 目录能读到自己的文件" || bad "alice 目录读不到自己的文件"
[ "$(cat $ROOT/bob/b.txt 2>/dev/null)" = "bob-secret" ] && ok "bob 目录能读到自己的文件" || bad "bob 目录读不到自己的文件"
[ ! -e $ROOT/alice/b.txt ] && [ ! -e $ROOT/bob/a.txt ] && ok "两个目录互相看不到对方的文件" || bad "目录之间串内容了"
echo "from-server-to-alice" > $ROOT/alice/new.txt
sleep 1
[ "$(cat /tmp/ea/new.txt 2>/dev/null)" = "from-server-to-alice" ] && [ ! -e /tmp/eb/new.txt ] && ok "写入只落到 alice 自己的导出目录" || bad "写入落错了地方"

echo "===== 2. alice 离开只影响 alice；同名重连恢复 ====="
kill -INT $PA; wait $PA 2>/dev/null; PA=; sleep 2
timeout 5 cat $ROOT/alice/a.txt >/dev/null 2>&1 && bad "alice 离开后仍能访问" || ok "alice 离开后她的目录被锁住"
[ "$(cat $ROOT/bob/b.txt 2>/dev/null)" = "bob-secret" ] && ok "bob 不受影响" || bad "bob 被牵连了"
$PROVIDER $ADDR /tmp/ea /tmp/sa --name alice > /tmp/pa2.log 2>&1 & PA=$!
sleep 4
[ "$(cat $ROOT/alice/a.txt 2>/dev/null)" = "alice-secret" ] && ok "alice 同名重连后恢复访问（挂载点不变）" || bad "alice 重连后没有恢复"
stop_all

echo "===== 3. 两个本地端用了同一个名字：先到的被顶掉并退出 ====="
reset_dirs; PA=; PB=; PC=
start_mounter
$PROVIDER $ADDR /tmp/ea /tmp/sa --name same > /tmp/pa.log 2>&1 & PA=$!
sleep 3
$PROVIDER $ADDR /tmp/eb /tmp/sb --name same > /tmp/pb.log 2>&1 & PB=$!
sleep 4
if kill -0 $PA 2>/dev/null; then bad "先到的本地端没有退出（可能在互相顶）"; else
  wait $PA 2>/dev/null; rc=$?
  [ $rc -ne 0 ] && ok "先到的本地端被顶掉后非零退出(rc=$rc)" || bad "先到的本地端退出码为 0"
  strip < /tmp/pa.log | grep -q "服务器关闭了连接" && ok "退出时打印了原因" || bad "没有打印原因"
fi
kill -0 $PB 2>/dev/null && ok "后到的本地端继续工作" || bad "后到的本地端也退出了"
PA=
stop_all

echo "===== 4. 服务端白名单 RFS_ALLOW ====="
reset_dirs; PA=; PB=; PC=
start_mounter RFS_ALLOW=alice
$PROVIDER $ADDR /tmp/ea /tmp/sa --name alice > /tmp/pa.log 2>&1 & PA=$!
timeout 10 $PROVIDER $ADDR /tmp/eb /tmp/sb --name mallory > /tmp/pc.log 2>&1; rc=$?
[ $rc -ne 0 ] && [ $rc -ne 124 ] && ok "名单外的名字被拒绝，本地端非零退出(rc=$rc)" || bad "名单外的名字没有被拒绝(rc=$rc)"
strip < /tmp/pc.log | grep -q "白名单" && ok "拒绝原因已告诉本地端" || bad "没有告诉本地端拒绝原因"
sleep 1
[ ! -e $ROOT/mallory ] && ok "没有为被拒绝的名字创建挂载点" || bad "被拒绝的名字留下了目录"
[ -d $ROOT/alice ] && ok "名单内的名字正常挂载" || bad "名单内的名字没有挂载"
stop_all

echo "===== 5. 本地端启动时的名字校验 ====="
reset_dirs
$PROVIDER $ADDR /tmp/ea /tmp/sa --name ../x   >/dev/null 2>&1 && bad "../x 没被拒绝" || ok "--name ../x 被拒绝"
$PROVIDER $ADDR /tmp/ea /tmp/sa --name a/b    >/dev/null 2>&1 && bad "a/b 没被拒绝"  || ok "--name a/b 被拒绝"
$PROVIDER $ADDR /tmp/ea /tmp/sa               >/dev/null 2>&1 && bad "缺少 --name 没被拒绝" || ok "缺少 --name 被拒绝"

echo ""
echo "RESULT: PASS=$PASS FAIL=$FAIL"
[ $FAIL -eq 0 ]
