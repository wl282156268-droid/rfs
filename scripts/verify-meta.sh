# 验证 chmod / 改时间戳 / 符号链接（需要 Linux + FUSE，通常在 root 容器里跑：bash scripts/verify-meta.sh）
set -u
export DEBIAN_FRONTEND=noninteractive
apt-get update -qq >/dev/null 2>&1; apt-get install -y -qq fuse3 libfuse3-dev pkg-config >/dev/null 2>&1
cargo build --release -p rfs-mounter -p rfs-provider 2>&1 | grep -E "^error|Finished"
cargo test -p rfs-proto -p rfs-provider 2>&1 | grep "test result"

PASS=0; FAIL=0
check(){ # check "说明" 命令...
  local d="$1"; shift
  if "$@" >/dev/null 2>&1; then PASS=$((PASS+1)); echo "  ok   $d"; else FAIL=$((FAIL+1)); echo "  FAIL $d"; fi
}
fails(){ ! "$@"; }   # 期望命令失败
start(){ rm -rf /tmp/export /tmp/state; mkdir -p /tmp/export /tmp/state /mnt/rfs; echo hello > /tmp/export/a.txt
  ./target/release/rfs-mounter 127.0.0.1:7000 /mnt > /tmp/m.log 2>&1 & MPID=$!; sleep 2
  ./target/release/rfs-provider 127.0.0.1:7000 /tmp/export /tmp/state --name rfs > /tmp/p.log 2>&1 & PPID2=$!; sleep 3; }
stop(){ kill -INT $PPID2; sleep 1; kill -INT $MPID; sleep 2; }
M=/mnt/rfs; E=/tmp/export
mode(){ stat -c %a "$1"; }
mt(){ stat -c %Y "$1"; }

start
echo "===== chmod ====="
echo '#!/bin/sh' > $M/run.sh
check "chmod 755 在服务器上生效"          bash -c "chmod 755 $M/run.sh && [ \"\$(stat -c %a $M/run.sh)\" = 755 ]"
check "本地文件的权限同步变成 755"        bash -c "[ \"\$(stat -c %a $E/run.sh)\" = 755 ]"
check "chmod 4755：setuid 位被丢弃"       bash -c "chmod 4755 $M/run.sh; [ \"\$(stat -c %a $E/run.sh)\" = 755 ]"
check "脚本可以直接执行"                  bash -c "$M/run.sh"
check "chmod 000 / 644 来回切换（服务器与本地一致）" bash -c "chmod 000 $M/a.txt && [ \"\$(stat -c %a $E/a.txt)\" = 0 ] && chmod 644 $M/a.txt && [ \"\$(stat -c %a $E/a.txt)\" = 644 ]"

echo "===== 改时间戳 ====="
WANT=$(date -d '2001-02-03 04:05:06 UTC' +%s)
check "touch -d 指定时间"                 bash -c "touch -d @$WANT $M/a.txt && [ \"\$(stat -c %Y $M/a.txt)\" = $WANT ]"
check "本地文件的修改时间同步"            bash -c "[ \"\$(stat -c %Y $E/a.txt)\" = $WANT ]"
check "改时间后立刻写入不报冲突"          bash -c "echo more >> $M/a.txt"
mkdir -p /tmp/src/sub; echo one > /tmp/src/f1; echo two > /tmp/src/sub/f2
touch -d @$WANT /tmp/src/f1 /tmp/src/sub/f2 /tmp/src/sub
check "cp -a 保留时间戳"                  bash -c "cp -a /tmp/src $M/copy && [ \"\$(stat -c %Y $M/copy/f1)\" = $WANT ] && [ \"\$(stat -c %Y $M/copy/sub)\" = $WANT ]"
check "tar 解包保留时间戳"                bash -c "tar cf - -C /tmp/src . | tar xpf - -C $M/ 2>&1 && [ \"\$(stat -c %Y $M/sub/f2)\" = $WANT ]"
check "本地修改后，服务器改时间被拒（ESTALE）" bash -c "cat $M/a.txt >/dev/null; sleep 1; echo LOCAL > $E/a.txt; sleep 2; ! touch -d @$WANT $M/a.txt"

echo "===== 符号链接 ====="
echo target > $M/real.txt; mkdir -p $M/d
check "相对链接可以创建"                  ln -s real.txt $M/l1
check "readlink 正确（服务器）"           bash -c "[ \"\$(readlink $M/l1)\" = real.txt ]"
check "本地端也是真正的符号链接"          bash -c "[ -L $E/l1 ] && [ \"\$(readlink $E/l1)\" = real.txt ]"
check "通过链接读到内容"                  bash -c "[ \"\$(cat $M/l1)\" = target ]"
check "ls -l 把它显示为链接"              bash -c "ls -l $M/l1 | grep -q '^l'"
check "向上的相对链接可以创建并读取"      bash -c "ln -s ../real.txt $M/d/l2 && [ \"\$(cat $M/d/l2)\" = target ]"
check "链接到目录可以进入"                bash -c "ln -s d $M/dl && ls $M/dl >/dev/null"
check "绝对路径链接被拒绝"                fails ln -s /etc/passwd $M/bad1
check "越出导出目录的链接被拒绝"          fails ln -s ../x $M/bad2
check "先进入再 .. 的链接被拒绝"          fails ln -s d/../real.txt $M/bad3
check "本地没有留下被拒绝的链接"          bash -c "[ ! -e $E/bad1 ] && [ ! -L $E/bad2 ] && [ ! -L $E/bad3 ]"
check "删除链接不删目标"                  bash -c "rm $M/l1 && [ -f $M/real.txt ] && [ ! -L $E/l1 ]"
check "重命名链接"                        bash -c "mv $M/dl $M/dl2 && [ -L $E/dl2 ]"
ln -s /etc $E/evil_abs; ln -s ../../etc $E/evil_rel; ln -s inside_dangling $E/ok_dangling; sleep 2
check "本地越界的链接被隐藏"              bash -c "! ls -A $M | grep -q 'evil_abs\|evil_rel'"
check "本地目录内的（悬空）链接可见"      bash -c "ls -A $M | grep -q ok_dangling"
stop
echo; echo "通过 $PASS，失败 $FAIL"; [ "$FAIL" = 0 ]
