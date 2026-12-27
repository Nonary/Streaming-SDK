// VideoToolbox pictures drawn inside SDL's own Metal pass, without CPU pixels.
// All calls belong on the SDL renderer's thread unless stated otherwise.
// MlMetal never stores the SDL renderer. Statuses: 0 ok, 1 transient, <0 failure.
#pragma once
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

enum {
  ML_METAL_OK = 0,
  ML_METAL_NO_PASS = 1,   // SDL has no drawable, e.g. a minimised window
  ML_METAL_SETUP = -1,    // no Metal renderer, unexpected layer or pipeline
  ML_METAL_FORMAT = -2,   // not matching 8-bit 4:2:0 of the stream's size
  ML_METAL_IMPORT = -3,   // no IOSurface, or Metal refused a plane
  ML_METAL_BUSY = -4,     // four pictures still held after 50 ms
  ML_METAL_STATE = -5,    // import over a pending picture, or draw without one
  ML_METAL_METADATA = -16 // from the decoder: colour, crop or interlacing
};

typedef struct MlMetal MlMetal;
// Output pixels, top-left origin.
typedef struct {
  int32_t x, y;
  uint32_t w, h;
} MlMetalRect;
typedef struct {
  uint64_t imported, import_failed, cap_timeouts, drawn, no_pass,
      owners_created, owners_destroyed, peak_live;
} MlMetalCounts;

// width and height are the stream's luma size, linear the scaling filter.
// *out is set on ML_METAL_OK only; close it with ml_metal_close.
int32_t ml_metal_open(void *sdl_renderer, uint32_t width, uint32_t height,
                      int32_t linear, MlMetal **out);
// Borrows the CVPixelBuffer. On 0 its planes are pending until drawn or reset.
// full_range: 0 limited, 1 full, negative unspecified (use the pixel format).
// An occupied pending slot is ML_METAL_STATE and keeps the earlier picture.
int32_t ml_metal_import(void *ctx /* MlMetal */, void *pixel_buffer,
                        int32_t full_range);
// Consumes the pending picture whatever the outcome. dst NULL is the whole
// output. Clear through SDL first; SDL may draw on top and presents.
int32_t ml_metal_draw(MlMetal *metal, void *sdl_renderer, const MlMetalRect *dst);
void ml_metal_reset(MlMetal *metal); // drop the pending picture
void ml_metal_close(MlMetal *metal); // NULL is allowed
// Valid until the next call on this thread. NULL reads the last open failure.
const char *ml_metal_error(const MlMetal *metal);
uint32_t ml_metal_pixel_format(const MlMetal *metal); // FourCC of the last import

// Process-wide, any thread. Owners count held CVPixelBuffers. They say nothing
// about GPU completion. peak_live is a session maximum.
void ml_metal_counts(MlMetalCounts *out);
uint64_t ml_metal_drain(uint32_t timeout_ms); // returns owners still live

// modules/client/decoder.c, Apple only. As ml_decoder_receive, except that a
// frame passing the metadata checks is offered to import first. If import
// returns 0, *direct is 1 and out is untouched. Otherwise the same frame is
// downloaded, *direct is 0 and *reason is import's status or
// ML_METAL_METADATA. *reason stays 0 when nothing was offered.
typedef int32_t (*MlSurfaceImport)(void *ctx, void *pixel_buffer, int32_t full_range);
int ml_decoder_receive_direct(void *decoder, uint8_t *out, int out_len,
                              void *meta /* M7FrameMeta */, MlSurfaceImport import,
                              void *ctx, int *direct, int *reason);

#ifdef __cplusplus
}
#endif
