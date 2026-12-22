#include <assert.h>

#include "../src/ffmpeg/amf_main10_policy.h"

static int64_t version(int major, int minor, int release, int build) {
  return ((int64_t)major << 48) | ((int64_t)minor << 32) | ((int64_t)release << 16) | build;
}

struct open_attempt {
  const int64_t *local;
  const int64_t *peer;
  int64_t expected_local;
  int64_t expected_peer;
  int status;
  int calls;
};

static int open_codec(void *opaque) {
  struct open_attempt *attempt = opaque;
  assert(*attempt->local == attempt->expected_local);
  assert(*attempt->peer == attempt->expected_peer);
  ++attempt->calls;
  return attempt->status;
}

static void check_open(int64_t actual, int64_t expected, int status) {
  int64_t local = actual;
  const int64_t peer = actual;
  struct open_attempt attempt = {&local, &peer, expected, actual, status, 0};

  assert(vibe_amf_main10_with_version(&local, open_codec, &attempt) == status);
  assert(attempt.calls == 1);
  assert(local == actual);
  assert(peer == actual);
}

int main(void) {
  assert(vibe_amf_main10_adapter(0x1002, 0x7340));
  assert(!vibe_amf_main10_adapter(0x10de, 0x7340));
  assert(!vibe_amf_main10_adapter(0x1002, 0x7341));
  assert(!vibe_amf_main10_adapter(0, 0));

  const int64_t minimum = version(1, 4, 32, 0);
  assert(vibe_amf_main10_needed(version(1, 4, 31, 0)));
  assert(vibe_amf_main10_needed(version(1, 4, 31, 5)));
  assert(vibe_amf_main10_needed(version(1, 4, 31, 65535)));
  assert(!vibe_amf_main10_needed(version(1, 4, 30, 65535)));
  assert(!vibe_amf_main10_needed(minimum));
  assert(!vibe_amf_main10_needed(version(1, 5, 31, 5)));
  assert(!vibe_amf_main10_needed(version(2, 4, 31, 5)));
  assert(!vibe_amf_main10_needed(0));

  check_open(version(1, 4, 31, 0), minimum, 0);
  check_open(version(1, 4, 31, 5), minimum, -1);
  check_open(version(1, 4, 31, 65535), minimum, 0);
  check_open(version(1, 4, 30, 65535), version(1, 4, 30, 65535), -1);
  check_open(minimum, minimum, 0);
  check_open(version(1, 5, 1, 0), version(1, 5, 1, 0), 0);
  return 0;
}
