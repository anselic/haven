// Atomic loads, stores and read-modify-write operations, exposed via `core/atomic`.
//
// haven has no atomic intrinsics and no way to spell a memory ordering in its
// own type system, so the operations are bound here as ordinary externs, one per
// (operation, width, ordering) triple. That is deliberately more symbols than a
// single entry point taking an ordering parameter would need: `memory_order` has
// to be a *compile-time constant* for the compiler to emit the right instruction
// (a relaxed load is a plain `mov` on x86, an acquire load on aarch64 is `ldar`,
// and a runtime ordering argument collapses both into a switch over the
// strongest case). Spelling the ordering into the symbol name keeps every one of
// these a single instruction.
//
// Only the orderings std actually needs are provided, rather than the full
// cross product: relaxed and acquire loads, relaxed and release stores,
// acq_rel read-modify-writes, and sequentially consistent versions of load and
// store for code that would rather not think about it. That is enough to build
// the SPSC queue in `std/spsc` and to hand a parameter value from a UI thread to
// an audio thread, which is what this exists for.
//
// We avoid casting plain `uint32_t*`/`uint64_t*` to `(_Atomic T*)`, which is
// strict-aliasing UB in C11. Instead we use compiler `__atomic_*` builtins
// (GCC/Clang) or MSVC `_Interlocked*` intrinsics, which operate directly on
// plain `T*`.

#include <stdint.h>

#if defined(__GNUC__) || defined(__clang__)

#define ATOMIC_OPS(W, T)                                                        \
    T rt_atomic_load_relaxed_##W(T* p) {                                        \
        return __atomic_load_n(p, __ATOMIC_RELAXED);                            \
    }                                                                           \
    T rt_atomic_load_acquire_##W(T* p) {                                        \
        return __atomic_load_n(p, __ATOMIC_ACQUIRE);                            \
    }                                                                           \
    T rt_atomic_load_seqcst_##W(T* p) {                                         \
        return __atomic_load_n(p, __ATOMIC_SEQ_CST);                            \
    }                                                                           \
    void rt_atomic_store_relaxed_##W(T* p, T v) {                               \
        __atomic_store_n(p, v, __ATOMIC_RELAXED);                               \
    }                                                                           \
    void rt_atomic_store_release_##W(T* p, T v) {                               \
        __atomic_store_n(p, v, __ATOMIC_RELEASE);                               \
    }                                                                           \
    void rt_atomic_store_seqcst_##W(T* p, T v) {                                \
        __atomic_store_n(p, v, __ATOMIC_SEQ_CST);                               \
    }                                                                           \
    T rt_atomic_fetch_add_relaxed_##W(T* p, T v) {                              \
        return __atomic_fetch_add(p, v, __ATOMIC_RELAXED);                      \
    }                                                                           \
    T rt_atomic_fetch_add_acqrel_##W(T* p, T v) {                               \
        return __atomic_fetch_add(p, v, __ATOMIC_ACQ_REL);                      \
    }                                                                           \
    T rt_atomic_fetch_sub_acqrel_##W(T* p, T v) {                               \
        return __atomic_fetch_sub(p, v, __ATOMIC_ACQ_REL);                      \
    }                                                                           \
    T rt_atomic_fetch_and_acqrel_##W(T* p, T v) {                               \
        return __atomic_fetch_and(p, v, __ATOMIC_ACQ_REL);                      \
    }                                                                           \
    T rt_atomic_fetch_or_acqrel_##W(T* p, T v) {                                \
        return __atomic_fetch_or(p, v, __ATOMIC_ACQ_REL);                       \
    }                                                                           \
    T rt_atomic_exchange_acqrel_##W(T* p, T v) {                                \
        return __atomic_exchange_n(p, v, __ATOMIC_ACQ_REL);                     \
    }                                                                           \
    /* `expected` is in/out: on failure it is updated to the value actually  */ \
    /* found, which is what lets a CAS loop retry without a separate load.   */ \
    int32_t rt_atomic_cas_##W(T* p, T* expected, T desired) {                   \
        return __atomic_compare_exchange_n(                                     \
            p, expected, desired, 0,                                            \
            __ATOMIC_ACQ_REL, __ATOMIC_ACQUIRE) ? 1 : 0;                        \
    }                                                                           \
    int32_t rt_atomic_is_lock_free_##W(void) {                                  \
        return __atomic_is_lock_free(sizeof(T), (void*)0) ? 1 : 0;              \
    }

ATOMIC_OPS(u32, uint32_t)
ATOMIC_OPS(u64, uint64_t)

#undef ATOMIC_OPS

void rt_atomic_fence_acquire(void) { __atomic_thread_fence(__ATOMIC_ACQUIRE); }
void rt_atomic_fence_release(void) { __atomic_thread_fence(__ATOMIC_RELEASE); }
void rt_atomic_fence_seqcst(void)  { __atomic_thread_fence(__ATOMIC_SEQ_CST); }

#elif defined(_MSC_VER)

#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <intrin.h>

uint32_t rt_atomic_load_relaxed_u32(uint32_t* p) {
    return (uint32_t)__iso_volatile_load32((const volatile __int32*)p);
}
uint32_t rt_atomic_load_acquire_u32(uint32_t* p) {
    uint32_t v = (uint32_t)__iso_volatile_load32((const volatile __int32*)p);
    MemoryBarrier();
    return v;
}
uint32_t rt_atomic_load_seqcst_u32(uint32_t* p) {
    MemoryBarrier();
    uint32_t v = (uint32_t)__iso_volatile_load32((const volatile __int32*)p);
    MemoryBarrier();
    return v;
}
void rt_atomic_store_relaxed_u32(uint32_t* p, uint32_t v) {
    __iso_volatile_store32((volatile __int32*)p, (__int32)v);
}
void rt_atomic_store_release_u32(uint32_t* p, uint32_t v) {
    MemoryBarrier();
    __iso_volatile_store32((volatile __int32*)p, (__int32)v);
}
void rt_atomic_store_seqcst_u32(uint32_t* p, uint32_t v) {
    (void)_InterlockedExchange((volatile long*)p, (long)v);
}
uint32_t rt_atomic_fetch_add_relaxed_u32(uint32_t* p, uint32_t v) {
    return (uint32_t)_InterlockedExchangeAdd((volatile long*)p, (long)v);
}
uint32_t rt_atomic_fetch_add_acqrel_u32(uint32_t* p, uint32_t v) {
    return (uint32_t)_InterlockedExchangeAdd((volatile long*)p, (long)v);
}
uint32_t rt_atomic_fetch_sub_acqrel_u32(uint32_t* p, uint32_t v) {
    return (uint32_t)_InterlockedExchangeAdd((volatile long*)p, -(long)v);
}
uint32_t rt_atomic_fetch_and_acqrel_u32(uint32_t* p, uint32_t v) {
    return (uint32_t)_InterlockedAnd((volatile long*)p, (long)v);
}
uint32_t rt_atomic_fetch_or_acqrel_u32(uint32_t* p, uint32_t v) {
    return (uint32_t)_InterlockedOr((volatile long*)p, (long)v);
}
uint32_t rt_atomic_exchange_acqrel_u32(uint32_t* p, uint32_t v) {
    return (uint32_t)_InterlockedExchange((volatile long*)p, (long)v);
}
int32_t rt_atomic_cas_u32(uint32_t* p, uint32_t* expected, uint32_t desired) {
    uint32_t exp = *expected;
    uint32_t prev = (uint32_t)_InterlockedCompareExchange((volatile long*)p, (long)desired, (long)exp);
    if (prev == exp) return 1;
    *expected = prev;
    return 0;
}
int32_t rt_atomic_is_lock_free_u32(void) { return 1; }

uint64_t rt_atomic_load_relaxed_u64(uint64_t* p) {
    return (uint64_t)__iso_volatile_load64((const volatile __int64*)p);
}
uint64_t rt_atomic_load_acquire_u64(uint64_t* p) {
    uint64_t v = (uint64_t)__iso_volatile_load64((const volatile __int64*)p);
    MemoryBarrier();
    return v;
}
uint64_t rt_atomic_load_seqcst_u64(uint64_t* p) {
    MemoryBarrier();
    uint64_t v = (uint64_t)__iso_volatile_load64((const volatile __int64*)p);
    MemoryBarrier();
    return v;
}
void rt_atomic_store_relaxed_u64(uint64_t* p, uint64_t v) {
    __iso_volatile_store64((volatile __int64*)p, (__int64)v);
}
void rt_atomic_store_release_u64(uint64_t* p, uint64_t v) {
    MemoryBarrier();
    __iso_volatile_store64((volatile __int64*)p, (__int64)v);
}
void rt_atomic_store_seqcst_u64(uint64_t* p, uint64_t v) {
    (void)_InterlockedExchange64((volatile __int64*)p, (__int64)v);
}
uint64_t rt_atomic_fetch_add_relaxed_u64(uint64_t* p, uint64_t v) {
    return (uint64_t)_InterlockedExchangeAdd64((volatile __int64*)p, (__int64)v);
}
uint64_t rt_atomic_fetch_add_acqrel_u64(uint64_t* p, uint64_t v) {
    return (uint64_t)_InterlockedExchangeAdd64((volatile __int64*)p, (__int64)v);
}
uint64_t rt_atomic_fetch_sub_acqrel_u64(uint64_t* p, uint64_t v) {
    return (uint64_t)_InterlockedExchangeAdd64((volatile __int64*)p, -(__int64)v);
}
uint64_t rt_atomic_fetch_and_acqrel_u64(uint64_t* p, uint64_t v) {
    return (uint64_t)_InterlockedAnd64((volatile __int64*)p, (__int64)v);
}
uint64_t rt_atomic_fetch_or_acqrel_u64(uint64_t* p, uint64_t v) {
    return (uint64_t)_InterlockedOr64((volatile __int64*)p, (__int64)v);
}
uint64_t rt_atomic_exchange_acqrel_u64(uint64_t* p, uint64_t v) {
    return (uint64_t)_InterlockedExchange64((volatile __int64*)p, (__int64)v);
}
int32_t rt_atomic_cas_u64(uint64_t* p, uint64_t* expected, uint64_t desired) {
    uint64_t exp = *expected;
    uint64_t prev = (uint64_t)_InterlockedCompareExchange64((volatile __int64*)p, (__int64)desired, (__int64)exp);
    if (prev == exp) return 1;
    *expected = prev;
    return 0;
}
int32_t rt_atomic_is_lock_free_u64(void) { return 1; }

void rt_atomic_fence_acquire(void) { MemoryBarrier(); }
void rt_atomic_fence_release(void) { MemoryBarrier(); }
void rt_atomic_fence_seqcst(void)  { MemoryBarrier(); }

#else
  #error "atomic.c requires GCC/Clang __atomic builtins or MSVC intrinsics"
#endif
