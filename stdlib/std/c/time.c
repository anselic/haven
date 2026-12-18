// Clocks, exposed to the language via std/time. Windows and POSIX disagree on
// how you read a monotonic counter (QueryPerformanceCounter vs
// clock_gettime(CLOCK_MONOTONIC)) and the wall clock (a FILETIME counting
// 100 ns ticks since 1601 vs a timespec since 1970); those differences are
// normalized here so std/time only ever sees nanoseconds in a u64.
//
// Both calls are cheap, never allocate, and never block: on Linux they are
// usually served from the vDSO without entering the kernel, and QPC reads the
// invariant TSC on any modern Windows machine. A u64 of nanoseconds lasts about
// 584 years, so overflow is not a practical concern for either clock.

#ifndef _WIN32
  // clock_gettime and clockid_t are POSIX, hidden by a strict -std=c11.
  #ifndef _POSIX_C_SOURCE
    #define _POSIX_C_SOURCE 200809L
  #endif
#endif

#include <stdint.h>

#ifdef _WIN32
  #define WIN32_LEAN_AND_MEAN
  #include <windows.h>   // QueryPerformanceCounter, GetSystemTimePreciseAsFileTime
#else
  #include <time.h>      // clock_gettime, CLOCK_MONOTONIC, CLOCK_REALTIME
#endif

#ifdef _WIN32

// Ticks -> ns without overflowing: split into whole seconds and the remainder
// so `rem * 1e9` stays below 2^64 for any frequency under ~18 GHz.
static uint64_t rt_qpc_to_ns(uint64_t ticks, uint64_t freq) {
    uint64_t secs = ticks / freq;
    uint64_t rem  = ticks % freq;
    return secs * 1000000000ull + (rem * 1000000000ull) / freq;
}

uint64_t rt_time_monotonic_ns(void) {
    // The frequency is fixed at boot and cheap to read, so asking each time
    // avoids a shared cache (and the data race a lazy one would bring).
    LARGE_INTEGER f, c;
    QueryPerformanceFrequency(&f);
    QueryPerformanceCounter(&c);
    uint64_t freq = (uint64_t)f.QuadPart;
    if (freq == 0) freq = 1;
    return rt_qpc_to_ns((uint64_t)c.QuadPart, freq);
}

uint64_t rt_time_system_ns(void) {
    // 100 ns ticks since 1601-01-01; the Unix epoch is 11644473600 s later.
    FILETIME ft;
    GetSystemTimePreciseAsFileTime(&ft);
    uint64_t ticks = ((uint64_t)ft.dwHighDateTime << 32) | (uint64_t)ft.dwLowDateTime;
    const uint64_t epoch_ticks = 116444736000000000ull;
    if (ticks < epoch_ticks) return 0;
    return (ticks - epoch_ticks) * 100ull;
}

#else

static uint64_t rt_clock_ns(clockid_t id) {
    struct timespec ts;
    if (clock_gettime(id, &ts) != 0) return 0;
    if (ts.tv_sec < 0) return 0;
    return (uint64_t)ts.tv_sec * 1000000000ull + (uint64_t)ts.tv_nsec;
}

uint64_t rt_time_monotonic_ns(void) { return rt_clock_ns(CLOCK_MONOTONIC); }
uint64_t rt_time_system_ns(void)    { return rt_clock_ns(CLOCK_REALTIME); }

#endif

// The same monotonic clock under a second name, which std/time declares
// without effects for `Instant::now_rt` (a name can have one effect contract).
uint64_t rt_time_monotonic_ns_rt(void) { return rt_time_monotonic_ns(); }
