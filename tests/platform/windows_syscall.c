/* Native: clang tests/platform/windows_syscall.c runtime/windows/host_syscall.c -o windows_syscall.exe -lws2_32 -lbcrypt */
#include <stdint.h>
#include <assert.h>
#include <string.h>
int64_t sal_os_syscall(int64_t, int64_t, int64_t, int64_t, int64_t, int64_t, int64_t);
#define CALL(n,a,b,c,d) sal_os_syscall(n,a,b,c,d,0,0)
#define PTR(p) ((int64_t)(uintptr_t)(p))

int main(void) {
    int64_t packed = CALL(21,0,0,0,0);
    assert(packed >= 0);
    int64_t rd = packed & UINT32_MAX, wr = packed >> 32;
    assert(CALL(2,wr,PTR("ok"),2,0) == 2);
    assert(CALL(4,wr,0,0,0) == 0);
    char buf[16] = {0};
    assert(CALL(1,rd,PTR(buf),sizeof(buf),0) == 2);
    assert(!strcmp(buf,"ok"));
    assert(CALL(1,rd,PTR(buf),sizeof(buf),0) == 0);
    assert(CALL(4,rd,0,0,0) == 0);
    assert(CALL(4,rd,0,0,0) == -9);
    unsigned char ip[4];
    assert(CALL(40,PTR("127.0.0.1"),9,PTR(ip),0) == 0);
    const unsigned char expected[] = {127,0,0,1};
    assert(!memcmp(ip,expected,4));
    assert(CALL(78,PTR(buf),sizeof(buf),0,0) == sizeof(buf));
    assert(CALL(78,0,1,0,0) == -14);
    assert(CALL(999,0,0,0,0) == -38);
    return 0;
}
