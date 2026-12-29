/* Native: clang tests/platform/windows_syscall_env.c runtime/windows/host_syscall.c -o windows_syscall_env.exe -lws2_32 -lbcrypt */
#include <windows.h>
#include <stdint.h>
#include <assert.h>
#include <string.h>
int64_t sal_os_syscall(int64_t,int64_t,int64_t,int64_t,int64_t,int64_t,int64_t);
#define PTR(p) ((int64_t)(uintptr_t)(p))
#define CALL(n,a,b,c,d) sal_os_syscall(n,a,b,c,d,0,0)
int main(void) {
    char cwd[32768], current[32768], env[64];
    assert(CALL(24,PTR(cwd),sizeof(cwd),0,0)==PTR(cwd));
    assert(!strchr(cwd,'\\'));
    assert(CALL(23,PTR("."),1,0,0)==0);
    assert(CALL(24,PTR(current),sizeof(current),0,0)==PTR(current));
    assert(!strcmp(cwd,current));
    const char *name="SAL_NATIVE_ABI_TEST_9971";
    assert(SetEnvironmentVariableW(L"SAL_NATIVE_ABI_TEST_9971",L"\x00f1\x6c34"));
    assert(CALL(83,PTR(name),strlen(name),PTR(env),sizeof(env))==5);
    assert(!strcmp(env,"\xc3\xb1\xe6\xb0\xb4"));
    assert(CALL(83,PTR(name),strlen(name),PTR(env),2)==-34);
    assert(SetEnvironmentVariableW(L"SAL_NATIVE_ABI_TEST_9971",NULL));
    assert(CALL(83,PTR(name),strlen(name),PTR(env),sizeof(env))==0);
    int64_t a[2], b[2];
    assert(CALL(72,0,PTR(a),0,0)==0 && a[0]>0 && a[1]>=0 && a[1]<1000000000);
    assert(CALL(72,1,PTR(a),0,0)==0);
    int64_t uptime=CALL(28,0,0,0,0);
    assert(CALL(13,20,0,0,0)==0);
    assert(CALL(72,1,PTR(b),0,0)==0);
    assert(b[0]>a[0] || (b[0]==a[0] && b[1]>=a[1]));
    assert(CALL(28,0,0,0,0)>=uptime);
    assert(CALL(13,-1,0,0,0)==-22);
    return 0;
}
