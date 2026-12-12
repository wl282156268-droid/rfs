/*
 * librfs_hook.so —— 通过 LD_PRELOAD 加载，拦截“启动程序”的调用（execve、execv、execvp、execvpe、execl*、
 * posix_spawn、posix_spawnp）。
 *
 * 当前进程的工作目录在 rfs 挂载目录里时，不直接启动程序，而是改成启动
 *     rfs-run __hook <p|x> <file> <argv0> [参数...]
 * 由 rfs-run 判断：该在你的电脑上执行，还是退回服务器照常运行（它会按原来的参数原样 exec，效果和没拦截一样）。
 *
 * 这样“挂载目录里运行的任何命令”——包括只装在你电脑上的工具、./gradlew 这样的项目脚本、
 * 刚在本地编出来的 target/debug/app——都不需要提前建立代理。
 *
 * 它由 `rfs-run setup`（rfs-mounter 自动运行）用服务器上的 cc 编译（源码就内置在 rfs-mounter 里；rfs-run 是
 * rfs-mounter 以这个名字被调用时的身份）。
 *   Linux：通过 LD_PRELOAD 加载，直接覆盖这些函数（`cc -shared -fPIC`）。
 *   macOS：通过 DYLD_INSERT_LIBRARIES 加载，用 dyld 的 __interpose 机制替换（`cc -dynamiclib`）。
 *          SIP 保护的程序（/bin/zsh、/bin/sh、/usr/bin/env ……）启动时会丢掉 DYLD_INSERT_LIBRARIES，钩子就断了。
 *          所以 macOS 上钩子还多做一件事（“接力”）：要启动的是这些受保护的 shell / env，或者脚本第一行（#!）写的是它们时，
 *          改为启动不受保护的同类程序（Homebrew 的 zsh、bash，rfs-run 自带的 env），钩子就能一路传下去。
 *          对照表由 `rfs-run setup` 找好写进 RFS_HOOK_SHELLS；没有对照表时什么都不换。
 * 环境变量：
 *   RFS_HOOK_ROOT     rfs 挂载根目录；没有设置就什么都不拦截
 *   RFS_HOOK_MOUNTS   挂载清单文件（rfs-mounter 写的，一行一个挂载点，同路径挂载的目录散在各处，靠它认）；
 *                     没设置时依次找 $RFS_EXEC_SOCK.mounts、/tmp/rfs-exec-<自己的 uid>.sock.mounts、/tmp/rfs-exec-0.sock.mounts。
 *                     只认属于自己或 root 的文件
 *   RFS_RUN_BIN       rfs-run 的路径（代理目录里那份以 rfs-run 命名的 rfs-mounter）
 *   RFS_HOOK_SKIP     追加：这些命令名永远不拦截（逗号分隔）
 *   RFS_HOOK_DISABLE  设置了就整个关闭
 *   RFS_HOOK_SHELLS   （macOS）接力对照表：`/bin/zsh=/opt/homebrew/bin/zsh:/bin/sh=/opt/homebrew/bin/bash:…`
 *   RFS_HOOK_PID      （macOS）钩子加载时写入当前进程号，shell 集成脚本据此判断“这个 shell 自己有没有加载钩子”
 *
 * 实现上刻意保持简单：不 malloc（exec 前的子进程里不安全），只用栈；拿不准的情况一律放行原调用。
 */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <limits.h>
#include <spawn.h>
#include <stdarg.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

#ifndef PATH_MAX
#define PATH_MAX 4096
#endif

#ifdef __APPLE__
/* 动态库里不能直接引用 environ；用 _NSGetEnviron() */
#include <crt_externs.h>
#include <mach-o/dyld.h>
#define ENVIRON (*_NSGetEnviron())
/* macOS 的 dyld 不是靠“同名覆盖”，而是靠 __DATA,__interpose 表：定义同名的函数会和系统的冲突，所以用别的名字 */
#define HOOK(n) rfs_hook_##n
#define DYLD_INTERPOSE(_replacement, _replacee)                                              \
    __attribute__((used)) static struct {                                                    \
        const void *replacement;                                                             \
        const void *replacee;                                                                \
    } _interpose_##_replacee __attribute__((section("__DATA,__interpose"))) = {              \
        (const void *)(unsigned long)&_replacement, (const void *)(unsigned long)&_replacee};
#else
extern char **environ;
#define ENVIRON environ
#define HOOK(n) n
#endif

/* macOS 上才需要“接力”（见文件开头）。测试脚本在 Linux 上用 -DRFS_HOOK_SHELL_MAP 编一份来测这段逻辑；
 * Linux 的正式版本不包含它，行为和以前完全一样。 */
#if defined(__APPLE__) && !defined(RFS_HOOK_SHELL_MAP)
#define RFS_HOOK_SHELL_MAP 1
#endif

typedef int (*execve_fn)(const char *, char *const[], char *const[]);
typedef int (*execvp_fn)(const char *, char *const[]);
typedef int (*spawn_fn)(pid_t *, const char *, const posix_spawn_file_actions_t *,
                        const posix_spawnattr_t *, char *const[], char *const[]);

static execve_fn real_execve;
static execve_fn real_execvpe;
static execvp_fn real_execvp;
static spawn_fn real_posix_spawn;
static spawn_fn real_posix_spawnp;

/* 当前进程就是 rfs-run 自己（或者指向它的代理）：它启动的任何程序都不拦截。
 * 不能只靠 rfs-run 设置的 RFS_HOOK_DISABLE：rfs-run 启动真正的命令时会把这个变量从新环境里去掉，
 * 而 Rust 的 exec 先换掉 environ 再调用 execvp，钩子读到的已经是新环境，结果又被拦截回 rfs-run，无限循环。 */
static int self_is_runner;

static int self_exe(char out[PATH_MAX]) {
#ifdef __APPLE__
    char tmp[PATH_MAX];
    uint32_t sz = sizeof tmp;
    if (_NSGetExecutablePath(tmp, &sz) != 0) return 0;
    return realpath(tmp, out) != NULL;
#else
    char tmp[PATH_MAX];
    ssize_t n = readlink("/proc/self/exe", tmp, sizeof tmp - 1);
    if (n <= 0) return 0;
    tmp[n] = 0;
    return realpath(tmp, out) != NULL;
#endif
}

__attribute__((constructor)) static void rfs_hook_init(void) {
    {
        const char *bin = getenv("RFS_RUN_BIN");
        char me[PATH_MAX], target[PATH_MAX];
        if (self_exe(me)) {
            if (bin && *bin && realpath(bin, target) && strcmp(me, target) == 0) self_is_runner = 1;
            /* rfs-run 已经合并进 rfs-mounter：`rfs-mounter run <命令>` 和 rfs-mounter 本身也一样不拦截 */
            const char *base = strrchr(me, '/');
            base = base ? base + 1 : me;
            if (strncmp(base, "rfs-mounter", 11) == 0) self_is_runner = 1;
        }
    }
#ifdef RFS_HOOK_SHELL_MAP
    {
        /* 告诉 shell 集成脚本：这个进程加载了钩子（子进程继承到的是父进程的号，对不上就说明它自己没加载） */
        char pid[24];
        snprintf(pid, sizeof pid, "%ld", (long)getpid());
        setenv("RFS_HOOK_PID", pid, 1);
    }
#endif
#ifdef __APPLE__
    /* dyld 的 interpose 不作用于本动态库自己，所以这里直接引用就是系统原来的函数 */
    real_execve = execve;
    real_execvp = execvp;
    real_execvpe = NULL; /* macOS 没有 execvpe */
    real_posix_spawn = posix_spawn;
    real_posix_spawnp = posix_spawnp;
#else
    real_execve = (execve_fn)dlsym(RTLD_NEXT, "execve");
    real_execvp = (execvp_fn)dlsym(RTLD_NEXT, "execvp");
    real_execvpe = (execve_fn)dlsym(RTLD_NEXT, "execvpe");
    real_posix_spawn = (spawn_fn)dlsym(RTLD_NEXT, "posix_spawn");
    real_posix_spawnp = (spawn_fn)dlsym(RTLD_NEXT, "posix_spawnp");
#endif
}

/* 永远不拦截的命令：shell、包装器、以及这套工具自己。它们留在服务器上，它们接着启动的命令会被单独判断。 */
static const char *const always_skip[] = {
    "sh", "bash", "zsh", "dash", "ash", "fish", "ksh", "mksh", "csh", "tcsh", "busybox",
    "env", "sudo", "su", "doas", "rfs-run", "rfs-mounter", "rfs-provider", "claude", NULL};

static int in_skip_env(const char *base) {
    const char *list = getenv("RFS_HOOK_SKIP");
    if (!list || !*list) return 0;
    size_t bl = strlen(base);
    while (*list) {
        const char *end = strchr(list, ',');
        size_t n = end ? (size_t)(end - list) : strlen(list);
        if (n == bl && strncmp(list, base, n) == 0) return 1;
        if (!end) break;
        list = end + 1;
    }
    return 0;
}

static int is_skipped(const char *base) {
    for (int i = 0; always_skip[i]; i++)
        if (strcmp(always_skip[i], base) == 0) return 1;
    return in_skip_env(base);
}

/* cwd 是不是 dir 本身或在它里面（dir 不带结尾的 /） */
static int path_under(const char *cwd, const char *dir, size_t dl) {
    while (dl > 1 && dir[dl - 1] == '/') dl--;
    if (dl == 0 || dir[0] != '/') return 0;
    if (strncmp(cwd, dir, dl) != 0) return 0;
    return cwd[dl] == '/' || cwd[dl] == 0;
}

/* 在挂载清单文件里找包含 cwd 的挂载点。文件不存在、不属于自己或 root、太大，都当作没有 */
static int in_mounts_file(const char *file, const char *cwd) {
    int fd = open(file, O_RDONLY | O_CLOEXEC);
    if (fd < 0) return 0;
    struct stat st;
    char buf[16384];
    ssize_t n = -1;
    if (fstat(fd, &st) == 0 && S_ISREG(st.st_mode) && (st.st_uid == geteuid() || st.st_uid == 0) &&
        st.st_size < (off_t)sizeof buf)
        n = read(fd, buf, sizeof buf - 1);
    close(fd);
    if (n <= 0) return 0;
    buf[n] = 0;
    char *line = buf;
    while (*line) {
        char *nl = strchr(line, '\n');
        size_t len = nl ? (size_t)(nl - line) : strlen(line);
        if (len > 1 && path_under(cwd, line, len)) return 1;
        if (!nl) break;
        line = nl + 1;
    }
    return 0;
}

/* 当前工作目录是否在 rfs 挂载里：严格位于挂载根目录之内（挂载根目录本身不算：那里面没有“名字”），
 * 或者在挂载清单里的某个挂载点里（挂载点本身也算：同路径挂载时它就是项目目录） */
static int cwd_in_mount(void) {
    const char *root = getenv("RFS_HOOK_ROOT");
    if (!root || !*root) return 0;
    char cwd[PATH_MAX];
    if (!getcwd(cwd, sizeof cwd)) return 0;
    size_t rl = strlen(root);
    while (rl > 1 && root[rl - 1] == '/') rl--;
    if (strncmp(cwd, root, rl) == 0 && cwd[rl] == '/') return 1;

    const char *mf = getenv("RFS_HOOK_MOUNTS");
    if (mf && *mf) return in_mounts_file(mf, cwd);
    char f[PATH_MAX];
    const char *sock = getenv("RFS_EXEC_SOCK");
    if (sock && *sock) {
        snprintf(f, sizeof f, "%s.mounts", sock);
        return in_mounts_file(f, cwd);
    }
    snprintf(f, sizeof f, "/tmp/rfs-exec-%ld.sock.mounts", (long)geteuid());
    if (in_mounts_file(f, cwd)) return 1;
    return geteuid() != 0 && in_mounts_file("/tmp/rfs-exec-0.sock.mounts", cwd);
}

/* 要拦截就返回 rfs-run 的路径，否则返回 NULL */
static const char *redirect_target(const char *file) {
    if (!file || !*file) return NULL;
    if (self_is_runner || getenv("RFS_HOOK_DISABLE")) return NULL;
    const char *bin = getenv("RFS_RUN_BIN");
    if (!bin || !*bin) return NULL;
    /* 启动的就是 rfs-run 自己（不管它叫什么名字）：绝不拦截，否则 command_not_found 处理会无限递归 */
    if (strcmp(file, bin) == 0) return NULL;
    const char *base = strrchr(file, '/');
    base = base ? base + 1 : file;
    if (is_skipped(base)) return NULL;
    if (!cwd_in_mount()) return NULL;
    return bin;
}


#ifdef RFS_HOOK_SHELL_MAP
/* ---- 接力：受 SIP 保护的 shell / env 换成不受保护的同类程序（只在 macOS 上启用，见文件开头） ---- */

/* 接力是否开启：有对照表，并且没被用户关掉（rfs-run 自己设的 RFS_HOOK_DISABLE 不算：它启动的程序仍要接力） */
static const char *shell_map(void) {
    const char *m = getenv("RFS_HOOK_SHELLS");
    if (!m || !*m) return NULL;
    if (getenv("RFS_HOOK_DISABLE") && !self_is_runner) return NULL;
    return m;
}

/* 在对照表 `a=b:c=d` 里找 path，找到并且目标可执行就把目标写进 out */
static int map_lookup(const char *map, const char *path, char out[PATH_MAX]) {
    size_t pl = strlen(path);
    const char *p = map;
    while (*p) {
        const char *end = strchr(p, ':');
        size_t n = end ? (size_t)(end - p) : strlen(p);
        const char *eq = memchr(p, '=', n);
        if (eq && (size_t)(eq - p) == pl && strncmp(p, path, pl) == 0) {
            size_t vl = n - pl - 1;
            if (vl > 0 && vl < PATH_MAX) {
                memcpy(out, eq + 1, vl);
                out[vl] = 0;
                return access(out, X_OK) == 0;
            }
            return 0;
        }
        if (!end) break;
        p = end + 1;
    }
    return 0;
}

/* 按 PATH 找按名字启动的程序（execvp 的规则，只认可执行的普通文件） */
static int search_path(const char *file, char out[PATH_MAX]) {
    const char *path = getenv("PATH");
    if (!path || !*path) path = "/usr/bin:/bin";
    size_t fl = strlen(file);
    while (*path) {
        const char *end = strchr(path, ':');
        size_t n = end ? (size_t)(end - path) : strlen(path);
        if (n == 0) { /* 空项 = 当前目录 */
            if (fl + 3 < PATH_MAX) { out[0] = '.'; out[1] = '/'; memcpy(out + 2, file, fl + 1); }
        } else if (n + fl + 2 < PATH_MAX) {
            memcpy(out, path, n);
            out[n] = '/';
            memcpy(out + n + 1, file, fl + 1);
        } else {
            out[0] = 0;
        }
        if (out[0] && access(out, X_OK) == 0) return 1;
        if (!end) break;
        path = end + 1;
    }
    return 0;
}

/* 读脚本第一行 `#!解释器 [参数...]`。参数按空白分开，和 macOS 内核的做法一样（Linux 内核把剩下的整段当成一个参数）。
 * 参数指向 buf 里，最多 MAX_SHEBANG_ARGS 个，多了就不管（交给内核） */
#define MAX_SHEBANG_ARGS 8
static int read_shebang(const char *path, char interp[PATH_MAX], char buf[256], char *sargs[MAX_SHEBANG_ARGS], int *nsargs) {
    int fd = open(path, O_RDONLY | O_CLOEXEC);
    if (fd < 0) return 0;
    ssize_t n = read(fd, buf, 255);
    close(fd);
    if (n < 4 || buf[0] != '#' || buf[1] != '!') return 0;
    buf[n] = 0;
    char *nl = memchr(buf, '\n', (size_t)n);
    if (!nl) return 0; /* 第一行太长：拿不准就不管 */
    *nl = 0;
    if (nl > buf && nl[-1] == '\r') nl[-1] = 0;
    char *p = buf + 2;
    while (*p == ' ' || *p == '\t') p++;
    char *q = p;
    while (*q && *q != ' ' && *q != '\t') q++;
    size_t il = (size_t)(q - p);
    if (il == 0 || il >= PATH_MAX) return 0;
    memcpy(interp, p, il);
    interp[il] = 0;
    *nsargs = 0;
    while (*q) {
        while (*q == ' ' || *q == '\t') *q++ = 0;
        if (!*q) break;
        if (*nsargs >= MAX_SHEBANG_ARGS) return 0;
        sargs[(*nsargs)++] = q;
        while (*q && *q != ' ' && *q != '\t') q++;
    }
    return 1;
}

/* 要不要接力。返回 0：不用；1：直接换程序（argv 不变，out 是新程序）；
 * 2：脚本的解释器要换（out 是新解释器，interp / sargs 是第一行里写的） */
static int relay_plan(int search, const char *file, char out[PATH_MAX], char resolved[PATH_MAX],
                      char interp[PATH_MAX], char buf[256], char *sargs[MAX_SHEBANG_ARGS], int *nsargs) {
    const char *map = shell_map();
    if (!map || !file || !*file) return 0;
    const char *path = file;
    if (search && !strchr(file, '/')) {
        if (!search_path(file, resolved)) return 0;
        path = resolved;
    } else {
        size_t l = strlen(file);
        if (l >= PATH_MAX) return 0;
        memcpy(resolved, file, l + 1);
    }
    if (map_lookup(map, path, out)) return 1;
    if (read_shebang(path, interp, buf, sargs, nsargs) && map_lookup(map, interp, out)) return 2;
    return 0;
}

/* 脚本：新的 argv = 解释器 [参数...] 脚本路径 原来的参数...（和内核处理 #! 的方式一样） */
#define BUILD_SCRIPT_ARGV(nargv, interp, sargs, nsargs, script, argv, argc)      \
    char *nargv[(argc) + MAX_SHEBANG_ARGS + 3];                                  \
    do {                                                                         \
        int i_ = 0;                                                              \
        nargv[i_++] = (char *)(interp);                                          \
        for (int k_ = 0; k_ < (nsargs); k_++) nargv[i_++] = (sargs)[k_];         \
        nargv[i_++] = (char *)(script);                                          \
        for (int k_ = 1; k_ < (argc); k_++) nargv[i_++] = (argv)[k_];            \
        nargv[i_] = NULL;                                                        \
    } while (0)
#endif

static int count_args(char *const argv[]) {
    int n = 0;
    while (argv && argv[n]) n++;
    return n;
}

/* 参数太多时放弃拦截，避免栈溢出（ARG_MAX 通常是 2MB） */
#define MAX_HOOK_ARGS 20000

/* 在栈上构造新的 argv：rfs-run __hook <p|x> <file> <argv0> 参数... */
#define BUILD_ARGV(nargv, bin, search, file, argv, argc)                         \
    char *nargv[(argc) + 6];                                                     \
    do {                                                                         \
        int i_ = 0;                                                              \
        nargv[i_++] = (char *)(bin);                                             \
        nargv[i_++] = (char *)"__hook";                                          \
        nargv[i_++] = (char *)((search) ? "p" : "x");                            \
        nargv[i_++] = (char *)(file);                                            \
        nargv[i_++] = (argc) > 0 ? (argv)[0] : (char *)(file);                   \
        for (int k_ = 1; k_ < (argc); k_++) nargv[i_++] = (argv)[k_];            \
        nargv[i_] = NULL;                                                        \
    } while (0)

static int do_execve(int search, const char *file, char *const argv[], char *const envp[]) {
#ifdef RFS_HOOK_SHELL_MAP
    /* exec 不换进程号：新程序如果没加载钩子（受 SIP 保护），继承来的 RFS_HOOK_PID 会恰好等于它自己的号，
     * shell 集成脚本就会误以为钩子已经加载。所以 exec 之前去掉它（加载了钩子的新程序会重新写上） */
    if (envp == ENVIRON) unsetenv("RFS_HOOK_PID");
#endif
    if (real_execve) {
        const char *bin = redirect_target(file);
        int argc = count_args(argv);
        if (bin && argc <= MAX_HOOK_ARGS) {
            BUILD_ARGV(nargv, bin, search, file, argv, argc);
            return real_execve(bin, nargv, envp);
        }
#ifdef RFS_HOOK_SHELL_MAP
        if (!bin && argc <= MAX_HOOK_ARGS) {
            char out[PATH_MAX], resolved[PATH_MAX], interp[PATH_MAX], buf[256], *sargs[MAX_SHEBANG_ARGS];
            int nsargs = 0;
            int r = relay_plan(search, file, out, resolved, interp, buf, sargs, &nsargs);
            if (r == 1) {
                real_execve(out, argv, envp); /* 失败了就照原样启动 */
            } else if (r == 2) {
                BUILD_SCRIPT_ARGV(nargv, interp, sargs, nsargs, resolved, argv, argc);
                /* argv[0] 是第一行里写的解释器（/bin/sh），新程序按它的名字决定行为（bash 叫 sh 时进入 POSIX 模式） */
                real_execve(out, nargv, envp);
            }
        }
#endif
    }
    if (search) {
        if (envp == ENVIRON && real_execvp) return real_execvp(file, argv);
        if (real_execvpe) return real_execvpe(file, argv, envp);
    }
    if (!real_execve) {
        errno = ENOSYS;
        return -1;
    }
    return real_execve(file, argv, envp);
}

int HOOK(execve)(const char *file, char *const argv[], char *const envp[]) {
    return do_execve(0, file, argv, envp);
}

int HOOK(execv)(const char *file, char *const argv[]) {
    return do_execve(0, file, argv, ENVIRON);
}

int HOOK(execvp)(const char *file, char *const argv[]) {
    return do_execve(1, file, argv, ENVIRON);
}

#ifndef __APPLE__
int execvpe(const char *file, char *const argv[], char *const envp[]) {
    return do_execve(1, file, argv, envp);
}
#endif

/* execl 系列：把可变参数收成数组再调用上面的版本 */
#define COLLECT_VA(arg0, last, argvname)                                         \
    int argc_ = 1;                                                               \
    {                                                                            \
        va_list ap_;                                                             \
        va_start(ap_, last);                                                     \
        while (va_arg(ap_, char *)) argc_++;                                     \
        va_end(ap_);                                                             \
    }                                                                            \
    char *argvname[argc_ + 1];                                                   \
    {                                                                            \
        va_list ap_;                                                             \
        va_start(ap_, last);                                                     \
        argvname[0] = (char *)(arg0);                                            \
        for (int i_ = 1; i_ < argc_; i_++) argvname[i_] = va_arg(ap_, char *);   \
        argvname[argc_] = NULL;                                                  \
        va_end(ap_);                                                             \
    }

int HOOK(execl)(const char *path, const char *arg, ...) {
    COLLECT_VA(arg, arg, args);
    return do_execve(0, path, args, ENVIRON);
}

int HOOK(execlp)(const char *file, const char *arg, ...) {
    COLLECT_VA(arg, arg, args);
    return do_execve(1, file, args, ENVIRON);
}

int HOOK(execle)(const char *path, const char *arg, ...) {
    /* 最后一个参数是 envp，排在 NULL 之后 */
    int argc_ = 1;
    {
        va_list ap;
        va_start(ap, arg);
        while (va_arg(ap, char *)) argc_++;
        va_end(ap);
    }
    char *args[argc_ + 1];
    char *const *envp;
    {
        va_list ap;
        va_start(ap, arg);
        args[0] = (char *)arg;
        for (int i = 1; i < argc_; i++) args[i] = va_arg(ap, char *);
        args[argc_] = NULL;
        envp = va_arg(ap, char *const *);
        va_end(ap);
    }
    return do_execve(0, path, args, envp);
}

static int do_spawn(int search, pid_t *pid, const char *file,
                    const posix_spawn_file_actions_t *fa, const posix_spawnattr_t *attr,
                    char *const argv[], char *const envp[]) {
    spawn_fn real = search ? real_posix_spawnp : real_posix_spawn;
    if (!real) {
        errno = ENOSYS;
        return ENOSYS;
    }
    const char *bin = redirect_target(file);
    int argc = count_args(argv);
    if (bin && argc <= MAX_HOOK_ARGS) {
        BUILD_ARGV(nargv, bin, search, file, argv, argc);
        /* rfs-run 用确切的路径启动，不需要再按 PATH 搜索 */
        return real_posix_spawn(pid, bin, fa, attr, nargv, envp);
    }
#ifdef RFS_HOOK_SHELL_MAP
    if (!bin && argc <= MAX_HOOK_ARGS && real_posix_spawn) {
        char out[PATH_MAX], resolved[PATH_MAX], interp[PATH_MAX], buf[256], *sargs[MAX_SHEBANG_ARGS];
        int nsargs = 0;
        int r = relay_plan(search, file, out, resolved, interp, buf, sargs, &nsargs);
        if (r == 1) {
            int e = real_posix_spawn(pid, out, fa, attr, argv, envp);
            if (e == 0) return 0;
        } else if (r == 2) {
            BUILD_SCRIPT_ARGV(nargv, interp, sargs, nsargs, resolved, argv, argc);
            int e = real_posix_spawn(pid, out, fa, attr, nargv, envp);
            if (e == 0) return 0;
        }
    }
#endif
    return real(pid, file, fa, attr, argv, envp);
}

int HOOK(posix_spawn)(pid_t *pid, const char *path, const posix_spawn_file_actions_t *fa,
                      const posix_spawnattr_t *attr, char *const argv[], char *const envp[]) {
    return do_spawn(0, pid, path, fa, attr, argv, envp);
}

int HOOK(posix_spawnp)(pid_t *pid, const char *file, const posix_spawn_file_actions_t *fa,
                       const posix_spawnattr_t *attr, char *const argv[], char *const envp[]) {
    return do_spawn(1, pid, file, fa, attr, argv, envp);
}

#ifdef __APPLE__
DYLD_INTERPOSE(rfs_hook_execve, execve)
DYLD_INTERPOSE(rfs_hook_execv, execv)
DYLD_INTERPOSE(rfs_hook_execvp, execvp)
DYLD_INTERPOSE(rfs_hook_execl, execl)
DYLD_INTERPOSE(rfs_hook_execlp, execlp)
DYLD_INTERPOSE(rfs_hook_execle, execle)
DYLD_INTERPOSE(rfs_hook_posix_spawn, posix_spawn)
DYLD_INTERPOSE(rfs_hook_posix_spawnp, posix_spawnp)
#endif
