/* SPDX-License-Identifier: Apache-2.0 WITH LLVM-exception
 * Initial Win32 implementation of the syscall ABI in std/io/abi.sal.
 * Remaining calls return ENOSYS, never fake success. Do not select this
 * translation unit for a supported compiler target until coverage is complete. */
#if defined(_WIN32) && !defined(SAL_SOSO)
#include "../sal_runtime.h"
#include "fd.h"
#include "fs.h"
#include "random.h"
#include "error.h"
#include "syscall_fs.h"
#include "syscall_env.h"
#include "syscall_process.h"

enum {
    W_READ=1, W_WRITE=2, W_OPEN=3, W_CLOSE=4, W_STAT=6,
    W_GETDENTS=7, W_MKDIR=8, W_UNLINK=9, W_WAIT=11, W_SLEEP=13, W_PIPE=21, W_SPAWN=22, W_KILL=52,
    W_CHDIR=23, W_GETCWD=24, W_UPTIME=28, W_RENAME=70, W_CLOCK=72, W_GETENV=83,
    W_TCP_CONNECT=29, W_TCP_LISTEN=30, W_TCP_ACCEPT=31,
    W_READ_TIMEOUT=32, W_DNS_RESOLVE=40, W_GETRANDOM=78, W_FLOCK=93
};

typedef struct {
    uint8_t addr[4];
    uint16_t port;
    uint16_t pad;
} SalWinSockAddr;
_Static_assert(sizeof(SalWinSockAddr) == 8, "Soso sockaddr ABI");

static int timeout_value(int64_t value) {
    if (value < 0) return -1;
    return value > INT_MAX ? INT_MAX : (int)value;
}

static int64_t insert_handle(HANDLE handle) {
    int64_t id = sal_win_fd_insert(SAL_WIN_FD_HANDLE, (uintptr_t)handle);
    if (id < 0) {
        CloseHandle(handle);
        return -SAL_EMFILE;
    }
    return id;
}

static int64_t insert_socket(SOCKET socket) {
    if (socket == INVALID_SOCKET) return sal_win_socket_error(WSAGetLastError());
    int64_t id = sal_win_fd_insert(SAL_WIN_FD_SOCKET, (uintptr_t)socket);
    if (id < 0) {
        closesocket(socket);
        return -SAL_EMFILE;
    }
    return id;
}

/* Serialize readers for a descriptor before polling and reading. Anonymous
 * pipes are synchronous: PeekNamedPipe detects readiness/EOF without consuming.
 * A bounded polling interval is not a bound on total timeout. */
static int64_t handle_read_ready(HANDLE h, int timeout) {
    DWORD type = GetFileType(h);
    if (type == FILE_TYPE_DISK) return 1;
    if (type != FILE_TYPE_PIPE) return -SAL_ENOSYS;
    ULONGLONG start = GetTickCount64();
    for (;;) {
        DWORD available = 0;
        if (!PeekNamedPipe(h, NULL, 0, NULL, &available, NULL)) {
            DWORD error = GetLastError();
            if (error == ERROR_BROKEN_PIPE || error == ERROR_HANDLE_EOF) return 0;
            return sal_win_error(error);
        }
        if (available) return 1;
        ULONGLONG elapsed = GetTickCount64() - start;
        if (elapsed >= (ULONGLONG)timeout) return -SAL_EAGAIN;
        DWORD remaining = (DWORD)((ULONGLONG)timeout - elapsed);
        Sleep(remaining > 5 ? 5 : remaining);
    }
}

static int64_t fd_io(int64_t fd, void *buf, int64_t length, int write, int timeout) {
    if (length < 0) return -SAL_EINVAL;
    if (length && !buf) return -SAL_EFAULT;
    SalWinFd *entry = sal_win_fd_acquire(fd);
    if (!entry) return -SAL_EBADF;
    if (!write && length) {
        int slot = sal_win_read_enter(entry, &timeout);
        if (slot != 1) {
            sal_win_fd_release(entry);
            return slot == 0 ? -SAL_EAGAIN : -SAL_EIO;
        }
    }
    int64_t result = -SAL_EIO;
    if (entry->kind == SAL_WIN_FD_DIRECTORY) {
        result = -SAL_EISDIR;
    } else if (entry->kind == SAL_WIN_FD_SOCKET) {
        int n = write ? sal_win_tcp_write(entry->native.socket, buf, (size_t)length)
            : sal_win_tcp_read(entry->native.socket, buf, (size_t)length, timeout);
        if (n == SOCKET_ERROR) {
            int error = WSAGetLastError();
            result = !write && timeout >= 0 && error == WSAETIMEDOUT
                ? -SAL_EAGAIN : sal_win_socket_error(error);
        } else result = n;
    } else if (!length) {
        result = 0;
    } else {
        if (!write && timeout >= 0) {
            int64_t ready = handle_read_ready(entry->native.handle, timeout);
            if (ready <= 0) {
                result = ready;
                goto done;
            }
        }
        DWORD n = 0;
        DWORD count = length > INT_MAX ? INT_MAX : (DWORD)length;
        BOOL ok = write ? WriteFile(entry->native.handle, buf, count, &n, NULL)
                        : ReadFile(entry->native.handle, buf, count, &n, NULL);
        if (ok) result = n;
        else {
            DWORD error = GetLastError();
            result = !write && (error == ERROR_BROKEN_PIPE || error == ERROR_HANDLE_EOF)
                ? 0 : sal_win_error(error);
        }
    }
done:
    if (!write && length) sal_win_read_leave(entry);
    sal_win_fd_release(entry);
    return result;
}

static int64_t pipe_create(void) {
    HANDLE read_end, write_end;
    if (!CreatePipe(&read_end, &write_end, NULL, 0))
        return sal_win_error(GetLastError());
    int64_t rd = insert_handle(read_end);
    if (rd < 0) {
        CloseHandle(write_end);
        return rd;
    }
    int64_t wr = insert_handle(write_end);
    if (wr < 0) {
        sal_win_fd_close(rd);
        return wr;
    }
    return (wr << 32) | rd;
}

static int64_t tcp_accept(int64_t id, int timeout) {
    SalWinFd *entry = sal_win_fd_acquire(id);
    if (!entry) return -SAL_EBADF;
    int64_t result;
    if (entry->kind != SAL_WIN_FD_SOCKET) {
        result = -SAL_ENOTSOCK;
    } else {
        int slot = sal_win_read_enter(entry, &timeout);
        if (slot != 1) {
            sal_win_fd_release(entry);
            return slot == 0 ? id : -SAL_EIO;
        }
        fd_set reads;
        FD_ZERO(&reads);
        FD_SET(entry->native.socket, &reads);
        struct timeval tv = {timeout < 0 ? 0 : timeout / 1000,
                             timeout < 0 ? 0 : (timeout % 1000) * 1000};
        int n = select(0, &reads, NULL, NULL, timeout < 0 ? NULL : &tv);
        if (n < 0) result = sal_win_socket_error(WSAGetLastError());
        else if (!n) result = id; /* same timeout sentinel as the POSIX shim */
        else result = insert_socket(sal_win_tcp_accept(entry->native.socket));
        sal_win_read_leave(entry);
    }
    sal_win_fd_release(entry);
    return result;
}

static int64_t dns_resolve(int64_t ptr, int64_t len, int64_t output) {
    if (!ptr || !output) return -SAL_EFAULT;
    if (len <= 0 || (uint64_t)len >= SIZE_MAX) return -SAL_EINVAL;
    const char *input = (const char *)(uintptr_t)ptr;
    if (memchr(input, 0, (size_t)len)) return -SAL_EINVAL;
    char *host = (char *)malloc((size_t)len + 1);
    if (!host) return -SAL_ENOMEM;
    memcpy(host, input, (size_t)len);
    host[len] = 0;
    wchar_t *wide = sal_win_wide(host);
    free(host);
    if (!wide) return errno == ENOMEM ? -SAL_ENOMEM : -SAL_EINVAL;
    if (!sal_win_net_init()) {
        int error = WSAGetLastError();
        free(wide);
        return sal_win_socket_error(error);
    }
    ADDRINFOW hints = {0}, *res = NULL;
    hints.ai_family = AF_INET;
    hints.ai_socktype = SOCK_STREAM;
    int rc = GetAddrInfoW(wide, NULL, &hints, &res);
    free(wide);
    if (rc) return sal_win_socket_error(rc);
    int64_t result = -SAL_ENOENT;
    for (ADDRINFOW *it = res; it; it = it->ai_next) {
        if (it->ai_family == AF_INET && it->ai_addr &&
            it->ai_addrlen >= sizeof(struct sockaddr_in)) {
            struct sockaddr_in *in = (struct sockaddr_in *)it->ai_addr;
            memcpy((void *)(uintptr_t)output, &in->sin_addr, 4);
            result = 0;
            break;
        }
    }
    if (res) FreeAddrInfoW(res);
    return result;
}

int64_t sal_os_syscall(int64_t nr, int64_t a0, int64_t a1, int64_t a2,
                       int64_t a3, int64_t a4, int64_t a5) {
    (void)a4; (void)a5;
    switch (nr) {
    case W_READ: return fd_io(a0, (void *)(uintptr_t)a1, a2, 0, -1);
    case W_WRITE: return fd_io(a0, (void *)(uintptr_t)a1, a2, 1, -1);
    case W_READ_TIMEOUT: return fd_io(a0, (void *)(uintptr_t)a1, a2, 0, timeout_value(a3));
    case W_CLOSE: return sal_win_fd_close(a0) ? 0 : -SAL_EBADF;
    case W_PIPE: return pipe_create();
    case W_OPEN: return sys_open(a0, a1, a2);
    case W_STAT: return sys_stat(a0, a1, a2, a3);
    case W_GETDENTS: return sys_getdents(a0, a1, a2);
    case W_MKDIR: case W_UNLINK: case W_RENAME: return sys_path_op(nr, a0, a1, a2, a3);
    case W_TCP_CONNECT: {
        if (!a0) return -SAL_EFAULT;
        SalWinSockAddr addr;
        memcpy(&addr, (const void *)(uintptr_t)a0, sizeof(addr));
        return insert_socket(sal_win_tcp_connect(addr.addr, addr.port, timeout_value(a1)));
    }
    case W_TCP_LISTEN: {
        if (a0 < 0 || a0 > UINT16_MAX) return -SAL_EINVAL;
        const uint8_t loopback[4] = {127,0,0,1};
        return insert_socket(sal_win_tcp_listen(loopback, (uint16_t)a0, 8));
    }
    case W_TCP_ACCEPT: return tcp_accept(a0, timeout_value(a1));
    case W_DNS_RESOLVE: return dns_resolve(a0, a1, a2);
    case W_SPAWN: return sys_spawn(a0);
    case W_WAIT: return sys_wait(a0);
    case W_KILL: return sys_kill(a0, a1);
    case W_CHDIR: return sys_chdir(a0, a1);
    case W_GETCWD: return sys_getcwd(a0, a1);
    case W_GETENV: return sys_getenv(a0, a1, a2, a3);
    case W_CLOCK: return sys_clock(a0, a1);
    case W_UPTIME: return (int64_t)GetTickCount64();
    case W_SLEEP: return sys_sleep(a0);
    case W_FLOCK: return sys_flock(a0, a1);
    case W_GETRANDOM:
        if (a1 < 0) return -SAL_EINVAL;
        if (a1 && !a0) return -SAL_EFAULT;
        return sal_win_random((void *)(uintptr_t)a0, (size_t)a1) < 0 ? -SAL_EIO : a1;
    default: return -SAL_ENOSYS;
    }
}
#endif
