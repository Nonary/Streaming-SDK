#pragma once
#include <stdint.h>

// Copied with the coded packet (FFmpeg COPY_OPAQUE), never associated by
// decode order. All producer boundaries use absolute QPC microseconds on Windows.
typedef struct {
  uint32_t tags[4]; // sequence, RTP, RTP valid, HDR
  uint64_t receive_us, reassembled_us, decode_submit_us;
  uint32_t lost_packets, modeled_lead_us; // capture -> first packet estimate; formerly reserved (zero)
  uint64_t capture_host_us; // optional host clock, NOT QPC or RTP
} M7FrameMeta;
// A picture the host made itself (a filter's extra or a redraw) has no source
// packet, so its metadata is all zero. It must not enter any source history.
static inline int m7_generated(const M7FrameMeta *m) {
  return !m->tags[0] && !m->tags[1] && !m->tags[2] && !m->reassembled_us && !m->decode_submit_us;
}
uint64_t ml_frame_clock(void);
