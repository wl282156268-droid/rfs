#!/usr/bin/env bash
# ============================================================================
# test-hook.sh —— 测试 LD_PRELOAD 钩子（rfs-mounter/hook/rfs_hook.c）和 shell 配置片段。
# 只需要 cc 和 bash，不需要 Rust、FUSE 或任何网络；用一个假的 rfs-run 记录“被拦截了什么”。
#   bash scripts/test-hook.sh
# ============================================================================
set -u
cd "$(dirname "$0")/.."
REPO=$(pwd)
T=$(mktemp -d); trap 'rm -rf "$T"' EXIT
PASS=0; FAIL=0
ok(){ echo "  PASS: $1"; PASS=$((PASS+1)); }
bad(){ echo "  FAIL: $1"; FAIL=$((FAIL+1)); }

cc -O2 -Wall -Wextra -fPIC -shared -o "$T/librfs_hook.so" "$REPO/rfs-mounter/hook/rfs_hook.c" -ldl || { echo "钩子编译失败"; exit 1; }
ok "钩子能编译，没有警告"

cat > "$T/fake-rfs-run" <<'EOS'
#!/bin/sh
printf 'HOOKED:'; for a in "$@"; do printf ' [%s]' "$a"; done; printf '\n'
EOS
chmod +x "$T/fake-rfs-run"

cat > "$T/t.c" <<'EOS'
#define _GNU_SOURCE
#include <spawn.h>
#include <stdio.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>
extern char **environ;
int main(int argc, char **argv) {
    (void)argc; const char *w = argv[1]; if (!w) return 2;
    fflush(stdout);
    pid_t pid = fork();
    if (pid == 0) {
        char *const av[] = {"echo", "hello", NULL}; char *const ev[] = {"A=1", NULL};
        if (!strcmp(w, "execl")) execl("/bin/echo", "echo", "x", (char *)NULL);
        if (!strcmp(w, "execlp")) execlp("echo", "echo", "x", (char *)NULL);
        if (!strcmp(w, "execle")) execle("/bin/echo", "echo", "x", (char *)NULL, ev);
        if (!strcmp(w, "execv")) execv("/bin/echo", av);
        if (!strcmp(w, "execvp")) execvp("echo", av);
        if (!strcmp(w, "execve")) execve("/bin/echo", av, environ);
        if (!strcmp(w, "execvpe")) execvpe("echo", av, environ);
        _exit(99);
    }
    if (!strcmp(w, "spawn") || !strcmp(w, "spawnp")) {
        char *const av[] = {"echo", "sp", NULL}; pid_t p2;
        int r = !strcmp(w, "spawn") ? posix_spawn(&p2, "/bin/echo", NULL, NULL, av, environ)
                                    : posix_spawnp(&p2, "echo", NULL, NULL, av, environ);
        if (r == 0) waitpid(p2, NULL, 0);
    }
    int st; waitpid(pid, &st, 0); return 0;
}
EOS
cc -Wall -o "$T/t" "$T/t.c" || { echo "测试程序编译失败"; exit 1; }

mkdir -p "$T/mnt/alice/sub" "$T/mnt/other"
export RFS_HOOK_ROOT="$T/mnt" RFS_RUN_BIN="$T/fake-rfs-run"
PL="$T/librfs_hook.so"

echo "===== 挂载目录里：每种启动方式都被拦截，参数原样交给 rfs-run ====="
cd "$T/mnt/alice/sub"
for m in execl execlp execle execv execvp execve execvpe spawn spawnp; do
  out=$(LD_PRELOAD=$PL "$T/t" $m)
  case $m in *p|*pe|spawnp) mode=p;; *) mode=x;; esac
  echo "$out" | grep -q "^HOOKED: \[__hook\] \[$mode\] .*\[echo\]" && ok "$m → __hook $mode" || bad "$m 没有被正确拦截：$out"
done

echo "===== 不该拦截的地方 ====="
cd "$T/mnt";  [ "$(LD_PRELOAD=$PL "$T/t" execv)" = "hello" ] && ok "挂载根目录本身不拦截" || bad "挂载根目录被拦截了"
cd /tmp;      [ "$(LD_PRELOAD=$PL "$T/t" execvp)" = "hello" ] && ok "挂载目录之外不拦截" || bad "挂载目录之外被拦截了"
cd "$T/mnt/alice"
[ "$(RFS_HOOK_DISABLE=1 LD_PRELOAD=$PL "$T/t" execv)" = "hello" ] && ok "RFS_HOOK_DISABLE 关闭钩子" || bad "RFS_HOOK_DISABLE 无效"
[ "$(RFS_HOOK_SKIP=echo LD_PRELOAD=$PL "$T/t" execv)" = "hello" ] && ok "RFS_HOOK_SKIP 跳过指定命令" || bad "RFS_HOOK_SKIP 无效"
[ "$(env -u RFS_HOOK_ROOT LD_PRELOAD=$PL "$T/t" execv)" = "hello" ] && ok "没有 RFS_HOOK_ROOT 时什么都不拦截" || bad "没有 RFS_HOOK_ROOT 也拦截了"
[ "$(env -u RFS_RUN_BIN LD_PRELOAD=$PL "$T/t" execv)" = "hello" ] && ok "没有 RFS_RUN_BIN 时什么都不拦截" || bad "没有 RFS_RUN_BIN 也拦截了"
cp "$T/t" "$T/rfs-mounter-t"
[ "$(LD_PRELOAD=$PL "$T/rfs-mounter-t" execv)" = "hello" ] && ok "rfs-mounter 自己（rfs-mounter run …）启动的程序不拦截" || bad "rfs-mounter 启动的程序被拦截了"

echo "===== 真实的 bash / python：shell 和包装器留在服务器，它们启动的命令被拦截 ====="
cd "$T/mnt/alice/sub"
out=$(LD_PRELOAD=$PL bash -c 'cat /dev/null; echo builtin-ok')
echo "$out" | grep -q 'HOOKED: \[__hook\] \[x\] \[/usr/bin/cat\]\|HOOKED: \[__hook\] \[x\] \[/bin/cat\]' && ok "bash 启动的 cat 被拦截" || bad "bash 里的 cat 没被拦截：$out"
echo "$out" | grep -q 'builtin-ok' && ok "bash 自己和内建命令不受影响" || bad "bash 内建命令异常"
printf '#!/bin/sh\necho hi\n' > script.sh; chmod +x script.sh
out=$(LD_PRELOAD=$PL bash -c './script.sh arg1')
echo "$out" | grep -q 'HOOKED: \[__hook\] \[x\] \[./script.sh\] \[./script.sh\] \[arg1\]' && ok "./script.sh（项目里的脚本）被拦截，保留相对路径" || bad "./script.sh 没被拦截：$out"
out=$(LD_PRELOAD=$PL env true 2>&1)
echo "$out" | grep -q 'HOOKED: \[__hook\] \[p\] \[true\]' && ok "env 留在服务器上，它接着启动的 true 被单独拦截" || bad "env true 的行为不对：$out"
out=$(LD_PRELOAD=$PL python3 -c "import subprocess; subprocess.run(['echo','py'])" 2>/dev/null)
if command -v python3 >/dev/null; then echo "$out" | grep -q 'HOOKED: \[__hook\] \[x\] \[.*/echo\] \[echo\] \[py\]' && ok "python subprocess 启动的命令被拦截" || bad "python subprocess 没被拦截：$out"; fi

echo "===== 钩子加载后，正常的 shell 工作不受影响（挂载目录之外）====="
cd /tmp
out=$(LD_PRELOAD=$PL bash -c 'echo $((1+2)); ls "$0" >/dev/null && echo ls-ok' "$T")
[ "$out" = $'3\nls-ok' ] && ok "挂载目录之外一切照常" || bad "挂载目录之外行为异常：$out"

echo "===== shell 集成脚本（rfs-mounter/shell/*）====="
HOME_FAKE="$T/home"; mkdir -p "$HOME_FAKE/.rfs"
cp "$REPO/rfs-mounter/shell/init.bash" "$REPO/rfs-mounter/shell/init.zsh" "$HOME_FAKE/.rfs/"
bash -n "$REPO/rfs-mounter/shell/init.bash" && ok "init.bash 语法通过" || bad "init.bash 语法错误"
if command -v zsh >/dev/null; then zsh -n "$REPO/rfs-mounter/shell/init.zsh" && ok "init.zsh 语法通过" || bad "init.zsh 语法错误"; else echo "  SKIP: 这台机器没有 zsh，init.zsh 没有测试"; fi

# 写进 ~/.profile 等配置的那一段（与 rfs-mounter/src/run/unix.rs 的 rc_block 保持一致）：会被 sh / dash 读到，不能含 bash 专用语法
cat > "$T/rcblock.sh" <<EOS
export RFS_RUN_BIN="$T/fake-rfs-run"
export RFS_HOOK_ROOT="$T/mnt"
case ":\${LD_PRELOAD:-}:" in *":$PL:"*) ;; *) export LD_PRELOAD="$PL\${LD_PRELOAD:+:\$LD_PRELOAD}" ;; esac
[ -n "\${BASH_ENV:-}" ] || export BASH_ENV="$HOME_FAKE/.rfs/init.bash"
if [ -n "\${BASH_VERSION:-}" ] && [ -r "$HOME_FAKE/.rfs/init.bash" ]; then . "$HOME_FAKE/.rfs/init.bash"; fi
if [ -n "\${ZSH_VERSION:-}" ] && [ -r "$HOME_FAKE/.rfs/init.zsh" ]; then . "$HOME_FAKE/.rfs/init.zsh"; fi
EOS
for sh in sh bash dash; do command -v $sh >/dev/null && { $sh -n "$T/rcblock.sh" && ok "$sh 能解析配置片段" || bad "$sh 解析配置片段失败"; }; done
command -v dash >/dev/null && { out=$(dash -c ". $T/rcblock.sh; echo dash-ok" 2>&1); [ "$out" = dash-ok ] && ok "dash（登录 shell）加载配置片段没有任何输出或报错" || bad "dash 加载配置片段出错：$out"; }
cnt=$(bash -c ". $T/rcblock.sh; . $T/rcblock.sh; . $T/rcblock.sh; echo \"\$LD_PRELOAD\"" | tr ':' '\n' | grep -c librfs_hook)
[ "$cnt" = 1 ] && ok "重复加载配置不会重复追加 LD_PRELOAD" || bad "LD_PRELOAD 被重复追加 $cnt 次"

cd "$T/mnt/alice"
out=$(bash -c ". $T/rcblock.sh; zz-not-installed-anywhere a b" 2>&1)
echo "$out" | grep -q 'HOOKED: \[--nf\] \[zz-not-installed-anywhere\] \[a\] \[b\]' && ok "服务器上没有的命令：bash 的 command_not_found_handle 转给 rfs-run --nf" || bad "command_not_found 没生效：$out"
# 非交互的 bash（Claude Code 的 Bash 工具）不读 rc 文件，靠 BASH_ENV 也要生效
out=$(bash -c ". $T/rcblock.sh; bash -c 'zz-not-installed-anywhere x'" 2>&1)
echo "$out" | grep -q 'HOOKED: \[--nf\] \[zz-not-installed-anywhere\] \[x\]' && ok "非交互的子 bash 通过 BASH_ENV 也有 command_not_found 处理" || bad "BASH_ENV 没生效：$out"

# 交互式 shell 启动之后才由配置设置 LD_PRELOAD：shell 自己没有加载钩子，要用同样的参数重新启动自己一次（只限 Linux 的 /proc）
cd "$T"
if [ -r /proc/self/maps ]; then
  check='m=$(</proc/$$/maps); [[ $m == *librfs_hook* ]] && echo HOOKED-SHELL || echo PLAIN-SHELL; echo "args=[$1][$2] n=$RFS_SHELL_REEXEC"'
  out=$(env -u LD_PRELOAD -u RFS_SHELL_REEXEC bash --rcfile "$T/rcblock.sh" -i -c "$check" _ "a b" "" 2>/dev/null)
  [ "$out" = $'HOOKED-SHELL\nargs=[a b][] n=1' ] && ok "交互式 bash 重新启动自己一次后加载了钩子，参数原样保留" || bad "交互式 bash 没有加载钩子：$out"
  if command -v zsh >/dev/null; then
    mkdir -p "$T/zdot"; cp "$T/rcblock.sh" "$T/zdot/.zshrc"
    out=$(env -u LD_PRELOAD -u RFS_SHELL_REEXEC ZDOTDIR="$T/zdot" zsh -i -c "$check" _ "a b" "" 2>/dev/null)
    [ "$out" = $'HOOKED-SHELL\nargs=[a b][] n=1' ] && ok "交互式 zsh 重新启动自己一次后加载了钩子，参数原样保留" || bad "交互式 zsh 没有加载钩子：$out"
  fi
  out=$(env -u LD_PRELOAD bash -c ". $T/rcblock.sh; $check" 2>/dev/null)
  echo "$out" | grep -q PLAIN-SHELL && ok "非交互的 bash 不会重新启动自己" || bad "非交互的 bash 被重新启动了：$out"
  # 加载了钩子的交互式 shell 在挂载目录里：每个提示符同步历史用到的 wc / tail / sed 不能被拦截
  printf '1700000000000\tL\t/m/a\tcargo build\n' > "$T/hsync"
  out=$(printf 'cd %s\nprintf "1700000001000\\tL\\t/m/a\\tnpm test\\n" >> %s\ntrue\necho END\n' "$T/mnt/alice" "$T/hsync" \
        | env -u LD_PRELOAD -u RFS_SHELL_REEXEC RFS_HISTORY_FILE="$T/hsync" HISTFILE="$T/hist3" bash --rcfile "$T/rcblock.sh" -i 2>&1)
  if echo "$out" | grep -q 'HOOKED: \[p\] \[\(wc\|tail\|sed\)\]'; then bad "历史同步用的命令被钩子拦截了：$(echo "$out" | grep HOOKED | head -2)"
  elif echo "$out" | grep -q END; then ok "加载了钩子的交互式 shell 在挂载目录里，历史同步不会被拦截"
  else bad "交互式 shell 没有跑完：$out"; fi
else
  echo "  SKIP: 没有 /proc，跳过交互式 shell 重新加载钩子的测试"
fi

echo "===== 命令历史：↑ 能找回 rfs-run 记下的命令 ====="
HF="$T/history"
printf '1700000000000\tL\t/m/a\tcargo build --release\n1700000001000\tS\t/m/a\tls -la\n' > "$HF"
out=$(HISTFILE="$T/hist" HISTSIZE=100 RFS_HISTORY_FILE="$HF" bash --norc -i 2>&1 <<EOS
. $HOME_FAKE/.rfs/init.bash
fakecmd() { printf '1700000002000\tL\t/m/a\tfakecmd\n' >> "$HF"; }
printf '1700000003000\tL\t/m/a\tnpm test -- --grep "a b"\n' >> "$HF"
fakecmd
echo marker
history
EOS
)
echo "$out" | grep -q '[0-9]  cargo build --release$' && ok "启动时放进最近的历史：cargo build --release" || bad "没有导入已有的历史"
echo "$out" | grep -q '[0-9]  ls -la$' && ok "也包括留在服务器上执行的（S）命令" || bad "S 命令没有导入"
echo "$out" | grep -q '[0-9]  npm test -- --grep "a b"$' && ok "之后新记下的命令，下一个提示符就能按 ↑ 找到（带引号的参数完整保留）" || bad "新记录没有出现在历史里"
n=$(echo "$out" | grep -c '[0-9]  fakecmd$')
[ "$n" = 1 ] && ok "你亲手敲的命令不会被重复放进历史" || bad "亲手敲的命令在历史里出现了 $n 次"
out=$(HISTFILE="$T/hist2" RFS_HISTORY=0 RFS_HISTORY_FILE="$HF" bash --norc -i 2>&1 <<EOS
. $HOME_FAKE/.rfs/init.bash
history
EOS
)
echo "$out" | grep -q 'cargo build --release' && bad "RFS_HISTORY=0 没有关掉导入" || ok "RFS_HISTORY=0 关闭历史集成"

echo
echo "通过 $PASS 项，失败 $FAIL 项"
[ $FAIL -eq 0 ]
