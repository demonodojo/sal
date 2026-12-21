#include <stdint.h>
#include <assert.h>

void sal_arena_enter(void);
void sal_arena_leave(void);
void *sal_vec_new(void);
int64_t sal_vec_push(void *, int64_t);
int64_t sal_vec_get(void *, int64_t);
void sal_vec_free(void *);

int main(void) {
    for (int pass = 0; pass < 3; ++pass) {
        void *heap = sal_vec_new();
        sal_arena_enter();
        void *local = sal_vec_new();
        for (int i = 0; i < 128; ++i) {
            assert(sal_vec_push(heap, i) == 0);
            assert(sal_vec_push(local, i + 1) == 0);
        }
        assert(sal_vec_get(local, 41) == 42);
        sal_vec_free(local);
        sal_arena_leave();
        assert(sal_vec_get(heap, 42) == 42);
        sal_vec_free(heap);
    }
    return 0;
}
