/* SPDX-License-Identifier: Apache-2.0 WITH LLVM-exception
 * Darwin supports close-on-exec by default for the whole child. Explicitly
 * inherit standard streams not replaced by file actions. This avoids
 * races between creation/fcntl in other threads and a native spawn.
 */
#ifndef SAL_POSIX_SPAWN_ISOLATION_H
#define SAL_POSIX_SPAWN_ISOLATION_H
#include <spawn.h>
#include <fcntl.h>
#include <errno.h>

static inline int sal_spawn_isolated(pid_t *pid, const char *path,
        posix_spawn_file_actions_t *actions, unsigned inherit,
        char *const argv[], char *const env[]) {
#ifdef __APPLE__
    posix_spawnattr_t attr;
    int rc = posix_spawnattr_init(&attr);
    if (rc) return rc;
    rc = posix_spawnattr_setflags(&attr, POSIX_SPAWN_CLOEXEC_DEFAULT);
    for (int i = 0; !rc && i < 3; ++i) {
        if (!(inherit & (1u << i))) continue;
        if (fcntl(i, F_GETFD) < 0 && errno == EBADF) continue;
        rc = posix_spawn_file_actions_addinherit_np(actions, i);
    }
    if (!rc) rc = posix_spawnp(pid, path, actions, &attr, argv, env);
    posix_spawnattr_destroy(&attr);
    return rc;
#else
    (void)inherit;
    return posix_spawnp(pid, path, actions, NULL, argv, env);
#endif
}
#endif
