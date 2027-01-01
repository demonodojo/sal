/* SPDX-License-Identifier: Apache-2.0 WITH LLVM-exception
 * Win32 process primitives. Arguments are UTF-8 and are never interpreted by
 * cmd.exe; the command line uses the Windows CRT argv quoting convention. */
#ifndef SAL_WINDOWS_PROCESS_H
#define SAL_WINDOWS_PROCESS_H
#include "fs.h"

/* CreateProcessW's documented command-line limit includes the final NUL. */
enum { SAL_WIN_COMMAND_LIMIT = 32767 };

static inline int sal_win_cmd_char(wchar_t *out, size_t *n, wchar_t c) {
    if (*n >= SAL_WIN_COMMAND_LIMIT - 1) {
        SetLastError(ERROR_FILENAME_EXCED_RANGE);
        return 0;
    }
    out[(*n)++] = c;
    return 1;
}

static inline int sal_win_cmd_arg(wchar_t *out, size_t *n, const wchar_t *arg) {
    if (*n && !sal_win_cmd_char(out, n, L' ')) return 0;
    if (!sal_win_cmd_char(out, n, L'"')) return 0;
    while (*arg) {
        size_t slashes = 0;
        while (*arg == L'\\') {
            ++slashes;
            ++arg;
        }
        /* Before a quote or the closing quote, escape every backslash. */
        for (size_t j = 0; j < slashes; ++j) {
            if (!sal_win_cmd_char(out, n, L'\\')) return 0;
            if ((*arg == L'"' || !*arg) && !sal_win_cmd_char(out, n, L'\\')) return 0;
        }
        if (!*arg) break;
        if (*arg == L'"' && !sal_win_cmd_char(out, n, L'\\')) return 0;
        if (!sal_win_cmd_char(out, n, *arg++)) return 0;
    }
    return sal_win_cmd_char(out, n, L'"');
}

static inline wchar_t *sal_win_command_line(const char *const *argv, size_t argc) {
    if (!argv || !argc) {
        SetLastError(ERROR_INVALID_PARAMETER);
        return NULL;
    }
    wchar_t *out = (wchar_t *)malloc(SAL_WIN_COMMAND_LIMIT * sizeof(wchar_t));
    if (!out) {
        SetLastError(ERROR_NOT_ENOUGH_MEMORY);
        return NULL;
    }
    size_t n = 0;
    for (size_t i = 0; i < argc; ++i) {
        wchar_t *arg = sal_win_wide(argv[i]);
        if (!arg) {
            free(out);
            SetLastError(errno == ENOMEM ? ERROR_NOT_ENOUGH_MEMORY : ERROR_NO_UNICODE_TRANSLATION);
            return NULL;
        }
        /* argv[0] has a special CRT parsing rule: a literal quote is invalid
         * in an executable path and backslashes are not escaped. */
        int ok = 1;
        if (i == 0) {
            ok = !wcschr(arg, L'"') && sal_win_cmd_char(out, &n, L'"');
            if (wcschr(arg, L'"')) SetLastError(ERROR_INVALID_NAME);
            for (const wchar_t *s = arg; ok && *s; ++s) ok = sal_win_cmd_char(out, &n, *s);
            if (ok) ok = sal_win_cmd_char(out, &n, L'"');
        } else {
            ok = sal_win_cmd_arg(out, &n, arg);
        }
        DWORD error = GetLastError();
        free(arg);
        if (!ok) {
            free(out);
            SetLastError(error);
            return NULL;
        }
    }
    out[n] = L'\0';
    return out;
}

/* CreateProcessW with lpApplicationName does not search PATH or append .exe.
 * Resolve a bare tool name explicitly against PATH; an explicit path is
 * never silently replaced by another executable from a different directory. */
static inline wchar_t *sal_win_resolve_executable(const char *exe) {
    wchar_t *name = sal_win_wide(exe);
    if (!name) {
        SetLastError(errno == ENOMEM ? ERROR_NOT_ENOUGH_MEMORY : ERROR_NO_UNICODE_TRANSLATION);
        return NULL;
    }
    int explicit_path = wcschr(name, L'\\') || wcschr(name, L'/') || wcschr(name, L':');
    if (explicit_path) {
        DWORD attrs = GetFileAttributesW(name);
        if (attrs != INVALID_FILE_ATTRIBUTES && !(attrs & FILE_ATTRIBUTE_DIRECTORY)) return name;
        size_t n = wcslen(name);
        if (n <= SIZE_MAX / sizeof(wchar_t) - 5) {
            wchar_t *with_ext = (wchar_t *)malloc((n + 5) * sizeof(wchar_t));
            if (with_ext) {
                memcpy(with_ext, name, n * sizeof(wchar_t));
                memcpy(with_ext + n, L".exe", 5 * sizeof(wchar_t));
                attrs = GetFileAttributesW(with_ext);
                if (attrs != INVALID_FILE_ATTRIBUTES && !(attrs & FILE_ATTRIBUTE_DIRECTORY)) {
                    free(name);
                    return with_ext;
                }
                free(with_ext);
            }
        }
        free(name);
        SetLastError(ERROR_FILE_NOT_FOUND);
        return NULL;
    }
    char *path8 = sal_win_env("PATH");
    wchar_t *path = path8 ? sal_win_wide(path8) : NULL;
    free(path8);
    if (!path || !*path) {
        free(path); free(name);
        SetLastError(ERROR_FILE_NOT_FOUND);
        return NULL;
    }
    DWORD cap = SearchPathW(path, name, L".exe", 0, NULL, NULL);
    wchar_t *resolved = NULL;
    DWORD error = GetLastError();
    if (cap) {
        resolved = (wchar_t *)malloc((size_t)cap * sizeof(wchar_t));
        if (!resolved) error = ERROR_NOT_ENOUGH_MEMORY;
        else {
            DWORD n = SearchPathW(path, name, L".exe", cap, resolved, NULL);
            if (!n || n >= cap) {
                error = n ? ERROR_INSUFFICIENT_BUFFER : GetLastError();
                free(resolved); resolved = NULL;
            }
        }
    }
    free(path); free(name);
    if (!resolved) SetLastError(error);
    return resolved;
}

/* Return a process handle owned by the caller. If stdio is provided, all
 * three handles must be valid; duplicate and inherit ONLY those handles.
 * The caller retains ownership of the supplied handles. No global
 * SetCurrentDirectory or shell is involved. */
static inline HANDLE sal_win_spawn_env(const char *exe, const char *const *argv,
                                        size_t argc, const char *cwd,
                                        const HANDLE stdio[3], wchar_t *environment) {
    wchar_t *application = sal_win_resolve_executable(exe);
    if (!application) return NULL;
    wchar_t *command = sal_win_command_line(argv, argc);
    if (!command) {
        DWORD error = GetLastError();
        free(application);
        SetLastError(error);
        return NULL;
    }
    wchar_t *directory = cwd ? sal_win_wide(cwd) : NULL;
    DWORD error = ERROR_SUCCESS;
    STARTUPINFOEXW si = {0};
    PROCESS_INFORMATION pi = {0};
    HANDLE copies[3] = {NULL, NULL, NULL};
    SIZE_T bytes = 0;
    int attributes_initialized = 0;
    si.StartupInfo.cb = stdio ? sizeof(si) : sizeof(STARTUPINFOW);
    if (cwd && !directory) {
        error = errno == ENOMEM ? ERROR_NOT_ENOUGH_MEMORY : ERROR_NO_UNICODE_TRANSLATION;
        goto cleanup;
    }
    if (stdio) {
        HANDLE self = GetCurrentProcess();
        for (int i = 0; i < 3; ++i) {
            if (!stdio[i] || stdio[i] == INVALID_HANDLE_VALUE) {
                error = ERROR_INVALID_HANDLE;
                goto cleanup;
            }
            if (!DuplicateHandle(self, stdio[i], self, &copies[i], 0, TRUE, DUPLICATE_SAME_ACCESS)) {
                error = GetLastError();
                goto cleanup;
            }
        }
        InitializeProcThreadAttributeList(NULL, 1, 0, &bytes);
        if (!bytes) {
            error = GetLastError();
            goto cleanup;
        }
        si.lpAttributeList = (LPPROC_THREAD_ATTRIBUTE_LIST)malloc(bytes);
        if (!si.lpAttributeList) {
            error = ERROR_NOT_ENOUGH_MEMORY;
            goto cleanup;
        }
        if (!InitializeProcThreadAttributeList(si.lpAttributeList, 1, 0, &bytes)) {
            error = GetLastError();
            goto cleanup;
        }
        attributes_initialized = 1;
        if (!UpdateProcThreadAttribute(si.lpAttributeList, 0, PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
                                       copies, sizeof(copies), NULL, NULL)) {
            error = GetLastError();
            goto cleanup;
        }
        si.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        si.StartupInfo.hStdInput = copies[0];
        si.StartupInfo.hStdOutput = copies[1];
        si.StartupInfo.hStdError = copies[2];
    }
    if (!CreateProcessW(application, command, NULL, NULL, stdio != NULL,
                        (stdio ? EXTENDED_STARTUPINFO_PRESENT : 0) |
                        (environment ? CREATE_UNICODE_ENVIRONMENT : 0),
                        environment, directory, &si.StartupInfo, &pi)) {
        error = GetLastError();
        goto cleanup;
    }
    CloseHandle(pi.hThread);
cleanup:
    if (attributes_initialized) DeleteProcThreadAttributeList(si.lpAttributeList);
    free(si.lpAttributeList);
    for (int i = 0; i < 3; ++i) if (copies[i]) CloseHandle(copies[i]);
    free(directory);
    free(command);
    free(application);
    if (error != ERROR_SUCCESS) SetLastError(error);
    return pi.hProcess;
}

static inline HANDLE sal_win_spawn(const char *exe, const char *const *argv,
                                    size_t argc, const char *cwd,
                                    const HANDLE stdio[3]) {
    return sal_win_spawn_env(exe, argv, argc, cwd, stdio, NULL);
}

/* Wait returns WAIT_OBJECT_0, WAIT_TIMEOUT or WAIT_FAILED. A completed
 * process can legitimately have exit code 259; do not use STILL_ACTIVE
 * as a completion test. The caller closes the process handle after use. */
static inline DWORD sal_win_wait(HANDLE process, DWORD timeout, DWORD *exit_code) {
    DWORD result = WaitForSingleObject(process, timeout);
    if (result == WAIT_OBJECT_0 && exit_code && !GetExitCodeProcess(process, exit_code))
        return WAIT_FAILED;
    return result;
}
#endif
