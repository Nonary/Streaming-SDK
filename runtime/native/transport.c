// Local ABI adapter. Session state, shutdown and queue ownership live in Rust.
#ifdef _WIN32
#include <winsock2.h>
#include <windows.h>
#endif
#if defined(_WIN32) || defined(__linux__) || defined(__APPLE__)
#include "stream_stats.h"
#include "dualsense/feedback.h"
#endif
#include <Limelight.h>
#include <ControllerHaptics.h>
#include <ControllerSpeakerPcm.h>
#include "frame_timing.h"
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include "../../modules/client/pyro/packets.h"

extern int ml_unit(const void *unit, int len, int sequence, int idr,
                   uint32_t rtp, uint64_t pts_us, uint64_t receive, uint64_t reassembled, uint64_t capture_host_us, uint32_t modeled_lead_us, int hdr,
                   size_t packets, uint32_t critical);
extern void ml_stage(int stage, int status);
extern void ml_terminated(int error);
extern void ml_audio_format(int frame_size);
extern void ml_audio_packet(const char *data, int length);

extern void ml_local_format(int, int, int, int, int, uint32_t, const uint8_t *, size_t);
extern void ml_local_packet(const uint8_t *, int);
#if defined(__linux__) && defined(M7_STATIC_PYRO)
#include <stdatomic.h>
// Direct-submit runs only after reassembly. A single atomic at frame start
// lets the viewer cancel optional work even while the new frame is in flight.
// Publish the sequence and its RTP clock together. The presenter can check
// cadence before reassembly without reading a timestamp from the next frame.
extern void ml_video_header_available(void);
static _Atomic uint64_t video_started;
void ml_start_frame(uint32_t sequence, uint32_t timestamp) {
  atomic_store_explicit(&video_started, ((uint64_t)sequence << 32) | timestamp,
                        memory_order_release);
  ml_video_header_available();
}
void ml_reset_video_started(void) {
  atomic_store_explicit(&video_started, 0, memory_order_release);
}
uint64_t ml_video_started(void) {
  return atomic_load_explicit(&video_started, memory_order_acquire);
}
#endif
static int portable_audio;
unsigned ml_audio_channel_limit(void) { return AUDIO_CONFIGURATION_MAX_CHANNEL_COUNT; }
static int expected_format, expected_width, expected_height, expected_fps;
static int setup(int format, int width, int height, int fps, void *context,
                 int flags) {
  (void)context;
  (void)flags;
  return format == expected_format && width == expected_width &&
                 height == expected_height && fps == expected_fps
             ? 0
             : -1;
}

uint64_t ml_frame_clock(void) {
#ifdef _WIN32
  LARGE_INTEGER q, freq;
  QueryPerformanceFrequency(&freq);
  QueryPerformanceCounter(&q);
  return q.QuadPart / freq.QuadPart * 1000000ULL +
         q.QuadPart % freq.QuadPart * 1000000ULL / freq.QuadPart;
#else
  return LiGetMicroseconds();
#endif
}

static uint64_t translate(uint64_t stamp, uint64_t from, uint64_t to) {
  return stamp && stamp <= from && from-stamp < to ? to-(from-stamp) : 0;
}

static int submit(PDECODE_UNIT unit) {
  if (unit->hdrActive && !(expected_format & VIDEO_FORMAT_MASK_10BIT)) {
    return DR_NEED_IDR;
  }
  // common-c QPC is relative to library startup; Presentation Manager uses
  // absolute QPC. Do not teach from a clock pair interrupted by preemption.
  uint64_t before = ml_frame_clock(), from = LiGetMicroseconds(), after = ml_frame_clock();
  uint64_t to = after-before <= 100 ? before+(after-before)/2 : 0;
  uint32_t modeled_lead_us = 0;
#if defined(_WIN32) || defined(__linux__) || defined(__APPLE__)
  // Poll common-c RTT only from inside a live video callback.
  static uint64_t polled;
  static uint32_t rtt, variance;
  if (!polled || after-polled >= 1000000) {
    if (!LiGetEstimatedRttInfo(&rtt,&variance)) rtt = variance = 0;
    polled = after;
  }
  // Model capture -> first packet of THIS picture, not a sum of window averages.
  uint64_t lead = unit->frameHostProcessingLatency * 100ULL + rtt * 500ULL;
  if (unit->frameHostProcessingLatency && rtt && lead < 5000000) modeled_lead_us = (uint32_t)lead;
  extern void m7_rtt(uint32_t, uint32_t);
  m7_rtt(rtt, variance);
  ml_stats_input(after,unit->frameNumber,unit->rtpTimestamp,1,unit->frameHostProcessingLatency,rtt,variance,
                 unit->fullLength>0 ? (uint32_t)unit->fullLength : 0,unit->receiveTimeUs,unit->enqueueTimeUs);
#endif
  return ml_unit(unit, unit->fullLength, unit->frameNumber,
                 unit->frameType == FRAME_TYPE_IDR, unit->rtpTimestamp,
                 unit->presentationTimeUs, translate(unit->receiveTimeUs,from,to),
                 translate(unit->enqueueTimeUs,from,to), 0, modeled_lead_us, unit->hdrActive, 0, 0) == 0
             ? DR_OK
             : DR_NEED_IDR;
}

static void start_stage(int stage) { ml_stage(stage, 0); }

static void fail_stage(int stage, int error) { ml_stage(stage, error); }

static int audio_setup(int configuration, POPUS_MULTISTREAM_CONFIGURATION opus,
                       void *context, int flags) {
  (void)context;
  (void)flags;
  if (portable_audio) {
    ml_local_format(opus->channelCount, opus->streams, opus->coupledStreams,
                    opus->samplesPerFrame, opus->sampleRate,
                    CHANNEL_MASK_FROM_AUDIO_CONFIGURATION(configuration),
                    opus->mapping, sizeof(opus->mapping));
    return 0;
  }
  if (configuration == AUDIO_CONFIGURATION_STEREO &&
      opus->sampleRate == 48000 && opus->channelCount == 2 &&
      opus->streams == 1 && opus->coupledStreams == 1 &&
      opus->mapping[0] == 0 && opus->mapping[1] == 1) {
    ml_audio_format(opus->samplesPerFrame);
  } else {
    ml_audio_format(-1);
  }
  // A rejected local output must not fail the underlying video session.
  return 0;
}

static void submit_audio(char *data, int length) {
  if (portable_audio)
    ml_local_packet((const uint8_t *)data, length);
  else
    ml_audio_packet(data, length);
}

int ml_copy_unit(const void *opaque, uint8_t *out, size_t len,
                 M7PyroPacket *packets, size_t count) {
  const DECODE_UNIT *unit = opaque;
  size_t offset = 0;
  (void)packets;
  for (const LENTRY *entry = unit->bufferList; entry; entry = entry->next) {
    if (entry->length <= 0 || !entry->data ||
        (size_t)entry->length > len - offset) {
      return -1;
    }
    memcpy(out + offset, entry->data, (size_t)entry->length);
    offset += (size_t)entry->length;
  }
  return offset == len && !count ? 0 : -1;
}

#if defined(_WIN32) || defined(__linux__) || defined(__APPLE__)
extern int m7_pad_effect(uint32_t, uint16_t, uint16_t, uint32_t, const uint8_t*, uint16_t);
void ml_motors(uint16_t pad, uint16_t low, uint16_t high) {
  if (!pad && !m7_pad_effect(1, low, high, 0, NULL, 0)) ml_pad_rumble(pad, low, high);
}
void ml_triggers(uint16_t pad, uint16_t low, uint16_t high) {
  if (!pad && !m7_pad_effect(2, low, high, 0, NULL, 0)) ml_pad_trigger_rumble(pad, low, high);
}
void ml_waveform(uint16_t pad, uint32_t seq, const uint8_t* pcm, uint16_t frames) {
  if (!pad && frames <= ML_HAPTICS_MAX_FRAMES &&
      !m7_pad_effect(3, 0, 0, seq, pcm, frames * ML_HAPTICS_FRAME_BYTES))
    ml_pad_haptics(pad, seq, pcm, frames);
}
void ml_device_report(uint16_t pad, uint8_t length, const uint8_t* data) {
  if (!pad) m7_pad_effect(4, 0, 0, 0, data, length);
}
void ml_motion_rate(uint16_t pad, uint8_t type, uint16_t rate) {
  if (!pad && !m7_pad_effect(6, type, rate, 0, NULL, 0)) ml_pad_request_motion(pad, type, rate);
}
#endif

int ml_stock_connect(const char *address, const char *version,
               const char *gfe_version, const char *rtsp_url, int codecs,
               const uint8_t *key, const uint8_t *iv, int audio_mode,
               uint32_t surround, int fmt,
               int hdr, int bitrate_kbps, unsigned width, unsigned height,
               int fps) {
  SERVER_INFORMATION server;
  STREAM_CONFIGURATION config;
  CONNECTION_LISTENER_CALLBACKS listener;
  DECODER_RENDERER_CALLBACKS video;
  AUDIO_RENDERER_CALLBACKS audio;
  LiInitializeServerInformation(&server);
  LiInitializeStreamConfiguration(&config);
  LiInitializeConnectionCallbacks(&listener);
  LiInitializeVideoCallbacks(&video);
  LiInitializeAudioCallbacks(&audio);

  server.address = address;
  server.serverInfoAppVersion = version;
  server.serverInfoGfeVersion = gfe_version;
  server.rtspSessionUrl = rtsp_url;
  server.serverCodecModeSupport = codecs;
  config.width = expected_width = width;
  config.height = expected_height = height;
  config.fps = expected_fps = fps;
  config.bitrate = bitrate_kbps;
  config.packetSize = 1024;
  config.streamingRemotely = STREAM_CFG_LOCAL;
  portable_audio = audio_mode == 2;
  unsigned channels = surround & 0xffff;
  if (channels == 0 || channels > AUDIO_CONFIGURATION_MAX_CHANNEL_COUNT) return -1;
  config.audioConfiguration = MAKE_AUDIO_CONFIGURATION(channels, surround >> 16);
  expected_format = fmt;
#if defined(__linux__) && defined(M7_STATIC_PYRO)
  atomic_store_explicit(&video_started, 0, memory_order_relaxed);
#endif
  config.supportedVideoFormats = fmt;
  config.colorSpace = hdr ? COLORSPACE_REC_2020 : COLORSPACE_REC_709;
  config.colorRange = COLOR_RANGE_LIMITED;
  config.encryptionFlags = ENCFLG_ALL;
  memcpy(config.remoteInputAesKey, key, sizeof(config.remoteInputAesKey));
  memcpy(config.remoteInputAesIv, iv, sizeof(config.remoteInputAesIv));
  listener.stageStarting = start_stage;
  listener.stageFailed = fail_stage;
  listener.connectionTerminated = ml_terminated;
  video.setup = setup;
#if defined(_WIN32) || defined(__linux__) || defined(__APPLE__)
  listener.rumble = ml_motors;
  listener.rumbleTriggers = ml_triggers;
  listener.setControllerLED = ml_pad_light;
  listener.setMotionEventState = ml_motion_rate;
  listener.setAdaptiveTriggers = ml_pad_adaptive;
#endif
  video.submitDecodeUnit = submit;
  video.capabilities =
      CAPABILITY_DIRECT_SUBMIT | CAPABILITY_SLICES_PER_FRAME(1);
  if (audio_mode) {
    audio.init = audio_setup;
    audio.decodeAndPlaySample = submit_audio;
  }
  return LiStartConnection(&server, &config, &listener, &video, &audio, NULL, 0,
                           NULL, 0);
}
#if defined(_WIN32) || defined(__linux__) || defined(__APPLE__)
typedef struct {
  uint32_t buttons;
  uint8_t lt, rt;
  int16_t lx, ly, rx, ry;
} Pad;
#ifdef _WIN32
#include <xinput.h>
int ml_pad_is_foreground(void) {
  DWORD pid = 0;
  GetWindowThreadProcessId(GetForegroundWindow(), &pid);
  return pid == GetCurrentProcessId();
}
// The caller provides one Pad per XInput slot. Return a connected-slot bitmap.
_Static_assert(XUSER_MAX_COUNT == 4, "Rust XInput slot count must match");
uint32_t ml_pad_read(Pad p[XUSER_MAX_COUNT]) {
  uint32_t connected = 0;
  for (DWORD slot = 0; slot < XUSER_MAX_COUNT; ++slot) {
    XINPUT_STATE s;
    if (XInputGetState(slot, &s) != ERROR_SUCCESS) continue;
    const XINPUT_GAMEPAD *g = &s.Gamepad;
    p[slot] = (Pad){g->wButtons & 0xf3ff, g->bLeftTrigger, g->bRightTrigger,
                    g->sThumbLX,          g->sThumbLY,     g->sThumbRX,
                    g->sThumbRY};
    connected |= 1u << slot;
  }
  return connected;
}
#endif
// GameStream's player-one index is zero; its bitmap is bit zero.
enum { PLAYER_ONE = 0, PLAYER_ONE_MASK = 1 << PLAYER_ONE };
// Provider descriptors are sized by the selected transport, never the generic
// controller table. The linked PS speaker uses an aliased flag and its own owner.
static uint32_t pad_descriptor_size(int family, uint16_t caps) {
  return family == LI_CTYPE_STEAM && (caps & 0x4000)
             ? 76 : 0;
}
int ml_pad_attribute_size(uint8_t family, uint16_t caps) {
  uint16_t allowed = LI_CCAP_RUMBLE | LI_CCAP_TRIGGER_RUMBLE | LI_CCAP_TOUCHPAD |
                     LI_CCAP_ACCEL | LI_CCAP_GYRO | LI_CCAP_HAPTICS_PCM;
  if (family == LI_CTYPE_STEAM)
    allowed |= LI_CCAP_DUAL_TOUCHPAD | 0x200 | 0x400 |
               0x800 | 0x2000 | 0x1000 | 0x4000;
  if (caps & ~allowed) return -1;
  return (int)pad_descriptor_size(family, caps);
}
int ml_pad_arrive(int family, int touchpad, uint16_t output, uint64_t speaker_owner,
                  uint32_t buttons, const uint8_t* attributes, uint32_t length) {
  if (pad_descriptor_size(family, output) != length || (length && !attributes)) return -1;
  (void)speaker_owner;
  return LiSendControllerArrivalEvent(PLAYER_ONE, PLAYER_ONE_MASK, (uint8_t)family,
      (buttons ? buttons : 0xf3ff) | (touchpad ? TOUCHPAD_FLAG : 0),
      LI_CCAP_ANALOG_TRIGGERS | (touchpad ? LI_CCAP_TOUCHPAD : 0) | (output & 0x1ff));
}
int ml_pad_touch(uint8_t surface, uint8_t event, uint32_t finger, float x, float y, float pressure) {
  if (!(LiGetHostFeatureFlags() & LI_FF_CONTROLLER_TOUCH_EVENTS)) return 0;
  return LiSendControllerTouchEvent2(PLAYER_ONE, event, surface, finger, x, y, pressure);
}
int ml_pad_motion(uint8_t type, float x, float y, float z) {
  if (!(LiGetHostFeatureFlags() & LI_FF_CONTROLLER_TOUCH_EVENTS)) return 0;
  return LiSendControllerMotionEvent(PLAYER_ONE, type, x, y, z);
}
int ml_pad_battery(uint8_t state, uint8_t percent) {
  const int result = LiSendControllerBatteryEvent(PLAYER_ONE, state, percent);
  return result == LI_ERR_UNSUPPORTED ? 0 : result;
}
int ml_pad_attach_slot(uint8_t player, uint16_t mask, uint8_t family, int battery) {
  if (player >= 16) return -1;
  return LiSendControllerArrivalEvent(player, mask, family, 0xf3ff,
                                     LI_CCAP_ANALOG_TRIGGERS | (battery ? LI_CCAP_BATTERY_STATE : 0));
}
int ml_pad_slot_battery(uint8_t player, uint8_t state, uint8_t percent) {
  if (player >= 16) return -1;
  int rc = LiSendControllerBatteryEvent(player, state, percent);
  return rc == LI_ERR_UNSUPPORTED ? 0 : rc;
}
int ml_pad_send(const Pad *p, uint8_t player, uint16_t mask) {
  if (player >= 16) return -1;
  return LiSendMultiControllerEvent(player, mask, p->buttons, p->lt, p->rt,
                                    p->lx, p->ly, p->rx, p->ry);
}
#endif
