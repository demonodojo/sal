/* Verify SAL-created sockets and pipes do not survive exec by default.
 * Also exercise 64-bit timeouts using immediately available data. */
#ifndef _GNU_SOURCE
#define _GNU_SOURCE
#endif
#include "../../runtime/host_syscall_abi.h"
#include "../../runtime/host_errno.h"
#include <assert.h>
#include <errno.h>
#include <fcntl.h>
#include <inttypes.h>
#include <netinet/in.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <unistd.h>

int64_t sal_os_syscall(int64_t,int64_t,int64_t,int64_t,int64_t,int64_t,int64_t);
#define PTR(p) ((int64_t)(uintptr_t)(p))
#define CALL(n,a,b,c,d) sal_os_syscall(n,a,b,c,d,0,0)

static SosoArg arg(const char *s) {
    SosoArg a = {(uint64_t)PTR(s),strlen(s)};
    return a;
}

int main(int argc, char **argv) {
    if (argc > 1) {
        for (int i = 1; i < argc; ++i) {
            int fd = atoi(argv[i]);
            assert(fd >= 3);
            assert(fcntl(fd,F_GETFD) == -1 && errno == EBADF);
        }
        return 42;
    }
    int64_t listener = CALL(SOSO_SYS_TCP_LISTEN,0,0,0,0);
    assert(listener >= 3 && listener <= INT32_MAX);
    struct sockaddr_in local = {0};
    socklen_t len = sizeof(local);
    assert(getsockname((int)listener,(struct sockaddr *)&local,&len)==0);
    assert(CALL(SOSO_SYS_TCP_ACCEPT,listener,0,0,0)==listener);
    SosoSockAddr address = {{127,0,0,1},ntohs(local.sin_port),0};
    int64_t client = CALL(SOSO_SYS_TCP_CONNECT,PTR(&address),INT64_MAX,0,0);
    assert(client >= 3);
    int64_t server = CALL(SOSO_SYS_TCP_ACCEPT,listener,INT64_MAX,0,0);
    assert(server >= 3 && server != listener);
    assert(CALL(SOSO_SYS_WRITE,client,PTR("x"),1,0)==1);
    char byte = 0;
    assert(CALL(SOSO_SYS_READ_TIMEOUT,server,PTR(&byte),1,INT64_MAX)==1 && byte=='x');
    assert(CALL(SOSO_SYS_READ_TIMEOUT,server,PTR(&byte),1,0)==-SAL_EAGAIN);
    int64_t pipe = CALL(SOSO_SYS_PIPE,0,0,0,0);
    assert(pipe >= 0);
    int64_t ids[] = {listener,client,server,(uint32_t)pipe,pipe>>32};
    char *exe = realpath(argv[0],NULL);
    assert(exe);
    SosoArg args[6];
    args[0] = arg(exe);
    char numbers[5][32];
    for (size_t i = 0; i < 5; ++i) {
        assert(fcntl((int)ids[i],F_GETFD)&FD_CLOEXEC);
        snprintf(numbers[i],sizeof(numbers[i]),"%" PRId64,ids[i]);
        args[i+1] = arg(numbers[i]);
    }
    SosoSpawnIo opts = {0};
    opts.path_ptr = (uint64_t)PTR(exe);
    opts.path_len = strlen(exe);
    opts.stdin_fd = opts.stdout_fd = opts.stderr_fd = (uint64_t)SOSO_FD_INHERIT;
    opts.argv_ptr = (uint64_t)PTR(args);
    opts.argv_count = 6;
    int64_t pid = CALL(SOSO_SYS_SPAWN_IO,PTR(&opts),0,0,0);
    assert(pid > 0);
    assert(CALL(SOSO_SYS_WAIT,pid,0,0,0)==((pid<<8)|42));
    for (size_t i = 0; i < 5; ++i) assert(CALL(SOSO_SYS_CLOSE,ids[i],0,0,0)==0);
    free(exe);
    return 0;
}
