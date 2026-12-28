#pragma once
#include "provider_extensions.h"
#include "support_provider.h"

// video-draw/2 adds to the finished picture: after scaling, colour and FSR,
// before the host's HUD and its only Present. Any number of plugins can run in
// one session and none has to know about another. There is no order to set:
//
//   picture -> effect -> view and place -> layers -> HUD -> Present
//
// A layer is an overlay on a surface of its own. The host puts them together
// like windows on a desktop. Layers never clash, so they claim nothing.
//
// The picture itself exists once. A binding claims the part it wants to control:
//   "picture.effect"  changes the whole picture. Calls effect.
//   "picture.view"    chooses the part that shows, for a zoom. Calls viewport.
//   "picture.place"   chooses where it goes, for a split screen. Calls viewport.
// Two plugins that claim the same part need a user's choice, unless both
// mark that claim "stackable". See support_provider.h.
//
// video-source/2 supplies one more image. A camera, a second computer and a
// test pattern are all the same thing to a draw plugin.
//
// Everything here runs on the presenter thread. Every pointer is borrowed for
// one call, except the device, which outlives close. Do not retain a texture,
// view or target, wait for the GPU, or call Present. Time spent here, on the
// CPU or the GPU, delays the picture.

// Graphics API of every object in this header. A plugin that does not know the
// value must return NULL from open. Check before using ANY graphics handle.
enum {
  M7_DRAW_D3D11 = 1,
  M7_DRAW_OPENGL = 2, // desktop OpenGL 3.3+
  M7_DRAW_VULKAN = 3,
  M7_DRAW_GLES = 4,   // OpenGL ES 3.0+
  M7_DRAW_GL21 = 5,   // desktop OpenGL 2.1 with EXT_framebuffer_object
};

// In all GL backends, device and context are the current SDL_GLContext.
// Check the backend for the expected shader version and vertex API.
// The target framebuffer is already bound. target is its GLuint name encoded
// as (void *)(uintptr_t)name. texture, view and source view encode a GLuint
// GL_TEXTURE_2D the same way. The bottom row is at v=0, including uploaded
// sources. Areas and viewports still use the top left as their origin.
// Draw on this context only. Keep open, close, viewport and redraw free of
// state changes. During draw, use private GL objects, texture units 0..2,
// a program and VAO. Restore other state if changed. Do not switch contexts.
// For Vulkan handles and synchronization see draw_vulkan.h.

// Capabilities in the provider table. Each costs a full-size copy per picture.
enum {
  M7_DRAW_PICTURE = 2048,  // lend layers the picture below them. An effect always gets it
  M7_DRAW_PREVIOUS = 4096, // also lend the effect the previous stream picture
};

typedef struct {
  M7OpenV1 base; // check base.size before reading past it
  void *device;  // D3D11: ID3D11Device. For other APIs see backend notes above.
  uint32_t backend;
} M7DrawOpenV1;

enum { M7_COLOUR_SRGB, M7_COLOUR_PQ_BT2020 }; // R'G'B' as sent to the display
enum { M7_IMAGE_PICTURE, M7_IMAGE_PREVIOUS, M7_IMAGE_SOURCE };

typedef struct {
  uint32_t kind, width, height, colour;
  const char *name;  // provider ID of a source, otherwise NULL
  uint64_t id;       // changes whenever the pixels do
  float content[4];  // normalized x, y, width, height without black bars
  void *texture, *view; // D3D11: ID3D11Texture2D and ID3D11ShaderResourceView
} M7ImageV1;

typedef struct {
  uint32_t size, epoch;     // epoch changes when timing or the window size resets
  uint64_t id;
  const M7FrameMeta *frame; // m7_generated() is true for a host-made picture
  uint64_t target_us, now_us; // planned display time or 0, and the current time
  uint32_t width, height;   // of the target and the window
  uint32_t colour;          // of the target. Always M7_COLOUR_SRGB for a layer
  uint32_t fresh;           // a layer's surface is empty, whatever it held before
  M7ViewportV1 picture;     // the part of the stream that shows, and where
  // D3D11 and OpenGL start with this target and a full-size viewport.
  // Vulkan supplies a command buffer with no active render pass.
  void *context, *target;   // D3D11: ID3D11DeviceContext and ID3D11RenderTargetView
  const void *images;       // use m7_image(), a later M7ImageV1 may be longer
  uint32_t image_count, image_size;
} M7DrawFrameV1;

static inline const M7ImageV1 *m7_image(const M7DrawFrameV1 *f, uint32_t i) {
  return i < f->image_count ? (const M7ImageV1 *)((const char *)f->images + (size_t)i * f->image_size) : NULL;
}
// The first image of a kind, or the source with this provider ID.
static inline const M7ImageV1 *m7_find_image(const M7DrawFrameV1 *f, uint32_t kind, const char *name) {
  for (uint32_t i = 0; i < f->image_count; ++i) {
    const M7ImageV1 *image = m7_image(f, i);
    if (image->kind == kind && (!name || (image->name && !strcmp(image->name, name)))) return image;
  }
  return NULL;
}

// The host keeps the area and flags between calls. Input reaches the plugin's
// desktop-input/1 half, which shares the end of the ID: core.video-draw.menu
// and core.desktop-input.menu. From the bottom up: more picture, layers that
// take no input, layers that do, and a mouse pointer. Within a level the one
// opened or clicked last is on top.
enum {
  M7_LAYER_POINTER = 1, // takes clicks and touches inside its area
  M7_LAYER_FOCUS = 2,   // takes keys, and the mouse while it has no position
  M7_LAYER_CURSOR = 4,  // is a mouse pointer
  M7_LAYER_BACK = 8,    // is more picture, such as the other half of a split screen
};
typedef struct {
  uint32_t size, flags;
  float area[4]; // the part of the window it covers. No width or height hides it
} M7LayerV1;

// Draw premultiplied sRGB on a surface that nobody else can see or touch. The
// host converts it for an HDR display. The surface keeps what you drew, so
// clear it before drawing something else, and return 0 while nothing changes.
// Return 1 after drawing, negative on error.
typedef int32_t (*M7LayerFn)(void *, const M7DrawFrameV1 *, M7LayerV1 *);

// Read M7_IMAGE_PICTURE, write the whole target. Return 1 after drawing, 0 to
// leave the picture alone, negative on error. To run a supported effect, call
// its function with a changed copy of the frame: give it your own target, or
// your own image as the picture. Clear the context's state after it.
typedef int32_t (*M7EffectFn)(void *, const M7DrawFrameV1 *);

// An error turns this plugin off for the session and the next in the stack takes
// over. The others never notice. Leave out what you do not use.
typedef struct {
  M7MediaV1 base;
  M7LayerFn layer;
  M7EffectFn effect;
  // Asked before every picture, ahead of effect and layer. Fill in the half you
  // claimed: source is part of the stream picture, destination of the window. The host draws the
  // picture there in its own shape and maps the pointer to match.
  void (*viewport)(void *, M7ViewportV1 *);
  // Return 1 to ask for another pass over the last picture when no new one is
  // due. The host decides if and when, at most once per 16 ms. It asks every
  // plugin, supported ones too.
  int32_t (*redraw)(void *, uint64_t now_us);
} M7DrawMediaV1;

enum { M7_SOURCE_RGBA8 = 1, M7_SOURCE_BGRA8 = 2 }; // premultiplied sRGB
typedef struct {
  uint32_t size, width, height, format;
  uint32_t stride;       // bytes per row of pixels
  const uint8_t *pixels; // top row first, valid until the next read or close
  void *view;            // alternatively a GPU view in the negotiated backend
  uint64_t id;           // must change with the pixels, or they are not uploaded
} M7SourceImageV1;

// Return 1 with the newest image, 0 if there is none yet, negative on error.
// Called once per drawn picture. Capture on your own thread. Never block here.
typedef int32_t (*M7SourceFn)(void *, uint64_t now_us, M7SourceImageV1 *);
typedef struct {
  M7MediaV1 base;
  M7SourceFn read;
} M7SourceMediaV1;
