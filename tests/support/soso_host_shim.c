/* The `sal_os_*` layer of the soso SDK on top of the host's libc, so that the soso build of the
 * runtime (`-DSAL_SOSO -U__linux__`) runs under TSan. Only what the runtime needs to run
 * threads is real; files and processes are not there. */
#define _GNU_SOURCE
#include <errno.h>
#include <linux/futex.h>
#include <pthread.h>
#include <stdarg.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/syscall.h>
#include <time.h>
#include <unistd.h>

/* ---- heap, counting the blocks alive ---- */

static int64_t g_live;

int64_t sal_test_live_blocks(void) { return __atomic_load_n(&g_live, __ATOMIC_SEQ_CST); }

void *sal_os_malloc(size_t n) {
    void *p = aligned_alloc(16, (n + 31) & ~(size_t)15);
    if (p) {
        __atomic_fetch_add(&g_live, 1, __ATOMIC_SEQ_CST);
    }
    return p;
}

void *sal_os_realloc(void *p, size_t n) {
    if (!p) {
        return sal_os_malloc(n);
    }
    return realloc(p, n ? n : 1);
}

void sal_os_free(void *p) {
    if (p) {
        __atomic_fetch_sub(&g_live, 1, __ATOMIC_SEQ_CST);
    }
    free(p);
}

/* ---- threads ---- */

typedef struct {
    pthread_t tid;
    void (*entry)(void *);
    void *arg;
} HostThread;

static _Thread_local void *t_slot;

void *sal_os_tls_get(void) { return t_slot; }
void sal_os_tls_set(void *p) { t_slot = p; }

static void *host_entry(void *vp) {
    HostThread *t = vp;
    t->entry(t->arg);
    return NULL;
}

int64_t sal_os_thread_spawn(void (*entry)(void *), void *arg, size_t stack) {
    HostThread *t = malloc(sizeof *t);
    t->entry = entry;
    t->arg = arg;
    pthread_attr_t attr;
    pthread_attr_init(&attr);
    pthread_attr_setstacksize(&attr, stack ? stack : 256 * 1024);
    int rc = pthread_create(&t->tid, &attr, host_entry, t);
    pthread_attr_destroy(&attr);
    if (rc != 0) {
        free(t);
        return -rc;
    }
    return (int64_t)(intptr_t)t;
}

int sal_os_thread_join(int64_t h) {
    HostThread *t = (HostThread *)(intptr_t)h;
    int rc = pthread_join(t->tid, NULL);
    free(t);
    return -rc;
}

int sal_os_futex_wait(const uint32_t *addr, uint32_t expected) {
    long rc = syscall(SYS_futex, addr, FUTEX_WAIT_PRIVATE, expected, NULL, NULL, 0);
    return rc < 0 ? -errno : 0;
}

int sal_os_futex_wake(const uint32_t *addr, uint32_t n) {
    long rc = syscall(SYS_futex, addr, FUTEX_WAKE_PRIVATE, n, NULL, NULL, 0);
    return rc < 0 ? -errno : (int)rc;
}

/* ---- output ---- */

typedef struct {
    int64_t fd;
    int error;
} SosoFile;

static SosoFile g_out = {1, 0}, g_err = {2, 0};
SosoFile *sal_os_stdout = &g_out, *sal_os_stderr = &g_err;

size_t sal_os_fwrite(const void *p, size_t size, size_t n, SosoFile *f) {
    return write((int)f->fd, p, size * n) == (ssize_t)(size * n) ? n : 0;
}
int sal_os_fflush(SosoFile *f) { (void)f; return 0; }
_Noreturn void sal_os_exit(int code) { _exit(code); }

/* The harness flags rename the runtime's printf family to these. */
int soso_test_fprintf(SosoFile *f, const char *fmt, ...) {
    va_list ap;
    va_start(ap, fmt);
    int n = vdprintf((int)f->fd, fmt, ap);
    va_end(ap);
    return n;
}
int soso_test_printf(const char *fmt, ...) {
    va_list ap;
    va_start(ap, fmt);
    int n = vdprintf(1, fmt, ap);
    va_end(ap);
    return n;
}

int sal_os_clock_gettime(int id, void *ts) { (void)id; return clock_gettime(CLOCK_MONOTONIC, ts); }
double sal_os_strtod(const char *s, char **end) { return strtod(s, end); }
long long sal_os_strtoll(const char *s, char **end, int base) { return strtoll(s, end, base); }
int sal_os_getpid(void) { return getpid(); }
char *sal_os_getenv(const char *s) { (void)s; return NULL; }

/* ---- not there ---- */

void *sal_os_fopen(const char *p, const char *m) { (void)p; (void)m; return NULL; }
int sal_os_fclose(void *f) { (void)f; return -1; }
size_t sal_os_fread(void *p, size_t s, size_t n, void *f) { (void)p; (void)s; (void)n; (void)f; return 0; }
int sal_os_fseek(void *f, long o, int w) { (void)f; (void)o; (void)w; return -1; }
long sal_os_ftell(void *f) { (void)f; return -1; }
int sal_os_mkdir(const char *p, int m) { (void)p; (void)m; return -1; }
int sal_os_stat(const char *p, void *st) { (void)p; (void)st; return -1; }
int sal_os_access(const char *p, int m) { (void)p; (void)m; return -1; }
int64_t sal_os_spawn(const char *b, const char *const *a, size_t n) { (void)b; (void)a; (void)n; return -1; }
char *sal_os_capture(const char *b, const char *a) { (void)b; (void)a; return NULL; }
char *sal_os_realpath(const char *p) { (void)p; return NULL; }
