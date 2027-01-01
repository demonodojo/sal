/* SPDX-License-Identifier: Apache-2.0 WITH LLVM-exception
 * Host syscall wire ABI: shared by POSIX and Win32. Values mirror std/io/abi.sal.
 * Do not substitute native handles, long, size_t or platform struct stat.
 */
#ifndef SAL_HOST_SYSCALL_ABI_H
#define SAL_HOST_SYSCALL_ABI_H
#include <stdint.h>
#include <stddef.h>

enum {
    SOSO_SYS_READ = 1,
    SOSO_SYS_WRITE = 2,
    SOSO_SYS_OPEN = 3,
    SOSO_SYS_CLOSE = 4,
    SOSO_SYS_STAT = 6,
    SOSO_SYS_GETDENTS = 7,
    SOSO_SYS_MKDIR = 8,
    SOSO_SYS_UNLINK = 9,
    SOSO_SYS_WAIT = 11,
    SOSO_SYS_SLEEP_MS = 13,
    SOSO_SYS_PIPE = 21,
    SOSO_SYS_SPAWN_IO = 22,
    SOSO_SYS_CHDIR = 23,
    SOSO_SYS_GETCWD = 24,
    SOSO_SYS_TCP_CONNECT = 29,
    SOSO_SYS_TCP_LISTEN = 30,
    SOSO_SYS_TCP_ACCEPT = 31,
    SOSO_SYS_READ_TIMEOUT = 32,
    SOSO_SYS_DNS_RESOLVE = 40,
    SOSO_SYS_KILL = 52,
    SOSO_SYS_RENAME = 70,
    SOSO_SYS_GETENV = 83,
    SOSO_SYS_CLOCK_GETTIME = 72,
    SOSO_SYS_GETRANDOM = 78,
    SOSO_SYS_UPTIME_MS = 28,
    SOSO_SYS_FLOCK = 93,
    SOSO_CLOCK_REALTIME = 0,
    SOSO_CLOCK_MONOTONIC = 1,
    SOSO_O_RDONLY = 0,
    SOSO_O_WRONLY = 1,
    SOSO_O_APPEND = 2,
    SOSO_O_CREAT = 4,
    SOSO_O_TRUNC = 8,
    SOSO_O_EXCL = 16,
    SOSO_FT_FILE = 1,
    SOSO_FT_DIR = 2,
    SOSO_DIRENT_SIZE = 272,
    SOSO_SPAWNIO_SIZE = 112,
    SOSO_FD_INHERIT = (int64_t)-1,
    SOSO_FD_CLOSED = (int64_t)-12,
};

typedef struct {
    uint64_t ino;
    uint8_t file_type;
    uint8_t name_len;
    uint8_t name[255];
    uint8_t _pad[7];
} SosoDirent;

typedef struct {
    uint64_t ino;
    uint64_t size;
    uint64_t mtime;
    uint8_t file_type;
    uint8_t _pad[7];
} SosoStat;

typedef struct {
    uint8_t addr[4];
    uint16_t port;
    uint16_t _pad;
} SosoSockAddr;

typedef struct {
    uint64_t path_ptr;
    uint64_t path_len;
    uint64_t args_ptr;
    uint64_t args_len;
    uint64_t stdin_fd;
    uint64_t stdout_fd;
    uint64_t stderr_fd;
    uint64_t argv_ptr;
    uint64_t argv_count;
    uint64_t envp_ptr;
    uint64_t envp_count;
    uint64_t log_fd;
    uint64_t cwd_ptr;
    uint64_t cwd_len;
} SosoSpawnIo;

typedef struct {
    uint64_t ptr, len;
} SosoArg;

#define SAL_ABI_SIZE(type, size) _Static_assert(sizeof(type) == (size), #type " size")
#define SAL_ABI_OFF(type, field, off) _Static_assert(offsetof(type, field) == (off), #type "." #field " offset")
SAL_ABI_SIZE(SosoStat, 32);
SAL_ABI_OFF(SosoStat, ino, 0);
SAL_ABI_OFF(SosoStat, size, 8);
SAL_ABI_OFF(SosoStat, mtime, 16);
SAL_ABI_OFF(SosoStat, file_type, 24);
SAL_ABI_SIZE(SosoDirent, SOSO_DIRENT_SIZE);
SAL_ABI_OFF(SosoDirent, ino, 0);
SAL_ABI_OFF(SosoDirent, file_type, 8);
SAL_ABI_OFF(SosoDirent, name_len, 9);
SAL_ABI_OFF(SosoDirent, name, 10);
SAL_ABI_SIZE(SosoSockAddr, 8);
SAL_ABI_OFF(SosoSockAddr, addr, 0);
SAL_ABI_OFF(SosoSockAddr, port, 4);
SAL_ABI_SIZE(SosoSpawnIo, SOSO_SPAWNIO_SIZE);
SAL_ABI_OFF(SosoSpawnIo, path_ptr, 0);
SAL_ABI_OFF(SosoSpawnIo, path_len, 8);
SAL_ABI_OFF(SosoSpawnIo, args_ptr, 16);
SAL_ABI_OFF(SosoSpawnIo, args_len, 24);
SAL_ABI_OFF(SosoSpawnIo, stdin_fd, 32);
SAL_ABI_OFF(SosoSpawnIo, stdout_fd, 40);
SAL_ABI_OFF(SosoSpawnIo, stderr_fd, 48);
SAL_ABI_OFF(SosoSpawnIo, argv_ptr, 56);
SAL_ABI_OFF(SosoSpawnIo, argv_count, 64);
SAL_ABI_OFF(SosoSpawnIo, envp_ptr, 72);
SAL_ABI_OFF(SosoSpawnIo, envp_count, 80);
SAL_ABI_OFF(SosoSpawnIo, log_fd, 88);
SAL_ABI_OFF(SosoSpawnIo, cwd_ptr, 96);
SAL_ABI_OFF(SosoSpawnIo, cwd_len, 104);
SAL_ABI_SIZE(SosoArg, 16);
SAL_ABI_OFF(SosoArg, ptr, 0);
SAL_ABI_OFF(SosoArg, len, 8);
#undef SAL_ABI_SIZE
#undef SAL_ABI_OFF
#endif
