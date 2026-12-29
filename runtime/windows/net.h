/* SPDX-License-Identifier: Apache-2.0 WITH LLVM-exception
 * Native Winsock primitives. SOCKET is pointer-sized and must never be
 * narrowed to a CRT int fd. The syscall adapter owns the mapping. */
#ifndef SAL_WINDOWS_NET_H
#define SAL_WINDOWS_NET_H
#ifndef WIN32_LEAN_AND_MEAN
#define WIN32_LEAN_AND_MEAN
#endif
#include <winsock2.h>
#include <ws2tcpip.h>
#include <windows.h>
#include <stdint.h>
#include <limits.h>
#include <string.h>

/* One successful WSAStartup for the process. A failed initialization may
 * be retried; do not call WSACleanup while other SAL threads own sockets. */
static INIT_ONCE sal_win_wsa_once = INIT_ONCE_STATIC_INIT;
static BOOL CALLBACK sal_win_wsa_init(PINIT_ONCE once, PVOID param, PVOID *ctx) {
    (void)once; (void)ctx;
    WSADATA data;
    int rc = WSAStartup(MAKEWORD(2, 2), &data);
    if (!rc && data.wVersion != MAKEWORD(2, 2)) {
        WSACleanup();
        rc = WSAVERNOTSUPPORTED;
    }
    *(int *)param = rc;
    return rc == 0;
}

static inline int sal_win_net_init(void) {
    int error = 0;
    if (!InitOnceExecuteOnce(&sal_win_wsa_once, sal_win_wsa_init, &error, NULL)) {
        WSASetLastError(error ? error : WSASYSNOTREADY);
        return 0;
    }
    return 1;
}

static inline SOCKET sal_win_socket_fail(SOCKET s, int error) {
    closesocket(s);
    WSASetLastError(error);
    return INVALID_SOCKET;
}

static inline void sal_win_sockaddr(struct sockaddr_in *out, const uint8_t addr[4], uint16_t port) {
    memset(out, 0, sizeof(*out));
    out->sin_family = AF_INET;
    memcpy(&out->sin_addr, addr, 4);
    out->sin_port = htons(port);
}

/* Open a non-inheritable IPv4 TCP socket, restore blocking mode after
 * connecting. Negative timeout means infinite; 0 means poll once. */
static inline SOCKET sal_win_tcp_connect(const uint8_t addr[4], uint16_t port, int timeout_ms) {
    if (!sal_win_net_init()) return INVALID_SOCKET;
    SOCKET s = WSASocketW(AF_INET, SOCK_STREAM, IPPROTO_TCP, NULL, 0, WSA_FLAG_NO_HANDLE_INHERIT);
    if (s == INVALID_SOCKET) return s;
    u_long nonblocking = 1;
    if (ioctlsocket(s, FIONBIO, &nonblocking) != 0)
        return sal_win_socket_fail(s, WSAGetLastError());
    struct sockaddr_in remote;
    sal_win_sockaddr(&remote, addr, port);
    if (connect(s, (struct sockaddr *)&remote, sizeof(remote)) == SOCKET_ERROR) {
        int error = WSAGetLastError();
        if (error != WSAEWOULDBLOCK && error != WSAEINPROGRESS)
            return sal_win_socket_fail(s, error);
        fd_set write_set, except_set;
        FD_ZERO(&write_set);
        FD_ZERO(&except_set);
        FD_SET(s, &write_set);
        FD_SET(s, &except_set);
        struct timeval tv;
        tv.tv_sec = timeout_ms < 0 ? 0 : timeout_ms / 1000;
        tv.tv_usec = timeout_ms < 0 ? 0 : (timeout_ms % 1000) * 1000;
        int n = select(0, NULL, &write_set, &except_set, timeout_ms < 0 ? NULL : &tv);
        if (n <= 0) return sal_win_socket_fail(s, n == 0 ? WSAETIMEDOUT : WSAGetLastError());
        int size = sizeof(error);
        error = 0;
        if (getsockopt(s, SOL_SOCKET, SO_ERROR, (char *)&error, &size) == SOCKET_ERROR)
            return sal_win_socket_fail(s, WSAGetLastError());
        if (error) return sal_win_socket_fail(s, error);
    }
    nonblocking = 0;
    if (ioctlsocket(s, FIONBIO, &nonblocking) != 0)
        return sal_win_socket_fail(s, WSAGetLastError());
    return s;
}

static inline SOCKET sal_win_tcp_listen(const uint8_t addr[4], uint16_t port, int backlog) {
    if (!sal_win_net_init()) return INVALID_SOCKET;
    SOCKET s = WSASocketW(AF_INET, SOCK_STREAM, IPPROTO_TCP, NULL, 0, WSA_FLAG_NO_HANDLE_INHERIT);
    if (s == INVALID_SOCKET) return s;
    BOOL exclusive = TRUE;
    if (setsockopt(s, SOL_SOCKET, SO_EXCLUSIVEADDRUSE, (const char *)&exclusive,
                   sizeof(exclusive)) == SOCKET_ERROR)
        return sal_win_socket_fail(s, WSAGetLastError());
    struct sockaddr_in local;
    sal_win_sockaddr(&local, addr, port);
    if (bind(s, (struct sockaddr *)&local, sizeof(local)) == SOCKET_ERROR ||
        listen(s, backlog) == SOCKET_ERROR)
        return sal_win_socket_fail(s, WSAGetLastError());
    return s;
}

static inline SOCKET sal_win_tcp_accept(SOCKET listener) {
    SOCKET s = accept(listener, NULL, NULL);
    if (s == INVALID_SOCKET) return s;
    if (!SetHandleInformation((HANDLE)s, HANDLE_FLAG_INHERIT, 0))
        return sal_win_socket_fail(s, WSAEACCES);
    return s;
}

/* Preserve the recv convention: 0 means EOF (or a zero-length request),
 * SOCKET_ERROR is a failure, and positive results may be short. */
static inline int sal_win_tcp_read(SOCKET s, void *buf, size_t len, int timeout_ms) {
    if (!len) return 0;
    if (timeout_ms >= 0) {
        fd_set reads;
        FD_ZERO(&reads);
        FD_SET(s, &reads);
        struct timeval tv = {timeout_ms / 1000, (timeout_ms % 1000) * 1000};
        int n = select(0, &reads, NULL, NULL, &tv);
        if (n == 0) {
            WSASetLastError(WSAETIMEDOUT);
            return SOCKET_ERROR;
        }
        if (n < 0) return SOCKET_ERROR;
    }
    return recv(s, (char *)buf, len > INT_MAX ? INT_MAX : (int)len, 0);
}

static inline int sal_win_tcp_write(SOCKET s, const void *buf, size_t len) {
    if (!len) return 0;
    return send(s, (const char *)buf, len > INT_MAX ? INT_MAX : (int)len, 0);
}
#endif
