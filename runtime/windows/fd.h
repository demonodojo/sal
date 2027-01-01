/* SPDX-License-Identifier: Apache-2.0 WITH LLVM-exception
 * Windows descriptors: SAL exposes small integer IDs, not native handles.
 * Keep borrowed entries alive across concurrent close; do not hold the
 * table lock while blocking in OS I/O. IDs are never recycled. */
#ifndef SAL_WINDOWS_FD_H
#define SAL_WINDOWS_FD_H
#include "net.h"
#include <stdlib.h>

typedef enum {
    SAL_WIN_FD_HANDLE,
    SAL_WIN_FD_SOCKET,
    SAL_WIN_FD_DIRECTORY
} SalWinFdKind;

typedef struct SalWinFd {
    int64_t id;
    SalWinFdKind kind;
    union { HANDLE handle; SOCKET socket; } native;
    size_t refs;
    SRWLOCK read_lock;
    CONDITION_VARIABLE read_ready;
    int read_busy;
    SRWLOCK file_lock;
    int file_lock_mode;
    SRWLOCK directory_lock;
    wchar_t *directory_path;
    HANDLE directory_search;
    WIN32_FIND_DATAW directory_data;
    int directory_state; /* 0 unstarted, 1 current entry, 2 exhausted */
    int64_t directory_error;
    struct SalWinFd *next;
} SalWinFd;

/* Include in the single Windows syscall translation unit. */
static SRWLOCK sal_win_fd_lock = SRWLOCK_INIT;
static INIT_ONCE sal_win_fd_once = INIT_ONCE_STATIC_INIT;
static SalWinFd *sal_win_fd_head;
static int64_t sal_win_fd_next = 3;

static inline void sal_win_fd_destroy(SalWinFd *entry) {
    if (entry->kind == SAL_WIN_FD_SOCKET)
        closesocket(entry->native.socket);
    else {
        if (entry->kind == SAL_WIN_FD_DIRECTORY) {
            if (entry->directory_search && entry->directory_search != INVALID_HANDLE_VALUE)
                FindClose(entry->directory_search);
            free(entry->directory_path);
        }
        CloseHandle(entry->native.handle);
    }
    free(entry);
}

static BOOL CALLBACK sal_win_fd_init(PINIT_ONCE once, PVOID param, PVOID *ctx) {
    (void)once; (void)param; (void)ctx;
    const DWORD slots[] = {STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE};
    SalWinFd *head = NULL;
    for (int i = 0; i < 3; ++i) {
        HANDLE source = GetStdHandle(slots[i]);
        if (!source || source == INVALID_HANDLE_VALUE) continue;
        HANDLE copy;
        if (!DuplicateHandle(GetCurrentProcess(), source, GetCurrentProcess(), &copy,
                             0, FALSE, DUPLICATE_SAME_ACCESS)) goto fail;
        SalWinFd *entry = (SalWinFd *)calloc(1, sizeof(*entry));
        if (!entry) {
            CloseHandle(copy);
            goto fail;
        }
        entry->id = i;
        entry->kind = SAL_WIN_FD_HANDLE;
        entry->native.handle = copy;
        entry->refs = 1;
        InitializeSRWLock(&entry->read_lock);
        InitializeConditionVariable(&entry->read_ready);
        InitializeSRWLock(&entry->file_lock);
        entry->next = head;
        head = entry;
    }
    sal_win_fd_head = head;
    return TRUE;
fail:
    while (head) {
        SalWinFd *next = head->next;
        sal_win_fd_destroy(head);
        head = next;
    }
    return FALSE;
}

static inline int sal_win_fd_ready(void) {
    return InitOnceExecuteOnce(&sal_win_fd_once, sal_win_fd_init, NULL, NULL) != 0;
}

/* On success the table takes ownership; on failure the caller retains it.
 * Signed 31-bit IDs keep the packed two-descriptor pipe ABI nonnegative. */
static inline int64_t sal_win_fd_insert_path(SalWinFdKind kind, uintptr_t native, wchar_t *path) {
    if (!sal_win_fd_ready()) return -1;
    SalWinFd *entry = (SalWinFd *)calloc(1, sizeof(*entry));
    if (!entry) return -1;
    entry->kind = kind;
    entry->directory_path = path;
    InitializeSRWLock(&entry->directory_lock);
    InitializeSRWLock(&entry->read_lock);
    InitializeConditionVariable(&entry->read_ready);
    InitializeSRWLock(&entry->file_lock);
    if (kind == SAL_WIN_FD_SOCKET) entry->native.socket = (SOCKET)native;
    else entry->native.handle = (HANDLE)native;
    entry->refs = 1;
    AcquireSRWLockExclusive(&sal_win_fd_lock);
    if (sal_win_fd_next > INT32_MAX) {
        ReleaseSRWLockExclusive(&sal_win_fd_lock);
        free(entry);
        return -1;
    }
    entry->id = sal_win_fd_next++;
    entry->next = sal_win_fd_head;
    sal_win_fd_head = entry;
    int64_t id = entry->id;
    ReleaseSRWLockExclusive(&sal_win_fd_lock);
    return id;
}

static inline int64_t sal_win_fd_insert(SalWinFdKind kind, uintptr_t native) {
    return sal_win_fd_insert_path(kind, native, NULL);
}

static inline SalWinFd *sal_win_fd_acquire(int64_t id) {
    if (id < 0 || !sal_win_fd_ready()) return NULL;
    AcquireSRWLockExclusive(&sal_win_fd_lock);
    SalWinFd *entry = sal_win_fd_head;
    while (entry && entry->id != id) entry = entry->next;
    if (entry) {
        if (entry->refs == SIZE_MAX) entry = NULL;
        else ++entry->refs;
    }
    ReleaseSRWLockExclusive(&sal_win_fd_lock);
    return entry;
}

static inline void sal_win_fd_release(SalWinFd *entry) {
    if (!entry) return;
    AcquireSRWLockExclusive(&sal_win_fd_lock);
    int destroy = --entry->refs == 0;
    ReleaseSRWLockExclusive(&sal_win_fd_lock);
    if (destroy) sal_win_fd_destroy(entry);
}

/* Reserve the reader slot without holding the SRW lock during I/O.
 * One deadline covers both contention and the actual operation. A
 * zero timeout polls the slot once. Negative means wait indefinitely. */
static inline int sal_win_read_enter(SalWinFd *entry, int64_t *timeout) {
    ULONGLONG start = GetTickCount64();
    AcquireSRWLockExclusive(&entry->read_lock);
    while (entry->read_busy) {
        int64_t remaining = sal_timeout_remaining(*timeout, GetTickCount64() - start);
        if (remaining == 0) {
            ReleaseSRWLockExclusive(&entry->read_lock);
            return 0;
        }
        int part = sal_timeout_chunk(remaining);
        DWORD wait = part < 0 ? INFINITE : (DWORD)part;
        if (!SleepConditionVariableSRW(&entry->read_ready, &entry->read_lock, wait, 0)) {
            DWORD error = GetLastError();
            if (error == ERROR_TIMEOUT) {
                if (sal_timeout_remaining(*timeout, GetTickCount64() - start) != 0) continue;
                ReleaseSRWLockExclusive(&entry->read_lock);
                return 0;
            }
            ReleaseSRWLockExclusive(&entry->read_lock);
            return -1;
        }
    }
    *timeout = sal_timeout_remaining(*timeout, GetTickCount64() - start);
    entry->read_busy = 1;
    ReleaseSRWLockExclusive(&entry->read_lock);
    return 1;
}

static inline void sal_win_read_leave(SalWinFd *entry) {
    AcquireSRWLockExclusive(&entry->read_lock);
    entry->read_busy = 0;
    WakeConditionVariable(&entry->read_ready);
    ReleaseSRWLockExclusive(&entry->read_lock);
}

static inline int sal_win_fd_close(int64_t id) {
    if (!sal_win_fd_ready()) return 0;
    AcquireSRWLockExclusive(&sal_win_fd_lock);
    SalWinFd **link = &sal_win_fd_head;
    while (*link && (*link)->id != id) link = &(*link)->next;
    SalWinFd *entry = *link;
    if (entry) *link = entry->next;
    ReleaseSRWLockExclusive(&sal_win_fd_lock);
    if (!entry) return 0;
    sal_win_fd_release(entry);
    return 1;
}
#endif
