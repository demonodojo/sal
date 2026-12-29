/* Native: clang tests/platform/windows_syscall_process.c runtime/windows/host_syscall.c -o windows_syscall_process.exe -lws2_32 -lbcrypt */
#include <windows.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <assert.h>
int64_t sal_os_syscall(int64_t,int64_t,int64_t,int64_t,int64_t,int64_t,int64_t);
#define PTR(p) ((int64_t)(uintptr_t)(p))
#define CALL(n,a,b,c,d) sal_os_syscall(n,a,b,c,d,0,0)
static int64_t spawn(const char *exe, const char *arg, int64_t out) {
    uint64_t tab[] = {(uint64_t)PTR(exe),strlen(exe),(uint64_t)PTR(arg),strlen(arg)};
    uint64_t opts[14] = {(uint64_t)PTR(exe),strlen(exe),0,0,(uint64_t)-12,
        (uint64_t)out,(uint64_t)-12,(uint64_t)PTR(tab),2,0,0,0,0,0};
    return CALL(22,PTR(opts),0,0,0);
}
int main(int argc, char **argv) {
    if (argc == 2) {
        if (!strcmp(argv[1],"sleep")) { Sleep(60000); return 99; }
        assert(!strcmp(argv[1],"child & test"));
        fputs("ok",stdout);
        return 37;
    }
    wchar_t wide[32768];
    DWORD n=GetModuleFileNameW(NULL,wide,sizeof(wide)/sizeof(*wide));
    assert(n>0 && n<sizeof(wide)/sizeof(*wide));
    int size=WideCharToMultiByte(CP_UTF8,WC_ERR_INVALID_CHARS,wide,-1,NULL,0,NULL,NULL);
    assert(size>0);
    char *exe=malloc((size_t)size);
    assert(exe && WideCharToMultiByte(CP_UTF8,WC_ERR_INVALID_CHARS,wide,-1,exe,size,NULL,NULL));
    int64_t pipe=CALL(21,0,0,0,0);
    assert(pipe>=0);
    int64_t rd=pipe & UINT32_MAX, wr=pipe>>32;
    int64_t pid=spawn(exe,"child & test",wr);
    assert(pid>0 && CALL(4,wr,0,0,0)==0);
    assert(CALL(11,pid,0,0,0)==((pid<<8)|37));
    assert(CALL(11,pid,0,0,0)==-10);
    char buf[16]={0};
    assert(CALL(1,rd,PTR(buf),sizeof(buf),0)==2 && !strcmp(buf,"ok"));
    assert(CALL(1,rd,PTR(buf),sizeof(buf),0)==0);
    assert(CALL(4,rd,0,0,0)==0);
    pid=spawn(exe,"sleep",-12);
    assert(pid>0 && CALL(52,pid,0,0,0)==0);
    assert(CALL(52,pid,15,0,0)==-38);
    assert(CALL(52,pid,9,0,0)==0);
    assert(CALL(11,pid,0,0,0)==((pid<<8)|1));
    assert(CALL(52,pid,0,0,0)==-3);
    free(exe);
    return 0;
}
