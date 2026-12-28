#pragma once
// Trusted application-package modules only. C ABI, cdecl, host bitness. Every
// argument except the SDL window is borrowed for one synchronous call. Keep
// the table and its strings alive until unload. Never throw across this ABI.
#include <stddef.h>
#include <stdint.h>
#include "provider_settings.h"
#include "desktop_provider.h"
#include "frame_timing.h"
#include "pyro/packets.h"

#ifdef _WIN32
#define M7_MEDIA_EXPORT __declspec(dllexport)
#else
#define M7_MEDIA_EXPORT __attribute__((visibility("default")))
#endif

// SDL objects in video-render/2, video-repair/2, video-draw/2 and
// video-source/2 belong to this SDL. Version 1 of each lent SDL 2 objects.
// Never link SDL 2: the host refuses a plugin that loads it.
#define M7_SDL_MAJOR 3

enum {
  M7_MEDIA_ABI = 1,
  // Capabilities in the provider table.
  M7_HARDWARE_DECODER = 1,
  M7_WINDOW_OPENGL = 2,
  M7_WINDOW_VULKAN = 4,
  M7_CONTROLLER_BATTERY = 32,
  // Session flags in the open request.
  M7_VIDEO_HDR = 1,
  M7_VIDEO_VSYNC = 2,
  M7_VIDEO_PACING = 4,
  // video-render/2 only. Advertise in capabilities and check the matching
  // open flag before reading M7RenderFrameV1 from the submit argument.
  M7_RENDER_DECODE_OUTPUT = 16,
  // Test info->format against these masks. Frames are tightly packed
  // Y, U, V planes, with ceil(width/2) x ceil(height/2) chroma unless 4:4:4.
  // 10-bit samples use the low bits of little-endian uint16_t words.
  M7_FORMAT_TEN_BIT = 0xcaa00,
  M7_FORMAT_444 = 0xacc04,
};

typedef struct {
  uint32_t size, flags;
  const M7SettingV1 *settings; // effective values, terminated by {NULL, NULL}
  uint32_t width, height, fps, format; // negotiated Moonlight VIDEO_FORMAT_*
  void *window; // video-render only: borrowed SDL_Window* through close
  uint32_t channels, rate; // Stream channels and rate in Hz when supplied, zero otherwise
} M7OpenV1;

// When M7_RENDER_DECODE_OUTPUT is active, submit's metadata points to base.
// Otherwise only M7FrameMeta is available, including on older hosts.
typedef struct {
  M7FrameMeta base;
  // Local microseconds on the decode_submit_us clock, sampled when this
  // picture became available to the host, before filters or presentation.
  // Zero means unknown. GPU readiness and display time are separate.
  uint64_t decoder_output_us;
} M7RenderFrameV1;

typedef struct {
  uint32_t buttons; // Moonlight button mask
  uint8_t lt, rt;
  int16_t lx, ly, rx, ry;
} M7PadV1;
typedef struct {
  M7PadV1 state;
  uint32_t family; // 0 unknown, 1 Xbox, 2 PlayStation, 3 Nintendo, 4 Steam
} M7ControllerV1;

typedef struct {
  uint32_t version, size;
  const char *id, *contract; // exact binding identity, both NUL-terminated
  uint32_t capabilities;
  // Called on the owner thread. Return NULL on failure. Every successful
  // open is paired with one close, including partial session startup.
  void *(*open)(const M7OpenV1 *);
  void (*close)(void *);
  void (*reset)(void *); // required for decode, audio and desktop input

  // Implement only the selected contract. Leave unrelated callbacks NULL.
  // video-decode/1: send returns 0. Receive returns 1 complete planar frame or
  // 0 drained. Carry the matching unit's metadata through decode reordering.
  int32_t (*send)(void *, const uint8_t *, size_t, const M7FrameMeta *, uint32_t idr,
                  const M7PyroPacket *, size_t packet_count, uint32_t critical_packets);
  int32_t (*receive)(void *, uint8_t *, size_t, M7FrameMeta *);
  // video-render/2: 0 accepted or 1 skipped. Neither is a display timestamp.
  int32_t (*submit)(void *, const uint8_t *, size_t, const M7FrameMeta *, uint64_t id,
                    uint32_t overlay);
  // video-filter/1: in-place planar YUV, after any managed operation. Return 0.
  int32_t (*filter)(void *, uint8_t *, size_t, const M7FrameMeta *);
  // controller-source/1: number written (0..capacity), primary first.
  int32_t (*controllers)(void *, M7ControllerV1 *, uint32_t capacity);
  // audio-output/1: interleaved signed 16-bit PCM. 0 queued, 1 dropped.
  int32_t (*audio)(void *, const int16_t *, uint32_t frames_per_channel);
  // desktop-input/1: reset clears the mapping state on loss of capture.
  int32_t (*desktop)(void *, const M7DesktopEventV1 *, M7DesktopReportV1 *, uint32_t capacity);
} M7MediaV1;

// Optional controller-source/1 tail. Set M7_CONTROLLER_BATTERY and set
// base.size to sizeof(M7ControllerMediaV1). After a nonempty controllers()
// poll, report the cached reading for its first pad on the same thread.
// Return 1 with both bytes, 0 when unavailable, or negative on error.
// State: 0 unknown, 1 absent, 2 discharging, 3 charging, 4 plugged in but
// not charging, 5 full. Percentage is 0..100 or 255 when unknown.
typedef struct {
  M7MediaV1 base;
  int32_t (*battery)(void *, uint8_t *state, uint8_t *percent);
} M7ControllerMediaV1;

#ifdef __cplusplus
extern "C"
#endif
M7_MEDIA_EXPORT const M7MediaV1 *m7_get_media_v1(void);

// Optional. One library can serve several contracts, for example the input and
// drawing halves of a zoom plugin that share a position. Export this instead of
// m7_get_media_v1, returning the table for "video-draw/2" and so on, or NULL.
// Each contract keeps its own binding and ID. The extra bindings name the
// library's owner in "library". Contracts can run on different threads, so
// guard what they share.
typedef const M7MediaV1 *(*M7GetProviderV1)(const char *contract);
