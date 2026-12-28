// Presenter-owned GPU operations shared by the SDK broker and native opt-out.
// SDL OpenGL invokes the fixed shader here after its video copy. Vulkan runs
// the pass on the presenter's original GPU planes.
#define GL_GLEXT_PROTOTYPES
#include <GL/gl.h>
#include <SDL3/SDL.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include "../repair_provider.h"
#include "controller.h"
#ifndef M7_REPAIR_BROKER
#define REPAIR_OPEN open_repair
#endif
#include "m7_repair_shader.h"

typedef struct {
  SDL_Renderer *renderer;
  GLuint motion, reconstruct, vao, fbo, images[3];
  int width, height, cols, rows;
  uint32_t threshold;
  RepairControl control;
  unsigned seen, paced, candidates, passes, projected;
  unsigned below_1ms, below_2ms;
  unsigned long_gaps, interpolated_gaps, longest_ticks;
} Repair;

static GLuint compile(GLenum kind, const char *source, const char *defines) {
  GLuint id = glCreateShader(kind);
  const char *parts[] = {"#version 420\n", defines, source};
  glShaderSource(id, 3, parts, NULL);
  glCompileShader(id);
  GLint ok;
  glGetShaderiv(id, GL_COMPILE_STATUS, &ok);
  if (ok) return id;
  char log[2048] = {0};
  glGetShaderInfoLog(id, sizeof(log), NULL, log);
  fprintf(stderr, "[judder] shader: %s\n", log);
  glDeleteShader(id);
  return 0;
}

static GLuint program(const char *defines) {
  GLuint vs = compile(GL_VERTEX_SHADER,
      "void main(){gl_Position=vec4(vec2((gl_VertexID<<1)&2,gl_VertexID&2)*2.-1.,0,1);}", "");
  GLuint fs = compile(GL_FRAGMENT_SHADER, shader, defines);
  GLuint id = glCreateProgram();
  if (vs) glAttachShader(id, vs);
  if (fs) glAttachShader(id, fs);
  glDeleteShader(vs);
  glDeleteShader(fs);
  glLinkProgram(id);
  GLint ok;
  glGetProgramiv(id, GL_LINK_STATUS, &ok);
  if (vs && fs && ok) return id;
  char log[2048] = {0};
  glGetProgramInfoLog(id, sizeof(log), NULL, log);
  fprintf(stderr, "[judder] link: %s\n", log);
  glDeleteProgram(id);
  return 0;
}

static void close_repair(void *context) {
  Repair *p = context;
  close_control(&p->control);
  fprintf(stderr, "[judder] %u drawn, %u paced, %u candidates, %u passes (%u forward)\n",
          p->seen, p->paced, p->candidates, p->passes, p->projected);
  if (p->passes)
    fprintf(stderr, "[judder] repaint phase shifts: <1 ms=%u, 1 to <2 ms=%u, >=2 ms=%u\n",
            p->below_1ms, p->below_2ms-p->below_1ms, p->passes-p->below_2ms);
  if (p->long_gaps)
    fprintf(stderr, "[judder] source gaps >=20 ms: %u, interpolated: %u, longest: %.2f ms\n",
            p->long_gaps, p->interpolated_gaps, p->longest_ticks/90.);
  if (p->renderer) {
    glDeleteTextures(3, p->images);
    glDeleteFramebuffers(1, &p->fbo);
    glDeleteVertexArrays(1, &p->vao);
    glDeleteProgram(p->motion);
    glDeleteProgram(p->reconstruct);
  }
  free(p);
}

static void *open_repair(const M7OpenV1 *info) {
  if (!info || info->size < sizeof(M7RepairOpenV1)) return NULL;
  const M7RepairOpenV1 *s = (const M7RepairOpenV1 *)info;
  const char *enabled = m7_setting(info->settings, "enabled");
  uint32_t threshold = s->interval_tolerance_us;
  if (!enabled || strcmp(enabled, "true") ||
      threshold < 250 || threshold > 2000 || threshold % 250) return NULL;
  if (info->flags & M7_REPAIR_VULKAN_FSR) {
    if (s->device || !info->width || !info->height) return NULL;
  } else if (!s->device || !SDL_FlushRenderer(s->device) || !SDL_GL_GetCurrentContext()) {
    return NULL;
  }
  Repair *p = calloc(1, sizeof(*p));
  if (!p) return NULL;
  p->renderer = s->device;
  p->threshold = threshold;
  if (!p->renderer) {
    p->width = info->width;
    p->height = info->height;
    fprintf(stderr, "[judder] FSR Frame Smoothing active, Vulkan, tolerance %u us\n", threshold);
    return p;
  }
  p->motion = program("#define MOTION\n");
  p->reconstruct = program("");
  if (!p->motion || !p->reconstruct) {
    close_repair(p);
    return NULL;
  }
  glGenVertexArrays(1, &p->vao);
  glGenFramebuffers(1, &p->fbo);
  glGenTextures(3, p->images);
  fprintf(stderr, "[judder] FSR Frame Smoothing active, %s, tolerance %u us\n",
          glGetString(GL_RENDERER), threshold);
  return p;
}

static void reset(void *context) {
  Repair *p = context;
  reset_control(&p->control);
}

static int allocate(Repair *p, int w, int h) {
  int tile = w > 1920 || h > 1080 ? 32 : 16;
  p->cols = (w+tile-1)/tile;
  p->rows = (h+tile-1)/tile;
  GLint texture, fbo;
  glGetIntegerv(GL_TEXTURE_BINDING_2D, &texture);
  glGetIntegerv(GL_DRAW_FRAMEBUFFER_BINDING, &fbo);
  for (int i=0; i<3; i++) {
    glBindTexture(GL_TEXTURE_2D, p->images[i]);
    glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_LINEAR);
    glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_LINEAR);
    glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE);
    glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE);
    glTexImage2D(GL_TEXTURE_2D, 0, i==2 ? GL_RGBA16F : GL_RGBA8,
        i==2 ? p->cols : w, i==2 ? p->rows : h, 0, GL_RGBA, GL_UNSIGNED_BYTE, NULL);
  }
  glBindTexture(GL_TEXTURE_2D, texture);
  glBindFramebuffer(GL_DRAW_FRAMEBUFFER, p->fbo);
  glFramebufferTexture2D(GL_DRAW_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_TEXTURE_2D, p->images[2], 0);
  int complete = glCheckFramebufferStatus(GL_DRAW_FRAMEBUFFER) == GL_FRAMEBUFFER_COMPLETE;
  glBindFramebuffer(GL_DRAW_FRAMEBUFFER, fbo);
  p->width = w;
  p->height = h;
  reset(p);
  return complete && glGetError() == GL_NO_ERROR;
}

// Restore state behind SDL's renderer cache, including its YUV bindings.
static void draw(Repair *p, float phase) {
  GLint viewport[4], active, program, vao, fbo, textures[3], samplers[3];
  GLboolean blend = glIsEnabled(GL_BLEND), scissor = glIsEnabled(GL_SCISSOR_TEST);
  glGetIntegerv(GL_VIEWPORT, viewport);
  glGetIntegerv(GL_ACTIVE_TEXTURE, &active);
  glGetIntegerv(GL_CURRENT_PROGRAM, &program);
  glGetIntegerv(GL_VERTEX_ARRAY_BINDING, &vao);
  glGetIntegerv(GL_DRAW_FRAMEBUFFER_BINDING, &fbo);
  glDisable(GL_BLEND);
  glDisable(GL_SCISSOR_TEST);
  glBindVertexArray(p->vao);
  for (int i=0; i<3; i++) {
    glActiveTexture(GL_TEXTURE0+i);
    glGetIntegerv(GL_TEXTURE_BINDING_2D, &textures[i]);
    glGetIntegerv(GL_SAMPLER_BINDING, &samplers[i]);
    glBindSampler(i, 0);
    glBindTexture(GL_TEXTURE_2D, p->images[i]);
  }
  glBindFramebuffer(GL_DRAW_FRAMEBUFFER, p->fbo);
  glViewport(0, 0, p->cols, p->rows);
  glUseProgram(p->motion);
  glDrawArrays(GL_TRIANGLES, 0, 3);
  glBindFramebuffer(GL_DRAW_FRAMEBUFFER, fbo);
  glViewport(0, 0, p->width, p->height);
  glUseProgram(p->reconstruct);
  glUniform1f(glGetUniformLocation(p->reconstruct, "phase"), phase);
  glDrawArrays(GL_TRIANGLES, 0, 3);
  glUseProgram(program);
  glViewport(viewport[0], viewport[1], viewport[2], viewport[3]);
  glBindVertexArray(vao);
  for (int i=0; i<3; i++) {
    glActiveTexture(GL_TEXTURE0+i);
    glBindTexture(GL_TEXTURE_2D, textures[i]);
    glBindSampler(i, samplers[i]);
  }
  glActiveTexture(active);
  if (blend) glEnable(GL_BLEND);
  if (scissor) glEnable(GL_SCISSOR_TEST);
}

static int32_t repair(void *context, const M7RepairFrameV1 *f, uint32_t *rtp) {
  Repair *p = context;
  int w = p->width, h = p->height;
  if (!f || f->size < sizeof(*f) || !f->frame || !f->schedule || !rtp) return -1;
  if (p->renderer) {
    if (!SDL_FlushRenderer(p->renderer) || !SDL_GetCurrentRenderOutputSize(p->renderer, &w, &h)) return -1;
    if (w<=0 || h<=0) { reset(p); return 0; }
    if ((w!=p->width || h!=p->height) && !allocate(p,w,h)) return -1;
  }
  uint32_t last = p->control.rtp;
  RepairDecision decision;
  if (!decide(&p->control, f, p->threshold, w, h,
              p->renderer ? REPAIR_OPENGL : REPAIR_VULKAN, &decision)) return -1;
  int long_gap = !!(decision.flags & LONG_GAP);
  if (long_gap) {
    uint32_t gap = p->control.rtp - last;
    ++p->long_gaps;
    if (gap > p->longest_ticks) p->longest_ticks = gap;
  }
  ++p->seen;
  p->paced += decision.target != 0;
  p->candidates += !!(decision.flags & CANDIDATE);
  if (!(decision.flags & COPY_ORIGINAL)) return 0;
  if (p->renderer) {
    GLint texture;
    glGetIntegerv(GL_TEXTURE_BINDING_2D, &texture);
    glBindTexture(GL_TEXTURE_2D, p->images[1]);
    glCopyTexSubImage2D(GL_TEXTURE_2D, 0, 0, 0, 0, 0, w, h);
    glBindTexture(GL_TEXTURE_2D, texture);
    if (glGetError() != GL_NO_ERROR) return -1;
  }
  if (decision.flags & RUN_REPAIR) {
    float phase = (float)(decision.phase-last)/(p->control.rtp-last);
    if (p->renderer) {
      draw(p, phase);
      if (glGetError() != GL_NO_ERROR) return -1;
    } else {
      ((M7VulkanRepairScheduleV1 *)f->schedule)->fraction = phase;
    }
    *rtp = decision.phase;
    ++p->passes;
    // Subtract before taking the magnitude so a 90 kHz wrap stays local.
    int32_t shift = (int32_t)(decision.phase-p->control.rtp);
    p->below_1ms += shift > -90 && shift < 90;
    p->below_2ms += shift > -180 && shift < 180;
    p->projected += phase>1;
    p->interpolated_gaps += long_gap && phase<1;
  }
  GLuint tmp = p->images[0];
  p->images[0] = p->images[1];
  p->images[1] = tmp;
  return !!(decision.flags & RUN_REPAIR);
}

#ifdef M7_REPAIR_BROKER
const M7MediaV1 *m7_repair_broker(void) {
#else
M7_MEDIA_EXPORT const M7MediaV1 *m7_get_media_v1(void) {
#endif
  static const M7RepairMediaV1 api = {
    .base = {.version=M7_MEDIA_ABI, .size=sizeof(api), .id="core.video-repair.fsr3",
             .contract="video-repair/2", .capabilities=M7_REPAIR_VULKAN_FSR | M7_REPAIR_DEADLINE_SWAP,
             .open=REPAIR_OPEN, .close=close_repair, .reset=reset},
    .repair=repair
  };
  return &api.base;
}
