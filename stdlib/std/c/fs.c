// Filesystem primitives, exposed to the language via std/fs. Windows and POSIX
// disagree on `mkdir`'s arity, on whether `remove` unlinks a directory, and on
// `stat`'s spelling; those differences are normalized here so std/fs stays a
// thin, portable wrapper (the same role rt_alloc plays for std/alloc).
//
// The error convention mirrors std/alloc's "failure is a value": every
// side-effecting call returns 0 on success or the captured C `errno` (a positive
// int) on failure, which std/fs wraps in an `FsError`. The value-returning read
// hands back a malloc'd, NUL-terminated buffer (freeable by rt_free, so std/fs
// can adopt it directly into a `Vec<u8>`), or NULL with the errno in *out_err.

// std/fs uses fopen/strerror; MSVC deprecates them in favor of _s variants that
// don't exist elsewhere. We use them portably and correctly, so opt out of the nag.
#define _CRT_SECURE_NO_WARNINGS
#ifndef _WIN32
  #define _FILE_OFFSET_BITS 64
#endif

#include <errno.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>

#ifdef _WIN32
  #include <direct.h>            // _mkdir, _rmdir
  #define RT_MKDIR(p) _mkdir(p)
  #define RT_RMDIR(p) _rmdir(p)
  #define RT_STAT     struct _stat64
  #define RT_STAT_FN  _stat64
  #define RT_FSEEK    _fseeki64
  #define RT_FTELL    _ftelli64
  #define RT_OFF_T    int64_t
  #ifndef S_ISDIR
    #define S_ISDIR(m) (((m) & S_IFMT) == S_IFDIR)
  #endif
#else
  #include <sys/types.h>
  #include <unistd.h>            // rmdir
  #define RT_MKDIR(p) mkdir((p), 0777)
  #define RT_RMDIR(p) rmdir(p)
  #define RT_STAT     struct stat
  #define RT_STAT_FN  stat
  #define RT_FSEEK    fseeko
  #define RT_FTELL    ftello
  #define RT_OFF_T    off_t
#endif

#define ERRNO_OR_1 (errno ? errno : 1)

int32_t rt_fs_mkdir(const char* path) {
    errno = 0;
    return RT_MKDIR(path) == 0 ? 0 : ERRNO_OR_1;
}

int32_t rt_fs_rename(const char* src, const char* dst) {
    errno = 0;
    return rename(src, dst) == 0 ? 0 : ERRNO_OR_1;
}

// Remove a file or (empty) directory. `remove` unlinks files everywhere but on
// some platforms (notably Windows) won't touch a directory, so fall back to
// rmdir when the path turns out to be one.
int32_t rt_fs_remove(const char* path) {
    errno = 0;
    if (remove(path) == 0) return 0;
    RT_STAT s;
    if (RT_STAT_FN(path, &s) == 0 && S_ISDIR(s.st_mode)) {
        errno = 0;
        if (RT_RMDIR(path) == 0) return 0;
    }
    return ERRNO_OR_1;
}

uint8_t* rt_fs_read(const char* path, uint64_t* out_len, int32_t* out_err) {
    errno = 0;
    FILE* f = fopen(path, "rb");
    if (!f) {
        *out_err = ERRNO_OR_1;
        return NULL;
    }
    if (RT_FSEEK(f, 0, SEEK_END) != 0) {
        *out_err = ERRNO_OR_1;
        fclose(f);
        return NULL;
    }
    RT_OFF_T n = RT_FTELL(f);
    if (n < 0 || (uint64_t)n >= (uint64_t)SIZE_MAX) {
        *out_err = n < 0 ? ERRNO_OR_1 : ENOMEM;
        fclose(f);
        return NULL;
    }
    rewind(f);
    // one extra byte for the NUL std/string relies on for a borrowable `str`.
    uint8_t* buf = (uint8_t*)malloc((size_t)n + 1);
    if (!buf) {
        *out_err = ENOMEM;
        fclose(f);
        return NULL;
    }
    size_t rd = fread(buf, 1, (size_t)n, f);
    if (ferror(f)) {
        *out_err = ERRNO_OR_1;
        free(buf);
        fclose(f);
        return NULL;
    }
    fclose(f);
    buf[rd] = 0;
    *out_len = (uint64_t)rd;
    return buf;
}

int32_t rt_fs_write(const char* path, const uint8_t* data, uint64_t len, uint64_t* out_written) {
    errno = 0;
    FILE* f = fopen(path, "wb");
    if (!f) {
        *out_written = 0;
        return ERRNO_OR_1;
    }
    size_t wr = fwrite(data, 1, (size_t)len, f);
    int err = (wr != (size_t)len) ? (ERRNO_OR_1) : 0;
    if (fclose(f) != 0 && !err)
        err = ERRNO_OR_1;
    *out_written = (uint64_t)wr;
    return err;
}

int32_t rt_fs_copy(const char* src, const char* dst, uint64_t* out_bytes) {
    errno = 0;
    *out_bytes = 0;
    FILE* in = fopen(src, "rb");
    if (!in) return ERRNO_OR_1;
    FILE* out = fopen(dst, "wb");
    if (!out) {
        int e = ERRNO_OR_1;
        fclose(in);
        return e;
    }
    char b[65536];
    size_t n;
    int err = 0;
    uint64_t total = 0;
    while ((n = fread(b, 1, sizeof b, in)) > 0) {
        if (fwrite(b, 1, n, out) != n) {
            err = ERRNO_OR_1;
            break;
        }
        total += (uint64_t)n;
    }
    if (!err && ferror(in)) err = ERRNO_OR_1;
    if (fclose(out) != 0 && !err) err = ERRNO_OR_1;
    fclose(in);
    *out_bytes = total;
    return err;
}

int32_t rt_fs_exists(const char* path) {
    RT_STAT s;
    return RT_STAT_FN(path, &s) == 0 ? 1 : 0;
}

int32_t rt_fs_is_dir(const char* path) {
    RT_STAT s;
    if (RT_STAT_FN(path, &s) != 0) return 0;
    return S_ISDIR(s.st_mode) ? 1 : 0;
}

const char* rt_fs_strerror(int32_t code) { return strerror(code); }
// --- Open file handles (std/fs `File`) ---------------------------------------
//
// A handle is a malloc'd RtFile, opaque to haven. Beyond the FILE it remembers
// the last direction of I/O: C requires a seek or flush between a read and a
// following write (and vice versa) on an update stream, and silently corrupts
// data without one, so the shims insert that repositioning themselves.

#ifdef _WIN32
  #include <io.h>                // _fileno
  #define RT_FSTAT    _fstat64
  #define RT_FILENO   _fileno
#else
  #define RT_FSTAT    fstat
  #define RT_FILENO   fileno
#endif

enum { RT_LAST_NONE = 0, RT_LAST_READ = 1, RT_LAST_WRITE = 2 };

typedef struct {
    FILE* f;
    int last;
} RtFile;

// `mode`: 0 read ("rb"), 1 create/truncate for read+write ("w+b"),
// 2 existing for read+write ("r+b"), 3 append, creating if missing ("ab").
void* rt_fs_open(const char* path, int32_t mode, int32_t* out_err) {
    static const char* modes[] = { "rb", "w+b", "r+b", "ab" };
    errno = 0;
    if (mode < 0 || mode > 3) {
        *out_err = EINVAL;
        return NULL;
    }
    RtFile* h = (RtFile*)malloc(sizeof(RtFile));
    if (!h) {
        *out_err = ENOMEM;
        return NULL;
    }
    h->f = fopen(path, modes[mode]);
    if (!h->f) {
        *out_err = ERRNO_OR_1;
        free(h);
        return NULL;
    }
    h->last = RT_LAST_NONE;
    return h;
}

// Close and free the handle. Returns 0 or the errno from flushing/closing,
// which is where a buffered write's failure (a full disk) finally shows up.
int32_t rt_fs_close(void* handle) {
    RtFile* h = (RtFile*)handle;
    errno = 0;
    int err = fclose(h->f) == 0 ? 0 : ERRNO_OR_1;
    free(h);
    return err;
}

// Switch the stream's direction if needed (see above).
static int rt_fs_turn(RtFile* h, int dir) {
    if (h->last != RT_LAST_NONE && h->last != dir) {
        if (RT_FSEEK(h->f, 0, SEEK_CUR) != 0) return ERRNO_OR_1;
    }
    h->last = dir;
    return 0;
}

// Read up to `len` bytes. Fewer than `len` only at the end of the file;
// 0 means the end was already reached.
int32_t rt_fs_read_into(void* handle, uint8_t* buf, uint64_t len, uint64_t* out_read) {
    RtFile* h = (RtFile*)handle;
    errno = 0;
    *out_read = 0;
    int err = rt_fs_turn(h, RT_LAST_READ);
    if (err) return err;
    size_t rd = fread(buf, 1, (size_t)len, h->f);
    *out_read = (uint64_t)rd;
    if (rd < (size_t)len && ferror(h->f)) {
        clearerr(h->f);
        return ERRNO_OR_1;
    }
    return 0;
}

// Write all `len` bytes, or fail.
int32_t rt_fs_write_from(void* handle, const uint8_t* buf, uint64_t len) {
    RtFile* h = (RtFile*)handle;
    errno = 0;
    int err = rt_fs_turn(h, RT_LAST_WRITE);
    if (err) return err;
    if (fwrite(buf, 1, (size_t)len, h->f) != (size_t)len) {
        clearerr(h->f);
        return ERRNO_OR_1;
    }
    return 0;
}

// Move to `off` relative to `whence` (0 start, 1 current, 2 end) and report
// the new position from the start.
int32_t rt_fs_seek(void* handle, int64_t off, int32_t whence, uint64_t* out_pos) {
    RtFile* h = (RtFile*)handle;
    static const int whences[] = { SEEK_SET, SEEK_CUR, SEEK_END };
    errno = 0;
    if (whence < 0 || whence > 2) return EINVAL;
    if (RT_FSEEK(h->f, (RT_OFF_T)off, whences[whence]) != 0) return ERRNO_OR_1;
    RT_OFF_T pos = RT_FTELL(h->f);
    if (pos < 0) return ERRNO_OR_1;
    // a seek is a valid turning point in either direction.
    h->last = RT_LAST_NONE;
    *out_pos = (uint64_t)pos;
    return 0;
}

int32_t rt_fs_flush(void* handle) {
    RtFile* h = (RtFile*)handle;
    errno = 0;
    return fflush(h->f) == 0 ? 0 : ERRNO_OR_1;
}

// The file's size in bytes, including anything still in the write buffer.
int32_t rt_fs_size(void* handle, uint64_t* out_len) {
    RtFile* h = (RtFile*)handle;
    errno = 0;
    if (h->last == RT_LAST_WRITE && fflush(h->f) != 0) return ERRNO_OR_1;
    RT_STAT s;
    if (RT_FSTAT(RT_FILENO(h->f), &s) != 0) return ERRNO_OR_1;
    *out_len = (uint64_t)s.st_size;
    return 0;
}
