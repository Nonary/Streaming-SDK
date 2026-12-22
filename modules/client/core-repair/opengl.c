// Shared Linux repair clock. SDL OpenGL invokes the shader here after its
// video copy. Vulkan runs the pass on the presenter's original GPU planes.
#define GL_GLEXT_PROTOTYPES
#include <GL/gl.h>
#include <SDL.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include "../repair_provider.h"
#include "playout.h"
#include "shader.h"

typedef struct {
  SDL_Renderer *renderer;
  GLuint motion, reconstruct, vao, fbo, images[3];
  int width, height, cols, rows;
  uint32_t threshold, last;
  RepairClock clock;
  uint32_t decode[8], draw[REPAIR_WINDOW], cursor;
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
  } else if (!s->device || SDL_RenderFlush(s->device) || !SDL_GL_GetCurrentContext()) {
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
  p->clock = (RepairClock){0};
  memset(p->decode, 0, sizeof(p->decode));
  memset(p->draw, 0, sizeof(p->draw));
  p->cursor = 0;
}

// Recent completed GPU commands, not CPU recording time. Let missing
// samples age out and ignore single spikes without waiting for a fence.
static void gpu_budget(Repair *p, const M7GpuRepairFrameV1 *gpu) {
  uint64_t decode = gpu ? gpu->gpu_decode_us : 0;
  uint64_t draw = gpu ? gpu->gpu_draw_us : 0;
  p->decode[p->cursor % 8] = decode > M7_REPAIR_AGE_US ? M7_REPAIR_AGE_US : (uint32_t)decode;
  p->draw[p->cursor % REPAIR_WINDOW] = draw > M7_REPAIR_AGE_US ? M7_REPAIR_AGE_US : (uint32_t)draw;
  ++p->cursor;
  uint32_t sorted[8];
  unsigned n = 0;
  for (unsigned i=0; i<8; ++i) {
    if (!p->decode[i]) continue;
    unsigned j = n++;
    while (j && sorted[j-1] > p->decode[i]) { sorted[j] = sorted[j-1]; --j; }
    sorted[j] = p->decode[i];
  }
  p->clock.gpu_decode_us = n >= 4 ? sorted[(n*3-1)/4] : 0;
  // Most draws can be cheap originals while the occasional repair is
  // expensive. Remember the peak for one fit window, plus 0.5 ms of
  // submission headroom. Never wait to measure the current picture.
  uint32_t peak = 0;
  for (unsigned i=0; i<REPAIR_WINDOW; ++i)
    if (p->draw[i] > peak) peak = p->draw[i];
  p->clock.gpu_draw_us = peak && n >= 4 ? peak+500 : 0;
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

// Only predict after several ordinary, consecutive frames. The oldest
// reference is the immediately preceding real picture, never a prediction.
static void stall_plan(const RepairClock *c, uint32_t gap, uint32_t refresh,
                       M7StallPlanV1 *out) {
  if (refresh < 6000 || refresh > 9000 || c->count < REPAIR_RECOVERY ||
      c->lost || gap < 720 || gap > 1710) return;
  const unsigned end = c->count-1;
  uint32_t average = (c->history[end].rtp-c->history[end-5].rtp)/5;
  if (average < 765 || average > 1575 ||
      gap*4 < average*3 || gap*4 > average*5) return;
  // Stay within 3/4 of the displacement and below one 120 Hz step.
  // Leave room for a real picture that arrives just after the decision.
  uint32_t ticks = gap*3/4;
  if (ticks > 740) ticks = 740;
  if (c->target && (int32_t)(c->phase-c->history[end].rtp) > (int32_t)ticks-450) return;
  out->fraction = 1.f + (float)ticks/gap;
  out->wait_us = 10000;
}

static int32_t repair(void *context, const M7RepairFrameV1 *f, uint32_t *rtp) {
  Repair *p = context;
  int w = p->width, h = p->height;
  if (!f || f->size < sizeof(*f) || !f->frame || !f->schedule || !rtp) return -1;
  if (p->renderer) {
    if (SDL_RenderFlush(p->renderer) || SDL_GetRendererOutputSize(p->renderer, &w, &h)) return -1;
    if (w<=0 || h<=0) { reset(p); return 0; }
    if ((w!=p->width || h!=p->height) && !allocate(p,w,h)) return -1;
  }
  M7RepairScheduleV1 *s = f->schedule;
  uint32_t last = p->last;
  p->last = f->frame->tags[1];
  int adaptive = f->size >= sizeof(M7WaylandRepairFrameV1) &&
                 ((const M7WaylandRepairFrameV1 *)f)->adaptive;
  p->clock.async_uhd = adaptive && !p->renderer && (uint64_t)w*h >= 3840*2160;
  const M7GpuRepairFrameV1 *gpu = f->size >= sizeof(M7GpuRepairFrameV1) ?
      (const M7GpuRepairFrameV1 *)f : NULL;
  p->clock.overlap_us = adaptive && gpu ? gpu->overlap_us : 0;
  p->clock.handoff_us = adaptive && gpu ? gpu->handoff_us : 0;
  if (p->clock.async_uhd) gpu_budget(p, gpu);
  else p->clock.gpu_decode_us = p->clock.gpu_draw_us = 0;
  M7StallPlanV1 *stall = p->clock.async_uhd && f->size >= sizeof(M7StallRepairFrameV1) ?
      ((const M7StallRepairFrameV1 *)f)->stall : NULL;
  p->clock.elastic = stall != NULL;
  uint32_t prior_loss = p->clock.lost;
  uint32_t gap = p->last - last;
  int long_gap = p->clock.async_uhd && p->clock.count && f->frame->tags[2] &&
      p->clock.epoch == f->epoch && p->clock.sequence+1 == f->frame->tags[0] &&
      gap >= 1800 && gap <= 9000;
  if (long_gap) {
    ++p->long_gaps;
    if (gap > p->longest_ticks) p->longest_ticks = gap;
  }
  uint32_t margin = w>1920 || h>1080 ? 4000 : 2000;
  if (p->clock.gpu_draw_us > margin) margin = p->clock.gpu_draw_us;
  RepairSlot slot = repair_slot_impl(&p->clock, f->epoch, f->id, f->frame, s->decoded_us,
      f->now_us, f->previous_target_us, s->refresh_us, p->threshold,
      margin, adaptive ? REPAIR_ADAPTIVE : REPAIR_FIXED);
  if (adaptive && !p->renderer && f->size >= sizeof(M7AdaptiveRepairFrameV1) &&
      ((const M7AdaptiveRepairFrameV1 *)f)->observe_only) {
    // No virtual deadline or reconstructed phase may survive a bypass.
    slot = (RepairSlot){0};
    p->clock.target = p->clock.tail = p->clock.spike_remaining = 0;
    p->clock.phase = p->clock.shown = p->last;
    p->clock.original_offset_us = p->clock.rounding = 0;
    p->clock.quality = (RepairQuality){0};
    p->clock.adaptive_remaining = 0;
  }
  if (gpu && gpu->earliest_us)
    *gpu->earliest_us = slot.target ? repair_gpu_ready(&p->clock, f->now_us, margin, slot.run) : 0;
  if (stall && !prior_loss)
    stall_plan(&p->clock, gap, s->refresh_us, stall);
  s->target_us = slot.target;
  s->source_period_us = slot.period;
  ++p->seen;
  p->paced += slot.target != 0;
  p->candidates += slot.candidate;
  if (!p->clock.tail && p->clock.count < repair_warmup(&p->clock)) return 0;
  if (p->renderer) {
    GLint texture;
    glGetIntegerv(GL_TEXTURE_BINDING_2D, &texture);
    glBindTexture(GL_TEXTURE_2D, p->images[1]);
    glCopyTexSubImage2D(GL_TEXTURE_2D, 0, 0, 0, 0, 0, w, h);
    glBindTexture(GL_TEXTURE_2D, texture);
    if (glGetError() != GL_NO_ERROR) return -1;
  }
  if (slot.run) {
    float phase = (float)(slot.phase-last)/(p->last-last);
    if (p->renderer) {
      draw(p, phase);
      if (glGetError() != GL_NO_ERROR) return -1;
    } else {
      ((M7VulkanRepairScheduleV1 *)s)->fraction = phase;
    }
    *rtp = slot.phase;
    ++p->passes;
    // Subtract before taking the magnitude so a 90 kHz wrap stays local.
    int32_t shift = (int32_t)(slot.phase-p->last);
    p->below_1ms += shift > -90 && shift < 90;
    p->below_2ms += shift > -180 && shift < 180;
    p->projected += phase>1;
    p->interpolated_gaps += long_gap && phase<1;
  }
  GLuint tmp = p->images[0];
  p->images[0] = p->images[1];
  p->images[1] = tmp;
  return slot.run;
}

M7_MEDIA_EXPORT const M7MediaV1 *m7_get_media_v1(void) {
  static const M7RepairMediaV1 api = {
    .base = {.version=M7_MEDIA_ABI, .size=sizeof(api), .id="core.video-repair.fsr3",
             .contract="video-repair/1", .capabilities=M7_REPAIR_VULKAN_FSR | M7_REPAIR_DEADLINE_SWAP,
             .open=open_repair, .close=close_repair, .reset=reset},
    .repair=repair
  };
  return &api.base;
}
