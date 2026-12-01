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
 * 它由 `rfs-run setup` 用服务器上的 cc 编译（源码就内置在 rfs-run 里），环境变量：
 *   RFS_HOOK_ROOT     rfs 挂载根目录；没有设置就什么都不拦截
 *   RFS_RUN_BIN       rfs-run 的路径
 *   RFS_HOOK_SKIP     追加：这些命令名永远不拦截（逗号分隔）
 *   RFS_HOOK_DISABLE  设置了就整个关闭
 *
 * 实现上刻意保持简单：不 malloc（exec 前的子进程里不安全），只用栈；拿不准的情况一律放行原调用。
 */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <limits.h>
#include <spawn.h>
#include <stdarg.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#ifndef PATH_MAX
#define PATH_MAX 4096
#endif

extern char **environ;

typedef int (*execve_fn)(const char *, char *const[], char *const[]);
typedef int (*spawn_fn)(pid_t *, const char *, const posix_spawn_file_actions_t *,
                        const posix_spawnattr_t *, char *const[], char *const[]);

static execve_fn real_execve;
static execve_fn real_execvpe;
static spawn_fn real_posix_spawn;
static spawn_fn real_posix_spawnp;

__attribute__((constructor)) static void rfs_hook_init(void) {
    real_execve = (execve_fn)dlsym(RTLD_NEXT, "execve");
    real_execvpe = (execve_fn)dlsym(RTLD_NEXT, "execvpe");
    real_posix_spawn = (spawn_fn)dlsym(RTLD_NEXT, "posix_spawn");
    real_posix_spawnp = (spawn_fn)dlsym(RTLD_NEXT, "posix_spawnp");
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

/* 当前工作目录是否严格位于挂载根目录之内（挂载根目录本身不算：那里面没有“名字”） */
static int cwd_in_mount(void) {
    const char *root = getenv("RFS_HOOK_ROOT");
    if (!root || !*root) return 0;
    char cwd[PATH_MAX];
    if (!getcwd(cwd, sizeof cwd)) return 0;
    size_t rl = strlen(root);
    while (rl > 1 && root[rl - 1] == '/') rl--;
    if (strncmp(cwd, root, rl) != 0) return 0;
    return cwd[rl] == '/';
}

/* 要拦截就返回 rfs-run 的路径，否则返回 NULL */
static const char *redirect_target(const char *file) {
    if (!file || !*file) return NULL;
    if (getenv("RFS_HOOK_DISABLE")) return NULL;
    const char *bin = getenv("RFS_RUN_BIN");
    if (!bin || !*bin) return NULL;
    const char *base = strrchr(file, '/');
    base = base ? base + 1 : file;
    if (is_skipped(base)) return NULL;
    if (!cwd_in_mount()) return NULL;
    return bin;
}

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
    if (real_execve) {
        const char *bin = redirect_target(file);
        int argc = count_args(argv);
        if (bin && argc <= MAX_HOOK_ARGS) {
            BUILD_ARGV(nargv, bin, search, file, argv, argc);
            return real_execve(bin, nargv, envp);
        }
    }
    if (search && real_execvpe) return real_execvpe(file, argv, envp);
    if (!real_execve) {
        errno = ENOSYS;
        return -1;
    }
    return real_execve(file, argv, envp);
}

int execve(const char *file, char *const argv[], char *const envp[]) {
    return do_execve(0, file, argv, envp);
}

int execv(const char *file, char *const argv[]) {
    return do_execve(0, file, argv, environ);
}

int execvp(const char *file, char *const argv[]) {
    return do_execve(1, file, argv, environ);
}

int execvpe(const char *file, char *const argv[], char *const envp[]) {
    return do_execve(1, file, argv, envp);
}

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

int execl(const char *path, const char *arg, ...) {
    COLLECT_VA(arg, arg, args);
    return do_execve(0, path, args, environ);
}

int execlp(const char *file, const char *arg, ...) {
    COLLECT_VA(arg, arg, args);
    return do_execve(1, file, args, environ);
}

int execle(const char *path, const char *arg, ...) {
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
    return real(pid, file, fa, attr, argv, envp);
}

int posix_spawn(pid_t *pid, const char *path, const posix_spawn_file_actions_t *fa,
                const posix_spawnattr_t *attr, char *const argv[], char *const envp[]) {
    return do_spawn(0, pid, path, fa, attr, argv, envp);
}

int posix_spawnp(pid_t *pid, const char *file, const posix_spawn_file_actions_t *fa,
                 const posix_spawnattr_t *attr, char *const argv[], char *const envp[]) {
    return do_spawn(1, pid, file, fa, attr, argv, envp);
}
