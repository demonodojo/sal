/* SPDX-License-Identifier: Apache-2.0 WITH LLVM-exception
 * Allocation alignment arithmetic must use size_t throughout (LP64/LLP64).
 */
#ifndef SAL_ALLOC_SIZE_H
#define SAL_ALLOC_SIZE_H
#include <stddef.h>
#include <stdint.h>

static inline int sal_alloc_round16(size_t n, size_t *rounded) {
    if (!n) n = 1;
    if (n > SIZE_MAX - (size_t)15) return 0;
    *rounded = (n + (size_t)15) & ~(size_t)15;
    return 1;
}

static inline int sal_alloc_fits(size_t used, size_t n, size_t cap) {
    return used <= cap && n <= cap - used;
}
#endif
