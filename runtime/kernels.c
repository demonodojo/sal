#include "sal_runtime.h"

#ifdef SAL_SOSO
#include "soso/platform.h"
#else
#include <math.h>
#include <stdarg.h>
#include <stdlib.h>
#include <string.h>
#endif

#ifndef SAL_SOSO
/* Float math. A Float travels as the bit pattern of an f64 in an int64; the
 * soso target has no libm, so these do not exist there (E_TARGET at check time). */
static double sal_f64_of(int64_t bits) {
    double d;
    memcpy(&d, &bits, sizeof d);
    return d;
}

static int64_t sal_f64_bits(double d) {
    int64_t bits;
    memcpy(&bits, &d, sizeof bits);
    return bits;
}

int64_t sal_float_sqrt(int64_t a) { return sal_f64_bits(sqrt(sal_f64_of(a))); }
int64_t sal_float_abs(int64_t a) { return sal_f64_bits(fabs(sal_f64_of(a))); }
int64_t sal_float_floor(int64_t a) { return sal_f64_bits(floor(sal_f64_of(a))); }
int64_t sal_float_ceil(int64_t a) { return sal_f64_bits(ceil(sal_f64_of(a))); }
int64_t sal_float_sin(int64_t a) { return sal_f64_bits(sin(sal_f64_of(a))); }
int64_t sal_float_cos(int64_t a) { return sal_f64_bits(cos(sal_f64_of(a))); }
int64_t sal_float_tan(int64_t a) { return sal_f64_bits(tan(sal_f64_of(a))); }
int64_t sal_float_exp(int64_t a) { return sal_f64_bits(exp(sal_f64_of(a))); }
int64_t sal_float_log(int64_t a) { return sal_f64_bits(log(sal_f64_of(a))); }
int64_t sal_float_pow(int64_t a, int64_t b) {
    return sal_f64_bits(pow(sal_f64_of(a), sal_f64_of(b)));
}
#endif

/* Tiled F32 matmul; same numeric result as a naive triple loop. */
#ifndef SAL_MATMUL_TILE
#define SAL_MATMUL_TILE 32
#endif

void sal_matmul_f32(const float *a, const float *b, float *out, int64_t m, int64_t k, int64_t n) {
    int place = sal_mem_place(a);
    if (place < 0) {
        place = sal_mem_place(out);
    }
    if (place == 1 && sal_gpu_enabled()) {
        sal_gpu_matmul_f32(a, b, out, m, k, n);
        return;
    }
    for (int64_t i0 = 0; i0 < m; i0 += SAL_MATMUL_TILE) {
        int64_t i1 = i0 + SAL_MATMUL_TILE;
        if (i1 > m) {
            i1 = m;
        }
        for (int64_t j0 = 0; j0 < n; j0 += SAL_MATMUL_TILE) {
            int64_t j1 = j0 + SAL_MATMUL_TILE;
            if (j1 > n) {
                j1 = n;
            }
            for (int64_t t0 = 0; t0 < k; t0 += SAL_MATMUL_TILE) {
                int64_t t1 = t0 + SAL_MATMUL_TILE;
                if (t1 > k) {
                    t1 = k;
                }
                for (int64_t i = i0; i < i1; i++) {
                    for (int64_t j = j0; j < j1; j++) {
                        float sum = (t0 == 0) ? 0.f : out[i * n + j];
                        for (int64_t t = t0; t < t1; t++) {
                            sum += a[i * k + t] * b[t * n + j];
                        }
                        out[i * n + j] = sum;
                    }
                }
            }
        }
    }
}

/* Softmax: reduce and normalize in ascending index order (observable). */
static void tensor_bin_f32_host(int op, float *out, const float *a, const float *b, int64_t len,
                                int b_is_scalar, double b_scalar) {
    for (int64_t i = 0; i < len; i++) {
        float av = a[i];
        float bv = b_is_scalar ? (float)b_scalar : b[i];
        switch (op) {
        case 0:
            out[i] = av + bv;
            break;
        case 1:
            out[i] = av - bv;
            break;
        case 2:
            out[i] = av * bv;
            break;
        case 3:
            out[i] = av / bv;
            break;
        default:
            out[i] = 0.f;
            break;
        }
    }
}

int64_t sal_mask_select_count(const int8_t *mask, int64_t len) {
    int64_t n = 0;
    for (int64_t i = 0; i < len; i++) {
        if (mask[i] != 0) {
            n++;
        }
    }
    return n;
}

void sal_tensor_select_f32(float *out, const float *in, const int8_t *mask, int64_t len) {
    int64_t j = 0;
    for (int64_t i = 0; i < len; i++) {
        if (mask[i] != 0) {
            out[j++] = in[i];
        }
    }
}

void sal_tensor_select_i8(int8_t *out, const int8_t *in, const int8_t *mask, int64_t len) {
    int64_t j = 0;
    for (int64_t i = 0; i < len; i++) {
        if (mask[i] != 0) {
            out[j++] = in[i];
        }
    }
}

void sal_tensor_bin_f32(int op, float *out, const float *a, const float *b, int64_t len,
                        int b_is_scalar, double b_scalar) {
    /* GPU heap: host loop today (like matmul without SAL_USE_CUDA). Dedicated CUDA in a later .cu. */
    int place = sal_mem_place(a);
    if (place < 0) {
        place = sal_mem_place(out);
    }
    (void)place;
    tensor_bin_f32_host(op, out, a, b, len, b_is_scalar, b_scalar);
}

void sal_tensor_neg_f32(float *out, const float *a, int64_t len) {
    for (int64_t i = 0; i < len; i++) {
        out[i] = -a[i];
    }
}

void sal_tensor_not_i8(int8_t *out, const int8_t *a, int64_t len) {
    for (int64_t i = 0; i < len; i++) {
        out[i] = (int8_t)(a[i] == 0 ? 1 : 0);
    }
}

static void tensor_cmp_f32_host(int op, int8_t *out, const float *a, const float *b, int64_t len,
                                int b_is_scalar, double b_scalar) {
    for (int64_t i = 0; i < len; i++) {
        float av = a[i];
        float bv = b_is_scalar ? (float)b_scalar : b[i];
        int8_t v = 0;
        switch (op) {
        case 4:
            v = (av == bv) ? 1 : 0;
            break;
        case 5:
            v = (av != bv) ? 1 : 0;
            break;
        case 6:
            v = (av < bv) ? 1 : 0;
            break;
        case 7:
            v = (av <= bv) ? 1 : 0;
            break;
        case 8:
            v = (av > bv) ? 1 : 0;
            break;
        case 9:
            v = (av >= bv) ? 1 : 0;
            break;
        default:
            v = 0;
            break;
        }
        out[i] = v;
    }
}

void sal_tensor_cmp_f32(int op, int8_t *out, const float *a, const float *b, int64_t len,
                        int b_is_scalar, double b_scalar) {
    int place = sal_mem_place(a);
    if (place < 0) {
        place = sal_mem_place(out);
    }
    (void)place;
    tensor_cmp_f32_host(op, out, a, b, len, b_is_scalar, b_scalar);
}

#define SAL_BCAST_RANK 8

typedef struct {
    int64_t rank;
    int64_t a[SAL_BCAST_RANK];
    int64_t b[SAL_BCAST_RANK];
    int64_t out[SAL_BCAST_RANK];
    int64_t len;
} sal_bcast;

/* The one `?` of a shape is what the buffer holds over its other axes. */
static void bcast_resolve(int64_t *d, int64_t rank, int64_t elems) {
    int64_t known = 1;
    int64_t at = -1;
    int64_t unknown = 0;
    for (int64_t i = 0; i < rank; i++) {
        if (d[i] < 0) {
            unknown++;
            at = i;
        } else {
            known *= d[i];
        }
    }
    if (unknown == 1 && elems > 0 && known > 0 && elems % known == 0) {
        d[at] = elems / known;
    }
}

static void bcast_shapes(sal_bcast *s, int64_t a_elems, int64_t b_elems, int64_t rank, va_list ap) {
    if (rank < 1 || rank > SAL_BCAST_RANK) {
        sal_panic("tensor operation over too many axes");
    }
    s->rank = rank;
    for (int64_t i = 0; i < rank; i++) {
        s->a[i] = va_arg(ap, int64_t);
    }
    for (int64_t i = 0; i < rank; i++) {
        s->b[i] = va_arg(ap, int64_t);
    }
    bcast_resolve(s->a, rank, a_elems);
    bcast_resolve(s->b, rank, b_elems);
    int unknown = 0;
    for (int64_t i = 0; i < rank; i++) {
        unknown |= s->a[i] < 0 || s->b[i] < 0;
    }
    if (unknown) {
        /* Several `?` in one shape: only two buffers of the same length can be paired. */
        if (a_elems <= 0 || a_elems != b_elems) {
            sal_panic("tensor shapes with several `?` axes and different lengths");
        }
        s->rank = 1;
        s->a[0] = a_elems;
        s->b[0] = a_elems;
    }
    s->len = 1;
    for (int64_t i = 0; i < s->rank; i++) {
        if (s->a[i] != s->b[i] && s->a[i] != 1 && s->b[i] != 1) {
            sal_panic("tensor shapes are not broadcast-compatible");
        }
        s->out[i] = s->a[i] == 1 ? s->b[i] : s->a[i];
        s->len *= s->out[i];
    }
}

int64_t sal_tensor_bcast_len(int64_t a_elems, int64_t b_elems, int64_t rank, ...) {
    sal_bcast s;
    va_list ap;
    va_start(ap, rank);
    bcast_shapes(&s, a_elems, b_elems, rank, ap);
    va_end(ap);
    return s.len;
}

void sal_tensor_bcast_f32(int64_t op, void *out, const float *a, const float *b, int64_t a_elems,
                          int64_t b_elems, int64_t rank, ...) {
    sal_bcast s;
    va_list ap;
    va_start(ap, rank);
    bcast_shapes(&s, a_elems, b_elems, rank, ap);
    va_end(ap);
    int same = 1;
    for (int64_t i = 0; i < s.rank; i++) {
        same &= s.a[i] == s.b[i];
    }
    if (same) {
        if (op >= 4) {
            sal_tensor_cmp_f32((int)op, (int8_t *)out, a, b, s.len, 0, 0.0);
        } else {
            sal_tensor_bin_f32((int)op, (float *)out, a, b, s.len, 0, 0.0);
        }
        return;
    }
    /* An axis of 1 does not advance its operand. */
    int64_t sa[SAL_BCAST_RANK];
    int64_t sb[SAL_BCAST_RANK];
    int64_t at[SAL_BCAST_RANK] = {0};
    int64_t na = 1;
    int64_t nb = 1;
    for (int64_t i = s.rank - 1; i >= 0; i--) {
        sa[i] = s.a[i] == 1 ? 0 : na;
        sb[i] = s.b[i] == 1 ? 0 : nb;
        na *= s.a[i];
        nb *= s.b[i];
    }
    int64_t ia = 0;
    int64_t ib = 0;
    for (int64_t i = 0; i < s.len; i++) {
        if (op >= 4) {
            tensor_cmp_f32_host((int)op, (int8_t *)out + i, a + ia, b + ib, 1, 0, 0.0);
        } else {
            tensor_bin_f32_host((int)op, (float *)out + i, a + ia, b + ib, 1, 0, 0.0);
        }
        for (int64_t k = s.rank - 1; k >= 0; k--) {
            ia += sa[k];
            ib += sb[k];
            if (++at[k] < s.out[k]) {
                break;
            }
            ia -= sa[k] * s.out[k];
            ib -= sb[k] * s.out[k];
            at[k] = 0;
        }
    }
}

void sal_softmax_f32(float *data, int64_t len) {
    if (len <= 0) {
        return;
    }
    float maxv = data[0];
    for (int64_t i = 1; i < len; i++) {
        if (data[i] > maxv) {
            maxv = data[i];
        }
    }
    float sum = 0.f;
    for (int64_t i = 0; i < len; i++) {
        data[i] = expf(data[i] - maxv);
        sum += data[i];
    }
    for (int64_t i = 0; i < len; i++) {
        data[i] /= sum;
    }
}

static float half_to_float(uint16_t h) {
    uint32_t s = (uint32_t)(h & 0x8000u) << 16;
    uint32_t e = (h & 0x7C00u) >> 10;
    uint32_t f = (h & 0x03FFu);
    if (e == 0) {
        if (f == 0) {
            union {
                uint32_t u;
                float v;
            } x = {s};
            return x.v;
        }
        e = 1;
        while ((f & 0x0400u) == 0) {
            f <<= 1;
            e--;
        }
        f &= 0x03FFu;
    } else if (e == 31) {
        union {
            uint32_t u;
            float v;
        } x = {s | 0x7F800000u | (f << 13)};
        return x.v;
    }
    e = e + (127 - 15);
    union {
        uint32_t u;
        float v;
    } x = {s | (e << 23) | (f << 13)};
    return x.v;
}

static float bf16_to_float(uint16_t b) {
    union {
        uint32_t u;
        float v;
    } x = {(uint32_t)b << 16};
    return x.v;
}

void sal_matmul_f16(const uint16_t *a, const uint16_t *b, float *out, int64_t m, int64_t k,
                    int64_t n) {
    for (int64_t i = 0; i < m; i++) {
        for (int64_t j = 0; j < n; j++) {
            float sum = 0.f;
            for (int64_t t = 0; t < k; t++) {
                sum += half_to_float(a[i * k + t]) * half_to_float(b[t * n + j]);
            }
            out[i * n + j] = sum;
        }
    }
}

void sal_matmul_bf16(const uint16_t *a, const uint16_t *b, float *out, int64_t m, int64_t k,
                     int64_t n) {
    for (int64_t i = 0; i < m; i++) {
        for (int64_t j = 0; j < n; j++) {
            float sum = 0.f;
            for (int64_t t = 0; t < k; t++) {
                sum += bf16_to_float(a[i * k + t]) * bf16_to_float(b[t * n + j]);
            }
            out[i * n + j] = sum;
        }
    }
}

/* out[c][r] = in[r][c] for a rows x cols row-major matrix. */
void sal_transpose_f32(float *out, const float *in, int64_t rows, int64_t cols) {
    for (int64_t r = 0; r < rows; r++) {
        for (int64_t c = 0; c < cols; c++) {
            out[c * rows + r] = in[r * cols + c];
        }
    }
}

void sal_softmax_axis_f32(float *data, int64_t outer, int64_t axis_len) {
    if (outer <= 0 || axis_len <= 0) {
        return;
    }
    for (int64_t o = 0; o < outer; o++) {
        float *slice = data + o * axis_len;
        sal_softmax_f32(slice, axis_len);
    }
}

void sal_reduce_axis_f32(const float *in, float *out, int64_t outer, int64_t axis_len) {
    if (outer <= 0 || axis_len <= 0) {
        return;
    }
    for (int64_t o = 0; o < outer; o++) {
        float sum = 0.f;
        for (int64_t i = 0; i < axis_len; i++) {
            sum += in[o * axis_len + i];
        }
        out[o] = sum;
    }
}

void sal_relu_f32(float *out, const float *in, int64_t len) {
    for (int64_t i = 0; i < len; i++) {
        float x = in[i];
        out[i] = x > 0.f ? x : 0.f;
    }
}

/* Sum over the middle axis of an [outer, axis_len, inner] tensor, ascending index. */
void sal_reduce_strided_f32(const float *in, float *out, int64_t outer, int64_t axis_len,
                            int64_t inner) {
    for (int64_t o = 0; o < outer; o++) {
        for (int64_t k = 0; k < inner; k++) {
            float sum = 0.f;
            for (int64_t i = 0; i < axis_len; i++) {
                sum += in[(o * axis_len + i) * inner + k];
            }
            out[o * inner + k] = sum;
        }
    }
}

void sal_silu_f32(float *out, const float *in, int64_t len) {
    for (int64_t i = 0; i < len; i++) {
        float x = in[i];
        out[i] = x / (1.f + expf(-x));
    }
}

void sal_rms_norm_f32(float *out, const float *in, const float *weight, int64_t len, double eps) {
    if (len <= 0) {
        return;
    }
    double sumsq = 0.0;
    for (int64_t i = 0; i < len; i++) {
        double v = (double)in[i];
        sumsq += v * v;
    }
    double inv = 1.0 / sqrt(sumsq / (double)len + eps);
    for (int64_t i = 0; i < len; i++) {
        out[i] = (float)((double)in[i] * inv * (double)weight[i]);
    }
}

void sal_rope_f32(float *data, int64_t seq, int64_t dim, int64_t pos) {
    if (seq <= 0 || dim < 2 || (dim & 1) != 0) {
        return;
    }
    for (int64_t s = 0; s < seq; s++) {
        int64_t p = pos + s;
        for (int64_t d = 0; d < dim; d += 2) {
            double freq = (double)p / pow(10000.0, (double)d / (double)dim);
            float cosv = (float)cos(freq);
            float sinv = (float)sin(freq);
            float x0 = data[s * dim + d];
            float x1 = data[s * dim + d + 1];
            data[s * dim + d] = x0 * cosv - x1 * sinv;
            data[s * dim + d + 1] = x0 * sinv + x1 * cosv;
        }
    }
}

void sal_attention_f32(float *out, const float *q, const float *k, const float *v, int64_t seq,
                       int64_t heads, int64_t kv_heads, int64_t head_dim, int64_t causal) {
    if (seq <= 0 || heads <= 0 || kv_heads <= 0 || head_dim <= 0) {
        return;
    }
    int64_t h_per_kv = heads / kv_heads;
    for (int64_t h = 0; h < heads; h++) {
        int64_t kv_h = h / h_per_kv;
        for (int64_t si = 0; si < seq; si++) {
            const float *qrow = q + (si * heads + h) * head_dim;
            float maxv = -1e30f;
            float sum = 0.f;
            float acc[512];
            if (head_dim > 512) {
                return;
            }
            int64_t t_end = causal ? si + 1 : seq;
            for (int64_t tj = 0; tj < t_end; tj++) {
                const float *krow = k + (tj * kv_heads + kv_h) * head_dim;
                float dot = 0.f;
                for (int64_t d = 0; d < head_dim; d++) {
                    dot += qrow[d] * krow[d];
                }
                dot *= (float)(1.0 / sqrt((double)head_dim));
                if (tj == 0 || dot > maxv) {
                    maxv = dot;
                }
                acc[tj] = dot;
            }
            for (int64_t tj = 0; tj < t_end; tj++) {
                float e = expf(acc[tj] - maxv);
                acc[tj] = e;
                sum += e;
            }
            float *orow = out + (si * heads + h) * head_dim;
            for (int64_t d = 0; d < head_dim; d++) {
                orow[d] = 0.f;
            }
            for (int64_t tj = 0; tj < t_end; tj++) {
                const float *vrow = v + (tj * kv_heads + kv_h) * head_dim;
                float w = acc[tj] / sum;
                for (int64_t d = 0; d < head_dim; d++) {
                    orow[d] += w * vrow[d];
                }
            }
        }
    }
}

void sal_qmatmul_f32(const float *a, const int8_t *w, const float *scale, float *out, int64_t m,
                     int64_t k, int64_t n, int64_t group) {
    if (group <= 0) {
        group = k;
    }
    for (int64_t i = 0; i < m; i++) {
        for (int64_t j = 0; j < n; j++) {
            float sum = 0.f;
            for (int64_t t = 0; t < k; t++) {
                int64_t g = t / group;
                float sc = scale[g];
                sum += a[i * k + t] * ((float)w[t * n + j] * sc);
            }
            out[i * n + j] = sum;
        }
    }
}

void sal_tensor_write_row_f32(float *cache, int64_t seq, const float *row, int64_t row_elems) {
    if (!cache || !row || row_elems <= 0 || seq < 0) {
        return;
    }
    memcpy(cache + seq * row_elems, row, (size_t)row_elems * sizeof(float));
}

void sal_tensor_write_rows_f32(float *cache, int64_t seq, const float *block, int64_t n_rows,
                               int64_t row_elems) {
    if (!cache || !block || row_elems <= 0 || n_rows <= 0 || seq < 0) {
        return;
    }
    for (int64_t i = 0; i < n_rows; i++) {
        memcpy(cache + (seq + i) * row_elems, block + i * row_elems,
               (size_t)row_elems * sizeof(float));
    }
}

float *sal_tensor_append_f32(float *cache, int64_t *cap, int64_t *len, const float *row,
                              int64_t row_elems) {
    if (!cap || !len || row_elems <= 0) {
        return cache;
    }
    int64_t need = *len + row_elems;
    if (!cache || need > *cap) {
        int64_t new_cap = *cap > 0 ? *cap : row_elems;
        while (new_cap < need) {
            new_cap *= 2;
        }
        float *nbuf = (float *)sal_arena_realloc(cache, (*cap) * (int64_t)sizeof(float),
                                                 new_cap * (int64_t)sizeof(float));
        if (!nbuf) {
            return cache;
        }
        cache = nbuf;
        *cap = new_cap;
    }
    memcpy(cache + *len, row, (size_t)row_elems * sizeof(float));
    *len = need;
    return cache;
}

int64_t sal_argmax_axis_f32(const float *data, int64_t len) {
    if (len <= 0) {
        return 0;
    }
    int64_t best = 0;
    float bv = data[0];
    for (int64_t i = 1; i < len; i++) {
        if (data[i] > bv) {
            bv = data[i];
            best = i;
        }
    }
    return best;
}

void sal_tensor_copy_f32(float *out, const float *in, int64_t len) {
    if (len > 0) {
        memcpy(out, in, (size_t)len * sizeof(float));
    }
}

/* The elements before, on and after `axis`. */
typedef struct {
    int64_t outer;
    int64_t len;
    int64_t inner;
} sal_axis;

static sal_axis axis_split(int64_t elems, int64_t axis, int64_t rank, va_list ap) {
    int64_t d[SAL_BCAST_RANK];
    if (rank < 1 || rank > SAL_BCAST_RANK || axis < 0 || axis >= rank) {
        sal_panic("tensor operation over too many axes");
    }
    for (int64_t i = 0; i < rank; i++) {
        d[i] = va_arg(ap, int64_t);
    }
    bcast_resolve(d, rank, elems);
    sal_axis s = {1, 1, 1};
    for (int64_t i = 0; i < rank; i++) {
        if (d[i] < 0) {
            sal_panic("tensor operation over an axis of unknown length");
        }
        if (i < axis) {
            s.outer *= d[i];
        } else if (i == axis) {
            s.len = d[i];
        } else {
            s.inner *= d[i];
        }
    }
    return s;
}

void sal_softmax_dims_f32(float *data, int64_t elems, int64_t axis, int64_t rank, ...) {
    va_list ap;
    va_start(ap, rank);
    sal_axis s = axis_split(elems, axis, rank, ap);
    va_end(ap);
    if (s.inner == 1) {
        sal_softmax_axis_f32(data, s.outer, s.len);
        return;
    }
    for (int64_t o = 0; o < s.outer; o++) {
        for (int64_t k = 0; k < s.inner; k++) {
            float *x = data + o * s.len * s.inner + k;
            float maxv = x[0];
            float sum = 0.f;
            for (int64_t i = 1; i < s.len; i++) {
                maxv = x[i * s.inner] > maxv ? x[i * s.inner] : maxv;
            }
            for (int64_t i = 0; i < s.len; i++) {
                x[i * s.inner] = expf(x[i * s.inner] - maxv);
                sum += x[i * s.inner];
            }
            for (int64_t i = 0; i < s.len; i++) {
                x[i * s.inner] /= sum;
            }
        }
    }
}

int64_t sal_reduce_len(int64_t elems, int64_t axis, int64_t rank, ...) {
    va_list ap;
    va_start(ap, rank);
    sal_axis s = axis_split(elems, axis, rank, ap);
    va_end(ap);
    return s.outer * s.inner;
}

void sal_reduce_dims_f32(const float *in, float *out, int64_t elems, int64_t axis, int64_t rank, ...) {
    va_list ap;
    va_start(ap, rank);
    sal_axis s = axis_split(elems, axis, rank, ap);
    va_end(ap);
    sal_reduce_strided_f32(in, out, s.outer, s.len, s.inner);
}

/* `argmax(t, axis)` is one index: every other axis has length 1. */
int64_t sal_argmax_dims_f32(const float *data, int64_t elems, int64_t axis, int64_t rank, ...) {
    va_list ap;
    va_start(ap, rank);
    sal_axis s = axis_split(elems, axis, rank, ap);
    va_end(ap);
    if (s.outer != 1 || s.inner != 1) {
        sal_panic("argmax gives one index: every axis but its own must have length 1");
    }
    return sal_argmax_axis_f32(data, s.len);
}

void sal_transpose_dims_f32(float *out, const float *in, int64_t elems, int64_t rank, ...) {
    va_list ap;
    va_start(ap, rank);
    sal_axis s = axis_split(elems, rank - 2, rank, ap);
    va_end(ap);
    for (int64_t o = 0; o < s.outer; o++) {
        sal_transpose_f32(out + o * s.len * s.inner, in + o * s.len * s.inner, s.len, s.inner);
    }
}
