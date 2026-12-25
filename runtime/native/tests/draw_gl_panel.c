// A pointer-sensitive panel showing the SDK's pattern source. This fixture
// uses the public provider API without access to the runtime or its renderer.
#define GL_GLEXT_PROTOTYPES
#include <GL/gl.h>
#include "draw_provider.h"

static void *start(const M7OpenV1 *info) {
  const M7DrawOpenV1 *open = (const M7DrawOpenV1 *)info;
  return info->size >= sizeof(*open) && open->backend == M7_DRAW_OPENGL ? open->device : NULL;
}
static void finish(void *p) { (void)p; }
static int32_t layer(void *p, const M7DrawFrameV1 *frame, M7LayerV1 *out) {
  const M7ImageV1 *image = m7_find_image(frame, M7_IMAGE_SOURCE, "core.video-source.pattern");
  if (!image || p != frame->context || !frame->target || !image->view) return -1;
  *out = (M7LayerV1){sizeof(*out), M7_LAYER_POINTER | M7_LAYER_FOCUS, {.5f, 0, .5f, 1}};
  GLuint src = 0;
  glGenFramebuffers(1, &src);
  glBindFramebuffer(GL_READ_FRAMEBUFFER, src);
  glFramebufferTexture2D(GL_READ_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_TEXTURE_2D, (GLuint)(uintptr_t)image->view, 0);
  glBlitFramebuffer(0, 0, image->width, image->height, frame->width / 2, 0, frame->width, frame->height,
                    GL_COLOR_BUFFER_BIT, GL_NEAREST);
  glDeleteFramebuffers(1, &src);
  return 1;
}
M7_MEDIA_EXPORT const M7MediaV1 *m7_get_media_v1(void) {
  static const M7DrawMediaV1 api = {
    .base = {.version = M7_MEDIA_ABI, .size = sizeof(api), .id = "core.video-draw.panel",
             .contract = "video-draw/1", .open = start, .close = finish},
    .layer = layer,
  };
  return &api.base;
}
