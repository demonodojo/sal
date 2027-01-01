/* Portable child fixture: write substantially more than a pipe buffer. */
#include <stdio.h>
#include <string.h>
int main(void) {
    char chunk[4096];
    memset(chunk, 'x', sizeof(chunk));
    for (int i = 0; i < 64; ++i)
        if (fwrite(chunk, 1, sizeof(chunk), stdout) != sizeof(chunk)) return 1;
    return fputs("END", stdout) < 0 || fflush(stdout) != 0;
}
