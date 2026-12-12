#!/usr/bin/env bash
# ============================================================================
# verify-samepath.sh —— 验证“服务器默认把目录挂在和本地相同的路径，做不到就退回 <挂载根目录>/<名字>”（协议 v9，--mount-at）。
#
# 运行方式：以 root 在能用 FUSE 的 Linux 里（docker run --privileged 或带 /dev/fuse 的容器），需要 unshare / nsenter、cargo，于仓库根目录执行：
#             bash scripts/verify-samepath.sh
#
# 一台机器同时当“你的电脑”和“服务器”：
#   - 你电脑上的项目：/home/coffee/proj（本仓库的一个副本，用来真的改代码、编译、跑测试）
#   - 第一部分：服务器跑在单独的 mount 命名空间里，那里 /home 是一个空的 tmpfs，所以 /home/coffee/proj 可以真的挂在同一个路径上；
#   - 第二部分：服务器和本地在同一个命名空间，同一路径就是项目本身（不是空目录），必须退回 /srv/rfs/<名字>。
#
# 检查项：
#   A1 同路径挂载成功，两端日志说明位置；挂载清单 <socket>.mounts 里有这个路径
#   A2 在服务器上通过挂载改代码，本地立刻看到；在服务器上直接用挂载跑 cargo test（读写都经过 rfs）
#   A3 钩子把挂载里的程序转到本地执行（同路径，cwd 和参数原样），转发的 cargo test 也通过
#   A4 同一个本地目录再来一个名字：路径已被占用，自动退回 /srv/rfs/<名字>
#   A5 --mount-at name：明明能同路径也用 /srv/rfs/<名字>
#   A6 --mount-at same 做不到：拒绝连接，本地端说明原因后退出
#   A7 服务器 Ctrl-C：卸载，并删掉自己为同路径建的空目录（/home/coffee）
#   B1 默认命名空间里同一路径是项目本身：自动退回 /srv/rfs/coffee 并写明原因
#   B2 退回时的命令转发：工作目录、参数和输出里的路径在两边之间替换；服务器上直接 / 转发跑 cargo test 都通过
#   B3 --mount-at same 在这里做不到：拒绝连接
#   B4 源目录是空的（同一路径存在、为空，而且就是源目录本身）：不会挂在它上面，退回
# ============================================================================
set -u
. "$(dirname "$0")/lib-rfs.sh"
[ "$(id -u)" = 0 ] || { echo "需要以 root 运行（要用 unshare -m 和 tmpfs）"; exit 2; }
command -v unshare >/dev/null && command -v nsenter >/dev/null || { echo "需要 unshare 和 nsenter（util-linux）"; exit 2; }
cargo build --release -p rfs-mounter -p rfs-provider 2>&1 | grep -E "^error|Finished"

# 第一部分的命名空间里 /home 是空的，仓库可能就在 /home 下面：把程序复制到 /tmp 再用
mkdir -p /tmp/sp-bin && cp "$MOUNTER" "$PROVIDER" /tmp/sp-bin/ || exit 1
MOUNTER=/tmp/sp-bin/rfs-mounter; PROVIDER=/tmp/sp-bin/rfs-provider; RUN=/tmp/sp-bin/rfs-run; ln -sfn rfs-mounter $RUN

PASS=0; FAIL=0
ok(){ echo "  PASS: $1"; PASS=$((PASS+1)); }
bad(){ echo "  FAIL: $1"; FAIL=$((FAIL+1)); }
strip(){ sed 's/\x1b\[[0-9;]*m//g'; }

P=/home/coffee/proj          # 你电脑上的项目
ROOT=/srv/rfs                # 服务器的挂载根目录（退回时用）
SH=/tmp/sp-shome             # 服务器上那个用户的家目录（自动设置把 shell 配置写在这里）
export RFS_IDENTITY_DIR=/tmp/sp-id
TOOLS="CARGO_HOME=${CARGO_HOME:-$HOME/.cargo} RUSTUP_HOME=${RUSTUP_HOME:-$HOME/.rustup}"
TPATH=$(dirname "$(command -v cargo)"):/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
TIMEOUT=${TIMEOUT:-1200}

cleanup_all(){
  for p in ${PIDS:-}; do kill -INT "$p" 2>/dev/null; done; sleep 2
  for p in ${PIDS:-}; do kill -9 "$p" 2>/dev/null; done
  [ -n "${NS:-}" ] && kill -9 "$NS" 2>/dev/null
  umount -l $ROOT/* "$P" 2>/dev/null
}
trap cleanup_all EXIT
PIDS=

pgrep -f "/tmp/sp-bin/rfs-" >/dev/null && { echo "上一次的 rfs 进程还在（pgrep -f /tmp/sp-bin/rfs-），先停掉它们"; exit 2; }
rm -rf /tmp/sp-id /tmp/sp-shome /tmp/sp-ph* /tmp/sp-ns.ready $ROOT /home/coffee
mkdir -p "$SH" /tmp/sp-ph1 /tmp/sp-ph2 /tmp/sp-ph3 /tmp/sp-ph4 /home/coffee
: > "$SH/.profile"; : > "$SH/.bashrc"
git clone -q "$REPO" "$P" || { echo "复制项目失败"; exit 1; }
cat > "$P/whereami.sh" <<'EOF'
#!/bin/sh
# 打印：是不是在本地执行、工作目录、所在的 mount 命名空间、第一个参数指向的文件的第一行
echo "exec=${RFS_EXEC:-none} pwd=$PWD ns=$(readlink /proc/self/ns/mnt)"
[ -n "${1:-}" ] && echo "arg=$1 first=$(head -1 "$1")"
exit 0
EOF
chmod +x "$P/whereami.sh"
HOSTNS=$(readlink /proc/self/ns/mnt)

# 服务器一侧执行命令（$NSE 为空时就在当前命名空间）
srv(){ $NSE env -i HOME=$SH PATH=$TPATH $TOOLS RFS_IDENTITY_DIR=$RFS_IDENTITY_DIR "$@"; }
# 像 Claude Code 一样：读 shell 配置（里面有钩子），进项目目录，再起一个 bash -c 跑命令
hooked(){ srv timeout $TIMEOUT bash -c '. "$HOME/.profile"; cd "$1" && exec bash -c "$2"' _ "$1" "$2" 2>&1; }
# 本地端：各自的家目录 = 各自的身份；本地的 PATH 里有 cargo
# 这两个只在后台（&）调用：用 exec，让 $! 就是程序本身的进程号，结束时才杀得到
prov(){ local h=$1; shift; cd "$1" || exit 1; shift; exec env -i HOME=$h PATH=$TPATH $TOOLS RFS_LOG=info "$PROVIDER" "$@"; }
mounter_bg(){ exec $NSE env -i HOME=$SH PATH=$TPATH RFS_IDENTITY_DIR=$RFS_IDENTITY_DIR RFS_LOG=info "$MOUNTER" --relay none $ROOT; }
start_mounter(){
  rm -f "$RFS_IDENTITY_DIR/endpoint.addr"
  mounter_bg > /tmp/sp-m.log 2>&1 & MPID=$!; PIDS="$PIDS $MPID"
  wait_mounter >/dev/null || { echo "rfs-mounter 没有启动："; cat /tmp/sp-m.log; exit 1; }
}
stop_mounter(){ kill -INT $MPID 2>/dev/null; for _ in $(seq 50); do kill -0 $MPID 2>/dev/null || break; sleep 0.2; done; }
wait_log(){ for _ in $(seq 100); do grep -q "$2" "$1" 2>/dev/null && return 0; sleep 0.2; done; return 1; }
code(){ srv "$MOUNTER" pair "$@" | awk '$1=="rfs-provider"{print $2; exit}'; }

echo "===== 第一部分：服务器在单独的 mount 命名空间里（那里 /home 是空的） ====="
unshare -m --propagation private sh -c 'mount -t tmpfs -o mode=755 tmpfs /home && touch /tmp/sp-ns.ready && exec sleep 100000' & NS=$!
for _ in $(seq 50); do [ -e /tmp/sp-ns.ready ] && break; sleep 0.1; done
NSE="nsenter -t $NS -m --"
srv test -e "$P" && { echo "命名空间没有隔离好"; exit 1; }
SRVNS=$(srv readlink /proc/self/ns/mnt)
start_mounter

prov /tmp/sp-ph1 "$P" "$(code --name coffee)" --name coffee --exec-allow '*' > /tmp/sp-p1.log 2>&1 & P1=$!; PIDS="$PIDS $P1"
wait_log /tmp/sp-p1.log "服务器：" ; sleep 1
echo "--- A1 同路径挂载 ---"
srv mountpoint -q "$P" && [ "$(srv head -1 "$P/README.md")" = "$(head -1 "$P/README.md")" ] \
  && ok "服务器上的 $P 就是本地的项目（同一个路径）" || { bad "没有挂在同一个路径"; tail -20 /tmp/sp-m.log; }
grep -q "服务器：已挂载在服务器的 $P，和你电脑上的路径相同" /tmp/sp-p1.log && ok "本地端日志说明挂在了相同的路径" || bad "本地端日志里没有说明：$(grep 服务器 /tmp/sp-p1.log)"
grep -q "\[coffee\].*$P" /tmp/sp-m.log && ok "服务器日志写了挂载位置" || bad "服务器日志里没有挂载位置"
grep -qx "$P" /tmp/rfs-exec-0.sock.mounts 2>/dev/null && ok "挂载清单 /tmp/rfs-exec-0.sock.mounts 里有 $P" || bad "挂载清单不对：$(cat /tmp/rfs-exec-0.sock.mounts 2>&1)"

echo "--- A2 在服务器上通过挂载写代码、编译、跑测试 ---"
srv sh -c "cat >> $P/rfs-proto/src/lib.rs" <<'EOF'

#[cfg(test)]
mod samepath_e2e {
    #[test]
    fn written_on_the_server_through_the_mount() {
        assert_eq!(super::MountAt::parse("same").unwrap(), super::MountAt::Same);
    }
}
EOF
grep -q written_on_the_server_through_the_mount "$P/rfs-proto/src/lib.rs" && ok "在服务器上改的代码，本地文件里立刻有了" || bad "本地没有看到服务器上的改动"
T0=$(date +%s)
OUT=$(srv timeout $TIMEOUT bash -c "cd $P && cargo test -q --offline -p rfs-proto 2>&1"); RC=$?
echo "$OUT" | grep -q "test result: ok" && [ $RC = 0 ] && echo "$OUT" | grep -q "written_on_the_server_through_the_mount\|passed" \
  && ok "服务器上直接在挂载里 cargo test -p rfs-proto 通过（$(( $(date +%s)-T0 )) 秒，编译产物也写在挂载里）" || { bad "服务器上的 cargo test 失败（退出码 $RC）"; echo "$OUT" | tail -15; }
srv test -d "$P/target/debug" && [ -d "$P/target/debug" ] && ok "编译产物 target/ 真的写到了本地磁盘上" || bad "本地没有 target/"

echo "--- A3 钩子：挂载里的程序转到本地执行（同路径） ---"
wait_log /tmp/sp-m.log "run setup --auto" ; sleep 2
grep -q RFS_HOOK_ROOT "$SH/.profile" "$SH/.bashrc" 2>/dev/null && ok "本地端连上后自动完成了服务器上的设置（钩子写进了 shell 配置）" || bad "自动设置没有写 shell 配置"
O=$(hooked "$P" "./whereami.sh $P/README.md")
echo "$O" | grep -qF "exec=1 pwd=$P ns=$HOSTNS" && ok "./whereami.sh 在本地执行，工作目录还是 $P（同路径不用换算）" || bad "转发不对：$O"
echo "$O" | grep -q "arg=$P/README.md first=# rfs" && ok "参数里的路径原样传过去，本地能直接打开" || bad "参数路径不对：$O"
O=$(hooked "$P/rfs-proto" "../whereami.sh")
echo "$O" | grep -q "exec=1 pwd=$P/rfs-proto" && ok "子目录里也一样（$P/rfs-proto）" || bad "子目录转发不对：$O"
O=$(hooked /tmp "$P/whereami.sh")
echo "$O" | grep -q "exec=none" && echo "$O" | grep -qF "ns=$SRVNS" && ok "挂载目录之外：留在服务器上" || bad "挂载目录之外被转发了：$O"
T0=$(date +%s)
O=$(hooked "$P" "cargo test -q --offline -p rfs-proto 2>&1; echo rc=\$?")
echo "$O" | grep -q "test result: ok" && echo "$O" | grep -q "rc=0" && ok "转发到本地的 cargo test 通过（$(( $(date +%s)-T0 )) 秒）" || { bad "转发的 cargo test 失败"; echo "$O" | tail -15; }
H=$(srv "$RUN" history 50 2>&1); echo "$H" | grep -q "L  cargo test" && ok "命令历史里记着 cargo test 是在本地执行的（L）" || bad "历史里没有本地执行的 cargo test：$(echo "$H" | tail -3)"
srv sh -c "printf 'fn broken( {}\n' >> $P/rfs-proto/src/lib.rs"
O=$(hooked "$P" "cargo build -q --offline -p rfs-proto 2>&1")
L=$(echo "$O" | grep -o 'rfs-proto/src/lib.rs:[0-9]*' | head -1)
[ -n "$L" ] && srv test -f "$P/${L%%:*}" && ok "编译错误里的位置（$L）在服务器上直接能打开" || bad "编译错误输出不对：$(echo "$O" | head -5)"
(cd "$P" && git checkout -q rfs-proto/src/lib.rs)

echo "--- A4 同一个本地目录换个名字：同路径已被占用，退回 ---"
prov /tmp/sp-ph2 "$P" "$(code --name bob)" --name bob > /tmp/sp-p2.log 2>&1 & P2=$!; PIDS="$PIDS $P2"
wait_log /tmp/sp-p2.log "服务器：" ; sleep 1
srv mountpoint -q $ROOT/bob && grep -q "服务器：已挂载在服务器的 $ROOT/bob（没有用和你电脑相同的路径：" /tmp/sp-p2.log \
  && ok "退回 $ROOT/bob，并说明了原因：$(grep -o '没有用和你电脑相同的路径：.*' /tmp/sp-p2.log | head -1)" || bad "没有按预期退回：$(grep 服务器 /tmp/sp-p2.log)"
grep -q "\[bob\] 没有用同路径" /tmp/sp-m.log && ok "服务器日志写了为什么没用同路径" || bad "服务器日志里没有退回原因"

echo "--- A5 --mount-at name：能同路径也不用 ---"
mkdir -p /home/coffee/other && echo other > /home/coffee/other/o.txt
prov /tmp/sp-ph3 /home/coffee/other "$(code --name carol)" --name carol --mount-at name > /tmp/sp-p3.log 2>&1 & P3=$!; PIDS="$PIDS $P3"
wait_log /tmp/sp-p3.log "服务器：" ; sleep 1
[ "$(srv cat $ROOT/carol/o.txt 2>/dev/null)" = other ] && ! srv test -e /home/coffee/other && ok "--mount-at name：挂在 $ROOT/carol，没有去建 /home/coffee/other" || bad "--mount-at name 不对：$(grep 服务器 /tmp/sp-p3.log)"

echo "--- A6 --mount-at same 做不到：拒绝 ---"
timeout 20 env -i HOME=/tmp/sp-ph4 PATH=$TPATH sh -c "cd $P && exec $PROVIDER '$(code --name dave)' --name dave --mount-at same" > /tmp/sp-p4.log 2>&1; RC=$?
[ $RC != 124 ] && grep -q "服务器没法把目录挂在和你电脑相同的路径（--mount-at same）" /tmp/sp-p4.log && ! srv test -e $ROOT/dave \
  && ok "拒绝连接并退出，原因：$(grep -o '（--mount-at same）：.*' /tmp/sp-p4.log | head -1 | strip)" || bad "--mount-at same 没有被拒绝（退出码 $RC）：$(tail -3 /tmp/sp-p4.log)"

echo "--- A7 服务器退出：卸载并删掉自己建的空目录 ---"
kill -INT $P1 $P2 $P3 2>/dev/null; sleep 2
stop_mounter
! srv test -e /home/coffee && ok "服务器退出后，为同路径建的 /home/coffee 删掉了" || bad "/home/coffee 还在：$(srv ls -la /home/coffee 2>&1)"
[ -f "$P/README.md" ] && [ -f /home/coffee/other/o.txt ] && ok "本地的项目文件一个没少" || bad "本地文件不见了"
kill -9 $NS 2>/dev/null; NS=; NSE=

echo "===== 第二部分：服务器和本地在同一个命名空间（同一路径就是项目本身） ====="
start_mounter
prov /tmp/sp-ph1 "$P" "$(code --name coffee)" --name coffee --exec-allow '*' > /tmp/sp-p1b.log 2>&1 & P1=$!; PIDS="$PIDS $P1"
wait_log /tmp/sp-p1b.log "服务器：" ; sleep 1
echo "--- B1 退回 ---"
[ "$(head -1 $ROOT/coffee/README.md 2>/dev/null)" = "$(head -1 $P/README.md)" ] && grep -q "没有用和你电脑相同的路径：" /tmp/sp-p1b.log \
  && ok "退回 $ROOT/coffee，原因：$(grep -o '没有用和你电脑相同的路径：.*' /tmp/sp-p1b.log | head -1)" || bad "没有退回：$(grep 服务器 /tmp/sp-p1b.log)"
echo "--- B2 退回时的命令转发和编码 ---"
wait_log /tmp/sp-m.log "run setup --auto" ; sleep 2
O=$(hooked $ROOT/coffee "./whereami.sh $ROOT/coffee/README.md")
echo "$O" | grep -q "exec=1 pwd=$ROOT/coffee " && ok "在本地执行，输出里的本地路径换回了服务器路径（pwd=$ROOT/coffee）" || bad "转发不对：$O"
echo "$O" | grep -q "arg=$ROOT/coffee/README.md first=# rfs" && ok "参数里的服务器路径换成了本地路径（本地打开成功）" || bad "参数路径替换不对：$O"
srv sh -c "cat >> $ROOT/coffee/rfs-proto/src/lib.rs" <<'EOF'

#[cfg(test)]
mod fallback_e2e {
    #[test]
    fn written_through_the_fallback_mount() {
        assert_eq!(super::MountAt::parse("name").unwrap(), super::MountAt::Name);
    }
}
EOF
O=$(srv timeout $TIMEOUT bash -c "cd $ROOT/coffee && cargo test -q --offline -p rfs-proto 2>&1; echo rc=\$?")
echo "$O" | grep -q "test result: ok" && echo "$O" | grep -q rc=0 && ok "服务器上直接在 $ROOT/coffee 里 cargo test 通过" || { bad "服务器上的 cargo test 失败"; echo "$O" | tail -15; }
O=$(hooked $ROOT/coffee "cargo test -q --offline -p rfs-proto 2>&1; echo rc=\$?")
echo "$O" | grep -q "test result: ok" && echo "$O" | grep -q rc=0 && ok "转发到本地的 cargo test 通过" || { bad "转发的 cargo test 失败"; echo "$O" | tail -15; }
(cd "$P" && git checkout -q rfs-proto/src/lib.rs)
echo "--- B3 --mount-at same 做不到：拒绝 ---"
timeout 20 env -i HOME=/tmp/sp-ph4 PATH=$TPATH sh -c "cd /home/coffee/other && exec $PROVIDER '$(code --name erin)' --name erin --mount-at same" > /tmp/sp-p5.log 2>&1; RC=$?
[ $RC != 124 ] && grep -q "服务器没法把目录挂在和你电脑相同的路径（--mount-at same）" /tmp/sp-p5.log \
  && ok "拒绝，原因：$(grep -o '（--mount-at same）：.*' /tmp/sp-p5.log | head -1 | strip)" || bad "没有被拒绝（退出码 $RC）：$(tail -3 /tmp/sp-p5.log)"
echo "--- B4 同一台机器、源目录是空的：不能挂在源目录上面（否则本地端会读到自己的挂载），退回 ---"
mkdir -p /home/coffee/empty
prov /tmp/sp-ph3 /home/coffee/empty "$(code --name frank)" --name frank > /tmp/sp-p6.log 2>&1 & P6=$!; PIDS="$PIDS $P6"
wait_log /tmp/sp-p6.log "服务器：" ; sleep 1
grep -q "就是你电脑上的源目录本身" /tmp/sp-p6.log && ! mountpoint -q /home/coffee/empty && ok "认出了同一路径就是源目录本身，退回 $ROOT/frank" || bad "空的源目录没有被认出来：$(grep 服务器 /tmp/sp-p6.log)"
echo hi > $ROOT/frank/new.txt 2>/dev/null; [ "$(cat /home/coffee/empty/new.txt 2>/dev/null)" = hi ] && ok "退回后照常读写（服务器写的文件出现在本地）" || bad "退回后读写不正常"
kill -INT $P1 $P6; sleep 2; stop_mounter

echo
echo "通过 $PASS，失败 $FAIL"
[ $FAIL = 0 ]
