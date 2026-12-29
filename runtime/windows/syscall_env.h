/* SPDX-License-Identifier: Apache-2.0 WITH LLVM-exception */
#ifndef SAL_WINDOWS_SYSCALL_ENV_H
#define SAL_WINDOWS_SYSCALL_ENV_H
#include "syscall_fs.h"

static int64_t sys_utf8_output(const wchar_t *wide, int64_t output, int64_t cap) {
    if (!output) return -SAL_EFAULT;
    if (cap <= 0) return -SAL_EINVAL;
    int n = WideCharToMultiByte(CP_UTF8, WC_ERR_INVALID_CHARS, wide, -1,
                                 NULL, 0, NULL, NULL);
    if (!n) return -SAL_EINVAL;
    if (n > cap) return -SAL_ERANGE;
    if (!WideCharToMultiByte(CP_UTF8, WC_ERR_INVALID_CHARS, wide, -1,
                             (char *)(uintptr_t)output, n, NULL, NULL))
        return -SAL_EINVAL;
    return n - 1;
}

static int64_t sys_chdir(int64_t ptr, int64_t len) {
    int64_t error = 0;
    wchar_t *path = sys_wide(ptr, len, &error);
    if (!path) return error;
    BOOL ok = SetCurrentDirectoryW(path);
    DWORD code = GetLastError();
    free(path);
    return ok ? 0 : sal_win_error(code);
}

static int64_t sys_getcwd(int64_t output, int64_t cap) {
    for (;;) {
        DWORD need = GetCurrentDirectoryW(0, NULL);
        if (!need) return sal_win_error(GetLastError());
        if ((size_t)need > SIZE_MAX / sizeof(wchar_t)) return -SAL_ENOMEM;
        wchar_t *wide = malloc((size_t)need * sizeof(wchar_t));
        if (!wide) return -SAL_ENOMEM;
        DWORD n = GetCurrentDirectoryW(need, wide);
        DWORD code = GetLastError();
        if (!n || n >= need) {
            free(wide);
            if (!n) return sal_win_error(code);
            continue;
        }
        /* std/io/fs.sal uses '/' when splitting and joining paths.
         * Win32 accepts '/' in ordinary drive and UNC paths. */
        for (DWORD i = 0; i < n; ++i) if (wide[i] == L'\\') wide[i] = L'/';
        int64_t rc = sys_utf8_output(wide, output, cap);
        free(wide);
        return rc < 0 ? rc : output;
    }
}

static int64_t sys_getenv(int64_t ptr, int64_t len, int64_t output, int64_t cap) {
    int64_t error = 0;
    if (!output) return -SAL_EFAULT;
    if (cap <= 0) return -SAL_EINVAL;
    wchar_t *name = sys_wide(ptr, len, &error);
    if (!name) return error;
    for (;;) {
        SetLastError(ERROR_SUCCESS);
        DWORD need = GetEnvironmentVariableW(name, NULL, 0);
        DWORD code = GetLastError();
        if (!need) {
            free(name);
            if (code != ERROR_ENVVAR_NOT_FOUND && code != ERROR_SUCCESS)
                return sal_win_error(code);
            *(char *)(uintptr_t)output = 0;
            return 0;
        }
        if ((size_t)need > SIZE_MAX / sizeof(wchar_t)) { free(name); return -SAL_ENOMEM; }
        wchar_t *wide = malloc((size_t)need * sizeof(wchar_t));
        if (!wide) { free(name); return -SAL_ENOMEM; }
        SetLastError(ERROR_SUCCESS);
        DWORD n = GetEnvironmentVariableW(name, wide, need);
        code = GetLastError();
        if (n >= need) { free(wide); continue; }
        if (!n && code != ERROR_SUCCESS) {
            free(wide); free(name);
            if (code != ERROR_ENVVAR_NOT_FOUND) return sal_win_error(code);
            *(char *)(uintptr_t)output = 0;
            return 0;
        }
        wide[n] = 0;
        int64_t rc = sys_utf8_output(wide, output, cap);
        free(wide); free(name);
        return rc;
    }
}

static int64_t sys_clock(int64_t which, int64_t output) {
    if (!output) return -SAL_EFAULT;
    int64_t ts[2];
    if (which == 0) {
        FILETIME ft;
        GetSystemTimePreciseAsFileTime(&ft);
        uint64_t ticks = ((uint64_t)ft.dwHighDateTime << 32) | ft.dwLowDateTime;
        const uint64_t epoch = UINT64_C(116444736000000000);
        if (ticks >= epoch) {
            uint64_t delta = ticks - epoch;
            ts[0] = (int64_t)(delta / UINT64_C(10000000));
            ts[1] = (int64_t)(delta % UINT64_C(10000000)) * 100;
        } else {
            uint64_t delta = epoch - ticks;
            ts[0] = -(int64_t)(delta / UINT64_C(10000000));
            ts[1] = -(int64_t)(delta % UINT64_C(10000000)) * 100;
            if (ts[1] < 0) { --ts[0]; ts[1] += 1000000000; }
        }
    } else if (which == 1) {
        LARGE_INTEGER freq, ticks;
        if (!QueryPerformanceFrequency(&freq) || freq.QuadPart <= 0 ||
            !QueryPerformanceCounter(&ticks) || ticks.QuadPart < 0) return -SAL_EIO;
        ts[0] = ticks.QuadPart / freq.QuadPart;
        ts[1] = (int64_t)((double)(ticks.QuadPart % freq.QuadPart) *
                          1000000000.0 / (double)freq.QuadPart);
        if (ts[1] >= 1000000000) ts[1] = 999999999;
    } else return -SAL_EINVAL;
    memcpy((void *)(uintptr_t)output, ts, sizeof(ts));
    return 0;
}

static int64_t sys_sleep(int64_t ms) {
    if (ms < 0) return -SAL_EINVAL;
    while (ms > 0) {
        DWORD part = ms >= (int64_t)INFINITE ? INFINITE - 1 : (DWORD)ms;
        Sleep(part);
        ms -= part;
    }
    return 0;
}
#endif
