// SDL owns the textures, shaders, pass and present. This file only keeps each
// CVPixelBuffer out of the decoder's pool until the GPU is done with it, which
// SDL's texture alone does not. A small buffer, the lease, owns the picture and
// is bound into every command buffer that samples it. Command buffers retain
// what is bound until they complete.
#include "sdl_surface.h"
#import <CoreVideo/CoreVideo.h>
#import <Foundation/Foundation.h>
#import <Metal/Metal.h>
#import <QuartzCore/QuartzCore.h>
#import <objc/runtime.h>
#include <stdatomic.h>
#include <unistd.h>

enum { MAX_LIVE = 4, PERMIT_WAIT_MS = 50, LEASE_INDEX = 30 }; // SDL uses low indices

// Metal can release the last owner on its own thread after MlSurface is gone,
// so the permits and counters belong to the process.
static dispatch_semaphore_t permits(void) {
  static dispatch_semaphore_t semaphore;
  static dispatch_once_t once;
  dispatch_once(&once, ^{ semaphore = dispatch_semaphore_create(MAX_LIVE); });
  return semaphore;
}
static struct {
  _Atomic uint64_t imported, import_failed, cap_timeouts, drawn, redrawn, no_pass,
      textures_created, textures_destroyed, created, destroyed, live, peak;
} counters;

// One permit and one pixel-buffer retain.
@interface MlOwner : NSObject
@end
@implementation MlOwner {
  CVPixelBufferRef _buffer;
}
// Takes over a permit the caller has acquired.
- (instancetype)initWithBuffer:(CVPixelBufferRef)buffer {
  if ((self = [super init])) {
    _buffer = CVPixelBufferRetain(buffer);
    atomic_fetch_add(&counters.created, 1);
    uint64_t live = atomic_fetch_add(&counters.live, 1) + 1;
    uint64_t peak = atomic_load(&counters.peak);
    while (live > peak && !atomic_compare_exchange_weak(&counters.peak, &peak, live)) {}
  }
  return self;
}
- (void)dealloc {
  CVPixelBufferRelease(_buffer);
  atomic_fetch_add(&counters.destroyed, 1);
  // Live before the permit, or the next owner could count as a fifth.
  atomic_fetch_sub(&counters.live, 1);
  dispatch_semaphore_signal(permits());
}
@end

// A texture is only ever drawn together with its lease.
@interface MlPicture : NSObject {
@public
  SDL_Texture *texture;
  id<MTLBuffer> lease;
}
@end
@implementation MlPicture
- (void)dealloc {
  if (texture) {
    SDL_DestroyTexture(texture);
    atomic_fetch_add(&counters.textures_destroyed, 1);
  }
}
@end

@interface MlSurfaceContext : NSObject {
@public
  SDL_Renderer *renderer;
  id<MTLDevice> device;
  MlPicture *pending, *current;
  uint32_t width, height;
  SDL_ScaleMode scale;
  char error[256];
}
@end
@implementation MlSurfaceContext
@end

static _Thread_local char open_error[256];

static MlSurfaceContext *context(const void *surface) {
  return (__bridge MlSurfaceContext *)surface;
}
static int32_t fail(MlSurfaceContext *s, int32_t status, const char *reason) {
  strlcpy(s->error, reason, sizeof s->error);
  return status;
}

int32_t ml_surface_open(SDL_Renderer *renderer, uint32_t width, uint32_t height, int32_t linear,
                        MlSurface **out) {
  @autoreleasepool {
    const char *name = SDL_GetRendererName(renderer);
    CAMetalLayer *layer = name && !strcmp(name, "metal")
        ? (__bridge CAMetalLayer *)SDL_GetRenderMetalLayer(renderer) : nil;
    if (!layer.device) {
      strlcpy(open_error, "SDL is not using its Metal renderer", sizeof open_error);
      return ML_SURFACE_SETUP;
    }
    if (!width || !height || (width | height) & 1) {
      strlcpy(open_error, "4:2:0 surfaces need an even size", sizeof open_error);
      return ML_SURFACE_SETUP;
    }
    MlSurfaceContext *s = [MlSurfaceContext new];
    s->renderer = renderer;
    s->device = layer.device;
    s->width = width;
    s->height = height;
    s->scale = linear ? SDL_SCALEMODE_LINEAR : SDL_SCALEMODE_NEAREST;
    *out = (MlSurface *)CFBridgingRetain(s);
    return ML_SURFACE_OK;
  }
}

static SDL_Texture *create_texture(MlSurfaceContext *s, CVPixelBufferRef buffer, int matrix, int full) {
  const SDL_ColorRange range = full ? SDL_COLOR_RANGE_FULL : SDL_COLOR_RANGE_LIMITED;
  const SDL_Colorspace colour = matrix == 1
      ? SDL_DEFINE_COLORSPACE(SDL_COLOR_TYPE_YCBCR, range, SDL_COLOR_PRIMARIES_BT709,
                              SDL_TRANSFER_CHARACTERISTICS_BT709, SDL_MATRIX_COEFFICIENTS_BT709,
                              SDL_CHROMA_LOCATION_LEFT)
      : SDL_DEFINE_COLORSPACE(SDL_COLOR_TYPE_YCBCR, range, SDL_COLOR_PRIMARIES_BT601,
                              SDL_TRANSFER_CHARACTERISTICS_BT601, SDL_MATRIX_COEFFICIENTS_BT601,
                              SDL_CHROMA_LOCATION_LEFT);
  const SDL_PropertiesID props = SDL_CreateProperties();
  if (!props) return NULL;
  SDL_Texture *texture = NULL;
  if (SDL_SetNumberProperty(props, SDL_PROP_TEXTURE_CREATE_FORMAT_NUMBER, SDL_PIXELFORMAT_NV12) &&
      SDL_SetNumberProperty(props, SDL_PROP_TEXTURE_CREATE_ACCESS_NUMBER, SDL_TEXTUREACCESS_STATIC) &&
      SDL_SetNumberProperty(props, SDL_PROP_TEXTURE_CREATE_WIDTH_NUMBER, s->width) &&
      SDL_SetNumberProperty(props, SDL_PROP_TEXTURE_CREATE_HEIGHT_NUMBER, s->height) &&
      SDL_SetNumberProperty(props, SDL_PROP_TEXTURE_CREATE_COLORSPACE_NUMBER, colour) &&
      SDL_SetPointerProperty(props, SDL_PROP_TEXTURE_CREATE_METAL_PIXELBUFFER_POINTER, buffer))
    texture = SDL_CreateTextureWithProperties(s->renderer, props);
  SDL_DestroyProperties(props);
  return texture;
}

static int32_t import_picture(MlSurfaceContext *s, CVPixelBufferRef buffer,
                              const MlSurfaceColour *colour) {
  if (!buffer) return fail(s, ML_SURFACE_IMPORT, "no pixel buffer");
  const OSType format = CVPixelBufferGetPixelFormatType(buffer);
  const int full = format == kCVPixelFormatType_420YpCbCr8BiPlanarFullRange;
  if (!full && format != kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange)
    return fail(s, ML_SURFACE_FORMAT, "unsupported pixel format");
  if (colour->full_range >= 0 && full != (colour->full_range != 0))
    return fail(s, ML_SURFACE_FORMAT, "pixel format and stream disagree on the colour range");
  if (CVPixelBufferGetPlaneCount(buffer) != 2 ||
      CVPixelBufferGetWidth(buffer) != s->width || CVPixelBufferGetHeight(buffer) != s->height ||
      CVPixelBufferGetWidthOfPlane(buffer, 1) != s->width / 2 ||
      CVPixelBufferGetHeightOfPlane(buffer, 1) != s->height / 2)
    return fail(s, ML_SURFACE_FORMAT, "surface size differs from the stream");
  int matrix = colour->matrix;
  switch (matrix) {
    case 1: case 5: case 6: break;
    case 2: matrix = 1; break; // the decoder has logged it
    default: return fail(s, ML_SURFACE_METADATA, "unsupported colour matrix");
  }
  if (!CVPixelBufferGetIOSurface(buffer))
    return fail(s, ML_SURFACE_IMPORT, "the picture has no IOSurface");

  if (dispatch_semaphore_wait(permits(),
          dispatch_time(DISPATCH_TIME_NOW, PERMIT_WAIT_MS * NSEC_PER_MSEC))) {
    atomic_fetch_add(&counters.cap_timeouts, 1);
    return fail(s, ML_SURFACE_BUSY, "four pictures are still in use");
  }
  MlOwner *owner = [[MlOwner alloc] initWithBuffer:buffer];
  MlPicture *picture = [MlPicture new];
  picture->lease = [s->device newBufferWithLength:16 options:MTLResourceStorageModeShared];
  if (!picture->lease) return fail(s, ML_SURFACE_IMPORT, "Metal could not allocate a lease");
  static const char key;
  objc_setAssociatedObject(picture->lease, &key, owner, OBJC_ASSOCIATION_RETAIN);
  picture->texture = create_texture(s, buffer, matrix, full);
  if (!picture->texture) return fail(s, ML_SURFACE_IMPORT, SDL_GetError());
  atomic_fetch_add(&counters.textures_created, 1);
  if (!SDL_SetTextureScaleMode(picture->texture, s->scale) ||
      !SDL_SetTextureBlendMode(picture->texture, SDL_BLENDMODE_NONE))
    return fail(s, ML_SURFACE_IMPORT, SDL_GetError());
  s->pending = picture;
  return ML_SURFACE_OK;
}

int32_t ml_surface_import(void *ctx, void *pixel_buffer, const MlSurfaceColour *colour) {
  @autoreleasepool {
    const int32_t status = import_picture(context(ctx), pixel_buffer, colour);
    atomic_fetch_add(status ? &counters.import_failed : &counters.imported, 1);
    return status;
  }
}

static int32_t draw_picture(MlSurfaceContext *s, SDL_Renderer *renderer, MlPicture *picture,
                            const SDL_FRect *dst, _Atomic uint64_t *count) {
  // Get the drawable first. SDL silently discards draws while it has none, and
  // could still find one afterwards. It keeps this one until the present.
  if (!SDL_GetRenderMetalCommandEncoder(renderer)) {
    atomic_fetch_add(&counters.no_pass, 1);
    return ML_SURFACE_NO_PASS;
  }
  if (!SDL_RenderClear(renderer) || !SDL_RenderTexture(renderer, picture->texture, NULL, dst))
    return fail(s, ML_SURFACE_IMPORT, SDL_GetError());
  // This flushes the draw into the command buffer the encoder belongs to. Any
  // SDL call in between could commit that buffer without the lease.
  id<MTLRenderCommandEncoder> encoder =
      (__bridge id<MTLRenderCommandEncoder>)SDL_GetRenderMetalCommandEncoder(renderer);
  if (!encoder) {
    atomic_fetch_add(&counters.no_pass, 1);
    return ML_SURFACE_NO_PASS;
  }
  [encoder setFragmentBuffer:picture->lease offset:0 atIndex:LEASE_INDEX];
  atomic_fetch_add(count, 1);
  return ML_SURFACE_OK;
}

int32_t ml_surface_draw(MlSurface *surface, SDL_Renderer *renderer, const SDL_FRect *dst) {
  @autoreleasepool {
    MlSurfaceContext *s = context(surface);
    if (!s->pending) return fail(s, ML_SURFACE_STATE, "no picture is pending");
    const int32_t status = draw_picture(s, renderer, s->pending, dst, &counters.drawn);
    if (status < 0) return status;
    s->current = s->pending; // destroys the previous picture
    s->pending = nil;
    return status;
  }
}

int32_t ml_surface_redraw(MlSurface *surface, SDL_Renderer *renderer, const SDL_FRect *dst) {
  @autoreleasepool {
    MlSurfaceContext *s = context(surface);
    if (!s->current) return fail(s, ML_SURFACE_STATE, "no picture to draw again");
    return draw_picture(s, renderer, s->current, dst, &counters.redrawn);
  }
}

// SDL drops an unpresented command buffer without committing it, and Metal then
// never lets go of what is bound to it. Queueing the clip rectangle again makes
// SDL commit the buffer without starting another pass.
static void commit_unpresented(SDL_Renderer *renderer) {
  SDL_Rect clip;
  const bool clipped = SDL_RenderClipEnabled(renderer);
  SDL_GetRenderClipRect(renderer, &clip);
  // Only a changed rectangle is queued, so change it and put it back.
  SDL_SetRenderClipRect(renderer, clipped ? NULL : &(SDL_Rect){0, 0, 1, 1});
  SDL_SetRenderClipRect(renderer, clipped ? &clip : NULL);
  SDL_FlushRenderer(renderer);
}

void ml_surface_reset(MlSurface *surface) {
  @autoreleasepool {
    MlSurfaceContext *s = context(surface);
    commit_unpresented(s->renderer);
    s->pending = s->current = nil;
  }
}

void ml_surface_close(MlSurface *surface) {
  @autoreleasepool {
    if (!surface) return;
    ml_surface_reset(surface);
    CFRelease(surface);
  }
}

const char *ml_surface_error(const MlSurface *surface) {
  return surface ? context(surface)->error : open_error;
}

void ml_surface_counts(MlSurfaceCounts *out) {
  *out = (MlSurfaceCounts){
      .imported = counters.imported,
      .import_failed = counters.import_failed,
      .cap_timeouts = counters.cap_timeouts,
      .drawn = counters.drawn,
      .redrawn = counters.redrawn,
      .no_pass = counters.no_pass,
      .textures_created = counters.textures_created,
      .textures_destroyed = counters.textures_destroyed,
      .owners_created = counters.created,
      .owners_destroyed = counters.destroyed,
      .peak_live = counters.peak,
  };
}

uint64_t ml_surface_drain(uint32_t timeout_ms) {
  const uint64_t deadline = clock_gettime_nsec_np(CLOCK_UPTIME_RAW) + timeout_ms * 1000000ull;
  while (counters.live && clock_gettime_nsec_np(CLOCK_UPTIME_RAW) < deadline) usleep(500);
  return counters.live;
}
