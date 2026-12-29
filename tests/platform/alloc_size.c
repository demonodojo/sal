/* Portable arithmetic regression; no multi-GiB allocations are made. */
#include "../../runtime/alloc_size.h"
#include <assert.h>

int main(void) {
    size_t n = 0;
    assert(sal_alloc_round16(0, &n) && n == 16);
    assert(sal_alloc_round16(1, &n) && n == 16);
    assert(sal_alloc_round16(16, &n) && n == 16);
    assert(sal_alloc_round16(17, &n) && n == 32);
#if SIZE_MAX > UINT32_MAX
    const size_t four_gib = (size_t)UINT64_C(4294967296);
    assert(sal_alloc_round16(four_gib, &n) && n == four_gib);
    assert(sal_alloc_round16(four_gib + 1, &n) && n == four_gib + 16);
    assert(sal_alloc_round16(four_gib - 1, &n) && n == four_gib);
#endif
    assert(sal_alloc_round16(SIZE_MAX - 15, &n) && n == SIZE_MAX - 15);
    assert(!sal_alloc_round16(SIZE_MAX - 14, &n));
    assert(!sal_alloc_round16(SIZE_MAX, &n));
    assert(sal_alloc_fits(16, 16, 32));
    assert(!sal_alloc_fits(16, 17, 32));
    assert(!sal_alloc_fits(33, 0, 32));
    assert(!sal_alloc_fits(SIZE_MAX - 7, 16, SIZE_MAX));
    assert(sal_alloc_fits(SIZE_MAX - 7, 7, SIZE_MAX));
    return 0;
}
