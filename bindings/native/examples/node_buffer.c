// Optional Node-API example. Each returned function owns one renderer.
// render(html[, pagedJs]) returns an independent Buffer.
// render(html, storage[, pagedJs]) returns the size written into storage.
#include <node_api.h>
#include <stdlib.h>
#include <string.h>
#include "foliwarp.h"

typedef struct {
    fw_renderer *handle;
    size_t hint;
} renderer;

typedef struct {
    uint8_t *data;
    size_t capacity;
    size_t used;
    int overflow;
    bool owned;
} destination;

static int32_t append(void *context, const uint8_t *bytes, size_t count) {
    destination *dst = context;
    if (count > dst->capacity - dst->used) {
        if (!dst->owned) {
            dst->overflow = 1;
            return 1;
        }
        if (count > SIZE_MAX - dst->used) return 1;
        // A hint can be an exact byte count. Grow to the next size
        // class even when that count is only one byte too small.
        size_t capacity = 4096;
        while (capacity < dst->used + count) {
            if (capacity > SIZE_MAX / 2) return 1;
            capacity *= 2;
        }
        uint8_t *next = realloc(dst->data, capacity);
        if (!next) return 1;
        dst->data = next;
        dst->capacity = capacity;
    }
    if (count) memcpy(dst->data + dst->used, bytes, count);
    dst->used += count;
    return 0;
}

static void release(napi_env env, void *handle, void *hint) {
    (void)env;
    (void)hint;
    renderer *r = handle;
    fw_destroy(r->handle);
    free(r);
}

#define HTML_LIMIT (15u * 1024 * 1024)

static char *utf8(napi_env env, napi_value arg, size_t *len) {
    if (napi_get_value_string_utf8(env, arg, NULL, 0, len) != napi_ok ||
        *len > HTML_LIMIT) {
        napi_throw_type_error(env, NULL, "Expected a UTF-8 string up to 15 MiB");
        return NULL;
    }
    char *bytes = malloc(*len + 1);
    if (!bytes || napi_get_value_string_utf8(env, arg, bytes, *len + 1, len) != napi_ok) {
        free(bytes);
        napi_throw_error(env, NULL, "Failed to read input");
        return NULL;
    }
    return bytes;
}

#if defined(__aarch64__) && defined(__ARM_NEON)
#include <arm_neon.h>
#elif defined(__SSE2__) || defined(_M_X64)
#include <emmintrin.h>
#endif

// V8 already stores the UTF-16 length. Read the units once and encode
// into the front of the same allocation. After consuming i units we
// write at most 3*i bytes, before the next unread unit at n + 2*i.
static size_t encode_html(const char16_t *s, size_t n, uint8_t *out) {
    uint8_t *p = out;
    size_t i = 0;
    while (i < n) {
#if defined(__aarch64__) && defined(__ARM_NEON)
        while (n - i >= 16) {
            uint16x8_t a = vld1q_u16(s + i), b = vld1q_u16(s + i + 8);
            if (vmaxvq_u16(vorrq_u16(a, b)) > 127) break;
            vst1q_u8(p, vcombine_u8(vmovn_u16(a), vmovn_u16(b)));
            i += 16;
            p += 16;
        }
#elif defined(__SSE2__) || defined(_M_X64)
        while (n - i >= 16) {
            __m128i a = _mm_loadu_si128((const __m128i *)(s + i));
            __m128i b = _mm_loadu_si128((const __m128i *)(s + i + 8));
            __m128i high = _mm_srli_epi16(_mm_or_si128(a, b), 7);
            if (_mm_movemask_epi8(_mm_cmpeq_epi16(high, _mm_setzero_si128())) != 0xffff) break;
            _mm_storeu_si128((__m128i *)p, _mm_packus_epi16(a, b));
            i += 16;
            p += 16;
        }
#endif
        size_t end = n - i > 16 ? i + 16 : n;
        while (i < end) {
            uint32_t c = s[i++];
            if (c < 0x80) {
                *p++ = (uint8_t)c;
                continue;
            }
            if (c >= 0xd800 && c <= 0xdfff) {
                if (c < 0xdc00 && i < n && s[i] >= 0xdc00 && s[i] <= 0xdfff) {
                    c = 0x10000 + ((c - 0xd800) << 10) + (s[i++] - 0xdc00);
                } else {
                    c = 0xfffd; // V8 replaces isolated surrogate halves.
                }
            }
            if (c >= 0x10000) {
                *p++ = (uint8_t)(0xf0 | (c >> 18));
                *p++ = 0x80 | ((c >> 12) & 63);
            } else if (c >= 0x800) {
                *p++ = (uint8_t)(0xe0 | (c >> 12));
            } else {
                *p++ = (uint8_t)(0xc0 | (c >> 6));
            }
            if (c >= 0x800) *p++ = 0x80 | ((c >> 6) & 63);
            *p++ = 0x80 | (c & 63);
        }
    }
    *p = 0;
    return (size_t)(p - out);
}

static char *html_bytes(napi_env env, napi_value arg, size_t *len) {
    size_t units, copied;
    if (napi_get_value_string_utf16(env, arg, NULL, 0, &units) != napi_ok ||
        units > HTML_LIMIT) {
        napi_throw_type_error(env, NULL, "Expected a UTF-8 string up to 15 MiB");
        return NULL;
    }
    // For large strings use V8's exact byte count, both to enforce the
    // byte limit and to bound temporary storage. Tiny inputs need no SIMD.
    if (units < 256 || units > HTML_LIMIT / 3) return utf8(env, arg, len);
    size_t offset = units + (units & 1);
    uint8_t *bytes = malloc(offset + (units + 1) * sizeof(char16_t));
    if (!bytes) return utf8(env, arg, len);
    char16_t *wide = (char16_t *)(bytes + offset);
    if (napi_get_value_string_utf16(env, arg, wide, units + 1, &copied) != napi_ok ||
        copied != units) {
        free(bytes);
        napi_throw_error(env, NULL, "Failed to read HTML");
        return NULL;
    }
    *len = encode_html(wide, units, bytes);
    return (char *)bytes;
}

static napi_value fail(napi_env env, fw_buffer error) {
    napi_value msg, exception;
    if (error.len && napi_create_string_utf8(env, (char *)error.data, error.len, &msg) == napi_ok &&
        napi_create_error(env, NULL, msg, &exception) == napi_ok)
        napi_throw(env, exception);
    else
        napi_throw_error(env, NULL, "Foliwarp failed");
    fw_buffer_free(error);
    return NULL;
}

#ifndef NODE_API_NO_EXTERNAL_BUFFERS_ALLOWED
static void release_pdf(napi_env env, void *data, void *hint) {
    free(data);
    if (env && hint) {
        int64_t total;
        napi_adjust_external_memory(env, -(int64_t)(uintptr_t)hint, &total);
    }
}
#endif

// Ownership passes to the JS backing store, independently of the renderer.
// Expose only initialized bytes. V8 tracks the visible length itself.
static napi_value publish(napi_env env, destination *dst) {
    napi_value pdf;
#ifndef NODE_API_NO_EXTERNAL_BUFFERS_ALLOWED
    size_t slack = dst->capacity - dst->used;
    int64_t total;
    if (slack > INT64_MAX ||
        (slack && napi_adjust_external_memory(env, (int64_t)slack, &total) != napi_ok))
        slack = 0;
    napi_status status = napi_create_external_buffer(
        env, dst->used, dst->data, release_pdf, (void *)(uintptr_t)slack, &pdf);
    if (status == napi_ok) return pdf;
    if (slack) napi_adjust_external_memory(env, -(int64_t)slack, &total);
    if (status != napi_no_external_buffers_allowed) {
        free(dst->data);
        napi_throw_error(env, NULL, "Cannot expose PDF buffer");
        return NULL;
    }
#endif
    napi_status copied = napi_create_buffer_copy(env, dst->used, dst->data, NULL, &pdf);
    free(dst->data);
    if (copied == napi_ok) return pdf;
    napi_throw_error(env, NULL, "Cannot copy PDF buffer");
    return NULL;
}

static napi_value render_into(napi_env env, napi_callback_info info) {
    size_t argc = 4, len;
    napi_value args[4], result;
    void *handle;
    destination dst = {0};
    bool paged = false, is_buffer = false;
    if (napi_get_cb_info(env, info, &argc, args, NULL, &handle) != napi_ok ||
        argc < 1 || argc > 3 ||
        (argc > 1 && napi_is_buffer(env, args[1], &is_buffer) != napi_ok) ||
        (argc == 3 && !is_buffer) ||
        (argc > 1 + (size_t)is_buffer && napi_get_value_bool(env, args[argc - 1], &paged) != napi_ok)) {
        napi_throw_type_error(env, NULL, "Expected (html, buffer?, pagedJs?)");
        return NULL;
    }
    renderer *r = handle;
    dst.owned = !is_buffer;
    if (is_buffer) {
        void *bytes;
        if (napi_get_buffer_info(env, args[1], &bytes, &dst.capacity) != napi_ok) {
            napi_throw_type_error(env, NULL, "Expected a writable Buffer");
            return NULL;
        }
        dst.data = bytes;
    }
    char *html = html_bytes(env, args[0], &len);
    if (!html) return NULL;
    // Only remember a size. A second request never aliases a pending response.
    if (dst.owned && r->hint) {
        dst.data = malloc(r->hint);
        if (dst.data) dst.capacity = r->hint;
    }
    fw_buffer error = {0};
    int status = fw_render_to(r->handle, (uint8_t *)html, len, paged, append, &dst, &error);
    free(html);
    if (status && !dst.overflow) {
        if (dst.owned) free(dst.data);
        return fail(env, error);
    }
    fw_buffer_free(error);
    if (dst.owned) {
        // Forget a large reservation when switching to smaller documents.
        if (dst.used && dst.used <= dst.capacity / 2) {
            uint8_t *smaller = realloc(dst.data, dst.used);
            if (smaller) {
                dst.data = smaller;
                dst.capacity = dst.used;
            }
        }
        // Predict small outputs exactly to avoid retaining a rounded
        // allocation on every response. For larger outputs leave growth
        // room to avoid moving a large buffer for minor variations.
        if (dst.used <= 256 * 1024)
            r->hint = dst.used;
        else
            r->hint = dst.capacity <= 1024 * 1024 ? dst.capacity : 0;
        return publish(env, &dst);
    }
    if (dst.overflow) {
        napi_throw_range_error(env, "PDF_BUFFER_FULL", "Discard partial output and retry with more space");
        return NULL;
    }
    if (napi_create_double(env, (double)dst.used, &result) != napi_ok) return NULL;
    return result;
}

static napi_value create(napi_env env, napi_callback_info info) {
    size_t argc = 1, len;
    napi_value arg, fn;
    if (napi_get_cb_info(env, info, &argc, &arg, NULL, NULL) != napi_ok || !argc) {
        napi_throw_type_error(env, NULL, "Expected a JSON array of font paths");
        return NULL;
    }
    char *paths = utf8(env, arg, &len);
    if (!paths) return NULL;
    fw_renderer *handle = NULL;
    fw_buffer error = {0};
    int status = fw_create((uint8_t *)paths, len, &handle, &error);
    free(paths);
    if (status) return fail(env, error);
    fw_buffer_free(error);
    renderer *r = calloc(1, sizeof(*r));
    if (r) r->handle = handle;
    if (!r || napi_create_function(env, "renderInto", NAPI_AUTO_LENGTH, render_into, r, &fn) != napi_ok ||
        napi_add_finalizer(env, fn, r, release, NULL, NULL) != napi_ok) {
        fw_destroy(handle);
        free(r);
        napi_throw_error(env, NULL, "Failed to initialize renderer");
        return NULL;
    }
    return fn;
}

NAPI_MODULE_INIT() {
    (void)exports;
    napi_value fn;
    if (napi_create_function(env, "create", NAPI_AUTO_LENGTH, create, NULL, &fn) != napi_ok)
        return NULL;
    return fn;
}
