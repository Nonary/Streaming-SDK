// Compiled once per slot by runtime/tests/test-media-providers.py. The only shared
// state is a fixture log. Any call on another thread fails the test.
#include "provider_outputs.h"
#include "repair_provider.h"
#include <stdio.h>
#include <stdlib.h>
#ifdef _WIN32
#include <windows.h>
typedef DWORD Thread;
static Thread current(void) { return GetCurrentThreadId(); }
static int on_thread(Thread t) { return t == current(); }
#else
#include <pthread.h>
typedef pthread_t Thread;
static Thread current(void) { return pthread_self(); }
static int on_thread(Thread t) { return pthread_equal(t, current()); }
#endif

#ifndef VERSION
#define VERSION "1" // "2" for a slot that is lent SDL objects
#endif
#ifdef REPAIR_FIXTURE
#define ID "core.video-repair.fsr3"
#else
#define ID "core." SLOT ".test"
#endif
typedef struct {
  Thread thread;
  M7FrameMeta packet;
  int pending, count, resets, measured_decode;
  uint64_t last_output_us;
} Device;

static int fail(const char *what) {
  const char *s = getenv("M7_TEST_FAILURE");
  return s && !strcmp(s, what);
}
static int timed_renderer(void) {
  return !strcmp(SLOT, "video-render") && !fail("legacy-renderer");
}
static Device *device(void *d) {
  Device *p = (Device *)d;
  if (!on_thread(p->thread)) abort();
  return p;
}
static void report(const char *event, int count, int resets) {
  const char *path = getenv("M7_TEST_REPORT");
  if (!path) return;
  FILE *f = fixture_append(path, "a");
  if (!f) abort();
  fprintf(f, "%s %s %d %d\n", SLOT, event, count, resets);
  if (fclose(f)) abort();
}
static void *start(const M7OpenV1 *info) {
  if (!info || info->size != sizeof(*info)) return NULL;
  const char *test = m7_setting(info->settings, "test");
  if (!test || strcmp(test, "✓") || info->settings[1].key) return NULL;
  if ((!strcmp(SLOT, "video-render")) != (info->window != NULL)) return NULL;
  if (!!(info->flags & M7_RENDER_DECODE_OUTPUT) != timed_renderer()) return NULL;
  if (!strncmp(SLOT, "video-", 6) && (info->width != 1280 || info->height != 720 ||
      info->fps != 60 || info->format != 1)) return NULL;
  if (!strcmp(SLOT, "audio-output") && (info->rate != 48000 ||
      (info->channels != 2 && info->channels != 6 && info->channels != 8))) return NULL;
  if (fail("open-" SLOT)) return NULL;
  Device *p = (Device *)calloc(1, sizeof(Device));
  if (!p) return NULL;
  p->thread = current();
  report("opened", info->channels, 0);
  return p;
}
static void finish(void *d) {
  Device *p = device(d);
  // Allow ties at clock resolution, but catch a copied submit timestamp.
  if (timed_renderer() && p->count > 1 && !p->measured_decode) abort();
  report("closed", p->count, p->resets);
  free(p);
}
static void reset(void *d) {
  Device *p = device(d);
  p->pending = 0;
  ++p->resets;
}
static int32_t send_unit(void *d, const uint8_t *data, size_t len, const M7FrameMeta *meta,
                         uint32_t idr, const M7PyroPacket *packets, size_t n, uint32_t critical) {
  Device *p = device(d);
  (void)packets;
  if (!len || !data || (!p->count && !idr) || n || critical || !meta ||
      !meta->decode_submit_us || p->pending) return -5;
  p->packet = *meta;
  p->pending = 1;
  return fail("send") ? -6 : 0;
}
static int32_t receive(void *d, uint8_t *bytes, size_t len, M7FrameMeta *meta) {
  Device *p = device(d);
  if (!p->pending) return 0;
  if (!bytes || len != 1280 * 720 * 3 / 2 || !meta) return -7;
  *meta = p->packet;
  p->pending = 0;
  memset(bytes, 16 + p->count++, 1280 * 720);
  memset(bytes + 1280 * 720, 128, len - 1280 * 720);
  return fail("receive") ? 2 : 1;
}
static int32_t submit(void *d, const uint8_t *bytes, size_t len, const M7FrameMeta *meta,
                      uint64_t id, uint32_t overlay) {
  Device *p = device(d);
  (void)id;
  (void)overlay;
  if (!bytes || len != 1280 * 720 * 3 / 2 || !meta ||
      meta->tags[0] != (uint32_t)p->count || !meta->decode_submit_us) return -8;
  if (timed_renderer()) {
    const M7RenderFrameV1 *frame = (const M7RenderFrameV1 *)meta;
    if (frame->decoder_output_us < meta->decode_submit_us ||
        frame->decoder_output_us < p->last_output_us) return -10;
    p->measured_decode |= frame->decoder_output_us > meta->decode_submit_us;
    p->last_output_us = frame->decoder_output_us;
  }
  ++p->count;
  return fail("submit") ? -9 : fail("skip") && p->count == 5;
}
static int32_t pads(void *d, M7ControllerV1 *out, uint32_t capacity) {
  Device *p = device(d);
  if (capacity != 16 || sizeof(M7ControllerV1) != 20) return -1;
  ++p->count;
  out[0] = (M7ControllerV1){.state = {.buttons = 0x1000, .lt = 40, .ly = -8},
                            .family = fail("bad_family") ? 8u : 1u};
  if (fail("no-pad")) return 0;
  return fail("bad_count") ? 17 : 1;
}
static int32_t battery(void *d, uint8_t *state, uint8_t *percent) {
  Device *p = device(d);
  if (!p->count || fail("no-pad")) abort();
  report("battery", p->count, 0);
  *state = 2;
  *percent = 70;
  switch (p->count) {
    case 3: *state = 6; break;
    case 4: *percent = 101; break;
    case 5: return 0;
    case 6: return -1;
    case 7: *state = 3; *percent = 255; break;
    case 8: *state = 5; *percent = 100; break;
  }
  return 1;
}
static int32_t desktop(void *d, const M7DesktopEventV1 *e, M7DesktopReportV1 *out,
                       uint32_t capacity) {
  Device *p = device(d);
  if (!e || !out || capacity != 4 || sizeof(*e) != 48 || !p->resets) return -1;
  if (e->kind != M7_MOUSE_MOVE) return M7_DESKTOP_DEFAULT;
  out[0] = (M7DesktopReportV1){.kind = M7_SEND_RELATIVE, .x = e->dx * 2, .y = e->dy};
  return 1;
}
static int32_t audio(void *d, const int16_t *pcm, uint32_t frames) {
  Device *p = device(d);
  if (!pcm || !frames || frames > 5760) return -1;
  ++p->count;
  return 0;
}

static int32_t repair(void *d, const M7RepairFrameV1 *f, uint32_t *rtp) {
  (void)d; (void)f; (void)rtp;
  abort(); // ABI preflight and disabled settings must never draw.
}

M7_MEDIA_EXPORT const M7MediaV1 *m7_get_media_v1(void) {
  static M7RepairMediaV1 provider;
  M7MediaV1 table = {
    .version = fail("version") ? 2u : M7_MEDIA_ABI,
    .size = fail("short") ? 8 : sizeof(M7MediaV1),
    .id = fail("id") ? "core.fake" : ID,
    .contract = fail("contract") ? "none/1" : SLOT "/" VERSION,
    .open = start, .close = finish, .reset = reset,
  };
  if (timed_renderer()) table.capabilities |= M7_RENDER_DECODE_OUTPUT;
  if (!strcmp(SLOT, "video-decode")) {
    table.send = send_unit;
    if (!fail("missing")) table.receive = receive;
  } else if (!strcmp(SLOT, "video-render")) table.submit = submit;
  else if (!strcmp(SLOT, "controller-source")) {
    table.controllers = pads;
    if (!fail("legacy-pad")) {
      static M7ControllerMediaV1 source;
      table.capabilities = M7_CONTROLLER_BATTERY;
      if (!fail("battery-short")) table.size = sizeof(source);
      source.base = table;
      source.battery = fail("battery-missing") ? NULL : battery;
      return &source.base;
    }
  }
  else if (!strcmp(SLOT, "audio-output")) table.audio = audio;
  else if (!strcmp(SLOT, "desktop-input")) table.desktop = desktop;
  else if (!strcmp(SLOT, "video-repair")) {
    if (!fail("repair-short")) table.size = sizeof(provider);
    if (fail("repair-reset")) table.reset = NULL;
    provider.repair = fail("repair-missing") ? NULL : repair;
  }
  provider.base = table;
  return fail("null") ? NULL : &provider.base;
}
