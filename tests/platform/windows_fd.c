/* Native: clang tests/platform/windows_fd.c -o windows_fd.exe -lws2_32 */
#include "../../runtime/windows/fd.h"
#include <assert.h>

int main(void) {
    HANDLE rd, wr;
    assert(CreatePipe(&rd, &wr, NULL, 0));
    int64_t r = sal_win_fd_insert(SAL_WIN_FD_HANDLE, (uintptr_t)rd);
    int64_t w = sal_win_fd_insert(SAL_WIN_FD_HANDLE, (uintptr_t)wr);
    assert(r >= 3 && w > r);
    SalWinFd *borrow = sal_win_fd_acquire(r);
    assert(borrow && borrow->native.handle == rd);
    int64_t wait = -1;
    assert(sal_win_read_enter(borrow, &wait) == 1);
    /* Holding the slot must not turn a finite timeout into an infinite wait.
     * Same-thread contention deterministically exercises the deadline. */
    wait = 0;
    assert(sal_win_read_enter(borrow, &wait) == 0);
    wait = 25;
    assert(sal_win_read_enter(borrow, &wait) == 0);
    sal_win_read_leave(borrow);
    wait = INT64_MAX;
    assert(sal_win_read_enter(borrow, &wait) == 1);
    assert(wait > INT_MAX);
    sal_win_read_leave(borrow);
    assert(sal_win_fd_close(r));
    assert(!sal_win_fd_close(r));
    assert(!sal_win_fd_acquire(r));
    DWORD n;
    assert(WriteFile(wr, "a", 1, &n, NULL) && n == 1);
    char c = 0;
    assert(ReadFile(borrow->native.handle, &c, 1, &n, NULL) && n == 1 && c == 'a');
    sal_win_fd_release(borrow);
    assert(sal_win_fd_close(w));

    uint8_t loopback[4] = {127,0,0,1};
    SOCKET socket = sal_win_tcp_listen(loopback, 0, 1);
    assert(socket != INVALID_SOCKET);
    int64_t s = sal_win_fd_insert(SAL_WIN_FD_SOCKET, (uintptr_t)socket);
    assert(s > w);
    borrow = sal_win_fd_acquire(s);
    assert(borrow && borrow->kind == SAL_WIN_FD_SOCKET && borrow->native.socket == socket);
    assert(sal_win_fd_close(s));
    assert(!sal_win_fd_acquire(s));
    sal_win_fd_release(borrow);
    return 0;
}
