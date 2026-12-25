// Standalone POSIX SDK consumer. Only the test peer understands these frames.
// The loopback test ticket is a correlation marker, not real authentication.
#ifdef __APPLE__
#define _DARWIN_C_SOURCE
#else
#define _POSIX_C_SOURCE 200809L
#endif
#include "stream_provider.h"
#include "stream_compat.h"
#include <arpa/inet.h>
#include <netinet/in.h>
#include <poll.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/time.h>
#include <unistd.h>

typedef struct {
  int fd;
  uint32_t next;
} Peer;
static void mark(const char *what) {
  FILE *log = fopen(getenv("TEST_LOG"), "a");
  if (!log)
    abort();
  fprintf(log, "%s %s\n", SLOT, what);
  fclose(log);
}
static void *create(const M7OpenV1 *o) {
  if (o->size < sizeof(*o))
    return NULL;
  Peer *p = calloc(1, sizeof(*p));
  if (p) {
    p->fd = -1;
    mark("open");
  }
  return p;
}
static void destroy(void *ctx) {
  Peer *p = ctx;
  if (p->fd >= 0)
    close(p->fd);
  free(p);
  mark("close");
}
static int dial(Peer *p) {
  struct sockaddr_in a = {.sin_family = AF_INET,
                          .sin_addr.s_addr = htonl(INADDR_LOOPBACK),
                          .sin_port =
                              htons((uint16_t)atoi(getenv("TEST_PORT")))};
  struct timeval limit = {1, 0};
  p->fd = socket(AF_INET, SOCK_STREAM, 0);
  return p->fd < 0 ||
         setsockopt(p->fd, SOL_SOCKET, SO_RCVTIMEO, &limit, sizeof(limit)) ||
         setsockopt(p->fd, SOL_SOCKET, SO_SNDTIMEO, &limit, sizeof(limit)) ||
         connect(p->fd, (struct sockaddr *)&a, sizeof(a));
}
static int send_all(int fd, const void *buf, size_t n) {
  const uint8_t *s = buf;
  while (n) {
    ssize_t done = send(fd, s, n, MSG_NOSIGNAL);
    if (done <= 0)
      return -1;
    s += done;
    n -= (size_t)done;
  }
  return 0;
}
static int frame(Peer *p, const char *name, const void *buf, size_t n) {
  uint32_t length = htonl((uint32_t)n);
  return send_all(p->fd, name, strlen(name) + 1) ||
         send_all(p->fd, &length, sizeof(length)) || send_all(p->fd, buf, n);
}
static int read_frame(Peer *p, uint8_t **data, size_t *bytes) {
  uint32_t length = 0;
  if (recv(p->fd, &length, 4, MSG_WAITALL) != 4)
    return -1;
  *bytes = ntohl(length);
  if (!*bytes || *bytes > 2000000)
    return -1;
  *data = malloc(*bytes);
  if (!*data || recv(p->fd, *data, *bytes, MSG_WAITALL) != (ssize_t)*bytes) {
    free(*data);
    return -1;
  }
  return 0;
}
static int32_t request(void *ctx, const char *op, const uint8_t *args, size_t n,
                       M7WriteV1 write, void *dst) {
  Peer *p = ctx;
  uint8_t *buf;
  size_t size;
  if (dial(p) || frame(p, op, args, n) || read_frame(p, &buf, &size))
    return -1;
  int result = buf[0] == '+' ? write(dst, buf + 1, size - 1) : -1;
  free(buf);
  return result;
}
static int32_t negotiate(void *ctx, const uint8_t *args, size_t n,
                         const uint8_t *ticket, size_t bytes, M7WriteV1 write,
                         void *dst) {
  Peer *p = ctx;
  uint8_t *buf;
  size_t size;
  if (dial(p) || frame(p, "enter", ticket, bytes) ||
      frame(p, "offer", args, n) || read_frame(p, &buf, &size))
    return -1;
  int rc = write(dst, buf, size);
  free(buf);
  return rc;
}
static int32_t begin(void *ctx, const M7StreamIoV1 *io) {
  if (io->version != 1 || io->size < sizeof(*io) || io->stopped(io->context))
    return -1;
  mark("start");
  if (getenv("TEST_DECLINE_START"))
    return -1;
  return frame(ctx, "ready", NULL, 0);
}
static int32_t event(void *ctx, const M7StreamIoV1 *io, const uint8_t *data,
                     size_t n) {
  (void)io;
  return frame(ctx, "event", data, n);
}
static int32_t pump(void *ctx, const M7StreamIoV1 *io, uint64_t wait_us) {
  Peer *p = ctx;
  struct pollfd fd = {.fd = p->fd, .events = POLLIN};
  int ready = poll(&fd, 1, (int)((wait_us + 999) / 1000));
  if (ready <= 0)
    return ready;
  uint8_t *buf;
  size_t len;
  if (read_frame(p, &buf, &len))
    return -1;
  int rc = 0;
  void *out = io->context;
  switch (buf[0]) {
  case 'V': {
    if (io->size < offsetof(M7StreamIoV1, video_frame) + sizeof(io->video_frame) ||
        !io->video_frame) {
      rc = -1;
      break;
    }
    ++p->next;
    VsFrameV1 view = {.version = 1, .size = sizeof(view), .sequence = p->next,
                      .flags = VS_INDEPENDENT, .rtp = 1500 * p->next,
                      .source_us = 16667ull * p->next, .data = buf + 1,
                      .bytes = len - 1, .receive_us = io->now_us()};
    view.reassembled_us = io->now_us();
    view.size = 8;
    if (io->video_frame(out, &view) != -1) {
      rc = -1;
      break;
    }
    view.size = sizeof(view);
    rc = io->video_frame(out, &view);
    break;
  }
  case 'K':
  case 'P':
    ++p->next;
    rc = io->video(out, buf + 1, len - 1, p->next, p->next * 16667ull,
                   buf[0] == 'K');
    if (rc == 1)
      rc = frame(p, "refresh-required", NULL, 0);
    break;
  case 'X':
    io->discontinuity(out);
    break;
  case 'F': {
    // A complete PCM record followed by a dropped one. Only the first chunk
    // may poll the audio sink, including when the sink accepts BEGIN and END.
    M7DataViewV1 v = {.size = sizeof(v), .encoding = "pcm_s16le",
                      .channels = 1, .rate = 32000, .frame_bytes = 2,
                      .event = M7_DATA_BEGIN};
    if (io->submit(out, "audio-output", &v) != 0) { rc = -1; break; }
    v.event = M7_DATA_CHUNK;
    v.data = buf + 1;
    v.record_bytes = v.bytes = len - 1;
    if (io->submit(out, "audio-output", &v) != 0 ||
        io->submit(out, "audio-output", &v) != 1) { rc = -1; break; }
    v.event = M7_DATA_END;
    v.data = NULL;
    v.record_bytes = v.bytes = 0;
    rc = io->submit(out, "audio-output", &v);
    break;
  }
  case 'B': {
    M7LocalFeedbackV1 rumble = {.low = 23, .high = 42, .duration_ms = 200};
    rc = io->feedback(out, &rumble);
    break;
  }
  case 'A':
  case 'S':
  case 'D': {
    int audio = buf[0] != 'D', pcm = buf[0] == 'S';
    M7DataViewV1 v = {.size = sizeof(v),
                      .encoding = pcm     ? "pcm_s16le"
                                  : audio ? "pcm_f32le"
                                          : "example/range",
                      .data = buf + 1,
                      .bytes = len - 1,
                      .record_bytes = len - 1,
                      .channels = pcm     ? 1
                                  : audio ? 12
                                          : 0,
                      .frame_bytes = pcm     ? 2
                                     : audio ? 48
                                             : 0,
                      .rate = pcm     ? 32000
                              : audio ? 192000
                                      : 0,
                      .descriptor = (const uint8_t *)"{}",
                      .descriptor_bytes = 2};
    rc = io->submit(out, audio ? "audio-output" : "data-output", &v);
    if (rc)
      rc = -1;
    if (!rc && buf[0] == 'A') {
      M7AudioClockV1 clock;
      if (!io->audio_clock(out, &clock) || clock.rate != v.rate ||
          !clock.time_us || clock.time_us > io->now_us())
        rc = -1;
      mark("clock");
    }
    break;
  }
  case 'Q':
    rc = 1;
    break;
  default:
    rc = -1;
  }
  free(buf);
  return rc == 0 ? 2 : rc;
}
static void stop(void *ctx, const M7StreamIoV1 *io) {
  (void)io;
  frame(ctx, "stop", NULL, 0);
  mark("stop");
}
M7_MEDIA_EXPORT const M7MediaV1 *m7_get_media_v1(void) {
  static M7HostProviderV1 host;
  static M7SessionProviderV1 session;
  M7MediaV1 base = {.version = M7_MEDIA_ABI,
                    .id = "core." SLOT ".test",
                    .contract = SLOT "/1",
                    .open = create,
                    .close = destroy};
  if (!strcmp(SLOT, "host-provider")) {
    base.size = sizeof(host);
    host = (M7HostProviderV1){base, request};
    return &host.base;
  }
  base.size = getenv("TEST_SHORT") ? sizeof(base) : sizeof(session);
  session = (M7SessionProviderV1){base, negotiate, begin, pump, event, stop};
  if (getenv("TEST_NO_EVENT"))
    session.event = NULL;
  return &session.base;
}
