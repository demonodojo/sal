/* Regression: simultaneous directory streams beyond the old 64-slot table. */
#ifndef _GNU_SOURCE
#define _GNU_SOURCE
#endif
#include "../../runtime/host_syscall_abi.h"
#include <assert.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
int64_t sal_os_syscall(int64_t,int64_t,int64_t,int64_t,int64_t,int64_t,int64_t);
#define PTR(p) ((int64_t)(uintptr_t)(p))
#define CALL(n,a,b,c) sal_os_syscall(n,a,b,c,0,0,0)
static int64_t open_dir(const char *path) {
    return CALL(SOSO_SYS_OPEN,PTR(path),strlen(path),SOSO_O_RDONLY);
}
static int read_dir(int64_t fd, SosoDirent *entry) {
    return (int)CALL(SOSO_SYS_GETDENTS,fd,PTR(entry),sizeof(*entry));
}
int main(void) {
    char dir[] = "/tmp/sal-dir-test-XXXXXX";
    assert(mkdtemp(dir));
    char marker[sizeof(dir)+sizeof("/marker")];
    snprintf(marker,sizeof(marker),"%s/marker",dir);
    int f = open(marker,O_CREAT|O_WRONLY,0600);
    assert(f>=0 && close(f)==0);
    int64_t ids[96];
    SosoDirent entry;
    for (size_t i=0;i<96;++i) {
        ids[i]=open_dir(dir);
        assert(ids[i]>=0);
        assert(read_dir(ids[i],&entry)==sizeof(entry));
    }
    for (size_t i=0;i<96;++i) {
        int n, count=1;
        while ((n=read_dir(ids[i],&entry))>0) ++count;
        assert(n==0 && count==3);
        assert(read_dir(ids[i],&entry)==0);
        assert(CALL(SOSO_SYS_CLOSE,ids[i],0,0)==0);
    }
    int64_t again=open_dir(dir);
    assert(again>=0 && read_dir(again,&entry)==sizeof(entry));
    assert(CALL(SOSO_SYS_CLOSE,again,0,0)==0);
    assert(unlink(marker)==0 && rmdir(dir)==0);
    return 0;
}
