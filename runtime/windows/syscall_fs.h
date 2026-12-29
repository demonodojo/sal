/* SPDX-License-Identifier: Apache-2.0 WITH LLVM-exception
 * Windows implementation of the file/directory part of std/io/abi.sal.
 * Included by the single host_syscall translation unit. */
#ifndef SAL_WINDOWS_SYSCALL_FS_H
#define SAL_WINDOWS_SYSCALL_FS_H
#include "fd.h"
#include "fs.h"
#include "error.h"
#include <string.h>

typedef struct {
    uint64_t ino, size, mtime;
    uint8_t file_type, pad[7];
} SalWinStat;
typedef struct {
    uint64_t ino;
    uint8_t file_type, name_len, name[255], pad[7];
} SalWinDirent;
_Static_assert(sizeof(SalWinStat) == 32, "Soso stat ABI");
_Static_assert(sizeof(SalWinDirent) == 272, "Soso dirent ABI");

static wchar_t *sys_wide(int64_t ptr, int64_t len, int64_t *error) {
    if (!ptr) { *error = -SAL_EFAULT; return NULL; }
    if (len < 0 || (uint64_t)len >= SIZE_MAX) { *error = -SAL_EINVAL; return NULL; }
    const char *s = (const char *)(uintptr_t)ptr;
    if (memchr(s, 0, (size_t)len)) { *error = -SAL_EINVAL; return NULL; }
    char *copy = (char *)malloc((size_t)len + 1);
    if (!copy) { *error = -SAL_ENOMEM; return NULL; }
    memcpy(copy, s, (size_t)len);
    copy[len] = 0;
    wchar_t *wide = sal_win_wide(copy);
    free(copy);
    if (!wide) *error = errno == ENOMEM ? -SAL_ENOMEM : -SAL_EINVAL;
    return wide;
}

static wchar_t *sys_absolute(const wchar_t *path, int64_t *error) {
    DWORD cap = GetFullPathNameW(path, 0, NULL, NULL);
    if (!cap) { *error = sal_win_error(GetLastError()); return NULL; }
    if ((size_t)cap > SIZE_MAX / sizeof(wchar_t)) {
        *error = -SAL_ENOMEM; return NULL;
    }
    wchar_t *out = (wchar_t *)malloc((size_t)cap * sizeof(wchar_t));
    if (!out) { *error = -SAL_ENOMEM; return NULL; }
    DWORD n = GetFullPathNameW(path, cap, out, NULL);
    if (!n || n >= cap) {
        *error = n ? -SAL_ERANGE : sal_win_error(GetLastError());
        free(out); return NULL;
    }
    return out;
}

static int64_t sys_open(int64_t ptr, int64_t len, int64_t flags) {
    int64_t error = 0;
    if (flags < 0 || (flags & ~INT64_C(95))) return -SAL_EINVAL;
    wchar_t *wide = sys_wide(ptr, len, &error);
    if (!wide) return error;
    wchar_t *path = sys_absolute(wide, &error);
    free(wide);
    if (!path) return error;
    int writing = (flags & 1) != 0;
    int create = (flags & (4 | 64)) != 0;
    int trunc = (flags & 8) != 0;
    int append = (flags & 2) != 0;
    int excl = (flags & 16) != 0;
    if ((trunc || append) && !writing) { free(path); return -SAL_EINVAL; }
    DWORD access = writing ? (append ? FILE_APPEND_DATA : GENERIC_WRITE) : GENERIC_READ;
    /* Truncate before reopening append-only: a handle with GENERIC_WRITE
     * is not guaranteed to append on every write. */
    DWORD disposition = create ? (excl ? CREATE_NEW : (trunc ? CREATE_ALWAYS : OPEN_ALWAYS))
                               : (trunc ? TRUNCATE_EXISTING : OPEN_EXISTING);
    if (append && trunc) {
        /* Use an initial writable handle, then reopen append-only without
         * a second truncation. */
        HANDLE initial = CreateFileW(path, GENERIC_WRITE, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                                     NULL, disposition, FILE_ATTRIBUTE_NORMAL, NULL);
        if (initial == INVALID_HANDLE_VALUE) {
            error = sal_win_error(GetLastError()); free(path); return error;
        }
        CloseHandle(initial);
        disposition = OPEN_EXISTING;
    }
    HANDLE h = CreateFileW(path, access, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                           NULL, disposition, FILE_FLAG_BACKUP_SEMANTICS, NULL);
    if (h == INVALID_HANDLE_VALUE) {
        error = sal_win_error(GetLastError()); free(path); return error;
    }
    BY_HANDLE_FILE_INFORMATION info;
    if (!GetFileInformationByHandle(h, &info)) {
        error = sal_win_error(GetLastError()); CloseHandle(h); free(path); return error;
    }
    int directory = (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY) != 0;
    if (directory && writing) { CloseHandle(h); free(path); return -SAL_EISDIR; }
    int64_t id = sal_win_fd_insert_path(directory ? SAL_WIN_FD_DIRECTORY : SAL_WIN_FD_HANDLE,
                                        (uintptr_t)h, directory ? path : NULL);
    if (id < 0) { CloseHandle(h); free(path); return -SAL_EMFILE; }
    if (!directory) free(path);
    return id;
}

static int64_t sys_stat(int64_t ptr, int64_t len, int64_t output, int64_t cap) {
    if (!output) return -SAL_EFAULT;
    if (cap < (int64_t)sizeof(SalWinStat)) return -SAL_EINVAL;
    int64_t error = 0;
    wchar_t *path = sys_wide(ptr, len, &error);
    if (!path) return error;
    HANDLE h = CreateFileW(path, FILE_READ_ATTRIBUTES, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                           NULL, OPEN_EXISTING, FILE_FLAG_BACKUP_SEMANTICS, NULL);
    DWORD open_error = GetLastError();
    free(path);
    if (h == INVALID_HANDLE_VALUE) return sal_win_error(open_error);
    BY_HANDLE_FILE_INFORMATION info;
    BOOL ok = GetFileInformationByHandle(h, &info);
    DWORD code = GetLastError();
    CloseHandle(h);
    if (!ok) return sal_win_error(code);
    SalWinStat out = {0};
    out.ino = ((uint64_t)info.nFileIndexHigh << 32) | info.nFileIndexLow;
    out.size = ((uint64_t)info.nFileSizeHigh << 32) | info.nFileSizeLow;
    uint64_t ticks = ((uint64_t)info.ftLastWriteTime.dwHighDateTime << 32) |
                       info.ftLastWriteTime.dwLowDateTime;
    out.mtime = ticks >= UINT64_C(116444736000000000)
        ? (ticks - UINT64_C(116444736000000000)) / UINT64_C(10000000) : 0;
    out.file_type = (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY) ? 2 : 1;
    memcpy((void *)(uintptr_t)output, &out, sizeof(out));
    return 0;
}

static int64_t sys_getdents(int64_t id, int64_t output, int64_t cap) {
    if (!output) return -SAL_EFAULT;
    if (cap < (int64_t)sizeof(SalWinDirent)) return -SAL_EINVAL;
    SalWinFd *entry = sal_win_fd_acquire(id);
    if (!entry) return -SAL_EBADF;
    if (entry->kind != SAL_WIN_FD_DIRECTORY || !entry->directory_path) {
        sal_win_fd_release(entry); return -SAL_ENOTDIR;
    }
    AcquireSRWLockExclusive(&entry->directory_lock);
    int64_t result = 0;
    if (entry->directory_state == 0) {
        size_t n = wcslen(entry->directory_path);
        if (n > SIZE_MAX / sizeof(wchar_t) - 3) { result = -SAL_ENOMEM; goto done; }
        wchar_t *pattern = (wchar_t *)malloc((n + 3) * sizeof(wchar_t));
        if (!pattern) { result = -SAL_ENOMEM; goto done; }
        memcpy(pattern, entry->directory_path, n * sizeof(wchar_t));
        if (n && pattern[n-1] != L'\\' && pattern[n-1] != L'/') pattern[n++] = L'\\';
        pattern[n++] = L'*'; pattern[n] = 0;
        entry->directory_search = FindFirstFileW(pattern, &entry->directory_data);
        DWORD code = GetLastError();
        free(pattern);
        if (entry->directory_search == INVALID_HANDLE_VALUE) {
            if (code == ERROR_FILE_NOT_FOUND || code == ERROR_NO_MORE_FILES)
                entry->directory_state = 2;
            else result = sal_win_error(code);
            goto done;
        }
        entry->directory_state = 1;
    }
    if (entry->directory_state == 2) {
        result = entry->directory_error;
        goto done;
    }
    WIN32_FIND_DATAW *data = &entry->directory_data;
    SalWinDirent out = {0};
    int n = WideCharToMultiByte(CP_UTF8, WC_ERR_INVALID_CHARS, data->cFileName, -1,
                                 NULL, 0, NULL, NULL);
    if (n <= 0) result = -SAL_EINVAL;
    else if (n > 256) result = -SAL_ENAMETOOLONG;
    else {
        char utf8[256];
        if (!WideCharToMultiByte(CP_UTF8, WC_ERR_INVALID_CHARS, data->cFileName, -1,
                                 utf8, sizeof(utf8), NULL, NULL)) result = -SAL_EINVAL;
        else {
            out.name_len = (uint8_t)(n - 1);
            memcpy(out.name, utf8, (size_t)n - 1);
            out.file_type = (data->dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY) ? 2 : 1;
            /* FindFirstFile does not provide a file ID. Obtain it via stat
             * where possible; zero denotes unavailable. */
            size_t base = wcslen(entry->directory_path), name = wcslen(data->cFileName);
            if (base <= SIZE_MAX / sizeof(wchar_t) - name - 2) {
                wchar_t *full = malloc((base + name + 2) * sizeof(wchar_t));
                if (full) {
                    memcpy(full, entry->directory_path, base * sizeof(wchar_t));
                    if (base && full[base-1] != L'\\' && full[base-1] != L'/') full[base++] = L'\\';
                    memcpy(full + base, data->cFileName, (name + 1) * sizeof(wchar_t));
                    HANDLE h = CreateFileW(full, FILE_READ_ATTRIBUTES,
                        FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                        NULL, OPEN_EXISTING, FILE_FLAG_BACKUP_SEMANTICS, NULL);
                    if (h != INVALID_HANDLE_VALUE) {
                        BY_HANDLE_FILE_INFORMATION info;
                        if (GetFileInformationByHandle(h, &info))
                            out.ino = ((uint64_t)info.nFileIndexHigh << 32) | info.nFileIndexLow;
                        CloseHandle(h);
                    }
                    free(full);
                }
            }
            memcpy((void *)(uintptr_t)output, &out, sizeof(out));
            result = sizeof(out);
        }
    }
    /* Always advance after a consumed/unrepresentable name. Preserve
     * unexpected enumeration failures for the next call. */
    if (!FindNextFileW(entry->directory_search, data)) {
        DWORD code = GetLastError();
        FindClose(entry->directory_search);
        entry->directory_search = INVALID_HANDLE_VALUE;
        entry->directory_state = 2;
        if (code != ERROR_NO_MORE_FILES)
            entry->directory_error = sal_win_error(code);
    }
done:
    ReleaseSRWLockExclusive(&entry->directory_lock);
    sal_win_fd_release(entry);
    return result;
}

/* Windows byte-range locks are mandatory, unlike POSIX flock. Lock the
 * entire 64-bit file range, including future extension. A handle owns its
 * lock and close releases it. Unsupported lock conversion is explicit. */
static int64_t sys_flock(int64_t id, int64_t op) {
    if (op < 0 || (op & ~INT64_C(15))) return -SAL_EINVAL;
    int64_t mode = op & ~INT64_C(4);
    if (mode != 1 && mode != 2 && mode != 8) return -SAL_EINVAL;
    SalWinFd *entry = sal_win_fd_acquire(id);
    if (!entry) return -SAL_EBADF;
    int64_t result;
    if (entry->kind != SAL_WIN_FD_HANDLE ||
        GetFileType(entry->native.handle) != FILE_TYPE_DISK) {
        result = -SAL_EINVAL;
    } else {
        AcquireSRWLockExclusive(&entry->file_lock);
        if (mode == entry->file_lock_mode) {
            result = 0;
        } else if (mode == 8) {
            if (!entry->file_lock_mode) result = 0;
            else {
                OVERLAPPED ov = {0};
                if (UnlockFileEx(entry->native.handle, 0, MAXDWORD, MAXDWORD, &ov)) {
                    entry->file_lock_mode = 0;
                    result = 0;
                } else result = sal_win_error(GetLastError());
            }
        } else if (entry->file_lock_mode) {
            /* No atomic shared/exclusive conversion in LockFileEx. */
            result = -SAL_ENOSYS;
        } else {
            OVERLAPPED ov = {0};
            DWORD flags = (mode == 2 ? LOCKFILE_EXCLUSIVE_LOCK : 0) |
                          (op & 4 ? LOCKFILE_FAIL_IMMEDIATELY : 0);
            if (LockFileEx(entry->native.handle, flags, 0, MAXDWORD, MAXDWORD, &ov)) {
                entry->file_lock_mode = (int)mode;
                result = 0;
            } else result = sal_win_error(GetLastError());
        }
        ReleaseSRWLockExclusive(&entry->file_lock);
    }
    sal_win_fd_release(entry);
    return result;
}

static int64_t sys_path_op(int64_t nr, int64_t ptr, int64_t len, int64_t ptr2, int64_t len2) {
    int64_t error = 0;
    wchar_t *path = sys_wide(ptr, len, &error);
    if (!path) return error;
    BOOL ok;
    if (nr == 8) ok = CreateDirectoryW(path, NULL);
    else if (nr == 9) ok = DeleteFileW(path);
    else {
        wchar_t *other = sys_wide(ptr2, len2, &error);
        if (!other) { free(path); return error; }
        ok = MoveFileExW(path, other, MOVEFILE_REPLACE_EXISTING);
        DWORD code = GetLastError();
        free(other);
        SetLastError(code);
    }
    DWORD code = GetLastError();
    free(path);
    return ok ? 0 : sal_win_error(code);
}
#endif
