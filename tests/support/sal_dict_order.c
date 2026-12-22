/* Dict insertion order (SPEC «Tipos», `Dict`) in the runtime itself, so that the soso build
 * (`SAL_SOSO`) is checked too. The exit code says which check failed. */
#include "../../runtime/sal_runtime.h"

#include <string.h>

enum { KEY_INT = 0, KEY_STR = 3, VAL_INT = 0 };

/* 1 if the Int keys of `d` are exactly `want[0..n]`, in that order. */
static int int_keys_are(void *d, const int64_t *want, int64_t n) {
    void *ks = sal_dict_keys(d);
    int ok = sal_list_len(ks) == n;
    for (int64_t i = 0; ok && i < n; i++) {
        ok = sal_list_get(ks, i) == want[i];
    }
    sal_list_free(ks);
    return ok;
}

/* 1 if the String keys of `d` are the characters of `want`, in that order. */
static int str_keys_are(void *d, const char *want) {
    void *ks = sal_dict_keys(d);
    int64_t n = (int64_t)strlen(want);
    int ok = sal_list_len(ks) == n;
    for (int64_t i = 0; ok && i < n; i++) {
        const char *k = (const char *)(intptr_t)sal_list_get(ks, i);
        ok = k[0] == want[i] && k[1] == 0;
    }
    sal_list_free(ks);
    return ok;
}

/* Puts the one-character String key `c` with `v`; the dict keeps its own copy of the key. */
static void put_str(void *d, char c, int64_t v) {
    char *k = sal_char_to_str(c);
    sal_dict_put(d, k, v);
    sal_free(k);
}

static void remove_str(void *d, char c) {
    char *k = sal_char_to_str(c);
    sal_dict_remove(d, k);
    sal_free(k);
}

int main(int argc, const char **argv) {
    sal_runtime_init(argc, argv);

    /* Insertion, replacement in place, removal and reinsertion at the end. */
    void *d = sal_dict_new(KEY_STR, VAL_INT);
    put_str(d, 'c', 1);
    put_str(d, 'a', 2);
    put_str(d, 'b', 3);
    if (!str_keys_are(d, "cab")) {
        return 1;
    }
    put_str(d, 'c', 9);
    if (!str_keys_are(d, "cab")) {
        return 2;
    }
    remove_str(d, 'c');
    put_str(d, 'c', 4);
    if (!str_keys_are(d, "abc")) {
        return 3;
    }
    void *e = (void *)(intptr_t)sal_dict_clone_val((int64_t)(intptr_t)d);
    if (!str_keys_are(e, "abc")) {
        return 4;
    }
    sal_dict_clear_entries(d);
    put_str(d, 'b', 1);
    put_str(d, 'a', 2);
    if (!str_keys_are(d, "ba") || !str_keys_are(e, "abc")) {
        return 5;
    }
    sal_dict_free(d);
    sal_dict_free(e);

    /* Enough removals to compact the order several times, across table resizes. */
    enum { N = 3000 };
    static int64_t want[N];
    void *m = sal_dict_new(KEY_INT, VAL_INT);
    for (int64_t k = N - 1; k >= 0; k--) {
        sal_dict_put(m, (const char *)(intptr_t)k, k * 2);
    }
    for (int64_t k = 0; k < N; k++) {
        if (k % 3 != 0) {
            sal_dict_remove(m, (const char *)(intptr_t)k);
        }
    }
    sal_dict_put(m, (const char *)(intptr_t)1, 2);
    sal_dict_put(m, (const char *)(intptr_t)2, 4);
    int64_t n = 0;
    for (int64_t k = N - 1; k >= 0; k--) {
        if (k % 3 == 0) {
            want[n++] = k;
        }
    }
    want[n++] = 1;
    want[n++] = 2;
    if (sal_dict_len(m) != n || !int_keys_are(m, want, n)) {
        return 6;
    }
    void *vs = sal_dict_values(m);
    for (int64_t i = 0; i < n; i++) {
        if (sal_list_get(vs, i) != want[i] * 2) {
            return 7;
        }
    }
    sal_list_free(vs);
    /* Remove all but the last two, then put one back: it goes after them. */
    for (int64_t i = 0; i + 2 < n; i++) {
        sal_dict_remove(m, (const char *)(intptr_t)want[i]);
    }
    sal_dict_put(m, (const char *)(intptr_t)want[0], 0);
    int64_t tail[3] = {1, 2, want[0]};
    if (!int_keys_are(m, tail, 3)) {
        return 8;
    }
    sal_dict_free(m);
    return 0;
}
