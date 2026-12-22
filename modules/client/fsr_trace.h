#pragma once

#include <stdarg.h>
#include <stdio.h>

// The standalone renderer and socketpair tests have no Rust session owner.
#ifdef __linux__
#ifdef __cplusplus
extern "C"
#endif
void m7_fsr_line(const char *, size_t) __attribute__((weak));
#endif

static inline void m7_fsr_log(const char *format, ...) {
    va_list args;
    va_start(args, format);
#ifdef __linux__
    if (m7_fsr_line) {
        char line[768];
        int n = vsnprintf(line, sizeof line, format, args);
        m7_fsr_line(line, n > 0 && (size_t)n < sizeof line ? (size_t)n : 0);
    } else
#endif
        vfprintf(stderr, format, args);
    va_end(args);
}
