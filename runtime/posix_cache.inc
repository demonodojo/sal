/* SPDX-License-Identifier: Apache-2.0 WITH LLVM-exception
 * Linux selfhost runtime object cache. Included after sal_posix_run/join/cc.
 * Use individual argv entries, a private per-user directory and atomic
 * publication. If the cache cannot be used, compile directly instead.
 */
#include <dirent.h>

static void sal_cache_hash(uint64_t *key, const void *data, size_t n) {
    const unsigned char *p = data;
    for (size_t i = 0; i < n; ++i) {
        *key ^= p[i];
        *key *= UINT64_C(1099511628211);
    }
}

static void sal_cache_text(uint64_t *key, const char *s) {
    if (!s) s = "";
    sal_cache_hash(key, s, strlen(s) + 1);
}

/* Include headers and .inc files, not just the five translation units.
 * Sorted traversal makes the fingerprint independent of readdir ordering.
 * Unusual file types/symlinks make this tree ineligible for caching. */
static int sal_cache_tree(uint64_t *key, const char *path) {
    struct stat st;
    if (lstat(path, &st) != 0) return 1;
    sal_cache_text(key, path);
    if (S_ISDIR(st.st_mode)) {
        struct dirent **entries = NULL;
        int n = scandir(path, &entries, NULL, alphasort);
        if (n < 0) return 1;
        int rc = 0;
        for (int i = 0; i < n; ++i) {
            const char *name = entries[i]->d_name;
            if (!rc && strcmp(name, ".") && strcmp(name, "..")) {
                char *child = sal_posix_join(path, name);
                rc = !child || sal_cache_tree(key, child);
                free(child);
            }
            free(entries[i]);
        }
        free(entries);
        return rc;
    }
    if (!S_ISREG(st.st_mode)) return 1;
    FILE *f = fopen(path, "rb");
    if (!f) return 1;
    unsigned char buf[8192];
    size_t n;
    while ((n = fread(buf, 1, sizeof(buf), f)) != 0)
        sal_cache_hash(key, buf, n);
    int rc = ferror(f);
    fclose(f);
    return rc;
}

/* Include compiler identity as well as environment affecting header search.
 * If the selected compiler cannot be resolved, let direct compilation
 * produce the diagnostic rather than trusting an unrelated cached object. */
static int sal_cache_compiler(uint64_t *key, const char *cc) {
    char *resolved = NULL;
    if (strchr(cc, '/')) {
        resolved = realpath(cc, NULL);
    } else {
        const char *path = getenv("PATH");
        if (!path) return 1;
        const char *p = path;
        for (;;) {
            const char *end = strchr(p, ':');
            size_t n = end ? (size_t)(end - p) : strlen(p);
            if (n < SIZE_MAX - 1) {
                char *dir = n ? strndup(p, n) : strdup(".");
                char *candidate = dir ? sal_posix_join(dir, cc) : NULL;
                free(dir);
                if (candidate && access(candidate, X_OK) == 0)
                    resolved = realpath(candidate, NULL);
                free(candidate);
            }
            if (resolved || !end) break;
            p = end + 1;
        }
    }
    if (!resolved) return 1;
    struct stat st;
    if (stat(resolved, &st) != 0 || !S_ISREG(st.st_mode)) {
        free(resolved);
        return 1;
    }
    sal_cache_text(key, resolved);
    sal_cache_hash(key, &st.st_dev, sizeof(st.st_dev));
    sal_cache_hash(key, &st.st_ino, sizeof(st.st_ino));
    sal_cache_hash(key, &st.st_size, sizeof(st.st_size));
    sal_cache_hash(key, &st.st_mtim.tv_sec, sizeof(st.st_mtim.tv_sec));
    sal_cache_hash(key, &st.st_mtim.tv_nsec, sizeof(st.st_mtim.tv_nsec));
    free(resolved);
    return 0;
}

static int sal_cache_key(const char *rdir, uint64_t *key) {
    *key = UINT64_C(14695981039346656037);
    sal_cache_text(key, "sal-runtime-linux-cache-v2 -O0 -g -w");
    const char *vars[] = {"PATH", "CPATH", "C_INCLUDE_PATH", "CPLUS_INCLUDE_PATH",
        "GCC_EXEC_PREFIX", "COMPILER_PATH", "SDKROOT", "SOURCE_DATE_EPOCH"};
    for (size_t i = 0; i < sizeof(vars)/sizeof(*vars); ++i) {
        sal_cache_text(key, vars[i]);
        sal_cache_text(key, getenv(vars[i]));
    }
    return sal_cache_compiler(key, sal_posix_cc()) || sal_cache_tree(key, rdir);
}

static int sal_cache_regular(const char *path) {
    struct stat st;
    return lstat(path, &st) == 0 && S_ISREG(st.st_mode) &&
        st.st_uid == getuid() && !(st.st_mode & 0022) && st.st_size > 0;
}

/* Return 0 with all five object paths owned by caller. On cache failure
 * leave the caller able to fall back to the normal direct linker path. */
static int sal_rt_cached_objects_in(const char *rdir, const char *dir, char *objs[5]) {
    const char *names[] = {"sal_runtime.c", "soso/linux_host_syscall.c",
        "kernels.c", "instrument.c", "sal_threads.c"};
    if (mkdir(dir, 0700) && errno != EEXIST) return 1;
    struct stat st;
    if (lstat(dir, &st) || !S_ISDIR(st.st_mode) || st.st_uid != getuid() ||
        (st.st_mode & 0077)) return 1;
    uint64_t key;
    if (sal_cache_key(rdir, &key)) return 1;
    for (size_t i = 0; i < 5; ++i) {
        char name[64];
        snprintf(name, sizeof(name), "%016llx-%zu.o", (unsigned long long)key, i);
        objs[i] = sal_posix_join(dir, name);
        if (!objs[i]) return 1;
        if (sal_cache_regular(objs[i])) continue;
        char *source = sal_posix_join(rdir, names[i]);
        char *tmp = sal_posix_join(dir, "pending-XXXXXX");
        if (!source || !tmp) {
            free(source); free(tmp); return 1;
        }
        int fd = mkstemp(tmp);
        int rc = 1;
        if (fd >= 0) {
            close(fd);
            char *argv[] = {sal_posix_cc(), "-c", "-O0", "-g", "-w",
                "-I", (char *)rdir, source, "-o", tmp, NULL};
            rc = sal_posix_run(argv);
            if (!rc && !sal_cache_regular(tmp)) rc = 1;
            /* Do not publish under the old fingerprint if the source tree
             * changed while compiling. The next invocation will retry. */
            uint64_t after;
            if (!rc && (sal_cache_key(rdir, &after) || after != key)) rc = 1;
            if (!rc && rename(tmp, objs[i])) rc = 1;
            unlink(tmp);
        }
        free(tmp); free(source);
        if (rc) return 1;
    }
    return 0;
}

static int sal_rt_cached_objects(const char *rdir, char *objs[5]) {
    char dir[96];
    snprintf(dir, sizeof(dir), "/tmp/sal-rt-cache-v2-%lu", (unsigned long)getuid());
    return sal_rt_cached_objects_in(rdir, dir, objs);
}

static int sal_linux_link_cached(const char *source, const char *out) {
    char rdir[PATH_MAX];
    if (find_runtime_dir(rdir, sizeof(rdir))) return 1;
    char *objects[5] = {0};
    int rc = sal_rt_cached_objects(rdir, objects);
    if (!rc) {
        char *argv[] = {sal_posix_cc(), "-O0", "-g", "-w", "-I", rdir,
            (char *)source, objects[0], objects[1], objects[2], objects[3],
            objects[4], "-o", (char *)out, "-lm", "-pthread", NULL};
        rc = sal_posix_run(argv);
    } else {
        char *argv[] = {(char *)source};
        rc = sal_posix_link_vector(argv, 1, out);
    }
    for (size_t i = 0; i < 5; ++i) free(objects[i]);
    return rc;
}
