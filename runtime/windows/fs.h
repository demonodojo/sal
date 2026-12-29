/* SPDX-License-Identifier: Apache-2.0 WITH LLVM-exception
 * Windows filesystem boundary: SAL paths are UTF-8, Windows paths are UTF-16.
 * Keep CRT allocation and FILE ownership on the same side of the boundary. */
#ifndef SAL_WINDOWS_FS_H
#define SAL_WINDOWS_FS_H
#ifndef WIN32_LEAN_AND_MEAN
#define WIN32_LEAN_AND_MEAN
#endif
#include <windows.h>
#include <stdio.h>
#include <stdlib.h>
#include <stdint.h>
#include <errno.h>
#include <io.h>
#include <wchar.h>

static inline wchar_t *sal_win_wide(const char *text) {
    if (!text) {
        errno = EINVAL;
        return NULL;
    }
    int n = MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS, text, -1, NULL, 0);
    if (!n) {
        errno = EILSEQ;
        return NULL;
    }
    if ((size_t)n > SIZE_MAX / sizeof(wchar_t)) {
        errno = ENOMEM;
        return NULL;
    }
    wchar_t *wide = (wchar_t *)malloc((size_t)n * sizeof(wchar_t));
    if (!wide) {
        errno = ENOMEM;
        return NULL;
    }
    if (!MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS, text, -1, wide, n)) {
        free(wide);
        errno = EILSEQ;
        return NULL;
    }
    return wide;
}

static inline FILE *sal_win_fopen(const char *path, const char *mode) {
    wchar_t *p = sal_win_wide(path);
    if (!p) return NULL;
    wchar_t *m = sal_win_wide(mode);
    if (!m) {
        free(p);
        return NULL;
    }
    FILE *f = _wfopen(p, m);
    int err = errno;
    free(p);
    free(m);
    errno = err;
    return f;
}

static inline int sal_win_access_read(const char *path) {
    wchar_t *p = sal_win_wide(path);
    if (!p) return -1;
    int rc = _waccess(p, 4);
    int err = errno;
    free(p);
    errno = err;
    return rc;
}

/* Given an absolute path, recurse only if Windows reports a missing parent.
 * A pre-existing file is never accepted as a directory. */
static inline int sal_win_mkdir_absolute(wchar_t *path) {
    if (CreateDirectoryW(path, NULL)) return 0;
    DWORD error = GetLastError();
    if (error == ERROR_ALREADY_EXISTS || error == ERROR_ACCESS_DENIED) {
        DWORD attrs = GetFileAttributesW(path);
        if (attrs != INVALID_FILE_ATTRIBUTES && (attrs & FILE_ATTRIBUTE_DIRECTORY)) return 0;
    }
    if (error != ERROR_PATH_NOT_FOUND) return 1;
    wchar_t *slash = wcsrchr(path, L'\\');
    if (!slash || slash == path || (slash > path && slash[-1] == L':')) return 1;
    *slash = L'\0';
    int rc = sal_win_mkdir_absolute(path);
    *slash = L'\\';
    if (rc) return rc;
    if (CreateDirectoryW(path, NULL)) return 0;
    DWORD attrs = GetFileAttributesW(path);
    return attrs == INVALID_FILE_ATTRIBUTES || !(attrs & FILE_ATTRIBUTE_DIRECTORY);
}

static inline int sal_win_mkdir_p(const char *path) {
    wchar_t *wide = sal_win_wide(path);
    if (!wide) return 1;
    DWORD cap = GetFullPathNameW(wide, 0, NULL, NULL);
    if (!cap || (size_t)cap > SIZE_MAX / sizeof(wchar_t)) {
        free(wide);
        return 1;
    }
    wchar_t *absolute = (wchar_t *)malloc((size_t)cap * sizeof(wchar_t));
    if (!absolute) {
        free(wide);
        return 1;
    }
    DWORD n = GetFullPathNameW(wide, cap, absolute, NULL);
    free(wide);
    if (!n || n >= cap) {
        free(absolute);
        return 1;
    }
    /* FullPath normalizes relative components. Trim trailing separators
     * except the drive root, so recursion always shortens the path. */
    while (n > 1 && absolute[n - 1] == L'\\' && absolute[n - 2] != L':') {
        absolute[--n] = L'\0';
    }
    DWORD attrs = GetFileAttributesW(absolute);
    int rc = attrs != INVALID_FILE_ATTRIBUTES && (attrs & FILE_ATTRIBUTE_DIRECTORY)
        ? 0 : sal_win_mkdir_absolute(absolute);
    free(absolute);
    return rc;
}
#endif
