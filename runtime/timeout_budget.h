/* SPDX-License-Identifier: Apache-2.0 WITH LLVM-exception
 * Preserve SAL's signed 64-bit timeout across narrower OS wait APIs.
 * Negative denotes infinity. Elapsed is a monotonic millisecond delta. */
#ifndef SAL_TIMEOUT_BUDGET_H
#define SAL_TIMEOUT_BUDGET_H
#include <stdint.h>
#include <limits.h>

static inline int64_t sal_timeout_remaining(int64_t timeout, uint64_t elapsed) {
    if (timeout < 0) return -1;
    return elapsed >= (uint64_t)timeout ? 0 : timeout - (int64_t)elapsed;
}

static inline int sal_timeout_chunk(int64_t remaining) {
    return remaining < 0 ? -1 : remaining > INT_MAX ? INT_MAX : (int)remaining;
}
#endif
