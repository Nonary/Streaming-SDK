// Exercise the provider ABI with the independent encoder in fixture.cpp. No
// window, pairing, or decoder internals needed. Arguments: TEN FULL FIXTURE.
#include "renderer.h"
#include <algorithm>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <fstream>
#include <memory>
#include <vector>

static void check(bool ok, const char *what, Provider *p = nullptr) {
  if (!ok) {
    std::fprintf(stderr, "%s: %s\n", what, p ? m7_pyro_last_failure(p) : "");
    std::exit(1);
  }
}

int main(int argc, char **argv) {
  if (argc != 4)
    return 2;
  const bool ten = std::atoi(argv[1]) != 0, full = std::atoi(argv[2]) != 0;
  const int profile = 0x10000 << (2 * ten + full);
  constexpr int w = 1280, h = 720;
  check(!m7_pyro_open_v2(0x30000, w, h), "accepted ambiguous profile");
  check(!m7_pyro_open_v2(0x10000, w + 1, h), "accepted odd 4:2:0 width");
  check(!m7_pyro_open_v2(profile, 8192, 8192), "accepted oversized image");
  std::unique_ptr<Provider, decltype(&m7_pyro_close)> session(
      m7_pyro_open_v2(profile, w, h), m7_pyro_close);
  auto *p = session.get();
  check(p != nullptr, "could not open renderer");
  const int bytes = (ten ? 2 : 1) * (w * h + 2 * (w * h / (full ? 1 : 4)));
  std::vector<uint8_t> pixels(bytes + 16, 0xbd);
  std::ifstream input(argv[3], std::ios::binary);
  for (int n = 0; n < 5; ++n) {
    uint8_t prefix[4];
    check(bool(input.read(reinterpret_cast<char *>(prefix), 4)),
          "missing fixture length");
    const uint32_t length = uint32_t(prefix[0]) << 24 |
                            uint32_t(prefix[1]) << 16 |
                            uint32_t(prefix[2]) << 8 | prefix[3];
    check(length > 12 && length <= 1024 * 1024, "bad fixture length");
    std::vector<uint8_t> wire(length);
    check(bool(input.read(reinterpret_cast<char *>(wire.data()), length)),
          "truncated fixture");
    check(m7_pyro_decode(p, wire.data(), length, pixels.data(), bytes - 1) ==
              -1,
          "short output not rejected", p);
    check(m7_pyro_decode(p, wire.data(), length, pixels.data(), bytes) == bytes,
          "unmapped fixture decode", p);
    const auto pristine = pixels;
    const size_t luma = size_t(w) * h * (ten ? 2 : 1);
    const size_t chroma = luma / (full ? 1 : 4);
    std::vector<uint8_t> y(luma + 16, 0xbd), u(chroma + 16, 0xbd), v(chroma + 16, 0xbd);
    M7PyroPlanes dst{{y.data(), u.data(), v.data()}, {luma, chroma, chroma - 1}};
    const M7PyroPacket packet{length, M7_PYRO_RECORD_START};
    auto decodePlanes = [&]() {
      return m7_pyro_decode_planes(p, wire.data(), length, &packet, 1, 1, &dst);
    };
    check(decodePlanes() == -1, "short chroma plane not rejected", p);
    dst.size[2] = chroma;
    check(decodePlanes() == bytes, "separate plane decode", p);
    size_t offset = 0;
    for (const auto *plane : {&y, &u, &v}) {
      check(std::equal(plane->begin(), plane->end() - 16, pristine.begin() + offset),
            "separate plane pixels differ", p);
      check(std::all_of(plane->end() - 16, plane->end(), [](uint8_t b) { return b == 0xbd; }),
            "wrote past separate plane", p);
      offset += plane->size() - 16;
    }
    // Compare samples in every plane with the encoder's moving ramp and gray
    // chroma, allowing for lossy reconstruction (not bit-exact across GPUs).
    for (int i = 0; i < bytes / (ten ? 2 : 1); i += 157) {
      int code =
          ten ? pixels[2 * i] | (int(pixels[2 * i + 1]) << 8) : pixels[i];
      int expected = i < w * h ? 16 + ((i % w + n * 37) % 210) : 128;
      check(code <= (ten ? 1023 : 255) &&
                std::abs((ten ? code / 4 : code) - expected) <= 12,
            "incorrect sample range, plane offset, or frame identity", p);
    }
    // Replace the tail of the final detail record by a missing packet. It is
    // decodable only if the loss is outside the announced critical prefix.
    auto damaged = wire;
    std::fill(damaged.end() - 4, damaged.end(), 0);
    M7PyroPacket map[] = {{length - 4, M7_PYRO_RECORD_START},
                          {4, M7_PYRO_LOST}};
    auto mapped = [&](uint32_t critical) {
      return m7_pyro_decode_v2(p, damaged.data(), length, map, 2, critical,
                               pixels.data(), bytes);
    };
    check(mapped(1) == bytes, "lost detail should decode", p);
    check(mapped(2) == M7_PYRO_SKIP_FRAME && *m7_pyro_last_failure(p),
          "critical loss should skip", p);
    map[1].size++;
    check(mapped(1) == M7_PYRO_SKIP_FRAME, "oversized packet map should skip",
          p);
    const M7PyroPacket whole{length, M7_PYRO_RECORD_START};
    check(m7_pyro_decode_v2(p, wire.data(), length, &whole, 1, 1, pixels.data(),
                            bytes) == bytes,
          "complete mapped frame after loss", p);
    check(pixels == pristine && !*m7_pyro_last_failure(p),
          "stale pixels or error after recovery", p);
    check(std::all_of(pixels.begin() + bytes, pixels.end(),
                      [](uint8_t v) { return v == 0xbd; }),
          "wrote past output");
  }
  std::printf(
      "Passed 5 frames: %s-bit %s, complete, partial, skip and recovery\n",
      ten ? "10" : "8", full ? "4:4:4" : "4:2:0");
}
