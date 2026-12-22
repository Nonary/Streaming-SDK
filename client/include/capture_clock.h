#pragma once
#include <stdint.h>
#ifdef __cplusplus
extern "C" {
#endif
// host + offset_us = absolute QPC microseconds. Never map from RTP or RTT alone.
typedef struct { int64_t offset_us; uint64_t uncertainty_us, generation; } M7CaptureClock;
typedef int (*M7CaptureClockReader)(uint64_t host, M7CaptureClock *out);
int ml_capture_clock(uint64_t host, M7CaptureClock *out);
// Bound the common-c-relative -> QPC bridge with a bracketed clock read.
static inline int m7_capture_correlate(uint64_t before, uint64_t relative, uint64_t after,
    int64_t offset, uint64_t uncertainty, uint64_t generation, M7CaptureClock *out) {
  if (after < before || after-before > 100 || after > INT64_MAX || relative > INT64_MAX) return 0;
  const uint64_t span = after-before, bound = (span+1)/2 + 2; // includes integer clock rounding
  const int64_t origin = (int64_t)(before+span/2) - (int64_t)relative;
  if ((origin > 0 && offset > INT64_MAX-origin) || (origin < 0 && offset < INT64_MIN-origin) ||
      uncertainty > UINT64_MAX-bound-1) return 0;
  out->offset_us = offset+origin; out->uncertainty_us = uncertainty+bound; out->generation = generation;
  return 1;
}
#ifdef __cplusplus
}
#endif
