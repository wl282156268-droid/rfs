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
#   1. 直连方式开启 --exec-allow 却没有服务器指纹：本地端拒绝启动
#   2. 在挂载目录里：命令在“本地”执行（RFS_EXEC=1），退出码、stdout、stderr、stdin 都正确
#   3. 输出里的本地路径被改写成服务器路径；参数里的服务器路径被换成本地路径
#   4. 命令在本地写的文件，服务器马上能看到
#   5. 不在白名单里的命令 / 不在挂载目录里：退回服务器照常运行
#   6. 符号链接代理（rfs-run setup）：直接敲命令名就走本地，在挂载目录之外不受影响
#   7. Ctrl-C 会终止本地的命令
#   8. 指纹不对：本地端连不上（防冒充）
#   9. 本地端主动离开后：命令报清楚的错，不会悄悄退回服务器
#  11. 命令历史：rfs-run history / again、rfs-provider history / rerun
#  12. 服务器上只有一个程序：rfs-run 合并进了 rfs-mounter（按调用名字分流）
#      - `rfs-mounter run <命令>` 不用 setup 就能用；setup 把 rfs-mounter 以 rfs-run 的名字放进代理目录；
#      - rfs-mounter 自动设置时运行的是自己（`rfs-mounter run setup --auto`），不再需要旁边有 rfs-run；
#      - 以 rfs-mounter 的名字调用时还是服务器（pair 照常），`--auto` 内容没变时什么都不做
#  10. 任何命令（--exec-allow '*'）：rfs-run setup 编译并启用 LD_PRELOAD 钩子后，
#      - 挂载目录里的项目脚本（./hello.sh）、只装在“你的电脑”上的命令（onlylocal）、本地新装的命令（35 秒内自动发现）都在本地执行；
#      - 只装在服务器上的命令、shell 和包装器（bash、env）、--exec-deny 里的命令留在服务器上
# ============================================================================
set -u
export DEBIAN_FRONTEND=noninteractive
# 这个脚本测的是直连方式（它检查 --pin 的规则）；iroh 方式下的命令执行见 docs/TEST-REPORT.md 里的端到端测试
export RFS_TEST_MODE=quic
. "$(dirname "$0")/lib-rfs.sh"; need_fuse
command -v gcc >/dev/null || { echo "需要 gcc（rfs-run setup 要编译钩子）"; exit 2; }
cargo build --release -p rfs-mounter -p rfs-provider 2>&1 | grep -E "^error|Finished"
cargo test -p rfs-proto -p rfs-provider -p rfs-mounter 2>&1 | grep "test result"

strip(){ sed 's/\x1b\[[0-9;]*m//g'; }
PASS=0; FAIL=0
ok(){ echo "  PASS: $1"; PASS=$((PASS+1)); }
bad(){ echo "  FAIL: $1"; FAIL=$((FAIL+1)); }

ROOT=/mnt/rfs-exec
ADDR=127.0.0.1:7000
ALLOW=sh,cat,echo,sleep,env,pwd

rm -rf /tmp/ea /tmp/sa /tmp/rfs-id /tmp/rfsbin "$ROOT"; mkdir -p /tmp/ea /tmp/sa /tmp/rfsbin
echo "hello" > /tmp/ea/a.txt
export RFS_IDENTITY_DIR=/tmp/rfs-id

$MOUNTER $MFLAGS $ADDR $ROOT > /tmp/m.log 2>&1 & MPID=$!
wait_mounter
FP=$(server_pin)
[ -n "$FP" ] && echo "指纹：$FP" || { echo "没有从 mounter 日志里找到指纹"; cat /tmp/m.log; exit 1; }

cleanup(){
  kill -INT ${PA:-0} 2>/dev/null; sleep 1
  kill -INT $MPID 2>/dev/null; sleep 2
  unmount_under "$ROOT"
}
trap cleanup EXIT

echo "===== 1. 直连方式开启 --exec-allow 必须有服务器指纹 ====="
OUT=$(timeout 5 $PROVIDER $ADDR /tmp/ea /tmp/sa --name alice --exec-allow $ALLOW 2>&1 | strip)
echo "$OUT" | grep -q "必须有服务器的证书指纹" && ok "没有指纹时拒绝启动，并说明了原因" || bad "没有指纹也启动了：$OUT"

echo "===== 8(先做). 指纹不对：连不上 ====="
WRONG=$(printf 'ab%.0s' $(seq 32))
timeout 6 $PROVIDER $ADDR /tmp/ea /tmp/sa --name alice --pin "$WRONG" --exec-allow $ALLOW > /tmp/pw.log 2>&1
sleep 1
[ ! -e $ROOT/alice/a.txt ] && ok "指纹不一致时没有挂载成功" || bad "指纹不对居然连上了"

# 这个脚本里的 $RUN 是指向 rfs-mounter 的符号链接（名字叫 rfs-run，见 lib-rfs.sh）；包里已经没有单独的 rfs-run
# 第一次：用 rfs-mounter pair 打印的连接地址（带指纹和一次性口令）配对
$PROVIDER "$(pair_code)" /tmp/ea /tmp/sa --name alice --exec-allow $ALLOW > /tmp/p.log 2>&1 & PA=$!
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

echo "===== 10. 任何命令：--exec-allow '*' + LD_PRELOAD 钩子 ====="
mkdir -p /tmp/localbin /tmp/serverbin /tmp/fakehome /tmp/rfsbin2
printf '#!/bin/sh\necho "local-only:${RFS_EXEC:-none}"\n' > /tmp/localbin/onlylocal;   chmod +x /tmp/localbin/onlylocal
printf '#!/bin/sh\necho "server-only:${RFS_EXEC:-none}"\n' > /tmp/serverbin/serveronly; chmod +x /tmp/serverbin/serveronly
printf '#!/bin/sh\necho "script:${RFS_EXEC:-none}"\n' > /tmp/ea/hello.sh;               chmod +x /tmp/ea/hello.sh
# 本地端的 PATH 里有 onlylocal（服务器 PATH 里没有）；服务器的 PATH 里有 serveronly（本地没有）
# 已经配对过的电脑：旧写法 主机:端口 --pin 也能连
PATH=/tmp/localbin:$PATH $PROVIDER $ADDR /tmp/ea /tmp/sa --name alice --pin "$FP" \
    --exec-allow '*' --exec-deny printenv > /tmp/p2.log 2>&1 & PA=$!
sleep 5
: > /tmp/fakehome/.profile
HOME=/tmp/fakehome $RUN setup --mount-root $ROOT --dir /tmp/rfsbin2 > /tmp/setup.out 2>&1
grep -q "已编译并启用钩子" /tmp/setup.out && ok "rfs-run setup 编译并启用了钩子" || { bad "setup 没能启用钩子"; cat /tmp/setup.out; }
grep -q "RFS_HOOK_ROOT" /tmp/fakehome/.profile && grep -q "init.bash" /tmp/fakehome/.profile && [ -f /tmp/fakehome/.rfs/init.bash ] && ok "shell 配置里写入了钩子环境变量，并安装了 command_not_found / 历史集成脚本" || bad "shell 配置没有写对"
# 像真实的终端一样：先读 ~/.profile，再启动一个已经加载了钩子的 shell 来运行命令
# （交互式终端里 init.bash 会自动重启一次 shell 让它加载钩子；bash -c 不是交互式的，所以这里手动 exec 一次）
in_alice(){ HOME=/tmp/fakehome timeout 30 bash -c '. /tmp/fakehome/.profile; export PATH=/tmp/serverbin:$PATH; cd "$1" && exec bash -c "$2"' _ "$ROOT/alice" "$1" 2>&1; }
[ "$(in_alice './hello.sh')" = "script:1" ] && ok "项目里的脚本 ./hello.sh 在本地执行" || bad "./hello.sh 行为不对：$(in_alice './hello.sh')"
[ "$(in_alice 'onlylocal')" = "local-only:1" ] && ok "只装在你电脑上的命令（服务器上没有）也能直接敲，在本地执行" || bad "onlylocal 行为不对：$(in_alice 'onlylocal')"
[ "$(in_alice 'serveronly')" = "server-only:none" ] && ok "只装在服务器上的命令留在服务器上（本地没有它）" || bad "serveronly 行为不对：$(in_alice 'serveronly')"
[ "$(in_alice "env | grep -c '^RFS_EXEC='")" = "0" ] && ok "env 是包装器，留在服务器上" || bad "env 被拦截了"
[ "$(in_alice "bash -c 'echo \${RFS_EXEC:-none}'")" = "none" ] && ok "shell 本身留在服务器上（Claude Code 的 bash -c 不会被整个搬走）" || bad "bash -c 被整个搬到了本地"
[ -z "$(in_alice 'printenv RFS_EXEC')" ] && ok "--exec-deny 里的命令（printenv）不在本地执行" || bad "--exec-deny 没有生效"
[ "$(cd /tmp && HOME=/tmp/fakehome timeout 30 bash -c '. /tmp/fakehome/.profile; /tmp/ea/hello.sh')" = "script:none" ] && ok "挂载目录之外：钩子不拦截" || bad "挂载目录之外也被拦截了"
printf '#!/bin/sh\necho "late:${RFS_EXEC:-none}"\n' > /tmp/localbin/latecomer; chmod +x /tmp/localbin/latecomer
echo "  （等 35 秒，让本地端发现新装的命令）"; sleep 35
[ "$(in_alice 'latecomer')" = "late:1" ] && ok "本地新装的命令在 30 秒内被自动发现，不用重启" || bad "新装的命令没有被发现：$(in_alice 'latecomer')"
echo "===== 11. 命令历史 ====="
H=$(HOME=/tmp/fakehome $RUN history 100 2>&1)
echo "$H" | grep -q "L  ./hello.sh" && ok "在本地执行的命令记进了历史（L），项目里的程序写成 ./hello.sh" || bad "历史里没有 ./hello.sh：$H"
echo "$H" | grep -q "S  serveronly" && ok "留在服务器上执行的命令也记了（S）" || bad "历史里没有 serveronly（S）"
echo "$H" | grep -q "onlylocal" && ok "通过 command_not_found 在本地执行的命令也记了" || bad "历史里没有 onlylocal"
in_alice './hello.sh' >/dev/null
[ "$(HOME=/tmp/fakehome bash -c ". /tmp/fakehome/.profile; cd $ROOT/alice; $RUN again 2>/dev/null")" = "script:1" ] && ok "rfs-run again 重新运行上一条（./hello.sh）" || bad "again 的行为不对"
[ "$(HOME=/tmp/fakehome bash -c ". /tmp/fakehome/.profile; cd $ROOT/alice; $RUN again 99 2>&1 >/dev/null" | grep -c '没有这一条历史')" = 1 ] && ok "序号不存在时给出明确的提示" || bad "again 99 没有给出提示"
# provider 这一侧的历史（“你的电脑”）：服务器让它执行过什么
PH=$($PROVIDER history 2>&1)
echo "$PH" | grep -q "hello.sh" && ok "rfs-provider history 列出了服务器让你的电脑执行过的命令" || bad "provider 的历史里没有 hello.sh：$PH"
[ "$($PROVIDER rerun 2>/dev/null | tail -1)" != "" ] && ok "rfs-provider rerun 能在本地重新运行" || bad "rfs-provider rerun 没有输出"

echo "===== 12. 服务器上只有一个程序（rfs-run 合并进 rfs-mounter）====="
[ ! -e "$(dirname "$MOUNTER")/rfs-run" ] || [ -L "$(dirname "$MOUNTER")/rfs-run" ] && ok "编译产物里没有单独的 rfs-run 程序（只有测试用的符号链接）" || bad "还编出了单独的 rfs-run"
# 用项目里的脚本测（sh -c 这类 shell 本身按设计留在服务器上）
R=$(cd $ROOT/alice && HOME=/tmp/fakehome timeout 30 $MOUNTER run ./hello.sh 2>&1)
[ "$R" = "script:1" ] && ok "rfs-mounter run <命令>：不用 setup 也能在本地执行" || bad "rfs-mounter run 没有走本地：$R"
[ "$(cd /tmp/ea && HOME=/tmp/fakehome timeout 30 $MOUNTER run ./hello.sh 2>&1)" = "script:none" ] && ok "rfs-mounter run 在挂载目录之外：在服务器上运行" || bad "rfs-mounter run 在挂载目录之外走了本地"
$MOUNTER run --help | grep -q "rfs-run setup" && ok "rfs-mounter run --help 显示命令代理的用法" || bad "rfs-mounter run --help 不对"
$MOUNTER --help 2>&1 | grep -q "rfs-mounter pair" && ok "以 rfs-mounter 的名字调用还是服务器（--help 是服务器的用法）" || bad "rfs-mounter --help 不对"
cmp -s /tmp/rfsbin2/rfs-run "$MOUNTER" && ok "setup 把 rfs-mounter 以 rfs-run 的名字放进了代理目录" || bad "代理目录里的 rfs-run 不是 rfs-mounter"
grep -q "run setup --auto" /tmp/m.log && ok "自动设置运行的是 rfs-mounter 自己（run setup --auto），不需要旁边有 rfs-run" || bad "日志里没有自动设置（见 /tmp/m.log）"
grep -q "没有在 rfs-mounter 旁边找到 rfs-run" /tmp/m.log && bad "还在找旁边的 rfs-run" || ok "日志里没有“找不到 rfs-run”的警告"
O=$(HOME=/tmp/fakehome3 $MOUNTER run setup --auto --dir /tmp/rfsbin3 --no-hook --no-rc 2>&1; HOME=/tmp/fakehome3 $MOUNTER run setup --auto --dir /tmp/rfsbin3 --no-hook --no-rc 2>&1)
echo "$O" | grep -q "内容没有变化" && ok "setup --auto 第二次运行：内容没变就什么都不做" || bad "setup --auto 重复运行的行为不对：$O"
ln -sfn rfs-run /tmp/rfsbin3/zz-proxy-test
[ "$(cd /tmp && PATH=/tmp/rfsbin3:$PATH zz-proxy-test 2>&1)" = "zz-proxy-test: command not found" ] && ok "以别的名字调用就是那条命令的代理（找不到真命令时照常报 command not found，不会调用自己）" || bad "代理名字分流不对：$(cd /tmp && PATH=/tmp/rfsbin3:$PATH zz-proxy-test 2>&1)"
rm -rf /tmp/rfsbin3 /tmp/fakehome3

HOME=/tmp/fakehome $RUN remove --dir /tmp/rfsbin2 >/dev/null 2>&1
grep -q "RFS_HOOK_ROOT" /tmp/fakehome/.profile && bad "remove 没有清理 shell 配置" || ok "rfs-run remove 清理了 shell 配置和钩子"

echo
echo "通过 $PASS 项，失败 $FAIL 项"
[ $FAIL -eq 0 ]
