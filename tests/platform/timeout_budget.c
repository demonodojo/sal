/* Exercise timeout arithmetic without sleeping for days. */
#include "../../runtime/timeout_budget.h"
#include <assert.h>
int main(void) {
    assert(sal_timeout_remaining(-1, UINT64_MAX) == -1);
    assert(sal_timeout_remaining(0, 0) == 0);
    assert(sal_timeout_remaining(20, 19) == 1);
    assert(sal_timeout_remaining(20, 21) == 0);
    assert(sal_timeout_remaining(INT64_MAX, UINT64_MAX) == 0);
    assert(sal_timeout_remaining(INT64_MAX, INT_MAX) == INT64_MAX - INT_MAX);
    assert(sal_timeout_chunk(-1) == -1);
    assert(sal_timeout_chunk(0) == 0);
    assert(sal_timeout_chunk(INT64_MAX) == INT_MAX);
    assert(sal_timeout_chunk(17) == 17);
    return 0;
}
