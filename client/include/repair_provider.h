#pragma once
#include "media_provider.h"

// Optional capability and open flag for Linux. The provider plans each
// slot. The presenter owns the Vulkan device, decoded planes and FSR shaders.
// Never pass a Vulkan handle to a provider expecting an SDL_Renderer.
enum { M7_REPAIR_VULKAN_FSR = 8, M7_REPAIR_DEADLINE_SWAP = 16 };
// A repair provider advertising DEADLINE_SWAP delegates scheduled Vulkan VRR
// to the host's whole-frame policy. Other modes still call repair normally.

// video-repair/1, on the presenter thread. The host calls once for each
// drawn real picture before its HUD. A provider can replace the pixels of
// this slot only. It has no swap chain and must never call Present.
typedef struct {
  M7OpenV1 base;
  void *device; // borrowed ID3D11Device or SDL_Renderer, NULL for M7_REPAIR_VULKAN_FSR
  uint32_t interval_tolerance_us; // session VRR tolerance, check base.size before reading
} M7RepairOpenV1;

// Optional scheduled VRR extension. The host supplies the first two fields.
// Write both outputs to propose a cadence, even when returning 0 (original
// pixels). The presenter forwards valid proposals to plan_with_proposal
// when available. Zero outputs leave scheduling to the normal planner.
typedef struct {
  uint64_t decoded_us;
  uint32_t refresh_us;
  uint32_t source_period_us; // intended spacing before deadline adjustments
  uint64_t target_us;        // proposed absolute QPC deadline
} M7RepairScheduleV1;

// Only when both sides negotiated M7_REPAIR_VULKAN_FSR. A return value of
// 1 requests the host shader at this fraction between the two originals.
typedef struct {
  M7RepairScheduleV1 base;
  float fraction;
} M7VulkanRepairScheduleV1;

typedef struct {
  uint32_t size, epoch;
  uint64_t id;
  const M7FrameMeta *frame, *next; // next is reserved, always NULL
  const uint8_t *yuv, *next_yuv;   // legacy CPU inputs, now NULL
  void *context, *back, *target;   // D3D11 immediate context, texture, RTV
  // Retired lookahead callback. Keep the original ABI offsets.
  void *user;
  int32_t (*draw_next)(void *user, void *rtv);
  uint64_t previous_target_us, now_us; // previous successful target and current QPC
  M7RepairScheduleV1 *schedule; // Linux requires this tail and uses no D3D pointers
} M7RepairFrameV1;

// Optional D3D11 request tail. The hold ended before this frame's decode.
typedef struct {
  M7RepairFrameV1 base;
  uint64_t overlap_us;
} M7DxgiRepairFrameV1;

// Optional Linux request tail. Older hosts supply only the base request.
// Read adaptive only if base.size covers the extension.
typedef struct {
  M7RepairFrameV1 base;
  uint32_t adaptive; // active Wayland VRR policy, not just a saved preference
} M7WaylandRepairFrameV1;

// Optional Wayland Vulkan extension. The host can draw at most one
// prediction from these two originals if the next input misses its slot.
// The provider only supplies a suggestion. No new source ID or RTP sample.
typedef struct {
  uint32_t wait_us; // from confirmed presentation, zero disables
  float fraction;  // >1 through 1.75, relative to the two originals
} M7StallPlanV1;
typedef struct {
  M7WaylandRepairFrameV1 wayland;
  M7StallPlanV1 *stall; // zero-initialized by the host
} M7StallRepairFrameV1;

// Optional Linux tail. Vulkan observations are from an older completed
// picture and never require a fence wait.
typedef struct {
  M7StallRepairFrameV1 base;
  uint64_t overlap_us;   // decode queue time inside the previous deliberate hold
  uint64_t gpu_decode_us; // zero if unavailable
  uint64_t gpu_draw_us;   // same completed Vulkan slot, including any repair
  uint64_t handoff_us;    // previous accepted target after WSI adjustment or later submit
  uint64_t *earliest_us;  // optional output, lower bound for display retiming
} M7GpuRepairFrameV1;

// Keep source history and stall prediction warm while ordinary VRR is
// meeting its goal. Older requests still use the phase-based planner.
typedef struct {
  M7GpuRepairFrameV1 base;
  uint32_t observe_only;
} M7AdaptiveRepairFrameV1;

// A separate tail keeps the v1 table size unchanged for all older roles.
// Return 0 unchanged, 1 reconstructed at the intended phase (write *rtp),
// negative to disable on error with the original picture still intact.
typedef int32_t (*M7RepairFn)(void *, const M7RepairFrameV1 *, uint32_t *rtp);
typedef struct {
  M7MediaV1 base;
  M7RepairFn repair;
} M7RepairMediaV1;
