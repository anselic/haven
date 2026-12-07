#include <stdint.h>

// core needs nothing from libc beyond the memcpy/memmove/memset/memcmp every
// C compiler already assumes (core/mem binds them). `rt_abort` is the abort handler: core only calls it, and
// whatever sits on top supplies it. std's prints the message and exits with
// status 101 (std/c/rt.c); a core-only program defines its own, the way a Rust
// `#![no_std]` binary supplies a `#[panic_handler]`.
[[noreturn]] void rt_abort(const char* msg);

struct Slice {
    void* data;
    int length;
};

uint64_t rt_slice_len(struct Slice* slice) { return (uint64_t)slice->length; }

void rt_slice_slice(struct Slice* slice, uint64_t start, uint64_t end, uint64_t elem_sz) {
    if (start > end || end > (uint64_t)slice->length)
        rt_abort("slice: invalid range");
    slice->data = (char*)slice->data + start * elem_sz;
    slice->length = (int)(end - start);
}

// Bridges between haven's `str` (a NUL-terminated C string) and a `*u8` byte
// buffer, used by core/parse, core/str and std/string. In haven's type system
// `str` is its own type: it is neither indexable nor `ptr_cast`-able, even
// though at the machine level it is just a bare pointer - the same
// representation as `*u8`. These are pure reinterpretations (no copy).
// `rt_str_as_bytes` views a `str`'s bytes for reading; `rt_bytes_as_str` hands
// a byte buffer back as a `str` (the caller guarantees a trailing NUL).
uint8_t* rt_str_as_bytes(const char* s) { return (uint8_t*)s; }
const char* rt_bytes_as_str(uint8_t* p) { return (const char*)p; }
