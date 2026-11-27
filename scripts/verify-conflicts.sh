set -u
export DEBIAN_FRONTEND=noninteractive
apt-get update -qq >/dev/null 2>&1; apt-get install -y -qq fuse3 libfuse3-dev pkg-config >/dev/null 2>&1
cargo build --release -p rfs-mounter -p rfs-provider 2>&1 | grep -E "^error|Finished" 
cargo test -p rfs-provider 2>&1 | grep "test result"
strip_ansi(){ sed 's/\x1b\[[0-9;]*m//g'; }
start(){ rm -rf /tmp/export /tmp/state; mkdir -p /tmp/export /tmp/state /mnt/rfs; echo original > /tmp/export/a.txt
  ./target/release/rfs-mounter 127.0.0.1:7000 /mnt > /tmp/m.log 2>&1 & MPID=$!; sleep 2
  ./target/release/rfs-provider 127.0.0.1:7000 /tmp/export /tmp/state --name rfs > /tmp/p.log 2>&1 & PPID2=$!; sleep 3; }
stop(){ kill -INT $PPID2; sleep 1; kill -INT $MPID; sleep 2; }

echo "===== A: close-then-local-edit-then-write (was silent overwrite) ====="
start
cat /mnt/rfs/a.txt >/dev/null; sleep 2
echo "LOCAL EDIT" > /tmp/export/a.txt; sleep 2
echo "REMOTE APPEND" >> /mnt/rfs/a.txt; echo "write exit=$?"
sleep 1; echo "export now:"; cat /tmp/export/a.txt
echo "conflicts:"; ls /tmp/state/conflicts
strip_ansi < /tmp/p.log | grep -i conflict | tail -2
stop

echo "===== B: held-open fd, local edit, write ====="
start
exec 3<>/mnt/rfs/a.txt; sleep 2
echo "LOCAL EDIT B" > /tmp/export/a.txt; sleep 2
printf "REMOTE" >&3; echo "write exit=$?"; exec 3>&-; sleep 1
echo "export now:"; cat /tmp/export/a.txt
echo "conflicts:"; ls /tmp/state/conflicts
stop

echo "===== C: normal remote write, no local edit (must succeed) ====="
start
echo "remote ok" > /mnt/rfs/c.txt; echo "write exit=$?"; sleep 1
echo "export:"; cat /tmp/export/c.txt
echo "re-write same file via mount:"; echo "remote ok 2" > /mnt/rfs/c.txt; echo "write exit=$?"; sleep 1; cat /tmp/export/c.txt
stop
