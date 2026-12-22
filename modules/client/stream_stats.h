#pragma once
#include <stdint.h>
#include <stddef.h>
#include "policy_stats.h"
#ifdef __cplusplus
extern "C" {
#endif
// Completed one-second windows. A frame that never reaches the pacer still
// contributes to ingress; a skipped Present never contributes to rendering FPS.
typedef struct {
  uint64_t duration_us, received, missing, decoded, rendered, pacing_skips;
  uint64_t decode_samples, decode_us, decode_queue_us, after_output_us, render_us;
  uint32_t live, rtt_ms, variance_ms, smooth_valid;
  double smooth_percent;
  uint64_t host_frames, host_min, host_max, host_sum; // host units: 0.1 ms
  uint64_t received_bytes, reassembly_us, reassembly_samples;
  double received_mbps, host_pacing_percent;
  uint32_t host_pacing_valid, gpu_draw_us; // Mean of completed Vulkan draws, 0 if unavailable.
  uint64_t output_to_submit_us, submit_samples;
} M7StreamStats;
// Optional Wayland display evidence for the shared HUD. A packet age includes processing and
// cannot be summed with the provider's playout delay or capture latency.
typedef struct {
    uint64_t age_us, limit_us;
    unsigned recent, missed, packet_median_us, submit_median_us, smooth;
    unsigned timed;
    int32_t buffer_us; // Timed Vulkan median above headroom. Negative until matched.
    M7Severity severity;
} M7DisplayHud;
typedef struct { char policy[448], latency[128]; } M7CompactText;
void ml_stats_compact(const M7PolicyStats *p,const M7CaptureStats *c,const M7CaptureWindow *window,int32_t flip_delay_us,M7CompactText *out);
void ml_stats_compact_score(const M7PolicyStats *p,const M7PacingScore *score,const M7DisplayHud *displayHud,const M7CaptureStats *c,
                            const M7CaptureWindow *window,int32_t flip_delay_us,M7CompactText *out);
void ml_stats_start(uint64_t now,const int32_t *settings);
void ml_stats_input(uint64_t now,uint32_t sequence,uint32_t rtp,int live,uint32_t host,uint32_t rtt,uint32_t variance,uint32_t bytes,uint64_t first,uint64_t assembled);
void ml_stats_decode(uint64_t now,uint64_t assembled,uint64_t start);
void ml_stats_gpu_frame(uint64_t now,uint64_t assembled,uint64_t start,uint64_t decode_us,uint64_t draw_us);
// repair is -1 when disabled, 0 for an original, 1 for a reconstructed picture.
void ml_stats_render(uint64_t now,uint64_t decoded,uint64_t start,uint64_t submit,int accepted,int repair);
M7RepaintStats ml_stats_repaint(void);
void ml_stats_changed_pixels(uint64_t now,uint32_t changed,uint32_t total);
void ml_stats_append_repaint(char *text,size_t size,const M7RepaintStats *stats,int separate_line);
void ml_stats_read(uint64_t now,M7StreamStats *out);
#ifdef __cplusplus
}
#endif
