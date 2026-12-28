#pragma once
// Optional adapter for application-owned renderers. Compile plugin_draw.c
// from modules/client with the app. Link the plugin manager and either
// D3D11 + D3DCompiler on Windows, or SDL 3 + OpenGL with draw_gl.c elsewhere.
// Match the GL profile across the adapter, stage and plugins. Defaults are
// GL 2.1 on macOS, ES 3.0 on Android and GL 3.3 on Linux. Define M7_GLES
// or M7_GL21 to select ES or GL 2.1 on Linux.
#include "plugin_manager.h"
#include "draw_provider.h"

#ifdef __cplusplus
extern "C" {
#endif

typedef struct M7PluginDraw M7PluginDraw;

// Use one render thread for all calls, including reset and close. Pass the
// negotiated stream format in info and an ID3D11Device* on Windows or an
// SDL_Renderer* elsewhere. Keep its GL context current for all adapter calls.
// The renderer must outlive the adapter. The manager may be destroyed after open.
// Returns NULL on failure. An empty selection succeeds without a GPU.
M7PluginDraw *m7_draw_open(M7PluginManager *manager, const M7OpenV1 *info, void *renderer);
// Also lend application state to linked video-draw and video-source callbacks.
// The M7OwnerOpenV1 prefix carries the same device and backend as M7DrawOpenV1.
// Keep owner available through m7_draw_close, including during failure cleanup.
M7PluginDraw *m7_draw_open_for(M7PluginManager *manager, const M7OpenV1 *info,
                               void *renderer, void *owner);
void m7_draw_close(M7PluginDraw *draw);

// Run after rendering the picture and before the HUD and final presentation.
// Neither function swaps buffers. Returns 0 on success (including no plugins),
// negative on an invalid call or stage failure. An individual plugin failure
// disables that provider for this session and leaves the others running.
#ifdef _WIN32
// Supply an ID3D11Texture2D* and set frame->context, target, frame, id,
// picture, colour, epoch, times, width and height. Rebind D3D11 pipeline
// state after drawing. The frame and back buffer are borrowed for this call.
int m7_draw_d3d11(M7PluginDraw *draw, void *back_texture, const M7DrawFrameV1 *frame);
#else
// Use the same monotonic clock as the presenter. target_us may be zero.
int m7_draw_sdl(M7PluginDraw *draw, const M7FrameMeta *meta, uint64_t id,
                uint64_t now_us, uint64_t target_us);
#endif

// Active video-draw providers, excluding image sources.
uint32_t m7_draw_count(const M7PluginDraw *draw);
// Reset timing and picture history after a discontinuity.
void m7_draw_reset(M7PluginDraw *draw);
// When idle, 1 requests a fresh pass on the last picture. Limit to one per
// 16 ms. Use zeroed frame metadata for such a redraw.
int m7_draw_redraw(M7PluginDraw *draw, uint64_t now_us);
// Mapping for pointer input after the most recent successful draw.
M7ViewportV1 m7_draw_viewport(const M7PluginDraw *draw);

#ifdef __cplusplus
}
#endif
