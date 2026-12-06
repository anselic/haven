#include <stdio.h>
#include <stdlib.h>
#include <stdint.h>
#include <stdarg.h>

void rt_puts(const char* s) { fputs(s, stdout); }

char* rt_f32_to_str(float f, int32_t precision) {
    static char buf[32];
    if (precision < 0)
        snprintf(buf, sizeof(buf), "%g", f);
    else
        snprintf(buf, sizeof(buf), "%.*g", precision, f);
    return buf;
}

char* rt_f64_to_str(double d, int32_t precision) {
    static char buf[32];
    if (precision < 0)
        snprintf(buf, sizeof(buf), "%g", d);
    else
        snprintf(buf, sizeof(buf), "%.*g", precision, d);
    return buf;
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
    *out = strtod(s, NULL);
    return 1;
}
int32_t rt_str_to_f32(const char* s, float* out) {
    if (!rt_float_syntax_ok(s)) return 0;
    *out = strtof(s, NULL);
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

// Bridges between haven's `str` (a NUL-terminated C string) and a `*u8` byte
// buffer, used by std/string. In haven's type system `str` is its own type: it
// is neither indexable nor `ptr_cast`-able, even though at the machine level it
// is just a bare pointer - the same representation as `*u8`. These are pure
// reinterpretations (no copy), the same way `strlen` already reads a `str`'s
// bytes. `rt_str_as_bytes` views a `str`'s bytes for reading; `rt_bytes_as_str`
// hands a byte buffer back as a `str` (the caller guarantees a trailing NUL).
uint8_t* rt_str_as_bytes(const char* s) { return (uint8_t*)s; }
const char* rt_bytes_as_str(uint8_t* p) { return (const char*)p; }
