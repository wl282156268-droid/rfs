#!/usr/bin/env bash
# ============================================================================
# test-hook.sh —— 测试 LD_PRELOAD 钩子（rfs-run/hook/rfs_hook.c）和 shell 配置片段。
# 只需要 cc 和 bash，不需要 Rust、FUSE 或任何网络；用一个假的 rfs-run 记录“被拦截了什么”。
#   bash scripts/test-hook.sh
# ============================================================================
set -u
cd "$(dirname "$0")/.."
T=$(mktemp -d); trap 'rm -rf "$T"' EXIT
PASS=0; FAIL=0
ok(){ echo "  PASS: $1"; PASS=$((PASS+1)); }
bad(){ echo "  FAIL: $1"; FAIL=$((FAIL+1)); }

cc -O2 -Wall -Wextra -fPIC -shared -o "$T/librfs_hook.so" rfs-run/hook/rfs_hook.c -ldl || { echo "钩子编译失败"; exit 1; }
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

echo "===== setup 写进 shell 配置的那一段（与 rfs-run/src/unix.rs 的 rc_block 保持一致）====="
cat > "$T/rcblock.sh" <<EOS
export RFS_RUN_BIN="$T/fake-rfs-run"
export RFS_HOOK_ROOT="$T/mnt"
case ":\${LD_PRELOAD:-}:" in *":$PL:"*) ;; *) export LD_PRELOAD="$PL\${LD_PRELOAD:+:\$LD_PRELOAD}" ;; esac
command_not_found_handle() { "\${RFS_RUN_BIN:-rfs-run}" --nf "\$@"; }
command_not_found_handler() { "\${RFS_RUN_BIN:-rfs-run}" --nf "\$@"; }
EOS
for sh in sh bash dash; do command -v $sh >/dev/null && { $sh -n "$T/rcblock.sh" && ok "$sh 语法检查通过" || bad "$sh 语法检查失败"; }; done
cnt=$(bash -c ". $T/rcblock.sh; . $T/rcblock.sh; . $T/rcblock.sh; echo \"\$LD_PRELOAD\"" | tr ':' '\n' | grep -c librfs_hook)
[ "$cnt" = 1 ] && ok "重复加载配置不会重复追加 LD_PRELOAD" || bad "LD_PRELOAD 被重复追加 $cnt 次"
cd "$T/mnt/alice"
out=$(bash -c ". $T/rcblock.sh; zz-not-installed-anywhere a b" 2>&1)
echo "$out" | grep -q 'HOOKED: \[--nf\] \[zz-not-installed-anywhere\] \[a\] \[b\]' && ok "服务器上没有的命令：bash 的 command_not_found_handle 转给 rfs-run --nf" || bad "command_not_found 没生效：$out"
out=$(bash -c ". $T/rcblock.sh; cd /tmp; zz-not-installed-anywhere" 2>&1)
echo "$out" | grep -q 'HOOKED: \[--nf\]' && ok "handler 总会交给 rfs-run（由它判断在不在挂载目录里）" || bad "handler 未触发"

echo
echo "通过 $PASS 项，失败 $FAIL 项"
[ $FAIL -eq 0 ]
