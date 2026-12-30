/* SPDX-License-Identifier: Apache-2.0 WITH LLVM-exception
 * Windows host tool execution. Included by sal_runtime.c after String helpers.
 * The legacy selfhost API accepts a flat argument string in two places:
 * parse Windows quoting, never execute a shell. The caller still needs
 * a vector API to represent arbitrary object paths and shell redirections. */
#include "process.h"
#include <shellapi.h>

static int win_run(const char *const *argv, size_t argc) {
    HANDLE child = sal_win_spawn(argv[0], argv, argc, NULL, NULL);
    if (!child) {
        fprintf(stderr, "SAL: cannot start %s (Win32 %lu)\n", argv[0], (unsigned long)GetLastError());
        return 1;
    }
    DWORD code;
    DWORD result = sal_win_wait(child, INFINITE, &code);
    CloseHandle(child);
    return result == WAIT_OBJECT_0 && code == 0 ? 0 : 1;
}

static char *win_join_path(const char *a, const char *b) {
    size_t an = strlen(a), bn = strlen(b);
    if (an > SIZE_MAX - bn - 2) return NULL;
    char *s = malloc(an + bn + 2);
    if (!s) return NULL;
    memcpy(s, a, an);
    s[an] = '/';
    memcpy(s + an + 1, b, bn + 1);
    return s;
}

static char *win_runtime_dir(void) {
    char *env = sal_win_env("SAL_RUNTIME");
    if (env && *env) return env;
    free(env);
    if (sal_win_access_read("runtime/sal_runtime.c") == 0) {
        char *s = malloc(sizeof("runtime"));
        if (s) memcpy(s, "runtime", sizeof("runtime"));
        return s;
    }
    char *exe = sal_win_executable_path();
    if (!exe) return NULL;
    char *slash = strrchr(exe, '\\'), *other = strrchr(exe, '/');
    if (other && (!slash || other > slash)) slash = other;
    char *found = NULL;
    if (slash) {
        *slash = 0;
        const char *relative[] = {"../runtime", "runtime"};
        for (size_t i = 0; i < 2; ++i) {
            char *dir = win_join_path(exe, relative[i]);
            char *check = dir ? win_join_path(dir, "sal_runtime.c") : NULL;
            int ok = check && sal_win_access_read(check) == 0;
            free(check);
            if (ok) { found = dir; break; }
            free(dir);
        }
    }
    free(exe);
    return found;
}

static char *win_tool(const char *name, const char *fallback) {
    char *tool = sal_win_env(name);
    if (tool && *tool) return tool;
    free(tool);
    size_t n = strlen(fallback) + 1;
    tool = malloc(n);
    if (tool) memcpy(tool, fallback, n);
    return tool;
}

/* Return a heap array of individually allocated UTF-8 arguments. Prepend a
 * dummy argv[0] because CommandLineToArgvW parses it by a special rule. */
static char **win_parse_args(const char *args, size_t *count) {
    *count = 0;
    wchar_t *wide = sal_win_wide(args ? args : "");
    if (!wide) return NULL;
    size_t n = wcslen(wide);
    if (n > SIZE_MAX / sizeof(wchar_t) - 3) { free(wide); return NULL; }
    wchar_t *line = malloc((n + 3) * sizeof(wchar_t));
    if (!line) { free(wide); return NULL; }
    line[0] = L'x'; line[1] = L' ';
    memcpy(line + 2, wide, (n + 1) * sizeof(wchar_t));
    free(wide);
    int argc;
    wchar_t **parsed = CommandLineToArgvW(line, &argc);
    free(line);
    if (!parsed || argc < 1) { if (parsed) LocalFree(parsed); return NULL; }
    char **out = calloc((size_t)argc, sizeof(*out));
    if (out) {
        for (int i = 1; i < argc; ++i) {
            out[i - 1] = sal_win_utf8(parsed[i]);
            if (!out[i - 1]) {
                for (int j = 1; j < i; ++j) free(out[j - 1]);
                free(out); out = NULL; break;
            }
        }
    }
    LocalFree(parsed);
    if (out) *count = (size_t)(argc - 1);
    return out;
}

static void win_free_args(char **args, size_t count) {
    if (!args) return;
    for (size_t i = 0; i < count; ++i) free(args[i]);
    free(args);
}

char *sal_realpath(const char *p) {
    if (!p || !*p) return (char *)g_sal_empty;
    wchar_t *wide = sal_win_wide(p);
    if (!wide) return sal_strdup(p);
    HANDLE h = CreateFileW(wide, FILE_READ_ATTRIBUTES,
        FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE, NULL,
        OPEN_EXISTING, FILE_FLAG_BACKUP_SEMANTICS, NULL);
    free(wide);
    if (h == INVALID_HANDLE_VALUE) return sal_strdup(p);
    DWORD cap = GetFinalPathNameByHandleW(h, NULL, 0, FILE_NAME_NORMALIZED | VOLUME_NAME_DOS);
    wchar_t *resolved = cap ? malloc((size_t)cap * sizeof(wchar_t)) : NULL;
    DWORD n = resolved ? GetFinalPathNameByHandleW(h, resolved, cap, FILE_NAME_NORMALIZED | VOLUME_NAME_DOS) : 0;
    CloseHandle(h);
    if (!n || n >= cap) { free(resolved); return sal_strdup(p); }
    /* SAL's path manipulation uses '/'. Keep extended prefixes intact when
     * needed; ordinary DOS/UNC paths can be normalized to forward slashes. */
    wchar_t *path = resolved;
    if (wcsncmp(path, L"\\\\?\\UNC\\", 8) == 0) {
        path += 6;
        path[0] = L'\\'; path[1] = L'\\';
    } else if (wcsncmp(path, L"\\\\?\\", 4) == 0 && path[5] == L':') {
        path += 4;
    }
    if (wcsncmp(path, L"\\\\?\\", 4) != 0)
        for (wchar_t *c = path; *c; ++c) if (*c == L'\\') *c = L'/';
    char *utf8 = sal_win_utf8(path);
    char *out = utf8 ? sal_str_from_cstr(utf8) : sal_strdup(p);
    free(utf8); free(resolved);
    return out;
}

char *sal_tmp_path(const char *suffix) {
    DWORD cap = GetTempPathW(0, NULL);
    if (!cap) return (char *)g_sal_empty;
    wchar_t *wide = malloc((size_t)cap * sizeof(wchar_t));
    if (!wide) return (char *)g_sal_empty;
    DWORD n = GetTempPathW(cap, wide);
    char *dir = n && n < cap ? sal_win_utf8(wide) : NULL;
    free(wide);
    if (!dir) return (char *)g_sal_empty;
    const char *suf = suffix ? suffix : "tmp";
    /* These names are internal scratch names, not arbitrary paths. */
    if (strchr(suf, '/') || strchr(suf, '\\') || strchr(suf, ':')) {
        free(dir); return (char *)g_sal_empty;
    }
    char prefix[64];
    int plen = snprintf(prefix, sizeof(prefix), "sal-%lu-", (unsigned long)GetCurrentProcessId());
    size_t len = strlen(suf);
    char *name = plen > 0 && len <= SIZE_MAX - (size_t)plen - 1 ? malloc((size_t)plen + len + 1) : NULL;
    if (!name) { free(dir); return (char *)g_sal_empty; }
    memcpy(name, prefix, (size_t)plen);
    memcpy(name + plen, suf, len + 1);
    char *path = win_join_path(dir, name);
    free(name); free(dir);
    char *out = path ? sal_str_from_cstr(path) : (char *)g_sal_empty;
    free(path);
    return out;
}

static void win_drop_tmp(const char *path) {
    if (!path) return;
    const char *base = strrchr(path, '/'), *other = strrchr(path, '\\');
    if (other && (!base || other > base)) base = other;
    base = base ? base + 1 : path;
    char prefix[64];
    snprintf(prefix, sizeof(prefix), "sal-%lu-", (unsigned long)GetCurrentProcessId());
    if (strncmp(base, prefix, strlen(prefix)) != 0) return;
    /* Only delete a scratch path under this process's temp directory. */
    char *sample = sal_tmp_path("check");
    const char *slash = strrchr(sample, '/');
    size_t dirlen = slash ? (size_t)(slash - sample) + 1 : 0;
    if (dirlen && !strncmp(sample, path, dirlen) && base == path + dirlen) {
        wchar_t *wide = sal_win_wide(path);
        if (wide) { DeleteFileW(wide); free(wide); }
    }
    sal_free(sample);
}

int64_t sal_clang_obj(const char *c_path, const char *obj_path) {
    if (!c_path || !obj_path) return 1;
    char *rdir = win_runtime_dir(), *cc = win_tool("SAL_CC", "clang");
    int rc = 1;
    if (rdir && cc) {
        const char *argv[] = {cc, "-O0", "-g", "-w", "-fms-runtime-lib=dll",
            "-D_WIN32_WINNT=0x0A00", "-I", rdir, "-c", c_path, "-o", obj_path};
        rc = win_run(argv, sizeof(argv) / sizeof(argv[0]));
    }
    free(rdir); free(cc);
    if (!rc) win_drop_tmp(c_path);
    return rc;
}

/* Use Clang's C driver for C files, switch explicitly for regex.cpp, and
 * switch back before link. This avoids applying C++ grammar to runtime C. */
static int win_link(const char *const *objects, size_t count, const char *out_path, int source) {
    char *rdir = win_runtime_dir(), *cc = win_tool("SAL_CC", "clang");
    const char *names[] = {"sal_runtime.c", "windows/host_syscall.c", "kernels.c",
                           "instrument.c", "sal_threads.c", "windows/regex.c",
                           "windows/ere/regcomp.c", "windows/ere/regexec.c",
                           "windows/ere/regerror.c", "windows/ere/regfree.c",
                           "windows/ere/regstrlcpy.c"};
    enum { file_count = sizeof(names) / sizeof(*names) };
    char *files[file_count] = {0};
    const char **argv = count <= SIZE_MAX / sizeof(char *) - 48
        ? calloc(count + 48, sizeof(*argv)) : NULL;
    int rc = 1;
    if (!rdir || !cc || !argv) goto done;
    for (size_t i = 0; i < file_count; ++i) {
        files[i] = win_join_path(rdir, names[i]);
        if (!files[i]) goto done;
    }
    size_t n = 0;
    argv[n++] = cc; argv[n++] = "-O0"; argv[n++] = "-g"; argv[n++] = "-w";
    argv[n++] = "-fms-runtime-lib=dll";
    argv[n++] = "-D_WIN32_WINNT=0x0A00";
    argv[n++] = "-I"; argv[n++] = rdir;
    if (source) { argv[n++] = "-x"; argv[n++] = "c"; }
    for (size_t i = 0; i < count; ++i) argv[n++] = objects[i];
    argv[n++] = "-x"; argv[n++] = "c";
    for (size_t i = 0; i < file_count; ++i) argv[n++] = files[i];
    argv[n++] = "-x"; argv[n++] = "none";
    argv[n++] = "-o"; argv[n++] = out_path;
    argv[n++] = "-lws2_32"; argv[n++] = "-lbcrypt"; argv[n++] = "-lshell32";
    argv[n++] = "-Xlinker"; argv[n++] = "/NODEFAULTLIB:libcmt";
    argv[n++] = "-lmsvcrt"; argv[n++] = "-lucrt"; argv[n++] = "-lvcruntime";
    argv[n++] = "-Xlinker"; argv[n++] = "/STACK:67108864";
    rc = win_run(argv, n);
done:
    for (size_t i = 0; i < file_count; ++i) free(files[i]);
    free(argv); free(rdir); free(cc);
    return rc;
}

int64_t sal_clang(const char *c_path, const char *out_path) {
    if (!c_path || !out_path) return 1;
    const char *args[] = {c_path};
    int rc = win_link(args, 1, out_path, 1);
    if (!rc) win_drop_tmp(c_path);
    return rc;
}

int64_t sal_link_objs(const char *objs, const char *out_path) {
    if (!out_path) return 1;
    size_t count;
    char **args = sal_link_argv_encoded(objs) ? sal_link_argv_decode(objs, &count)
                                             : win_parse_args(objs, &count);
    if (!args) return 1;
    int rc = win_link((const char *const *)args, count, out_path, 0);
    if (!rc) for (size_t i = 0; i < count; ++i) win_drop_tmp(args[i]);
    win_free_args(args, count);
    return rc;
}

char *sal_exec_capture(const char *bin, const char *arg) {
    if (!bin) return (char *)g_sal_empty;
    /* Some legacy selfhost FFI commands use shell redirection. Do not
     * execute a shell or silently treat it as a valid native option. */
    int encoded = sal_link_argv_encoded(arg);
    if (!encoded && arg && (strchr(arg, '<') || strchr(arg, '>') || strchr(arg, '|'))) {
        fprintf(stderr, "SAL: shell redirection is not supported by native exec_capture\n");
        return (char *)g_sal_empty;
    }
    size_t count;
    char **args = encoded ? sal_link_argv_decode(arg, &count) : win_parse_args(arg, &count);
    size_t first = encoded ? 1 : 0;
    const char **argv = args && count >= first && count < SIZE_MAX / sizeof(char *) - 1
        ? malloc((count - first + 1) * sizeof(*argv)) : NULL;
    HANDLE rd = NULL, wr = NULL, child = NULL, err = NULL;
    char *buf = NULL;
    size_t cap = 4096, len = 0;
    char *out = (char *)g_sal_empty;
    if (!argv) goto done;
    argv[0] = bin;
    for (size_t i = first; i < count; ++i) argv[i - first + 1] = args[i];
    if (encoded) {
        wchar_t *path = sal_win_wide(args[0]);
        if (!path) goto done;
        err = CreateFileW(path, GENERIC_WRITE, FILE_SHARE_READ, NULL,
                          CREATE_ALWAYS, FILE_ATTRIBUTE_NORMAL, NULL);
        free(path);
        if (err == INVALID_HANDLE_VALUE) goto done;
    }
    if (!CreatePipe(&rd, &wr, NULL, 0)) goto done;
    HANDLE stdio[] = {GetStdHandle(STD_INPUT_HANDLE), wr,
                      encoded ? err : GetStdHandle(STD_ERROR_HANDLE)};
    child = sal_win_spawn(bin, argv, count - first + 1, NULL, stdio);
    CloseHandle(wr); wr = NULL;
    if (!child) goto done;
    buf = malloc(cap);
    if (!buf) goto done;
    for (;;) {
        char chunk[4096];
        DWORD n;
        if (!ReadFile(rd, chunk, sizeof(chunk), &n, NULL)) {
            if (GetLastError() != ERROR_BROKEN_PIPE) goto done;
            break;
        }
        if (!n) break;
        if (len > SAL_STR_MAX_LEN - n) goto done;
        size_t need = len + n + 1;
        if (need > cap) {
            size_t next = cap <= SIZE_MAX / 2 ? cap * 2 : need;
            if (next < need) next = need;
            char *grown = realloc(buf, next);
            if (!grown) goto done;
            buf = grown; cap = next;
        }
        memcpy(buf + len, chunk, n); len += n;
    }
    DWORD code;
    if (sal_win_wait(child, INFINITE, &code) != WAIT_OBJECT_0 || (encoded && code != 0)) goto done;
    buf[len] = 0;
    out = sal_str_from_cstr(buf);
done:
    if (wr) CloseHandle(wr);
    if (rd) CloseHandle(rd);
    if (err && err != INVALID_HANDLE_VALUE) CloseHandle(err);
    if (child) { WaitForSingleObject(child, INFINITE); CloseHandle(child); }
    free(buf); free(argv); win_free_args(args, count);
    return out;
}

int64_t sal_exec_compile(const char *bin, const char *src, const char *outp) {
    if (!bin || !src || !outp) return 1;
    const char *argv[] = {bin, src, "-o", outp};
    return win_run(argv, sizeof(argv) / sizeof(argv[0]));
}
