// SPDX-License-Identifier: Apache-2.0 WITH LLVM-exception
// Counts the tensor buffers a program makes and frees, and says so at its exit when they differ.
// Linked with `--wrap` by `selfhost_c_frees_every_tensor` (tests/selfhost_ir.rs): LeakSanitizer
// does not see these leaks, since the place registry of the runtime keeps the buffers reachable.
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
void *__real_sal_place_malloc(int64_t n, int p); void __real_sal_place_free(void *p);
void __real_sal_tensor_free(int64_t h); int64_t __real_sal_tensor_clone_val(int64_t h);
static long a, f;
void *__wrap_sal_place_malloc(int64_t n, int p) { a++; return __real_sal_place_malloc(n, p); }
void __wrap_sal_place_free(void *p) { if (p) f++; __real_sal_place_free(p); }
void __wrap_sal_tensor_free(int64_t h) { if (h) f++; __real_sal_tensor_free(h); }
int64_t __wrap_sal_tensor_clone_val(int64_t h) { int64_t r = __real_sal_tensor_clone_val(h); if (r) a++; return r; }
__attribute__((destructor)) static void rep(void) { if (a != f) fprintf(stderr, "TNLEAK %ld/%ld\n", f, a); }
