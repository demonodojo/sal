/* Native: clang tests/platform/windows_syscall_fs.c runtime/windows/host_syscall.c -o windows_syscall_fs.exe -lws2_32 -lbcrypt */
#include <windows.h>
#include <stdint.h>
#include <assert.h>
#include <stdio.h>
#include <string.h>
int64_t sal_os_syscall(int64_t,int64_t,int64_t,int64_t,int64_t,int64_t,int64_t);
#define PTR(p) ((int64_t)(uintptr_t)(p))
#define CALL(n,a,b,c,d) sal_os_syscall(n,a,b,c,d,0,0)
#define PATH(n,p,c,d) CALL(n,PTR(p),(int64_t)strlen(p),c,d)
int main(void) {
    char dir[96], file[160], dest[160];
    snprintf(dir,sizeof(dir),"sal-sysfs-%lu",(unsigned long)GetCurrentProcessId());
    snprintf(file,sizeof(file),"%s/a \xc3\xb1.txt",dir);
    snprintf(dest,sizeof(dest),"%s/b.txt",dir);
    assert(PATH(8,dir,0,0)==0);
    int64_t fd=PATH(3,file,1|4|8,0);
    assert(fd>=3);
    assert(CALL(2,fd,PTR("abc"),3,0)==3);
    assert(CALL(4,fd,0,0,0)==0);
    fd=PATH(3,file,1|2,0);
    assert(fd>=3 && CALL(2,fd,PTR("d"),1,0)==1);
    assert(CALL(4,fd,0,0,0)==0);
    unsigned char stat[32];
    assert(PATH(6,file,PTR(stat),sizeof(stat))==0);
    uint64_t size;
    memcpy(&size,stat+8,8);
    assert(size==4 && stat[24]==1);
    fd=PATH(3,file,1|2|8,0);
    assert(fd>=3 && CALL(2,fd,PTR("xy"),2,0)==2);
    assert(CALL(2,fd,PTR("z"),1,0)==1);
    assert(CALL(4,fd,0,0,0)==0);
    assert(PATH(6,file,PTR(stat),sizeof(stat))==0);
    memcpy(&size,stat+8,8);
    assert(size==3);
    fd=PATH(3,file,0,0);
    char data[4]={0};
    assert(fd>=3 && CALL(1,fd,PTR(data),3,0)==3);
    assert(!strcmp(data,"xyz") && CALL(4,fd,0,0,0)==0);
    assert(PATH(6,dir,PTR(stat),sizeof(stat))==0 && stat[24]==2);
    fd=PATH(3,dir,0,0);
    assert(fd>=3);
    unsigned char ent[272];
    int found=0;
    int64_t n;
    while ((n=CALL(7,fd,PTR(ent),sizeof(ent),0))>0) {
        const char *name="a \xc3\xb1.txt";
        if (ent[9]==strlen(name) && !memcmp(ent+10,name,ent[9])) found=1;
    }
    assert(n==0 && found);
    assert(CALL(4,fd,0,0,0)==0);
    assert(PATH(70,file,PTR(dest),strlen(dest))==0);
    assert(PATH(9,dest,0,0)==0);
    assert(RemoveDirectoryA(dir));
    return 0;
}
