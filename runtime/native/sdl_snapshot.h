#pragma once

#include "sdl_timing.h"
// The same C aggregate initializers are used by DXGI.
#if defined(__cplusplus) && defined(__GNUC__)
#pragma GCC diagnostic push
#pragma GCC diagnostic ignored "-Wmissing-field-initializers"
#endif
#include "presentation_timing.h"
#if defined(__cplusplus) && defined(__GNUC__)
#pragma GCC diagnostic pop
#endif

#ifdef __cplusplus
extern "C" {
#endif

// Record only accepted submissions, before the next feedback dispatch. A
// timestamp of zero indicates that the presenter did not observe that event.
void ml_timing_frame(SdlTiming *t, uint64_t id, uint64_t submit, uint64_t target,
                     uint64_t start, uint64_t prepared);
int ml_sdl_snapshot(SdlTiming *t, uint64_t now, void *tracker, unsigned fps, unsigned hz,
                    M7TimingSnapshot *out, size_t size);
unsigned ml_sdl_points(const SdlTiming *t, M7GraphFrame *out, unsigned capacity);

#ifdef __cplusplus
}
#endif
