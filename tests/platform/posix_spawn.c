/* Native POSIX process ABI test. Link with runtime/soso/linux_host_syscall.c. */
#ifndef _GNU_SOURCE
#define _GNU_SOURCE
#endif
#include "../../runtime/host_syscall_abi.h"
#include <assert.h>
#include <errno.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <sys/stat.h>
int64_t sal_os_syscall(int64_t,int64_t,int64_t,int64_t,int64_t,int64_t,int64_t);
#define PTR(p) ((uint64_t)(uintptr_t)(p))
#define CALL(n,a,b,c) sal_os_syscall(n,a,b,c,0,0,0)
static SosoArg arg(const char *s) {
    SosoArg v = {PTR(s),strlen(s)};
    return v;
}
int main(int argc, char **argv) {
    if (argc > 1) {
        if (!strcmp(argv[1],"environment")) {
            assert(argc == 302);
            for (int i = 2; i < argc; ++i) assert(!strcmp(argv[i],"a b"));
            assert(!strcmp(getenv("SAL_ENV_TEST"),"\xc3\xb1\xe6\xb0\xb4!"));
            assert(getenv("SAL_EMPTY") && !*getenv("SAL_EMPTY"));
            assert(!getenv("SAL_PARENT_ONLY"));
            assert(access("cwd-marker",R_OK) == 0);
            fputs("ok",stdout);
            return 42;
        }
        assert(!strcmp(argv[1],"inherited"));
        assert(!strcmp(getenv("SAL_PARENT_ONLY"),"parent"));
        return 37;
    }
    char *exe = realpath(argv[0],NULL);
    assert(exe && setenv("SAL_PARENT_ONLY","parent",1)==0);
    char cwd[] = "/tmp/sal spawn test-XXXXXX";
    assert(mkdtemp(cwd));
    size_t n = strlen(cwd);
    char *marker = malloc(n+sizeof("/cwd-marker"));
    assert(marker);
    memcpy(marker,cwd,n);
    memcpy(marker+n,"/cwd-marker",sizeof("/cwd-marker"));
    FILE *f = fopen(marker,"wb");
    assert(f && fclose(f)==0);
    SosoArg args[302];
    args[0]=arg(exe);
    args[1]=arg("environment");
    for (size_t i=2;i<302;++i) args[i]=arg("a b");
    SosoArg env[] = {arg("SAL_ENV_TEST=\xc3\xb1\xe6\xb0\xb4!"),
                     arg("SAL_EMPTY="),arg("SAL_ENV_TEST=duplicate")};
    int64_t pipe = CALL(SOSO_SYS_PIPE,0,0,0);
    assert(pipe>=0);
    int64_t rd=(uint32_t)pipe,wr=pipe>>32;
    SosoSpawnIo opts = {0};
    opts.path_ptr=PTR(exe); opts.path_len=strlen(exe);
    opts.stdin_fd=(uint64_t)SOSO_FD_CLOSED;
    opts.stdout_fd=(uint64_t)wr;
    opts.stderr_fd=(uint64_t)SOSO_FD_INHERIT;
    opts.argv_ptr=PTR(args); opts.argv_count=302;
    opts.envp_ptr=PTR(env); opts.envp_count=3;
    opts.cwd_ptr=PTR(cwd); opts.cwd_len=strlen(cwd);
    assert(CALL(SOSO_SYS_SPAWN_IO,PTR(&opts),0,0)==-EINVAL);
    opts.envp_count=2;
    int64_t pid=CALL(SOSO_SYS_SPAWN_IO,PTR(&opts),0,0);
    assert(pid>0 && CALL(SOSO_SYS_CLOSE,wr,0,0)==0);
    char buf[16]={0};
    size_t pos=0;
    for (;;) {
        int64_t k=CALL(SOSO_SYS_READ,rd,PTR(buf+pos),sizeof(buf)-pos);
        assert(k>=0);
        if (!k) break;
        pos+=(size_t)k;
        assert(pos<sizeof(buf));
    }
    assert(pos==2 && !strcmp(buf,"ok"));
    assert(CALL(SOSO_SYS_CLOSE,rd,0,0)==0);
    assert(CALL(SOSO_SYS_WAIT,pid,0,0)==((pid<<8)|42));
    assert(!strcmp(getenv("SAL_PARENT_ONLY"),"parent"));
    args[1]=arg("inherited");
    opts.argv_count=2; opts.envp_ptr=0; opts.envp_count=0;
    opts.stdout_fd=(uint64_t)SOSO_FD_CLOSED;
    pid=CALL(SOSO_SYS_SPAWN_IO,PTR(&opts),0,0);
    assert(pid>0 && CALL(SOSO_SYS_WAIT,pid,0,0)==((pid<<8)|37));
    assert(unlink(marker)==0 && rmdir(cwd)==0);
    free(marker); free(exe);
    return 0;
}
