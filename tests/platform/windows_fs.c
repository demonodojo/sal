/* Run natively with clang tests/platform/windows_fs.c -o windows_fs.exe. */
#include "../../runtime/windows/fs.h"
#include <assert.h>

int main(void) {
    char dir[96], nested[160], path[220];
    snprintf(dir, sizeof(dir), "sal-fs-%lu", (unsigned long)GetCurrentProcessId());
    snprintf(nested, sizeof(nested), "%s/espacio \xc3\xb1/sub", dir);
    snprintf(path, sizeof(path), "%s/datos \xe6\xb0\xb4.txt", nested);
    assert(sal_win_mkdir_p(nested) == 0);
    assert(sal_win_mkdir_p(nested) == 0);
    FILE *f = sal_win_fopen(path, "wb");
    assert(f != NULL);
    assert(fwrite("abc", 1, 3, f) == 3);
    assert(fclose(f) == 0);
    assert(sal_win_access_read(path) == 0);
    assert(sal_win_access_read(nested) == 0);
    /* The module resolver probes file/. to distinguish files and dirs. */
    char probe[sizeof(path) + 4];
    snprintf(probe, sizeof(probe), "%s/.", path);
    assert(sal_win_access_read(probe) == -1 && errno == ENOTDIR);
    snprintf(probe, sizeof(probe), "%s\\.", path);
    assert(sal_win_access_read(probe) == -1 && errno == ENOTDIR);
    snprintf(probe, sizeof(probe), "%s/", path);
    assert(sal_win_access_read(probe) == -1 && errno == ENOTDIR);
    snprintf(probe, sizeof(probe), "%s/.", nested);
    assert(sal_win_access_read(probe) == 0);
    snprintf(probe, sizeof(probe), "%s\\.", nested);
    assert(sal_win_access_read(probe) == 0);
    assert(sal_win_mkdir_p(path) != 0);
    f = sal_win_fopen(path, "rb");
    assert(f != NULL);
    assert(fgetc(f) == 'a');
    assert(_fseeki64(f, INT64_C(3221225472), SEEK_SET) == 0);
    assert(_ftelli64(f) == INT64_C(3221225472));
    assert(fclose(f) == 0);
    assert(sal_win_wide("\xff") == NULL);
    wchar_t *wide = sal_win_wide(path);
    assert(wide && DeleteFileW(wide));
    free(wide);
    wide = sal_win_wide(nested);
    assert(wide && RemoveDirectoryW(wide));
    free(wide);
    snprintf(nested, sizeof(nested), "%s/espacio \xc3\xb1", dir);
    wide = sal_win_wide(nested);
    assert(wide && RemoveDirectoryW(wide));
    free(wide);
    wide = sal_win_wide(dir);
    assert(wide && RemoveDirectoryW(wide));
    free(wide);
    return 0;
}
