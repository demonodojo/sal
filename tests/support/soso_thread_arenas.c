/* One arena stack per thread on soso (`SAL_SOSO`). Runs on the host over soso_host_shim.c and,
 * linked with the SDK, inside soso. The exit code says which check failed. */
#include "../../runtime/sal_runtime.h"
#include "../../runtime/soso/platform.h"

enum { STACK = 1024 * 1024, ROUNDS = 200, MANY = 10000 };

typedef struct {
    int64_t id;
    void *out;
    int failed;
    int done; /* a thread that dies halfway is not a pass: soso still joins it */
} Job;

/* `run(job)` as the body of a new thread. */
typedef struct {
    void (*run)(void *);
    void *job;
} Start;

static void in_state(void *vp) {
    Start *s = vp;
    sal_thread_state_run(s->run, s->job);
}

static int64_t spawn(Start *s, void (*run)(void *), void *job) {
    s->run = run;
    s->job = job;
    return sal_os_thread_spawn(in_state, s, STACK);
}

/* A door that stays open once it is. */
static void door_open(uint32_t *d) {
    __atomic_store_n(d, 1, __ATOMIC_RELEASE);
    sal_os_futex_wake(d, 64);
}
static void door_wait(uint32_t *d) {
    while (__atomic_load_n(d, __ATOMIC_ACQUIRE) == 0) {
        sal_os_futex_wait(d, 0);
    }
}

/* A List[String] with `n` strings that depend on `seed`, in the innermost region. */
static void *fill(int64_t seed, int64_t n) {
    void *l = sal_list_new_desc("+s");
    for (int64_t i = 0; i < n; i++) {
        sal_list_push(l, (int64_t)(intptr_t)sal_int_to_str(seed * 1000000 + i));
    }
    return l;
}

static int holds(void *l, int64_t seed, int64_t n) {
    if (sal_list_len(l) != n) {
        return 0;
    }
    for (int64_t i = 0; i < n; i++) {
        char *want = sal_int_to_str(seed * 1000000 + i);
        if (strcmp((const char *)(intptr_t)sal_list_get(l, i), want) != 0) {
            return 0;
        }
        sal_free(want);
    }
    return 1;
}

/* Arenas, nested arenas and fused regions open and close at the same time in every thread,
 * each with its own sizes. */
static void churn(void *vp) {
    Job *j = vp;
    for (int64_t r = 0; r < ROUNDS; r++) {
        int64_t n = 20 + j->id * 17 + r % 13;
        sal_arena_enter();
        void *outer = fill(j->id, n);
        sal_arena_enter();
        void *inner = fill(j->id + 100, n / 2);
        if (!holds(inner, j->id + 100, n / 2)) {
            j->failed = 1;
        }
        sal_arena_leave();
        if (!holds(outer, j->id, n)) {
            j->failed = 2;
        }
        sal_arena_leave();

        int64_t *heap = sal_place_malloc(64, 0);
        sal_region_begin(0, 64);
        int64_t *t = sal_place_malloc(32, 0);
        *t = *heap = j->id;
        if (*t != j->id || *heap != j->id) {
            j->failed = 3;
        }
        sal_region_end(0);
        sal_place_free(heap);
    }
    j->done = 1;
}

static uint32_t g_b_ready, g_a_left;

/* Opens and closes its arena while `stays` has data in its own. */
static void leaves(void *vp) {
    Job *j = vp;
    door_wait(&g_b_ready);
    sal_arena_enter();
    fill(j->id, 5000);
    sal_arena_leave();
    j->done = 1;
    door_open(&g_a_left);
}

static void stays(void *vp) {
    Job *j = vp;
    sal_arena_enter();
    void *l = fill(j->id, 3000);
    door_open(&g_b_ready);
    door_wait(&g_a_left);
    if (!holds(l, j->id, 3000)) {
        j->failed = 1;
    }
    /* A value kept by a container from outside the region. */
    int64_t s = (int64_t)(intptr_t)sal_int_to_str(424242);
    sal_list_push(j->out, sal_arena_export(j->out, s, 1, NULL));
    sal_arena_leave();
    j->done = 1;
}

/* A new thread does not see the arena that its parent has open: what it hands back is on the
 * system heap. */
static void no_inherit(void *vp) {
    Job *j = vp;
    j->out = fill(j->id, 50);
}

static void brief(void *vp) {
    Job *j = vp;
    sal_arena_enter();
    void *l = fill(j->id, 1500);
    j->failed = sal_list_len(l) != 1500;
    sal_arena_leave();
    j->done = 1;
}

#ifdef SAL_TEST_HOST
int64_t sal_test_live_blocks(void);
#else
static int64_t sal_test_live_blocks(void) { return 0; }
#endif

int main(int argc, const char **argv) {
    sal_runtime_init(argc, argv);

    enum { N = 8 };
    Job job[N];
    Start start[N];
    int64_t h[N];
    memset(job, 0, sizeof job);
    for (int i = 0; i < N; i++) {
        job[i].id = i + 1;
        h[i] = spawn(&start[i], churn, &job[i]);
        if (h[i] <= 0) {
            return 10;
        }
    }
    for (int i = 0; i < N; i++) {
        sal_os_thread_join(h[i]);
        if (job[i].failed || !job[i].done) {
            return 11 + job[i].failed;
        }
    }

    memset(job, 0, sizeof job);
    job[0].id = 1;
    job[1].id = 2;
    job[1].out = sal_list_new_desc("+s");
    h[0] = spawn(&start[0], leaves, &job[0]);
    h[1] = spawn(&start[1], stays, &job[1]);
    sal_os_thread_join(h[0]);
    sal_os_thread_join(h[1]);
    if (job[1].failed || !job[0].done || !job[1].done) {
        return 20;
    }
    if (sal_list_len(job[1].out) != 1 ||
        strcmp((const char *)(intptr_t)sal_list_get(job[1].out, 0), "424242") != 0) {
        return 21;
    }
    sal_list_free(job[1].out);

    job[2].id = 3;
    sal_arena_enter();
    h[2] = spawn(&start[2], no_inherit, &job[2]);
    sal_os_thread_join(h[2]);
    sal_arena_leave();
    if (!holds(job[2].out, 3, 50)) {
        return 30;
    }
    sal_list_free(job[2].out);

    int64_t before = sal_test_live_blocks();
    for (int i = 0; i < MANY; i++) {
        job[0].done = 0;
        int64_t t = spawn(&start[0], brief, &job[0]);
        if (t <= 0 || sal_os_thread_join(t) != 0 || job[0].failed || !job[0].done) {
            return 40;
        }
    }
    if (sal_test_live_blocks() != before) {
        return 41;
    }
    printf("soso arenas ok\n");
    return 0;
}
