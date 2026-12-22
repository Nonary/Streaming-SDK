#include "renderer.h"
#include "framing.h"
#include <vulkan/vulkan.h>

#include <pyrowave.h> // requires Vulkan types

#include <cstring>
#include <memory>

namespace {
// Match the Rust Mode and access-unit allocation limits, including at the DLL
// boundary where callers need not have gone through the Rust validators.
#ifdef M7_PYRO_VULKAN
constexpr size_t max_wire = M7_PYRO_MAX_PACKETS * 1024u;
#else
constexpr size_t max_wire = 1024 * 1024;
#endif

struct Picture {
  PyroWaveFraming::StreamGeometry geometry;
  bool ten_bit;

  bool supported() const {
    const auto [w, h, full] = geometry;
    return w >= 256 && w <= 8192 && h >= 256 && h <= 8192 &&
           w * h <= 3840 * 2160 && (full || ((w | h) & 1) == 0);
  }

  pyrowave_cpu_buffer layout() const {
    const auto [w, h, full] = geometry;
    pyrowave_cpu_buffer result{};
    result.width = w;
    result.height = h;
    result.format = full ? PYROWAVE_CPU_BUFFER_FORMAT_YUV444P
                         : PYROWAVE_CPU_BUFFER_FORMAT_YUV420P;
    if (ten_bit) {
#ifdef M7_PYRO_CPU_UNORM16
      result.format = full ? PYROWAVE_CPU_BUFFER_FORMAT_YUV444P16
                           : PYROWAVE_CPU_BUFFER_FORMAT_YUV420P16;
#else
      result.format = full ? PYROWAVE_CPU_BUFFER_FORMAT_YUV444P10
                           : PYROWAVE_CPU_BUFFER_FORMAT_YUV420P10;
#endif
    }
    for (int i = 0; i != 3; ++i) {
      const int divisor = i && !full ? 2 : 1;
      const size_t pitch = (w / divisor) * (ten_bit ? 2 : 1);
      result.row_stride_in_bytes[i] = pitch;
      result.plane_size_in_bytes[i] = pitch * (h / divisor);
    }
    return result;
  }
};

#ifdef M7_PYRO_CPU_UNORM16
// Map native-endian R16 UNORM to right-aligned 10-bit codes. The ABI gives us
// a byte buffer, not a uint16_t array with an alignment guarantee.
void pack_ten_bit(uint8_t *dst, size_t bytes) {
  for (size_t i = 0; i < bytes; i += 2) {
    uint16_t value;
    std::memcpy(&value, dst + i, sizeof(value));
    value = static_cast<uint16_t>((value * 1023u + 32767u) / 65535u);
    std::memcpy(dst + i, &value, sizeof(value));
  }
}
#endif
} // namespace

struct Provider {
  explicit Provider(Picture spec) : picture(spec) {}
  Provider(const Provider &) = delete;
  Provider &operator=(const Provider &) = delete;
  ~Provider() {
    if (decoder)
      pyrowave_decoder_destroy(decoder);
    if (device)
      pyrowave_device_destroy(device);
  }

  bool start() {
    if (!device && pyrowave_create_default_device(&device) != PYROWAVE_SUCCESS)
      return false;
    pyrowave_decoder_create_info info{};
    info.device = device;
    info.width = picture.geometry.width;
    info.height = picture.geometry.height;
    info.chroma = picture.geometry.chroma444 ? PYROWAVE_CHROMA_SUBSAMPLING_444
                                             : PYROWAVE_CHROMA_SUBSAMPLING_420;
    info.fragment_path = pyrowave_decoder_device_prefers_fragment_path(device);
    return pyrowave_decoder_create(&info, &decoder) == PYROWAVE_SUCCESS;
  }

  int fail(const char *why, int status = -1) {
    failure = why;
    return status;
  }

  int render(const uint8_t *wire, size_t length, const M7PyroPacket *map,
             size_t count, uint32_t critical, uint8_t *pixels,
             size_t capacity, const M7PyroPlanes *separate = nullptr) {
    failure = "";
    auto planes = picture.layout();
    const auto &size = planes.plane_size_in_bytes;
    const size_t bytes = size[0] + size[1] + size[2];
    if (separate) {
      for (int i = 0; i < 3; ++i) {
        if (!separate->data[i] || size[i] > separate->size[i])
          return fail("output cannot hold the negotiated plane");
        planes.data[i] = separate->data[i];
      }
    } else {
      if (!pixels || bytes > capacity)
        return fail("output cannot hold the negotiated planes");
      planes.data[0] = pixels;
      planes.data[1] = pixels + size[0];
      planes.data[2] = pixels + size[0] + size[1];
    }
    if (int status = prepare(wire, length, map, count, critical))
      return status;
    if (pyrowave_decoder_decode_cpu_buffer_synchronous(decoder, &planes) !=
        PYROWAVE_SUCCESS)
      return fail("Vulkan plane readback failed");
#ifdef M7_PYRO_CPU_UNORM16
    if (picture.ten_bit)
      for (int i = 0; i < 3; ++i)
        pack_ten_bit(static_cast<uint8_t *>(planes.data[i]), size[i]);
#endif
    return static_cast<int>(bytes);
  }

  int prepare(const uint8_t *wire, size_t length, const M7PyroPacket *map,
              size_t count, uint32_t critical) {
    failure = "";
    if (!wire || !length || length > max_wire)
      return fail("invalid access-unit size", M7_PYRO_SKIP_FRAME);

    if (!m7_parse_pyro_frame(wire, length, map, count, critical,
                             picture.geometry, segments, records, parse_error))
      return fail(parse_error.c_str(), M7_PYRO_SKIP_FRAME);
    if (!records.coarseLevelIntact)
      return fail("coarsest wavelet level was lost", M7_PYRO_SKIP_FRAME);

    // A prior unit may have failed after queuing only some of its spans. No
    // packet, or sequence number, is carried from that attempt into this one.
    pyrowave_decoder_clear(decoder);
    for (const auto &span : records.spans) {
      // Compression isn't negotiated; only wire-backed spans may be submitted.
      if (span.expanded || span.offset > length ||
          span.size > length - span.offset)
        return fail("unexpected record range", M7_PYRO_SKIP_FRAME);
      const auto rc =
          pyrowave_decoder_push_packet(decoder, wire + span.offset, span.size);
      if (rc != PYROWAVE_SUCCESS)
        return fail("codec rejected a record",
                    rc == PYROWAVE_ERROR_INVALID_ARGUMENT ? M7_PYRO_SKIP_FRAME
                                                          : -1);
    }
    // The framing layer checked the host's critical prefix. Do not impose a
    // second minimum-detail ratio on a partial frame that passed that check.
    const bool ready = records.partial
                           ? pyrowave_decoder_decode_is_ready_with_sideband(
                                 decoder, true, 0, 0.f, nullptr, 0)
                           : pyrowave_decoder_decode_is_ready(decoder, false);
    if (!ready)
      return fail("record set is not decodable", M7_PYRO_SKIP_FRAME);

    return 0;
  }

  const Picture picture;
  pyrowave_device device{};
  pyrowave_decoder decoder{};
  // Reuse parser storage across access units.
  std::vector<PyroWaveFraming::Segment> segments;
  PyroWaveFraming::Frame records;
  std::string parse_error;
  const char *failure = "";
};

extern "C" Provider *m7_pyro_open_v2(int profile, int width, int height) {
  switch (profile) {
  case 0x10000:
  case 0x20000:
  case 0x40000:
  case 0x80000:
    break;
  default:
    return nullptr;
  }
  const Picture spec{{width, height, profile == 0x20000 || profile == 0x80000},
                     profile >= 0x40000};
  if (!spec.supported())
    return nullptr;
  try {
    auto session = std::make_unique<Provider>(spec);
    return session->start() ? session.release() : nullptr;
  } catch (...) {
    return nullptr;
  }
}

extern "C" void m7_pyro_close(Provider *session) { delete session; }

extern "C" const char *m7_pyro_last_failure(Provider *session) {
  return session ? session->failure : "no PyroWave session";
}

extern "C" int m7_pyro_decode_planes(Provider *session, const uint8_t *wire,
                                     size_t length, const M7PyroPacket *map,
                                     size_t count, uint32_t critical,
                                     const M7PyroPlanes *planes) {
  if (!session || !planes)
    return -1;
  try {
    return session->render(wire, length, map, count, critical, nullptr, 0, planes);
  } catch (...) {
    return session->fail("exception while decoding access unit");
  }
}

extern "C" int m7_pyro_decode_v2(Provider *session, const uint8_t *wire,
                                 size_t length, const M7PyroPacket *map,
                                 size_t count, uint32_t critical,
                                 uint8_t *pixels, size_t capacity) {
  if (!session)
    return -1;
  try {
    return session->render(wire, length, map, count, critical, pixels,
                           capacity);
  } catch (...) {
    return session->fail("exception while decoding access unit");
  }
}

extern "C" int m7_pyro_decode(Provider *session, const uint8_t *wire,
                              size_t length, uint8_t *pixels, size_t capacity) {
  return m7_pyro_decode_v2(session, wire, length, nullptr, 0, 0, pixels,
                           capacity);
}

#ifdef M7_PYRO_VULKAN
#include "shared.h"

Provider *m7_shared_open(const pyrowave_device_create_info &info, int width,
                         int height, bool full, bool ten, bool asyncDecode) {
  const Picture picture{{width, height, full}, ten};
  if (!picture.supported())
    return nullptr;
  auto session = std::make_unique<Provider>(picture);
  if (pyrowave_create_device(&info, &session->device) != PYROWAVE_SUCCESS ||
      !session->start())
    return nullptr;
  // Even with an explicit command buffer, the codec retires its temporary
  // resources on the selected queue at the next frame-context boundary.
  if (asyncDecode &&
      (pyrowave_decoder_device_prefers_fragment_path(session->device) ||
       pyrowave_device_set_queue_type(session->device, VK_QUEUE_COMPUTE_BIT) !=
           PYROWAVE_SUCCESS))
    return nullptr;
  pyrowave_decoder_set_output_view_cache(session->decoder, true);
  return session.release();
}

int m7_shared_decode(Provider *p, const uint8_t *wire, size_t length,
                     const M7PyroPacket *map, size_t count, uint32_t critical,
                     VkCommandBuffer cmd, const pyrowave_gpu_buffers &buffers) {
  if (int status = p->prepare(wire, length, map, count, critical))
    return status;
  pyrowave_device_set_command_buffer(p->device, cmd);
  const auto result = pyrowave_decoder_decode_gpu_buffer(p->decoder, nullptr,
                                                         nullptr, &buffers);
  pyrowave_device_set_command_buffer(p->device, VK_NULL_HANDLE);
  return result == PYROWAVE_SUCCESS ? 1 : p->fail("Vulkan plane decode failed");
}
#endif
