/* Native: clang tests/platform/windows_syscall_lock.c runtime/windows/host_syscall.c -o windows_syscall_lock.exe -lws2_32 -lbcrypt */
#include <windows.h>
#include <stdint.h>
#include <assert.h>
#include <stdio.h>
#include <string.h>
int64_t sal_os_syscall(int64_t,int64_t,int64_t,int64_t,int64_t,int64_t,int64_t);
#define PTR(p) ((int64_t)(uintptr_t)(p))
#define CALL(n,a,b,c,d) sal_os_syscall(n,a,b,c,d,0,0)
int main(void) {
    int64_t pipe=CALL(21,0,0,0,0);
    assert(pipe>=0);
    int64_t rd=pipe & UINT32_MAX, wr=pipe>>32;
    char buf[16]={0};
    assert(CALL(32,rd,PTR(buf),sizeof(buf),0)==-11);
    assert(CALL(32,rd,PTR(buf),sizeof(buf),20)==-11);
    assert(CALL(2,wr,PTR("ok"),2,0)==2);
    assert(CALL(32,rd,PTR(buf),sizeof(buf),100)==2 && !strcmp(buf,"ok"));
    assert(CALL(4,wr,0,0,0)==0);
    assert(CALL(32,rd,PTR(buf),sizeof(buf),100)==0);
    assert(CALL(4,rd,0,0,0)==0);
    char path[96];
    snprintf(path,sizeof(path),"sal-lock-%lu.tmp",(unsigned long)GetCurrentProcessId());
    int64_t a=CALL(3,PTR(path),strlen(path),1|4|16,0);
    int64_t b=CALL(3,PTR(path),strlen(path),1,0);
    assert(a>=3 && b>=3);
    assert(CALL(93,a,2,0,0)==0);
    assert(CALL(93,a,2,0,0)==0);
    assert(CALL(93,b,2|4,0,0)==-11);
    assert(CALL(93,a,8,0,0)==0);
    assert(CALL(93,b,2|4,0,0)==0);
    assert(CALL(93,b,1,0,0)==-38);
    assert(CALL(4,b,0,0,0)==0);
    assert(CALL(93,a,2|4,0,0)==0);
    assert(CALL(93,a,8,0,0)==0);
    assert(CALL(4,a,0,0,0)==0);
    assert(CALL(9,PTR(path),strlen(path),0,0)==0);
    return 0;
}
