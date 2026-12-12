// Process spawning, exposed to the language via std/process. Windows and POSIX
// disagree on how you launch a child, wait for it, and read its exit status;
// those differences are normalized here so std/process stays a thin, portable
// wrapper (the same role rt_fs_* plays for std/fs).
//
// Two shapes are offered. `rt_proc_run` spawns a child that inherits this
// process's stdout/stderr (its output flows straight to the terminal) and hands
// back only the exit code. `rt_proc_capture` redirects the child's stdout and
// stderr into temp files, then slurps each into a malloc'd, NUL-terminated
// buffer (freeable by rt_free, so std/process can adopt it directly into a
// `Vec<u8>`/`String`).
//
// The error convention mirrors std/fs: every call returns 0 when the child was
// launched and waited on, or a positive C `errno` when the *spawn itself* failed
// (program not found, etc.), which std/process wraps in a `ProcError`. A child
// that runs and exits nonzero is NOT an error here - that shows up as the exit
// code in *out_code, for the caller to interpret.

#define _CRT_SECURE_NO_WARNINGS

#include <errno.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <stdio.h>

#ifdef _WIN32
  #define WIN32_LEAN_AND_MEAN
  #include <process.h>       // _spawnvp, _P_WAIT
  #include <windows.h>       // CreateProcessA, CreateFileA, ReadFile, etc.
#else
  #include <unistd.h>        // close, read, lseek, unlink, STDOUT_FILENO, STDERR_FILENO
  #include <spawn.h>         // posix_spawnp, posix_spawn_file_actions_*
  #include <sys/wait.h>      // waitpid, WIF*
  extern char** environ;
#endif

// Build a NUL-terminated argv: [program, args[0..nargs), NULL]. `args` may be
// NULL when nargs == 0 (an empty Vec has a null buffer). Caller frees the array
// (not the strings, which are borrowed). Returns NULL on allocation failure or
// count overflow.
static char** rt_build_argv(const char* program, const char* const* args, uint64_t nargs) {
    if (nargs > (uint64_t)(SIZE_MAX / sizeof(char*)) - 2u) return NULL;
    char** argv = (char**)malloc((size_t)(nargs + 2u) * sizeof(char*));
    if (!argv) return NULL;
    argv[0] = (char*)program;
    for (uint64_t i = 0; i < nargs; i++) {
        argv[i + 1] = (char*)args[i];
    }
    argv[nargs + 1] = NULL;
    return argv;
}

#ifdef _WIN32

static int32_t rt_win32_err_to_errno(DWORD err) {
    switch (err) {
        case ERROR_FILE_NOT_FOUND:
        case ERROR_PATH_NOT_FOUND: return ENOENT;
        case ERROR_ACCESS_DENIED:  return EACCES;
        case ERROR_NOT_ENOUGH_MEMORY:
        case ERROR_OUTOFMEMORY:    return ENOMEM;
        case ERROR_BAD_EXE_FORMAT: return ENOEXEC;
        default:                   return EIO;
    }
}

// Append one Windows command-line argument using standard CommandLineToArgvW
// quoting rules.
static int rt_win32_append_arg(char** buf, size_t* len, size_t* cap, const char* arg, int need_space) {
    int needs_quotes = (*arg == '\0');
    for (const char* p = arg; *p; p++) {
        if (*p == ' ' || *p == '\t' || *p == '\n' || *p == '\v' || *p == '"') {
            needs_quotes = 1;
            break;
        }
    }
    // Worst-case growth: space + 2 quotes + 2x every char + NUL.
    size_t alen = strlen(arg);
    if (alen > (SIZE_MAX - *len - 4u) / 2u) return 0;
    size_t need = *len + (need_space ? 1u : 0u) + (needs_quotes ? 2u : 0u) + alen * 2u + 1u;
    if (need > *cap) {
        size_t ncap = *cap ? *cap : 256u;
        while (ncap < need) {
            if (ncap > SIZE_MAX / 2u) { ncap = need; break; }
            ncap *= 2u;
        }
        char* nb = (char*)realloc(*buf, ncap);
        if (!nb) return 0;
        *buf = nb;
        *cap = ncap;
    }
    char* out = *buf + *len;
    if (need_space) *out++ = ' ';
    if (!needs_quotes) {
        memcpy(out, arg, alen);
        out += alen;
    } else {
        *out++ = '"';
        for (const char* p = arg; *p; ) {
            size_t bs = 0;
            while (*p == '\\') { bs++; p++; }
            if (*p == '\0') {
                // Double trailing backslashes before closing quote.
                for (size_t k = 0; k < bs * 2u; k++) *out++ = '\\';
            } else if (*p == '"') {
                // Double backslashes + escape the quote.
                for (size_t k = 0; k < bs * 2u + 1u; k++) *out++ = '\\';
                *out++ = '"';
                p++;
            } else {
                for (size_t k = 0; k < bs; k++) *out++ = '\\';
                *out++ = *p++;
            }
        }
        *out++ = '"';
    }
    *out = '\0';
    *len = (size_t)(out - *buf);
    return 1;
}

static char* rt_win32_build_cmdline(const char* program, const char* const* args, uint64_t nargs) {
    char* buf = NULL;
    size_t len = 0, cap = 0;
    if (!rt_win32_append_arg(&buf, &len, &cap, program, 0)) { free(buf); return NULL; }
    for (uint64_t i = 0; i < nargs; i++) {
        if (!rt_win32_append_arg(&buf, &len, &cap, args[i], 1)) { free(buf); return NULL; }
    }
    return buf;
}

static HANDLE rt_win32_temp_handle(void) {
    char dir[MAX_PATH];
    char path[MAX_PATH];
    if (GetTempPathA(MAX_PATH, dir) == 0) return INVALID_HANDLE_VALUE;
    if (GetTempFileNameA(dir, "hvp", 0, path) == 0) return INVALID_HANDLE_VALUE;
    SECURITY_ATTRIBUTES sa;
    sa.nLength = sizeof(sa);
    sa.lpSecurityDescriptor = NULL;
    sa.bInheritHandle = TRUE;
    HANDLE h = CreateFileA(
        path,
        GENERIC_READ | GENERIC_WRITE,
        FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
        &sa,
        CREATE_ALWAYS,
        FILE_ATTRIBUTE_TEMPORARY | FILE_FLAG_DELETE_ON_CLOSE,
        NULL);
    if (h == INVALID_HANDLE_VALUE) {
        DeleteFileA(path);
    }
    return h;
}

static uint8_t* rt_win32_slurp_handle(HANDLE h, uint64_t* out_len) {
    *out_len = 0;
    LARGE_INTEGER zero;
    zero.QuadPart = 0;
    if (!SetFilePointerEx(h, zero, NULL, FILE_BEGIN)) return NULL;
    size_t cap = 4096;
    size_t len = 0;
    uint8_t* buf = (uint8_t*)malloc(cap);
    if (!buf) return NULL;
    for (;;) {
        if (cap - len < 4097u) {
            if (cap > SIZE_MAX / 2u) { free(buf); return NULL; }
            size_t ncap = cap * 2u;
            uint8_t* nb = (uint8_t*)realloc(buf, ncap);
            if (!nb) { free(buf); return NULL; }
            buf = nb;
            cap = ncap;
        }
        DWORD n = 0;
        if (!ReadFile(h, buf + len, 4096, &n, NULL)) {
            free(buf);
            return NULL;
        }
        if (n == 0) break;
        len += (size_t)n;
    }
    buf[len] = 0;
    *out_len = (uint64_t)len;
    return buf;
}

int32_t rt_proc_run(const char* program, const char* const* args, uint64_t nargs, int32_t* out_code) {
    *out_code = -1;
    char** argv = rt_build_argv(program, args, nargs);
    if (!argv) return ENOMEM;
    errno = 0;
    intptr_t status = _spawnvp(_P_WAIT, program, (const char* const*)argv);
    int32_t rc = 0;
    if (status == -1) rc = errno ? errno : 1;
    else *out_code = (int32_t)status;
    free(argv);
    return rc;
}

int32_t rt_proc_capture(const char* program, const char* const* args, uint64_t nargs,
                        int32_t* out_code,
                        uint8_t** out_stdout, uint64_t* out_stdout_len,
                        uint8_t** out_stderr, uint64_t* out_stderr_len) {
    *out_code = -1;
    *out_stdout = NULL; *out_stdout_len = 0;
    *out_stderr = NULL; *out_stderr_len = 0;

    char* cmdline = rt_win32_build_cmdline(program, args, nargs);
    if (!cmdline) return ENOMEM;

    HANDLE hout = rt_win32_temp_handle();
    HANDLE herr = rt_win32_temp_handle();
    if (hout == INVALID_HANDLE_VALUE || herr == INVALID_HANDLE_VALUE) {
        DWORD err = GetLastError();
        if (hout != INVALID_HANDLE_VALUE) CloseHandle(hout);
        if (herr != INVALID_HANDLE_VALUE) CloseHandle(herr);
        free(cmdline);
        return rt_win32_err_to_errno(err);
    }

    STARTUPINFOA si;
    ZeroMemory(&si, sizeof(si));
    si.cb = sizeof(si);
    si.dwFlags = STARTF_USESTDHANDLES;
    si.hStdInput = GetStdHandle(STD_INPUT_HANDLE);
    si.hStdOutput = hout;
    si.hStdError = herr;

    PROCESS_INFORMATION pi;
    ZeroMemory(&pi, sizeof(pi));

    if (!CreateProcessA(NULL, cmdline, NULL, NULL, TRUE, 0, NULL, NULL, &si, &pi)) {
        DWORD err = GetLastError();
        CloseHandle(hout);
        CloseHandle(herr);
        free(cmdline);
        return rt_win32_err_to_errno(err);
    }

    WaitForSingleObject(pi.hProcess, INFINITE);
    DWORD exit_code = 0;
    if (GetExitCodeProcess(pi.hProcess, &exit_code)) {
        *out_code = (int32_t)exit_code;
    }
    CloseHandle(pi.hProcess);
    CloseHandle(pi.hThread);

    *out_stdout = rt_win32_slurp_handle(hout, out_stdout_len);
    *out_stderr = rt_win32_slurp_handle(herr, out_stderr_len);

    CloseHandle(hout);
    CloseHandle(herr);
    free(cmdline);
    return 0;
}

#else

// Spawn `program` (searched on PATH) with `argv` and optional `actions`, wait
// for it, and store its exit status in *out_code.
static int32_t rt_spawn_wait(const char* program, char* const argv[],
                             const posix_spawn_file_actions_t* actions,
                             int32_t* out_code) {
    pid_t pid;
    int rc = posix_spawnp(&pid, program, actions, NULL, argv, environ);
    if (rc != 0) return rc;  // posix_spawnp returns an errno directly, not via errno
    int status = 0;
    while (waitpid(pid, &status, 0) < 0) {
        if (errno != EINTR) return errno ? errno : 1;
    }
    if (WIFEXITED(status))        *out_code = (int32_t)WEXITSTATUS(status);
    else if (WIFSIGNALED(status)) *out_code = 128 + (int32_t)WTERMSIG(status);
    else                          *out_code = -1;
    return 0;
}

// Open a fresh temp file for read+write, deleted automatically on close.
static int rt_temp_fd(void) {
    const char* tmp = getenv("TMPDIR");
    char path[4096];
    snprintf(path, sizeof path, "%s/hvpXXXXXX", (tmp && *tmp) ? tmp : "/tmp");
    int fd = mkstemp(path);
    if (fd >= 0) unlink(path);  // unlink now; the fd keeps it alive until close
    return fd;
}

// Read all of `fd` from offset 0 into a malloc'd, NUL-terminated buffer.
static uint8_t* rt_slurp_fd(int fd, uint64_t* out_len) {
    *out_len = 0;
    if (lseek(fd, 0, SEEK_SET) < 0) return NULL;
    size_t cap = 4096;
    size_t len = 0;
    uint8_t* buf = (uint8_t*)malloc(cap);
    if (!buf) return NULL;
    for (;;) {
        if (cap - len < 4097u) {
            if (cap > SIZE_MAX / 2u) { free(buf); return NULL; }
            size_t ncap = cap * 2u;
            uint8_t* nb = (uint8_t*)realloc(buf, ncap);
            if (!nb) { free(buf); return NULL; }
            buf = nb;
            cap = ncap;
        }
        ssize_t n;
        do {
            n = read(fd, buf + len, 4096);
        } while (n < 0 && errno == EINTR);
        if (n < 0) { free(buf); return NULL; }
        if (n == 0) break;
        len += (size_t)n;
    }
    buf[len] = 0;
    *out_len = (uint64_t)len;
    return buf;
}

int32_t rt_proc_run(const char* program, const char* const* args, uint64_t nargs, int32_t* out_code) {
    *out_code = -1;
    char** argv = rt_build_argv(program, args, nargs);
    if (!argv) return ENOMEM;
    int32_t rc = rt_spawn_wait(program, argv, NULL, out_code);
    free(argv);
    return rc;
}

int32_t rt_proc_capture(const char* program, const char* const* args, uint64_t nargs,
                        int32_t* out_code,
                        uint8_t** out_stdout, uint64_t* out_stdout_len,
                        uint8_t** out_stderr, uint64_t* out_stderr_len) {
    *out_code = -1;
    *out_stdout = NULL; *out_stdout_len = 0;
    *out_stderr = NULL; *out_stderr_len = 0;

    char** argv = rt_build_argv(program, args, nargs);
    if (!argv) return ENOMEM;

    int ofd = rt_temp_fd();
    int efd = rt_temp_fd();
    if (ofd < 0 || efd < 0) {
        int e = errno ? errno : 1;
        if (ofd >= 0) close(ofd);
        if (efd >= 0) close(efd);
        free(argv);
        return e;
    }

    // Redirect the child's stdout/stderr via posix_spawn_file_actions without
    // mutating the parent process's global fd 1/2.
    posix_spawn_file_actions_t actions;
    int rc = posix_spawn_file_actions_init(&actions);
    if (rc == 0) rc = posix_spawn_file_actions_adddup2(&actions, ofd, STDOUT_FILENO);
    if (rc == 0) rc = posix_spawn_file_actions_adddup2(&actions, efd, STDERR_FILENO);
    if (rc == 0) {
        rc = rt_spawn_wait(program, argv, &actions, out_code);
    }
    posix_spawn_file_actions_destroy(&actions);

    if (rc == 0) {
        *out_stdout = rt_slurp_fd(ofd, out_stdout_len);
        *out_stderr = rt_slurp_fd(efd, out_stderr_len);
    }

    close(ofd);
    close(efd);
    free(argv);
    return rc;
}

#endif

const char* rt_proc_strerror(int32_t code) { return strerror(code); }
