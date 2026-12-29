/* SPDX-License-Identifier: Apache-2.0 WITH LLVM-exception
 * POSIX child process adapter, included by linux_host_syscall.c.
 * Prepare owned vectors before spawning; no shared scratch storage or shell.
 */
#include <spawn.h>
#include <limits.h>
#include "../posix_spawn_isolation.h"
#ifdef __APPLE__
#include <crt_externs.h>
#endif

static char *spawn_copy(uint64_t ptr, uint64_t len) {
    if (!ptr) { errno = EFAULT; return NULL; }
    if (len >= SIZE_MAX || ptr > UINTPTR_MAX - len) { errno = EINVAL; return NULL; }
    const char *input = (const char *)(uintptr_t)ptr;
    if (memchr(input, 0, (size_t)len)) { errno = EINVAL; return NULL; }
    char *s = malloc((size_t)len + 1);
    if (!s) return NULL;
    memcpy(s, input, (size_t)len);
    s[len] = 0;
    return s;
}

static void spawn_free_vector(char **v) {
    if (!v) return;
    for (size_t i = 0; v[i]; ++i) free(v[i]);
    free(v);
}

static char **spawn_vector(uint64_t ptr, uint64_t count, int env) {
    if (!ptr || !count || count > SIZE_MAX / sizeof(SosoArg) ||
        count >= SIZE_MAX / sizeof(char *) ||
        ptr > UINTPTR_MAX - count * sizeof(SosoArg)) {
        errno = EINVAL;
        return NULL;
    }
    char **v = calloc((size_t)count + 1, sizeof(*v));
    if (!v) return NULL;
    for (size_t i = 0; i < (size_t)count; ++i) {
        SosoArg arg;
        memcpy(&arg, (const unsigned char *)(uintptr_t)ptr + i * sizeof(arg), sizeof(arg));
        v[i] = spawn_copy(arg.ptr, arg.len);
        if (!v[i]) goto fail;
        if (env) {
            const char *eq = strchr(v[i], '=');
            if (!eq || eq == v[i]) { errno = EINVAL; goto fail; }
            size_t n = (size_t)(eq - v[i]);
            /* POSIX names are case-sensitive, unlike Windows names. */
            for (size_t j = 0; j < i; ++j) {
                if (!strncmp(v[j], v[i], n) && v[j][n] == '=') {
                    errno = EINVAL; goto fail;
                }
            }
        }
    }
    return v;
fail: {
        int error = errno;
        spawn_free_vector(v);
        errno = error;
        return NULL;
    }
}

static char **spawn_legacy_argv(const char *path, const SosoSpawnIo *opts) {
    char *line = NULL;
    size_t cap = 2, count = 0;
    char **v = calloc(cap, sizeof(*v));
    if (!v) return NULL;
    v[count++] = strdup(path);
    if (!v[0]) goto fail;
    if (opts->args_len && !opts->argv_ptr) {
        line = spawn_copy(opts->args_ptr, opts->args_len);
        if (!line) goto fail;
        char *save = NULL;
        for (char *tok = strtok_r(line, " \t", &save); tok; tok = strtok_r(NULL, " \t", &save)) {
            if (count == cap - 1) {
                if (cap > SIZE_MAX / sizeof(*v) / 2) { errno = E2BIG; goto fail; }
                size_t next = cap * 2;
                char **grown = realloc(v, next * sizeof(*v));
                if (!grown) goto fail;
                v = grown; cap = next;
            }
            v[count] = strdup(tok);
            if (!v[count]) goto fail;
            v[++count] = NULL;
        }
    }
    free(line);
    return v;
fail: {
        int error = errno;
        free(line);
        spawn_free_vector(v);
        errno = error;
        return NULL;
    }
}

/* Snapshot all explicit sources before any dup2 actions, including when
 * the caller swaps stdout/stderr. Only the child gets the mapped fds. */
static int spawn_stdio(posix_spawn_file_actions_t *actions, const SosoSpawnIo *opts, int copies[3]) {
    const uint64_t specs[] = {opts->stdin_fd, opts->stdout_fd, opts->stderr_fd};
    for (int i = 0; i < 3; ++i) {
        if (specs[i] == (uint64_t)SOSO_FD_INHERIT) continue;
        if (specs[i] == (uint64_t)SOSO_FD_CLOSED) {
            int rc = posix_spawn_file_actions_addopen(actions, i, "/dev/null", i ? O_WRONLY : O_RDONLY, 0);
            if (rc) return rc;
        } else {
            if (specs[i] > INT_MAX) return EBADF;
            copies[i] = fcntl((int)specs[i], F_DUPFD_CLOEXEC, 3);
            if (copies[i] < 0) return errno;
            int rc = posix_spawn_file_actions_adddup2(actions, copies[i], i);
            if (!rc) rc = posix_spawn_file_actions_addclose(actions, copies[i]);
            if (rc) return rc;
        }
    }
    return 0;
}

static int64_t soso_spawn_io(uint64_t opts_ptr) {
    if (!opts_ptr) return host_errno(EFAULT);
    SosoSpawnIo opts;
    memcpy(&opts, (const void *)(uintptr_t)opts_ptr, sizeof(opts));
    if ((opts.argv_count && !opts.argv_ptr) || (opts.envp_count && !opts.envp_ptr) ||
        !opts.path_len) return host_errno(EINVAL);
    char *path = spawn_copy(opts.path_ptr, opts.path_len);
    if (!path) return neg_errno();
    char **argv = NULL, **env = NULL;
    char *cwd = NULL;
    int copies[3] = {-1,-1,-1};
    posix_spawn_file_actions_t actions;
    int initialized = 0;
    int error = 0;
    pid_t pid = 0;
    argv = opts.argv_count ? spawn_vector(opts.argv_ptr, opts.argv_count, 0)
                           : spawn_legacy_argv(path, &opts);
    if (!argv) { error = errno; goto done; }
    if (opts.envp_count) {
        env = spawn_vector(opts.envp_ptr, opts.envp_count, 1);
        if (!env) { error = errno; goto done; }
    }
    if (opts.cwd_len) {
        cwd = spawn_copy(opts.cwd_ptr, opts.cwd_len);
        if (!cwd) { error = errno; goto done; }
    }
    error = posix_spawn_file_actions_init(&actions);
    if (error) goto done;
    initialized = 1;
    if (cwd) {
        error = posix_spawn_file_actions_addchdir_np(&actions, cwd);
        if (error) goto done;
    }
    error = spawn_stdio(&actions, &opts, copies);
    if (error) goto done;
#ifdef __APPLE__
    char **inherited = *_NSGetEnviron();
#else
    extern char **environ;
    char **inherited = environ;
#endif
    /* Like the Win32 adapter, tool lookup uses the parent's search path;
     * envp is the child's environment, not a global mutation. */
    unsigned inherit = (opts.stdin_fd == (uint64_t)SOSO_FD_INHERIT ? 1u : 0u) |
        (opts.stdout_fd == (uint64_t)SOSO_FD_INHERIT ? 2u : 0u) |
        (opts.stderr_fd == (uint64_t)SOSO_FD_INHERIT ? 4u : 0u);
    error = sal_spawn_isolated(&pid, path, &actions, inherit, argv, env ? env : inherited);
done:
    if (initialized) posix_spawn_file_actions_destroy(&actions);
    for (int i = 0; i < 3; ++i) if (copies[i] >= 0) close(copies[i]);
    spawn_free_vector(argv);
    spawn_free_vector(env);
    free(cwd);
    free(path);
    return error ? host_errno(error) : (int64_t)pid;
}
