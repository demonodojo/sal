#ifndef _WIN32
#define _POSIX_C_SOURCE 200809L
#define _DEFAULT_SOURCE
#ifdef __APPLE__
#define _DARWIN_C_SOURCE
#endif
#endif
#include "sal_runtime.h"

#ifdef SAL_SOSO
#include "soso/platform.h"
#include "soso/sync.h"
#else
#include <stddef.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <sys/stat.h>
#include <limits.h>
#ifdef _WIN32
#ifndef WIN32_LEAN_AND_MEAN
#define WIN32_LEAN_AND_MEAN
#endif
#include <windows.h>
#include <process.h>
#include "windows/fs.h"
#include <shellapi.h>
#else
#include <unistd.h>
#include <spawn.h>
#include <fcntl.h>
#include <sys/wait.h>
#include <errno.h>
#include <regex.h>
#include <sys/resource.h>
#include <sys/mman.h>
#include <pthread.h>
#endif

#endif

/* Threads (SPEC «Hilos»): the mutable state of the runtime is per thread (`SalThreadState`)
 * or locked. */
#ifdef SAL_SOSO
#define SAL_LOCK(m) sal_futex_mutex_lock(&(m))
#define SAL_UNLOCK(m) sal_futex_mutex_unlock(&(m))
#elif defined(_WIN32)
#define SAL_LOCK(m) AcquireSRWLockExclusive(&(m))
#define SAL_UNLOCK(m) ReleaseSRWLockExclusive(&(m))
#else
#define SAL_LOCK(m) pthread_mutex_lock(&(m))
#define SAL_UNLOCK(m) pthread_mutex_unlock(&(m))
#endif
#if !defined(SAL_SOSO) && __has_include(<execinfo.h>)
#include <execinfo.h>
#define SAL_HAVE_BACKTRACE 1
#endif
#if defined(__APPLE__)
#include <mach-o/dyld.h>
#include <crt_externs.h>

/* The path can exceed a fixed buffer. Darwin returns the needed capacity. */
static char *sal_darwin_executable_path(void) {
    uint32_t cap = 0;
    char dummy;
    if (_NSGetExecutablePath(&dummy, &cap) != -1 || cap == 0) {
        return NULL;
    }
    char *path = (char *)malloc(cap);
    if (!path) {
        return NULL;
    }
    if (_NSGetExecutablePath(path, &cap) != 0) {
        free(path);
        return NULL;
    }
    char *resolved = realpath(path, NULL);
    if (resolved) {
        free(path);
        return resolved;
    }
    return path;
}
#endif
#if defined(__linux__) || defined(__APPLE__)
#include <sys/stat.h>
static void chmod_dst_exec(const char *dst) {
    chmod(dst, 0755);
}
#endif

/* Use UTF-8 paths at the SAL API, and preserve the existing CRT behavior
 * on POSIX and Soso. Windows long is 32 bits even on a 64-bit target. */
#ifdef _WIN32
#define sal_file_open sal_win_fopen
#define sal_file_readable sal_win_access_read
#define sal_file_seek _fseeki64
#define sal_file_tell _ftelli64
#define SAL_FILE_OFFSET_MAX INT64_MAX
#else
#define sal_file_open fopen
#define sal_file_readable(path) access((path), R_OK)
#define sal_file_seek fseek
#define sal_file_tell ftell
#define SAL_FILE_OFFSET_MAX LONG_MAX
#endif

static int64_t g_argc = 0;
static const char **g_argv = NULL;

/* Request arenas: a per-thread stack of page regions. Host heap allocated
 * while one is active comes from its pages and dies with sal_arena_leave.
 * gpu/tpu heaps and the fused tensor region (sal_region_*) stay out of this. */
#define SAL_ARENA_PAGE ((size_t)64 * 1024)

typedef struct SalPage {
    struct SalPage *next;
    size_t cap;
    size_t off;
    size_t map_size;
    unsigned char *data;
} SalPage;

typedef struct SalArena {
    struct SalArena *parent;
    SalPage *pages;
} SalArena;

enum { SAL_PLACE_N = 3 };

typedef struct {
    void *base;
    int64_t cap;
    int64_t off;
    int active;
    /* Offset and size of each block handed out, so `sal_region_escape` can copy one out. */
    int64_t *blocks;
    int nblocks;
    int capblocks;
} SalRegion;

struct SalVec;

/* What each thread has of its own; a new thread starts with all of it zeroed, so it does not
 * inherit the arena of the one that spawned it. */
typedef struct {
    SalArena *arena;                /* innermost @arena region */
    SalRegion regions[SAL_PLACE_N]; /* fused tensor region of each place */
    struct SalVec *lex_vecs;        /* slab of the lexer */
    int64_t *lex_ints;
    size_t lex_nt;
    size_t lex_cap;
} SalThreadState;

#ifdef SAL_SOSO
/* soso links static binaries without PT_TLS: the state hangs from the pointer slot that the
 * SDK keeps per thread. The main thread sets its own in sal_runtime_init, before any
 * allocation; the others run inside sal_thread_state_run. */
static SalThreadState g_main_state;
#define g_state (*(SalThreadState *)sal_os_tls_get())

/* Runs `body(arg)` as the whole life of a new thread, with a state that dies with it. */
void sal_thread_state_run(void (*body)(void *), void *arg) {
    SalThreadState state;
    memset(&state, 0, sizeof(state));
    sal_os_tls_set(&state);
    body(arg);
    sal_os_tls_set(NULL);
}
#else
static _Thread_local SalThreadState g_state;
#endif

static void *sal_sys_alloc_site(size_t n, const char *site) {
    if (n == 0) {
        n = 1;
    }
    n = (n + 15u) & ~15u;
#ifdef SAL_INSTRUMENT
    return sal_instrument_malloc((int64_t)n, 0, site ? site : "?");
#elif defined(SAL_SOSO) || defined(_WIN64)
    /* The 64-bit Windows CRT heap is 16-byte aligned; keep ordinary
     * malloc/realloc/free compatible rather than mixing _aligned_free. */
    return malloc(n);
#else
    return aligned_alloc(16, n);
#endif
}

static void sal_sys_free(void *p) {
    if (!p) {
        return;
    }
#ifdef SAL_INSTRUMENT
    sal_instrument_free(p);
#else
    free(p);
#endif
}

static SalPage *sal_page_map(size_t cap) {
    size_t hdr = (sizeof(SalPage) + 15u) & ~15u;
    if (cap > SIZE_MAX - hdr) {
        sal_panic("arena size overflow");
    }
    size_t map_size = hdr + cap;
    unsigned char *raw;
#ifdef SAL_SOSO
    raw = (unsigned char *)malloc(map_size);
#elif defined(_WIN32)
    raw = (unsigned char *)VirtualAlloc(NULL, map_size, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE);
#else
    raw = (unsigned char *)mmap(NULL, map_size, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (raw == (unsigned char *)MAP_FAILED) {
        raw = NULL;
    }
#endif
    if (!raw) {
        sal_panic("oom");
    }
    SalPage *pg = (SalPage *)raw;
    pg->next = NULL;
    pg->cap = cap;
    pg->off = 0;
    pg->map_size = map_size;
    pg->data = raw + hdr;
#ifdef SAL_INSTRUMENT
    sal_instrument_alloc(pg->data, (int64_t)cap, 0, "arena_page");
#endif
    return pg;
}

static void sal_page_unmap(SalPage *pg) {
    unsigned char *raw = (unsigned char *)pg;
#ifdef SAL_INSTRUMENT
    sal_instrument_free(pg->data);
#endif
#ifdef SAL_SOSO
    free(raw);
#elif defined(_WIN32)
    if (!VirtualFree(raw, 0, MEM_RELEASE)) {
        sal_panic("arena release failed");
    }
#else
    munmap(raw, pg->map_size);
#endif
}

static int sal_ptr_in_arena(const SalArena *a, const void *p) {
    const unsigned char *u = (const unsigned char *)p;
    for (const SalPage *pg = a->pages; pg; pg = pg->next) {
        if (u >= pg->data && u < pg->data + pg->cap) {
            return 1;
        }
    }
    return 0;
}

static int sal_ptr_in_any(const void *p) {
    if (!p) {
        return 0;
    }
    for (const SalArena *a = g_state.arena; a; a = a->parent) {
        if (sal_ptr_in_arena(a, p)) {
            return 1;
        }
    }
    return 0;
}

static SalArena *sal_arena_owning(const void *p) {
    if (!p) {
        return NULL;
    }
    for (SalArena *a = g_state.arena; a; a = a->parent) {
        if (sal_ptr_in_arena(a, p)) {
            return a;
        }
    }
    return NULL;
}

static void *sal_arena_bump(SalArena *a, size_t n) {
    if (n == 0) {
        n = 1;
    }
    n = (n + 15u) & ~15u;
    SalPage *pg = a->pages;
    if (pg && pg->off + n <= pg->cap) {
        void *p = pg->data + pg->off;
        pg->off += n;
        return p;
    }
    size_t cap = n > SAL_ARENA_PAGE ? n : SAL_ARENA_PAGE;
    SalPage *np = sal_page_map(cap);
    np->next = a->pages;
    a->pages = np;
    np->off = n;
    return np->data;
}

static SalArena *sal_arena_hold(void *owner) {
    SalArena *prev = g_state.arena;
    g_state.arena = owner ? sal_arena_owning(owner) : NULL;
    return prev;
}

static void sal_arena_restore(SalArena *prev) {
    g_state.arena = prev;
}

void sal_arena_enter(void) {
    SalArena *a = (SalArena *)sal_sys_alloc_site(sizeof(SalArena), "arena_frame");
    if (!a) {
        sal_panic("oom");
    }
    a->parent = g_state.arena;
    a->pages = NULL;
    g_state.arena = a;
}

void sal_arena_leave(void) {
    SalArena *a = g_state.arena;
    if (!a) {
        return;
    }
    g_state.arena = a->parent;
    SalPage *pg = a->pages;
    while (pg) {
        SalPage *n = pg->next;
        sal_page_unmap(pg);
        pg = n;
    }
    sal_sys_free(a);
}

/* Distinguish heap-backed container storage from a genuinely unclosed
 * arena frame/page in the instrumented leak report. Allocation and
 * release semantics are unchanged. */
static void *sal_arena_alloc_in_site(void *owner, int64_t n, const char *site) {
    size_t sz = n > 0 ? (size_t)n : 1;
    SalArena *own = owner ? sal_arena_owning(owner) : NULL;
    if (!own) {
        return sal_sys_alloc_site(sz, site);
    }
    return sal_arena_bump(own, sz);
}

void *sal_arena_alloc_in(void *owner, int64_t n) {
    return sal_arena_alloc_in_site(owner, n, "owner_heap");
}

void *sal_arena_realloc(void *old, int64_t old_n, int64_t new_n) {
    size_t nn = new_n > 0 ? (size_t)new_n : 1;
    size_t on = old_n > 0 ? (size_t)old_n : 0;
    if (old && sal_ptr_in_any(old)) {
        void *neu = sal_arena_alloc_in(old, (int64_t)nn);
        if (!neu) {
            return NULL;
        }
        if (on) {
            memcpy(neu, old, on < nn ? on : nn);
        }
        return neu;
    }
    return realloc(old, nn);
}

static void *sal_xmalloc(size_t n, const char *site) {
    if (g_state.arena) {
        return sal_arena_bump(g_state.arena, n);
    }
    return sal_sys_alloc_site(n, site);
}

static void sal_xfree(void *p) {
    if (!p || sal_ptr_in_any(p)) {
        return;
    }
    sal_sys_free(p);
}

/* String layout: [cap: i64][len: i64][bytes…][0]; value points at bytes. */
#define SAL_STR_HDR 16

static const struct __attribute__((aligned(16))) {
    int64_t cap;
    int64_t len;
    char b[1];
} g_sal_empty_blk = {0, 0, ""};

static const char *g_sal_empty = g_sal_empty_blk.b;

static inline int64_t sal_str_cap(const char *p) {
    if (!p) {
        return 0;
    }
    return *(const int64_t *)((const unsigned char *)p - SAL_STR_HDR);
}

static inline int64_t sal_str_len_raw(const char *p) {
    if (!p) {
        return 0;
    }
    return *(const int64_t *)((const unsigned char *)p - 8);
}

static inline char *sal_str_base(const char *p) {
    return (char *)((unsigned char *)p - SAL_STR_HDR);
}

/* Longest String content: len, cap and the 16-byte header must fit in i64 (SPEC «String»). */
#define SAL_STR_MAX_LEN ((size_t)INT64_MAX - SAL_STR_HDR - 1)

/* a + b for String lengths; panics instead of wrapping (SPEC «String»: no shorter block). */
static size_t sal_str_len_add(size_t a, size_t b) {
    if (a > SAL_STR_MAX_LEN || b > SAL_STR_MAX_LEN - a) {
        sal_panic("string length overflow");
    }
    return a + b;
}

/* Copies n bytes. Up to 16 they go as two overlapping loads and stores of 8, 4, 2 or 1 bytes,
 * inline: an accumulator appends short pieces (`acc = acc + ","`), and a call to memcpy for
 * them cost more than the rest of the append. `dst` and `src` do not overlap. */
static inline void sal_copy_bytes(char *dst, const char *src, size_t n) {
    if (n >= 8 && n <= 16) {
        uint64_t a, b;
        memcpy(&a, src, 8);
        memcpy(&b, src + n - 8, 8);
        memcpy(dst, &a, 8);
        memcpy(dst + n - 8, &b, 8);
    } else if (n >= 4 && n < 8) {
        uint32_t a, b;
        memcpy(&a, src, 4);
        memcpy(&b, src + n - 4, 4);
        memcpy(dst, &a, 4);
        memcpy(dst + n - 4, &b, 4);
    } else if (n >= 2 && n < 4) {
        uint16_t a, b;
        memcpy(&a, src, 2);
        memcpy(&b, src + n - 2, 2);
        memcpy(dst, &a, 2);
        memcpy(dst + n - 2, &b, 2);
    } else if (n == 1) {
        *dst = *src;
    } else if (n > 16) {
        memcpy(dst, src, n);
    }
}

/* A new, private String block with room for `cap_bytes` (>= content_len + 1). Nobody else
 * sees it until the caller returns it: that is the only place String bytes are written. */
static char *sal_str_alloc_size(size_t content_len, size_t cap_bytes) {
    if (content_len > SAL_STR_MAX_LEN) {
        sal_panic("string length overflow");
    }
    if (cap_bytes < content_len + 1) {
        cap_bytes = content_len + 1;
    }
    if (cap_bytes > SAL_STR_MAX_LEN + 1) {
        sal_panic("string length overflow");
    }
    size_t total = (size_t)SAL_STR_HDR + cap_bytes;
    /* malloc already aligns the header on these hosts. Rounding the request
     * to 16 as well pushes even a one-byte String into a larger size class. */
    char *base;
#if !defined(SAL_INSTRUMENT) && !defined(SAL_SOSO)
    if (_Alignof(max_align_t) >= 16 && !g_state.arena) {
        base = malloc(total);
    } else
#endif
    {
        base = sal_xmalloc(total, "strdup");
    }
    if (!base) {
        sal_panic("oom");
    }
    int64_t *h = (int64_t *)base;
    h[0] = (int64_t)cap_bytes;
    h[1] = (int64_t)content_len;
    char *p = base + SAL_STR_HDR;
    p[content_len] = '\0';
    return p;
}

/* Wrap a libc C string (argv, getenv, …) into a heap String. */
static char *sal_str_from_cstr(const char *s) {
    if (!s || s[0] == '\0') {
        return (char *)g_sal_empty;
    }
    size_t n = strlen(s);
    char *p = sal_str_alloc_size(n, n + 1);
    if (!p) {
        return NULL;
    }
    memcpy(p, s, n + 1);
    return p;
}

void sal_runtime_init(int64_t argc, const char **argv) {
#ifdef SAL_SOSO
    sal_os_tls_set(&g_main_state);
#endif
    g_argc = argc;
    g_argv = argv;
#ifdef _WIN32
    /* CRT main receives the active ANSI code page, not necessarily UTF-8.
     * Keep an owned UTF-8 argv for the process lifetime. */
    int count = 0;
    wchar_t **wide = CommandLineToArgvW(GetCommandLineW(), &count);
    if (wide && count > 0) {
        const char **utf8 = calloc((size_t)count + 1, sizeof(*utf8));
        if (!utf8) sal_panic("out of memory converting argv");
        for (int i = 0; i < count; ++i) {
            utf8[i] = sal_win_utf8(wide[i]);
            if (!utf8[i]) sal_panic("cannot convert command line to UTF-8");
        }
        g_argc = count;
        g_argv = utf8;
    }
    if (wide) LocalFree(wide);
#endif
#if !defined(SAL_SOSO) && !defined(_WIN32)
    /* Selfhost uses deep recursion (lexer/parser); raise soft stack limit. */
    {
        struct rlimit rl;
        if (getrlimit(RLIMIT_STACK, &rl) == 0) {
            rl.rlim_cur = rl.rlim_max;
            if (rl.rlim_cur < (rlim_t)64 * 1024 * 1024) {
                rl.rlim_cur = (rlim_t)64 * 1024 * 1024;
                if (rl.rlim_cur > rl.rlim_max) {
                    rl.rlim_cur = rl.rlim_max;
                }
            }
            setrlimit(RLIMIT_STACK, &rl);
        }
    }
#endif
}

int64_t sal_argc(void) {
    return g_argc;
}

char *sal_argv(int64_t i) {
    if (i < 0 || i >= g_argc || !g_argv || !g_argv[i]) {
        return (char *)g_sal_empty;
    }
    return sal_str_from_cstr(g_argv[i]);
}

char *sal_strdup(const char *s) {
    if (!s) {
        s = g_sal_empty;
    }
    if (s == g_sal_empty) {
        return (char *)g_sal_empty;
    }
    size_t n = (size_t)sal_str_len_raw(s);
    char *out = sal_str_alloc_size(n, n + 1);
    sal_copy_bytes(out, s, n);
    return out;
}

void sal_free(void *p) {
    if (!p) {
        return;
    }
    const char *s = (const char *)p;
    if (s == g_sal_empty) {
        return;
    }
    if (sal_str_cap(s) == 0) {
        return;
    }
    sal_xfree(sal_str_base(s));
}

int64_t sal_path_readable(const char *path) {
    if (!path || !path[0]) {
        return 0;
    }
    return sal_file_readable(path) == 0 ? 1 : 0;
}

char *sal_read_file(const char *path) {
    if (!path) {
        return (char *)g_sal_empty;
    }
    FILE *f = sal_file_open(path, "rb");
    if (!f) {
#ifdef SAL_SOSO
        sal_panic("no se puede leer el archivo");
#endif
        return (char *)g_sal_empty;
    }
    if (sal_file_seek(f, 0, SEEK_END) != 0) {
        fclose(f);
#ifdef SAL_SOSO
        sal_panic("no se puede medir el archivo");
#endif
        return (char *)g_sal_empty;
    }
    int64_t sz = sal_file_tell(f);
    /* On some hosts a directory opens with the maximum file offset. */
    if (sz < 0 || sz == SAL_FILE_OFFSET_MAX || (uint64_t)sz > SIZE_MAX - SAL_STR_HDR - 16u) {
        fclose(f);
#ifdef SAL_SOSO
        sal_panic("no se puede medir el archivo");
#endif
        return (char *)g_sal_empty;
    }
    if (sal_file_seek(f, 0, SEEK_SET) != 0) {
        fclose(f);
#ifdef SAL_SOSO
        sal_panic("no se puede posicionar el archivo");
#endif
        return (char *)g_sal_empty;
    }
    size_t n = (size_t)sz;
    char *p = sal_str_alloc_size(n, n + 1);
    if (!p) {
        fclose(f);
#ifdef SAL_SOSO
        sal_panic("memoria insuficiente al leer el archivo");
#endif
        return NULL;
    }
    size_t got = fread(p, 1, n, f);
    fclose(f);
#ifdef SAL_SOSO
    if (got != n) sal_panic("lectura incompleta");
#endif
    p[got] = '\0';
    *(int64_t *)((unsigned char *)p - 8) = (int64_t)got;
    return p;
}

int64_t sal_write_file(const char *path, const char *data) {
    const char *bytes = data ? data : g_sal_empty;
    FILE *f;
    if (!path || path[0] == '\0' || (path[0] == '-' && path[1] == '\0')) {
        f = stdout;
    } else {
        f = sal_file_open(path, "wb");
        if (!f) {
            return 1;
        }
    }
    size_t n = (size_t)sal_str_len_raw(bytes);
    size_t w = fwrite(bytes, 1, n, f);
    if (f != stdout) {
        if (fclose(f) != 0) return 1;
    } else {
        fflush(stdout);
    }
    return w == n ? 0 : 1;
}

int64_t sal_print_str(const char *data) {
    return sal_write_file("-", data);
}

int64_t sal_eprint_str(const char *data) {
    const char *bytes = data ? data : g_sal_empty;
    size_t n = (size_t)sal_str_len_raw(bytes);
    size_t w = fwrite(bytes, 1, n, stderr);
    fflush(stderr);
    return w == n ? 0 : 1;
}

char *sal_getenv(const char *name) {
    if (!name) {
        return (char *)g_sal_empty;
    }
#ifdef _WIN32
    char *v = sal_win_env(name);
    char *result = sal_str_from_cstr(v ? v : "");
    free(v);
#else
    const char *v = getenv(name);
    char *result = sal_str_from_cstr(v ? v : "");
#ifdef SAL_SOSO
    free((void *)v);
#endif
#endif
    return result;
}

int64_t sal_mkdir_p(const char *path) {
    if (!path || path[0] == '\0') {
        return 1;
    }
#ifdef _WIN32
    return sal_win_mkdir_p(path);
#else
    char *tmp = sal_strdup(path);
    if (!tmp) {
        return 1;
    }
    size_t n = strlen(tmp);
    for (size_t i = 1; i < n; i++) {
        if (tmp[i] == '/') {
            tmp[i] = '\0';
            if (tmp[0] != '\0') {
                mkdir(tmp, 0755);
            }
            tmp[i] = '/';
        }
    }
    int rc = 0;
    if (mkdir(tmp, 0755) != 0) {
        /* EEXIST is ok; check directory. */
        struct stat st;
        if (stat(tmp, &st) != 0 || !S_ISDIR(st.st_mode)) {
            rc = 1;
        }
    }
    sal_free(tmp);
    return rc;
#endif
}

#if !defined(SAL_SOSO) && !defined(_WIN32)
int64_t sal_regex_match(const char *s, const char *pat) {
    if (!s) {
        s = g_sal_empty;
    }
    if (!pat) {
        pat = g_sal_empty;
    }
    regex_t re;
    if (regcomp(&re, pat, REG_EXTENDED | REG_NOSUB) != 0) {
        return 0;
    }
    int64_t ok = regexec(&re, s, 0, NULL, 0) == 0 ? 1 : 0;
    regfree(&re);
    return ok;
}

int64_t sal_regex_valid(const char *pat) {
    regex_t re;
    if (regcomp(&re, pat ? pat : g_sal_empty, REG_EXTENDED | REG_NOSUB) != 0) {
        return 0;
    }
    regfree(&re);
    return 1;
}
#elif defined(SAL_SOSO)
/* soso has no regcomp: a regex pattern is E_TARGET there before anything asks. */
int64_t sal_regex_valid(const char *pat) {
    (void)pat;
    return 0;
}

int64_t sal_regex_match(const char *s, const char *pat) {
    (void)s;
    (void)pat;
    return 0;
}
#endif

int64_t sal_str_eq(const char *a, const char *b) {
    if (!a) {
        a = g_sal_empty;
    }
    if (!b) {
        b = g_sal_empty;
    }
    int64_t na = sal_str_len_raw(a);
    int64_t nb = sal_str_len_raw(b);
    if (na != nb) {
        return 0;
    }
    return memcmp(a, b, (size_t)na) == 0 ? 1 : 0;
}

int64_t sal_str_contains(const char *hay, const char *needle) {
    if (!hay) {
        hay = g_sal_empty;
    }
    if (!needle || needle[0] == '\0') {
        return 1;
    }
    int64_t hn = sal_str_len_raw(hay);
    int64_t nn = sal_str_len_raw(needle);
    if (nn > hn) {
        return 0;
    }
    for (int64_t i = 0; i <= hn - nn; i++) {
        if (memcmp(hay + i, needle, (size_t)nn) == 0) {
            return 1;
        }
    }
    return 0;
}

int64_t sal_str_index_from(const char *hay, const char *needle, int64_t start) {
    if (!hay) {
        hay = g_sal_empty;
    }
    if (!needle) {
        needle = g_sal_empty;
    }
    int64_t hn = sal_str_len_raw(hay);
    int64_t nn = sal_str_len_raw(needle);
    if (nn <= 0) {
        return start;
    }
    if (start < 0) {
        start = 0;
    }
    if (start + nn > hn) {
        return -1;
    }
    for (int64_t i = start; i <= hn - nn; i++) {
        if (memcmp(hay + i, needle, (size_t)nn) == 0) {
            return i;
        }
    }
    return -1;
}

int64_t sal_str_index_of(const char *hay, const char *needle) {
    return sal_str_index_from(hay, needle, 0);
}

int64_t sal_str_len(const char *s) {
    if (!s) {
        return 0;
    }
    return sal_str_len_raw(s);
}

int64_t sal_str_bytes(const char *s) {
    if (!s) {
        s = g_sal_empty;
    }
    int64_t n = sal_str_len_raw(s);
    if (n <= 0) {
        return 0;
    }
    void *p = sal_place_malloc(n, 0);
    if (!p) {
        return 0;
    }
    memcpy(p, s, (size_t)n);
    return (int64_t)(uintptr_t)p;
}

/* a + b: a new String; neither operand changes (SPEC «String» is immutable). */
char *sal_str_concat(const char *a, const char *b) {
    const char *parts[2] = {a, b};
    return sal_str_concat_n(2, parts);
}

/* a0 + a1 + … in one exact reservation (the lowering of a `+` chain of three or more
 * leaves). The result is built privately and only then returned; no part changes. */
char *sal_str_concat_n(int64_t n, const char *const *parts) {
    size_t total = 0;
    for (int64_t i = 0; i < n; i++) {
        total = sal_str_len_add(total, (size_t)sal_str_len_raw(parts[i]));
    }
    if (total == 0) {
        return (char *)g_sal_empty;
    }
    char *out = sal_str_alloc_size(total, total + 1);
    size_t w = 0;
    for (int64_t i = 0; i < n; i++) {
        size_t k = (size_t)sal_str_len_raw(parts[i]);
        sal_copy_bytes(out + w, parts[i], k);
        w += k;
    }
    out[w] = 0;
    *(int64_t *)((unsigned char *)out - 8) = (int64_t)w;
    return out;
}

/* Unsigned distance also handles parts at lower addresses, without ordering
 * pointers to unrelated allocations. */
static inline int sal_str_inside(const char *acc, size_t cap, const char *part) {
    return (uintptr_t)part - (uintptr_t)sal_str_base(acc) < SAL_STR_HDR + cap;
}

/* `x = x + b` (SPEC «Expresiones», acumulador): consumes `a`, which the compiler has
 * moved, so no one else can see it. Not reachable from sal source. */
char *sal_str_append(char *a, const char *b) {
    /* The loop case: `a` is heap, `b` fits in its free room and lies outside its block. */
    if (a && b) {
        int64_t cap = sal_str_cap(a);
        size_t na = (size_t)sal_str_len_raw(a);
        size_t nb = (size_t)sal_str_len_raw(b);
        /* Valid lengths sum without wrapping size_t. A literal has cap zero. */
        if (cap > 0 && na + nb < (size_t)cap && !sal_str_inside(a, cap, b)) {
            *(int64_t *)((unsigned char *)a - 8) = (int64_t)(na + nb);
            sal_copy_bytes(a + na, b, nb);
            a[na + nb] = 0;
            return a;
        }
    }
    const char *parts[1] = {b};
    return sal_str_append_n(a, 1, parts);
}

/* `x = x + b + c + …`: consumes `acc` and returns acc + parts. The block of `acc` is reused
 * only when it is heap (`cap > 0`, never a literal), the result fits, and no part lies inside
 * it (`x = x + a + x` reads the old `x`). Otherwise it reserves once (doubling, at least 16),
 * copies, and only then frees `acc`. */
char *sal_str_append_n(char *acc, int64_t n, const char *const *parts) {
    return sal_str_append_repeat(acc, n, parts, 1);
}

char *sal_str_append_repeat(char *acc, int64_t n, const char *const *parts, uint64_t count) {
    if (!count) {
        return acc;
    }
    if (!acc) {
        acc = (char *)g_sal_empty;
    }
    size_t na = (size_t)sal_str_len_raw(acc);
    size_t total = na;
    for (int64_t i = 0; i < n; i++) {
        total = sal_str_len_add(total, (size_t)sal_str_len_raw(parts[i]));
    }
    size_t width = total - na;
    if (count > 1 && width && count > (SAL_STR_MAX_LEN - na) / width) {
        sal_panic("string length overflow");
    }
    size_t need = na + width * count + 1;
    int64_t cap_i = sal_str_cap(acc);
    size_t cap = cap_i > 0 ? (size_t)cap_i : 0;
    int overlap = 0;
    if (cap_i > 0) {
        for (int64_t i = 0; i < n; i++) {
            const char *p = parts[i];
            if (p && sal_str_inside(acc, cap, p)) {
                overlap = 1;
            }
        }
    }
    char *out;
    if (cap_i > 0 && cap >= need && !overlap) {
        out = acc;
    } else {
        if (cap < 16) {
            cap = 16;
        }
        while (cap < need) {
            cap = cap > (SAL_STR_MAX_LEN + 1) / 2 ? need : cap * 2;
        }
#if !defined(SAL_INSTRUMENT) && !defined(SAL_SOSO)
        if (cap_i > 0 && !overlap && !g_state.arena && !sal_ptr_in_any(sal_str_base(acc))) {
            /* A heap accumulator that no part points into grows with realloc: a large block
             * moves its pages instead of copying them, and the old block is never live twice. */
            char *base = (char *)realloc(sal_str_base(acc), (size_t)SAL_STR_HDR + cap);
            if (!base) {
                sal_panic("oom");
            }
            *(int64_t *)base = (int64_t)cap;
            acc = base + SAL_STR_HDR;
            cap_i = (int64_t)cap;
            out = acc;
        } else
#endif
        {
            out = sal_str_alloc_size(na, cap);
            if (na > 0) {
                memcpy(out, acc, na);
            }
        }
    }
    size_t w = na;
    for (int64_t i = 0; i < n; i++) {
        size_t k = (size_t)sal_str_len_raw(parts[i]);
        sal_copy_bytes(out + w, parts[i], k);
        w += k;
    }
    /* Double whole repetitions until the source block is large enough for
     * bulk copies, then reuse that cache-sized block even for large outputs. */
    size_t block = width;
    while (w < need - 1) {
        size_t remaining = need - 1 - w;
        size_t chunk = block < remaining ? block : remaining;
        memcpy(out + w, out + na, chunk);
        w += chunk;
        if (block < 8192) {
            block *= 2;
        }
    }
    out[w] = 0;
    *(int64_t *)((unsigned char *)out - 8) = (int64_t)w;
    if (out != acc) {
        sal_free(acc);
    }
    return out;
}

char *sal_select_str(int64_t cond, char *a, char *b) {
    if (cond) {
        sal_free(b);
        return a ? a : (char *)g_sal_empty;
    }
    sal_free(a);
    return b ? b : (char *)g_sal_empty;
}

int64_t sal_copy_file(const char *src, const char *dst) {
    if (!src || !dst) {
        return 1;
    }
    /* Prefer sendfile-free portable copy; also works for copying the running binary. */
    FILE *in = sal_file_open(src, "rb");
    if (!in) {
        return 1;
    }
    FILE *out = sal_file_open(dst, "wb");
    if (!out) {
        fclose(in);
        return 1;
    }
    char buf[8192];
    size_t n;
    while ((n = fread(buf, 1, sizeof(buf), in)) > 0) {
        if (fwrite(buf, 1, n, out) != n) {
            fclose(in);
            fclose(out);
            return 1;
        }
    }
    fclose(in);
    fclose(out);
#if defined(__linux__) || defined(__APPLE__)
    chmod_dst_exec(dst);
#endif
    return 0;
}

int64_t sal_copy_self(const char *dst) {
    if (!dst) {
        return 1;
    }
#ifdef __linux__
    if (sal_copy_file("/proc/self/exe", dst) == 0) {
        return 0;
    }
#elif defined(__APPLE__) || defined(_WIN32)
#ifdef _WIN32
    char *exe = sal_win_executable_path();
#else
    char *exe = sal_darwin_executable_path();
#endif
    if (exe) {
        int64_t rc = sal_copy_file(exe, dst);
        free(exe);
        if (rc == 0) {
            return 0;
        }
    }
#endif
    if (g_argv && g_argc > 0 && g_argv[0]) {
        return sal_copy_file(g_argv[0], dst);
    }
    return 1;
}

int64_t sal_not(int64_t x) {
    return x ? 0 : 1;
}

int64_t sal_gated_print_str(int64_t cond, const char *data) {
    if (!cond) {
        return 0;
    }
    return sal_print_str(data);
}

int64_t sal_gated_copy_self(int64_t cond, const char *dst) {
    if (!cond) {
        return 0;
    }
    return sal_copy_self(dst);
}

int64_t sal_str_char(const char *s, int64_t i) {
    if (!s || i < 0) {
        return 0;
    }
    size_t n = (size_t)sal_str_len_raw(s);
    if ((size_t)i >= n) {
        return 0;
    }
    return (unsigned char)s[i];
}

/* Bulk scans for the selfhost lexer. Kinds match the sal predicates:
 * 1 space, 2 ident char, 3 digit, 4 comment (not newline),
 * 5 preprocess text (stop before quote or ?), 6 preprocess string,
 * 7 string end, 8 space/tab/cr.
 * limit <= 0 means no step cap, except kinds 5 and 6 where the sal
 * scanner returns immediately.
 */
int64_t sal_str_skip(const char *s, int64_t i, int64_t kind, int64_t limit) {
    if (!s || i < 0) {
        return 0;
    }
    size_t n = (size_t)sal_str_len_raw(s);
    if ((size_t)i >= n) {
        return i;
    }
    size_t pos = (size_t)i;
    if (kind == 6) {
        if (limit <= 0) {
            return i;
        }
        size_t left = (size_t)limit;
        while (pos < n && left > 0) {
            unsigned char c = (unsigned char)s[pos];
            if (c == '\\') {
                if (pos + 1 < n) {
                    pos += 2;
                    left--;
                    continue;
                }
                return (int64_t)n;
            }
            if (c == '"') {
                return (int64_t)pos;
            }
            pos++;
            left--;
        }
        return (int64_t)pos;
    }
    if (kind == 7) {
        while (pos < n) {
            unsigned char c = (unsigned char)s[pos];
            if (c == '"') {
                return (int64_t)pos;
            }
            if (c == '\\') {
                pos += 2;
                if (pos >= n) {
                    return (int64_t)pos;
                }
                continue;
            }
            pos++;
        }
        return (int64_t)pos;
    }
    if ((kind == 5) && limit <= 0) {
        return i;
    }
    size_t left = limit > 0 ? (size_t)limit : (n - pos);
    while (pos < n && left > 0) {
        unsigned char c = (unsigned char)s[pos];
        int go = 0;
        if (kind == 1) {
            go = c == ' ';
        } else if (kind == 2) {
            go = (c >= 'A' && c <= 'Z') || (c >= 'a' && c <= 'z') || c == '_' ||
                 (c >= '0' && c <= '9');
        } else if (kind == 3) {
            go = c >= '0' && c <= '9';
        } else if (kind == 4) {
            go = c != '\n';
        } else if (kind == 5) {
            go = c != '"' && c != '?';
        } else if (kind == 8) {
            go = c == ' ' || c == '\t' || c == '\r';
        }
        if (!go) {
            break;
        }
        pos++;
        left--;
    }
    return (int64_t)pos;
}

int64_t sal_str_hash(const char *s, int64_t seed) {
    size_t n = (size_t)sal_str_len_raw(s);
    uint64_t h = (uint64_t)seed;
    if (!s) {
        return seed;
    }
    for (size_t i = 0; i < n; i++) {
        h = h * 33u + (unsigned char)s[i];
    }
    return (int64_t)h;
}

char *sal_str_slice(const char *s, int64_t start, int64_t end) {
    if (!s) {
        s = g_sal_empty;
    }
    size_t n = (size_t)sal_str_len_raw(s);
    if (start < 0) {
        start = 0;
    }
    if (end < start) {
        end = start;
    }
    if ((size_t)start > n) {
        start = (int64_t)n;
    }
    if ((size_t)end > n) {
        end = (int64_t)n;
    }
    size_t len = (size_t)(end - start);
    char *out = sal_str_alloc_size(len, len + 1);
    if (!out) {
        return NULL;
    }
    sal_copy_bytes(out, s + start, len);
    out[len] = '\0';
    *(int64_t *)((unsigned char *)out - 8) = (int64_t)len;
    return out;
}

char *sal_int_to_str(int64_t v) {
    /* Write two digits per division, including leading zeroes in inner pairs. */
    static const char pairs[] =
        "00010203040506070809101112131415161718192021222324"
        "25262728293031323334353637383940414243444546474849"
        "50515253545556575859606162636465666768697071727374"
        "75767778798081828384858687888990919293949596979899";
    char buf[20];
    int at = 20;
    uint64_t mag = v < 0 ? 0u - (uint64_t)v : (uint64_t)v;
    while (mag >= 100) {
        at -= 2;
        memcpy(buf + at, pairs + 2 * (mag % 100), 2);
        mag /= 100;
    }
    if (mag >= 10) {
        at -= 2;
        memcpy(buf + at, pairs + 2 * mag, 2);
    } else {
        buf[--at] = (char)('0' + mag);
    }
    if (v < 0) {
        buf[--at] = '-';
    }
    size_t n = (size_t)(20 - at);
    char *out = sal_str_alloc_size(n, n + 1);
    sal_copy_bytes(out, buf + at, n);
    return out;
}

char *sal_char_to_str(int64_t c) {
    char buf[2];
    buf[0] = (char)(unsigned char)c;
    buf[1] = '\0';
    return sal_str_from_cstr(buf);
}

/* Selfhost hetero vectors store string handles as i64; String is the same pointer. */
char *sal_str_from_int(int64_t x) {
    return (char *)(uintptr_t)x;
}

/* `s.to_str()` on a `Symbol` (subplan 19): the symbol is the address of the bytes of a rodata
   `String` (`cap` 0), so its name is that same pointer; freeing it does nothing. */
char *sal_symbol_name(int64_t sym) {
    return (char *)(uintptr_t)sym;
}

/* `Symbol.from(&s)` (subplan 19). The root module emits the program's symbols, sorted by their
   bytes, as `sal_sym_table` / `sal_sym_count`; a binary without that table (a C test, an object
   linked by hand) sees none. Returns the prelude `Option[Symbol]`: `None` is 0 and `Some(sym)`
   the box [2, sym], whose payload is not owned. */
#ifdef _WIN32
/* COFF weak references use linker alternates. Ordinary generated definitions
 * take precedence over the empty fallback for standalone runtime tests. */
extern const char *const sal_sym_table[];
extern const int64_t sal_sym_count;
const char *const sal_win_empty_sym_table[1] = {NULL};
const int64_t sal_win_empty_sym_count = 0;
#pragma comment(linker, "/alternatename:sal_sym_table=sal_win_empty_sym_table")
#pragma comment(linker, "/alternatename:sal_sym_count=sal_win_empty_sym_count")
#else
extern const char *const sal_sym_table[] __attribute__((weak));
extern const int64_t sal_sym_count __attribute__((weak));
#endif

int64_t sal_symbol_from(const char *s) {
#ifdef _WIN32
    int64_t n = sal_sym_count;
#else
    int64_t n = &sal_sym_count ? sal_sym_count : 0;
#endif
    int64_t len = s ? sal_str_len_raw(s) : 0;
    int64_t lo = 0, hi = n;
    while (lo < hi) {
        int64_t mid = lo + (hi - lo) / 2;
        const char *t = sal_sym_table[mid];
        int64_t tl = sal_str_len_raw(t);
        int c = memcmp(t, s, (size_t)(tl < len ? tl : len));
        if (c == 0) {
            c = tl < len ? -1 : (tl > len ? 1 : 0);
        }
        if (c == 0) {
            int64_t some = sal_enum_new(2, 1);
            sal_enum_set(some, 0, (int64_t)(uintptr_t)t);
            return some;
        }
        if (c < 0) {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    return 0;
}

int64_t sal_str_as_int(const char *s) {
    return (int64_t)(uintptr_t)s;
}

/* Float scalars travel as the bit pattern of an f64 in an int64. */
int64_t sal_float_to_int(int64_t bits) {
    double d;
    memcpy(&d, &bits, sizeof d);
    return (int64_t)d;
}

int64_t sal_int_to_float(int64_t v) {
    double d = (double)v;
    int64_t bits;
    memcpy(&bits, &d, sizeof bits);
    return bits;
}

int64_t sal_str_to_f64_bits(const char *s) {
    double fv = 0.0;
    if (s) {
        fv = strtod(s, NULL);
    }
    int64_t bits = 0;
    memcpy(&bits, &fv, sizeof(bits));
    return bits;
}

char *sal_f64_bits_to_str(int64_t bits) {
    double fv = 0.0;
    memcpy(&fv, &bits, sizeof(fv));
    char buf[64];
    snprintf(buf, sizeof(buf), "%.17g", fv);
    return sal_str_from_cstr(buf);
}

int64_t sal_now_ns(void) {
#ifdef _WIN32
    LARGE_INTEGER ticks, freq;
    if (!QueryPerformanceFrequency(&freq) || freq.QuadPart <= 0 ||
        !QueryPerformanceCounter(&ticks) || ticks.QuadPart < 0) {
        return 0;
    }
    int64_t seconds = ticks.QuadPart / freq.QuadPart;
    int64_t remainder = ticks.QuadPart % freq.QuadPart;
    if (seconds >= INT64_MAX / 1000000000LL) {
        return INT64_MAX;
    }
    return seconds * 1000000000LL +
        (int64_t)((double)remainder * 1000000000.0 / (double)freq.QuadPart);
#else
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts) != 0) {
        return 0;
    }
    return (int64_t)ts.tv_sec * 1000000000LL + (int64_t)ts.tv_nsec;
#endif
}

typedef struct SalVec {
    int64_t *data;
    size_t len;
    size_t cap;
} SalVec;

void *sal_vec_new(void) {
    SalVec *v = (SalVec *)sal_xmalloc(sizeof(SalVec), "vec_new");
    if (!v) {
        return NULL;
    }
    v->data = NULL;
    v->len = 0;
    v->cap = 0;
    return v;
}

/* Makes room for `extra` more elements (flat lists append a whole element at once).
 * Returns 0 on success. */
static int sal_vec_reserve(SalVec *v, size_t extra) {
    if (!v) {
        return 1;
    }
    if (v->len + extra <= v->cap) {
        return 0;
    }
    size_t ncap = v->cap ? v->cap : 8;
    while (ncap < v->len + extra) {
        ncap *= 2;
    }
    size_t bytes = ncap * sizeof(int64_t);
    int64_t *nd;
    void *anchor = v->data ? (void *)v->data : (void *)v;
    if (sal_ptr_in_any(anchor)) {
        nd = (int64_t *)sal_arena_alloc_in(anchor, (int64_t)bytes);
        if (!nd) {
            sal_panic("oom");
        }
        if (v->data && v->len) {
            memcpy(nd, v->data, v->len * sizeof(int64_t));
        }
    } else {
        /* Grow in place when the allocator can: `realloc` extends the block
         * instead of allocating a second one, and never leaves the old
         * buffer behind (it used to leak on every growth). */
        nd = (int64_t *)realloc(v->data, bytes);
        if (!nd) {
            sal_panic("oom");
        }
    }
    v->data = nd;
    v->cap = ncap;
    return 0;
}

int64_t sal_vec_push(void *vp, int64_t x) {
    SalVec *v = (SalVec *)vp;
    if (sal_vec_reserve(v, 1) != 0) {
        return 1;
    }
    v->data[v->len++] = x;
    return 0;
}

int64_t sal_vec_get(void *vp, int64_t i) {
    SalVec *v = (SalVec *)vp;
    if (!v || i < 0 || (size_t)i >= v->len) {
        return 0;
    }
    return v->data[i];
}

int64_t sal_vec_set(void *vp, int64_t i, int64_t x) {
    SalVec *v = (SalVec *)vp;
    if (!v || i < 0 || (size_t)i >= v->len) {
        return 1;
    }
    v->data[i] = x;
    return 0;
}

int64_t sal_vec_len(void *vp) {
    SalVec *v = (SalVec *)vp;
    return v ? (int64_t)v->len : 0;
}

typedef struct {
    uint8_t *data;
    int64_t len;
    int32_t view;
} SalBytes;

static SalBytes *bytes_from_handle(void *vp) {
    return (SalBytes *)vp;
}

void *sal_bytes_new(int64_t len) {
    if (len < 0) {
        sal_panic("bytes_new: negative length");
    }
    SalBytes *b = (SalBytes *)sal_xmalloc(sizeof(SalBytes), "bytes_new");
    if (!b) {
        return NULL;
    }
    size_t n = (size_t)len;
    b->data = n ? (uint8_t *)sal_xmalloc(n, "bytes_new.data") : NULL;
    if (n && !b->data) {
        sal_panic("bytes_new: oom");
    }
    b->len = len;
    b->view = 0;
    return b;
}

/* Frees a block made by bytes_new (not a view). */
void sal_bytes_free(void *vp) {
    SalBytes *b = bytes_from_handle(vp);
    if (!b) {
        return;
    }
    if (!b->view && b->data) {
        sal_xfree(b->data);
    }
    sal_xfree(b);
}

/* SPEC «Enlace con Rust». Every block that crosses to Rust with an owner comes from the system
 * malloc, never from an @arena region: Rust may keep it after the region's pages go. */

/* A new String with the `len` bytes at `p`, for Rust (`SalString::new`). */
char *sal_ffi_str_new(const uint8_t *p, int64_t len) {
    if (len < 0) {
        sal_panic("sal_ffi_str_new: negative length");
    }
    if (len == 0) {
        return (char *)g_sal_empty;
    }
    SalArena *prev = sal_arena_hold(NULL);
    char *out = sal_str_alloc_size((size_t)len, (size_t)len + 1);
    sal_arena_restore(prev);
    if (len > 16) {
        memcpy(out, p, (size_t)len);
    } else {
        for (int64_t i = 0; i < len; i++) {
            out[i] = (char)p[i];
        }
    }
    return out;
}

/* A new zero-filled Bytes of `len` bytes, for Rust (`SalBytes::new`). */
void *sal_ffi_bytes_new(int64_t len) {
    SalArena *prev = sal_arena_hold(NULL);
    void *b = sal_bytes_new(len);
    sal_arena_restore(prev);
    if (len > 0) {
        memset(((SalBytes *)b)->data, 0, (size_t)len);
    }
    return b;
}

/* A String moved to Rust: itself, or a system-heap copy when it lives in an @arena region
 * (the region's copy dies with its pages, as any other free there). */
char *sal_ffi_own_str(char *s) {
    if (!s || !g_state.arena || !sal_ptr_in_any(sal_str_base(s))) {
        return s;
    }
    return sal_ffi_str_new((const uint8_t *)s, sal_str_len_raw(s));
}

/* A Bytes moved to Rust: itself, or a system-heap copy (not a view) when its header or its
 * data lives in an @arena region. */
void *sal_ffi_own_bytes(void *vp) {
    SalBytes *b = bytes_from_handle(vp);
    if (!b || !g_state.arena || (!sal_ptr_in_any(b) && !(b->data && sal_ptr_in_any(b->data)))) {
        return vp;
    }
    SalBytes *out = (SalBytes *)sal_ffi_bytes_new(b->len);
    if (b->len > 0) {
        memcpy(out->data, b->data, (size_t)b->len);
    }
    return out;
}

int64_t sal_bytes_len(void *vp) {
    SalBytes *b = bytes_from_handle(vp);
    return b ? b->len : 0;
}

int64_t sal_bytes_ptr(void *vp) {
    SalBytes *b = bytes_from_handle(vp);
    if (!b || !b->data) {
        return 0;
    }
    return (int64_t)(uintptr_t)b->data;
}

/* `b.leak()`: consumes `b` and returns the address of its buffer, which nobody releases
 * any more (SPEC «Frontera de asas»). Only the header is freed; on a view the buffer was
 * never `b`'s anyway. */
int64_t sal_bytes_leak(void *vp) {
    SalBytes *b = bytes_from_handle(vp);
    if (!b) {
        return 0;
    }
    int64_t p = (int64_t)(uintptr_t)b->data;
    sal_xfree(b);
    return p;
}

void sal_bytes_check(int64_t idx, int64_t width, int64_t len) {
    if (idx < 0 || width < 0 || idx > len - width) {
        sal_panic("bytes: out of bounds");
    }
}

static int64_t bytes_check_range(SalBytes *b, int64_t off, int64_t span) {
    if (!b) {
        sal_panic("bytes: out of bounds");
    }
    sal_bytes_check(off, span, b->len);
    return 0;
}

int64_t sal_bytes_fill(void *vp, int64_t off, int64_t len, int64_t byte) {
    SalBytes *b = bytes_from_handle(vp);
    bytes_check_range(b, off, len);
    if (len > 0) {
        memset(b->data + (size_t)off, (int)(byte & 0xff), (size_t)len);
    }
    return 0;
}

int64_t sal_bytes_fill_u32(void *vp, int64_t off, int64_t count, int64_t value) {
    SalBytes *b = bytes_from_handle(vp);
    int64_t span = count * 4;
    bytes_check_range(b, off, span);
    uint32_t v = (uint32_t)value;
    for (int64_t i = 0; i < count; i++) {
        size_t at = (size_t)off + (size_t)i * 4;
        memcpy(b->data + at, &v, 4);
    }
    return 0;
}

int64_t sal_bytes_copy(void *dst_vp, int64_t dst_off, void *src_vp, int64_t src_off, int64_t len) {
    SalBytes *dst = bytes_from_handle(dst_vp);
    SalBytes *src = bytes_from_handle(src_vp);
    bytes_check_range(dst, dst_off, len);
    bytes_check_range(src, src_off, len);
    if (len > 0) {
        memcpy(dst->data + (size_t)dst_off, src->data + (size_t)src_off, (size_t)len);
    }
    return 0;
}

int64_t sal_str_bytes_copy(void *dst_vp, int64_t dst_off, const char *src) {
    SalBytes *dst = bytes_from_handle(dst_vp);
    if (!src) {
        src = g_sal_empty;
    }
    int64_t n = sal_str_len_raw(src);
    bytes_check_range(dst, dst_off, n);
    if (n > 0) {
        memcpy(dst->data + (size_t)dst_off, src, (size_t)n);
    }
    return n;
}

char *sal_bytes_to_str(void *vp) {
    SalBytes *b = bytes_from_handle(vp);
    if (!b) {
        return (char *)g_sal_empty;
    }
    /* A copy: the String never shares the Bytes buffer (SPEC «Bytes»). */
    char *out = sal_str_alloc_size((size_t)b->len, (size_t)b->len + 1);
    if (b->len > 0) {
        memcpy(out, b->data, (size_t)b->len);
    }
    out[b->len] = 0;
    return out;
}

void *sal_bytes_view(void *vp, int64_t off, int64_t len) {
    SalBytes *parent = bytes_from_handle(vp);
    bytes_check_range(parent, off, len);
    SalBytes *v = (SalBytes *)sal_xmalloc(sizeof(SalBytes), "bytes_view");
    if (!v) {
        return NULL;
    }
    v->data = parent->data + (size_t)off;
    v->len = len;
    v->view = 1;
    return v;
}

void *sal_bytes_view_mem(int64_t data, int64_t len) {
    if (len < 0) {
        sal_panic("bytes_view_mem: negative length");
    }
    SalBytes *v = (SalBytes *)sal_xmalloc(sizeof(SalBytes), "bytes_view_mem");
    if (!v) {
        return NULL;
    }
    v->data = (uint8_t *)(uintptr_t)data;
    v->len = len;
    v->view = 1;
    return v;
}

#ifdef SAL_SOSO
/* Puerta genérica de `syscall(...)` en Sal. Vive en runtime.o (siempre enlazado). */
int64_t sal_os_syscall(int64_t nr, int64_t a0, int64_t a1, int64_t a2, int64_t a3,
                       int64_t a4, int64_t a5) {
    int64_t ret;
    register int64_t r10 __asm__("r10") = a3;
    register int64_t r8 __asm__("r8") = a4;
    register int64_t r9 __asm__("r9") = a5;
    __asm__ volatile("syscall"
                     : "=a"(ret), "+D"(a0), "+S"(a1), "+d"(a2), "+r"(r10), "+r"(r8), "+r"(r9)
                     : "a"(nr)
                     : "rcx", "r11", "memory");
    (void)a0;
    (void)a1;
    (void)a2;
    (void)r10;
    (void)r8;
    (void)r9;
    return ret;
}
#endif

/* Open-addressed string map. Keys are borrowed; the compiler's arena keeps them. */
typedef struct {
    const char *key;
    int64_t val;
} SalMapSlot;

typedef struct {
    SalMapSlot *slots;
    size_t nslots;
    size_t fill;
} SalMap;

static size_t sal_map_hash(const char *s) {
    size_t h = 5381;
    if (!s) {
        return h;
    }
    for (const unsigned char *p = (const unsigned char *)s; *p; p++) {
        h = h * 33u + *p;
    }
    return h;
}

static void sal_map_rehash(SalMap *m, size_t nslots) {
    size_t bytes = nslots * sizeof(SalMapSlot);
    SalMapSlot *ns = (SalMapSlot *)sal_arena_alloc_in_site(m, (int64_t)bytes, "map_slots");
    if (!ns) {
        return;
    }
    memset(ns, 0, nslots * sizeof(SalMapSlot));
    size_t mask = nslots - 1;
    if (m->slots) {
        for (size_t i = 0; i < m->nslots; i++) {
            if (!m->slots[i].key) {
                continue;
            }
            size_t j = sal_map_hash(m->slots[i].key) & mask;
            while (ns[j].key) {
                j = (j + 1) & mask;
            }
            ns[j] = m->slots[i];
        }
        sal_xfree(m->slots);
    }
    m->slots = ns;
    m->nslots = nslots;
}

void *sal_map_new(void) {
    SalMap *m = (SalMap *)sal_xmalloc(sizeof(SalMap), "map");
    if (!m) {
        return NULL;
    }
    m->slots = NULL;
    m->nslots = 0;
    m->fill = 0;
    sal_map_rehash(m, 16);
    return m;
}

/* Compiler metadata maps borrow keys and store untyped words. Release only
 * their own allocation; the callers retain ownership of keys and payloads. */
void sal_map_free(void *mp) {
    SalMap *m = (SalMap *)mp;
    if (!m) {
        return;
    }
    sal_xfree(m->slots);
    sal_xfree(m);
}

/* Drop-env maps have explicit payload layouts. mode 0 owns String keys only;
 * mode 1 owns String keys and Int-vector values; mode 2 owns String keys and
 * the String-valued variant descriptors identified by their key prefixes. */
static int sal_map_key_prefix(const char *key, const char *prefix) {
    return key && strncmp(key, prefix, strlen(prefix)) == 0;
}

void sal_map_free_owned(void *mp, int64_t mode) {
    SalMap *m = (SalMap *)mp;
    if (!m) {
        return;
    }
    for (size_t i = 0; i < m->nslots; i++) {
        const char *key = m->slots[i].key;
        if (!key) {
            continue;
        }
        int64_t value = m->slots[i].val;
        if (mode == 1) {
            sal_vec_free((void *)(uintptr_t)value);
        } else if (mode == 2 &&
            (sal_map_key_prefix(key, "rets:") ||
             sal_map_key_prefix(key, "rty:") ||
             sal_map_key_prefix(key, "vfd:") ||
             sal_map_key_prefix(key, "vst:") ||
             sal_map_key_prefix(key, "dropkind:") ||
             sal_map_key_prefix(key, "desc:") ||
             sal_map_key_prefix(key, "sdesc:") ||
             sal_map_key_prefix(key, "fst:") ||
             sal_map_key_prefix(key, "fd:") ||
             sal_map_key_prefix(key, "fs:"))) {
            sal_free((void *)(uintptr_t)value);
        }
        sal_free((void *)key);
    }
    sal_map_free(mp);
}

int64_t sal_map_get(void *mp, const char *key) {
    SalMap *m = (SalMap *)mp;
    if (!m || !m->nslots || !key) {
        return 0;
    }
    size_t mask = m->nslots - 1;
    size_t i = sal_map_hash(key) & mask;
    for (size_t n = 0; n < m->nslots; n++) {
        const char *k = m->slots[i].key;
        if (!k) {
            return 0;
        }
        if (strcmp(k, key) == 0) {
            return m->slots[i].val;
        }
        i = (i + 1) & mask;
    }
    return 0;
}

int64_t sal_map_put(void *mp, const char *key, int64_t val) {
    SalMap *m = (SalMap *)mp;
    if (!m) {
        return 1;
    }
    if (!key) {
        key = "";
    }
    if (m->nslots == 0 || m->fill * 10 >= m->nslots * 7) {
        size_t nslots = m->nslots ? m->nslots * 2 : 16;
        sal_map_rehash(m, nslots);
    }
    if (!m->nslots) {
        return 1;
    }
    size_t mask = m->nslots - 1;
    size_t i = sal_map_hash(key) & mask;
    for (;;) {
        if (!m->slots[i].key) {
            m->slots[i].key = key;
            m->slots[i].val = val;
            m->fill++;
            return 0;
        }
        if (strcmp(m->slots[i].key, key) == 0) {
            m->slots[i].val = val;
            return 0;
        }
        i = (i + 1) & mask;
    }
}

/* IR text. Layout matches selfhost/main.sal ir_* / region_new / fo_new. */
typedef struct {
    char *p;
    size_t n;
    size_t cap;
} IrBuf;

static inline __attribute__((always_inline)) void ir_reserve(IrBuf *b, size_t extra) {
    size_t need = b->n + extra + 1;
    if (need <= b->cap) {
        return;
    }
    size_t cap = b->cap ? b->cap : 4096;
    while (cap < need) {
        cap *= 2;
    }
    char *np = (char *)sal_xmalloc(cap, "ir");
    if (!np) {
        return;
    }
    if (b->p && b->n) {
        memcpy(np, b->p, b->n);
    }
    sal_xfree(b->p);
    b->p = np;
    b->cap = cap;
}

static inline __attribute__((always_inline)) void ir_put(IrBuf *b, const char *s, size_t n) {
    ir_reserve(b, n);
    if (!b->p || b->n + n + 1 > b->cap) {
        return;
    }
    memcpy(b->p + b->n, s, n);
    b->n += n;
    b->p[b->n] = 0;
}

static inline __attribute__((always_inline)) void ir_puts(IrBuf *b, const char *s) {
    if (!s) {
        s = "";
    }
    ir_put(b, s, strlen(s));
}

static inline __attribute__((always_inline)) void ir_putc(IrBuf *b, char c) {
    ir_put(b, &c, 1);
}

static void ir_i64(IrBuf *b, int64_t v) {
    char tmp[32];
    snprintf(tmp, sizeof(tmp), "%lld", (long long)v);
    ir_puts(b, tmp);
}

static const char *ir_cstr(int64_t v) {
    if (!v) {
        return "";
    }
    return (const char *)(uintptr_t)v;
}

static SalVec *ir_vec(int64_t v) {
    return (SalVec *)(uintptr_t)v;
}

static int64_t ir_at(SalVec *v, size_t i) {
    if (!v || i >= v->len) {
        return 0;
    }
    return v->data[i];
}

static void ir_quote(IrBuf *b, const char *s) {
    ir_putc(b, '"');
    ir_puts(b, s);
    ir_putc(b, '"');
}

static void ir_quote_esc(IrBuf *b, const char *s) {
    ir_putc(b, '"');
    if (!s) {
        s = "";
    }
    for (const unsigned char *p = (const unsigned char *)s; *p; p++) {
        if (*p == '"') {
            ir_puts(b, "\\\"");
        } else if (*p == '\\') {
            ir_puts(b, "\\\\");
        } else {
            ir_putc(b, (char)*p);
        }
    }
    ir_putc(b, '"');
}

static void ir_emit_inst(IrBuf *b, SalVec *inst, int nest);

static void ir_head(IrBuf *b, int nest, const char *lit) {
    if (!nest) {
        ir_puts(b, "  ");
    }
    ir_puts(b, lit);
}

static void ir_tail(IrBuf *b, int nest, const char *end) {
    ir_puts(b, end);
    if (!nest) {
        ir_putc(b, '\n');
    }
}

static void ir_if_body(IrBuf *b, SalVec *body) {
    if (!body) {
        return;
    }
    for (size_t i = 0; i < body->len; i++) {
        if (i > 0) {
            ir_puts(b, ", ");
        }
        ir_emit_inst(b, ir_vec(body->data[i]), 1);
    }
}

static void ir_emit_inst(IrBuf *b, SalVec *inst, int nest) {
    if (!inst || inst->len == 0) {
        return;
    }
    int64_t k = inst->data[0];
    if (k == 0) {
        ir_head(b, nest, "ConstInt { dest: ");
        ir_quote(b, ir_cstr(ir_at(inst, 1)));
        ir_puts(b, ", value: ");
        ir_i64(b, ir_at(inst, 2));
        ir_tail(b, nest, " }");
    } else if (k == 1) {
        ir_head(b, nest, "ConstString { dest: ");
        ir_quote(b, ir_cstr(ir_at(inst, 1)));
        ir_puts(b, ", value: ");
        ir_quote(b, ir_cstr(ir_at(inst, 2)));
        ir_tail(b, nest, " }");
    } else if (k == 2) {
        ir_head(b, nest, "Binary { dest: ");
        ir_quote(b, ir_cstr(ir_at(inst, 1)));
        ir_puts(b, ", op: ");
        ir_quote(b, ir_cstr(ir_at(inst, 2)));
        ir_puts(b, ", left: ");
        ir_quote(b, ir_cstr(ir_at(inst, 3)));
        ir_puts(b, ", right: ");
        ir_quote(b, ir_cstr(ir_at(inst, 4)));
        ir_tail(b, nest, " }");
    } else if (k == 3) {
        ir_head(b, nest, "Call { dest: ");
        if (ir_at(inst, 4) == 1) {
            ir_puts(b, "Some(");
            ir_quote(b, ir_cstr(ir_at(inst, 1)));
            ir_putc(b, ')');
        } else {
            ir_puts(b, "None");
        }
        ir_puts(b, ", func: ");
        ir_quote(b, ir_cstr(ir_at(inst, 2)));
        ir_puts(b, ", args: [");
        SalVec *args = ir_vec(ir_at(inst, 3));
        if (args) {
            for (size_t i = 0; i < args->len; i++) {
                if (i > 0) {
                    ir_puts(b, ", ");
                }
                ir_quote_esc(b, ir_cstr(args->data[i]));
            }
        }
        ir_tail(b, nest, "] }");
    } else if (k == 4) {
        ir_head(b, nest, "PlaceCopy { dest: ");
        ir_quote(b, ir_cstr(ir_at(inst, 1)));
        ir_puts(b, ", from: ");
        ir_quote(b, ir_cstr(ir_at(inst, 2)));
        ir_puts(b, ", to_place: ");
        ir_quote(b, ir_cstr(ir_at(inst, 3)));
        ir_tail(b, nest, " }");
    } else if (k == 5) {
        ir_head(b, nest, "Return { value: ");
        ir_quote(b, ir_cstr(ir_at(inst, 1)));
        ir_tail(b, nest, " }");
    } else if (k == 6) {
        ir_head(b, nest, "Drop { name: ");
        ir_quote(b, ir_cstr(ir_at(inst, 1)));
        ir_tail(b, nest, " }");
    } else if (k == 7) {
        ir_head(b, nest, "If { cond: ");
        ir_quote(b, ir_cstr(ir_at(inst, 2)));
        ir_puts(b, ", then_body: [");
        ir_if_body(b, ir_vec(ir_at(inst, 3)));
        ir_puts(b, "], else_body: [");
        ir_if_body(b, ir_vec(ir_at(inst, 4)));
        ir_puts(b, "], then_val: ");
        ir_quote(b, ir_cstr(ir_at(inst, 5)));
        ir_puts(b, ", else_val: ");
        ir_quote(b, ir_cstr(ir_at(inst, 6)));
        ir_puts(b, ", dest: ");
        ir_quote(b, ir_cstr(ir_at(inst, 1)));
        ir_tail(b, nest, " }");
    }
}

static void ir_emit_op(IrBuf *b, SalVec *op) {
    if (!op || op->len == 0) {
        return;
    }
    int64_t k = op->data[0];
    if (k == 0) {
        ir_puts(b, "    Matmul { lhs: ");
        ir_quote(b, ir_cstr(ir_at(op, 1)));
        ir_puts(b, ", rhs: ");
        ir_quote(b, ir_cstr(ir_at(op, 2)));
        ir_puts(b, ", dest: ");
        ir_quote(b, ir_cstr(ir_at(op, 3)));
        ir_puts(b, " }\n");
    } else if (k == 1) {
        ir_puts(b, "    MapEpilogue { op: ");
        ir_quote(b, ir_cstr(ir_at(op, 1)));
        ir_puts(b, ", input: ");
        ir_quote(b, ir_cstr(ir_at(op, 2)));
        ir_puts(b, ", dest: ");
        ir_quote(b, ir_cstr(ir_at(op, 3)));
        ir_puts(b, " }  # fused epilogue, no intermediate buffer\n");
    } else if (k == 2) {
        ir_puts(b, "    Softmax { input: ");
        ir_quote(b, ir_cstr(ir_at(op, 1)));
        ir_puts(b, ", dest: ");
        ir_quote(b, ir_cstr(ir_at(op, 3)));
        ir_puts(b, " }\n");
    } else if (k == 3) {
        ir_puts(b, "    ColumnBin { op: ");
        ir_quote(b, ir_cstr(ir_at(op, 1)));
        ir_puts(b, ", left: ");
        ir_quote(b, ir_cstr(ir_at(op, 2)));
        ir_puts(b, ", right: ");
        ir_quote(b, ir_cstr(ir_at(op, 3)));
        ir_puts(b, ", dest: ");
        ir_quote(b, ir_cstr(ir_at(op, 4)));
        ir_puts(b, ", scalar: ");
        if (op->len > 5 && ir_at(op, 5) != 0) {
            ir_puts(b, "Some(");
            ir_quote(b, ir_cstr(ir_at(op, 5)));
            ir_puts(b, ")");
        } else if (op->len >= 4) {
            const char *opn = ir_cstr(ir_at(op, 1));
            const char *rhs = ir_cstr(ir_at(op, 3));
            if (opn && rhs && strcmp(opn, "mul") == 0 && strcmp(rhs, "tmp") == 0) {
                ir_puts(b, "Some(\"tmp\")");
            } else {
                ir_puts(b, "None");
            }
        } else {
            ir_puts(b, "None");
        }
        ir_puts(b, " }\n");
    }
}

static void ir_emit_region(IrBuf *b, SalVec *r) {
    if (!r) {
        return;
    }
    ir_puts(b, "  region on ");
    ir_puts(b, ir_cstr(ir_at(r, 0)));
    ir_puts(b, " fused=");
    ir_puts(b, ir_at(r, 2) == 1 ? "true" : "false");
    ir_puts(b, " peak_bytes=");
    if (ir_at(r, 3) == 1) {
        ir_puts(b, "{\"");
        ir_puts(b, ir_cstr(ir_at(r, 0)));
        ir_puts(b, "\": ");
        ir_i64(b, ir_at(r, 5));
        ir_puts(b, "}");
    } else {
        ir_puts(b, "{}");
    }
    if (ir_at(r, 4) == 1) {
        ir_puts(b, " peak_symbolic={\"");
        ir_puts(b, ir_cstr(ir_at(r, 0)));
        ir_puts(b, "\": \"");
        ir_puts(b, ir_cstr(ir_at(r, 6)));
        ir_puts(b, "\"}");
    }
    ir_putc(b, '\n');
    SalVec *ops = ir_vec(ir_at(r, 1));
    if (ops) {
        for (size_t i = 0; i < ops->len; i++) {
            ir_emit_op(b, ir_vec(ops->data[i]));
        }
    }
}

static void ir_emit_fn(IrBuf *b, SalVec *fn) {
    if (!fn) {
        return;
    }
    ir_puts(b, "fn ");
    ir_puts(b, ir_cstr(ir_at(fn, 0)));
    ir_puts(b, ":\n");
    SalVec *dps = ir_vec(ir_at(fn, 1));
    if (dps && dps->len > 0) {
        ir_puts(b, "  dim_params=[");
        for (size_t i = 0; i < dps->len; i++) {
            if (i > 0) {
                ir_puts(b, ", ");
            }
            ir_quote(b, ir_cstr(dps->data[i]));
        }
        ir_puts(b, "]\n");
    }
    SalVec *insts = ir_vec(ir_at(fn, 2));
    if (insts) {
        for (size_t i = 0; i < insts->len; i++) {
            ir_emit_inst(b, ir_vec(insts->data[i]), 0);
        }
    }
    SalVec *regions = ir_vec(ir_at(fn, 3));
    if (regions) {
        for (size_t i = 0; i < regions->len; i++) {
            ir_emit_region(b, ir_vec(regions->data[i]));
        }
    }
}

static void *lex_tok3(int64_t kind, int64_t text, int64_t ival) {
    SalVec *v = (SalVec *)sal_xmalloc(sizeof(SalVec), "vec_new");
    int64_t *d = (int64_t *)sal_xmalloc(3 * sizeof(int64_t), "vec_new");
    if (!v || !d) {
        return v;
    }
    d[0] = kind;
    d[1] = text;
    d[2] = ival;
    v->data = d;
    v->len = 3;
    v->cap = 3;
    return v;
}

static void lex_slab_ensure(void) {
    if (g_state.lex_vecs && g_state.lex_nt < g_state.lex_cap) {
        return;
    }
    size_t ncap = 65536;
    SalVec *vecs = (SalVec *)sal_xmalloc(ncap * sizeof(SalVec), "vec_new");
    int64_t *ints = (int64_t *)sal_xmalloc(ncap * 3 * sizeof(int64_t), "vec_new");
    if (!vecs || !ints) {
        g_state.lex_vecs = NULL;
        g_state.lex_cap = 0;
        g_state.lex_nt = 0;
        return;
    }
    g_state.lex_vecs = vecs;
    g_state.lex_ints = ints;
    g_state.lex_cap = ncap;
    g_state.lex_nt = 0;
}

static void lex_push(SalVec *out, int64_t kind, int64_t text, int64_t ival) {
    lex_slab_ensure();
    if (!g_state.lex_vecs || g_state.lex_nt >= g_state.lex_cap) {
        sal_vec_push(out, (int64_t)(uintptr_t)lex_tok3(kind, text, ival));
        return;
    }
    size_t i = g_state.lex_nt++;
    int64_t *d = g_state.lex_ints + i * 3;
    d[0] = kind;
    d[1] = text;
    d[2] = ival;
    g_state.lex_vecs[i].data = d;
    g_state.lex_vecs[i].len = 3;
    g_state.lex_vecs[i].cap = 3;
    if (out && out->len < out->cap) {
        out->data[out->len++] = (int64_t)(uintptr_t)&g_state.lex_vecs[i];
        return;
    }
    sal_vec_push(out, (int64_t)(uintptr_t)&g_state.lex_vecs[i]);
}

static int64_t lex_kw(const char *s) {
    if (strcmp(s, "fn") == 0) return 8;
    if (strcmp(s, "on") == 0) return 9;
    if (strcmp(s, "to") == 0) return 10;
    if (strcmp(s, "if") == 0) return 30;
    if (strcmp(s, "else") == 0) return 31;
    if (strcmp(s, "while") == 0) return 32;
    if (strcmp(s, "import") == 0) return 33;
    /* 34 is TK_DOT in selfhost. elsif stays a distinct kind. */
    if (strcmp(s, "elsif") == 0) return 35;
    return 4;
}

static int64_t lex_digits(const char *s, int64_t i, int64_t end) {
    int64_t acc = 0;
    for (; i < end; i++) {
        acc = acc * 10 + ((unsigned char)s[i] - 48);
    }
    return acc;
}

static int64_t lex_scan_number(const char *s, int64_t i, int64_t n) {
    while (i < n && s[i] >= '0' && s[i] <= '9') {
        i++;
    }
    if (i < n && s[i] == '.') {
        i++;
        while (i < n && s[i] >= '0' && s[i] <= '9') {
            i++;
        }
    }
    return i;
}

static int lex_number_has_dot(const char *s, int64_t i, int64_t end) {
    for (; i < end; i++) {
        if (s[i] == '.') {
            return 1;
        }
    }
    return 0;
}

static void lex_push_number(SalVec *out, const char *src, int64_t i, int64_t end, int negate) {
    if (lex_number_has_dot(src, i, end)) {
        char tmp[64];
        size_t len = (size_t)(end - i);
        if (len >= sizeof(tmp)) {
            len = sizeof(tmp) - 1;
        }
        memcpy(tmp, src + i, len);
        tmp[len] = '\0';
        if (negate) {
            char nbuf[68];
            nbuf[0] = '-';
            memcpy(nbuf + 1, tmp, len + 1);
            int64_t text = (int64_t)(uintptr_t)sal_str_from_cstr(nbuf);
            lex_push(out, 6, text, sal_str_to_f64_bits(nbuf));
        } else {
            int64_t text = (int64_t)(uintptr_t)sal_str_from_cstr(tmp);
            lex_push(out, 6, text, sal_str_to_f64_bits(tmp));
        }
    } else {
        int64_t v = lex_digits(src, i, end);
        lex_push(out, 5, 0, negate ? -v : v);
    }
}

static char *lex_unescape(const char *s, size_t n) {
    char *raw = (char *)sal_xmalloc(n + 1, "lex");
    if (!raw) {
        sal_panic("oom");
    }
    size_t w = 0;
    for (size_t i = 0; i < n;) {
        unsigned char c = (unsigned char)s[i];
        if (c == '\\' && i + 1 < n) {
            unsigned char e = (unsigned char)s[i + 1];
            if (e == 'n') raw[w++] = '\n';
            else if (e == 't') raw[w++] = '\t';
            else if (e == 'r') raw[w++] = '\r';
            else raw[w++] = (char)e;
            i += 2;
        } else {
            raw[w++] = (char)c;
            i++;
        }
    }
    raw[w] = 0;
    char *out = (char *)sal_xmalloc(w + 1, "lex");
    if (!out) {
        sal_panic("oom");
    }
    size_t o = 0;
    for (size_t i = 0; i < w;) {
        if (raw[i] == '{' && i + 1 < w && raw[i + 1] == '{') {
            out[o++] = '{';
            i += 2;
        } else if (raw[i] == '}' && i + 1 < w && raw[i + 1] == '}') {
            out[o++] = '}';
            i += 2;
        } else {
            out[o++] = raw[i++];
        }
    }
    out[o] = 0;
    sal_xfree(raw);
    char *p = sal_str_alloc_size(o, w + 1);
    if (!p) {
        return NULL;
    }
    memcpy(p, out, o + 1);
    *(int64_t *)((unsigned char *)p - 8) = (int64_t)o;
    sal_xfree(out);
    return p;
}

/* Scans that already know the length. sal_str_skip looks the length up again. */
static inline int64_t lex_scan(const char *s, int64_t i, int64_t n, int kind) {
    while (i < n) {
        unsigned char c = (unsigned char)s[i];
        int go = 0;
        if (kind == 1) {
            go = c == ' ';
        } else if (kind == 2) {
            go = (c >= 'A' && c <= 'Z') || (c >= 'a' && c <= 'z') || c == '_' ||
                 (c >= '0' && c <= '9');
        } else if (kind == 3) {
            go = c >= '0' && c <= '9';
        } else if (kind == 4) {
            go = c != '\n';
        } else if (kind == 8) {
            go = c == ' ' || c == '\t' || c == '\r';
        }
        if (!go) {
            break;
        }
        i++;
    }
    return i;
}

static inline int64_t lex_scan_str(const char *s, int64_t i, int64_t n) {
    while (i < n) {
        unsigned char c = (unsigned char)s[i];
        if (c == '"') {
            return i;
        }
        if (c == '\\') {
            i += 2;
            if (i >= n) {
                return i;
            }
            continue;
        }
        i++;
    }
    return i;
}

static char *lex_span(const char *s, int64_t start, int64_t end) {
    size_t len = (size_t)(end - start);
    char *out = sal_str_alloc_size(len, len + 1);
    if (!out) {
        return NULL;
    }
    memcpy(out, s + start, len);
    out[len] = '\0';
    *(int64_t *)((unsigned char *)out - 8) = (int64_t)len;
    return out;
}

/* Same tokens as selfhost lex_go / lex_tok. Indent stack starts at 0. */
void *sal_lex_src(const char *src) {
    if (!src) {
        src = g_sal_empty;
    }
    int64_t n = sal_str_len_raw(src);
    g_state.lex_vecs = NULL;
    g_state.lex_ints = NULL;
    g_state.lex_nt = 0;
    g_state.lex_cap = 0;
    SalVec *out = (SalVec *)sal_vec_new();
    if (out) {
        int64_t *slot = (int64_t *)sal_xmalloc(65536 * sizeof(int64_t), "vec_new");
        if (slot) {
            out->data = slot;
            out->cap = 65536;
            out->len = 0;
        }
    }
    int64_t st[1024];
    int sp = 1;
    st[0] = 0;
    int64_t i = 0;
    int at_start = 1;
    int group = 0;
    while (1) {
        if (i >= n) {
            while (sp > 0 && 0 < st[sp - 1]) {
                sp--;
                lex_push(out, 3, 0, 0);
            }
            lex_push(out, 0, 0, 0);
            return out;
        }
        unsigned char c = (unsigned char)src[i];
        if (c == '#') {
            i = lex_scan(src, i + 1, n, 4);
            continue;
        }
        if (at_start) {
            int64_t j = lex_scan(src, i, n, 1);
            int64_t spaces = j - i;
            if (j < n && src[j] == '\t') {
                spaces += 4;
                j++;
            }
            if (j >= n) {
                i = j;
                continue;
            }
            unsigned char cj = (unsigned char)src[j];
            if (cj == '\n') {
                i = j + 1;
                continue;
            }
            if (cj == '#') {
                int64_t j2 = lex_scan(src, j + 1, n, 4);
                if (j2 < n && src[j2] == '\n') {
                    i = j2 + 1;
                } else {
                    i = j2;
                }
                continue;
            }
            int64_t top = st[sp - 1];
            if (spaces > top) {
                if (sp < 1024) {
                    st[sp++] = spaces;
                }
                lex_push(out, 2, 0, 0);
            } else {
                while (sp > 0 && spaces < st[sp - 1]) {
                    sp--;
                    lex_push(out, 3, 0, 0);
                }
            }
            i = j;
            at_start = 0;
            continue;
        }
        if (c == '\n') {
            lex_push(out, 1, 0, 0);
            i++;
            /* Inside `(…)` or `[…]` a newline does not open or close a block. */
            at_start = group > 0 ? 0 : 1;
            continue;
        }
        {
            int64_t j = lex_scan(src, i, n, 8);
            if (j != i) {
                i = j;
                continue;
            }
        }
        if (c == '-' && i + 1 < n && src[i + 1] == '>') {
            lex_push(out, 11, 0, 0);
            i += 2;
            continue;
        }
        if (c == '(') { lex_push(out, 13, 0, 0); group++; i++; continue; }
        if (c == ')') { lex_push(out, 14, 0, 0); if (group > 0) group--; i++; continue; }
        if (c == '[') { lex_push(out, 15, 0, 0); group++; i++; continue; }
        if (c == ']') { lex_push(out, 16, 0, 0); if (group > 0) group--; i++; continue; }
        if (c == ',') { lex_push(out, 17, 0, 0); i++; continue; }
        if (c == ':') { lex_push(out, 18, 0, 0); i++; continue; }
        if (c == '=') {
            if (i + 1 < n && src[i + 1] == '=') { lex_push(out, 24, 0, 0); i += 2; }
            else { lex_push(out, 19, 0, 0); i++; }
            continue;
        }
        if (c == '!') {
            if (i + 1 < n && src[i + 1] == '=') { lex_push(out, 25, 0, 0); i += 2; }
            else { lex_push(out, 12, 0, 0); i++; }
            continue;
        }
        if (c == '<') {
            if (i + 1 < n && src[i + 1] == '=') { lex_push(out, 27, 0, 0); i += 2; }
            else { lex_push(out, 26, 0, 0); i++; }
            continue;
        }
        if (c == '>') {
            if (i + 1 < n && src[i + 1] == '=') { lex_push(out, 29, 0, 0); i += 2; }
            else { lex_push(out, 28, 0, 0); i++; }
            continue;
        }
        if (c == '+') { lex_push(out, 20, 0, 0); i++; continue; }
        if (c == '*') { lex_push(out, 22, 0, 0); i++; continue; }
        if (c == '/') { lex_push(out, 23, 0, 0); i++; continue; }
        if (c == '.') {
            /* 1.0 stays a numeric sequence; import paths use TK_DOT (34). */
            int frac = i > 0 && src[i - 1] >= '0' && src[i - 1] <= '9' && i + 1 < n &&
                       src[i + 1] >= '0' && src[i + 1] <= '9';
            if (!frac) {
                lex_push(out, 34, 0, 0);
            }
            i++;
            continue;
        }
        if (c == '"') {
            int64_t end = lex_scan_str(src, i + 1, n);
            int64_t stop = end > n ? n : end;
            size_t len = stop > i + 1 ? (size_t)(stop - (i + 1)) : 0;
            char *text = lex_unescape(src + i + 1, len);
            lex_push(out, 7, (int64_t)(uintptr_t)text, 0);
            i = end < n ? end + 1 : end;
            continue;
        }
        if (c >= '0' && c <= '9') {
            int64_t end = lex_scan_number(src, i, n);
            lex_push_number(out, src, i, end, 0);
            i = end;
            continue;
        }
        if (c == '-') {
            if (i + 1 < n && src[i + 1] >= '0' && src[i + 1] <= '9') {
                int64_t end = lex_scan_number(src, i + 1, n);
                lex_push_number(out, src, i + 1, end, 1);
                i = end;
            } else {
                lex_push(out, 21, 0, 0);
                i++;
            }
            continue;
        }
        if ((c >= 'A' && c <= 'Z') || (c >= 'a' && c <= 'z') || c == '_') {
            int64_t end = lex_scan(src, i, n, 2);
            /* TK_DSTRING (36): identifier d immediately followed by a quote. */
            if (end == i + 1 && src[i] == 'd' && end < n && src[end] == '"') {
                int64_t send = lex_scan_str(src, end + 1, n);
                int64_t stop = send > n ? n : send;
                size_t len = stop > end + 1 ? (size_t)(stop - (end + 1)) : 0;
                char *text = lex_unescape(src + end + 1, len);
                lex_push(out, 36, (int64_t)(uintptr_t)text, 0);
                i = send < n ? send + 1 : send;
                continue;
            }
            char *text = lex_span(src, i, end);
            lex_push(out, lex_kw(text), (int64_t)(uintptr_t)text, 0);
            i = end;
            continue;
        }
        i++;
    }
}

char *sal_ir_text(void *modp) {
    IrBuf b = {0};
    SalVec *mod = (SalVec *)modp;
    if (mod) {
        for (size_t i = 0; i < mod->len; i++) {
            ir_emit_fn(&b, ir_vec(mod->data[i]));
        }
    }
    if (!b.p) {
        b.p = (char *)sal_xmalloc(1, "ir");
        if (!b.p) {
            return NULL;
        }
        b.p[0] = 0;
        b.n = 0;
        b.cap = 1;
    }
    {
        size_t n = b.n;
        char *p = sal_str_alloc_size(n, b.cap > n + 1 ? b.cap : n + 1);
        if (!p) {
            return NULL;
        }
        if (b.p && n) {
            memcpy(p, b.p, n + 1);
        } else {
            p[0] = '\0';
        }
        *(int64_t *)((unsigned char *)p - 8) = (int64_t)n;
        return p;
    }
}

static void *sal_list_clone(void *vp);
static void *sal_bytes_clone(void *vp);

/* Enum values: a unit variant is its tag (< 4096); a variant with fields is the
 * address of a box [tag|kinds<<8, n, field0, field1, ...]. `kinds` says which
 * fields the box owns (2 bits each: 1 a String, 2 an enum, 3 a List or struct grown
 * from a descriptor, or a value released and copied with the glue slot below).
 * The two arrays after the fields hold optional drop and clone glue functions. */
int64_t sal_enum_new(int64_t tag, int64_t n) {
    int64_t *b = (int64_t *)sal_xmalloc((size_t)(3 * n + 2) * sizeof(int64_t), "enum_new");
    b[0] = tag;
    b[1] = n;
    memset(b + 2, 0, (size_t)(3 * n) * sizeof(int64_t));
    return (int64_t)(intptr_t)b;
}

static void sal_enum_release_field(int64_t *b, int64_t i) {
    int64_t x = b[2 + i];
    int64_t k = i < 28 ? ((uint64_t)b[0] >> (8 + 2 * i)) & 3 : 0;
    if (k == 1 && x != 0) {
        sal_free((void *)(intptr_t)x);
    } else if (k == 2) {
        sal_enum_free(x);
    } else if (k == 3 && x != 0 && b[2 + 2 * b[1] + i] < 0) {
        /* A flat struct box: `-(nfields | strings << 8)`, bit f of `strings` a String field. */
        int64_t enc = -b[2 + 2 * b[1] + i];
        int64_t *blk = (int64_t *)(intptr_t)x;
        for (int64_t f = 0; f < (enc & 255) && f < 48; f++) {
            if ((enc >> (8 + f)) & 1) {
                sal_free((void *)(intptr_t)blk[f]);
            }
        }
        sal_struct_free_box(x);
    } else if (k == 3 && x != 0) {
        int64_t (*drop)(int64_t) = (int64_t (*)(int64_t))(intptr_t)b[2 + b[1] + i];
        if (drop) {
            drop(x);
        } else {
            sal_list_free((void *)(intptr_t)x);
        }
    }
}

int64_t sal_enum_set(int64_t v, int64_t i, int64_t x) {
    int64_t *b = (int64_t *)(intptr_t)v;
    if (b[2 + i] != x) {
        sal_enum_release_field(b, i);
        b[2 + i] = x;
    }
    return x;
}

void sal_enum_set_struct_glue(int64_t v, int64_t i, int64_t (*drop)(int64_t), int64_t (*clone)(int64_t)) {
    int64_t *b = (int64_t *)(intptr_t)v;
    int64_t n = b[1];
    b[2 + n + i] = (int64_t)(intptr_t)drop;
    b[2 + 2 * n + i] = (int64_t)(intptr_t)clone;
}

static int64_t sal_struct_free_box_glue(int64_t raw) {
    sal_struct_free_box(raw);
    return 0;
}

/* A payload struct that frees nothing (scalar fields only) is still a box the enum owns:
 * `sal_struct_free_box` releases it and `sal_enum_copy` copies its `nfields` words. The clone
 * slot holds `-nfields`, which no function address can be (`sal_dict_get` adds the String
 * fields above bit 8: `-(nfields | strings << 8)`). */
int64_t sal_enum_set_struct_flat(int64_t v, int64_t i, int64_t nfields) {
    int64_t *b = (int64_t *)(intptr_t)v;
    int64_t n = b[1];
    b[2 + n + i] = (int64_t)(intptr_t)sal_struct_free_box_glue;
    b[2 + 2 * n + i] = -nfields;
    return 0;
}

/* Releases the box of an enum value; a unit variant (the bare tag) has none. */
void sal_enum_free(int64_t v) {
    if (v < 4096) {
        return;
    }
    int64_t *b = (int64_t *)(intptr_t)v;
    int64_t kinds = (int64_t)((uint64_t)b[0] >> 8);
    for (int i = 0; i < 28 && (kinds >> (2 * i)) != 0; i++) {
        sal_enum_release_field(b, i);
    }
    sal_xfree(b);
}

/* `match t { V(s) => s }` on a box the caller owns: field `i` moves out to the new owner, and
 * the box no longer releases it (Rust's drop flag of a moved field, kept in the box). */
int64_t sal_enum_take(int64_t v, int64_t i) {
    if (v < 4096 || i < 0) {
        return 0;
    }
    int64_t *b = (int64_t *)(intptr_t)v;
    int64_t x = b[2 + i];
    if (i < 28) {
        b[0] &= ~((int64_t)3 << (8 + 2 * i));
    }
    return x;
}

/* The box only. A moved child still lives in the node that received it. */
void sal_enum_free_shell(int64_t v) {
    if (v < 4096) {
        return;
    }
    sal_xfree((void *)(intptr_t)v);
}

/* A deep copy of an enum value: owned Strings, enums, lists and structs are copied, the other
 * fields are shared as they are (they are not owned by the box). */
int64_t sal_enum_copy(int64_t v) {
    if (v < 4096) {
        return v;
    }
    int64_t *b = (int64_t *)(intptr_t)v;
    int64_t n = b[1];
    int64_t kinds = (int64_t)((uint64_t)b[0] >> 8);
    int64_t *c = (int64_t *)sal_xmalloc((size_t)(3 * n + 2) * sizeof(int64_t), "enum_copy");
    c[0] = b[0];
    c[1] = n;
    memcpy(c + 2 + n, b + 2 + n, (size_t)(2 * n) * sizeof(int64_t));
    for (int64_t i = 0; i < n; i++) {
        int64_t k = i < 28 ? (kinds >> (2 * i)) & 3 : 0;
        int64_t x = b[2 + i];
        if (k == 1) {
            const char *str = (const char *)(intptr_t)x;
            c[2 + i] = (int64_t)(intptr_t)sal_strdup(str);
        } else if (k == 2) {
            c[2 + i] = sal_enum_copy(x);
        } else if (k == 3 && b[2 + 2 * n + i] < 0) {
            int64_t enc = -b[2 + 2 * n + i];
            int64_t words = enc & 255;
            int64_t copy = x ? sal_struct_new(words) : 0;
            if (x) {
                int64_t *dst = (int64_t *)(intptr_t)copy;
                memcpy(dst, (void *)(intptr_t)x, (size_t)words * sizeof(int64_t));
                for (int64_t f = 0; f < words && f < 48; f++) {
                    if ((enc >> (8 + f)) & 1) {
                        dst[f] = (int64_t)(intptr_t)sal_strdup((const char *)(intptr_t)dst[f]);
                    }
                }
            }
            c[2 + i] = copy;
        } else if (k == 3) {
            int64_t (*clone)(int64_t) = (int64_t (*)(int64_t))(intptr_t)b[2 + 2 * n + i];
            c[2 + i] = clone ? clone(x) : (int64_t)(intptr_t)sal_list_clone((void *)(intptr_t)x);
        } else {
            c[2 + i] = x;
        }
    }
    return (int64_t)(intptr_t)c;
}

/* 1 when the box of `v` owns its field `i`, so `enum_free` releases it. */
int64_t sal_enum_owns(int64_t v, int64_t i) {
    if (v < 4096 || i < 0 || i >= 28) {
        return 0;
    }
    int64_t *b = (int64_t *)(intptr_t)v;
    return (((int64_t)((uint64_t)b[0] >> 8) >> (2 * i)) & 3) != 0;
}

/* Box address for a variant-with-fields value, or 0 for a unit tag (for dedup on release). */
int64_t sal_enum_box_id(int64_t v) {
    return v >= 4096 ? v : 0;
}

int64_t sal_enum_tag(int64_t v) {
    if (v >= 0 && v < 4096) return v;
    return ((int64_t *)(intptr_t)v)[0] & 255;
}

int64_t sal_enum_field(int64_t v, int64_t i) {
    return ((int64_t *)(intptr_t)v)[i + 2];
}

void sal_vec_free(void *vp) {
    SalVec *v = (SalVec *)vp;
    if (!v) {
        return;
    }
    /* sal_vec_reserve uses raw realloc for heap buffers, but bump
     * allocation for arena-backed vectors. Only free the former. */
    if (v->data && !sal_ptr_in_any(v->data)) {
        free(v->data);
    }
    sal_xfree(v);
}

void *sal_image_new(int64_t w, int64_t h) {
    SalVec *v = (SalVec *)sal_vec_new();
    if (!v || w <= 0 || h <= 0 || w > 4096 || h > 4096) {
        return v;
    }
    size_t n = (size_t)w * (size_t)h * 3u;
    int64_t *data = (int64_t *)malloc(n * sizeof(int64_t));
    if (!data) {
        return v;
    }
    for (size_t i = 0; i < n; i++) {
        data[i] = 255;
    }
    v->data = data;
    v->len = n;
    v->cap = n;
    return v;
}

static uint32_t png_crc(const unsigned char *data, size_t n) {
    uint32_t c = 0xffffffffu;
    for (size_t i = 0; i < n; i++) {
        c ^= data[i];
        for (int k = 0; k < 8; k++) {
            uint32_t mask = -(c & 1u);
            c = (c >> 1) ^ (0xedb88320u & mask);
        }
    }
    return c ^ 0xffffffffu;
}

static uint32_t png_adler(const unsigned char *data, size_t n) {
    uint32_t a = 1;
    uint32_t b = 0;
    for (size_t i = 0; i < n; i++) {
        a = (a + data[i]) % 65521u;
        b = (b + a) % 65521u;
    }
    return (b << 16) | a;
}

static void png_u32be(unsigned char *p, uint32_t v) {
    p[0] = (unsigned char)((v >> 24) & 255u);
    p[1] = (unsigned char)((v >> 16) & 255u);
    p[2] = (unsigned char)((v >> 8) & 255u);
    p[3] = (unsigned char)(v & 255u);
}

static int png_append(unsigned char **buf, size_t *len, size_t *cap, const unsigned char *src, size_t n) {
    if (*len + n > *cap) {
        size_t ncap = *cap ? *cap : 256;
        while (*len + n > ncap) {
            ncap *= 2;
        }
        unsigned char *nd = (unsigned char *)sal_arena_realloc(*buf, (int64_t)*cap, (int64_t)ncap);
        if (!nd) {
            return 1;
        }
        *buf = nd;
        *cap = ncap;
    }
    memcpy(*buf + *len, src, n);
    *len += n;
    return 0;
}

static int png_chunk(unsigned char **buf, size_t *len, size_t *cap, const char typ[4], const unsigned char *data, size_t n) {
    unsigned char hdr[8];
    png_u32be(hdr, (uint32_t)n);
    memcpy(hdr + 4, typ, 4);
    if (png_append(buf, len, cap, hdr, 8) != 0) {
        return 1;
    }
    if (n && png_append(buf, len, cap, data, n) != 0) {
        return 1;
    }
    size_t crc_n = 4 + n;
    unsigned char *crc_src = (unsigned char *)malloc(crc_n);
    if (!crc_src) {
        return 1;
    }
    memcpy(crc_src, typ, 4);
    if (n) {
        memcpy(crc_src + 4, data, n);
    }
    unsigned char crc[4];
    png_u32be(crc, png_crc(crc_src, crc_n));
    free(crc_src);
    return png_append(buf, len, cap, crc, 4);
}

int64_t sal_write_png(const char *path, int64_t w, int64_t h, void *rgb) {
    SalVec *v = (SalVec *)rgb;
    if (!path || !v || w <= 0 || h <= 0) {
        return 1;
    }
    size_t need = (size_t)w * (size_t)h * 3u;
    if (v->len < need) {
        return 1;
    }
    size_t raw_n = (size_t)h * ((size_t)w * 3u + 1u);
    unsigned char *raw = (unsigned char *)malloc(raw_n);
    if (!raw) {
        return 1;
    }
    size_t o = 0;
    for (int64_t y = 0; y < h; y++) {
        raw[o++] = 0;
        for (int64_t x = 0; x < w; x++) {
            size_t i = ((size_t)y * (size_t)w + (size_t)x) * 3u;
            raw[o++] = (unsigned char)(v->data[i] & 255);
            raw[o++] = (unsigned char)(v->data[i + 1] & 255);
            raw[o++] = (unsigned char)(v->data[i + 2] & 255);
        }
    }
    size_t zcap = raw_n + (raw_n / 65535u + 2u) * 5u + 16u;
    unsigned char *z = (unsigned char *)malloc(zcap);
    if (!z) {
        free(raw);
        return 1;
    }
    size_t zn = 0;
    z[zn++] = 0x78;
    z[zn++] = 0x01;
    size_t off = 0;
    while (off < raw_n) {
        size_t chunk = raw_n - off;
        if (chunk > 65535u) {
            chunk = 65535u;
        }
        int bfinal = (off + chunk == raw_n);
        z[zn++] = bfinal ? 1 : 0;
        z[zn++] = (unsigned char)(chunk & 255u);
        z[zn++] = (unsigned char)((chunk >> 8) & 255u);
        unsigned int nlen = (~(unsigned int)chunk) & 0xffffu;
        z[zn++] = (unsigned char)(nlen & 255u);
        z[zn++] = (unsigned char)((nlen >> 8) & 255u);
        memcpy(z + zn, raw + off, chunk);
        zn += chunk;
        off += chunk;
    }
    uint32_t ad = png_adler(raw, raw_n);
    free(raw);
    unsigned char adb[4];
    png_u32be(adb, ad);
    memcpy(z + zn, adb, 4);
    zn += 4;

    unsigned char *out = NULL;
    size_t olen = 0;
    size_t ocap = 0;
    static const unsigned char sig[8] = {137, 80, 78, 71, 13, 10, 26, 10};
    int rc = 1;
    if (png_append(&out, &olen, &ocap, sig, 8) == 0) {
        unsigned char ihdr[13];
        png_u32be(ihdr, (uint32_t)w);
        png_u32be(ihdr + 4, (uint32_t)h);
        ihdr[8] = 8;
        ihdr[9] = 2;
        ihdr[10] = 0;
        ihdr[11] = 0;
        ihdr[12] = 0;
        if (png_chunk(&out, &olen, &ocap, "IHDR", ihdr, 13) == 0
            && png_chunk(&out, &olen, &ocap, "IDAT", z, zn) == 0
            && png_chunk(&out, &olen, &ocap, "IEND", NULL, 0) == 0) {
            FILE *f = sal_file_open(path, "wb");
            if (f) {
                size_t wr = fwrite(out, 1, olen, f);
                fclose(f);
                rc = wr == olen ? 0 : 1;
            }
        }
    }
    free(z);
    free(out);
    return rc;
}

/* Element descriptor: a string the compiler passes to `list_new` for each
 * list type (see `src/ir.rs` and `selfhost/fuse.sal`):
 *   i        Copy scalar (Int, Float, Bool): nothing to release or copy
 *   b        Bool element of a `List[Bool]`: one byte per element (`stride` 0)
 *   s        String: owned by the list, released with free, copied with strdup
 *   S(d..)   flat struct: a malloc'd block of one i64 per field; field k is
 *            described by the k-th descriptor inside the parentheses
 *   E        enum: a box (or a unit tag) that the list owns; sal_enum_free and
 *            sal_enum_copy follow the box header
 * Legacy packed kinds (dict keys and values) are converted by `desc_from_kind`. */
typedef struct {
    const char *desc;
    int desc_owned;
    int owned;
    /* Flat struct elements: `S(..)` descriptors store `stride` i64 slots per element
     * inline in `vec.data`, so a `List[Struct]` needs no block per element. `flat` is set
     * only for descriptors the compiler passes (`sal_list_new_desc`), never for the legacy
     * packed kinds of `sal_list_new_typed`. */
    int32_t stride;
    int32_t flat;
    /* Element glue (SPEC «Liberación de locales»): set by sal_list_set_drop, it releases
     * one element. NULL keeps the descriptor path (desc_free). A glue is a `drop.<Tipo>`,
     * which returns int64_t like every `clone.<Tipo>`. */
    int64_t (*elem_drop)(int64_t);
    /* The copy of one element (`clone.<Tipo>`), set by sal_list_set_clone next to elem_drop:
     * `xs.clone()` copies each element with it, so the copy owns its own elements. */
    int64_t (*elem_clone)(int64_t);
    SalVec vec;
    /* Elements in the list (`vec.len` counts i64 slots: `stride` per element when flat). */
    size_t count;
    /* Elements with nothing to release: Copy scalars (`i`, `b`) without glue, or flat
     * structs of Copy scalars (`S(ii..)`). Overwriting or freeing one releases nothing, so
     * `set` and `list_free` skip the descriptor walk, and the emitted LLVM stores in place
     * (src/llvm.rs reads it at offset 72). */
    int32_t plain;
} SalList;

/* The emitted LLVM reads `count` at offset 64 when it inlines `sal_list_len`
 * (src/llvm.rs); keep the layout in sync or the inline load reads the wrong slot. */
_Static_assert(__builtin_offsetof(SalList, count) == 64, "SalList layout feeds the inlined list_len");
_Static_assert(__builtin_offsetof(SalList, stride) == 16, "SalList layout feeds the inlined list_get");
_Static_assert(__builtin_offsetof(SalList, vec) == 40, "SalList layout feeds the inlined list_get");
_Static_assert(__builtin_offsetof(SalList, plain) == 72, "SalList layout feeds the inlined list_set");
_Static_assert(__builtin_offsetof(SalList, vec) + __builtin_offsetof(SalVec, len) == 48,
               "SalList layout feeds the inlined list_push");
_Static_assert(__builtin_offsetof(SalList, vec) + __builtin_offsetof(SalVec, cap) == 56,
               "SalList layout feeds the inlined list_push");

/* A `List[Bool]` (`b`) keeps one byte per element: `stride` is 0, `count` counts bytes and
 * `vec.len` the i64 words in use, which is the whole reserved block, so there is always at
 * least one byte past the last element: the emitted LLVM may read a whole word at
 * `vec.data`, and its inlined `push` stores in place while `count + 2 <= 8 * vec.len`. Bytes
 * past `count` are never read, so the block is not cleared (untouched pages stay unmapped). */
static inline int sal_list_bytes(const SalList *l) {
    return l->stride == 0;
}

static inline uint8_t *sal_list_b(const SalList *l) {
    return (uint8_t *)l->vec.data;
}

/* Room for `n` bytes plus one, in whole words; every reserved word counts as in use. */
static int sal_list_reserve_bytes(SalList *l, size_t n) {
    size_t words = (n + 1 + 7) / 8;
    if (words > l->vec.len) {
        if (sal_vec_reserve(&l->vec, words - l->vec.len) != 0) {
            return 1;
        }
        l->vec.len = l->vec.cap;
    }
    return 0;
}

/* Element i of a list of single-slot elements (bytes or words). */
static inline int64_t sal_list_word_at(const SalList *l, size_t i) {
    return sal_list_bytes(l) ? (int64_t)sal_list_b(l)[i] : l->vec.data[i];
}

/* The descriptor after `d` (which points at one descriptor). */
static const char *desc_end(const char *d) {
    if (*d == 'S') {
        d += 2; /* "S(" */
        while (*d && *d != ')') {
            d = desc_end(d);
        }
        return *d ? d + 1 : d;
    }
    return *d ? d + 1 : d;
}

/* A flat struct descriptor whose fields are all Copy scalars (`S(i..)`): nothing to release. */
static int desc_plain_struct(const char *d) {
    if (d[0] != 'S' || d[1] != '(') {
        return 0;
    }
    for (const char *f = d + 2; *f != ')'; f++) {
        if (*f != 'i') {
            return 0;
        }
    }
    return 1;
}

/* i64 slots of one flat struct element (a struct descriptor always has one). */
static int desc_stride(const char *d) {
    int n = 0;
    for (const char *f = d + 2; *f && *f != ')'; f = desc_end(f)) {
        n++;
    }
    return n > 0 ? n : 1;
}

static void desc_free(const char *d, int64_t raw) {
    if (*d == 's') {
        sal_free((void *)(uintptr_t)raw);
    } else if (*d == 'E') {
        sal_enum_free(raw);
    } else if (*d == 'S') {
        int64_t *blk = (int64_t *)(uintptr_t)raw;
        if (!blk) {
            return;
        }
        const char *f = d + 2;
        for (int i = 0; *f && *f != ')'; i++) {
            desc_free(f, blk[i]);
            f = desc_end(f);
        }
        sal_xfree(blk);
    }
}

/* Releases the fields of a flat struct stored inline at `slots`: the block belongs to the
 * list, so only the fields it owns go. */
static void desc_free_fields(const char *d, const int64_t *slots) {
    const char *f = d + 2;
    for (int i = 0; *f && *f != ')'; i++, f = desc_end(f)) {
        desc_free(f, slots[i]);
    }
}

/* Allocates the box of a multi-field struct value: n i64 slots, through the
 * instrumented allocator so `--instrument` tracks it. */
int64_t sal_struct_new(int64_t n) {
    return (int64_t)(intptr_t)sal_xmalloc((size_t)(n > 0 ? n : 1) * sizeof(int64_t), "struct_new");
}

/* Releases a struct value that a copy (`list_get`) handed out: its fields and the box. */
void sal_struct_free(int64_t raw, const char *desc) {
    if (raw < 4096 || !desc) {
        return;
    }
    desc_free(desc, raw);
}

/* Frees only the malloc block of a struct copy after its fields were moved out (scalarized call). */
void sal_struct_free_box(int64_t raw) {
    if (raw < 4096) {
        return;
    }
    sal_xfree((void *)(uintptr_t)raw);
}

/* `&mut x` of a value without a box (Int, Float, Bool, a one-field struct): the caller puts
 * the value in a cell, the callee reads and writes it there, and the caller reads it back. */
int64_t sal_cell_new(int64_t value) {
    int64_t *cell = (int64_t *)sal_xmalloc(sizeof(int64_t), "cell");
    *cell = value;
    return (int64_t)(intptr_t)cell;
}

/* A cell is the address of an `int64_t` word (its own block, a list slot, a mutex's value).
 * An address with the low bit set is a byte of a `List[Bool]` (`sal_list_slot`): words are
 * 8-aligned, so the bit is free. */
int64_t sal_cell_get(int64_t cell) {
    if (cell & 1) {
        return *(uint8_t *)(uintptr_t)(cell & ~(int64_t)1);
    }
    return *(int64_t *)(uintptr_t)cell;
}

void sal_cell_set(int64_t cell, int64_t value) {
    if (cell & 1) {
        *(uint8_t *)(uintptr_t)(cell & ~(int64_t)1) = (uint8_t)value;
        return;
    }
    *(int64_t *)(uintptr_t)cell = value;
}

void sal_cell_free(int64_t cell) {
    sal_xfree((void *)(uintptr_t)cell);
}

/* `&mut p.x` of a value without a box, in a struct that stays a block: the address of its word,
 * which `sal_cell_get` and `sal_cell_set` read and write. The struct keeps owning it. */
int64_t sal_struct_slot(int64_t raw, int64_t index) {
    return raw + index * (int64_t)sizeof(int64_t);
}

/* `p.x = v` on a boxed struct writes the slot. The block stays the one the list holds. */
int64_t sal_struct_set(int64_t raw, int64_t index, int64_t value) {
    if (raw < 4096 || index < 0) {
        return raw;
    }
    int64_t *slots = (int64_t *)(uintptr_t)raw;
    slots[index] = value;
    return raw;
}

typedef struct {
    int64_t vtable;
    int64_t payload;
    int64_t drop_fn;
} SalAnyBox;

int64_t sal_any_box(int64_t vtable, int64_t drop_slot, int64_t payload) {
    SalAnyBox *b = (SalAnyBox *)sal_xmalloc(sizeof(SalAnyBox), "any_box");
    b->vtable = vtable;
    b->payload = payload;
    b->drop_fn = 0;
    if (vtable >= 4096 && drop_slot >= 0) {
        int64_t *vt = (int64_t *)(uintptr_t)vtable;
        b->drop_fn = vt[drop_slot];
    }
    return (int64_t)(intptr_t)b;
}

void sal_any_free(int64_t raw) {
    if (raw < 4096) {
        return;
    }
    SalAnyBox *b = (SalAnyBox *)(uintptr_t)raw;
    if (b->drop_fn) {
        void (*drop)(int64_t) = (void (*)(int64_t))(uintptr_t)b->drop_fn;
        drop(b->payload);
    }
    sal_xfree(b);
}

/* The box of a borrowed `&T` passed as `&any[P]`: the value belongs to the caller, so only
 * the shell goes. */
void sal_any_free_shell(int64_t raw) {
    if (raw < 4096) {
        return;
    }
    sal_xfree((SalAnyBox *)(uintptr_t)raw);
}

/* Glue of an `any[P]` payload field of an enum: the box owns the value. */
int64_t sal_any_drop_glue(int64_t raw) {
    sal_any_free(raw);
    return 0;
}

/* An `any[P]` has no copy (Rust: `Box<dyn P>` is not `Clone`). */
int64_t sal_any_clone_glue(int64_t raw) {
    (void)raw;
    sal_panic("an any[P] value cannot be cloned");
    return 0;
}

/* Glue of a `Dict` payload field of an enum (`VDict(d)`): the box owns the dict. */
int64_t sal_dict_drop_glue(int64_t raw) {
    sal_dict_free((void *)(intptr_t)raw);
    return 0;
}

int64_t sal_dict_clone_glue(int64_t raw) {
    return sal_dict_clone_val(raw);
}

/* Glue of a `Bytes` payload field of an enum (`Raw(b)`): the box owns the bytes,
 * so it frees the block (not a view) and copies it like `b.clone()`. */
int64_t sal_bytes_drop_glue(int64_t raw) {
    sal_bytes_free((void *)(intptr_t)raw);
    return 0;
}

int64_t sal_bytes_clone_glue(int64_t raw) {
    return (int64_t)(uintptr_t)sal_bytes_clone((void *)(intptr_t)raw);
}

typedef int64_t (*SalAnyMethod0)(int64_t);
typedef int64_t (*SalAnyMethod1)(int64_t, int64_t);
typedef int64_t (*SalAnyMethod2)(int64_t, int64_t, int64_t);

int64_t sal_any_call(int64_t raw, int64_t slot, int64_t argc, int64_t a0, int64_t a1, int64_t a2,
                     int64_t a3) {
    if (raw < 4096) {
        return 0;
    }
    SalAnyBox *b = (SalAnyBox *)(uintptr_t)raw;
    if (b->vtable < 4096) {
        return 0;
    }
    int64_t *vt = (int64_t *)(uintptr_t)b->vtable;
    int64_t fn_i = vt[slot];
    if (!fn_i) {
        return 0;
    }
    int64_t p = b->payload;
    switch (argc) {
    case 0:
        return ((SalAnyMethod0)(uintptr_t)fn_i)(p);
    case 1:
        return ((SalAnyMethod1)(uintptr_t)fn_i)(p, a0);
    case 2:
        return ((SalAnyMethod2)(uintptr_t)fn_i)(p, a0, a1);
    default:
        return ((SalAnyMethod2)(uintptr_t)fn_i)(p, a0, a1);
    }
}

static int64_t desc_copy(const char *d, int64_t raw) {
    if (*d == 'E') {
        return sal_enum_copy(raw);
    }
    if (*d == 's') {
        const char *str = (const char *)(uintptr_t)raw;
        return (int64_t)(uintptr_t)sal_strdup(str);
    }
    if (*d == 'S') {
        int64_t *src = (int64_t *)(uintptr_t)raw;
        if (!src) {
            return 0;
        }
        int n = 0;
        for (const char *f = d + 2; *f && *f != ')'; f = desc_end(f)) {
            n++;
        }
        int64_t *dst = (int64_t *)sal_xmalloc((size_t)(n > 0 ? n : 1) * sizeof(int64_t), "struct_copy");
        const char *f = d + 2;
        for (int i = 0; i < n; i++, f = desc_end(f)) {
            dst[i] = desc_copy(f, src[i]);
        }
        return (int64_t)(uintptr_t)dst;
    }
    return raw;
}

/* Deep copy of one element. The compiler calls this when a borrowed `list_get` takes
 * ownership (return, take, push/set/put, constructor). `list_get` itself does not. */
int64_t sal_desc_copy(const char *d, int64_t raw) {
    if (!d || !d[0]) {
        return raw;
    }
    return desc_copy(d, raw);
}

/* The descriptor of a legacy packed kind: 0-2 Copy scalars, 3 String, and
 * 4 | n << 4 | mask << 12 a flat struct whose field i is a String when bit i of
 * mask is set. A struct descriptor is allocated and owned by the list. */
static const char *desc_from_kind(int64_t k, int *owned) {
    *owned = 0;
    if (k == 3) {
        return "s";
    }
    if ((k & 15) != 4) {
        return "i";
    }
    int n = (int)((k >> 4) & 255);
    char *buf = (char *)malloc((size_t)(3 + 2 * n));
    int at = 0;
    buf[at++] = 'S';
    buf[at++] = '(';
    for (int f = 0; f < n; f++) {
        buf[at++] = ((k >> (12 + f)) & 1) ? 's' : 'i';
    }
    buf[at++] = ')';
    buf[at] = 0;
    *owned = 1;
    return buf;
}

void *sal_list_new(void) {
    return sal_list_new_typed(0);
}

/* `list_new[T]()`: `desc` is the element descriptor (a string constant). A leading `+`
 * marks an owned list: `list_free` (and `list_set`) release its elements. Without it the
 * list never releases them. `list_get` always borrows the stored pointer; a deep copy is
 * `sal_desc_copy`, which the compiler inserts only when the value takes ownership. */
void *sal_list_new_desc(const char *desc) {
    SalList *l = (SalList *)sal_xmalloc(sizeof(SalList), "list_new");
    if (!l) {
        return NULL;
    }
    const char *d = desc ? desc : "i";
    l->owned = d[0] == '+';
    l->desc = l->owned ? d + 1 : d;
    l->desc_owned = 0;
    l->elem_drop = NULL;
    l->elem_clone = NULL;
    l->stride = 1;
    l->flat = 0;
    l->plain = l->desc[0] == 'i' || l->desc[0] == 'b';
    if (l->desc[0] == 'S') {
        l->stride = desc_stride(l->desc);
        l->flat = 1;
        l->plain = desc_plain_struct(l->desc);
    } else if (l->desc[0] == 'b') {
        l->stride = 0;
    }
    l->vec.data = NULL;
    l->vec.len = 0;
    l->vec.cap = 0;
    l->count = 0;
    return l;
}

/* Element glue of a list whose elements are lists: releases one inner list (SPEC «Liberación
 * de locales», `List[List[T]]`). */
int64_t sal_list_free_elem(int64_t raw) {
    if (raw >= 4096) {
        sal_list_free((void *)(uintptr_t)raw);
    }
    return 0;
}

/* Glue of a list stored as another container's element or value (`List[List[T]]`,
 * `Dict[K, List[T]]`, an enum payload). */
int64_t sal_list_drop_glue(int64_t raw) {
    sal_list_free((void *)(uintptr_t)raw);
    return 0;
}

/* The list owns its elements and releases each one with `glue` (the `drop.<Tipo>` of T). */
void sal_list_set_drop(void *vp, int64_t (*glue)(int64_t)) {
    SalList *l = (SalList *)vp;
    if (!l) {
        return;
    }
    l->owned = 1;
    l->elem_drop = glue;
    l->plain = 0;
}

/* The glue that copies one element of the list (the `clone.<Tipo>` of T). */
void sal_list_set_clone(void *vp, int64_t (*glue)(int64_t)) {
    SalList *l = (SalList *)vp;
    if (!l) {
        return;
    }
    l->elem_clone = glue;
}

/* A list built from a legacy packed kind (dict keys and values). */
void *sal_list_new_typed(int64_t elem_kind) {
    void *vp = sal_list_new_desc("i");
    SalList *l = (SalList *)vp;
    if (l) {
        l->desc = desc_from_kind(elem_kind, &l->desc_owned);
        l->owned = 1;
        /* Legacy packed kinds keep one boxed value per element. */
        l->stride = 1;
        l->flat = 0;
        l->plain = l->desc[0] == 'i';
    }
    return vp;
}

/* A descriptor that already releases one element (`String`, describable struct or
 * enum): the element glue would repeat the same work through two more calls (the
 * glue and, for a struct, the block free). Lists without a descriptor (`i`) still
 * need their glue (`sal_list_free_elem`, `drop.elem.<S>`). */
static int desc_owns_elem(const char *d) {
    return d && (d[0] == 's' || d[0] == 'S' || d[0] == 'E');
}

/* Frees a list. A list owns its elements as its descriptor says: Strings are
 * released, flat structs release their blocks and String fields. */
int64_t sal_list_box_id(void *vp) {
    return vp ? (int64_t)(intptr_t)vp : 0;
}

void sal_list_free(void *vp) {
    SalList *l = (SalList *)vp;
    if (!l) {
        return;
    }
    if (l->owned && !l->plain) {
        if (l->flat) {
            /* The slots are the element: release the fields it owns in place. */
            for (size_t e = 0; e < l->count; e++) {
                desc_free_fields(l->desc, l->vec.data + e * (size_t)l->stride);
            }
        } else {
            int by_desc = desc_owns_elem(l->desc);
            for (size_t i = 0; i < l->vec.len; i++) {
                if (l->elem_drop && !by_desc) {
                    l->elem_drop(l->vec.data[i]);
                } else {
                    desc_free(l->desc, l->vec.data[i]);
                }
            }
        }
    }
    if (l->desc_owned) {
        sal_xfree((void *)l->desc);
    }
    /* The buffer comes from realloc, not from the probe table. An interior page
     * pointer must not reach libc free. */
    if (l->vec.data && !sal_ptr_in_any(l->vec.data)) {
        free(l->vec.data);
    }
    sal_xfree(l);
}

/* The vector and the header. Elements stay where the new tree stored them. */
void sal_list_free_shell(void *vp) {
    SalList *l = (SalList *)vp;
    if (!l) {
        return;
    }
    if (l->desc_owned) {
        sal_xfree((void *)l->desc);
    }
    if (l->vec.data && !sal_ptr_in_any(l->vec.data)) {
        free(l->vec.data);
    }
    sal_xfree(l);
}

/* Share an element into the list without taking ownership of the source. For a flat
 * `List[Struct]`, `x` is a borrow of slots (often an interior `list_get` pointer): copy
 * the slots and leave the source alone. The boxed path only stores the pointer, same as
 * before. Freeing both lists that alias those fields is still a double free; callers that
 * replace a statement vector (see `desugar_break`) leak the old shell on purpose. */
void *sal_list_push_share(void *vp, int64_t x) {
    SalList *l = (SalList *)vp;
    if (!l) {
        return NULL;
    }
    if (l->flat) {
        if (sal_vec_reserve(&l->vec, (size_t)l->stride) != 0) {
            return NULL;
        }
        int64_t *src = (int64_t *)(uintptr_t)x;
        int64_t *dst = l->vec.data + l->vec.len;
        if (src && x >= 4096) {
            memcpy(dst, src, (size_t)l->stride * sizeof(int64_t));
        } else {
            memset(dst, 0, (size_t)l->stride * sizeof(int64_t));
        }
        l->vec.len += (size_t)l->stride;
        l->count++;
        return l;
    }
    return sal_list_push(vp, x);
}

char *sal_str_share(const char *s) {
    return (char *)s;
}

void *sal_list_push(void *vp, int64_t x) {
    SalList *l = (SalList *)vp;
    if (!l) {
        return NULL;
    }
    if (l->flat) {
        /* `x` is the box the compiler built for the value: copy its slots into the list
         * and release the box (the fields now belong to the list). */
        if (sal_vec_reserve(&l->vec, (size_t)l->stride) != 0) {
            return NULL;
        }
        int64_t *src = (int64_t *)(uintptr_t)x;
        int64_t *dst = l->vec.data + l->vec.len;
        if (src && x >= 4096) {
            memcpy(dst, src, (size_t)l->stride * sizeof(int64_t));
            sal_xfree(src);
        } else {
            memset(dst, 0, (size_t)l->stride * sizeof(int64_t));
        }
        l->vec.len += (size_t)l->stride;
        l->count++;
        return l;
    }
    if (sal_list_bytes(l)) {
        if (sal_list_reserve_bytes(l, l->count + 1) != 0) {
            return NULL;
        }
        sal_list_b(l)[l->count++] = (uint8_t)(x != 0);
        return l;
    }
    if (sal_vec_push(&l->vec, x) != 0) {
        return NULL;
    }
    l->count++;
    return l;
}

/* `push` of a struct built in place (LLVM fusion): the caller passes the slots and their
 * count, so a flat element needs no box at all. A list with boxed elements (a struct
 * without descriptor, kept with its glue) still gets a box from those slots. */
void *sal_list_push_flat(void *vp, const int64_t *slots, int64_t n) {
    SalList *l = (SalList *)vp;
    if (!l || !slots || n <= 0) {
        return NULL;
    }
    if (!l->flat) {
        int64_t box = sal_struct_new(n);
        memcpy((void *)(uintptr_t)box, slots, (size_t)n * sizeof(int64_t));
        return sal_list_push(vp, box);
    }
    if (sal_vec_reserve(&l->vec, (size_t)l->stride) != 0) {
        return NULL;
    }
    int64_t *dst = l->vec.data + l->vec.len;
    size_t stride = (size_t)l->stride;
    if ((size_t)n == stride) {
        /* The usual case: `n` is the call site's constant, so after LTO inlining the copy
         * is a few stores instead of a call to memcpy. */
        memcpy(dst, slots, (size_t)n * sizeof(int64_t));
    } else {
        size_t copy = (size_t)n < stride ? (size_t)n : stride;
        memcpy(dst, slots, copy * sizeof(int64_t));
        if (copy < stride) {
            memset(dst + copy, 0, (stride - copy) * sizeof(int64_t));
        }
    }
    l->vec.len += stride;
    l->count++;
    return l;
}

/* `set` of a struct built in place (LLVM fusion), like `sal_list_push_flat`: the slots
 * replace element i (whose owned fields are released), with no box in between. */
void *sal_list_set_flat(void *vp, int64_t i, const int64_t *slots, int64_t n) {
    SalList *l = (SalList *)vp;
    if (!l || !l->flat) {
        int64_t box = sal_struct_new(n > 0 ? n : 1);
        if (n > 0) {
            memcpy((void *)(uintptr_t)box, slots, (size_t)n * sizeof(int64_t));
        }
        return sal_list_set(vp, i, box);
    }
    int64_t len = (int64_t)l->count;
    if (i < 0 || (size_t)i >= (size_t)len) {
        sal_panic("list_set: out of bounds");
    }
    int64_t *dst = l->vec.data + (size_t)i * (size_t)l->stride;
    if (l->owned && !l->plain) {
        desc_free_fields(l->desc, dst);
    }
    size_t stride = (size_t)l->stride;
    if (n > 0 && (size_t)n == stride) {
        /* Constant size at the call site: inlined stores after LTO (see push_flat). */
        memcpy(dst, slots, (size_t)n * sizeof(int64_t));
        return l;
    }
    size_t copy = n > 0 && (size_t)n < stride ? (size_t)n : stride;
    if (n <= 0) {
        copy = 0;
    }
    if (copy) {
        memcpy(dst, slots, copy * sizeof(int64_t));
    }
    if (copy < stride) {
        memset(dst + copy, 0, (stride - copy) * sizeof(int64_t));
    }
    return l;
}

/* Every column of a `frame` and the mask of `where` have the same rows. */
void sal_where_len(int64_t rows, int64_t mask_len) {
    if (rows != mask_len) {
        sal_panic("the mask of `where` and the columns have different lengths");
    }
}

/* The rows of a `String` column that pass the mask, copied: the frame `where` gives owns them. */
int64_t sal_list_select(int64_t col, int64_t mask, int64_t len) {
    SalList *in = (SalList *)(intptr_t)col;
    const int8_t *m = (const int8_t *)(intptr_t)mask;
    sal_where_len(in ? (int64_t)in->count : 0, len);
    void *out = sal_list_new_desc("+s");
    for (int64_t i = 0; i < len; i++) {
        if (m[i] != 0) {
            const char *s = (const char *)(intptr_t)sal_list_word_at(in, (size_t)i);
            sal_list_push(out, (int64_t)(intptr_t)sal_strdup(s));
        }
    }
    return (int64_t)(intptr_t)out;
}

/* Replaces element i (bounds checked) and returns the list. A String list owns
 * its elements, so the old one is released. */
void *sal_list_set(void *vp, int64_t i, int64_t x) {
    SalList *l = (SalList *)vp;
    int64_t len = l ? (int64_t)l->count : 0;
    if (!l || i < 0 || (size_t)i >= (size_t)len) {
        sal_panic("list_set: out of bounds");
    }
    if (l->flat) {
        int64_t *dst = l->vec.data + (size_t)i * (size_t)l->stride;
        if (l->owned && !l->plain) {
            desc_free_fields(l->desc, dst);
        }
        int64_t *src = (int64_t *)(uintptr_t)x;
        if (src && x >= 4096) {
            memcpy(dst, src, (size_t)l->stride * sizeof(int64_t));
            sal_xfree(src);
        } else {
            memset(dst, 0, (size_t)l->stride * sizeof(int64_t));
        }
        return l;
    }
    if (sal_list_bytes(l)) {
        sal_list_b(l)[i] = (uint8_t)(x != 0);
        return l;
    }
    /* The old element goes as in sal_list_free: with its glue when the descriptor does not
     * own it (`List[TProgram]`, `List[List[T]]`). Storing the same value again frees nothing. */
    if (l->owned && !l->plain && l->vec.data[i] != x) {
        if (l->elem_drop && !desc_owns_elem(l->desc)) {
            l->elem_drop(l->vec.data[i]);
        } else {
            desc_free(l->desc, l->vec.data[i]);
        }
    }
    l->vec.data[i] = x;
    return l;
}

/* Removes and returns the last element; ownership moves to the caller. */
int64_t sal_list_pop(void *vp) {
    SalList *l = (SalList *)vp;
    if (!l || l->count == 0) {
        sal_panic("list_pop: empty list");
    }
    if (l->flat) {
        l->vec.len -= (size_t)l->stride;
        l->count--;
        int64_t box = sal_struct_new(l->stride);
        memcpy((void *)(uintptr_t)box, l->vec.data + l->vec.len,
               (size_t)l->stride * sizeof(int64_t));
        return box;
    }
    if (sal_list_bytes(l)) {
        return sal_list_b(l)[--l->count];
    }
    l->count--;
    return l->vec.data[--l->vec.len];
}

/* Reverses the elements in place (the `for x in xs` that consumes `xs` then takes them with
 * `sal_list_pop`, in order): a flat struct swaps its `stride` slots, a byte list its bytes. Nothing
 * is copied out or released, and the list keeps its owner. */
int64_t sal_list_reverse(void *vp) {
    SalList *l = (SalList *)vp;
    if (!l || l->count < 2) {
        return 0;
    }
    size_t n = l->count;
    if (sal_list_bytes(l)) {
        uint8_t *b = sal_list_b(l);
        for (size_t i = 0, j = n - 1; i < j; i++, j--) {
            uint8_t t = b[i];
            b[i] = b[j];
            b[j] = t;
        }
        return 0;
    }
    size_t w = l->flat ? (size_t)l->stride : 1;
    int64_t *d = l->vec.data;
    for (size_t i = 0, j = n - 1; i < j; i++, j--) {
        for (size_t k = 0; k < w; k++) {
            int64_t t = d[i * w + k];
            d[i * w + k] = d[j * w + k];
            d[j * w + k] = t;
        }
    }
    return 0;
}

/* `xs.pop()` whose value a statement discards: the element is released the way `sal_list_free`
 * would release it (only by a list that owns its elements), and nothing is handed out. */
int64_t sal_list_pop_drop(void *vp) {
    SalList *l = (SalList *)vp;
    if (!l || l->count == 0) {
        sal_panic("list_pop: empty list");
    }
    if (l->flat) {
        l->vec.len -= (size_t)l->stride;
        l->count--;
        if (l->owned && !l->plain) {
            desc_free_fields(l->desc, l->vec.data + l->vec.len);
        }
        return 0;
    }
    if (sal_list_bytes(l)) {
        l->count--;
        return 0;
    }
    l->count--;
    int64_t x = l->vec.data[--l->vec.len];
    if (l->owned && !l->plain) {
        if (l->elem_drop && !desc_owns_elem(l->desc)) {
            l->elem_drop(x);
        } else {
            desc_free(l->desc, x);
        }
    }
    return 0;
}

/* Removes the oldest element and moves it out (a flat struct comes back in a new box,
 * like sal_list_pop): the queue of a Channel (sal_threads.c). */
int64_t sal_list_take_front(void *vp) {
    SalList *l = (SalList *)vp;
    if (l->flat) {
        size_t stride = (size_t)l->stride;
        int64_t box = sal_struct_new(l->stride);
        memcpy((void *)(uintptr_t)box, l->vec.data, stride * sizeof(int64_t));
        memmove(l->vec.data, l->vec.data + stride, (l->vec.len - stride) * sizeof(int64_t));
        l->vec.len -= stride;
        l->count--;
        return box;
    }
    if (sal_list_bytes(l)) {
        uint8_t *b = sal_list_b(l);
        int64_t x = b[0];
        memmove(b, b + 1, l->count - 1);
        l->count--;
        return x;
    }
    int64_t x = l->vec.data[0];
    memmove(l->vec.data, l->vec.data + 1, (l->vec.len - 1) * sizeof(int64_t));
    l->vec.len--;
    l->count--;
    return x;
}

/* The elements are `String`s (descriptor `s`): an `Option` around one marks its payload. */
int64_t sal_list_holds_strings(void *vp) {
    SalList *l = (SalList *)vp;
    return l->desc && l->desc[0] == 's';
}

int64_t sal_list_len(void *vp) {
    SalList *l = (SalList *)vp;
    return l ? (int64_t)l->count : 0;
}

int64_t sal_list_get(void *vp, int64_t i) {
    return sal_list_get_typed(vp, i);
}

/* `xs.get_mut(i)` of a `T` that lives in a cell (`Int`, `Float`, `Bool`, a one-field struct of
 * those): the `&mut T` is the address of the element's word, which `sal_cell_get`/`sal_cell_set`
 * read and write; in a `List[Bool]`, which keeps one byte per element, the byte's address with
 * the low bit set. The list keeps owning it (nothing frees it), and the borrow checker forbids
 * `push` (which may move the block) while it lives. */
int64_t sal_list_slot(void *vp, int64_t i) {
    SalList *l = (SalList *)vp;
    int64_t len = l ? (int64_t)l->count : 0;
#ifdef SAL_INSTRUMENT
    sal_instrument_check_index(i, len, "list_get_mut");
#endif
    if (!l || i < 0 || (size_t)i >= (size_t)len) {
        sal_panic("list_get_mut: out of bounds");
    }
    if (sal_list_bytes(l)) {
        return (int64_t)(uintptr_t)(sal_list_b(l) + (size_t)i) | 1;
    }
    return (int64_t)(uintptr_t)(l->vec.data + (size_t)i * (size_t)(l->flat ? l->stride : 1));
}

int64_t sal_list_get_typed(void *vp, int64_t i) {
    SalList *l = (SalList *)vp;
    int64_t len = l ? (int64_t)l->count : 0;
#ifdef SAL_INSTRUMENT
    sal_instrument_check_index(i, len, "list_get");
#endif
    if (!l || i < 0 || (size_t)i >= (size_t)len) {
        sal_panic("list_get: out of bounds");
    }
    if (l->flat) {
        /* The element lives in the list's block: the borrow is a pointer to its slots. */
        return (int64_t)(uintptr_t)(l->vec.data + (size_t)i * (size_t)l->stride);
    }
    return sal_list_word_at(l, (size_t)i);
}

/* Borrow the payload of a List[Option[T]] slot without copying its enum box. For shared
 * references, cell-like payloads are already represented by their handle; Copy scalars and
 * flat Copy structs are represented by the address of their payload slot. */
static int64_t *sal_list_option_payload(void *vp, int64_t i, const char *operation) {
    SalList *l = (SalList *)vp;
    int64_t len = l ? (int64_t)l->count : 0;
#ifdef SAL_INSTRUMENT
    sal_instrument_check_index(i, len, operation);
#endif
    if (!l || i < 0 || (size_t)i >= (size_t)len || l->flat) {
        sal_panic(operation);
    }
    int64_t option = sal_list_word_at(l, (size_t)i);
    if (option < 4096) {
        sal_panic("TreeMap entry not found");
    }
    int64_t *box = (int64_t *)(intptr_t)option;
    if (box[1] < 1) {
        sal_panic("invalid Option payload");
    }
    return box + 2;
}

int64_t sal_list_option_get_ref(void *vp, int64_t i) {
    int64_t *payload = sal_list_option_payload(vp, i, "list_option_get_ref: out of bounds");
    /* Shared references use the value word, even for transparent scalar
     * wrappers. Only a mutable cell reference needs the address of the slot. */
    return payload[0];
}

int64_t sal_list_option_get_mut(void *vp, int64_t i) {
    int64_t *payload = sal_list_option_payload(vp, i, "list_option_get_mut: out of bounds");
    return (int64_t)(intptr_t)payload;
}

/* Dict: open addressing with linear probing. `slots` holds `nslots` (key, val) pairs and
 * right after them one control byte per slot: 0 marks an empty slot, anything else is
 * 0x80 | the top 7 bits of the key's hash, so most mismatches are rejected without
 * touching the key. Int keys are stored as themselves; String keys are the dict's own
 * copies, compared by length and bytes. */
typedef struct {
    int64_t key;
    int64_t val;
    /* Index of this entry in the dict's `order` vector. */
    size_t ord;
} SalDictSlot;

typedef struct {
    int32_t key_kind;
    int32_t val_kind;
    SalDictSlot *slots;
    uint8_t *ctrl;
    size_t nslots;
    size_t fill;
    /* Insertion order (SPEC «Tipos», `Dict`). Store key values rather than slot
     * indices: resizing and backward-shift deletion may move slots, while owned
     * String key pointers remain stable until that key is removed. Each slot keeps
     * its index here (`ord`), so removal only marks the entry dead (`order_dead`)
     * in O(1); the vector is compacted once dead entries outnumber live ones. */
    int64_t *order;
    uint8_t *order_dead;
    size_t order_len;
    size_t order_cap;
    size_t order_ndead;
    /* Value glue: set by sal_dict_set_drop for values whose struct has `Drop` or that are
     * containers. A glue returns int64_t, like the element glue of a list. */
    int64_t (*val_drop)(int64_t);
    /* The copy of one value (`clone.<Tipo>` or a container glue), set next to `val_drop`:
     * `d.clone()` and `d.get(k)` copy each value with it. */
    int64_t (*val_clone)(int64_t);
} SalDict;

/* `*r = v` of a value in a block: `r` keeps its block, which takes the contents of the block of
 * `v`, and that one is left with the old value for the caller to release. `words` is the size of
 * a struct in words, or 0 a `List`, -1 a `Dict`, -2 a `Bytes`, -3 an `any[P]`. */
void sal_block_swap(int64_t dst, int64_t src, int64_t words) {
    if (dst < 4096 || src < 4096 || dst == src) {
        return;
    }
    size_t n = words > 0      ? (size_t)words * sizeof(int64_t)
               : words == 0   ? sizeof(SalList)
               : words == -1  ? sizeof(SalDict)
               : words == -2  ? sizeof(SalBytes)
                              : sizeof(SalAnyBox);
    unsigned char *a = (unsigned char *)(uintptr_t)dst;
    unsigned char *b = (unsigned char *)(uintptr_t)src;
    for (size_t i = 0; i < n; i++) {
        unsigned char t = a[i];
        a[i] = b[i];
        b[i] = t;
    }
}

/* String keys (key_kind 3) are borrowed from the caller and copied on insertion. Int keys
 * arrive as the integer itself in the pointer slot. */
static int sal_dict_str_keys(const SalDict *d) {
    return d->key_kind == 3;
}

static inline uint64_t sal_hash_mix(uint64_t x) {
    x ^= x >> 33;
    x *= 0xff51afd7ed558ccdULL;
    x ^= x >> 33;
    x *= 0xc4ceb9fe1a85ec53ULL;
    x ^= x >> 33;
    return x;
}

static uint64_t sal_hash_bytes(const char *s, size_t n) {
    uint64_t h = 0x9e3779b97f4a7c15ULL ^ (uint64_t)n;
    size_t i = 0;
    for (; i + 8 <= n; i += 8) {
        uint64_t w;
        memcpy(&w, s + i, 8);
        h = (h ^ w) * 0x100000001b3ULL;
        h ^= h >> 29;
    }
    if (i < n) {
        uint64_t w = 0;
        memcpy(&w, s + i, n - i);
        h = (h ^ w) * 0x100000001b3ULL;
    }
    return sal_hash_mix(h);
}

static inline uint64_t sal_dict_hash_key(const SalDict *d, int64_t key) {
    if (sal_dict_str_keys(d)) {
        const char *s = (const char *)(uintptr_t)key;
        return sal_hash_bytes(s, (size_t)sal_str_len_raw(s));
    }
    return sal_hash_mix((uint64_t)key);
}

static inline uint8_t sal_dict_tag(uint64_t h) {
    return (uint8_t)(0x80 | (h >> 57));
}

/* Slot of `key` (found = 1), or the empty slot where it would go (found = 0). The table
 * always has an empty slot (fill stays under 3/4 of nslots). */
static size_t sal_dict_find(const SalDict *d, int64_t key, uint64_t h, int *found) {
    size_t mask = d->nslots - 1;
    size_t i = (size_t)h & mask;
    uint8_t tag = sal_dict_tag(h);
    if (sal_dict_str_keys(d)) {
        const char *k = (const char *)(uintptr_t)key;
        int64_t klen = sal_str_len_raw(k);
        for (;;) {
            uint8_t c = d->ctrl[i];
            if (c == 0) {
                *found = 0;
                return i;
            }
            if (c == tag) {
                const char *s = (const char *)(uintptr_t)d->slots[i].key;
                if (sal_str_len_raw(s) == klen && memcmp(s, k, (size_t)klen) == 0) {
                    *found = 1;
                    return i;
                }
            }
            i = (i + 1) & mask;
        }
    }
    for (;;) {
        uint8_t c = d->ctrl[i];
        if (c == 0) {
            *found = 0;
            return i;
        }
        if (c == tag && d->slots[i].key == key) {
            *found = 1;
            return i;
        }
        i = (i + 1) & mask;
    }
}

/* Moves every entry into a table of `nslots` (a power of two), in the dict's allocator. */
static void sal_dict_resize(SalDict *d, size_t nslots) {
    size_t bytes = nslots * (sizeof(SalDictSlot) + 1);
    SalDictSlot *ns = (SalDictSlot *)sal_arena_alloc_in_site(d, (int64_t)bytes, "dict_slots");
    if (!ns) {
        sal_panic("oom");
    }
    uint8_t *nc = (uint8_t *)(ns + nslots);
    memset(nc, 0, nslots);
    size_t mask = nslots - 1;
    for (size_t i = 0; i < d->nslots; i++) {
        if (!d->ctrl[i]) {
            continue;
        }
        uint64_t h = sal_dict_hash_key(d, d->slots[i].key);
        size_t j = (size_t)h & mask;
        while (nc[j]) {
            j = (j + 1) & mask;
        }
        nc[j] = d->ctrl[i];
        ns[j] = d->slots[i];
    }
    sal_xfree(d->slots);
    d->slots = ns;
    d->ctrl = nc;
    d->nslots = nslots;
}

/* One block holds the keys (`cap` words) followed by the dead flags (`cap` bytes). */
static void sal_dict_order_reserve(SalDict *d, size_t need) {
    if (need <= d->order_cap) {
        return;
    }
    size_t cap = d->order_cap ? d->order_cap * 2 : 16;
    while (cap < need) {
        cap *= 2;
    }
    size_t bytes = cap * (sizeof(int64_t) + 1);
    int64_t *next = (int64_t *)sal_arena_alloc_in_site(d, (int64_t)bytes, "dict_order");
    if (!next) {
        sal_panic("oom");
    }
    uint8_t *dead = (uint8_t *)(next + cap);
    if (d->order_len) {
        memcpy(next, d->order, d->order_len * sizeof(int64_t));
        memcpy(dead, d->order_dead, d->order_len);
    }
    sal_xfree(d->order);
    d->order = next;
    d->order_dead = dead;
    d->order_cap = cap;
}

static void sal_dict_order_push(SalDict *d, size_t slot, int64_t key) {
    sal_dict_order_reserve(d, d->order_len + 1);
    d->slots[slot].ord = d->order_len;
    d->order_dead[d->order_len] = 0;
    d->order[d->order_len++] = key;
}

/* Drops the dead entries, keeping the live ones in order and re-pointing their slots. */
static void sal_dict_order_compact(SalDict *d) {
    size_t w = 0;
    for (size_t r = 0; r < d->order_len; r++) {
        if (d->order_dead[r]) {
            continue;
        }
        int64_t key = d->order[r];
        int found = 0;
        size_t i = sal_dict_find(d, key, sal_dict_hash_key(d, key), &found);
        if (found) {
            d->slots[i].ord = w;
        }
        d->order[w] = key;
        d->order_dead[w] = 0;
        w++;
    }
    d->order_len = w;
    d->order_ndead = 0;
}

/* Marks the order entry of `slot` dead. Call before the slot is cleared or moved. */
static void sal_dict_order_remove(SalDict *d, size_t slot) {
    d->order_dead[d->slots[slot].ord] = 1;
    d->order_ndead++;
}

/* Key of the live order entry `j`, or 0 with `*live` = 0 for a dead one. */
static inline int64_t sal_dict_order_at(const SalDict *d, size_t j, int *live) {
    *live = !d->order_dead[j];
    return d->order[j];
}

void *sal_dict_new(int64_t key_kind, int64_t val_kind) {
    SalDict *d = (SalDict *)sal_xmalloc(sizeof(SalDict), "dict_new");
    if (!d) {
        return NULL;
    }
    d->key_kind = (int32_t)key_kind;
    d->val_kind = (int32_t)val_kind;
    d->slots = NULL;
    d->ctrl = NULL;
    d->nslots = 0;
    d->fill = 0;
    d->order = NULL;
    d->order_dead = NULL;
    d->order_len = 0;
    d->order_cap = 0;
    d->order_ndead = 0;
    d->val_drop = NULL;
    d->val_clone = NULL;
    sal_dict_resize(d, 16);
    return d;
}

/* The dict owns its values and releases each one with `glue` (the `drop.<Tipo>` of V). */
void sal_dict_set_drop(void *dp, int64_t (*glue)(int64_t)) {
    SalDict *d = (SalDict *)dp;
    if (d) {
        d->val_drop = glue;
    }
}

/* The dict copies its values with `glue` on `clone` and `get` (containers, subplan 13). */
void sal_dict_set_clone(void *dp, int64_t (*glue)(int64_t)) {
    SalDict *d = (SalDict *)dp;
    if (d) {
        d->val_clone = glue;
    }
}

static void dict_val_release_in(const SalDict *d, int64_t val);

static void dict_val_release(int32_t val_kind, int64_t val) {
    if (val_kind == 3) {
        sal_free((void *)(uintptr_t)val);
    } else if (val_kind == 5) {
        sal_enum_free(val);
    } else if ((val_kind & 15) == 4) {
        int owned = 0;
        const char *desc = desc_from_kind((int64_t)val_kind, &owned);
        desc_free(desc, val);
        if (owned) {
            free((void *)desc);
        }
    }
}

static void dict_val_release_in(const SalDict *d, int64_t val) {
    if (d->val_drop) {
        d->val_drop(val);
        return;
    }
    dict_val_release(d->val_kind, val);
}

/* Release every entry exactly once, retaining the table and its value glue.
 * The caller must hold an exclusive loan of the dict (slots may be invalidated).
 * Keep the allocator and capacity, including for arena-backed dictionaries. */
void sal_dict_clear_entries(void *dp) {
    SalDict *d = (SalDict *)dp;
    if (!d) {
        return;
    }
    int str = sal_dict_str_keys(d);
    for (size_t i = 0; i < d->nslots; i++) {
        if (d->ctrl[i]) {
            dict_val_release_in(d, d->slots[i].val);
            if (str) {
                sal_free((void *)(uintptr_t)d->slots[i].key);
            }
            d->ctrl[i] = 0;
            d->slots[i].key = 0;
            d->slots[i].val = 0;
        }
    }
    d->fill = 0;
    d->order_len = 0;
    d->order_ndead = 0;
}

/* Frees a dict with its String keys (its own copies) and owned values. */
void sal_dict_free(void *dp) {
    SalDict *d = (SalDict *)dp;
    if (!d) {
        return;
    }
    sal_dict_clear_entries(d);
    sal_xfree(d->slots);
    sal_xfree(d->order);
    sal_xfree(d);
}

static const char *sal_key_export(const char *k);

void *sal_dict_put(void *dp, const char *key, int64_t val) {
    SalDict *d = (SalDict *)dp;
    if (!d || (sal_dict_str_keys(d) && !key)) {
        return dp;
    }
    if ((d->fill + 1) * 4 > d->nslots * 3) {
        sal_dict_resize(d, d->nslots * 2);
    }
    int64_t k = (int64_t)(intptr_t)key;
    uint64_t h = sal_dict_hash_key(d, k);
    int found;
    size_t i = sal_dict_find(d, k, h, &found);
    if (found) {
        /* The key was there: the dict keeps its own key and releases the old value. */
        dict_val_release_in(d, d->slots[i].val);
        d->slots[i].val = val;
        return d;
    }
    if (sal_dict_str_keys(d)) {
        /* SPEC «Memoria»: a Dict owns its String keys. `put` borrows the caller's key and
         * stores its own copy, in the dict's allocator (a literal is shared: never freed). */
        SalArena *prev = sal_arena_hold(d);
        k = (int64_t)(uintptr_t)sal_key_export(key);
        sal_arena_restore(prev);
    }
    d->ctrl[i] = sal_dict_tag(h);
    d->slots[i].key = k;
    d->slots[i].val = val;
    d->fill++;
    sal_dict_order_push(d, i, k);
    return d;
}

/* Deep copy of a value into the arena currently held (the owner's). */
static void *sal_list_clone(void *vp) {
    SalList *in = (SalList *)vp;
    if (!in) {
        return NULL;
    }
    const char *desc = in->desc && in->desc[0] ? in->desc : "i";
    void *outp = sal_list_new_desc(desc);
    SalList *out = (SalList *)outp;
    if (!out) {
        return NULL;
    }
    out->owned = 1;
    out->stride = in->stride;
    out->flat = in->flat;
    out->plain = in->plain;
    if (in->desc_owned && in->desc) {
        size_t n = strlen(in->desc) + 1;
        char *copy = (char *)sal_xmalloc(n, "list_desc");
        if (!copy) {
            sal_panic("oom");
        }
        memcpy(copy, in->desc, n);
        out->desc = copy;
        out->desc_owned = 1;
    }
    if (in->flat) {
        /* Each element is copied through a temporary box: the clone glue takes a struct
         * value and `push` copies the slots into the new list. */
        out->elem_drop = in->elem_drop;
        out->elem_clone = in->elem_clone;
        for (size_t i = 0; i < in->vec.len; i += (size_t)in->stride) {
            const int64_t *src = in->vec.data + i;
            int64_t copy;
            if (in->elem_clone) {
                int64_t box = sal_struct_new(in->stride);
                memcpy((void *)(uintptr_t)box, src, (size_t)in->stride * sizeof(int64_t));
                copy = in->elem_clone(box);
                sal_xfree((void *)(uintptr_t)box);
            } else {
                copy = desc_copy(in->desc, (int64_t)(uintptr_t)src);
            }
            sal_list_push(out, copy);
        }
        return outp;
    }
    if (sal_list_bytes(in)) {
        if (sal_list_reserve_bytes(out, in->count) != 0) {
            return NULL;
        }
        if (in->count) {
            memcpy(out->vec.data, in->vec.data, in->count);
        }
        out->count = in->count;
        return outp;
    }
    if (in->elem_drop == sal_list_free_elem) {
        /* A list of lists: each element is copied as a list and released as one. */
        out->elem_drop = in->elem_drop;
        for (size_t i = 0; i < in->vec.len; i++) {
            void *e = sal_list_clone((void *)(uintptr_t)in->vec.data[i]);
            sal_list_push(out, (int64_t)(uintptr_t)e);
        }
        return outp;
    }
    if (in->elem_drop && in->elem_clone) {
        /* Elements with glue: the copy owns its own elements and releases them alike. */
        out->elem_drop = in->elem_drop;
        out->elem_clone = in->elem_clone;
        for (size_t i = 0; i < in->vec.len; i++) {
            sal_list_push(out, in->elem_clone(in->vec.data[i]));
        }
        return outp;
    }
    if (*out->desc == 's') {
        /* Reserve the pointer array once. Each String still owns its own copy. */
        sal_vec_reserve(&out->vec, in->vec.len);
        for (size_t i = 0; i < in->vec.len; i++) {
            const char *str = (const char *)(uintptr_t)in->vec.data[i];
            out->vec.data[i] = (int64_t)(uintptr_t)sal_strdup(str);
        }
        out->count = out->vec.len = in->vec.len;
        return outp;
    }
    for (size_t i = 0; i < in->vec.len; i++) {
        int64_t elem = desc_copy(out->desc, in->vec.data[i]);
        sal_list_push(out, elem);
    }
    return outp;
}

static void *sal_bytes_clone(void *vp) {
    SalBytes *in = (SalBytes *)vp;
    if (!in) {
        return NULL;
    }
    void *outp = sal_bytes_new(in->len);
    SalBytes *out = (SalBytes *)outp;
    if (out && in->data && in->len > 0) {
        memcpy(out->data, in->data, (size_t)in->len);
    }
    return outp;
}

static int64_t sal_dict_val_copy(int32_t kind, int64_t val) {
    if (kind == 3) {
        const char *s = (const char *)(uintptr_t)val;
        if (!s || sal_str_cap(s) == 0) {
            return val;
        }
        return (int64_t)(uintptr_t)sal_strdup(s);
    }
    if (kind == 5) {
        return sal_enum_copy(val);
    }
    if ((kind & 15) == 4) {
        int owned = 0;
        const char *desc = desc_from_kind((int64_t)kind, &owned);
        int64_t copy = desc_copy(desc, val);
        if (owned) {
            free((void *)desc);
        }
        return copy;
    }
    return val;
}

/* One value of a dict copied out: the dict's own glue when it has one (a container), or
 * the kind's copy for a String, an enum or a struct. */
static int64_t dict_val_copy_in(const SalDict *d, int64_t val) {
    if (d->val_clone) {
        return d->val_clone(val);
    }
    return sal_dict_val_copy(d->val_kind, val);
}

static const char *sal_key_export(const char *k) {
    if (!k || sal_str_cap(k) == 0) {
        return k;
    }
    return sal_strdup(k);
}

static void *sal_dict_clone(SalDict *in) {
    if (!in) {
        return NULL;
    }
    void *outp = sal_dict_new(in->key_kind, in->val_kind);
    SalDict *out = (SalDict *)outp;
    if (!out) {
        return outp;
    }
    if (out->nslots != in->nslots) {
        sal_dict_resize(out, in->nslots);
    }
    /* Clone in insertion order. sal_dict_put copies String keys, copies owned
     * values with the source glue, and builds the destination order vector. */
    out->val_drop = in->val_drop;
    out->val_clone = in->val_clone;
    for (size_t j = 0; j < in->order_len; j++) {
        int live = 0;
        int64_t key = sal_dict_order_at(in, j, &live);
        if (!live) {
            continue;
        }
        int found = 0;
        size_t i = sal_dict_find(in, key, sal_dict_hash_key(in, key), &found);
        if (!found) {
            continue;
        }
        const char *arg = (const char *)(intptr_t)in->slots[i].key;
        int64_t value = dict_val_copy_in(in, in->slots[i].val);
        sal_dict_put(out, arg, value);
    }
    return outp;
}

int64_t sal_list_clone_val(int64_t v) {
    return (int64_t)(uintptr_t)sal_list_clone((void *)(uintptr_t)v);
}

int64_t sal_list_clone_glue(int64_t v) {
    return sal_list_clone_val(v);
}

int64_t sal_dict_clone_val(int64_t v) {
    return (int64_t)(uintptr_t)sal_dict_clone((SalDict *)(uintptr_t)v);
}

int64_t sal_bytes_clone_val(int64_t v) {
    return (int64_t)(uintptr_t)sal_bytes_clone((void *)(uintptr_t)v);
}

static int sal_arena_value_outlives_owner(SalArena *owner, SalArena *value) {
    if (owner == value) {
        return 1;
    }
    if (!value) {
        return owner == NULL;
    }
    /* An arena ancestor outlives a container in any of its descendants. */
    for (SalArena *a = owner; a; a = a->parent) {
        if (a == value) {
            return 1;
        }
    }
    return 0;
}

int64_t sal_arena_export(void *owner, int64_t raw, int64_t tag, const char *desc) {
    if (tag == 0 || !owner) {
        return raw;
    }
    /* Copy only when the source allocation would die before the destination container. */
    if (sal_arena_value_outlives_owner(sal_arena_owning(owner),
            sal_arena_owning((void *)(uintptr_t)raw))) {
        return raw;
    }
    SalArena *prev = sal_arena_hold(owner);
    int64_t out = raw;
    if (tag == 1) {
        const char *s = (const char *)(uintptr_t)raw;
        if (!s || sal_str_cap(s) == 0) {
            out = raw;
        } else {
            out = (int64_t)(uintptr_t)sal_strdup(s);
        }
    } else if (tag == 2) {
        out = (int64_t)(uintptr_t)sal_list_clone((void *)(uintptr_t)raw);
    } else if (tag == 3) {
        out = (int64_t)(uintptr_t)sal_dict_clone((SalDict *)(uintptr_t)raw);
    } else if (tag == 4) {
        out = (int64_t)(uintptr_t)sal_bytes_clone((void *)(uintptr_t)raw);
    } else if (tag == 5) {
        out = sal_enum_copy(raw);
    } else if (tag == 6 && desc) {
        out = desc_copy(desc, raw);
    }
    sal_arena_restore(prev);
    return out;
}

/* Store an owned nested value in the allocator of the actual leaf Dict. */
int64_t sal_dict_put_owned_export(void *dp, const char *key, int64_t raw) {
    SalDict *d = (SalDict *)dp;
    if (!d) {
        return 0;
    }
    int64_t tag = 0;
    if (d->val_kind == 3) {
        tag = 1;
    } else if (d->val_clone == sal_list_clone_glue) {
        tag = 2;
    } else if (d->val_clone == sal_dict_clone_glue) {
        tag = 3;
    } else if (d->val_clone == sal_bytes_clone_glue) {
        tag = 4;
    } else if (d->val_kind == 5) {
        tag = 5;
    } else if ((d->val_kind & 15) == 4) {
        tag = 6;
    }
    if (tag == 0) {
        sal_panic("nested owned Dict value has no export glue");
    }
    int desc_owned = 0;
    const char *desc = tag == 6 ? desc_from_kind((int64_t)d->val_kind, &desc_owned) : NULL;
    int64_t exported = sal_arena_export(d, raw, tag, desc);
    if (desc_owned) {
        free((void *)desc);
    }
    if (exported != raw) {
        dict_val_release_in(d, raw);
    }
    return (int64_t)(uintptr_t)sal_dict_put(d, key, exported);
}

/* Slot of `key`, or -1 (also for a missing String key). */
static int64_t sal_dict_lookup(const SalDict *d, const char *key) {
    if (!d || (sal_dict_str_keys(d) && !key) || !d->fill) {
        return -1;
    }
    int64_t k = (int64_t)(intptr_t)key;
    int found;
    size_t i = sal_dict_find(d, k, sal_dict_hash_key(d, k), &found);
    return found ? (int64_t)i : -1;
}

int64_t sal_dict_has(void *dp, const char *key) {
    return sal_dict_lookup((const SalDict *)dp, key) >= 0;
}

/* Membership syntax evaluates the key before the map. Neither is consumed. */
int64_t sal_dict_contains_key(const char *key, void *dp) {
    return sal_dict_has(dp, key);
}

/* Internal lowering entry points, not SAL-callable builtins.
 * The raw word is either a Copy scalar or the existing owned value's handle.
 * Nothing is cloned, allocated, or transferred. For boxed values the caller
 * must retain a loan of the map for the entire lifetime of the handle.
 * A missing key panics even if the table is empty. */
int64_t sal_dict_borrow_raw(void *dp, const char *key) {
    SalDict *d = (SalDict *)dp;
    int64_t at = sal_dict_lookup(d, key);
    if (at < 0) {
        sal_panic("dict_at: missing key");
        return 0;
    }
    return d->slots[at].val;
}

/* The cursor of `for k in d` (SPEC «Bloque», `for`): positions in the insertion order. The
 * loop lends `d`, so nothing is put, removed or compacted while it walks: a position stays
 * valid. `next` is the first live position at or after `j` (`end` when there is none). */
int64_t sal_dict_iter_end(void *dp) {
    SalDict *d = (SalDict *)dp;
    return d ? (int64_t)d->order_len : 0;
}

int64_t sal_dict_iter_next(void *dp, int64_t j) {
    SalDict *d = (SalDict *)dp;
    if (!d || j < 0) {
        return d ? (int64_t)d->order_len : 0;
    }
    size_t at = (size_t)j;
    while (at < d->order_len && d->order_dead[at]) {
        at++;
    }
    return (int64_t)at;
}

/* The slot of the live order entry `j`, which the cursor only hands out for a live one. */
static size_t sal_dict_iter_slot(SalDict *d, int64_t j) {
    if (!d || j < 0 || (size_t)j >= d->order_len || d->order_dead[j]) {
        sal_panic("dict iteration: position out of range");
        return 0;
    }
    int64_t key = d->order[j];
    int found = 0;
    size_t i = sal_dict_find(d, key, sal_dict_hash_key(d, key), &found);
    if (!found) {
        sal_panic("dict iteration: entry not found");
    }
    return i;
}

/* The key and the value of entry `j`, lent: the dict keeps them (no copy). */
int64_t sal_dict_iter_key(void *dp, int64_t j) {
    SalDict *d = (SalDict *)dp;
    return d->slots[sal_dict_iter_slot(d, j)].key;
}

int64_t sal_dict_iter_value(void *dp, int64_t j) {
    SalDict *d = (SalDict *)dp;
    return d->slots[sal_dict_iter_slot(d, j)].val;
}

/* Compiler-internal operations: type checking proves the outer entry is
 * an owned Dict, and the caller holds its root loan throughout traversal.
 * No interior handle is returned. The scalar store uses ordinary put,
 * preserving the inner dictionary's allocator and replacement semantics. */
int64_t sal_dict_nested_index(void *outer, const char *outer_key, const char *inner_key) {
    void *inner = (void *)(uintptr_t)sal_dict_borrow_raw(outer, outer_key);
    return sal_dict_borrow_raw(inner, inner_key);
}

void sal_dict_nested_put(void *outer, const char *outer_key, const char *inner_key, int64_t value) {
    void *inner = (void *)(uintptr_t)sal_dict_borrow_raw(outer, outer_key);
    sal_dict_put(inner, inner_key, value);
}

/* A mutable cell is only for primitive scalar values. Writing an owned
 * handle directly would skip its drop glue. Insertion, removal, clear and
 * resize invalidate the address: callers must enforce an exclusive loan. */
int64_t sal_dict_borrow_slot(void *dp, const char *key) {
    SalDict *d = (SalDict *)dp;
    int64_t at = sal_dict_lookup(d, key);
    if (at < 0) {
        sal_panic("dict_at_mut: missing key");
        return 0;
    }
    if (d->val_drop || d->val_clone ||
        (d->val_kind != 0 && d->val_kind != 1 && d->val_kind != 2)) {
        sal_panic("dict_at_mut: value is not a primitive cell");
        return 0;
    }
    return (int64_t)(uintptr_t)&d->slots[at].val;
}

/* Returns the prelude `Option[V]`: `None` (variant 0, no fields) is the tag 0 and
 * `Some(v)` (variant 1) the box [2, v]. A String value is copied out. */
int64_t sal_dict_get(void *dp, const char *key) {
    SalDict *d = (SalDict *)dp;
    int64_t at = sal_dict_lookup(d, key);
    if (at < 0) {
        return 0;
    }
    int64_t raw = dict_val_copy_in(d, d->slots[at].val);
    int64_t some = sal_enum_new(2, 1);
    if (d->val_clone) {
        /* A container value is copied, and the `Some` owns the copy with the same glue. */
        int64_t *box = (int64_t *)(intptr_t)some;
        box[0] = 2 | ((int64_t)3 << 8);
        sal_enum_set_struct_glue(some, 0, d->val_drop, d->val_clone);
    } else if (d->val_kind == 3) {
        int64_t *box = (int64_t *)(intptr_t)some;
        box[0] = 2 | ((int64_t)1 << 8);
    } else if (d->val_kind == 5) {
        /* The `Some` owns the copy of the enum value, as it owns the copy of a String. */
        int64_t *box = (int64_t *)(intptr_t)some;
        box[0] = 2 | ((int64_t)2 << 8);
    } else if ((d->val_kind & 15) == 4 && ((d->val_kind >> 4) & 255) >= 2) {
        /* And the copy of a struct value: its box and its String fields. */
        int64_t nf = ((int64_t)d->val_kind >> 4) & 255;
        int64_t strings = ((int64_t)d->val_kind >> 12) & (((int64_t)1 << nf) - 1);
        int64_t *box = (int64_t *)(intptr_t)some;
        box[0] = 2 | ((int64_t)3 << 8);
        sal_enum_set_struct_flat(some, 0, nf | (strings << 8));
    }
    sal_enum_set(some, 0, raw);
    return some;
}

/* Number of entries. */
int64_t sal_dict_len(void *dp) {
    SalDict *d = (SalDict *)dp;
    return d ? (int64_t)d->fill : 0;
}

/* Removes `key` (releasing a String key and an owned value). Returns 1 if it was there,
 * else 0. Backward-shift deletion keeps the linear-probing chains intact. */
/* Erases the entry in slot `i`. `release` 1 releases its value and a String key; 0 keeps the
 * value (the caller has taken it) and releases the key. Backward-shift deletion keeps the
 * linear-probing chains intact. */
static void sal_dict_erase(SalDict *d, size_t i, int release) {
    sal_dict_order_remove(d, i);
    if (release) {
        dict_val_release_in(d, d->slots[i].val);
    }
    if (sal_dict_str_keys(d)) {
        sal_free((void *)(uintptr_t)d->slots[i].key);
    }
    size_t mask = d->nslots - 1;
    size_t j = i;
    for (;;) {
        j = (j + 1) & mask;
        if (!d->ctrl[j]) {
            break;
        }
        size_t k = (size_t)sal_dict_hash_key(d, d->slots[j].key) & mask;
        int within = (i <= j) ? (i < k && k <= j) : (i < k || k <= j);
        if (within) {
            continue;
        }
        d->slots[i] = d->slots[j];
        d->ctrl[i] = d->ctrl[j];
        i = j;
    }
    d->ctrl[i] = 0;
    d->slots[i].key = 0;
    d->slots[i].val = 0;
    d->fill--;
    if (d->order_ndead >= 16 && d->order_ndead > d->fill) {
        sal_dict_order_compact(d);
    }
}

/* Removes `key` (releasing a String key and an owned value). Returns 1 if it was there,
 * else 0. */
int64_t sal_dict_remove(void *dp, const char *key) {
    SalDict *d = (SalDict *)dp;
    int64_t at = sal_dict_lookup(d, key);
    if (at < 0) {
        return 0;
    }
    sal_dict_erase(d, (size_t)at, 1);
    return 1;
}

/* `d.pop(k)`: removes `key` and hands its value to the caller (no copy); a missing key panics. */
int64_t sal_dict_pop(void *dp, const char *key) {
    SalDict *d = (SalDict *)dp;
    int64_t at = sal_dict_lookup(d, key);
    if (at < 0) {
        sal_panic("dict pop: missing key");
        return 0;
    }
    int64_t val = d->slots[at].val;
    sal_dict_erase(d, (size_t)at, 0);
    return val;
}

/* `d.pop(k, default)`: the value of `key`, taken out of `d`, or `def` when it is missing. The
 * caller moved `def` in: an unused default is released here, with the dict's value glue. */
int64_t sal_dict_pop_or(void *dp, const char *key, int64_t def) {
    SalDict *d = (SalDict *)dp;
    int64_t at = sal_dict_lookup(d, key);
    if (at < 0) {
        return def;
    }
    int64_t val = d->slots[at].val;
    sal_dict_erase(d, (size_t)at, 0);
    dict_val_release_in(d, def);
    return val;
}

/* `d.get(k, default)`: a copy of the value of `key` (as `dict_get` copies it), or `def` when it
 * is missing. An unused default is released here. */
int64_t sal_dict_get_or(void *dp, const char *key, int64_t def) {
    SalDict *d = (SalDict *)dp;
    int64_t at = sal_dict_lookup(d, key);
    if (at < 0) {
        return def;
    }
    int64_t val = dict_val_copy_in(d, d->slots[at].val);
    dict_val_release_in(d, def);
    return val;
}

/* `d.update(other)`: puts every entry of `other`, in its insertion order (a key `d` has keeps
 * its position and takes the new value, a new key goes last). `other` was moved in: its values
 * move to `d` and the rest of it (keys, table) is released here. Returns 0 (the call is `Unit`). */
int64_t sal_dict_update(void *dp, void *op) {
    SalDict *d = (SalDict *)dp;
    SalDict *o = (SalDict *)op;
    if (!o) {
        return 0;
    }
    if (d) {
        for (size_t j = 0; j < o->order_len; j++) {
            int live = 0;
            int64_t key = sal_dict_order_at(o, j, &live);
            if (!live) {
                continue;
            }
            int found = 0;
            size_t i = sal_dict_find(o, key, sal_dict_hash_key(o, key), &found);
            if (!found) {
                continue;
            }
            sal_dict_put(d, (const char *)(uintptr_t)o->slots[i].key, o->slots[i].val);
            o->slots[i].val = 0;
        }
    }
    /* The values went to `d` (or nowhere, without `d`): release only the keys and the table. */
    o->val_drop = NULL;
    o->val_kind = 0;
    sal_dict_free(o);
    return 0;
}

/* `dict_last_key(d)`, for the prelude's `d.popitem()`: the last key in insertion order (a String
 * key is copied: the caller owns it). An empty dict panics. */
int64_t sal_dict_last_key(void *dp) {
    SalDict *d = (SalDict *)dp;
    if (!d || d->fill == 0) {
        sal_panic("dict popitem: empty dict");
        return 0;
    }
    size_t j = d->order_len;
    int live = 0;
    int64_t key = 0;
    while (j > 0 && !live) {
        j--;
        key = sal_dict_order_at(d, j, &live);
    }
    if (sal_dict_str_keys(d)) {
        return (int64_t)(intptr_t)sal_strdup((const char *)(intptr_t)key);
    }
    return key;
}

/* `d.setdefault(k, default)`: puts `def` under `key` when it is missing (else releases it) and
 * lends the value mutably: the address of the slot for a scalar value (as `dict_at_mut`), the
 * container itself for a `List` or `Dict` value (its header never moves). */
int64_t sal_dict_setdefault(void *dp, const char *key, int64_t def) {
    SalDict *d = (SalDict *)dp;
    int64_t at = sal_dict_lookup(d, key);
    if (at < 0) {
        sal_dict_put(d, key, def);
        at = sal_dict_lookup(d, key);
        if (at < 0) {
            sal_panic("dict setdefault: put failed");
            return 0;
        }
    } else {
        dict_val_release_in(d, def);
    }
    if (d->val_kind == 0 || d->val_kind == 1 || d->val_kind == 2) {
        if (!d->val_drop && !d->val_clone) {
            return (int64_t)(uintptr_t)&d->slots[at].val;
        }
    }
    return d->slots[at].val;
}

/* A fresh List of the keys in insertion order (String keys are copied). */
void *sal_dict_keys(void *dp) {
    SalDict *d = (SalDict *)dp;
    void *out = sal_list_new_typed(d ? d->key_kind : 0);
    if (!d || !out) {
        return out;
    }
    int str = sal_dict_str_keys(d);
    for (size_t j = 0; j < d->order_len; j++) {
        int live = 0;
        int64_t key = sal_dict_order_at(d, j, &live);
        if (!live) {
            continue;
        }
        int found = 0;
        size_t i = sal_dict_find(d, key, sal_dict_hash_key(d, key), &found);
        if (!found) {
            continue;
        }
        int64_t raw = d->slots[i].key;
        if (str) {
            raw = (int64_t)(uintptr_t)sal_strdup((const char *)(uintptr_t)raw);
        }
        sal_list_push(out, raw);
    }
    return out;
}

/* A fresh List of the values, in the same insertion order as `sal_dict_keys` (String
 * values are copied). */
void *sal_dict_values(void *dp) {
    SalDict *d = (SalDict *)dp;
    void *out = sal_list_new_typed(d && d->val_kind == 3 ? 3 : 0);
    if (!d || !out) {
        return out;
    }
    for (size_t j = 0; j < d->order_len; j++) {
        int live = 0;
        int64_t key = sal_dict_order_at(d, j, &live);
        if (!live) {
            continue;
        }
        int found = 0;
        size_t i = sal_dict_find(d, key, sal_dict_hash_key(d, key), &found);
        if (found) {
            sal_list_push(out, dict_val_copy_in(d, d->slots[i].val));
        }
    }
    if (d->val_clone) {
        /* The list owns its own copies of a container's values. */
        sal_list_set_drop(out, d->val_drop);
        sal_list_set_clone(out, d->val_clone);
    }
    return out;
}

#ifndef SAL_SOSO
#include "link_argv.h"
#endif
#if !defined(SAL_SOSO) && !defined(_WIN32)
static int find_runtime_dir(char *out, size_t n) {
    const char *env = getenv("SAL_RUNTIME");
    if (env && env[0]) {
        snprintf(out, n, "%s", env);
        return 0;
    }
    const char *cands[] = {"runtime", "./runtime", NULL};
    for (int i = 0; cands[i]; i++) {
        char path[512];
        snprintf(path, sizeof(path), "%s/sal_runtime.c", cands[i]);
        if (access(path, R_OK) == 0) {
            snprintf(out, n, "%s", cands[i]);
            return 0;
        }
    }
#ifdef __linux__
    char exe[512];
    ssize_t m = readlink("/proc/self/exe", exe, sizeof(exe) - 1);
    if (m > 0) {
        exe[m] = 0;
        char *slash = strrchr(exe, '/');
        if (slash) {
            *slash = 0;
            char path[1024];
            snprintf(path, sizeof(path), "%s/../runtime/sal_runtime.c", exe);
            if (access(path, R_OK) == 0) {
                snprintf(out, n, "%s/../runtime", exe);
                return 0;
            }
            snprintf(path, sizeof(path), "%s/runtime/sal_runtime.c", exe);
            if (access(path, R_OK) == 0) {
                snprintf(out, n, "%s/runtime", exe);
                return 0;
            }
        }
    }
#elif defined(__APPLE__)
    char *exe = sal_darwin_executable_path();
    if (exe) {
        char *slash = strrchr(exe, '/');
        if (slash) {
            *slash = 0;
            const char *relative[] = {"../runtime", "runtime"};
            for (size_t i = 0; i < sizeof(relative) / sizeof(relative[0]); ++i) {
                int written = snprintf(out, n, "%s/%s", exe, relative[i]);
                if (written < 0 || (size_t)written >= n) {
                    continue;
                }
                const char suffix[] = "/sal_runtime.c";
                size_t len = (size_t)written;
                if (len > SIZE_MAX - sizeof(suffix)) {
                    continue;
                }
                char *candidate = (char *)malloc(len + sizeof(suffix));
                if (!candidate) {
                    continue;
                }
                memcpy(candidate, out, len);
                memcpy(candidate + len, suffix, sizeof(suffix));
                int found = access(candidate, R_OK) == 0;
                free(candidate);
                if (found) {
                    free(exe);
                    return 0;
                }
            }
        }
        free(exe);
    }
#endif
    snprintf(out, n, "runtime");
    return 1;
}

/* Direct process execution for the vector link protocol. Keep stdout/stderr
 * inherited, so diagnostics reach the calling compiler. */
static int sal_posix_run(char *const *argv) {
    pid_t pid;
#ifdef __APPLE__
    char **environment = *_NSGetEnviron();
#else
    extern char **environ;
    char **environment = environ;
#endif
    int rc = posix_spawnp(&pid, argv[0], NULL, NULL, argv, environment);
    if (rc) {
        fprintf(stderr, "SAL: cannot start %s: %s\n", argv[0], strerror(rc));
        return 1;
    }
    int status;
    do { rc = waitpid(pid, &status, 0); } while (rc < 0 && errno == EINTR);
    return rc > 0 && WIFEXITED(status) && WEXITSTATUS(status) == 0 ? 0 : 1;
}

static char *sal_posix_join(const char *a, const char *b) {
    size_t an = strlen(a), bn = strlen(b);
    if (an > SIZE_MAX - bn - 2) return NULL;
    char *out = malloc(an + bn + 2);
    if (!out) return NULL;
    memcpy(out, a, an); out[an] = '/';
    memcpy(out + an + 1, b, bn + 1);
    return out;
}

static char *sal_posix_cc(void) {
    char *cc = getenv("SAL_CC");
    return cc && *cc ? cc : "clang";
}

/* Each path occupies exactly one argument, including whitespace, quotes
 * and shell metacharacters. This is the existing graph link operation
 * without a shell or a fixed-size command buffer. */
static int sal_posix_link_vector(char *const *objects, size_t count, const char *out) {
    char rdir[4096];
    if (find_runtime_dir(rdir, sizeof(rdir)) != 0) return 1;
    const char *names[] = {"sal_runtime.c", "soso/linux_host_syscall.c",
                           "kernels.c", "instrument.c", "sal_threads.c"};
    char *files[5] = {0};
    char **argv = count <= SIZE_MAX / sizeof(char *) - 24
        ? calloc(count + 24, sizeof(*argv)) : NULL;
    int rc = 1;
    if (!argv) goto done;
    for (size_t i = 0; i < 5; ++i) {
        files[i] = sal_posix_join(rdir, names[i]);
        if (!files[i]) goto done;
    }
    size_t n = 0;
    argv[n++] = sal_posix_cc();
    argv[n++] = "-O0"; argv[n++] = "-g"; argv[n++] = "-w";
    argv[n++] = "-I"; argv[n++] = rdir;
    for (size_t i = 0; i < count; ++i) argv[n++] = objects[i];
    for (size_t i = 0; i < 5; ++i) argv[n++] = files[i];
    argv[n++] = "-o"; argv[n++] = (char *)out;
    argv[n++] = "-lm"; argv[n++] = "-pthread";
    rc = sal_posix_run(argv);
done:
    for (size_t i = 0; i < 5; ++i) free(files[i]);
    free(argv);
    return rc;
}

/* Runtime sources are compiled once into /tmp/sal-rt-cache-<uid>/ (keyed by
 * mtime and size) so each selfhost build only compiles and links its own C. */
static int sal_rt_objects(const char *rdir, char *objs, size_t cap) {
    static const char *srcs[] = {"sal_runtime.c", "soso/linux_host_syscall.c", "kernels.c", "instrument.c",
                                 "sal_threads.c"};
    enum { NSRCS = sizeof(srcs) / sizeof(srcs[0]) };
    char dir[256];
    snprintf(dir, sizeof(dir), "/tmp/sal-rt-cache-%u", (unsigned)getuid());
    mkdir(dir, 0700);
    char build[4096];
    build[0] = 0;
    size_t used = 0;
    objs[0] = 0;
    for (int i = 0; i < (int)NSRCS; i++) {
        char src[600];
        snprintf(src, sizeof(src), "%s/%s", rdir, srcs[i]);
        struct stat st;
        if (stat(src, &st) != 0) {
            return 1;
        }
        char obj[400];
        const char *base = strrchr(srcs[i], '/');
        base = base ? base + 1 : srcs[i];
        snprintf(obj, sizeof(obj), "%s/%s-%lx-%lx.o", dir, base, (unsigned long)st.st_mtime, (unsigned long)st.st_size);
        if (access(obj, R_OK) != 0) {
            used += (size_t)snprintf(build + used, sizeof(build) - used,
                                     "(clang -c -O0 -g -w -I%s %s -o %s.$$ && mv %s.$$ %s) & ", rdir, src, obj, obj, obj);
        }
        size_t n = strlen(objs);
        snprintf(objs + n, cap - n, "%s ", obj);
    }
    if (used > 0) {
        char cmd[4600];
        snprintf(cmd, sizeof(cmd), "%swait 2>/tmp/sal-selfhost-clang.err", build);
        if (system(cmd) != 0) {
            return 1;
        }
        /* a failed background job leaves its object missing */
        char *p = objs;
        while (*p) {
            char *e = strchr(p, ' ');
            if (!e) break;
            *e = 0;
            int ok = access(p, R_OK) == 0;
            *e = ' ';
            if (!ok) return 1;
            p = e + 1;
        }
    }
    return 0;
}

/* A scratch file this process made with sal_tmp_path (`/tmp/sal-<pid>-…`): once clang has
 * read it, it goes, so a selfhost build leaves nothing behind in /tmp. A failed compile keeps
 * its C file: the clang error points into it. */
static void sal_tmp_drop(const char *path, size_t len) {
    char prefix[64];
    int n = snprintf(prefix, sizeof(prefix), "/tmp/sal-%d-", (int)getpid());
    if (n <= 0 || len <= (size_t)n || len >= 512 || strncmp(path, prefix, (size_t)n) != 0) {
        return;
    }
    char buf[512];
    memcpy(buf, path, len);
    buf[len] = 0;
    unlink(buf);
}

/* Every scratch object of the space-separated list `objs`. */
static void sal_tmp_drop_list(const char *objs) {
    const char *p = objs;
    while (p && *p) {
        while (*p == ' ') {
            p++;
        }
        const char *e = p;
        while (*e && *e != ' ') {
            e++;
        }
        if (e > p) {
            sal_tmp_drop(p, (size_t)(e - p));
        }
        p = e;
    }
}

int64_t sal_clang(const char *c_path, const char *out_path) {
    if (!c_path || !out_path) {
        return 1;
    }
#ifdef __APPLE__
    /* Darwin uses direct arguments, including runtime paths and output
     * names containing spaces. Leave the established Linux cache alone
     * until its replacement has passed the performance gates. */
    char *args[] = {(char *)c_path};
    int rc = sal_posix_link_vector(args, 1, out_path);
    if (!rc) {
        sal_tmp_drop(c_path, strlen(c_path));
        chmod_dst_exec(out_path);
    }
    return rc;
#else
    char rdir[512];
    find_runtime_dir(rdir, sizeof(rdir));
    char objs[2048];
    if (sal_rt_objects(rdir, objs, sizeof(objs)) != 0) {
        fprintf(stderr, "sal_clang: runtime build failed\n");
        return 1;
    }
    char cmd[4096];
    snprintf(cmd, sizeof(cmd), "clang -O0 -g -w -I%s -o %s %s %s -lm -pthread 2>/tmp/sal-selfhost-clang.err",
             rdir, out_path, c_path, objs);
    int rc = system(cmd);
    if (rc != 0) {
        fprintf(stderr, "sal_clang: clang failed (%d)\n", rc);
        FILE *ef = sal_file_open("/tmp/sal-selfhost-clang.err", "r");
        if (ef) {
            char line[512];
            while (fgets(line, sizeof(line), ef)) {
                fputs(line, stderr);
            }
            fclose(ef);
        }
        return 1;
    }
    sal_tmp_drop(c_path, strlen(c_path));
#if defined(__linux__) || defined(__APPLE__)
    chmod_dst_exec(out_path);
#endif
    return 0;
#endif
}

char *sal_realpath(const char *p) {
    if (!p || !p[0]) {
        return (char *)g_sal_empty;
    }
    char resolved[PATH_MAX];
    if (realpath(p, resolved)) {
        return sal_str_from_cstr(resolved);
    }
    return sal_strdup(p);
}

static void sal_clang_report_err(const char *tag, int rc) {
    fprintf(stderr, "%s: clang failed (%d)\n", tag, rc);
    FILE *ef = sal_file_open("/tmp/sal-selfhost-clang.err", "r");
    if (ef) {
        char line[512];
        while (fgets(line, sizeof(line), ef)) {
            fputs(line, stderr);
        }
        fclose(ef);
    }
}

int64_t sal_clang_obj(const char *c_path, const char *obj_path) {
    if (!c_path || !obj_path) {
        return 1;
    }
    char rdir[4096];
    if (find_runtime_dir(rdir, sizeof(rdir)) != 0) return 1;
    char *args[] = {sal_posix_cc(), "-O0", "-g", "-w", "-I", rdir,
        "-c", (char *)c_path, "-o", (char *)obj_path, NULL};
    if (sal_posix_run(args) != 0) return 1;
    sal_tmp_drop(c_path, strlen(c_path));
    return 0;
}

int64_t sal_link_objs(const char *objs, const char *out_path) {
    if (!out_path) {
        return 1;
    }
    if (sal_link_argv_encoded(objs)) {
        size_t count;
        char **args = sal_link_argv_decode(objs, &count);
        if (!args) return 1;
        int rc = sal_posix_link_vector(args, count, out_path);
        if (!rc) {
            for (size_t i = 0; i < count; ++i) sal_tmp_drop(args[i], strlen(args[i]));
        }
        sal_link_argv_free(args, count);
        return rc;
    }
    char rdir[512];
    find_runtime_dir(rdir, sizeof(rdir));
    char cmd[8192];
    const char *olist = objs ? objs : "";
    snprintf(cmd, sizeof(cmd),
             "clang -O0 -g -w %s %s/sal_runtime.c %s/soso/linux_host_syscall.c %s/kernels.c "
             "%s/instrument.c %s/sal_threads.c -o %s -lm -pthread 2>/tmp/sal-selfhost-clang.err",
             olist, rdir, rdir, rdir, rdir, rdir, out_path);
    int rc = system(cmd);
    sal_tmp_drop_list(olist);
    if (rc != 0) {
        sal_clang_report_err("sal_link_objs", rc);
        return 1;
    }
#if defined(__linux__) || defined(__APPLE__)
    chmod_dst_exec(out_path);
#endif
    return 0;
}

char *sal_tmp_path(const char *suffix) {
    char buf[512];
    const char *suf = suffix ? suffix : "tmp";
    snprintf(buf, sizeof(buf), "/tmp/sal-%d-%s", (int)getpid(), suf);
    return sal_str_from_cstr(buf);
}


/* Encoded capture: first vector element is the stderr file, followed by
 * arguments. Return stdout only on a successful exit. No shell is involved.
 * Legacy exec_capture remains available to old generated programs. */
static char *sal_posix_capture_vector(const char *bin, const char *encoded) {
    size_t count;
    char **args = sal_link_argv_decode(encoded, &count);
    if (!args || count == 0) {
        sal_link_argv_free(args, count);
        return (char *)g_sal_empty;
    }
    char **argv = count < SIZE_MAX / sizeof(*argv) - 1
        ? calloc(count + 1, sizeof(*argv)) : NULL;
    FILE *output = NULL;
    posix_spawn_file_actions_t actions;
    int initialized = 0;
    char *buf = NULL;
    char *out = (char *)g_sal_empty;
    if (!argv) goto done;
    argv[0] = (char *)bin;
    for (size_t i = 1; i < count; ++i) argv[i] = args[i];
    /* A private temporary file avoids deadlock if cargo emits large output.
     * The caller's stderr file remains available on failure. */
    output = tmpfile();
    if (!output) goto done;
    int fd = fileno(output);
    if (fd < 3) goto done;
    if (posix_spawn_file_actions_init(&actions)) goto done;
    initialized = 1;
    if (posix_spawn_file_actions_adddup2(&actions, fd, STDOUT_FILENO) ||
        posix_spawn_file_actions_addclose(&actions, fd) ||
        posix_spawn_file_actions_addopen(&actions, STDERR_FILENO, args[0],
            O_WRONLY | O_CREAT | O_TRUNC, 0600)) goto done;
    pid_t pid;
#ifdef __APPLE__
    char **environment = *_NSGetEnviron();
#else
    extern char **environ;
    char **environment = environ;
#endif
    int rc = posix_spawnp(&pid, bin, &actions, NULL, argv, environment);
    if (rc) goto done;
    int status;
    do { rc = waitpid(pid, &status, 0); } while (rc < 0 && errno == EINTR);
    if (rc < 0 || !WIFEXITED(status) || WEXITSTATUS(status)) goto done;
    if (fseek(output, 0, SEEK_END)) goto done;
    long end = ftell(output);
    if (end < 0 || (uint64_t)end > SAL_STR_MAX_LEN || fseek(output, 0, SEEK_SET)) goto done;
    buf = malloc((size_t)end + 1);
    if (!buf || fread(buf, 1, (size_t)end, output) != (size_t)end) goto done;
    buf[end] = 0;
    out = sal_str_from_cstr(buf);
done:
    if (initialized) posix_spawn_file_actions_destroy(&actions);
    if (output) fclose(output);
    free(buf);
    free(argv);
    sal_link_argv_free(args, count);
    return out;
}

char *sal_exec_capture(const char *bin, const char *arg) {
    if (!bin) {
        return (char *)g_sal_empty;
    }
    if (sal_link_argv_encoded(arg)) return sal_posix_capture_vector(bin, arg);
    char cmd[4096];
    const char *a = arg ? arg : "";
    snprintf(cmd, sizeof(cmd), "%s %s", bin, a);
    FILE *fp = popen(cmd, "r");
    if (!fp) {
        return (char *)g_sal_empty;
    }
    size_t cap = 4096, len = 0;
    char *buf = (char *)malloc(cap);
    if (!buf) {
        pclose(fp);
        return NULL;
    }
    buf[0] = 0;
    char tmp[1024];
    while (fgets(tmp, sizeof(tmp), fp)) {
        size_t n = strlen(tmp);
        if (len + n + 1 > cap) {
            cap *= 2;
            char *nb = (char *)sal_arena_realloc(buf, (int64_t)(cap / 2), (int64_t)cap);
            if (!nb) {
                free(buf);
                pclose(fp);
                return NULL;
            }
            buf = nb;
        }
        memcpy(buf + len, tmp, n);
        len += n;
        buf[len] = 0;
    }
    pclose(fp);
    char *out = sal_str_from_cstr(buf);
    free(buf);
    return out;
}

int64_t sal_exec_compile(const char *bin, const char *src, const char *outp) {
    if (!bin || !src || !outp) {
        return 1;
    }
    char *args[] = {(char *)bin, (char *)src, "-o", (char *)outp, NULL};
    return sal_posix_run(args);
}

#elif defined(_WIN32)
#include "windows/process.inc"
#else
#include "soso/process.inc"
#endif

int64_t sal_gated_exec_compile(int64_t cond, const char *bin, const char *src, const char *outp) {
    if (!cond) {
        return 0;
    }
    return sal_exec_compile(bin, src, outp);
}

int64_t sal_print_i64(int64_t v) {

    printf("%lld\n", (long long)v);
    return v;
}

void sal_panic(const char *msg) {
    fprintf(stderr, "sal panic: %s\n", msg);
#ifdef SAL_HAVE_BACKTRACE
    {
        void *frames[64];
        int n = backtrace(frames, 64);
        fprintf(stderr, "stack backtrace:\n");
        backtrace_symbols_fd(frames, n, fileno(stderr));
    }
#endif
    /* SPEC «Hilos»: a panic in any thread ends the process. `exit` would run the exit handlers
     * and tear down the C library while other threads still use it; `_exit` does not, so the
     * streams are flushed by hand first. */
    fflush(stdout);
    fflush(stderr);
#ifdef SAL_SOSO
    exit(1); /* ends every thread, and soso has no exit handlers */
#else
    _exit(1);
#endif
}

/*
 * .salt little-endian container:
 *   magic[4] = "SALT"
 *   version  u16
 *   elem     u8   (0 = F32 for this loader)
 *   rank     u8
 *   dims     u64[rank]
 *   payload  little-endian elements
 */
void *sal_load_f32(const char *path, int64_t *out_elems) {
    FILE *f = sal_file_open(path, "rb");
    if (!f) {
        return NULL;
    }
    char magic[4];
    if (fread(magic, 1, 4, f) != 4 || memcmp(magic, "SALT", 4) != 0) {
        fclose(f);
        return NULL;
    }
    uint16_t ver = 0;
    uint8_t elem = 0, rank = 0;
    if (fread(&ver, 2, 1, f) != 1 || fread(&elem, 1, 1, f) != 1 || fread(&rank, 1, 1, f) != 1) {
        fclose(f);
        return NULL;
    }
    (void)ver;
    (void)elem; /* 0 = F32; this loader always materializes f32 payload */
    int64_t count = 1;
    for (uint8_t i = 0; i < rank; i++) {
        uint64_t d = 0;
        if (fread(&d, 8, 1, f) != 1) {
            fclose(f);
            return NULL;
        }
        if (d == 0 || count > (INT64_MAX / (int64_t)d)) {
            fclose(f);
            return NULL;
        }
        count *= (int64_t)d;
    }
    /* On the cpu heap, so `to gpu` knows its size and `sal_tensor_free` releases it. */
    float *buf = (float *)sal_place_malloc(count * (int64_t)sizeof(float), 0);
    if (!buf) {
        fclose(f);
        return NULL;
    }
    if (fread(buf, sizeof(float), (size_t)count, f) != (size_t)count) {
        sal_place_free(buf);
        fclose(f);
        return NULL;
    }
    fclose(f);
    if (out_elems) {
        *out_elems = count;
    }
    return buf;
}

/* `load[...]("p.salt")` in a program: a file that does not exist or is not a `.salt` is a panic,
 * never a null tensor (SPEC «Contenedor `.salt`»). Both compilers call this one. */
void *sal_load_f32_checked(const char *path, int64_t *out_elems) {
    void *buf = sal_load_f32(path, out_elems);
    if (!buf) {
        char msg[4096];
        snprintf(msg, sizeof msg, "cannot load tensor from %s", path);
        sal_panic(msg);
    }
    return buf;
}

void *sal_load_salt(const char *path, int64_t *out_elems, int64_t *out_elem_bytes) {
    FILE *f = sal_file_open(path, "rb");
    if (!f) {
        return NULL;
    }
    char magic[4];
    if (fread(magic, 1, 4, f) != 4 || memcmp(magic, "SALT", 4) != 0) {
        fclose(f);
        return NULL;
    }
    uint16_t ver = 0;
    uint8_t elem = 0, rank = 0, flags = 0;
    if (fread(&ver, 2, 1, f) != 1 || fread(&elem, 1, 1, f) != 1 || fread(&rank, 1, 1, f) != 1) {
        fclose(f);
        return NULL;
    }
    if (ver >= 2 && fread(&flags, 1, 1, f) != 1) {
        fclose(f);
        return NULL;
    }
    (void)flags;
    int64_t count = 1;
    for (uint8_t i = 0; i < rank; i++) {
        uint64_t d = 0;
        if (fread(&d, 8, 1, f) != 1) {
            fclose(f);
            return NULL;
        }
        count *= (int64_t)d;
    }
    int64_t elem_bytes = 4;
    if (elem == 1) {
        elem_bytes = 2;
    } else if (elem == 2) {
        elem_bytes = 2;
    } else if (elem == 3) {
        elem_bytes = 1;
    }
    void *buf = malloc((size_t)count * (size_t)elem_bytes);
    if (!buf) {
        fclose(f);
        return NULL;
    }
    if (fread(buf, (size_t)elem_bytes, (size_t)count, f) != (size_t)count) {
        free(buf);
        fclose(f);
        return NULL;
    }
    if (ver >= 2 && (flags & 2) != 0 && elem == 3) {
        uint32_t group = 0;
        if (fread(&group, 4, 1, f) != 1) {
            free(buf);
            fclose(f);
            return NULL;
        }
        int64_t nscale = (count + (int64_t)group - 1) / (int64_t)group;
        (void)nscale;
        fseek(f, (long)(nscale * (long)sizeof(float)), SEEK_CUR);
    }
    fclose(f);
    if (out_elems) {
        *out_elems = count;
    }
    if (out_elem_bytes) {
        *out_elem_bytes = elem_bytes;
    }
    return buf;
}

/* ---- Per-actor heaps (cpu=0, gpu=1, tpu=2); host malloc backed ---- */

typedef struct SalPlaceBlock {
    void *ptr;
    int64_t size;
    int place;
    struct SalPlaceBlock *next;
} SalPlaceBlock;

static SalPlaceBlock *g_place_heaps[SAL_PLACE_N];
static int64_t g_place_launches[SAL_PLACE_N];
#ifdef SAL_SOSO
static SalFutexMutex g_place_lock;
#elif defined(_WIN32)
static SRWLOCK g_place_lock = SRWLOCK_INIT;
#else
static pthread_mutex_t g_place_lock = PTHREAD_MUTEX_INITIALIZER;
#endif

static int clamp_place(int place) {
    if (place < 0 || place >= SAL_PLACE_N) {
        return 0;
    }
    return place;
}

static void *place_alloc_raw(int64_t size, int place) {
    if (size < 0) {
        size = 0;
    }
    if (place == 1 && sal_gpu_enabled()) {
        return sal_gpu_alloc((size_t)size);
    }
    return malloc((size_t)size);
}

void sal_region_begin(int64_t place, int64_t peak_bytes) {
    place = clamp_place((int)place);
    if (peak_bytes < 0) {
        peak_bytes = 0;
    }
    if (g_state.regions[place].active) {
        sal_region_end(place);
    }
    g_state.regions[place].base = place_alloc_raw(peak_bytes, place);
    g_state.regions[place].cap = peak_bytes;
    g_state.regions[place].off = 0;
    g_state.regions[place].active = g_state.regions[place].base != NULL;
}

void sal_region_end(int64_t place) {
    place = clamp_place((int)place);
    if (!g_state.regions[place].active) {
        return;
    }
    if (place == 1 && sal_gpu_enabled()) {
        sal_gpu_sync();
    }
    void *base = g_state.regions[place].base;
    g_state.regions[place].active = 0;
    g_state.regions[place].off = 0;
    g_state.regions[place].base = NULL;
    g_state.regions[place].cap = 0;
    free(g_state.regions[place].blocks);
    g_state.regions[place].blocks = NULL;
    g_state.regions[place].nblocks = 0;
    g_state.regions[place].capblocks = 0;
    if (base) {
        if (place == 1 && sal_gpu_enabled()) {
            sal_gpu_free(base);
        } else {
            free(base);
        }
    }
}

int sal_mem_place(const void *p) {
    if (!p) {
        return -1;
    }
    SAL_LOCK(g_place_lock);
    for (int pl = 0; pl < SAL_PLACE_N; pl++) {
        SalPlaceBlock *cur = g_place_heaps[pl];
        while (cur) {
            if (cur->ptr == p) {
                int found = cur->place;
                SAL_UNLOCK(g_place_lock);
                return found;
            }
            cur = cur->next;
        }
    }
    SAL_UNLOCK(g_place_lock);
    return -1;
}

static void *place_heap_malloc(int64_t size, int place);

/* Records a block of the region of `place` (offset, size); 0 when out of memory. */
static int region_record(SalRegion *r, int64_t off, int64_t size) {
    if (r->nblocks == r->capblocks) {
        int cap = r->capblocks ? r->capblocks * 2 : 8;
        int64_t *nb = (int64_t *)realloc(r->blocks, (size_t)cap * 2 * sizeof(int64_t));
        if (!nb) {
            return 0;
        }
        r->blocks = nb;
        r->capblocks = cap;
    }
    r->blocks[2 * r->nblocks] = off;
    r->blocks[2 * r->nblocks + 1] = size;
    r->nblocks++;
    return 1;
}

void *sal_place_malloc(int64_t size, int place) {
    place = clamp_place(place);
    if (size < 0) {
        size = 0;
    }
    SalRegion *r = &g_state.regions[place];
    if (r->active && r->base && size > 0) {
        int64_t off = r->off;
        int64_t need = off + size;
        if (need <= r->cap && region_record(r, off, size)) {
            void *p = (char *)r->base + off;
            r->off = need;
            return p;
        }
    }
    return place_heap_malloc(size, place);
}

/* A block of the place heap, outside any region: it lives until `sal_place_free`. */
static void *place_heap_malloc(int64_t size, int place) {
    void *p = NULL;
    if (place == 1 && sal_gpu_enabled()) {
        p = sal_gpu_alloc((size_t)size);
    }
    if (!p) {
        p = malloc((size_t)size);
    }
    if (!p) {
        return NULL;
    }
    SalPlaceBlock *b = (SalPlaceBlock *)malloc(sizeof(SalPlaceBlock));
    if (!b) {
        free(p);
        return NULL;
    }
    b->ptr = p;
    b->size = size;
    b->place = place;
    SAL_LOCK(g_place_lock);
    b->next = g_place_heaps[place];
    g_place_heaps[place] = b;
    SAL_UNLOCK(g_place_lock);
    return p;
}

static int ptr_in_active_region(const void *p) {
    if (!p) {
        return 0;
    }
    const char *x = (const char *)p;
    for (int pl = 0; pl < SAL_PLACE_N; pl++) {
        if (!g_state.regions[pl].active || !g_state.regions[pl].base) {
            continue;
        }
        const char *b = (const char *)g_state.regions[pl].base;
        const char *e = b + g_state.regions[pl].cap;
        if (x >= b && x < e) {
            return 1;
        }
    }
    return 0;
}

/* Releases a tensor buffer (place heap allocation behind an i64 handle). */
void sal_tensor_free(int64_t handle) {
    if (handle == 0) {
        return;
    }
    sal_place_free((void *)(intptr_t)handle);
}

/* The glue of a tensor in a `List` or an enum payload (its copy is `sal_tensor_clone_val`). */
int64_t sal_tensor_drop_glue(int64_t handle) {
    sal_tensor_free(handle);
    return 0;
}

void sal_place_free(void *p) {
    if (!p) {
        return;
    }
    if (ptr_in_active_region(p)) {
        return;
    }
#ifdef SAL_INSTRUMENT
    /* A tensor of an instrumented build comes from `sal_instrument_malloc` (red zones around
     * it): only the instrumented allocator can release it. A block it only tracks is untracked
     * here and freed below. */
    if (sal_instrument_free_owned(p)) {
        return;
    }
#endif
    SAL_LOCK(g_place_lock);
    for (int pl = 0; pl < SAL_PLACE_N; pl++) {
        SalPlaceBlock **cur = &g_place_heaps[pl];
        while (*cur) {
            if ((*cur)->ptr == p) {
                SalPlaceBlock *dead = *cur;
                *cur = dead->next;
                SAL_UNLOCK(g_place_lock);
                if (dead->place == 1 && sal_gpu_enabled()) {
                    sal_gpu_free(dead->ptr);
                } else {
                    free(dead->ptr);
                }
                free(dead);
                return;
            }
            cur = &(*cur)->next;
        }
    }
    SAL_UNLOCK(g_place_lock);
    free(p);
}

void *sal_place_copy(const void *src, int64_t nbytes, int to_place) {
    to_place = clamp_place(to_place);
    if (nbytes < 0) {
        nbytes = 0;
    }
    void *dst = sal_place_malloc(nbytes, to_place);
    if (!dst) {
        return NULL;
    }
    if (src && nbytes > 0) {
        int from_place = sal_mem_place(src);
        if (to_place == 1 && from_place == 0 && sal_gpu_enabled()) {
            if (sal_gpu_copy_h2d(dst, src, (size_t)nbytes) != 0) {
                sal_place_free(dst);
                return NULL;
            }
        } else if (to_place == 0 && from_place == 1 && sal_gpu_enabled()) {
            if (sal_gpu_copy_d2h(dst, src, (size_t)nbytes) != 0) {
                sal_place_free(dst);
                return NULL;
            }
        } else if (from_place == 1 && to_place == 1 && sal_gpu_enabled()) {
            if (sal_gpu_copy_d2d(dst, src, (size_t)nbytes) != 0) {
                sal_place_free(dst);
                return NULL;
            }
        } else {
            memcpy(dst, src, (size_t)nbytes);
        }
    }
    if (to_place == 1 && sal_gpu_enabled()) {
        sal_gpu_sync();
    }
    return dst;
}

int64_t sal_place_size(const void *p) {
    if (!p) {
        return -1;
    }
    int64_t n = -1;
#ifdef SAL_INSTRUMENT
    /* An instrumented build hands out tensors from its own allocator, not the place heaps. */
    int ipl = 0;
    if (sal_instrument_block_info(p, &n, &ipl)) {
        return n;
    }
    n = -1;
#endif
    SAL_LOCK(g_place_lock);
    for (int pl = 0; pl < SAL_PLACE_N && n < 0; pl++) {
        for (SalPlaceBlock *cur = g_place_heaps[pl]; cur; cur = cur->next) {
            if (cur->ptr == p) {
                n = cur->size;
                break;
            }
        }
    }
    SAL_UNLOCK(g_place_lock);
    return n;
}

void *sal_place_move(void *src, int to_place) {
    if (!src || ptr_in_active_region(src)) {
        return src;
    }
    to_place = clamp_place(to_place);
    int64_t n = -1;
    int from_place = -1;
#ifdef SAL_INSTRUMENT
    /* An instrumented build hands out tensors from its own allocator, not the place heaps. */
    if (!sal_instrument_block_info(src, &n, &from_place)) {
        n = -1;
    }
#endif
    if (n < 0) {
        n = sal_place_size(src);
        from_place = sal_mem_place(src);
    }
    if (n < 0 || from_place == to_place) {
        return src;
    }
    void *dst = sal_place_copy(src, n, to_place);
    if (!dst) {
        sal_panic("out of memory moving a tensor between places");
    }
#ifdef SAL_INSTRUMENT
    sal_instrument_alloc(dst, n, to_place, "access");
#endif
    sal_place_free(src);
    return dst;
}

/* The tensor of a struct that is copied (`clone.<Struct>`): a buffer of its own, on the same
 * place. */
int64_t sal_tensor_clone_val(int64_t handle) {
    void *src = (void *)(intptr_t)handle;
    if (!src) {
        return 0;
    }
    int64_t n = sal_place_size(src);
    if (n < 0) {
        sal_panic("copy of a tensor that does not own its buffer");
    }
    int place = sal_place_of(src);
    void *dst = sal_place_copy(src, n, place);
    if (!dst) {
        sal_panic("out of memory copying a tensor");
    }
#ifdef SAL_INSTRUMENT
    sal_instrument_alloc(dst, n, place, "access");
#endif
    return (int64_t)(intptr_t)dst;
}

/* Mask selection belongs to the base runtime: the Soso SDK and standalone
 * runtime clients also link sal_runtime.c without kernels.c. */
int64_t sal_mask_select_count(const int8_t *mask, int64_t len) {
    int64_t n = 0;
    for (int64_t i = 0; i < len; i++) {
        n += mask[i] != 0;
    }
    return n;
}

/* The elements of `in` (`elem_bytes` each) whose mask is not 0, in order. */
void sal_tensor_select_into(void *out, const void *in, const int8_t *mask, int64_t len, int64_t elem_bytes) {
    char *o = (char *)out;
    const char *p = (const char *)in;
    for (int64_t i = 0; i < len; i++) {
        if (mask[i] != 0) {
            memcpy(o, p + i * elem_bytes, (size_t)elem_bytes);
            o += elem_bytes;
        }
    }
}

/* A numeric column of `where`: a new tensor with the elements that pass the mask. */
int64_t sal_tensor_select(int64_t col, int64_t mask, int64_t len, int64_t elem_bytes) {
    void *src = (void *)(intptr_t)col;
    const int8_t *m = (const int8_t *)(intptr_t)mask;
    sal_where_len(sal_place_size(src) / elem_bytes, len);
    int64_t n = sal_mask_select_count(m, len) * elem_bytes;
    void *dst = sal_place_malloc(n, 0);
    if (!dst) {
        sal_panic("out of memory in `where`");
    }
#ifdef SAL_INSTRUMENT
    sal_instrument_alloc(dst, n, 0, "access");
#endif
    sal_tensor_select_into(dst, src, m, len, elem_bytes);
    return (int64_t)(intptr_t)dst;
}

int sal_place_of(const void *p) {
#ifdef SAL_INSTRUMENT
    int64_t n = 0;
    int ipl = 0;
    if (sal_instrument_block_info(p, &n, &ipl)) {
        return ipl;
    }
#endif
    if (p) {
        const char *x = (const char *)p;
        for (int pl = 0; pl < SAL_PLACE_N; pl++) {
            const char *b = (const char *)g_state.regions[pl].base;
            if (g_state.regions[pl].active && b && x >= b && x < b + g_state.regions[pl].cap) {
                return pl;
            }
        }
    }
    int pl = sal_mem_place(p);
    return pl < 0 ? 0 : pl;
}

void *sal_region_escape(void *p) {
    if (!p) {
        return p;
    }
    const char *x = (const char *)p;
    for (int pl = 0; pl < SAL_PLACE_N; pl++) {
        SalRegion *r = &g_state.regions[pl];
        const char *b = (const char *)r->base;
        if (!r->active || !b || x < b || x >= b + r->cap) {
            continue;
        }
        int64_t off = (int64_t)(x - b);
        for (int i = 0; i < r->nblocks; i++) {
            if (r->blocks[2 * i] != off) {
                continue;
            }
            int64_t n = r->blocks[2 * i + 1];
            void *dst = place_heap_malloc(n, pl);
            if (!dst) {
                sal_panic("out of memory");
            }
            if (pl == 1 && sal_gpu_enabled()) {
                if (sal_gpu_copy_d2d(dst, p, (size_t)n) != 0) {
                    sal_panic("out of memory");
                }
            } else {
                memcpy(dst, p, (size_t)n);
            }
            return dst;
        }
    }
    return p;
}

void sal_on_enter(int64_t place) {
    int p = clamp_place((int)place);
    __atomic_fetch_add(&g_place_launches[p], 1, __ATOMIC_RELAXED);
}

int64_t sal_place_launches(int64_t place) {
    int p = clamp_place((int)place);
    return __atomic_load_n(&g_place_launches[p], __ATOMIC_RELAXED);
}

/* Link gpu_driver with every sal_runtime.c TU (sal_clang, older standard/sal on PATH). */
#include "gpu_driver.c"

/* The SDK of soso builds this file alone: the threads travel in its object. */
#ifdef SAL_SOSO
#include "sal_threads.c"
#endif
