#pragma once
#include "frame_timing.h"
#include "stream_stats.h"
#include <stddef.h>
#ifdef __cplusplus
extern "C" {
#endif
typedef struct SdlTiming SdlTiming;
SdlTiming *ml_timing_open(void);
void ml_timing_close(SdlTiming *);
void ml_timing_reset(SdlTiming *);
// For a timing trace without the HUD, pass a null history. Never export
// the uncorrelated host timestamp or substitute an estimated capture here.
typedef struct { uint64_t client_us, uncertainty_us; } M7CaptureSample;
M7CaptureSample ml_timing_submit(SdlTiming *, uint64_t id, uint64_t submit, const M7FrameMeta *meta);
void ml_timing_display(SdlTiming *, uint64_t id, uint64_t timestamp, uint64_t error, int hardware);
M7DisplayHud ml_feedback_display_hud(void *tracker, uint64_t now);
int ml_feedback_snapshot(void *tracker, uint64_t now, M7PolicyStats *stats, int32_t *flip,
                         M7RepaintStats *repaint, M7PacingScore *score);
typedef struct {
    uint64_t swaps, presented, pairs, evaluated_us;
    uint64_t retimed, misses;
    unsigned fifo_version;
    uint64_t matched_swaps, phase_misses;
} M7DisplayPacing;
M7DisplayPacing ml_feedback_display_pacing(void *tracker);
void ml_timing_compact(SdlTiming *, uint64_t now, const M7PolicyStats *, const M7PacingScore *,
                       const M7DisplayHud *displayHud, int32_t flip, M7CompactText *);
#ifdef __cplusplus
}
#endif
