/* Threads and synchronisation (SPEC «Hilos»): Thread, Semaphore, Mutex[T], Channel[T]. On
 * linux a translation unit of its own next to sal_runtime.c; on soso sal_runtime.c includes
 * it, so it travels in the SDK's runtime.o. It only uses the runtime's public functions
 * (sal_runtime.h). */
#if !defined(SAL_SOSO) && !defined(_WIN32)
#define _POSIX_C_SOURCE 200809L
#define _DEFAULT_SOURCE
#ifdef __APPLE__
#define _DARWIN_C_SOURCE
#endif
#endif
#include "sal_runtime.h"

/* ---- Platform: a thread that runs `SalThread` and joins, a mutex, a condition variable ---- */
#ifdef SAL_SOSO
#include "soso/platform.h"
#include "soso/sync.h"

typedef SalFutexMutex OsMutex;
typedef SalFutexCond OsCond;
typedef int64_t OsThread;

/* What the main thread's stack may grow to on soso. Its pages are mapped when touched. */
#define SAL_THREAD_STACK ((size_t)8 * 1024 * 1024)

#define os_mutex_init(m) ((m)->state = 0)
#define os_mutex_lock sal_futex_mutex_lock
#define os_mutex_unlock sal_futex_mutex_unlock
#define os_mutex_destroy(m) ((void)(m))
#define os_cond_init(c) ((c)->seq = 0)
#define os_cond_wait sal_futex_cond_wait
#define os_cond_signal(c) sal_futex_cond_wake(c, 1)
#define os_cond_broadcast(c) sal_futex_cond_wake(c, UINT32_MAX)
#define os_cond_destroy(c) ((void)(c))
#elif defined(_WIN32)
#ifndef WIN32_LEAN_AND_MEAN
#define WIN32_LEAN_AND_MEAN
#endif
#include <windows.h>
#include <process.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

typedef SRWLOCK OsMutex;
typedef CONDITION_VARIABLE OsCond;
typedef HANDLE OsThread;

/* Reserve address space for deep recursion; commit stack pages on demand. */
#define SAL_THREAD_STACK ((size_t)64 * 1024 * 1024)

#define os_mutex_init InitializeSRWLock
#define os_mutex_lock AcquireSRWLockExclusive
#define os_mutex_unlock ReleaseSRWLockExclusive
#define os_mutex_destroy(m) ((void)(m))
#define os_cond_init InitializeConditionVariable
static void os_cond_wait(OsCond *c, OsMutex *m) {
    if (!SleepConditionVariableSRW(c, m, INFINITE, 0)) {
        sal_panic("condition variable wait failed");
    }
}
#define os_cond_signal WakeConditionVariable
#define os_cond_broadcast WakeAllConditionVariable
#define os_cond_destroy(c) ((void)(c))
#else
#include <pthread.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

typedef pthread_mutex_t OsMutex;
typedef pthread_cond_t OsCond;
typedef pthread_t OsThread;

/* Same stack as the main thread gets in sal_runtime_init: sal code recurses deeply. */
#define SAL_THREAD_STACK ((size_t)64 * 1024 * 1024)

#define os_mutex_init(m) pthread_mutex_init(m, NULL)
#define os_mutex_lock pthread_mutex_lock
#define os_mutex_unlock pthread_mutex_unlock
#define os_mutex_destroy pthread_mutex_destroy
#define os_cond_init(c) pthread_cond_init(c, NULL)
#define os_cond_wait pthread_cond_wait
#define os_cond_signal pthread_cond_signal
#define os_cond_broadcast pthread_cond_broadcast
#define os_cond_destroy pthread_cond_destroy
#endif

/* ---- Threads and synchronisation (SPEC «Hilos») ----------------------------------------
 * Every handle is an i64. A thread calls a sal function (`i64 @sal_u_f(i64…)`) with up to
 * eight i64 arguments; its result goes into a List[R] the compiler built with R's element
 * glue, so dropping an unjoined thread releases R like any list element. A Mutex[T] keeps
 * its value in a one-element List[T], a Channel[T] its queue in a List[T]. */
enum { SAL_THREAD_MAX_ARGS = 8 };

typedef int64_t (*SalFn0)(void);
typedef int64_t (*SalFn1)(int64_t);
typedef int64_t (*SalFn2)(int64_t, int64_t);
typedef int64_t (*SalFn3)(int64_t, int64_t, int64_t);
typedef int64_t (*SalFn4)(int64_t, int64_t, int64_t, int64_t);
typedef int64_t (*SalFn5)(int64_t, int64_t, int64_t, int64_t, int64_t);
typedef int64_t (*SalFn6)(int64_t, int64_t, int64_t, int64_t, int64_t, int64_t);
typedef int64_t (*SalFn7)(int64_t, int64_t, int64_t, int64_t, int64_t, int64_t, int64_t);
typedef int64_t (*SalFn8)(int64_t, int64_t, int64_t, int64_t, int64_t, int64_t, int64_t,
                          int64_t);

typedef struct {
    OsThread tid;
    int64_t fn;
    int64_t argc;
    int64_t args[SAL_THREAD_MAX_ARGS];
    void *result;
} SalThread;

static int64_t sal_call_n(int64_t fn, int64_t argc, const int64_t *a) {
    void *f = (void *)(uintptr_t)fn;
    switch (argc) {
    case 0: return ((SalFn0)f)();
    case 1: return ((SalFn1)f)(a[0]);
    case 2: return ((SalFn2)f)(a[0], a[1]);
    case 3: return ((SalFn3)f)(a[0], a[1], a[2]);
    case 4: return ((SalFn4)f)(a[0], a[1], a[2], a[3]);
    case 5: return ((SalFn5)f)(a[0], a[1], a[2], a[3], a[4]);
    case 6: return ((SalFn6)f)(a[0], a[1], a[2], a[3], a[4], a[5]);
    case 7: return ((SalFn7)f)(a[0], a[1], a[2], a[3], a[4], a[5], a[6]);
    default: return ((SalFn8)f)(a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7]);
    }
}

static void sal_thread_body(void *vp) {
    SalThread *t = (SalThread *)vp;
    int64_t r = sal_call_n(t->fn, t->argc, t->args);
    sal_list_push(t->result, r);
}

#ifdef SAL_SOSO
static void sal_thread_main(void *vp) {
    sal_thread_state_run(sal_thread_body, vp);
}

static int sal_thread_start(SalThread *t) {
    t->tid = sal_os_thread_spawn(sal_thread_main, t, SAL_THREAD_STACK);
    return t->tid > 0;
}

/* The kernel ends a thread that faults on its own and joins it as any other; the program
 * cannot go on without its result. */
static void sal_thread_wait(SalThread *t) {
    sal_os_thread_join(t->tid);
    if (sal_list_len(t->result) == 0) {
        sal_panic("thread ended before its function returned");
    }
}
#elif defined(_WIN32)
/* Use the CRT thread entry point: SAL threads allocate and call CRT functions. */
static unsigned __stdcall sal_thread_main(void *vp) {
    sal_thread_body(vp);
    return 0;
}

static int sal_thread_start(SalThread *t) {
    uintptr_t handle = _beginthreadex(NULL, (unsigned)SAL_THREAD_STACK,
                                      sal_thread_main, t,
                                      STACK_SIZE_PARAM_IS_A_RESERVATION, NULL);
    t->tid = (HANDLE)handle;
    return handle != 0;
}

static void sal_thread_wait(SalThread *t) {
    if (WaitForSingleObject(t->tid, INFINITE) != WAIT_OBJECT_0) {
        sal_panic("thread join failed");
    }
    if (!CloseHandle(t->tid)) {
        sal_panic("thread handle close failed");
    }
    if (sal_list_len(t->result) == 0) {
        sal_panic("thread ended before its function returned");
    }
}
#else
static void *sal_thread_main(void *vp) {
    sal_thread_body(vp);
    return NULL;
}

static int sal_thread_start(SalThread *t) {
    pthread_attr_t attr;
    pthread_attr_init(&attr);
    pthread_attr_setstacksize(&attr, SAL_THREAD_STACK);
    int rc = pthread_create(&t->tid, &attr, sal_thread_main, t);
    pthread_attr_destroy(&attr);
    return rc == 0;
}

static void sal_thread_wait(SalThread *t) {
    pthread_join(t->tid, NULL);
}
#endif

int64_t sal_thread_spawn(int64_t result, int64_t fn, int64_t argc, int64_t a0, int64_t a1,
                         int64_t a2, int64_t a3, int64_t a4, int64_t a5, int64_t a6,
                         int64_t a7) {
    if (argc < 0 || argc > SAL_THREAD_MAX_ARGS) {
        sal_panic("thread_spawn: too many arguments");
    }
    SalThread *t = (SalThread *)malloc(sizeof(SalThread));
    if (!t) {
        sal_panic("thread_spawn: out of memory");
    }
    t->fn = fn;
    t->argc = argc;
    int64_t a[SAL_THREAD_MAX_ARGS] = {a0, a1, a2, a3, a4, a5, a6, a7};
    memcpy(t->args, a, sizeof(a));
    t->result = (void *)(uintptr_t)result;
    if (!sal_thread_start(t)) {
        sal_panic("thread_spawn: cannot create thread");
    }
    return (int64_t)(uintptr_t)t;
}

/* `t.join()`: waits, moves R out to the caller and releases the handle. */
int64_t sal_thread_join(int64_t h) {
    SalThread *t = (SalThread *)(uintptr_t)h;
    sal_thread_wait(t);
    int64_t r = sal_list_pop(t->result);
    sal_list_free(t->result);
    free(t);
    return r;
}

/* Drop glue of a Thread nobody joined: join, then release R with its glue. */
void sal_thread_free(int64_t h) {
    if (h == 0) {
        return;
    }
    SalThread *t = (SalThread *)(uintptr_t)h;
    sal_thread_wait(t);
    sal_list_free(t->result);
    free(t);
}

typedef struct {
    OsMutex mu;
    OsCond cv;
    int64_t permits;
} SalSemaphore;

int64_t sal_sem_new(int64_t n) {
    if (n < 0) {
        sal_panic("Semaphore.new: negative permits");
    }
    SalSemaphore *s = (SalSemaphore *)malloc(sizeof(SalSemaphore));
    if (!s) {
        sal_panic("Semaphore.new: out of memory");
    }
    os_mutex_init(&s->mu);
    os_cond_init(&s->cv);
    s->permits = n;
    return (int64_t)(uintptr_t)s;
}

int64_t sal_sem_acquire(int64_t h) {
    SalSemaphore *s = (SalSemaphore *)(uintptr_t)h;
    os_mutex_lock(&s->mu);
    while (s->permits == 0) {
        os_cond_wait(&s->cv, &s->mu);
    }
    s->permits--;
    os_mutex_unlock(&s->mu);
    return 0;
}

int64_t sal_sem_try_acquire(int64_t h) {
    SalSemaphore *s = (SalSemaphore *)(uintptr_t)h;
    os_mutex_lock(&s->mu);
    int64_t ok = s->permits > 0;
    if (ok) {
        s->permits--;
    }
    os_mutex_unlock(&s->mu);
    return ok;
}

int64_t sal_sem_release(int64_t h) {
    SalSemaphore *s = (SalSemaphore *)(uintptr_t)h;
    os_mutex_lock(&s->mu);
    if (s->permits == INT64_MAX) {
        os_mutex_unlock(&s->mu);
        sal_panic("Semaphore.release: too many permits");
    }
    s->permits++;
    os_cond_signal(&s->cv);
    os_mutex_unlock(&s->mu);
    return 0;
}

void sal_sem_free(int64_t h) {
    if (h == 0) {
        return;
    }
    SalSemaphore *s = (SalSemaphore *)(uintptr_t)h;
    os_cond_destroy(&s->cv);
    os_mutex_destroy(&s->mu);
    free(s);
}

/* A Mutex[T] keeps its value where a `&mut T` can point at it: a T without a block of its
 * own (Int, Float, Bool, a one-field struct of those) lives in a cell (`sal_cell_*`), which
 * is what a `&mut T` parameter receives; any other T is a handle kept in a one-element
 * List[T], whose glue releases it with the mutex. A `String` (or a one-field struct around
 * one) also goes in that list, and `enter` hands out its slot, which is a cell. */
typedef struct {
    OsMutex mu;
    void *list;
    int64_t cell;
    int slot;
} SalMutex;

static SalMutex *sal_mutex_alloc(void) {
    SalMutex *m = (SalMutex *)malloc(sizeof(SalMutex));
    if (!m) {
        sal_panic("Mutex.new: out of memory");
    }
    os_mutex_init(&m->mu);
    m->list = NULL;
    m->cell = 0;
    m->slot = 0;
    return m;
}

/* `list` holds the value (a heap T). */
int64_t sal_mutex_new(int64_t list) {
    SalMutex *m = sal_mutex_alloc();
    m->list = (void *)(uintptr_t)list;
    return (int64_t)(uintptr_t)m;
}

/* `list` holds a T that a `&mut T` reaches through a cell and that has to be released. */
int64_t sal_mutex_new_slot(int64_t list) {
    SalMutex *m = sal_mutex_alloc();
    m->list = (void *)(uintptr_t)list;
    m->slot = 1;
    return (int64_t)(uintptr_t)m;
}

/* `v` is a T without a block of its own. */
int64_t sal_mutex_new_cell(int64_t v) {
    SalMutex *m = sal_mutex_alloc();
    m->cell = sal_cell_new(v);
    return (int64_t)(uintptr_t)m;
}

/* Locks and hands out the `&mut T`: the cell, or the handle of the value. */
int64_t sal_mutex_enter(int64_t h) {
    SalMutex *m = (SalMutex *)(uintptr_t)h;
    os_mutex_lock(&m->mu);
    if (m->cell) {
        return m->cell;
    }
    return m->slot ? sal_list_slot(m->list, 0) : sal_list_get(m->list, 0);
}

int64_t sal_mutex_leave(int64_t h) {
    SalMutex *m = (SalMutex *)(uintptr_t)h;
    os_mutex_unlock(&m->mu);
    return 0;
}

void sal_mutex_free(int64_t h) {
    if (h == 0) {
        return;
    }
    SalMutex *m = (SalMutex *)(uintptr_t)h;
    if (m->list) {
        sal_list_free(m->list);
    }
    if (m->cell) {
        sal_cell_free(m->cell);
    }
    os_mutex_destroy(&m->mu);
    free(m);
}

typedef struct {
    OsMutex mu;
    OsCond cv;
    void *queue; /* List[T]: pending values, oldest first */
    int closed;
} SalChannel;

int64_t sal_chan_new(int64_t queue) {
    SalChannel *c = (SalChannel *)malloc(sizeof(SalChannel));
    if (!c) {
        sal_panic("Channel.new: out of memory");
    }
    os_mutex_init(&c->mu);
    os_cond_init(&c->cv);
    c->queue = (void *)(uintptr_t)queue;
    c->closed = 0;
    return (int64_t)(uintptr_t)c;
}

/* Moves `v` into the queue. Sending on a closed channel is a panic. */
int64_t sal_chan_send(int64_t h, int64_t v) {
    SalChannel *c = (SalChannel *)(uintptr_t)h;
    os_mutex_lock(&c->mu);
    if (c->closed) {
        os_mutex_unlock(&c->mu);
        sal_panic("Channel.send: channel is closed");
    }
    sal_list_push(c->queue, v);
    os_cond_signal(&c->cv);
    os_mutex_unlock(&c->mu);
    return 0;
}

/* `Option[T]`: waits for a value; None (0) once the channel is closed and empty. */
int64_t sal_chan_recv(int64_t h) {
    SalChannel *c = (SalChannel *)(uintptr_t)h;
    os_mutex_lock(&c->mu);
    void *q = c->queue;
    while (sal_list_len(q) == 0 && !c->closed) {
        os_cond_wait(&c->cv, &c->mu);
    }
    if (sal_list_len(q) == 0) {
        os_mutex_unlock(&c->mu);
        return 0;
    }
    int64_t raw = sal_list_take_front(q);
    int is_str = (int)sal_list_holds_strings(q);
    os_mutex_unlock(&c->mu);
    /* Same Some box as sal_dict_get. */
    int64_t some = sal_enum_new(2, 1);
    if (is_str) {
        int64_t *box = (int64_t *)(intptr_t)some;
        box[0] = 2 | ((int64_t)1 << 8);
    }
    sal_enum_set(some, 0, raw);
    return some;
}

int64_t sal_chan_close(int64_t h) {
    SalChannel *c = (SalChannel *)(uintptr_t)h;
    os_mutex_lock(&c->mu);
    c->closed = 1;
    os_cond_broadcast(&c->cv);
    os_mutex_unlock(&c->mu);
    return 0;
}

void sal_chan_free(int64_t h) {
    if (h == 0) {
        return;
    }
    SalChannel *c = (SalChannel *)(uintptr_t)h;
    sal_list_free(c->queue);
    os_cond_destroy(&c->cv);
    os_mutex_destroy(&c->mu);
    free(c);
}
