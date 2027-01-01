/* Native: clang tests/platform/windows_net.c -o windows_net.exe -lws2_32 -lbcrypt */
#include "../../runtime/windows/net.h"
#include "../../runtime/windows/random.h"
#include <assert.h>

int main(void) {
    uint8_t loopback[4] = {127, 0, 0, 1};
    SOCKET listener = sal_win_tcp_listen(loopback, 0, 4);
    assert(listener != INVALID_SOCKET);
    struct sockaddr_in local;
    int n = sizeof(local);
    assert(getsockname(listener, (struct sockaddr *)&local, &n) == 0);
    SOCKET client = sal_win_tcp_connect(loopback, ntohs(local.sin_port), 2000);
    assert(client != INVALID_SOCKET);
    SOCKET server = sal_win_tcp_accept(listener);
    assert(server != INVALID_SOCKET);
    char buf[16] = {0};
    assert(sal_win_tcp_read(server, buf, sizeof(buf), 0) == SOCKET_ERROR);
    assert(WSAGetLastError() == WSAETIMEDOUT);
    assert(sal_win_tcp_write(client, "x", 1) == 1);
    assert(sal_win_tcp_read(server, buf, sizeof(buf), INT64_MAX) == 1 && buf[0] == 'x');
    assert(shutdown(client, SD_SEND) == 0);
    assert(sal_win_tcp_read(server, buf, sizeof(buf), 2000) == 0);
    assert(closesocket(server) == 0);
    assert(closesocket(client) == 0);
    assert(closesocket(listener) == 0);
    unsigned char random[64];
    assert(sal_win_random(random, sizeof(random)) == 0);
    assert(sal_win_random(NULL, 0) == 0);
    assert(sal_win_random(NULL, 1) < 0);
    return 0;
}
