/* Emula la ABI de syscalls de soso en Linux para `sal build --target linux`. */
#ifndef SAL_SOSO
#ifndef __APPLE__
#ifndef _GNU_SOURCE
#define _GNU_SOURCE
#endif
#endif

#include "../sal_runtime.h"

#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <netdb.h>
#include <poll.h>
#include <pthread.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/file.h>
#ifndef __APPLE__
#include <sys/random.h>
#endif
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#include "../host_syscall_abi.h"
#include "../host_errno.h"
#include "../timeout_budget.h"

static int64_t host_errno(int error) {
#ifdef __APPLE__
    /* Darwin errno values differ from the wire ABI, particularly EAGAIN,
     * socket failures, ENOSYS, ENAMETOOLONG and ENOTEMPTY. */
    switch (error) {
    case EPERM: return -SAL_EPERM;
    case ENOENT: return -SAL_ENOENT;
    case ESRCH: return -SAL_ESRCH;
    case EINTR: return -SAL_EINTR;
    case EIO: return -SAL_EIO;
    case E2BIG: return -SAL_E2BIG;
    case EBADF: return -SAL_EBADF;
    case ECHILD: return -SAL_ECHILD;
    case EAGAIN: return -SAL_EAGAIN;
    case ENOMEM: return -SAL_ENOMEM;
    case EACCES: return -SAL_EACCES;
    case EFAULT: return -SAL_EFAULT;
    case EEXIST: return -SAL_EEXIST;
    case ENOTDIR: return -SAL_ENOTDIR;
    case EISDIR: return -SAL_EISDIR;
    case EINVAL: return -SAL_EINVAL;
    case EMFILE: return -SAL_EMFILE;
    case ENOSPC: return -SAL_ENOSPC;
    case EPIPE: return -SAL_EPIPE;
    case ERANGE: return -SAL_ERANGE;
    case ENAMETOOLONG: return -SAL_ENAMETOOLONG;
    case ENOSYS: return -SAL_ENOSYS;
    case ENOTEMPTY: return -SAL_ENOTEMPTY;
    case ENOTSOCK: return -SAL_ENOTSOCK;
    case EADDRINUSE: return -SAL_EADDRINUSE;
    case ENETUNREACH: return -SAL_ENETUNREACH;
    case ECONNRESET: return -SAL_ECONNRESET;
    case ETIMEDOUT: return -SAL_ETIMEDOUT;
    case ECONNREFUSED: return -SAL_ECONNREFUSED;
    case EHOSTUNREACH: return -SAL_EHOSTUNREACH;
    default: return -SAL_EIO;
    }
#else
    return -(int64_t)error;
#endif
}

static int64_t neg_errno(void) {
    return host_errno(errno);
}

static int copy_user_str(uint64_t ptr, uint64_t len, char *out, size_t cap) {
    if (len >= cap || ptr == 0) {
        errno = EINVAL;
        return -1;
    }
    memcpy(out, (const void *)(uintptr_t)ptr, (size_t)len);
    out[len] = '\0';
    return 0;
}

static int map_open_flags(int64_t flags) {
    int f = 0;
    if ((flags & SOSO_O_WRONLY) != 0) {
        f |= O_WRONLY;
    } else {
        f |= O_RDONLY;
    }
    if ((flags & SOSO_O_CREAT) != 0 || (flags & 64) != 0) {
        f |= O_CREAT;
    }
    if ((flags & SOSO_O_TRUNC) != 0) {
        f |= O_TRUNC;
    }
    if ((flags & SOSO_O_APPEND) != 0) {
        f |= O_APPEND;
    }
    if ((flags & SOSO_O_EXCL) != 0) {
        f |= O_EXCL;
    }
    return f;
}

/* One persistent stream per SAL directory fd. A dynamic list avoids
 * an artificial descriptor ceiling and retains readdir's buffered state.
 * Serialize creation, iteration and close so a recycled fd cannot pick up
 * an old stream. The lock is used only for directory operations/close. */
typedef struct HostDir {
    int fd;
    DIR *stream;
    struct HostDir *next;
} HostDir;

static pthread_mutex_t host_dir_lock = PTHREAD_MUTEX_INITIALIZER;
static HostDir *host_dirs;

static int64_t host_close(int fd) {
    pthread_mutex_lock(&host_dir_lock);
    HostDir **link = &host_dirs;
    while (*link && (*link)->fd != fd) link = &(*link)->next;
    if (*link) {
        HostDir *entry = *link;
        *link = entry->next;
        closedir(entry->stream);
        free(entry);
    }
    int rc = close(fd);
    int error = errno;
    pthread_mutex_unlock(&host_dir_lock);
    errno = error;
    return rc;
}

static int64_t soso_getdents(int fd, uint64_t buf, int64_t len) {
    if (!buf) return host_errno(EFAULT);
    if (len < SOSO_DIRENT_SIZE) return host_errno(EINVAL);
    int64_t result = 0;
    pthread_mutex_lock(&host_dir_lock);
    HostDir *entry = host_dirs;
    while (entry && entry->fd != fd) entry = entry->next;
    if (!entry) {
        int copy = fcntl(fd, F_DUPFD_CLOEXEC, 0);
        if (copy < 0) { result = neg_errno(); goto done; }
        DIR *stream = fdopendir(copy);
        if (!stream) { result = neg_errno(); close(copy); goto done; }
        entry = malloc(sizeof(*entry));
        if (!entry) { closedir(stream); result = host_errno(ENOMEM); goto done; }
        entry->fd = fd;
        entry->stream = stream;
        entry->next = host_dirs;
        host_dirs = entry;
    }
    errno = 0;
    struct dirent *ent = readdir(entry->stream);
    if (!ent) { result = errno ? neg_errno() : 0; goto done; }
    SosoDirent out = {0};
    out.ino = (uint64_t)ent->d_ino;
    size_t nlen = strlen(ent->d_name);
    if (nlen > sizeof(out.name)) { result = host_errno(ENAMETOOLONG); goto done; }
    out.name_len = (uint8_t)nlen;
    memcpy(out.name, ent->d_name, nlen);
    int is_dir_entry = ent->d_type == DT_DIR;
    if (ent->d_type == DT_LNK || ent->d_type == DT_UNKNOWN) {
        struct stat st;
        if (fstatat(dirfd(entry->stream), ent->d_name, &st, 0) == 0 &&
            S_ISDIR(st.st_mode)) is_dir_entry = 1;
    }
    out.file_type = is_dir_entry ? SOSO_FT_DIR : SOSO_FT_FILE;
    memcpy((void *)(uintptr_t)buf, &out, sizeof(out));
    result = SOSO_DIRENT_SIZE;
done:
    pthread_mutex_unlock(&host_dir_lock);
    return result;
}

#include "posix_spawn.inc"

/* Poll in bounded OS chunks without truncating the caller's timeout.
 * EINTR does not restart the entire finite timeout. */
static int host_monotonic_ms(uint64_t *out) {
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts)) return -1;
    *out = (uint64_t)ts.tv_sec * UINT64_C(1000) + (uint64_t)ts.tv_nsec / 1000000;
    return 0;
}

static int host_poll(struct pollfd *pfd, int64_t timeout) {
    uint64_t start = 0, now = 0;
    if (timeout >= 0 && host_monotonic_ms(&start)) return -1;
    int64_t remaining = timeout;
    for (;;) {
        pfd->revents = 0;
        int n = poll(pfd, 1, sal_timeout_chunk(remaining));
        if (n > 0) return n;
        if (n < 0 && errno != EINTR) return -1;
        if (timeout < 0) continue;
        if (host_monotonic_ms(&now)) return -1;
        remaining = sal_timeout_remaining(timeout, now - start);
        if (remaining == 0) return 0;
    }
}

static int64_t host_sleep(int64_t ms) {
    if (ms < 0) return host_errno(EINVAL);
    struct timespec request = {(time_t)(ms / 1000), (long)(ms % 1000) * 1000000L};
    while (nanosleep(&request, &request)) {
        if (errno != EINTR) return neg_errno();
    }
    return 0;
}

/* Linux can set CLOEXEC atomically at socket creation/accept. Darwin
 * uses fcntl before exposing the descriptor to SAL. Preserve the error
 * across close so callers see the actual failure. */
static int host_socket_close_error(int fd) {
    int error = errno;
    close(fd);
    errno = error;
    return -1;
}

#ifndef __linux__
static int host_socket_cloexec(int fd) {
    if (fd < 0) return fd;
    if (fcntl(fd, F_SETFD, FD_CLOEXEC) < 0) return host_socket_close_error(fd);
    return fd;
}
#endif

static int host_tcp_socket(void) {
#ifdef __linux__
    return socket(AF_INET, SOCK_STREAM | SOCK_CLOEXEC, 0);
#else
    return host_socket_cloexec(socket(AF_INET, SOCK_STREAM, 0));
#endif
}

static int host_tcp_accept(int listener) {
#ifdef __linux__
    return accept4(listener, NULL, NULL, SOCK_CLOEXEC);
#else
    return host_socket_cloexec(accept(listener, NULL, NULL));
#endif
}

static int64_t tcp_connect_linux(uint64_t addr_ptr, int64_t timeout_ms) {
    if (!addr_ptr) return host_errno(EFAULT);
    SosoSockAddr sa;
    memcpy(&sa, (void *)(uintptr_t)addr_ptr, sizeof(sa));
    int s = host_tcp_socket();
    if (s < 0) {
        return neg_errno();
    }
    struct sockaddr_in in = {0};
    in.sin_family = AF_INET;
    memcpy(&in.sin_addr, sa.addr, 4);
    in.sin_port = htons((uint16_t)sa.port);
    int flags = fcntl(s, F_GETFL, 0);
    if (flags < 0 || fcntl(s, F_SETFL, flags | O_NONBLOCK) < 0) {
        host_socket_close_error(s);
        return neg_errno();
    }
    int rc = connect(s, (struct sockaddr *)&in, sizeof(in));
    if (rc < 0 && errno != EINPROGRESS) {
        host_socket_close_error(s);
        return neg_errno();
    }
    if (rc < 0) {
        struct pollfd pfd = {.fd = s, .events = POLLOUT};
        int pr = host_poll(&pfd, timeout_ms);
        if (pr <= 0) {
            if (pr == 0) errno = ETIMEDOUT;
            host_socket_close_error(s);
            return neg_errno();
        }
        int err = 0;
        socklen_t el = sizeof(err);
        if (getsockopt(s, SOL_SOCKET, SO_ERROR, &err, &el) != 0 || err != 0) {
            if (err) errno = err;
            host_socket_close_error(s);
            return neg_errno();
        }
    }
    if (fcntl(s, F_SETFL, flags) < 0) {
        host_socket_close_error(s);
        return neg_errno();
    }
    return (int64_t)s;
}

static int host_pipe(int fds[2]) {
#ifdef __linux__
    return pipe2(fds, O_CLOEXEC);
#else
    if (pipe(fds)) return -1;
    if (fcntl(fds[0], F_SETFD, FD_CLOEXEC) == 0 &&
        fcntl(fds[1], F_SETFD, FD_CLOEXEC) == 0) return 0;
    int error = errno;
    close(fds[0]); close(fds[1]);
    errno = error;
    return -1;
#endif
}

int64_t sal_os_syscall(int64_t nr, int64_t a0, int64_t a1, int64_t a2, int64_t a3, int64_t a4,
                       int64_t a5) {
    (void)a4;
    (void)a5;
    switch (nr) {
    case SOSO_SYS_READ:
        return (int64_t)read((int)a0, (void *)(uintptr_t)a1, (size_t)a2);
    case SOSO_SYS_WRITE:
        return (int64_t)write((int)a0, (const void *)(uintptr_t)a1, (size_t)a2);
    case SOSO_SYS_CLOSE:
        return host_close((int)a0);
    case SOSO_SYS_OPEN: {
        char path[4096];
        if (copy_user_str((uint64_t)a0, (uint64_t)a1, path, sizeof(path)) != 0) {
            return neg_errno();
        }
        return (int64_t)open(path, map_open_flags(a2) | O_CLOEXEC, 0644);
    }
    case SOSO_SYS_STAT: {
        char path[4096];
        if (copy_user_str((uint64_t)a0, (uint64_t)a1, path, sizeof(path)) != 0) {
            return neg_errno();
        }
        struct stat st;
        if (stat(path, &st) != 0) {
            return neg_errno();
        }
        SosoStat out = {0};
        out.ino = (uint64_t)st.st_ino;
        out.size = (uint64_t)st.st_size;
        out.mtime = (uint64_t)st.st_mtime;
        if (S_ISDIR(st.st_mode)) {
            out.file_type = SOSO_FT_DIR;
        } else {
            out.file_type = SOSO_FT_FILE;
        }
        uint64_t cap = (uint64_t)a3;
        if (cap < sizeof(out)) {
            errno = EINVAL;
            return neg_errno();
        }
        memcpy((void *)(uintptr_t)a2, &out, sizeof(out));
        return 0;
    }
    case SOSO_SYS_GETDENTS:
        return soso_getdents((int)a0, (uint64_t)a1, a2);
    case SOSO_SYS_MKDIR: {
        char path[4096];
        if (copy_user_str((uint64_t)a0, (uint64_t)a1, path, sizeof(path)) != 0) {
            return neg_errno();
        }
        return mkdir(path, 0755) == 0 ? 0 : neg_errno();
    }
    case SOSO_SYS_UNLINK: {
        char path[4096];
        if (copy_user_str((uint64_t)a0, (uint64_t)a1, path, sizeof(path)) != 0) {
            return neg_errno();
        }
        return unlink(path) == 0 ? 0 : neg_errno();
    }
    case SOSO_SYS_RENAME: {
        char oldp[4096];
        char newp[4096];
        if (copy_user_str((uint64_t)a0, (uint64_t)a1, oldp, sizeof(oldp)) != 0) {
            return neg_errno();
        }
        if (copy_user_str((uint64_t)a2, (uint64_t)a3, newp, sizeof(newp)) != 0) {
            return neg_errno();
        }
        return rename(oldp, newp) == 0 ? 0 : neg_errno();
    }
    case SOSO_SYS_WAIT: {
        int status = 0;
        pid_t pid = waitpid((pid_t)a0, &status, 0);
        if (pid < 0) {
            return neg_errno();
        }
        if (WIFEXITED(status)) {
            return ((int64_t)pid << 8) | (WEXITSTATUS(status) & 0xff);
        }
        return ((int64_t)pid << 8) | 1;
    }
    case SOSO_SYS_KILL:
        return kill((pid_t)a0, (int)a1) == 0 ? 0 : neg_errno();
    case SOSO_SYS_SLEEP_MS:
        return host_sleep(a0);
    case SOSO_SYS_UPTIME_MS: {
        struct timespec ts;
        if (clock_gettime(CLOCK_MONOTONIC, &ts) != 0) {
            return neg_errno();
        }
        return (int64_t)ts.tv_sec * 1000 + ts.tv_nsec / 1000000;
    }
    case SOSO_SYS_PIPE: {
        int fds[2];
        if (host_pipe(fds) != 0) {
            return neg_errno();
        }
        return ((int64_t)fds[1] << 32) | (uint32_t)fds[0];
    }
    case SOSO_SYS_CHDIR: {
        char path[4096];
        if (copy_user_str((uint64_t)a0, (uint64_t)a1, path, sizeof(path)) != 0) {
            return neg_errno();
        }
        return chdir(path) == 0 ? 0 : neg_errno();
    }
    case SOSO_SYS_GETCWD: {
        char path[4096];
        if (getcwd(path, sizeof(path)) == NULL) {
            return neg_errno();
        }
        size_t n = strlen(path);
        if ((uint64_t)a1 < n + 1) {
            errno = EINVAL;
            return neg_errno();
        }
        memcpy((void *)(uintptr_t)a0, path, n + 1);
        return (int64_t)a0;
    }
    case SOSO_SYS_CLOCK_GETTIME: {
        clockid_t clk = CLOCK_REALTIME;
        if (a0 == SOSO_CLOCK_MONOTONIC) {
            clk = CLOCK_MONOTONIC;
        } else if (a0 != SOSO_CLOCK_REALTIME) {
            errno = EINVAL;
            return neg_errno();
        }
        struct timespec ts;
        if (clock_gettime(clk, &ts) != 0) {
            return neg_errno();
        }
        int64_t out[2] = {ts.tv_sec, ts.tv_nsec};
        memcpy((void *)(uintptr_t)a1, out, sizeof(out));
        return 0;
    }
    case SOSO_SYS_FLOCK: {
        /* LOCK_SH 1, LOCK_EX 2, LOCK_NB 4, LOCK_UN 8: mismos valores que Linux. */
        int mode = (int)(a1 & ~(int64_t)4);
        if (mode != LOCK_SH && mode != LOCK_EX && mode != LOCK_UN) {
            return host_errno(EINVAL);
        }
        int op = mode | ((a1 & 4) ? LOCK_NB : 0);
        if (flock((int)a0, op) != 0) {
            return errno == EWOULDBLOCK ? -SAL_EAGAIN : neg_errno();
        }
        return 0;
    }
    case SOSO_SYS_GETRANDOM: {
        if (a1 == 0) {
            return 0;
        }
#ifdef __APPLE__
        if (a1 < 0) {
            return host_errno(EINVAL);
        }
        if (a0 == 0) {
            return host_errno(EFAULT);
        }
        /* Darwin's cryptographic system RNG fills the whole buffer. */
        arc4random_buf((void *)(uintptr_t)a0, (size_t)a1);
        return a1;
#else
        ssize_t n = getrandom((void *)(uintptr_t)a0, (size_t)a1, 0);
        if (n < 0) {
            return neg_errno();
        }
        return (int64_t)n;
#endif
    }
    case SOSO_SYS_READ_TIMEOUT: {
        struct pollfd pfd = {.fd = (int)a0, .events = POLLIN};
        int pr = host_poll(&pfd, a3);
        if (pr < 0) {
            return neg_errno();
        }
        if (pr == 0) {
            errno = EAGAIN;
            return neg_errno();
        }
        return (int64_t)read((int)a0, (void *)(uintptr_t)a1, (size_t)a2);
    }
    case SOSO_SYS_TCP_CONNECT:
        return tcp_connect_linux((uint64_t)a0, a1);
    case SOSO_SYS_TCP_LISTEN: {
        if (a0 < 0 || a0 > UINT16_MAX) return host_errno(EINVAL);
        int s = host_tcp_socket();
        if (s < 0) {
            return neg_errno();
        }
        int one = 1;
        (void)setsockopt(s, SOL_SOCKET, SO_REUSEADDR, &one, sizeof(one));
        struct sockaddr_in in = {0};
        in.sin_family = AF_INET;
        in.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
        in.sin_port = htons((uint16_t)a0);
        if (bind(s, (struct sockaddr *)&in, sizeof(in)) != 0 || listen(s, 8) != 0) {
            host_socket_close_error(s);
            return neg_errno();
        }
        return (int64_t)s;
    }
    case SOSO_SYS_TCP_ACCEPT: {
        struct pollfd pfd = {.fd = (int)a0, .events = POLLIN};
        int pr = host_poll(&pfd, a1);
        if (pr < 0) {
            return neg_errno();
        }
        if (pr == 0) {
            return a0;
        }
        int c = host_tcp_accept((int)a0);
        return c < 0 ? neg_errno() : (int64_t)c;
    }
    case SOSO_SYS_DNS_RESOLVE: {
        char host[256];
        if (copy_user_str((uint64_t)a0, (uint64_t)a1, host, sizeof(host)) != 0) {
            return neg_errno();
        }
        struct addrinfo hints = {0}, *res = NULL;
        hints.ai_family = AF_INET;
        if (getaddrinfo(host, NULL, &hints, &res) != 0 || !res) {
            errno = ENOENT;
            return neg_errno();
        }
        struct sockaddr_in *in = (struct sockaddr_in *)res->ai_addr;
        memcpy((void *)(uintptr_t)a2, &in->sin_addr, 4);
        freeaddrinfo(res);
        return 0;
    }
    case SOSO_SYS_GETENV: {
        char name[256];
        if (copy_user_str((uint64_t)a0, (uint64_t)a1, name, sizeof(name)) != 0) {
            return neg_errno();
        }
        const char *val = getenv(name);
        if (!val) {
            return 0;
        }
        size_t n = strlen(val);
        if (n >= (size_t)a3) {
            errno = ERANGE;
            return neg_errno();
        }
        memcpy((void *)(uintptr_t)a2, val, n + 1);
        return (int64_t)n;
    }
    case SOSO_SYS_SPAWN_IO:
        return soso_spawn_io((uint64_t)a0);
    default:
        errno = ENOSYS;
        return neg_errno();
    }
}

#endif /* !SAL_SOSO */
