/* Compiler-owned, freestanding Linux x86-64 scalar file mediator.
 * Compiled from embedded source, never from a project's runtime directory.
 * No SAL-provided address: only literal wrapper paths and scalar indexes.
 */
typedef unsigned long u64;
typedef unsigned int u32;
typedef unsigned short u16;
typedef long i64;

static i64 sc(long n, long a, long b, long c, long d, long e, long f) {
    register long r10 __asm__("r10") = d;
    register long r8 __asm__("r8") = e;
    register long r9 __asm__("r9") = f;
    long result;
    __asm__ volatile ("syscall" : "=a"(result) : "a"(n), "D"(a), "S"(b), "d"(c),
        "r"(r10), "r"(r8), "r"(r9) : "rcx", "r11", "memory");
    return result;
}

struct open_how { u64 flags, mode, resolve; };
/* Linux statx UAPI offsets, including device major/minor at 136/140. */
struct statx_buf {
    u32 mask, blksize;
    u64 attributes;
    u32 nlink, uid, gid;
    u16 mode, spare0;
    u64 ino, size, blocks, attributes_mask;
    unsigned char timestamps[64];
    u32 rdev_major, rdev_minor, dev_major, dev_minor;
    unsigned char tail[112];
};
_Static_assert(sizeof(struct statx_buf) == 256, "statx ABI size");
_Static_assert(__builtin_offsetof(struct statx_buf, dev_major) == 136, "statx ABI offset");

static void close_fd(i64 fd) { if (fd >= 0) sc(3, fd, 0, 0, 0, 0, 0); }
static int checked_stat(i64 fd, struct statx_buf *st) {
    /* TYPE | NLINK | INO | SIZE, AT_EMPTY_PATH */
    const u32 mask = 0x305;
    return sc(332, fd, (long)"", 4096, mask, (long)st, 0) == 0
        && (st->mask & mask) == mask && (st->mode & 0xf000) == 0x8000
        && st->nlink == 1 && st->size <= 1048576;
}
static int same_inode(const struct statx_buf *a, const struct statx_buf *b) {
    return a->ino == b->ino && a->dev_major == b->dev_major && a->dev_minor == b->dev_minor;
}

/* Return size, one unsigned byte, or -1. Each call observes the file anew;
 * this is not a persistent snapshot and does not promise atomicity with writers.
 */
i64 scs_file_scalar(const char *path, i64 index, i64 byte) {
    if (byte && (index < 0 || index >= 1048576)) return -1;
    struct open_how how = {0x280000, 0, 7}; /* O_PATH|O_CLOEXEC, NO_XDEV|NO_MAGICLINKS|NO_SYMLINKS */
    i64 pinned = -1, proc = -1, data = -1, result = -1;
    struct statx_buf before, after;
    pinned = sc(437, -100, (long)path, (long)&how, sizeof(how), 0, 0);
    if (pinned < 0 || !checked_stat(pinned, &before)) goto done;

    /* Only the trusted kernel's procfs descriptor lookup may reopen the
     * pinned inode. Never reopen the original pathname for data I/O.
     */
    proc = sc(257, -100, (long)"/proc/self/fd", 0x90000, 0, 0, 0);
    if (proc < 0) goto done;
    u64 fs[32];
    if (sc(138, proc, (long)fs, 0, 0, 0, 0) != 0 || fs[0] != 0x9fa0) goto done;
    char fd_name[24];
    unsigned int pos = sizeof(fd_name) - 1;
    fd_name[pos] = 0;
    u64 n = (u64)pinned;
    do { fd_name[--pos] = '0' + n % 10; n /= 10; } while (n);
    /* O_RDONLY|O_CLOEXEC|O_NONBLOCK|O_NOCTTY */
    data = sc(257, proc, (long)&fd_name[pos], 0x80900, 0, 0, 0);
    if (data < 0 || !checked_stat(data, &after) || !same_inode(&before, &after)) goto done;
    if (!byte) {
        result = (i64)after.size;
    } else if ((u64)index < after.size) {
        unsigned char value;
        i64 count = sc(17, data, (long)&value, 1, index, 0, 0);
        if (count == 1 && checked_stat(data, &after) && same_inode(&before, &after)
            && (u64)index < after.size) result = value;
    }
done:
    close_fd(data); close_fd(proc); close_fd(pinned);
    return result;
}


/* Exclusive creation only. A failed write can leave a partial new file;
 * never unlink by pathname as rollback (the name might have been replaced).
 */
i64 scs_file_create(const char *path, const unsigned char *data, u64 len) {
    if (len > 1048576) return -1;
    /* O_WRONLY|O_CREAT|O_EXCL|O_NOCTTY|O_CLOEXEC, 0600; no link/mount crossing. */
    struct open_how how = {0x801c1, 0600, 7};
    i64 fd = sc(437, -100, (long)path, (long)&how, sizeof(how), 0, 0);
    if (fd < 0) return -1;
    struct statx_buf before, after;
    i64 result = -1;
    if (!checked_stat(fd, &before) || before.size != 0) goto done;
    u64 off = 0;
    while (off < len) {
        i64 n = sc(1, fd, (long)(data + off), len - off, 0, 0, 0);
        if (n == -4) continue;
        if (n <= 0 || (u64)n > len - off) goto done;
        off += (u64)n;
    }
    if (checked_stat(fd, &after) && same_inode(&before, &after) && after.size == len)
        result = 0;
done:
    if (sc(3, fd, 0, 0, 0, 0, 0) != 0) result = -1;
    return result;
}


/* A bounded connectivity check to an immutable compiler-provided sockaddr.
 * No DNS, caller-owned descriptor, or arbitrary socket options.
 */
struct scs_pollfd { int fd; short events, revents; };
static i64 tcp_connect_fd(const unsigned char *address, i64 family, i64 length) {
    if (!((family == 2 && length == 16) || (family == 10 && length == 28))) return -1;
    /* SOCK_STREAM | SOCK_NONBLOCK | SOCK_CLOEXEC, IPPROTO_TCP */
    i64 fd = sc(41, family, 0x80801, 6, 0, 0, 0);
    if (fd < 0) return -1;
    i64 result = -1;
    i64 connected = sc(42, fd, (long)address, length, 0, 0, 0);
    if (connected == 0) {
        result = 0;
    } else if (connected == -115) { /* EINPROGRESS */
        struct scs_pollfd p = {(int)fd, 4, 0}; /* POLLOUT */
        /* One bounded wait; interruptions fail closed rather than extending it. */
        if (sc(7, (long)&p, 1, 1000, 0, 0, 0) == 1 && (p.revents & 4)) {
            int error = -1;
            u32 size = sizeof(error);
            if (sc(55, fd, 1, 4, (long)&error, (long)&size) == 0
                && size == sizeof(error) && error == 0) result = 0;
        }
    }
    if (result == 0) return fd;
    close_fd(fd);
    return -1;
}

i64 scs_tcp_probe(const unsigned char *address, i64 family, i64 length) {
    i64 fd = tcp_connect_fd(address, family, length);
    if (fd < 0) return -1;
    close_fd(fd);
    return 0;
}


/* Private session table. The restricted backend currently runs one thread.
 * IDs are never descriptor numbers, never reused and never authorize a
 * different module or endpoint. All endpoint data comes from read-only
 * compiler-owned wrappers, not SAL memory.
 */
struct scs_endpoint {
    u64 owner;
    u32 length;
    unsigned char address[28];
};
_Static_assert(sizeof(struct scs_endpoint) == 40, "endpoint ABI");
struct scs_session {
    i64 id;
    i64 fd;
    const struct scs_endpoint *endpoint;
    u64 sent, received;
};
static struct scs_session sessions[64];
static u64 next_session = 1;

static int same_endpoint(const struct scs_endpoint *a, const struct scs_endpoint *b) {
    if (a->owner != b->owner || a->length != b->length) return 0;
    for (u32 i = 0; i < a->length; ++i)
        if (a->address[i] != b->address[i]) return 0;
    return 1;
}

static struct scs_session *session_lookup(const struct scs_endpoint *endpoint, i64 id) {
    if (id <= 0) return 0;
    for (unsigned i = 0; i < 64; ++i) {
        struct scs_session *s = &sessions[i];
        if (s->id == id && same_endpoint(s->endpoint, endpoint)) return s;
    }
    return 0;
}

static i64 session_open(const struct scs_endpoint *endpoint) {
    unsigned used = 0;
    struct scs_session *free_slot = 0;
    for (unsigned i = 0; i < 64; ++i) {
        struct scs_session *s = &sessions[i];
        if (!s->id) { if (!free_slot) free_slot = s; }
        else if (s->endpoint->owner == endpoint->owner) ++used;
    }
    if (!free_slot || used >= 8 || next_session > 0x7fffffffffffffffUL) return -1;
    i64 fd = tcp_connect_fd(endpoint->address, endpoint->address[0], endpoint->length);
    if (fd < 0) return -1;
    free_slot->id = (i64)next_session++;
    free_slot->fd = fd;
    free_slot->endpoint = endpoint;
    free_slot->sent = free_slot->received = 0;
    return free_slot->id;
}

static int session_ready(i64 fd, short events) {
    struct scs_pollfd p = {(int)fd, events, 0};
    return sc(7, (long)&p, 1, 1000, 0, 0, 0) == 1
        && (p.revents & (events | 8 | 16)); /* include error/hangup for EOF */
}

/* op 0=open, 1=send byte, 2=receive byte, 3=close.
 * -1 error/timeout/quota, -2 orderly EOF (receive only).
 */
i64 scs_tcp_session(const struct scs_endpoint *endpoint, i64 op, i64 id, i64 value) {
    if (!endpoint->owner || !((endpoint->address[0] == 2 && endpoint->length == 16)
        || (endpoint->address[0] == 10 && endpoint->length == 28))) return -1;
    if (op == 0) return session_open(endpoint);
    struct scs_session *s = session_lookup(endpoint, id);
    if (!s) return -1;
    if (op == 3) {
        i64 fd = s->fd;
        s->id = 0; s->endpoint = 0; s->fd = -1;
        s->sent = s->received = 0;
        return sc(3, fd, 0, 0, 0, 0, 0) == 0 ? 0 : -1;
    }
    if (op == 1) {
        if (value < 0 || value > 255 || s->sent >= 1048576) return -1;
        unsigned char byte = (unsigned char)value;
        /* MSG_NOSIGNAL avoids terminating the process on a closed peer. */
        i64 n = sc(44, s->fd, (long)&byte, 1, 0x4000, 0, 0);
        if (n == -11 && session_ready(s->fd, 4))
            n = sc(44, s->fd, (long)&byte, 1, 0x4000, 0, 0);
        if (n != 1) return -1;
        ++s->sent;
        return 0;
    }
    if (op == 2) {
        if (s->received >= 1048576) return -1;
        unsigned char byte;
        i64 n = sc(45, s->fd, (long)&byte, 1, 0, 0, 0);
        if (n == -11 && session_ready(s->fd, 1))
            n = sc(45, s->fd, (long)&byte, 1, 0, 0, 0);
        if (n == 0) return -2;
        if (n != 1) return -1;
        ++s->received;
        return byte;
    }
    return -1;
}
