/* SPDX-License-Identifier: Apache-2.0 WITH LLVM-exception
 * Return Soso ABI errno numbers, not MSVC's platform-dependent errno. */
#ifndef SAL_WINDOWS_ERROR_H
#define SAL_WINDOWS_ERROR_H
#include "net.h"

#include "../host_errno.h"


static inline int64_t sal_win_error(DWORD error) {
    switch (error) {
    case ERROR_FILE_NOT_FOUND: case ERROR_PATH_NOT_FOUND: return -SAL_ENOENT;
    case ERROR_ACCESS_DENIED: case ERROR_SHARING_VIOLATION: return -SAL_EACCES;
    case ERROR_INVALID_HANDLE: return -SAL_EBADF;
    case ERROR_INVALID_PARAMETER: case ERROR_INVALID_NAME:
    case ERROR_NO_UNICODE_TRANSLATION: return -SAL_EINVAL;
    case ERROR_NOT_ENOUGH_MEMORY: case ERROR_OUTOFMEMORY: return -SAL_ENOMEM;
    case ERROR_TOO_MANY_OPEN_FILES: return -SAL_EMFILE;
    case ERROR_ALREADY_EXISTS: case ERROR_FILE_EXISTS: return -SAL_EEXIST;
    case ERROR_DIRECTORY: return -SAL_ENOTDIR;
    case ERROR_DIR_NOT_EMPTY: return -SAL_ENOTEMPTY;
    case ERROR_DISK_FULL: case ERROR_HANDLE_DISK_FULL: return -SAL_ENOSPC;
    case ERROR_BROKEN_PIPE: case ERROR_NO_DATA: return -SAL_EPIPE;
    case ERROR_FILENAME_EXCED_RANGE: return -SAL_ENAMETOOLONG;
    case ERROR_INSUFFICIENT_BUFFER: return -SAL_ERANGE;
    case ERROR_LOCK_VIOLATION: return -SAL_EAGAIN;
    case ERROR_OPERATION_ABORTED: return -SAL_EINTR;
    case ERROR_TIMEOUT: case WAIT_TIMEOUT: return -SAL_ETIMEDOUT;
    default: return -SAL_EIO;
    }
}

static inline int64_t sal_win_socket_error(int error) {
    switch (error) {
    case WSAEINTR: return -SAL_EINTR;
    case WSAEBADF: return -SAL_EBADF;
    case WSAEACCES: return -SAL_EACCES;
    case WSAEFAULT: return -SAL_EFAULT;
    case WSAEINVAL: return -SAL_EINVAL;
    case WSAEMFILE: return -SAL_EMFILE;
    case WSAEWOULDBLOCK: return -SAL_EAGAIN;
    case WSAENOBUFS: return -SAL_ENOMEM;
    case WSAENOTSOCK: return -SAL_ENOTSOCK;
    case WSAEADDRINUSE: return -SAL_EADDRINUSE;
    case WSAENETUNREACH: return -SAL_ENETUNREACH;
    case WSAECONNRESET: return -SAL_ECONNRESET;
    case WSAETIMEDOUT: return -SAL_ETIMEDOUT;
    case WSAECONNREFUSED: return -SAL_ECONNREFUSED;
    case WSAEHOSTUNREACH: return -SAL_EHOSTUNREACH;
    case WSAHOST_NOT_FOUND: case WSANO_DATA: return -SAL_ENOENT;
    case WSATRY_AGAIN: return -SAL_EAGAIN;
    default: return -SAL_EIO;
    }
}
#endif
