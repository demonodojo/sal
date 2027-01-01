/* SPDX-License-Identifier: Apache-2.0 WITH LLVM-exception */
#ifndef SAL_WINDOWS_RANDOM_H
#define SAL_WINDOWS_RANDOM_H
#ifndef WIN32_LEAN_AND_MEAN
#define WIN32_LEAN_AND_MEAN
#endif
#include <windows.h>
#include <bcrypt.h>
#include <stddef.h>
#include <stdint.h>
#include <limits.h>

/* The system-preferred CSPRNG. BCryptGenRandom accepts ULONG lengths;
 * chunk large requests rather than truncating on Windows LLP64.
 * Return the actual NTSTATUS; callers must reject failures. */
static inline NTSTATUS sal_win_random(void *buffer, size_t len) {
    if (len && !buffer) return (NTSTATUS)0xC000000DL; /* STATUS_INVALID_PARAMETER */
    unsigned char *p = (unsigned char *)buffer;
    while (len) {
        ULONG chunk = len > ULONG_MAX ? ULONG_MAX : (ULONG)len;
        NTSTATUS status = BCryptGenRandom(NULL, p, chunk, BCRYPT_USE_SYSTEM_PREFERRED_RNG);
        if (status < 0) return status;
        p += chunk;
        len -= chunk;
    }
    return 0;
}
#endif
