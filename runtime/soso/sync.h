#ifndef SAL_SOSO_SYNC_H
#define SAL_SOSO_SYNC_H
/* Mutex and condition variable over the soso futex (SPEC «Hilos»). All-zero is the unlocked
 * mutex and the empty condition variable, and neither owns memory. */
#include "platform.h"

/* 0: free, 1: taken, 2: taken and somebody may be asleep. */
typedef struct {
    uint32_t state;
} SalFutexMutex;

/* Counts the wake-ups: a waiter only sleeps while the count it read with the mutex taken is
 * still the current one, so it does not miss one sent in between. */
typedef struct {
    uint32_t seq;
} SalFutexCond;

static inline void sal_futex_mutex_lock(SalFutexMutex *m) {
    uint32_t seen = 0;
    if (__atomic_compare_exchange_n(&m->state, &seen, 1, 0, __ATOMIC_ACQUIRE, __ATOMIC_RELAXED)) {
        return;
    }
    /* From here the owner has to wake us, so the mutex is taken as 2. */
    while (__atomic_exchange_n(&m->state, 2, __ATOMIC_ACQUIRE) != 0) {
        sal_os_futex_wait(&m->state, 2);
    }
}

static inline void sal_futex_mutex_unlock(SalFutexMutex *m) {
    if (__atomic_exchange_n(&m->state, 0, __ATOMIC_RELEASE) == 2) {
        sal_os_futex_wake(&m->state, 1);
    }
}

/* Called with `m` taken. It may return early: the caller checks its condition again. */
static inline void sal_futex_cond_wait(SalFutexCond *c, SalFutexMutex *m) {
    uint32_t seen = __atomic_load_n(&c->seq, __ATOMIC_RELAXED);
    sal_futex_mutex_unlock(m);
    sal_os_futex_wait(&c->seq, seen);
    sal_futex_mutex_lock(m);
}

static inline void sal_futex_cond_wake(SalFutexCond *c, uint32_t n) {
    __atomic_fetch_add(&c->seq, 1, __ATOMIC_RELAXED);
    sal_os_futex_wake(&c->seq, n);
}

#endif
