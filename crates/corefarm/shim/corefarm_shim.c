/*
 * corefarm interception shim (Linux, LD_PRELOAD).
 *
 * Loaded into the build tool's process tree by `corefarm run`. When a process
 * is about to exec a program whose file name is listed in $COREFARM_INTERCEPT
 * (colon-separated), the exec is redirected to the corefarm wrapper. An entry
 * can be a path. Only its file name counts here, the wrapper checks the rest
 * and the excluded programs (programs.rs). The entry
 * "@compilers" stands for every C/C++ compiler name, wherever the program
 * lives: cc, gcc, g++, c++, clang, clang++, with a target prefix
 * (arm-none-eabi-gcc) and/or a version suffix (gcc-12), like the Rust
 * is_compiler_name():
 *
 *     execve("/usr/bin/gcc", ["gcc", "-c", "a.c"], env)
 *  -> execve($COREFARM_STUB, [$COREFARM_STUB, "/usr/bin/gcc", "-c", "a.c"], env)
 *
 * The forked child becomes the wrapper, so the build tool waits on a real
 * process and sees its real exit code. Nothing is intercepted in processes
 * that have $COREFARM_NESTED set: the wrapper sets it, so compilers it runs
 * locally (and their own children) are left alone.
 *
 * Covers execve, execv, execvp, execvpe, posix_spawn and posix_spawnp.
 * Statically linked build tools and direct syscalls are not intercepted.
 *
 * PATENT BOUNDARY (US 11,687,362 B2 / EP 4327213 A1): This shim intentionally
 * hooks process creation only, to route jobs to corefarm. Do not extend it to
 * intercept file I/O or other OS calls (open, read, write, stat, ...) to
 * discover task inputs/outputs for result caching and output reuse.
 *
 * build.rs links this without libc, so it carries no glibc symbol versions and
 * loads into processes of any glibc or musl. Use only plain functions that
 * every libc has; no <ctype.h>, whose macros need glibc internals.
 */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <spawn.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

extern char **environ;

static const char *stub_path(void) {
    const char *s = getenv("COREFARM_STUB");
    return (s && *s) ? s : NULL;
}

static int is_digit(char c) {
    return c >= '0' && c <= '9';
}

static char to_lower(char c) {
    return (c >= 'A' && c <= 'Z') ? (char)(c - 'A' + 'a') : c;
}

/* Whether s[0..n) is a version suffix: digits and dots only. */
static int is_version(const char *s, size_t n) {
    if (n == 0)
        return 0;
    for (size_t i = 0; i < n; i++)
        if (!is_digit(s[i]) && s[i] != '.')
            return 0;
    return 1;
}

/* Mirrors is_compiler_name() in crates/proto/src/lib.rs. */
static int is_compiler_name(const char *base) {
    static const char *const names[] = {"gcc", "g++", "cc", "c++", "clang", "clang++"};
    char low[256];
    size_t n = strlen(base);
    if (n == 0 || n >= sizeof low)
        return 0;
    for (size_t i = 0; i <= n; i++)
        low[i] = to_lower(base[i]);
    const char *dash = strrchr(low, '-');
    if (dash && is_version(dash + 1, strlen(dash + 1)))
        n = (size_t)(dash - low);
    for (size_t k = 0; k < sizeof names / sizeof names[0]; k++) {
        size_t m = strlen(names[k]);
        if (n < m || strncmp(low + n - m, names[k], m) != 0)
            continue;
        if (n == m || low[n - m - 1] == '-')
            return 1;
    }
    return 0;
}

static int should_intercept(const char *path) {
    if (!path || getenv("COREFARM_NESTED") || !stub_path())
        return 0;
    const char *list = getenv("COREFARM_INTERCEPT");
    if (!list || !*list)
        return 0;
    const char *base = strrchr(path, '/');
    base = base ? base + 1 : path;
    size_t n = strlen(base);
    const char *p = list;
    for (;;) {
        const char *end = strchr(p, ':');
        size_t len = end ? (size_t)(end - p) : strlen(p);
        const char *name = p;
        for (size_t i = 0; i < len; i++)
            if (p[i] == '/')
                name = p + i + 1;
        if (len - (size_t)(name - p) == n && strncmp(name, base, n) == 0)
            return 1;
        if (len == 10 && strncmp(p, "@compilers", 10) == 0 && is_compiler_name(base))
            return 1;
        if (!end)
            return 0;
        p = end + 1;
    }
}

/* [stub, path, argv[1], ..., NULL]; caller frees (exec failure only).
 * The stub and path strings are copied into the same allocation, so one
 * free() releases everything and no const qualifier has to be cast away. */
static char **rewrite_argv(const char *path, char *const argv[]) {
    const char *stub = stub_path();
    size_t n = 0;
    while (argv && argv[n])
        n++;
    size_t stub_len = strlen(stub) + 1;
    size_t path_len = strlen(path) + 1;
    size_t array = (n + 3) * sizeof(char *);
    char **out = malloc(array + stub_len + path_len);
    if (!out)
        return NULL;
    char *strings = (char *)out + array;
    out[0] = memcpy(strings, stub, stub_len);
    out[1] = memcpy(strings + stub_len, path, path_len);
    size_t j = 2;
    for (size_t i = 1; i < n; i++)
        out[j++] = argv[i];
    out[j] = NULL;
    return out;
}

#define REAL(name, type) static type real_##name; \
    if (!real_##name) real_##name = (type)dlsym(RTLD_NEXT, #name)

typedef int (*execve_t)(const char *, char *const[], char *const[]);
typedef int (*execvp_t)(const char *, char *const[]);
typedef int (*execvpe_t)(const char *, char *const[], char *const[]);
typedef int (*spawn_t)(pid_t *, const char *, const posix_spawn_file_actions_t *, const posix_spawnattr_t *,
                       char *const[], char *const[]);

static int redirect_exec(const char *path, char *const argv[], char *const envp[]) {
    REAL(execve, execve_t);
    char **nargv = rewrite_argv(path, argv);
    if (!nargv) {
        errno = ENOMEM;
        return -1;
    }
    int r = real_execve(stub_path(), nargv, envp);
    int saved = errno;
    free(nargv);
    errno = saved;
    return r;
}

int execve(const char *path, char *const argv[], char *const envp[]) {
    REAL(execve, execve_t);
    if (should_intercept(path))
        return redirect_exec(path, argv, envp);
    return real_execve(path, argv, envp);
}

int execv(const char *path, char *const argv[]) {
    return execve(path, argv, environ);
}

int execvp(const char *file, char *const argv[]) {
    REAL(execvp, execvp_t);
    if (should_intercept(file))
        return redirect_exec(file, argv, environ);
    return real_execvp(file, argv);
}

int execvpe(const char *file, char *const argv[], char *const envp[]) {
    REAL(execvpe, execvpe_t);
    if (should_intercept(file))
        return redirect_exec(file, argv, envp);
    return real_execvpe(file, argv, envp);
}

static int redirect_spawn(pid_t *pid, const char *path, const posix_spawn_file_actions_t *fa,
                          const posix_spawnattr_t *attr, char *const argv[], char *const envp[]) {
    REAL(posix_spawn, spawn_t);
    char **nargv = rewrite_argv(path, argv);
    if (!nargv)
        return ENOMEM;
    int r = real_posix_spawn(pid, stub_path(), fa, attr, nargv, envp);
    free(nargv);
    return r;
}

int posix_spawn(pid_t *pid, const char *path, const posix_spawn_file_actions_t *fa, const posix_spawnattr_t *attr,
                char *const argv[], char *const envp[]) {
    REAL(posix_spawn, spawn_t);
    if (should_intercept(path))
        return redirect_spawn(pid, path, fa, attr, argv, envp);
    return real_posix_spawn(pid, path, fa, attr, argv, envp);
}

int posix_spawnp(pid_t *pid, const char *file, const posix_spawn_file_actions_t *fa, const posix_spawnattr_t *attr,
                 char *const argv[], char *const envp[]) {
    REAL(posix_spawnp, spawn_t);
    if (should_intercept(file))
        return redirect_spawn(pid, file, fa, attr, argv, envp);
    return real_posix_spawnp(pid, file, fa, attr, argv, envp);
}
