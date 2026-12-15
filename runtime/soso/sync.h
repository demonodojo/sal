#ifndef SAL_SOSO_SYNC_H
#define SAL_SOSO_SYNC_H
/* Mutex over the soso futex (SPEC «Hilos»). All-zero is the unlocked mutex, and it owns no
 * memory. */
#include "platform.h"

/* 0: free, 1: taken, 2: taken and somebody may be asleep. */
typedef struct {
    uint32_t state;
} SalFutexMutex;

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

#endif
