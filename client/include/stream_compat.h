#ifndef STREAM_COMPAT_H
#define STREAM_COMPAT_H
#include <stddef.h>
#include <stdint.h>
#ifdef __cplusplus
extern "C" {
#endif
enum {
  VS_RECORDS = 1,
  VS_LENGTH_PREFIXED = 2,
  VS_COMPLETE = 3,
  VS_FOUNDATION = 4,
  VS_STANDARD = 5,
  VS_HELIOS = 6
};
enum { VS_TEN_BIT = 1, VS_YUV444 = 2, VS_HDR = 4, VS_LEGACY = 8, VS_LZ4 = 16 };
enum { VS_LOST = 1, VS_RECORD_START = 2 };
enum { VS_INDEPENDENT = 1, VS_HDR_ACTIVE = 2 };
typedef struct {
  uint32_t size, flags;
} VsPacket;
typedef struct VsFrameV1 {
  uint32_t version, size, sequence, rtp, flags, critical;
  uint64_t source_us, receive_us, reassembled_us, capture_host_us;
  const uint8_t *data;
  size_t bytes;
  const VsPacket *packets;
  size_t count;
} VsFrameV1;
typedef struct VsReceiver VsReceiver;
/* Returns the framing enum or zero on mismatch. The NUL-terminated result
   contains the complete codec-specific ANNOUNCE lines including
   bitStreamFormat. Set VS_LZ4 only after verifying host support and a matching
   local decoder. Set VS_LEGACY only for a known length-prefixed host. */
uint32_t vs_pyrowave_announce(uint32_t codecs, uint32_t flags,
                              uint32_t link_mbps, uint32_t pace_mbps,
                              const uint8_t *sdp, size_t length, char *out,
                              size_t capacity);
/* One owner. Packet size includes NV, excludes RTP and any encryption header.
   VS_STANDARD accepts short-header Sunshine H.264, HEVC and AV1.
   Input is decrypted RTP. Drain the socket before passing NULL,0 to expire.
   Frames and packet maps are borrowed until the synchronous callback returns.
   Never reenter or destroy the receiver from a callback. Zero deadline means
   unknown. */
VsReceiver *vs_receiver_create(uint32_t framing, size_t packet_size,
                               int capture_timing);
typedef void (*VsFrameCallback)(void *, const VsFrameV1 *);
int vs_receiver_push(VsReceiver *, const uint8_t *, size_t, uint64_t now_us,
                     uint64_t deadline_us, VsFrameCallback, void *);
void vs_receiver_destroy(VsReceiver *);
/* Returns the validated controller slot or -1. */
int vs_controller_feedback(uint16_t type, const uint8_t *data, size_t length);
/* Input envelopes, ready to send on the controller input channel.
   Send binding immediately before PS arrival, attributes immediately after
   Steam arrival. Never use one type's 0x4000 capability for the other. */
size_t vs_controller_binding(int slot, uint64_t owner, uint8_t *out,
                             size_t capacity);
size_t vs_controller_attributes(int slot, const uint8_t *descriptor,
                                size_t length, uint8_t *out, size_t capacity);
size_t vs_controller_status(int slot, uint8_t flags, uint8_t *out,
                            size_t capacity);
/* Builds the mic control payload only. Caller supplies encoded Opus. */
size_t vs_controller_opus(int slot, uint32_t sequence, uint16_t samples,
                          const uint8_t *opus, size_t length, uint8_t *out,
                          size_t capacity);
#ifdef __cplusplus
}
#endif
#endif
