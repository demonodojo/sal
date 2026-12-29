/* Native test: clang tests/platform/windows_process.c -o windows_process.exe */
#include "../../runtime/windows/process.h"
#include <assert.h>
#include <string.h>

int main(int argc, char **argv) {
    if (argc > 1) {
        assert(argc == 6);
        assert(strcmp(argv[1], "child") == 0);
        assert(strcmp(argv[2], "") == 0);
        assert(strcmp(argv[3], "space & | text") == 0);
        assert(strcmp(argv[4], "a\\\"b") == 0);
        assert(strcmp(argv[5], "trailing\\") == 0);
        assert(fwrite("ok", 1, 2, stdout) == 2);
        return 37;
    }
    wchar_t path[32768];
    DWORD n = GetModuleFileNameW(NULL, path, sizeof(path) / sizeof(*path));
    assert(n > 0 && n < sizeof(path) / sizeof(*path));
    int len = WideCharToMultiByte(CP_UTF8, WC_ERR_INVALID_CHARS, path, -1, NULL, 0, NULL, NULL);
    assert(len > 0);
    char *exe = malloc((size_t)len);
    assert(exe && WideCharToMultiByte(CP_UTF8, WC_ERR_INVALID_CHARS, path, -1, exe, len, NULL, NULL));
    HANDLE read_end, write_end;
    assert(CreatePipe(&read_end, &write_end, NULL, 0));
    HANDLE null_in = CreateFileW(L"NUL", GENERIC_READ, FILE_SHARE_READ | FILE_SHARE_WRITE,
                                NULL, OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL, NULL);
    assert(null_in != INVALID_HANDLE_VALUE);
    HANDLE stdio[3] = {null_in, write_end, write_end};
    const char *args[] = {exe, "child", "", "space & | text", "a\\\"b", "trailing\\"};
    HANDLE child = sal_win_spawn(exe, args, 6, NULL, stdio);
    assert(child);
    CloseHandle(write_end);
    CloseHandle(null_in);
    DWORD code;
    assert(sal_win_wait(child, 10000, &code) == WAIT_OBJECT_0 && code == 37);
    CloseHandle(child);
    char buf[8] = {0};
    DWORD got = 0;
    assert(ReadFile(read_end, buf, sizeof(buf), &got, NULL) && got == 2);
    assert(strcmp(buf, "ok") == 0);
    CloseHandle(read_end);
    assert(!sal_win_spawn("Z:\\sal-does-not-exist.exe", args, 6, NULL, NULL));
    free(exe);
    return 0;
}
