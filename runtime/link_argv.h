/* SPDX-License-Identifier: Apache-2.0 WITH LLVM-exception
 * Selfhost's existing link_objs(String, String) ABI can carry a vector without
 * adding a builtin: SALARGV1:<byte length>:<bytes>... . No separators inside
 * arguments are interpreted. A bare prefix denotes an empty vector.
 * The legacy whitespace/shell representation is still accepted separately. */
#ifndef SAL_LINK_ARGV_H
#define SAL_LINK_ARGV_H
#include <stdlib.h>
#include <stdint.h>
#include <string.h>

#define SAL_LINK_ARGV_PREFIX "SALARGV1:"
static inline int sal_link_argv_encoded(const char *text) {
    return text && strncmp(text, SAL_LINK_ARGV_PREFIX, sizeof(SAL_LINK_ARGV_PREFIX)-1) == 0;
}
static inline void sal_link_argv_free(char **args, size_t count) {
    if (!args) return;
    for (size_t i = 0; i < count; ++i) free(args[i]);
    free(args);
}
/* Decode completely before launching anything. Reject malformed lengths,
 * zero-length object paths, and truncation. NULL means a decoding failure. */
static inline char **sal_link_argv_decode(const char *text, size_t *count) {
    *count = 0;
    if (!sal_link_argv_encoded(text)) return NULL;
    const char *p = text + sizeof(SAL_LINK_ARGV_PREFIX)-1;
    size_t left = strlen(p), cap = 8;
    char **args = calloc(cap, sizeof(*args));
    if (!args) return NULL;
    while (left) {
        size_t n = 0;
        if (*p < '1' || *p > '9') goto fail;
        while (left && *p >= '0' && *p <= '9') {
            unsigned d = (unsigned)(*p - '0');
            if (n > (SIZE_MAX - d) / 10) goto fail;
            n = n * 10 + d;
            ++p; --left;
        }
        if (!left || *p != ':') goto fail;
        ++p; --left;
        if (n > left || n == SIZE_MAX) goto fail;
        if (*count == cap) {
            if (cap > SIZE_MAX / sizeof(*args) / 2) goto fail;
            size_t next = cap * 2;
            char **grown = realloc(args, next * sizeof(*args));
            if (!grown) goto fail;
            args = grown; cap = next;
        }
        char *arg = malloc(n + 1);
        if (!arg) goto fail;
        memcpy(arg, p, n);
        arg[n] = 0;
        args[(*count)++] = arg;
        p += n; left -= n;
    }
    return args;
fail:
    sal_link_argv_free(args, *count);
    *count = 0;
    return NULL;
}
#endif
