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
 *   macOS：通过 DYLD_INSERT_LIBRARIES 加载，用 dyld 的 __interpose 机制替换（`cc -dynamiclib`）。注意：SIP 保护的程序
 *          （/bin/zsh、/usr/bin 下的程序）会丢掉 DYLD_INSERT_LIBRARIES，所以 macOS 上默认不启用，主要靠 rfs-mounter 自动生成的代理。
 * 环境变量：
 *   RFS_HOOK_ROOT     rfs 挂载根目录；没有设置就什么都不拦截
 *   RFS_RUN_BIN       rfs-run 的路径（代理目录里那份以 rfs-run 命名的 rfs-mounter）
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
