/* SPDX-License-Identifier: Apache-2.0 WITH LLVM-exception
 * Process adapter for std/io/abi.sal. Only processes spawned by this
 * runtime can be waited on or terminated. Never reopen a PID for kill. */
#ifndef SAL_WINDOWS_SYSCALL_PROCESS_H
#define SAL_WINDOWS_SYSCALL_PROCESS_H
#include "syscall_fs.h"
#include "process.h"

typedef struct {
    uint64_t path_ptr, path_len, args_ptr, args_len;
    uint64_t stdin_fd, stdout_fd, stderr_fd;
    uint64_t argv_ptr, argv_count, envp_ptr, envp_count, log_fd, cwd_ptr, cwd_len;
} SalWinSpawnIo;
typedef struct { uint64_t ptr, len; } SalWinArg;
_Static_assert(sizeof(SalWinSpawnIo) == 112, "Soso spawn ABI");
_Static_assert(sizeof(SalWinArg) == 16, "Soso argv ABI");

typedef struct SalWinChild {
    DWORD pid;
    HANDLE handle;
    int waiting;
    struct SalWinChild *next;
} SalWinChild;
static SRWLOCK sal_win_child_lock = SRWLOCK_INIT;
static SalWinChild *sal_win_children;

static char *sys_spawn_string(uint64_t ptr, uint64_t len, int64_t *error) {
    if (!ptr) { *error = -SAL_EFAULT; return NULL; }
    if (len >= SIZE_MAX) { *error = -SAL_EINVAL; return NULL; }
    const char *input = (const char *)(uintptr_t)ptr;
    if (memchr(input, 0, (size_t)len)) { *error = -SAL_EINVAL; return NULL; }
    char *s = malloc((size_t)len + 1);
    if (!s) { *error = -SAL_ENOMEM; return NULL; }
    memcpy(s, input, (size_t)len);
    s[len] = 0;
    return s;
}

static int64_t sys_spawn(int64_t ptr) {
    if (!ptr) return -SAL_EFAULT;
    SalWinSpawnIo opts;
    memcpy(&opts, (const void *)(uintptr_t)ptr, sizeof(opts));
    /* Explicitly reject unsupported legacy strings, custom environment
     * and log descriptors rather than silently dropping their semantics. */
    if (opts.args_len || opts.envp_count || opts.envp_ptr ||
        (opts.log_fd != 0 && opts.log_fd != UINT64_MAX)) return -SAL_ENOSYS;
    if (!opts.path_len || (opts.argv_count && !opts.argv_ptr)) return -SAL_EINVAL;
    /* Each argument consumes at least two quote characters in the documented
     * CreateProcessW command-line limit. Bound allocations by that limit. */
    if (opts.argv_count > SAL_WIN_COMMAND_LIMIT / 2) return -SAL_E2BIG;
    int64_t error = 0;
    char *path = sys_spawn_string(opts.path_ptr, opts.path_len, &error);
    if (!path) return error;
    char *cwd = NULL;
    size_t argc = opts.argv_count ? (size_t)opts.argv_count : 1;
    char **argv = calloc(argc, sizeof(*argv));
    HANDLE stdio[3] = {NULL, NULL, NULL};
    HANDLE nulls[3] = {NULL, NULL, NULL};
    SalWinFd *borrowed[3] = {NULL, NULL, NULL};
    SalWinChild *child = NULL;
    if (!argv) { error = -SAL_ENOMEM; goto done; }
    if (opts.argv_count) {
        const unsigned char *table = (const unsigned char *)(uintptr_t)opts.argv_ptr;
        for (size_t i = 0; i < argc; ++i) {
            SalWinArg arg;
            memcpy(&arg, table + i * sizeof(arg), sizeof(arg));
            argv[i] = sys_spawn_string(arg.ptr, arg.len, &error);
            if (!argv[i]) goto done;
        }
    } else {
        argv[0] = sys_spawn_string(opts.path_ptr, opts.path_len, &error);
        if (!argv[0]) goto done;
    }
    if (opts.cwd_len) {
        cwd = sys_spawn_string(opts.cwd_ptr, opts.cwd_len, &error);
        if (!cwd) goto done;
    }
    const uint64_t specs[] = {opts.stdin_fd, opts.stdout_fd, opts.stderr_fd};
    for (int i = 0; i < 3; ++i) {
        if (specs[i] == (uint64_t)(int64_t)-12) {
            nulls[i] = CreateFileW(L"NUL", i == 0 ? GENERIC_READ : GENERIC_WRITE,
                                   FILE_SHARE_READ | FILE_SHARE_WRITE, NULL,
                                   OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL, NULL);
            if (nulls[i] == INVALID_HANDLE_VALUE) {
                error = sal_win_error(GetLastError()); goto done;
            }
            stdio[i] = nulls[i];
        } else {
            int64_t id = specs[i] == UINT64_MAX ? i : (int64_t)specs[i];
            borrowed[i] = sal_win_fd_acquire(id);
            if (!borrowed[i] || borrowed[i]->kind != SAL_WIN_FD_HANDLE) {
                error = -SAL_EBADF; goto done;
            }
            stdio[i] = borrowed[i]->native.handle;
        }
    }
    child = calloc(1, sizeof(*child));
    if (!child) { error = -SAL_ENOMEM; goto done; }
    child->handle = sal_win_spawn(path, (const char *const *)argv, argc, cwd, stdio);
    if (!child->handle) { error = sal_win_error(GetLastError()); goto done; }
    child->pid = GetProcessId(child->handle);
    if (!child->pid) {
        error = sal_win_error(GetLastError());
        TerminateProcess(child->handle, 1);
        WaitForSingleObject(child->handle, INFINITE);
        goto done;
    }
    /* The retained handle keeps this process object alive, so its PID
     * cannot be reused until the handle is released. */
    AcquireSRWLockExclusive(&sal_win_child_lock);
    child->next = sal_win_children;
    sal_win_children = child;
    error = child->pid;
    child = NULL;
    ReleaseSRWLockExclusive(&sal_win_child_lock);
done:
    if (child) {
        if (child->handle) CloseHandle(child->handle);
        free(child);
    }
    for (int i = 0; i < 3; ++i) {
        sal_win_fd_release(borrowed[i]);
        if (nulls[i] && nulls[i] != INVALID_HANDLE_VALUE) CloseHandle(nulls[i]);
    }
    if (argv) {
        for (size_t i = 0; i < argc; ++i) free(argv[i]);
        free(argv);
    }
    free(cwd);
    free(path);
    return error;
}

static int64_t sys_wait(int64_t pid) {
    if (pid <= 0 || (uint64_t)pid > UINT32_MAX) return -SAL_ECHILD;
    AcquireSRWLockExclusive(&sal_win_child_lock);
    SalWinChild *child = sal_win_children;
    while (child && child->pid != (DWORD)pid) child = child->next;
    if (!child || child->waiting) {
        ReleaseSRWLockExclusive(&sal_win_child_lock);
        return -SAL_ECHILD;
    }
    child->waiting = 1;
    ReleaseSRWLockExclusive(&sal_win_child_lock);
    DWORD code;
    DWORD status = sal_win_wait(child->handle, INFINITE, &code);
    DWORD failure = GetLastError();
    AcquireSRWLockExclusive(&sal_win_child_lock);
    if (status != WAIT_OBJECT_0) {
        child->waiting = 0;
        ReleaseSRWLockExclusive(&sal_win_child_lock);
        return sal_win_error(failure);
    }
    SalWinChild **link = &sal_win_children;
    while (*link != child) link = &(*link)->next;
    *link = child->next;
    ReleaseSRWLockExclusive(&sal_win_child_lock);
    CloseHandle(child->handle);
    free(child);
    return (pid << 8) | (code & 255);
}

static int64_t sys_kill(int64_t pid, int64_t sig) {
    if (pid <= 0 || (uint64_t)pid > UINT32_MAX) return -SAL_ESRCH;
    /* Windows has no general POSIX signal delivery. Support existence
     * queries and explicit forced termination; do not pretend SIGTERM is
     * graceful or deliver arbitrary signals. */
    if (sig != 0 && sig != 9) return -SAL_ENOSYS;
    AcquireSRWLockExclusive(&sal_win_child_lock);
    SalWinChild *child = sal_win_children;
    while (child && child->pid != (DWORD)pid) child = child->next;
    int64_t rc = -SAL_ESRCH;
    if (child) {
        if (sig == 0) rc = 0;
        else if (TerminateProcess(child->handle, 1)) rc = 0;
        else rc = sal_win_error(GetLastError());
    }
    ReleaseSRWLockExclusive(&sal_win_child_lock);
    return rc;
}
#endif
