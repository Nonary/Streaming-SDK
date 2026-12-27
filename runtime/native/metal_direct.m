// SDL owns the layer, drawable, command buffer and present. This file only
// turns a decoded CVPixelBuffer into two textures and draws them into SDL's
// open pass. SDL's command buffer retains the textures until the GPU is done;
// an owner attached to both textures holds the pixel buffer for as long.
#include "metal_direct.h"
#import <CoreVideo/CoreVideo.h>
#import <Foundation/Foundation.h>
#import <IOSurface/IOSurface.h>
#import <Metal/Metal.h>
#import <QuartzCore/QuartzCore.h>
#include <SDL.h>
#import <objc/runtime.h>
#include <stdatomic.h>
#include <unistd.h>

enum { MAX_LIVE = 4, PERMIT_WAIT_MS = 50 };

// Metal can release the last owner on its own thread after MlMetal is gone,
// so the permits and counters belong to the process.
static dispatch_semaphore_t permits(void) {
  static dispatch_semaphore_t semaphore;
  static dispatch_once_t once;
  dispatch_once(&once, ^{ semaphore = dispatch_semaphore_create(MAX_LIVE); });
  return semaphore;
}
static struct {
  _Atomic uint64_t imported, import_failed, cap_timeouts, drawn, no_pass,
      created, destroyed, live, peak;
} counters;

// One permit and one pixel-buffer retain. Holds no texture, so no cycle.
@interface MlMetalOwner : NSObject
@end
@implementation MlMetalOwner {
  CVPixelBufferRef _buffer;
}
// Takes over a permit the caller has acquired.
- (instancetype)initWithBuffer:(CVPixelBufferRef)buffer {
  if ((self = [super init])) {
    _buffer = CVPixelBufferRetain(buffer);
    atomic_fetch_add(&counters.created, 1);
    uint64_t live = atomic_fetch_add(&counters.live, 1) + 1;
    uint64_t peak = atomic_load(&counters.peak);
    while (live > peak &&
           !atomic_compare_exchange_weak(&counters.peak, &peak, live)) {}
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

typedef struct {
  float y_offset, y_scale, c_offset, c_scale;
} Range;
static const Range LIMITED = {16.0f / 255, 255.0f / 219, 128.0f / 255, 255.0f / 224};
static const Range FULL = {0, 1, 128.0f / 255, 1};

// An oversized triangle clipped to the viewport. BT.709, no transfer change.
static NSString *const SOURCE =
    @"#include <metal_stdlib>\n"
     "using namespace metal;\n"
     "struct Vertex { float4 position [[position]]; float2 at; };\n"
     "struct Range { float y_offset, y_scale, c_offset, c_scale; };\n"
     "vertex Vertex direct_vertex(uint id [[vertex_id]]) {\n"
     "  float2 at = float2((id << 1) & 2, id & 2);\n"
     "  return { float4(at.x * 2 - 1, 1 - at.y * 2, 0, 1), at };\n"
     "}\n"
     "fragment float4 direct_fragment(Vertex in [[stage_in]],\n"
     "    texture2d<float> luma [[texture(0)]], texture2d<float> chroma [[texture(1)]],\n"
     "    sampler s [[sampler(0)]], constant Range &range [[buffer(0)]]) {\n"
     "  float y = (luma.sample(s, in.at).r - range.y_offset) * range.y_scale;\n"
     "  float2 c = (chroma.sample(s, in.at).rg - range.c_offset) * range.c_scale;\n"
     "  float3 rgb = float3(y + 1.5748 * c.y,\n"
     "                      y - 0.187324 * c.x - 0.468124 * c.y,\n"
     "                      y + 1.8556 * c.x);\n"
     "  return float4(saturate(rgb), 1);\n"
     "}\n";

@interface MlMetalContext : NSObject {
@public
  id<MTLDevice> device;
  id<MTLRenderPipelineState> pipeline;
  id<MTLSamplerState> sampler;
  id<MTLTexture> luma, chroma; // the pending picture, or both nil
  Range range;
  uint32_t width, height, pixel_format;
  char error[256];
}
@end
@implementation MlMetalContext
@end

static _Thread_local char open_error[256];

static MlMetalContext *context(const void *metal) {
  return (__bridge MlMetalContext *)metal;
}
static int32_t fail(MlMetalContext *m, int32_t status, NSString *reason) {
  strlcpy(m->error, reason.UTF8String ?: "unknown", sizeof m->error);
  return status;
}

static int32_t setup(MlMetalContext *m, SDL_Renderer *renderer, int linear) {
  CAMetalLayer *layer = (__bridge CAMetalLayer *)SDL_RenderGetMetalLayer(renderer);
  if (!layer) return fail(m, ML_METAL_SETUP, @"SDL is not using its Metal renderer");
  if (layer.pixelFormat != MTLPixelFormatBGRA8Unorm)
    return fail(m, ML_METAL_SETUP,
                [NSString stringWithFormat:@"unexpected layer pixel format %lu",
                                           (unsigned long)layer.pixelFormat]);
  m->device = layer.device;
  if (!m->device) return fail(m, ML_METAL_SETUP, @"the Metal layer has no device");
  NSError *error = nil;
  id<MTLLibrary> library = [m->device newLibraryWithSource:SOURCE options:nil error:&error];
  if (!library) return fail(m, ML_METAL_SETUP, error.localizedDescription);
  MTLRenderPipelineDescriptor *pipeline = [MTLRenderPipelineDescriptor new];
  pipeline.label = @"Direct VideoToolbox picture";
  pipeline.vertexFunction = [library newFunctionWithName:@"direct_vertex"];
  pipeline.fragmentFunction = [library newFunctionWithName:@"direct_fragment"];
  pipeline.colorAttachments[0].pixelFormat = layer.pixelFormat;
  m->pipeline = [m->device newRenderPipelineStateWithDescriptor:pipeline error:&error];
  if (!m->pipeline) return fail(m, ML_METAL_SETUP, error.localizedDescription);
  // Clamp to edge is the descriptor's default.
  MTLSamplerDescriptor *sampler = [MTLSamplerDescriptor new];
  sampler.minFilter = sampler.magFilter =
      linear ? MTLSamplerMinMagFilterLinear : MTLSamplerMinMagFilterNearest;
  m->sampler = [m->device newSamplerStateWithDescriptor:sampler];
  return m->sampler ? ML_METAL_OK : fail(m, ML_METAL_SETUP, @"no sampler");
}

int32_t ml_metal_open(void *renderer, uint32_t width, uint32_t height,
                      int32_t linear, MlMetal **out) {
  *out = NULL;
  @autoreleasepool {
    MlMetalContext *m = [MlMetalContext new];
    int32_t status = !renderer || !width || !height || (width | height) & 1
        ? fail(m, ML_METAL_SETUP, @"the stream size must be even")
        : setup(m, renderer, linear);
    if (status == ML_METAL_OK) {
      m->width = width;
      m->height = height;
      *out = (MlMetal *)CFBridgingRetain(m);
    } else {
      strlcpy(open_error, m->error, sizeof open_error);
    }
    return status;
  }
}

static id<MTLTexture> plane(MlMetalContext *m, IOSurfaceRef surface, size_t index) {
  MTLTextureDescriptor *texture = [MTLTextureDescriptor
      texture2DDescriptorWithPixelFormat:index ? MTLPixelFormatRG8Unorm : MTLPixelFormatR8Unorm
                                   width:m->width >> index
                                  height:m->height >> index
                               mipmapped:NO];
  texture.usage = MTLTextureUsageShaderRead;
  texture.storageMode = MTLStorageModeManaged;
  if (@available(macOS 10.15, *)) {
    if (m->device.hasUnifiedMemory) texture.storageMode = MTLStorageModeShared;
  }
  return [m->device newTextureWithDescriptor:texture iosurface:surface plane:index];
}

static int32_t import_picture(MlMetalContext *m, CVPixelBufferRef buffer, int32_t full_range) {
  if (m->luma)
    return fail(m, ML_METAL_STATE, @"the previous picture is still pending");
  if (!buffer) return fail(m, ML_METAL_IMPORT, @"no pixel buffer");
  OSType format = CVPixelBufferGetPixelFormatType(buffer);
  m->pixel_format = format;
  int full = format == kCVPixelFormatType_420YpCbCr8BiPlanarFullRange;
  if (!full && format != kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange)
    return fail(m, ML_METAL_FORMAT, @"unsupported pixel format");
  if (full_range >= 0 && full != (full_range != 0))
    return fail(m, ML_METAL_FORMAT, @"pixel format and stream disagree on the colour range");
  if (CVPixelBufferGetPlaneCount(buffer) != 2 ||
      CVPixelBufferGetWidth(buffer) != m->width || CVPixelBufferGetHeight(buffer) != m->height ||
      CVPixelBufferGetWidthOfPlane(buffer, 0) != m->width ||
      CVPixelBufferGetHeightOfPlane(buffer, 0) != m->height ||
      CVPixelBufferGetWidthOfPlane(buffer, 1) != m->width / 2 ||
      CVPixelBufferGetHeightOfPlane(buffer, 1) != m->height / 2)
    return fail(m, ML_METAL_FORMAT, @"surface size differs from the stream");
  IOSurfaceRef surface = CVPixelBufferGetIOSurface(buffer);
  if (!surface) return fail(m, ML_METAL_IMPORT, @"the picture has no IOSurface");

  if (dispatch_semaphore_wait(permits(),
          dispatch_time(DISPATCH_TIME_NOW, PERMIT_WAIT_MS * NSEC_PER_MSEC))) {
    atomic_fetch_add(&counters.cap_timeouts, 1);
    return fail(m, ML_METAL_BUSY, @"four pictures are still in use");
  }
  // Fresh textures every time. A cached one would outlive its command buffer
  // and keep the owner with it.
  id<MTLTexture> luma = plane(m, surface, 0), chroma = luma ? plane(m, surface, 1) : nil;
  MlMetalOwner *owner = chroma ? [[MlMetalOwner alloc] initWithBuffer:buffer] : nil;
  if (!owner) {
    dispatch_semaphore_signal(permits());
    return fail(m, ML_METAL_IMPORT, @"Metal could not map a plane");
  }
  static const char key;
  objc_setAssociatedObject(luma, &key, owner, OBJC_ASSOCIATION_RETAIN);
  objc_setAssociatedObject(chroma, &key, owner, OBJC_ASSOCIATION_RETAIN);
  m->luma = luma;
  m->chroma = chroma;
  m->range = full ? FULL : LIMITED;
  return ML_METAL_OK;
}

int32_t ml_metal_import(void *ctx, void *pixel_buffer, int32_t full_range) {
  @autoreleasepool {
    int32_t status = import_picture(context(ctx), pixel_buffer, full_range);
    atomic_fetch_add(status ? &counters.import_failed : &counters.imported, 1);
    return status;
  }
}

int32_t ml_metal_draw(MlMetal *metal, void *sdl_renderer, const MlMetalRect *dst) {
  @autoreleasepool {
    MlMetalContext *m = context(metal);
    id<MTLTexture> luma = m->luma, chroma = m->chroma;
    m->luma = m->chroma = nil;
    if (!luma) return fail(m, ML_METAL_STATE, @"no picture is pending");
    SDL_Renderer *renderer = sdl_renderer;
    int width, height;
    // SDL reports the window even while a target texture is bound.
    SDL_Texture *target = SDL_GetRenderTarget(renderer);
    if (target ? SDL_QueryTexture(target, NULL, NULL, &width, &height)
               : SDL_GetRendererOutputSize(renderer, &width, &height))
      return fail(m, ML_METAL_STATE, @(SDL_GetError()));
    // Metal rejects an empty viewport, and there is nothing to show.
    if (width <= 0 || height <= 0 || (dst && (!dst->w || !dst->h))) {
      atomic_fetch_add(&counters.no_pass, 1);
      return ML_METAL_NO_PASS;
    }
    // Also flushes what SDL has queued, so the clear comes first.
    id<MTLRenderCommandEncoder> encoder =
        (__bridge id<MTLRenderCommandEncoder>)SDL_RenderGetMetalCommandEncoder(renderer);
    if (!encoder) {
      atomic_fetch_add(&counters.no_pass, 1);
      return ML_METAL_NO_PASS;
    }
    MTLViewport whole = {0, 0, width, height, 0, 1};
    [encoder setRenderPipelineState:m->pipeline];
    [encoder setFragmentTexture:luma atIndex:0];
    [encoder setFragmentTexture:chroma atIndex:1];
    [encoder setFragmentSamplerState:m->sampler atIndex:0];
    [encoder setFragmentBytes:&m->range length:sizeof m->range atIndex:0];
    [encoder setViewport:dst ? (MTLViewport){dst->x, dst->y, dst->w, dst->h, 0, 1} : whole];
    [encoder drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:3];
    // SDL binds its own pipeline and textures for each batch it runs.
    [encoder setViewport:whole];
    atomic_fetch_add(&counters.drawn, 1);
    return ML_METAL_OK;
  }
}

void ml_metal_reset(MlMetal *metal) {
  @autoreleasepool {
    MlMetalContext *m = context(metal);
    m->luma = m->chroma = nil;
  }
}

void ml_metal_close(MlMetal *metal) {
  @autoreleasepool {
    if (metal) CFRelease(metal);
  }
}

const char *ml_metal_error(const MlMetal *metal) {
  return metal ? context(metal)->error : open_error;
}
uint32_t ml_metal_pixel_format(const MlMetal *metal) { return context(metal)->pixel_format; }

void ml_metal_counts(MlMetalCounts *out) {
  *out = (MlMetalCounts){
      .imported = counters.imported,
      .import_failed = counters.import_failed,
      .cap_timeouts = counters.cap_timeouts,
      .drawn = counters.drawn,
      .no_pass = counters.no_pass,
      .owners_created = counters.created,
      .owners_destroyed = counters.destroyed,
      .peak_live = counters.peak,
  };
}

uint64_t ml_metal_drain(uint32_t timeout_ms) {
  uint64_t deadline = clock_gettime_nsec_np(CLOCK_UPTIME_RAW) + timeout_ms * 1000000ull;
  while (counters.live && clock_gettime_nsec_np(CLOCK_UPTIME_RAW) < deadline) usleep(500);
  return counters.live;
}
