#include <stdint.h>
#include <assert.h>
#include <stdio.h>

void sal_arena_enter(void);
void sal_arena_leave(void);
void *sal_vec_new(void);
int64_t sal_vec_push(void *, int64_t);
int64_t sal_vec_get(void *, int64_t);
void sal_vec_free(void *);
void *sal_map_new(void);
void sal_map_free(void *);
int64_t sal_map_put(void *, const char *, int64_t);
int64_t sal_map_get(void *, const char *);

int main(void) {
    for (int pass = 0; pass < 3; ++pass) {
        char keys[128][16];
        void *heap = sal_vec_new();
        void *heap_map = sal_map_new();
        sal_arena_enter();
        void *local = sal_vec_new();
        void *local_map = sal_map_new();
        for (int i = 0; i < 128; ++i) {
            snprintf(keys[i], sizeof(keys[i]), "key-%d", i);
            assert(sal_map_put(heap_map, keys[i], i + 1) == 0);
            assert(sal_map_put(local_map, keys[i], i + 1) == 0);
            assert(sal_vec_push(heap, i) == 0);
            assert(sal_vec_push(local, i + 1) == 0);
        }
        assert(sal_vec_get(local, 41) == 42);
        assert(sal_map_get(local_map, keys[41]) == 42);
        sal_map_free(local_map);
        sal_vec_free(local);
        sal_arena_leave();
        assert(sal_vec_get(heap, 42) == 42);
        assert(sal_map_get(heap_map, keys[41]) == 42);
        sal_map_free(heap_map);
        sal_vec_free(heap);
    }
    return 0;
}
