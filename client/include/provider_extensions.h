#pragma once
#include "session_hooks.h"

// The base remains M7MediaV1. Advertise M7_EXTENDED_ROLE for M7MapperV1
// or M7_ROLE_V2 for the V2 tables below. Set size to the entire table.
// The two role versions are mutually exclusive.
enum { M7_EXTENDED_ROLE = 64, M7_ROLE_V2 = 256, M7_LOCAL_FEEDBACK_SOURCE = 512,
       M7_DATA_VIEW = 1024 };

// Both rectangles use normalized x, y, width, height. The filter draws the
// crop and any layers in the existing filter call. Return their mapping here.
// After an accepted real picture, schedule may return ordered microsecond
// offsets strictly inside the offered interval, or zero to skip. Pair schedule
// with extra. The host may skip any slot. index refers to the original list.
// Offsets start at acceptance. A slot expires at the next offset or interval
// end. Each extra starts with the real picture's pixels. Return 1 to submit.
// Alternatively redraw may request a fresh filter pass on idle. All memory
// is borrowed for one call. Neither path owns the presentation clock.
typedef struct { float source[4], destination[4]; } M7ViewportV1;
typedef struct {
    M7MediaV1 base;
    void (*viewport)(void*, M7ViewportV1*);
    int32_t (*schedule)(void*, const M7FrameMeta*, uint32_t interval_us,
                        uint32_t *offsets_us, uint32_t capacity);
    int32_t (*extra)(void*, uint8_t*, size_t, const M7FrameMeta*, uint64_t now_us, uint32_t index);
    void (*submitted)(void*, uint32_t generated, uint32_t accepted);
    int32_t (*redraw)(void*, uint64_t now_us);
} M7VideoLayerV2;

enum { M7_FOCUSED_POLL=10, M7_SEND_TOUCH=6, M7_SEND_PEN=7,
       M7_SET_POINTER=8, M7_LOCAL_ACTION=9, M7_PAD_BUTTONS=10 };
enum { M7_LOCAL_STATS=1, M7_LOCAL_OVERLAY=2, M7_LOCAL_DISCONNECT=3,
       M7_LOCAL_FULLSCREEN=4, M7_LOCAL_MINIMIZE=5, M7_LOCAL_CAPTURE=6,
       M7_LOCAL_MOUSE_MODE=7, M7_LOCAL_CURSOR=8, M7_LOCAL_REGION=9,
       M7_LOCAL_KEYBOARD_GRAB=10 };
typedef struct {
    M7DesktopEventV1 base;
    float pressure;
    uint32_t contacts_supported;
    uint64_t now_us;
    M7ViewportV1 viewport;
} M7FocusedEventV1;
typedef struct {
    M7DesktopReportV1 base; // x,y in logical window pixels for contacts
    uint32_t pointer_id;
    uint8_t phase, tool, buttons, tilt;
    float pressure, major, minor;
    uint16_t rotation;
} M7InputReportV1;
typedef struct {
    M7MediaV1 base;
    // Includes focused polls. Use M7_DESKTOP_DEFAULT to delegate a real event.
    // For M7_SET_POINTER, x selects absolute mode, y selects local visibility.
    // M7_PAD_BUTTONS uses x as the current primary button mask. Zero
    // releases this mapper's contribution. Local actions use x as the ID.
    int32_t (*map)(void*, const M7FocusedEventV1*, M7InputReportV1*, uint32_t capacity);
} M7MapperV1;

typedef struct {
    M7MediaV1 base;
    // Use the supplied QPC or CLOCK_MONOTONIC domain. Return 1 if available.
    int32_t (*clock)(void*, uint64_t now_us, M7AudioClockV1*);
} M7AudioOutputV2;

// Shared by data, audio and device providers. Borrowed for one callback.
// encoding is an open-ended, NUL-terminated format name. Current producers
// use pcm_s16le, pcm_s16be or application/octet-stream. Inspect it first.
// frame_bytes is the interleaved stride. record_bytes / frame_bytes is the
// frame count. The transfer may split a record across callbacks. For
// unframed data stride, channels and rate may be zero.
// speaker_mask follows WAVEFORMATEXTENSIBLE, zero if unknown or inapplicable.
// Never infer layout from channel count, or duration from payload length alone.
typedef struct {
    uint32_t size;
    const char *encoding;
    uint32_t channels, rate;
    uint64_t speaker_mask;
    size_t frame_bytes;
    const uint8_t *data;
    size_t bytes;
    uint64_t record_bytes, offset; // logical length and this chunk's start
    uint32_t event;
    const uint8_t *descriptor; // optional borrowed UTF-8 JSON, no trailing NUL
    size_t descriptor_bytes;
} M7DataViewV1;
enum { M7_DATA_CHUNK, M7_DATA_BEGIN, M7_DATA_END };

// data-output/1. Set only M7_DATA_VIEW. The data-stream-v1 command sends
// BEGIN with the descriptor, then chunks and END on clean completion.
// Return 0 to accept. Any other value aborts this transfer. Always close.
typedef struct {
    M7MediaV1 base;
    int32_t (*submit)(void*, const M7DataViewV1*);
} M7DataOutputV1;

// audio-output/1. Set M7_ROLE_V2 | M7_DATA_VIEW. The standalone pipe
// requires zero for every event, including BEGIN and END. The decoder
// submits complete PCM records as CHUNK events without BEGIN or END.
typedef struct {
    M7AudioOutputV2 output; // clock optional here
    // Called instead of base.audio. Same queued/dropped/error convention.
    int32_t (*submit)(void*, const M7DataViewV1*);
} M7AudioOutputExV2;

// Independent opt-in for desktop-input or audio-output, including base tables.
// Export m7_poll_local_feedback_v1 with C linkage and the signature below. Set
// M7_LOCAL_FEEDBACK_SOURCE. A focused input poll or accepted audio block
// offers one opportunity. Return 1 for a short pulse on the selected pad.
// The host may discard unfocused, expired or conflicting requests.
typedef struct { uint16_t low, high, duration_ms; } M7LocalFeedbackV1; // 1..250 ms
typedef int32_t (*M7PollLocalFeedbackV1)(void*, uint64_t now_us, M7LocalFeedbackV1*);

typedef struct {
    uint32_t device, buttons;
    uint16_t capabilities; // transport capabilities validated for this family
    uint8_t fingers, motion;
    float contact[2][3];   // x,y,pressure normalized
    float sensor[2][3];    // acceleration in m/s^2, gyro in deg/s
} M7PadDetailsV2;
enum { M7_FEEDBACK_RESET, M7_MOTORS, M7_TRIGGERS, M7_WAVEFORM, M7_DEVICE_REPORT,
       M7_LOCAL_MOTORS, M7_MOTION_RATE };
typedef struct {
    uint32_t kind, sequence;
    uint16_t low, high, duration_ms, bytes;
    uint8_t data[960]; // interleaved little endian stereo s16 or native report
} M7FeedbackV1;
typedef struct { uint8_t fingers; float contact[2][3]; } M7SurfaceV1;
typedef struct {
    M7ControllerMediaV1 controller;
    int32_t (*details)(void*, M7PadDetailsV2*);
    void (*feedback)(void*, const M7FeedbackV1*);
    int32_t (*surface)(void*, uint8_t index, M7SurfaceV1*); // additional primary surface
    // After controllers(), return 1 to route this additional array index,
    // 0 to omit. No callback means primary only. Keep indices stable.
    int32_t (*attached)(void*, uint8_t index);
    // Optional, independent telemetry for attached indices 1..15. Same
    // reading convention as controller.battery for index 0.
    int32_t (*battery_at)(void*, uint8_t index, uint8_t *state, uint8_t *percent);
    // Optional native arrival descriptor for a supported family/capability.
    // The adapter supplies the exact required length for the primary (index 0).
    // Return bytes written. Supply cached data, as this may run on each poll.
    int32_t (*attributes)(void*, uint8_t index, uint8_t *out, uint32_t capacity);
} M7PadSourceV2;

// M7_DATA_VIEW with M7_ROLE_V2. Scalar effects still go to source.feedback.
// M7_WAVEFORM and M7_DEVICE_REPORT go only to payload.
typedef struct {
    M7PadSourceV2 source;
    void (*payload)(void*, uint32_t kind, uint32_t sequence, const M7DataViewV1*);
} M7PadSourceExV2;
