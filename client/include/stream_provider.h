#pragma once
#include "provider_extensions.h"

struct VsFrameV1; // Definition in stream_compat.h for packet-aware providers.

// Package roles use the usual m7_get_media_v1 entry, full base.size and
// base.capabilities = 0. All pointers are borrowed for the enclosing call.
// See runtime/stream-providers.md for command and event schemas.
typedef int32_t (*M7WriteV1)(void *destination, const uint8_t *bytes,
                             size_t count);

// host-provider/1. The arguments are UTF-8 JSON. Return zero on success.
// "authorize" produces a private, opaque handoff for the session provider.
// Other commands produce backend output. Only call write synchronously.
typedef struct {
  M7MediaV1 base;
  int32_t (*call)(void *, const char *operation, const uint8_t *args,
                  size_t length, M7WriteV1 write, void *destination);
} M7HostProviderV1;

// stream-io/1. Supplied by the viewer to the session provider. Use only
// synchronously on the session thread, during start, pump, event or stop.
// Video is one complete coded picture in the negotiated decoder format.
// source_us is a stream timestamp in microseconds, zero if unknown.
// Return 0 accepted, 1 discontinuity (send a new independent picture),
// -1 invalid or closed. The viewer may also send a refresh event.
typedef struct {
  uint32_t version, size;
  void *context;
  uint64_t (*now_us)(void);
  int32_t (*stopped)(void *);
  int32_t (*video)(void *, const uint8_t *, size_t bytes, uint32_t sequence,
                   uint64_t source_us, uint32_t independent);
  // Route a self-described block to the selected output. Zero accepted,
  // 1 dropped/backpressure, -1 unsupported or failed. Check the result.
  int32_t (*submit)(void *, const char *output, const M7DataViewV1 *);
  // Bounded local feedback on the focused controller. See M7LocalFeedbackV1.
  int32_t (*feedback)(void *, const M7LocalFeedbackV1 *);
  // Discard an incomplete prediction chain and request a refresh.
  void (*discontinuity)(void *);
  // Return 1 for the played position of a clocked package audio output,
  // 0 when unavailable. The clock uses the same domain as now_us.
  int32_t (*audio_clock)(void *, M7AudioClockV1 *);
  // Optional tail. Check size through the end of this member before reading it.
  // video_frame preserves the original RTP clock, receive times and packet map.
  int32_t (*video_frame)(void *, const struct VsFrameV1 *);
} M7StreamIoV1;

// session-provider/1. open + negotiate run on the calling thread. A successful
// negotiation transfers exclusive ownership once to the session worker.
// If viewer setup fails, close can instead run on the original thread.
// negotiate writes a JSON description of the local media required, retaining
// private peer state in the instance. All callbacks must be bounded.
// start returns 0 once connected. pump returns 0 when idle, 1 on clean
// remote end, 2 to poll again immediately, negative on failure. event gets
// one UTF-8 JSON report, returning 0 on success. stop follows every successful
// start, even on failure. close must also undo partially completed startup.
typedef struct {
  M7MediaV1 base;
  int32_t (*negotiate)(void *, const uint8_t *request, size_t request_bytes,
                       const uint8_t *handoff, size_t handoff_bytes,
                       M7WriteV1 write, void *destination);
  int32_t (*start)(void *, const M7StreamIoV1 *);
  int32_t (*pump)(void *, const M7StreamIoV1 *, uint64_t wait_us);
  int32_t (*event)(void *, const M7StreamIoV1 *, const uint8_t *json,
                   size_t bytes);
  void (*stop)(void *, const M7StreamIoV1 *);
} M7SessionProviderV1;
