#ifndef SAL_RUNTIME_H
#define SAL_RUNTIME_H

#include <stdint.h>

int64_t sal_print_i64(int64_t v);
void sal_panic(const char *msg);

void sal_matmul_f32(const float *a, const float *b, float *out, int64_t m, int64_t k, int64_t n);
void sal_matmul_f16(const uint16_t *a, const uint16_t *b, float *out, int64_t m, int64_t k,
                    int64_t n);
void sal_matmul_bf16(const uint16_t *a, const uint16_t *b, float *out, int64_t m, int64_t k,
                     int64_t n);
void sal_gpu_matmul_f32(const float *a, const float *b, float *out, int64_t m, int64_t k,
                        int64_t n);
void sal_softmax_f32(float *data, int64_t len);
void sal_softmax_axis_f32(float *data, int64_t outer, int64_t axis_len);
void sal_reduce_axis_f32(const float *in, float *out, int64_t outer, int64_t axis_len);
void sal_relu_f32(float *out, const float *in, int64_t len);
void sal_reduce_strided_f32(const float *in, float *out, int64_t outer, int64_t axis_len,
                            int64_t inner);
void sal_silu_f32(float *out, const float *in, int64_t len);
void sal_rms_norm_f32(float *out, const float *in, const float *weight, int64_t len,
                      double eps);
void sal_rope_f32(float *data, int64_t seq, int64_t dim, int64_t pos);
void sal_attention_f32(float *out, const float *q, const float *k, const float *v, int64_t seq,
                       int64_t heads, int64_t kv_heads, int64_t head_dim, int64_t causal);
void sal_qmatmul_f32(const float *a, const int8_t *w, const float *scale, float *out, int64_t m,
                     int64_t k, int64_t n, int64_t group);
void sal_tensor_write_row_f32(float *cache, int64_t seq, const float *row, int64_t row_elems);
void sal_tensor_write_rows_f32(float *cache, int64_t seq, const float *block, int64_t n_rows,
                               int64_t row_elems);
float *sal_tensor_append_f32(float *cache, int64_t *cap, int64_t *len, const float *row,
                              int64_t row_elems);
int64_t sal_argmax_axis_f32(const float *data, int64_t len);
int64_t sal_argmax_dims_f32(const float *data, int64_t elems, int64_t axis, int64_t rank, ...);
void *sal_load_salt(const char *path, int64_t *out_elems, int64_t *out_elem_bytes);

/* Element-wise F32 tensors; `b_is_scalar` uses `b_scalar` instead of `b`. */
void sal_tensor_bin_f32(int op, float *out, const float *a, const float *b, int64_t len,
                        int b_is_scalar, double b_scalar);
void sal_tensor_neg_f32(float *out, const float *a, int64_t len);
void sal_tensor_not_i8(int8_t *out, const int8_t *a, int64_t len);
void sal_tensor_cmp_f32(int op, int8_t *out, const float *a, const float *b, int64_t len,
                        int b_is_scalar, double b_scalar);
/* Operations on an axis of a tensor. After `rank` come its axes (-1 is a `?`), and the elements of
 * the buffer resolve one `?`. `sal_transpose_dims_f32` swaps the last two. */
void sal_tensor_copy_f32(float *out, const float *in, int64_t len);
void sal_softmax_dims_f32(float *data, int64_t elems, int64_t axis, int64_t rank, ...);
int64_t sal_reduce_len(int64_t elems, int64_t axis, int64_t rank, ...);
void sal_reduce_dims_f32(const float *in, float *out, int64_t elems, int64_t axis, int64_t rank, ...);
void sal_transpose_dims_f32(float *out, const float *in, int64_t elems, int64_t rank, ...);

/* `a op b` of two tensors whose shapes may differ. After `rank` come the axes of `a` and those of
 * `b`, aligned at the end and filled with 1 (-1 is a `?`); the elements of each buffer resolve a `?`. */
int64_t sal_tensor_bcast_len(int64_t a_elems, int64_t b_elems, int64_t rank, ...);
void sal_tensor_bcast_f32(int64_t op, void *out, const float *a, const float *b, int64_t a_elems,
                          int64_t b_elems, int64_t rank, ...);
int64_t sal_mask_select_count(const int8_t *mask, int64_t len);
void sal_tensor_select_into(void *out, const void *in, const int8_t *mask, int64_t len, int64_t elem_bytes);
int64_t sal_tensor_select(int64_t col, int64_t mask, int64_t len, int64_t elem_bytes);
int64_t sal_list_select(int64_t col, int64_t mask, int64_t len);
void sal_where_len(int64_t rows, int64_t mask_len);

int sal_gpu_enabled(void);
void *sal_gpu_alloc(int64_t nbytes);
void sal_gpu_free(void *p);
int sal_gpu_copy_h2d(void *dst, const void *src, int64_t nbytes);
int sal_gpu_copy_d2h(void *dst, const void *src, int64_t nbytes);
int sal_gpu_copy_d2d(void *dst, const void *src, int64_t nbytes);
int sal_mem_place(const void *p);
void sal_gpu_sync(void);

void *sal_load_f32(const char *path, int64_t *out_elems);
void *sal_load_f32_checked(const char *path, int64_t *out_elems);

/* Per-actor heaps: place 0=cpu, 1=gpu, 2=tpu. With SAL_USE_CUDA, gpu uses device memory. */
void *sal_place_malloc(int64_t size, int place);
void sal_place_free(void *p);
/* Copy `nbytes` onto `to_place` heap; returns dest pointer. */
void *sal_place_copy(const void *src, int64_t nbytes, int to_place);
/* Bytes of the place-heap block that starts at `p`, or -1 when no heap knows it. */
int64_t sal_place_size(const void *p);
/* The place a buffer lives on (0 cpu when unknown): an `on p` body runs where its argument is. */
int sal_place_of(const void *p);
/* A buffer a fn returns from inside its fused region, copied to the place heap (the region dies
 * with the fn); any other buffer comes back as is. */
void *sal_region_escape(void *p);
/* `to place x` when the compiler does not know the size: moves the block onto `to_place` (copy,
 * then frees `src`) and returns the new one. A block already there, or one no heap knows (an
 * arena region), stays put and comes back as is. */
void *sal_place_move(void *src, int to_place);
/* Record a device-region launch on `place` (gpu/tpu heaps). */
void sal_on_enter(int64_t place);
int64_t sal_place_launches(int64_t place);
/* Bump allocator for fused `on` regions; peak from IR. Syncs gpu on end. */
void sal_region_begin(int64_t place, int64_t peak_bytes);
void sal_region_end(int64_t place);

/* Request arena: host heap for the dynamic extent of an @arena call. */
void sal_arena_enter(void);
void sal_arena_leave(void);
void *sal_arena_alloc_in(void *owner, int64_t n);
void *sal_arena_realloc(void *old, int64_t old_n, int64_t new_n);
int64_t sal_arena_export(void *owner, int64_t raw, int64_t tag, const char *desc);
int64_t sal_dict_put_owned_export(void *dict, const char *key, int64_t value);
#ifdef SAL_SOSO
/* Runs `body(arg)` as the whole life of a new thread, with its own arenas, fused regions and
 * lexer slab. Any code of the runtime in a thread has to run inside. */
void sal_thread_state_run(void (*body)(void *), void *arg);
#endif

/* Process args (set from generated main via sal_runtime_init). */
void sal_runtime_init(int64_t argc, const char **argv);
int64_t sal_argc(void);
/* Heap copy of argv[i]; caller must sal_free. Empty string if OOB. */
char *sal_argv(int64_t i);

/* Read entire file into a heap buffer (NUL-terminated). Caller sal_free. */
char *sal_read_file(const char *path);
int64_t sal_path_readable(const char *path);
/* 1 when `pat` compiles as a POSIX extended regex (the check of a `r"…"` match pattern). */
int64_t sal_regex_valid(const char *pat);
/* Write bytes to path (or stdout when path is NULL / "-"). */
int64_t sal_write_file(const char *path, const char *data);
/* Print NUL-terminated string to stdout (no extra newline). */
int64_t sal_print_str(const char *data);
/* Print NUL-terminated string to stderr (no extra newline). */
int64_t sal_eprint_str(const char *data);
/* Heap copy of getenv(name); empty string if unset. Caller sal_free. */
char *sal_getenv(const char *name);
/* mkdir -p style; returns 0 on success. */
int64_t sal_mkdir_p(const char *path);

int64_t sal_str_eq(const char *a, const char *b);
/* POSIX ERE: 1 if pat matches anywhere in s, else 0. Invalid pat returns 0. */
int64_t sal_regex_match(const char *s, const char *pat);
int64_t sal_str_contains(const char *hay, const char *needle);
int64_t sal_str_index_of(const char *hay, const char *needle);
int64_t sal_str_index_from(const char *hay, const char *needle, int64_t start);
int64_t sal_str_len(const char *s);
/* Heap copy of string bytes on cpu; returns data pointer as i64 (length = str_len(s)). */
int64_t sal_str_bytes(const char *s);
/* a + b: a new String; the operands do not change. */
char *sal_str_concat(const char *a, const char *b);
/* parts[0] + … + parts[n-1] in one exact reservation. */
char *sal_str_concat_n(int64_t n, const char *const *parts);
/* Lowering of `x = x + b` only: consumes `a` (moved by the compiler), may reuse its block. */
char *sal_str_append(char *a, const char *b);
/* `x = x + b + c + …`: consumes `acc`, one reservation at most. */
char *sal_str_append_n(char *acc, int64_t n, const char *const *parts);
char *sal_str_append_repeat(char *acc, int64_t n, const char *const *parts, uint64_t count);
char *sal_strdup(const char *s);
/* Both a and b must be heap-owned; frees the non-selected and returns the other. */
char *sal_select_str(int64_t cond, char *a, char *b);
void sal_free(void *p);
/* Copy file contents; returns 0 on success. */
int64_t sal_copy_file(const char *src, const char *dst);
/* Copy the running executable to dst (0755). */
int64_t sal_copy_self(const char *dst);
int64_t sal_not(int64_t x);
int64_t sal_gated_print_str(int64_t cond, const char *data);
int64_t sal_gated_copy_self(int64_t cond, const char *dst);

/* String / list helpers for the SAL selfhost compiler. */
int64_t sal_str_char(const char *s, int64_t i);
/* See sal_runtime.c for kind codes. limit <= 0 is unbounded except kinds 5 and 6. */
int64_t sal_str_skip(const char *s, int64_t i, int64_t kind, int64_t limit);
/* Wrapping djb-style hash: h = h * 33 + byte, from seed. */
int64_t sal_str_hash(const char *s, int64_t seed);
void *sal_map_new(void);
int64_t sal_map_get(void *m, const char *key);
int64_t sal_map_put(void *m, const char *key, int64_t val);
/* Text of a selfhost IR module (vec of functions). Same bytes as ir_to_text. */
char *sal_ir_text(void *mod);
void *sal_lex_src(const char *src);
char *sal_str_slice(const char *s, int64_t start, int64_t end);
char *sal_int_to_str(int64_t v);
char *sal_char_to_str(int64_t c);
char *sal_str_from_int(int64_t x);
char *sal_symbol_name(int64_t sym);
int64_t sal_symbol_from(const char *s);
int64_t sal_str_as_int(const char *s);
int64_t sal_str_to_f64_bits(const char *s);
char *sal_f64_bits_to_str(int64_t bits);
int64_t sal_now_ns(void);
void *sal_vec_new(void);
int64_t sal_vec_push(void *v, int64_t x);
int64_t sal_vec_get(void *v, int64_t i);
int64_t sal_vec_set(void *v, int64_t i, int64_t x);
int64_t sal_vec_len(void *v);
void sal_vec_free(void *v);
void *sal_list_set(void *vp, int64_t i, int64_t x);
int64_t sal_list_pop(void *vp);
int64_t sal_list_reverse(void *vp);
int64_t sal_list_pop_drop(void *vp);
int64_t sal_dict_has(void *dp, const char *key);
int64_t sal_dict_contains_key(const char *key, void *d);
int64_t sal_dict_len(void *dp);
int64_t sal_dict_remove(void *dp, const char *key);
void *sal_dict_keys(void *dp);
void *sal_dict_values(void *dp);
int64_t sal_enum_new(int64_t tag, int64_t n);
int64_t sal_enum_set(int64_t v, int64_t i, int64_t x);
void sal_enum_set_struct_glue(int64_t v, int64_t i, int64_t (*drop)(int64_t), int64_t (*clone)(int64_t));
int64_t sal_enum_set_struct_flat(int64_t v, int64_t i, int64_t nfields);
void sal_enum_free(int64_t v);
/* Frees the box only. Strings and child boxes stay with whoever still holds them. */
void sal_enum_free_shell(int64_t v);
int64_t sal_enum_tag(int64_t v);
int64_t sal_enum_owns(int64_t v, int64_t i);
int64_t sal_enum_take(int64_t v, int64_t i);
int64_t sal_enum_field(int64_t v, int64_t i);
void sal_list_free(void *v);
/* Frees the list header and its vector, not the elements. */
void sal_list_free_shell(void *v);
/* Stores the element pointer as `list_push` does, without a compiler-inserted copy. */
void *sal_list_push_share(void *v, int64_t x);
/* The same String pointer. The caller keeps the one owner. */
char *sal_str_share(const char *s);
int64_t sal_any_box(int64_t vtable, int64_t drop_slot, int64_t payload);
void sal_any_free(int64_t box);
void sal_any_free_shell(int64_t box);
int64_t sal_any_drop_glue(int64_t raw);
int64_t sal_any_clone_glue(int64_t raw);
int64_t sal_dict_clone_val(int64_t v);
int64_t sal_dict_drop_glue(int64_t raw);
int64_t sal_dict_clone_glue(int64_t raw);
int64_t sal_bytes_drop_glue(int64_t raw);
int64_t sal_tensor_drop_glue(int64_t handle);
int64_t sal_bytes_clone_glue(int64_t raw);
int64_t sal_list_drop_glue(int64_t raw);
int64_t sal_list_clone_glue(int64_t raw);
int64_t sal_any_call(int64_t box, int64_t slot, int64_t argc, int64_t a0, int64_t a1, int64_t a2,
                     int64_t a3);
void sal_dict_free(void *v);
void sal_dict_set_drop(void *d, int64_t (*glue)(int64_t));
void sal_dict_set_clone(void *d, int64_t (*glue)(int64_t));
void sal_bytes_free(void *v);

void *sal_bytes_new(int64_t len);
/* SPEC «Enlace con Rust»: owned values for and from Rust, always on the system heap. */
char *sal_ffi_str_new(const uint8_t *p, int64_t len);
void *sal_ffi_bytes_new(int64_t len);
char *sal_ffi_own_str(char *s);
void *sal_ffi_own_bytes(void *vp);
int64_t sal_bytes_len(void *b);
int64_t sal_bytes_fill(void *b, int64_t off, int64_t len, int64_t byte);
int64_t sal_bytes_fill_u32(void *b, int64_t off, int64_t count, int64_t value);
int64_t sal_bytes_copy(void *dst, int64_t dst_off, void *src, int64_t src_off, int64_t len);
int64_t sal_str_bytes_copy(void *dst, int64_t dst_off, const char *src);
char *sal_bytes_to_str(void *b);
void *sal_bytes_view(void *b, int64_t off, int64_t len);
void *sal_bytes_view_mem(int64_t data, int64_t len);
void sal_tensor_free(int64_t handle);
int64_t sal_bytes_ptr(void *b);
int64_t sal_bytes_leak(void *b);
/* Panic if [idx, idx+width) is not within [0, len). Used by compiled bounds checks. */
void sal_bytes_check(int64_t idx, int64_t width, int64_t len);
int64_t sal_os_syscall(int64_t nr, int64_t a0, int64_t a1, int64_t a2, int64_t a3, int64_t a4,
                       int64_t a5);
/* White RGB buffer, w*h*3 bytes stored as i64. NULL-sized empty vec if out of range. */
void *sal_image_new(int64_t w, int64_t h);
/* Write an 8-bit RGB PNG. Returns 0 on success. */
int64_t sal_write_png(const char *path, int64_t w, int64_t h, void *rgb);

/* List[Int] surface: heap vector; push returns the same list for chaining. */
void *sal_list_new(void);
void *sal_list_push(void *v, int64_t x);
int64_t sal_list_len(void *v);
int64_t sal_list_take_front(void *v);
int64_t sal_list_holds_strings(void *v);
int64_t sal_list_get(void *v, int64_t i);
int64_t sal_list_slot(void *v, int64_t i);
/* Deep copy of a borrowed element (`s`, `E` or `S(...)`). `list_get` does not copy. */
int64_t sal_desc_copy(const char *desc, int64_t raw);
void sal_list_set_clone(void *l, int64_t (*glue)(int64_t));
/* Element descriptor: "i" Copy scalar, "s" String, "S(d..)" flat struct (see sal_runtime.c). */
void *sal_list_new_desc(const char *desc);
void sal_struct_free(int64_t raw, const char *desc);
void sal_struct_free_box(int64_t raw);
int64_t sal_cell_new(int64_t value);
int64_t sal_cell_get(int64_t cell);
void sal_cell_set(int64_t cell, int64_t value);
void sal_cell_free(int64_t cell);
/* Writes one slot of an existing struct block and returns the same pointer. */
int64_t sal_struct_set(int64_t raw, int64_t index, int64_t value);
/* The address of one slot of a struct block, as a cell. */
int64_t sal_struct_slot(int64_t raw, int64_t index);
/* Exchanges the contents of two blocks of the same type (`*r = v`). */
void sal_block_swap(int64_t dst, int64_t src, int64_t words);
int64_t sal_struct_new(int64_t n);
/* Legacy packed kind: 0 Int, 1 Float (bits), 2 Bool, 3 String, 4|n<<4|mask<<12 flat struct. */
void *sal_list_new_typed(int64_t elem_kind);
int64_t sal_list_get_typed(void *v, int64_t i);
void *sal_dict_new(int64_t key_kind, int64_t val_kind);
void *sal_dict_put(void *d, const char *key, int64_t val);
int64_t sal_dict_get(void *d, const char *key);
/* Internal ABI: no ownership transfer. A raw boxed handle or scalar cell is
 * valid only under a live dictionary loan. Never call from untyped SAL code. */
int64_t sal_dict_borrow_raw(void *d, const char *key);
int64_t sal_dict_nested_index(void *outer, const char *outer_key, const char *inner_key);
void sal_dict_nested_put(void *outer, const char *outer_key, const char *inner_key, int64_t value);
int64_t sal_dict_borrow_slot(void *d, const char *key);
void sal_dict_clear_entries(void *d);
/* Compile a generated .c with clang, linking runtime+kernels+instrument (not selfhost). */
int64_t sal_clang(const char *c_path, const char *out_path);
/* Canonical path; falls back to a copy of p if realpath fails. */
char *sal_realpath(const char *p);
/* Compile .c to .o (no link). */
int64_t sal_clang_obj(const char *c_path, const char *obj_path);
/* Link space-separated .o paths with runtime; objs may be empty aside from objects. */
int64_t sal_link_objs(const char *objs, const char *out_path);
/* Heap path like /tmp/sal-<pid>-<suffix>; caller sal_free. */
char *sal_tmp_path(const char *suffix);
char *sal_exec_capture(const char *bin, const char *arg);
int64_t sal_exec_compile(const char *bin, const char *src, const char *outp);
int64_t sal_gated_exec_compile(int64_t cond, const char *bin, const char *src, const char *outp);

void sal_instrument_init(void);
void sal_instrument_shutdown(void);
void sal_instrument_alloc(void *p, int64_t size, int place, const char *site);
void sal_instrument_free(void *p);
int sal_instrument_free_owned(void *p);
int sal_instrument_block_info(const void *p, int64_t *size, int *place);
void sal_instrument_check_f32(const float *data, int64_t n, const char *site);
void *sal_instrument_malloc(int64_t size, int place, const char *site);
void sal_instrument_check_ptr(const void *p, int64_t nbytes, int place, const char *site);
void sal_instrument_check_index(int64_t index, int64_t len, const char *site);

/* Threads and synchronisation (SPEC «Hilos»; linux only). Handles are i64. */
int64_t sal_thread_spawn(int64_t result, int64_t fn, int64_t argc, int64_t a0, int64_t a1,
                         int64_t a2, int64_t a3, int64_t a4, int64_t a5, int64_t a6,
                         int64_t a7);
int64_t sal_thread_join(int64_t h);
void sal_thread_free(int64_t h);
int64_t sal_sem_new(int64_t n);
int64_t sal_sem_acquire(int64_t h);
int64_t sal_sem_try_acquire(int64_t h);
int64_t sal_sem_release(int64_t h);
void sal_sem_free(int64_t h);
int64_t sal_mutex_new(int64_t list);
int64_t sal_mutex_new_cell(int64_t v);
int64_t sal_mutex_new_slot(int64_t list);
int64_t sal_mutex_enter(int64_t h);
int64_t sal_mutex_leave(int64_t h);
void sal_mutex_free(int64_t h);
int64_t sal_chan_new(int64_t queue);
int64_t sal_chan_send(int64_t h, int64_t v);
int64_t sal_chan_recv(int64_t h);
int64_t sal_chan_close(int64_t h);
void sal_chan_free(int64_t h);

#endif

void sal_map_free_owned(void *map, int64_t mode);
