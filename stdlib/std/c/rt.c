#define _CRT_SECURE_NO_WARNINGS

#if !defined(_WIN32) && !defined(__APPLE__)
  #define _POSIX_C_SOURCE 200809L
#endif

#include <stdio.h>
#include <stdlib.h>
#include <stdint.h>
#include <stddef.h>
#include <stdarg.h>
#include <string.h>
#include <locale.h>

#ifdef _WIN32
  #define WIN32_LEAN_AND_MEAN
  #include <windows.h>
#elif defined(__APPLE__)
  #include <xlocale.h>
#endif

// The abort handler core calls (see core/c/rt.c): `abort(msg)`, a failed
// `unwrap`, an out-of-range slice.
[[noreturn]] void rt_abort(const char* msg) {
    fprintf(stderr, "abort: %s\n", msg);
    exit(101);
}

void rt_puts(const char* s) { fputs(s, stdout); }

// Locale-independent float formatting and parsing. DAW hosts frequently set
// LC_NUMERIC to a comma-decimal locale (e.g. de_DE, fr_FR), which would break
// plain snprintf/strtod/strtof.
#ifdef _WIN32
static _locale_t rt_c_locale(void) {
    static _locale_t loc = NULL;
    _locale_t cur = (_locale_t)InterlockedCompareExchangePointer((void* volatile*)&loc, NULL, NULL);
    if (!cur) {
        _locale_t created = _create_locale(LC_ALL, "C");
        if (InterlockedCompareExchangePointer((void* volatile*)&loc, created, NULL) != NULL) {
            if (created) _free_locale(created);
        }
        cur = (_locale_t)InterlockedCompareExchangePointer((void* volatile*)&loc, NULL, NULL);
    }
    return cur;
}
#elif !defined(__APPLE__)
static locale_t rt_c_locale(void) {
    static locale_t loc = (locale_t)0;
    locale_t cur = __atomic_load_n(&loc, __ATOMIC_ACQUIRE);
    if (!cur) {
        locale_t created = newlocale(LC_NUMERIC_MASK, "C", (locale_t)0);
        locale_t expected = (locale_t)0;
        if (!__atomic_compare_exchange_n(&loc, &expected, created, 0,
                                         __ATOMIC_RELEASE, __ATOMIC_ACQUIRE)) {
            if (created) freelocale(created);
            cur = expected;
        } else {
            cur = created;
        }
    }
    return cur;
}
#endif

static uint64_t rt_fmt_double(double d, int32_t precision, char* buf, uint64_t cap) {
    if (!buf || cap == 0) return 0;
    int n;
#ifdef _WIN32
    _locale_t loc = rt_c_locale();
    if (precision < 0)
        n = _snprintf_l(buf, (size_t)cap, "%g", loc, d);
    else
        n = _snprintf_l(buf, (size_t)cap, "%.*g", loc, precision, d);
#elif defined(__APPLE__)
    // On macOS, passing NULL as the locale_t to *_l uses the C locale.
    if (precision < 0)
        n = snprintf_l(buf, (size_t)cap, NULL, "%g", d);
    else
        n = snprintf_l(buf, (size_t)cap, NULL, "%.*g", precision, d);
#else
    locale_t loc = rt_c_locale();
    locale_t prev = loc ? uselocale(loc) : (locale_t)0;
    if (precision < 0)
        n = snprintf(buf, (size_t)cap, "%g", d);
    else
        n = snprintf(buf, (size_t)cap, "%.*g", precision, d);
    if (prev) uselocale(prev);
#endif
    buf[cap - 1] = '\0';
    if (n < 0) {
        buf[0] = '\0';
        return 0;
    }
    return (uint64_t)n >= cap ? cap - 1 : (uint64_t)n;
}

uint64_t rt_f32_to_str(float f, int32_t precision, uint8_t* buf, uint64_t cap) {
    return rt_fmt_double((double)f, precision, (char*)buf, cap);
}

uint64_t rt_f64_to_str(double d, int32_t precision, uint8_t* buf, uint64_t cap) {
    return rt_fmt_double(d, precision, (char*)buf, cap);
}

// Text -> float, exposed to the language via `std/parse`. Each checks `s`
// against Rust's float grammar first - `[+-]` then `digits[.digits][e[+-]digits]`
// (one side of the `.` may be empty) or `inf`/`infinity`/`nan` in any case -
// because strtod alone would also take leading whitespace, hex floats and
// trailing junk. On a match the value is written to `*out` and 1 returned; on
// a mismatch `*out` is untouched and 0 returned. Out-of-range values become
// +-HUGE_VAL (infinity) or underflow toward zero, as Rust's parse does.
static int rt_ascii_ieq(const char* s, const char* word) {
    for (; *word; s++, word++) {
        char c = *s;
        if (c >= 'A' && c <= 'Z') c = (char)(c - 'A' + 'a');
        if (c != *word) return 0;
    }
    return *s == '\0';
}
static int rt_is_digit(char c) { return c >= '0' && c <= '9'; }
static int rt_float_syntax_ok(const char* s) {
    const char* p = s;
    if (*p == '+' || *p == '-') p++;
    if (rt_ascii_ieq(p, "inf") || rt_ascii_ieq(p, "infinity") || rt_ascii_ieq(p, "nan"))
        return 1;
    int digits = 0;
    while (rt_is_digit(*p)) { p++; digits++; }
    if (*p == '.') {
        p++;
        while (rt_is_digit(*p)) { p++; digits++; }
    }
    if (digits == 0) return 0;
    if (*p == 'e' || *p == 'E') {
        p++;
        if (*p == '+' || *p == '-') p++;
        if (!rt_is_digit(*p)) return 0;
        while (rt_is_digit(*p)) p++;
    }
    return *p == '\0';
}
int32_t rt_str_to_f64(const char* s, double* out) {
    if (!rt_float_syntax_ok(s)) return 0;
#ifdef _WIN32
    *out = _strtod_l(s, NULL, rt_c_locale());
#elif defined(__APPLE__)
    *out = strtod_l(s, NULL, NULL);
#else
    locale_t loc = rt_c_locale();
    locale_t prev = loc ? uselocale(loc) : (locale_t)0;
    *out = strtod(s, NULL);
    if (prev) uselocale(prev);
#endif
    return 1;
}
int32_t rt_str_to_f32(const char* s, float* out) {
    if (!rt_float_syntax_ok(s)) return 0;
#ifdef _WIN32
    *out = _strtof_l(s, NULL, rt_c_locale());
#elif defined(__APPLE__)
    *out = strtof_l(s, NULL, NULL);
#else
    locale_t loc = rt_c_locale();
    locale_t prev = loc ? uselocale(loc) : (locale_t)0;
    *out = strtof(s, NULL);
    if (prev) uselocale(prev);
#endif
    return 1;
}

// Heap allocation, exposed to the language via `std/alloc`.
// On failure these return NULL rather than aborting: `std/alloc` wraps the result
// in `Option<*T>`, so out-of-memory surfaces as `none` for the caller to handle.
void* rt_alloc(uint64_t size) {
    return malloc((size_t)size);
}
void* rt_realloc(void* ptr, uint64_t size) {
    return realloc(ptr, (size_t)size);
}
void rt_free(void* ptr) { free(ptr); }

// Alignment-aware heap allocation for `std/alloc`.
// Types with alignment <= _Alignof(max_align_t) go straight to malloc/realloc/free
// with zero overhead (and stay compatible with `Vec::from_raw_parts` over raw
// malloc buffers from `fs::read`/`env::get`/`process::capture`). Over-aligned
// types (e.g. `simd<f32, 8>` = 32B) store a small header right before the
// aligned pointer so realloc and free work portably across Windows/macOS/Linux.
typedef struct {
    void*  base;
    size_t size;
} rt_aligned_hdr;

void* rt_alloc_aligned(uint64_t size, uint64_t align) {
    if (size > (uint64_t)SIZE_MAX) return NULL;
    if (align <= (uint64_t)_Alignof(max_align_t)) {
        return malloc((size_t)size);
    }
    if (align > (uint64_t)SIZE_MAX || (align & (align - 1u)) != 0u) return NULL;
    size_t a = (size_t)align;
    size_t s = (size_t)size;
    size_t extra = sizeof(rt_aligned_hdr) + (a - 1u);
    if (s > SIZE_MAX - extra) return NULL;
    void* base = malloc(s + extra);
    if (!base) return NULL;
    uintptr_t raw = (uintptr_t)base + sizeof(rt_aligned_hdr);
    uintptr_t aligned = (raw + (uintptr_t)(a - 1u)) & ~(uintptr_t)(a - 1u);
    rt_aligned_hdr* hdr = ((rt_aligned_hdr*)aligned) - 1;
    hdr->base = base;
    hdr->size = s;
    return (void*)aligned;
}

void* rt_realloc_aligned(void* ptr, uint64_t size, uint64_t align) {
    if (size > (uint64_t)SIZE_MAX) return NULL;
    if (align <= (uint64_t)_Alignof(max_align_t)) {
        return realloc(ptr, (size_t)size);
    }
    if (!ptr) {
        return rt_alloc_aligned(size, align);
    }
    rt_aligned_hdr* old_hdr = ((rt_aligned_hdr*)ptr) - 1;
    void* next = rt_alloc_aligned(size, align);
    if (!next) return NULL;
    size_t copy_n = old_hdr->size < (size_t)size ? old_hdr->size : (size_t)size;
    if (copy_n > 0) {
        memcpy(next, ptr, copy_n);
    }
    free(old_hdr->base);
    return next;
}

void rt_free_aligned(void* ptr, uint64_t align) {
    if (!ptr) return;
    if (align <= (uint64_t)_Alignof(max_align_t)) {
        free(ptr);
        return;
    }
    rt_aligned_hdr* hdr = ((rt_aligned_hdr*)ptr) - 1;
    free(hdr->base);
}
