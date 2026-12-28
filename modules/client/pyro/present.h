#pragma once
#include "../frame_timing.h"
#include "renderer.h"
#include <SDL3/SDL.h>

struct M7Display;
// Same units and RGB order as common-c SS_HDR_METADATA.
struct M7Hdr {
  uint16_t rgb[3][2], white[2];
  uint16_t peak, black, cll, fall, fullFrame;
};
extern "C" {
M7Display *m7_display_open(SDL_Window *, int profile, int width, int height,
                           int hdr, int vsync, int smoothing,
                           uint32_t desaturate, const uint32_t *luma,
                           int timedImages = 0, int fps = 0);
// INPUT_DIRECT keeps original GPU planes. INPUT_FILTER shares the decoder
// device but stages the SDK's planar video-filter/1 format for CPU access.
// INPUT_DECODER consumes that same format from a video-decode/1 provider.
enum { M7_INPUT_DIRECT, M7_INPUT_FILTER, M7_INPUT_DECODER };
M7Display *m7_display_open_input(SDL_Window *, int profile, int width,
                                 int height, int hdr, int vsync, int smoothing,
                                 uint32_t desaturate, const uint32_t *luma,
                                 int timedImages, int fps, int input);
int m7_display_readback(M7Display *, const uint8_t *, size_t,
                        const M7PyroPacket *, size_t, uint32_t,
                        uint8_t *planes, size_t capacity);
// Copy a complete tightly packed planar picture. No data outlives this call.
int m7_display_upload(M7Display *, const uint8_t *planes, size_t length);
int m7_display_can_overlap_decode(const M7Display *);
int m7_display_decode(M7Display *, const uint8_t *, size_t,
                      const M7PyroPacket *, size_t, uint32_t);
void m7_display_hud_scale(M7Display *, unsigned percent);
int m7_display_draw(M7Display *, int pq, float fraction, const uint32_t *pixels,
                    int width, int height, int stride, uint64_t revision,
                    const uint8_t *graph, int count);
// The live viewer supplies timing for this decoded picture. The
// caller keeps ownership and the display copies only the timing fields.
int m7_display_draw_frame(M7Display *, int pq, float fraction,
                          const uint32_t *pixels, int width, int height,
                          int stride, uint64_t revision, const uint8_t *graph,
                          int count, const M7FrameMeta *frame);
// DrawInputs is borrowed across precisely one synchronous draw or prediction.
// Pass nullptr immediately afterwards, before unloading failed providers.
void *m7_display_draw_device(M7Display *);
void m7_display_set_draw(M7Display *, void *inputs, uint64_t id, uint64_t now);
void m7_display_finish_draw(M7Display *);
int m7_display_redraw(M7Display *);
// Discard only the temporal prior on a stream reset or suspended surface.
void m7_display_reset_motion(M7Display *);
// 1 requires one present, 0 skipped, negative on error.
int m7_display_predict(M7Display *, float fraction);
// Same nonblocking acquire, projecting a full source interval ahead.
int m7_display_replace(M7Display *);
int m7_display_replace_step(M7Display *, unsigned step);
// Phase 1 is the latest original. Step orders consecutive predictions,
// while phase specifies the desired instant in units of the source pair.
int m7_display_project(M7Display *, unsigned step, float phase);
int m7_display_prepare_projection(M7Display *, float phase = 2.f);
int m7_display_prepare_stall(M7Display *, unsigned step, float phase);
// Search the last decoded pair without shading or acquiring a presentation image.
int m7_display_prepare_motion(M7Display *);
uint64_t m7_display_motion_time(const M7Display *, uint64_t *finish);
uint64_t m7_display_decode_ready(const M7Display *, uint64_t by);
uint64_t m7_display_interpolation_time(const M7Display *);
// Number of swapchain images available for timed FIFO, or zero.
int m7_display_timed_fifo(const M7Display *);
int m7_display_start_worker(M7Display *, uint64_t (*clock)(), int playout);
int m7_display_enqueue(M7Display *, uint64_t target, uint64_t (*gate)(void *), void *tracker);
int m7_display_finish(M7Display *, uint64_t *stamp, uint64_t *target);
int m7_display_timed(const M7Display *);
void m7_display_tag_original(M7Display *, uint64_t id, uint64_t decodeCall);
uint64_t m7_display_retired_ready(const M7Display *, uint64_t *id, uint64_t *real, uint64_t *projection);
void m7_display_end_trace(M7Display *);
void m7_display_trace(M7Display *, uint64_t (*clock)(), uint64_t serial);
int m7_display_present(M7Display *, uint64_t leadUs = 0);
void m7_display_hdr(M7Display *, const M7Hdr *);
void m7_display_extent(const M7Display *, uint32_t *width, uint32_t *height);
uint64_t m7_display_gpu_time(M7Display *, uint64_t *draw);
// Elapsed GPU time from decode start through original draw completion.
uint64_t m7_display_original_time(const M7Display *);
// Same retired slot. Zero when it had no projection or no timestamps.
uint64_t m7_display_projection_time(const M7Display *);
// Retired real draw only. Zero return means there is no measured picture.
uint32_t m7_display_changed_pixels(M7Display *, uint32_t *changed);
void m7_display_close(M7Display *);
}
