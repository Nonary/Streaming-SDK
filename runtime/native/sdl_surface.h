// VideoToolbox pictures drawn by SDL's own Metal renderer, without CPU pixels.
// All calls but the last two belong on the render thread.
// Statuses: 0 ok, 1 transient, <0 failure.
// All players in the process share the four pictures and the counters.
#pragma once
#include <SDL3/SDL.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

enum {
  ML_SURFACE_OK = 0,
  ML_SURFACE_NO_PASS = 1,    // SDL has no drawable, e.g. a minimised window
  ML_SURFACE_SETUP = -1,     // no Metal renderer
  ML_SURFACE_FORMAT = -2,    // not matching 8-bit 4:2:0 of the stream's size
  ML_SURFACE_IMPORT = -3,    // SDL or Metal refused the picture
  ML_SURFACE_BUSY = -4,      // four pictures still held after 50 ms
  ML_SURFACE_STATE = -5,     // redraw without a current picture
  ML_SURFACE_METADATA = -16  // from the decoder: colour, crop or interlacing
};

// Mirrored in modules/client/decoder.c, which links without this header.
typedef struct {
  int32_t matrix;      // H.273: 1 BT.709, 5/6 BT.601, 9 BT.2020 NCL, 2 unspecified
  int32_t full_range;  // 0 limited, 1 full, -1 unspecified
} MlSurfaceColour;
typedef int32_t (*MlSurfaceImport)(void *ctx, void *pixel_buffer, const MlSurfaceColour *);

typedef struct MlSurface MlSurface;
typedef struct {
  uint64_t imported, import_failed, cap_timeouts, drawn, redrawn, no_pass,
      textures_created, textures_destroyed, owners_created, owners_destroyed, peak_live;
} MlSurfaceCounts;

// width and height are the stream's luma size, linear the scaling filter.
// *out is set on ML_SURFACE_OK only.
int32_t ml_surface_open(SDL_Renderer *, uint32_t width, uint32_t height, int32_t linear, MlSurface **out);
// Borrows the CVPixelBuffer. An MlSurfaceImport.
int32_t ml_surface_import(void *ctx /* MlSurface */, void *pixel_buffer, const MlSurfaceColour *);
// Clears the target and draws the newest import. After ML_SURFACE_NO_PASS there
// is nothing to present. The import becomes current unless the draw fails.
int32_t ml_surface_draw(MlSurface *, SDL_Renderer *, const SDL_FRect *dst);
// The current picture again.
int32_t ml_surface_redraw(MlSurface *, SDL_Renderer *, const SDL_FRect *dst);
// Drops the pending and the current picture.
void ml_surface_reset(MlSurface *);
// NULL is allowed. Call before SDL_DestroyRenderer.
void ml_surface_close(MlSurface *);
const char *ml_surface_error(const MlSurface *);

// Process-wide, from any thread.
void ml_surface_counts(MlSurfaceCounts *);
// Waits for pictures in flight. Returns the owners still live.
uint64_t ml_surface_drain(uint32_t timeout_ms);

#ifdef __cplusplus
}
#endif
