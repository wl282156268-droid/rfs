# scripts/lib-rfs.sh —— verify-*.sh 共用的小工具。用法：在脚本里 `. "$(dirname "$0")/lib-rfs.sh"`。
#
# 两种连接方式都能测：RFS_TEST_MODE=iroh（默认，用 --relay none，只走本机直连，不碰外网）或 RFS_TEST_MODE=quic（-q）。
# 服务器只接受配对过的电脑，所以每个新的本地端（新的状态目录 = 新的身份）都先用 `rfs-mounter pair` 拿一个连接码。

# 用绝对路径：脚本里会 cd 进挂载目录，相对路径 ./target/release/... 在那里就找不到了
REPO=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
MOUNTER=${MOUNTER:-$REPO/target/release/rfs-mounter}
PROVIDER=${PROVIDER:-$REPO/target/release/rfs-provider}
# rfs-run 已经合并进 rfs-mounter：以 rfs-run 这个名字调用它就是命令代理。测试用一个指向它的符号链接，
# 和 setup 装进代理目录的那份一样按名字分流。
if [ -z "${RUN:-}" ]; then
  RUN=$(dirname "$MOUNTER")/rfs-run
  ln -sfn "$(basename "$MOUNTER")" "$RUN" 2>/dev/null || true
fi
RFS_TEST_MODE=${RFS_TEST_MODE:-iroh}
case "$RFS_TEST_MODE" in
  iroh) MFLAGS="--relay none" ;;
  quic) MFLAGS="-q" ;;
  *) echo "RFS_TEST_MODE 只能是 iroh 或 quic"; exit 2 ;;
esac
export RFS_IDENTITY_DIR=${RFS_IDENTITY_DIR:-/tmp/rfs-id}

# 以 root 运行时 fuser 直接用 mount 系统调用挂载，不需要 fusermount3；其他情况需要装 fuse3
need_fuse(){
  if [ "$(id -u)" != 0 ] && ! command -v fusermount3 >/dev/null 2>&1; then
    echo "需要 fusermount3（fuse3 软件包），或者以 root 运行"; exit 2
  fi
}

# 等正在运行的 rfs-mounter 把连接方式写好（pair 要用）
wait_mounter(){
  for _ in $(seq 100); do [ -s "$RFS_IDENTITY_DIR/endpoint.addr" ] && return 0; sleep 0.1; done
  echo "rfs-mounter 没有启动起来："; cat /tmp/m.log 2>/dev/null; return 1
}

# 生成一个新的连接码（带一次性口令）。参数原样传给 rfs-mounter pair（例如 --name alice）。
pair_code(){
  wait_mounter >/dev/null || return 1
  "$MOUNTER" pair "$@" | awk '$1=="rfs-provider"{print $2; exit}'
}

# 直连方式下服务器证书的指纹
server_pin(){ sed -n 's/.*#\([0-9a-f]\{64\}\).*/\1/p' "$RFS_IDENTITY_DIR/endpoint.addr"; }

unmount_under(){
  for d in "$1"/*; do
    mountpoint -q "$d" 2>/dev/null && { fusermount3 -u "$d" 2>/dev/null || umount -l "$d" 2>/dev/null; }
  done
}
