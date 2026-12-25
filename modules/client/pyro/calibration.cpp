// Benchmark the same parser, Vulkan decoder and planar readback as playback.
// Encoding is setup only; its duration is never included in the result.
#include "renderer.h"
#include <vulkan/vulkan.h>
#include <pyrowave.h>
#include <algorithm>
#include <chrono>
#include <cstdint>
#include <memory>
#include <vector>
#ifdef _WIN32
#include <dxgi1_6.h>
#include <wrl/client.h>
#define EXPORT __declspec(dllexport)
#else
#define EXPORT
#endif

extern "C" EXPORT int m7_pyro_hdr_active_v1() {
#ifdef _WIN32
  // The viewer is centered on SDL's default (primary) display. Do not infer
  // HDR from 10-bit codec support or count a secondary display as the target.
  using Microsoft::WRL::ComPtr;
  ComPtr<IDXGIFactory1> factory;
  if (FAILED(CreateDXGIFactory1(IID_PPV_ARGS(factory.GetAddressOf()))))
    return 0;
  const auto monitor = MonitorFromPoint(POINT{0, 0}, MONITOR_DEFAULTTOPRIMARY);
  for (UINT i = 0;; ++i) {
    ComPtr<IDXGIAdapter1> adapter;
    if (FAILED(factory->EnumAdapters1(i, adapter.GetAddressOf()))) break;
    for (UINT j = 0;; ++j) {
      ComPtr<IDXGIOutput> output;
      if (FAILED(adapter->EnumOutputs(j, output.GetAddressOf()))) break;
      DXGI_OUTPUT_DESC desc{};
      if (FAILED(output->GetDesc(&desc)) || desc.Monitor != monitor) continue;
      ComPtr<IDXGIOutput6> hdr;
      DXGI_OUTPUT_DESC1 state{};
      return SUCCEEDED(output.As(&hdr)) && SUCCEEDED(hdr->GetDesc1(&state)) &&
             state.BitsPerColor >= 10 && state.ColorSpace == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020;
    }
  }
#endif
  return 0;
}

namespace {
struct Producer {
  pyrowave_device device{};
  pyrowave_encoder encoder{};
  ~Producer() {
    if (encoder) pyrowave_encoder_destroy(encoder);
    if (device) pyrowave_device_destroy(device);
  }
};

// Seeded detail across multiple spatial frequencies keeps the codec busy at
// the requested image budget (solid-color or encoded-zero frames do not).
uint16_t sample(uint32_t &state, unsigned x, unsigned y, bool ten) {
  state ^= state << 13;
  state ^= state >> 17;
  state ^= state << 5;
  const unsigned value = 64 + ((x * 3 + y * 5) & 255) +
      (((x / 16 + y / 24) & 1) * 192) + (state & 255);
  return uint16_t(ten ? value : value / 4);
}
} // namespace

extern "C" EXPORT int m7_pyro_measure_v1(int fmt, int w, int h, int fps,
                                          int image_kbps, int (*stopped)(void *),
                                          void *context, double *p99_seconds) {
  try {
    if ((fmt != 0x10000 && fmt != 0x20000 && fmt != 0x40000 && fmt != 0x80000) ||
        w < 1280 || w > 3840 || h < 720 || h > 2160 || w % 2 || h % 2 ||
        fps < 10 || fps > 500 || image_kbps < 5000 || image_kbps > 3000000 ||
        !stopped || !p99_seconds || stopped(context)) return -1;
    const size_t budget = size_t(image_kbps) * 125 / fps;
    if (budget > 1024 * 1024 - 1024) return -1;
    const bool ten = !!(fmt & 0xc0000), full = !!(fmt & 0xa0000);
#if defined(M7_PYRO_CPU_UNORM16) && PYROWAVE_API_VERSION_MAJOR == 0
    // The legacy CPU encoder accepts only 8-bit sources. The codec itself
    // has no depth flag. Benchmark the requested 16-bit output ABI below.
    const bool input_ten = false;
#else
    const bool input_ten = ten;
#endif
    const size_t y_bytes = size_t(w) * h * (input_ten ? 2 : 1);
    const size_t uv_bytes = full ? y_bytes : y_bytes / 4;
    const size_t bytes = y_bytes + 2 * uv_bytes;
    std::vector<uint8_t> stream;
    {
      Producer p;
      if (pyrowave_create_default_device(&p.device) != PYROWAVE_SUCCESS) return -1;
      pyrowave_encoder_create_info info{};
      info.device = p.device;
      info.width = w;
      info.height = h;
      info.chroma = full ? PYROWAVE_CHROMA_SUBSAMPLING_444 : PYROWAVE_CHROMA_SUBSAMPLING_420;
      if (pyrowave_encoder_create(&info, &p.encoder) != PYROWAVE_SUCCESS) return -1;
      // Allocate aligned storage regardless of source bit depth.
      std::vector<uint16_t> storage((bytes + 1) / 2);
      auto *data = reinterpret_cast<uint8_t *>(storage.data());
      pyrowave_cpu_buffer input{};
      input.width = w;
      input.height = h;
#if !defined(M7_PYRO_CPU_UNORM16) || PYROWAVE_API_VERSION_MAJOR != 0
      input.format = input_ten ? (full ? PYROWAVE_CPU_BUFFER_FORMAT_YUV444P10 : PYROWAVE_CPU_BUFFER_FORMAT_YUV420P10)
                         : (full ? PYROWAVE_CPU_BUFFER_FORMAT_YUV444P : PYROWAVE_CPU_BUFFER_FORMAT_YUV420P);
#else
      input.format = full ? PYROWAVE_CPU_BUFFER_FORMAT_YUV444P : PYROWAVE_CPU_BUFFER_FORMAT_YUV420P;
#endif
      uint32_t state = 0xf465b21u;
      for (int plane = 0; plane < 3; ++plane) {
        const int width = plane && !full ? w / 2 : w;
        const int height = plane && !full ? h / 2 : h;
        auto *dst = data + (plane ? y_bytes + (plane - 1) * uv_bytes : 0);
        input.data[plane] = dst;
        input.plane_size_in_bytes[plane] = plane ? uv_bytes : y_bytes;
        input.row_stride_in_bytes[plane] = width * (input_ten ? 2 : 1);
        for (int y = 0; y < height; ++y) {
          if (stopped(context)) return -1;
          for (int x = 0; x < width; ++x) {
            const auto value = sample(state, x, y, input_ten);
            const auto index = y * width + x;
            if (input_ten) reinterpret_cast<uint16_t *>(dst)[index] = value;
            else dst[index] = uint8_t(value);
          }
        }
      }
      pyrowave_rate_control control{budget};
#if defined(M7_PYRO_CPU_UNORM16) && PYROWAVE_API_VERSION_MAJOR == 0
      const auto encoded = pyrowave_encoder_encode_cpu_synchronous(p.encoder, &input, &control);
#else
      const auto encoded = pyrowave_encoder_encode_cpu(p.encoder, &input, &control);
#endif
      if (encoded != PYROWAVE_SUCCESS || stopped(context)) return -1;
      constexpr size_t shard = 1024 - 16;
      size_t count = 0;
      if (pyrowave_encoder_compute_num_packets(p.encoder, shard, &count) != PYROWAVE_SUCCESS ||
          !count || count > 4096) return -1;
      std::vector<pyrowave_packet> packets(count);
      std::vector<uint8_t> output(1024 * 1024);
      if (pyrowave_encoder_packetize(p.encoder, packets.data(), shard, &count,
                                     output.data(), output.size()) != PYROWAVE_SUCCESS ||
          count > packets.size()) return -1;
      for (size_t i = 0; i < count; ++i) {
        const auto &packet = packets[i];
        if (packet.offset > output.size() || packet.size > output.size() - packet.offset ||
            packet.size > output.size() - stream.size()) return -1;
        stream.insert(stream.end(), output.data() + packet.offset,
                      output.data() + packet.offset + packet.size);
      }
    }
    // Reject materially undersized or oversized workloads rather than claiming
    // to have tested a higher (or different) coded rate. Small deviations from
    // the per-frame target are inherent to rate control and packetization.
    if (stream.size() * 10 < budget * 8 || stream.size() * 10 > budget * 11 ||
        stopped(context)) return -1;
    std::unique_ptr<Provider, decltype(&m7_pyro_close)> decoder(
        m7_pyro_open_v2(fmt, w, h), &m7_pyro_close);
    if (!decoder) return -1;
    using Clock = std::chrono::steady_clock;
    const size_t decoded_bytes = bytes / (input_ten ? 2 : 1) * (ten ? 2 : 1);
    std::vector<uint8_t> planes(decoded_bytes);
    const int samples = std::clamp(fps, 120, 500);
    std::vector<double> times;
    times.reserve(samples);
    for (int i = -12; i < samples; ++i) {
      if (stopped(context)) return -1;
      const auto start = Clock::now();
      if (m7_pyro_decode(decoder.get(), stream.data(), stream.size(), planes.data(), planes.size()) != int(decoded_bytes))
        return -1;
      if (i >= 0) times.push_back(std::chrono::duration<double>(Clock::now() - start).count());
    }
    if (stopped(context)) return -1;
    const auto rank = times.begin() + (samples * 99 + 99) / 100 - 1;
    std::nth_element(times.begin(), rank, times.end());
    *p99_seconds = *rank;
    return 0;
  } catch (...) {
    return -1;
  }
}
