/* Cache mechanics, isolated from the real per-user runtime cache.
 * Compile with clang -std=c11 -Wall -Wextra tests/platform/linux_runtime_cache.c.
 */
#define _POSIX_C_SOURCE 200809L
#define _DEFAULT_SOURCE
#include <assert.h>
#include <errno.h>
#include <limits.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

static int runs;
static char *sal_posix_cc(void) { return "/bin/true"; }
static char *sal_posix_join(const char *a, const char *b) {
    size_t n = strlen(a) + strlen(b) + 2;
    char *p = malloc(n);
    assert(p);
    snprintf(p, n, "%s/%s", a, b);
    return p;
}
static void put(const char *p, const char *s) {
    FILE *f = fopen(p, "wb");
    assert(f && fputs(s, f) >= 0);
    assert(fclose(f) == 0);
}
static int sal_posix_run(char *const *argv) {
    /* Substitute a compiler only to count cache misses and model output.
     * The cache implementation itself is the production implementation. */
    ++runs;
    assert(!strcmp(argv[1], "-c") && !strcmp(argv[8], "-o") && argv[10] == NULL);
    assert(access(argv[7], R_OK) == 0);
    put(argv[9], "object");
    return 0;
}
static int find_runtime_dir(char *p, size_t n) {
    (void)p; (void)n; return 1;
}
static int sal_posix_link_vector(char *const *objects, size_t count, const char *out) {
    (void)objects; (void)count; (void)out; return 1;
}
#include "../../runtime/posix_cache.inc"

static void release(char *objs[5]) {
    for (size_t i = 0; i < 5; ++i) {
        free(objs[i]); objs[i] = NULL;
    }
}
int main(void) {
    char temp[] = "/tmp/sal cache test-XXXXXX";
    assert(mkdtemp(temp));
    char *runtime = sal_posix_join(temp, "runtime & space");
    char *cache = sal_posix_join(temp, "objects");
    assert(mkdir(runtime, 0700) == 0);
    char *sub = sal_posix_join(runtime, "soso");
    assert(mkdir(sub, 0700) == 0);
    const char *names[] = {"sal_runtime.c", "soso/linux_host_syscall.c",
        "kernels.c", "instrument.c", "sal_threads.c", "header.h"};
    char *files[6];
    for (size_t i = 0; i < 6; ++i) {
        files[i] = sal_posix_join(runtime, names[i]);
        put(files[i], "a");
    }
    char *objs[5] = {0}, *first[5], *second[5];
    assert(sal_rt_cached_objects_in(runtime, cache, objs) == 0 && runs == 5);
    for (size_t i = 0; i < 5; ++i) first[i] = strdup(objs[i]);
    release(objs);
    assert(sal_rt_cached_objects_in(runtime, cache, objs) == 0 && runs == 5);
    for (size_t i = 0; i < 5; ++i) assert(!strcmp(first[i], objs[i]));
    release(objs);
    /* Change only a header, preserving length: every old object is invalid. */
    put(files[5], "b");
    assert(sal_rt_cached_objects_in(runtime, cache, objs) == 0 && runs == 10);
    for (size_t i = 0; i < 5; ++i) {
        assert(strcmp(first[i], objs[i]));
        second[i] = strdup(objs[i]);
    }
    release(objs);
    /* Reject a cache directory that other users could modify. */
    assert(chmod(cache, 0777) == 0);
    assert(sal_rt_cached_objects_in(runtime, cache, objs) != 0 && runs == 10);
    release(objs);
    assert(chmod(cache, 0700) == 0);
    /* No shell interpretation, no deletion of caller-owned sources. */
    for (size_t i = 0; i < 5; ++i) {
        assert(unlink(first[i]) == 0 && unlink(second[i]) == 0);
        free(first[i]); free(second[i]);
    }
    for (size_t i = 0; i < 6; ++i) {
        assert(unlink(files[i]) == 0);
        free(files[i]);
    }
    assert(rmdir(sub) == 0 && rmdir(runtime) == 0 && rmdir(cache) == 0 && rmdir(temp) == 0);
    free(sub); free(runtime); free(cache);
    return 0;
}
