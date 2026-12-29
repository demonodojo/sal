/* Portable decoder unit test: clang tests/platform/link_argv.c -o link_argv */
#include "../../runtime/link_argv.h"
#include <assert.h>

int main(void) {
    size_t n;
    char **v = sal_link_argv_decode("SALARGV1:7:a b.o.x5:a;$.o4:\xc3\xb1.o", &n);
    assert(v && n == 3);
    assert(!strcmp(v[0], "a b.o.x"));
    assert(!strcmp(v[1], "a;$.o"));
    assert(!strcmp(v[2], "\xc3\xb1.o"));
    sal_link_argv_free(v, n);
    v = sal_link_argv_decode("SALARGV1:", &n);
    assert(v && n == 0);
    sal_link_argv_free(v, n);
    const char *bad[] = {"abc", "SALARGV1:0:", "SALARGV1:3:ab",
        "SALARGV1:999999999999999999999999999999:x", "SALARGV1:2xx",
        "SALARGV1:1:a1:"};
    for (size_t i = 0; i < sizeof(bad)/sizeof(*bad); ++i) {
        assert(!sal_link_argv_decode(bad[i], &n) && n == 0);
    }
    return 0;
}
