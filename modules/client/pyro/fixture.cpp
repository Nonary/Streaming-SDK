// Independent producer: pack the reference encoder's records, not decoded
// output.
#include <cstdio>
#include <cmath>
#include <cstdlib>
#include <cstring>
#include <vulkan/vulkan.h>
#include <pyrowave.h>
#include <vector>
int main(int argc, char **argv) {
  const bool moving = argc == 5 && !std::strcmp(argv[4], "motion");
  const bool diagonal = argc == 5 && !std::strcmp(argv[4], "diagonal");
  const bool detail = argc == 5 && !std::strcmp(argv[4], "detail");
  const bool swaps = argc == 5 && !std::strcmp(argv[4], "swaps");
  // Optional full-length 1440p test scene, planar YUV on stdin.
  const bool raw = argc == 6 && !std::strcmp(argv[4], "raw1440");
  if (argc != 4 && !moving && !diagonal && !detail && !raw && !swaps)
    return 2;
  int ten = atoi(argv[1]), full = atoi(argv[2]);
  const int w = diagonal || raw ? 2560 : moving || detail || swaps ? 3840 : 1280;
  const int h = diagonal || raw ? 1440 : moving || detail || swaps ? 2160 : 720;
  const unsigned budget = detail               ? 1280 * 1024
                          : moving || diagonal || raw || swaps ? 896 * 1024
                                               : 256 * 1024;
#if defined(M7_PYRO_CPU_UNORM16) && PYROWAVE_API_VERSION_MAJOR == 0
  // The current codec has no coded depth flag and accepts 8-bit CPU input.
  ten = 0;
#endif
  pyrowave_device dev{};
  if (pyrowave_create_default_device(&dev))
    return 3;
  pyrowave_encoder_create_info info{};
  info.device = dev;
  info.width = w;
  info.height = h;
  info.chroma =
      full ? PYROWAVE_CHROMA_SUBSAMPLING_444 : PYROWAVE_CHROMA_SUBSAMPLING_420;
  pyrowave_encoder enc{};
  if (pyrowave_encoder_create(&info, &enc))
    return 4;
  FILE *f = fopen(argv[3], "wb");
  if (!f)
    return 5;
  std::vector<unsigned char> planes[3];
  pyrowave_cpu_buffer b{};
  b.width = w;
  b.height = h;
#if defined(M7_PYRO_CPU_UNORM16) && PYROWAVE_API_VERSION_MAJOR == 0
  b.format = full ? PYROWAVE_CPU_BUFFER_FORMAT_YUV444P : PYROWAVE_CPU_BUFFER_FORMAT_YUV420P;
#else
  b.format = ten ? (full ? PYROWAVE_CPU_BUFFER_FORMAT_YUV444P10
                         : PYROWAVE_CPU_BUFFER_FORMAT_YUV420P10)
                 : (full ? PYROWAVE_CPU_BUFFER_FORMAT_YUV444P
                         : PYROWAVE_CPU_BUFFER_FORMAT_YUV420P);
#endif
  for (int i = 0; i < 3; ++i) {
    int width = i && !full ? w / 2 : w;
    planes[i].resize(width * (i && !full ? h / 2 : h) * (ten ? 2 : 1));
    b.data[i] = planes[i].data();
    b.plane_size_in_bytes[i] = planes[i].size();
    b.row_stride_in_bytes[i] = width * (ten ? 2 : 1);
  }
  const int count = raw ? atoi(argv[5]) : detail ? 1 : diagonal ? 24 : swaps ? 30 : 5;
  if (count < 1) return 2;
  for (int index = 0; index < count; ++index) {
    // Repeat the first five pictures with a separate lettering test.
    const bool lettering = diagonal && index >= 19;
    const int frame = lettering ? index - 19 : index;
    if (swaps) {
      // Independent triplets from the Deck's two on-time replacements
      // (attempts 413 and 97). The third image is held out for scoring.
      const double speeds[] = {1.5, 5., 12., 27., 37.}; // pixels per 10 ms
      const double speed = speeds[index/6];
      const bool shorter = (index/3)%2;
      const double timeMs = index%3 == 0 ? -(shorter ? 13.4 : 10.067)
                            : index%3 == 1 ? 0. : shorter ? 9.144 : 13.611;
      const double dx = timeMs*speed/10., dy = dx*(speed>20 ? .65 : .5);
      auto wave = [](double a, int b) {
        return std::abs(std::fmod(a+32*b, 2*b)-b)-.5*b;
      };
      for (int i=0; i<3; ++i) {
        for (size_t n=0; n<planes[i].size()/(ten ? 2 : 1); ++n) {
          double value = 128;
          if (!i) {
            int x = n%w, y = n/w;
            double u = x-dx, v = y-dy;
            value = 122 + wave(u+2*v,46) + 2*wave(2*u-v+4096,30)
                        + 3*wave(u+3*v,16) + wave(5*u+4*v,37);
            if (y>=900 && y<980 && (x%23==0 || y%17==1)) value = 234;
          }
          if (ten) ((uint16_t *)planes[i].data())[n] = uint16_t(std::round(value*4));
          else planes[i][n] = uint8_t(std::round(value));
        }
      }
    } else if (raw) {
      for (auto &plane : planes)
        if (fread(plane.data(), 1, plane.size(), stdin) != plane.size()) return 10;
    } else for (int i = 0; i < 3; i++)
      for (size_t n = 0; n < planes[i].size() / (ten ? 2 : 1); n++) {
        unsigned val = i ? 128 : 16 + ((n % w + frame * 37) % 210);
        if (detail) {
          // Exercise a dense, higher-bitrate frame beyond the Annex B limit.
          uint32_t noise = uint32_t(n + 17 * i) * 2654435761u;
          val = 64 + (((noise >> 24) ^ (noise >> 13)) & 127);
        } else if (diagonal && frame >= 13) {
          // Quarter-pixel coordinates for a 1.5 x 0.75 pan.
          const int x = 4 * int(n % w) + 512 - 6 * (frame - 13);
          const int y = 4 * int(n / w) + 512 - 3 * (frame - 13);
          auto wave = [](int a, int width) {
            return std::abs(a % (8 * width) - 4 * width) - 2 * width;
          };
          val = i ? 128
                  : 122 + (2 * wave(x + y, 48) + 2 * wave(2 * x - y + 8192, 32)
                           + 3 * wave(x + 3 * y, 16)) / 4;
        } else if (diagonal) {
          // Repeated 15 x 10 displacement, then 9 x 6 and 15 x 10.
          // A stationary color panel cuts across the scrolling texture.
          // Two longer first steps, then resume and reverse the pan.
          const int steps[] = {0, 5, 10, 13, 18, 0, 10, 13, 15, 20, 25, 30, 22};
          const int div = i && !full ? 2 : 1;
          const int u = int(n % (w / div)) * div, v = int(n / (w / div)) * div;
          const int x = u + 128 - 3 * steps[frame],
                    y = v + 128 - 2 * steps[frame];
          auto wave = [](int t, int half) {
            return std::abs(t % (2 * half) - half) - half / 2;
          };
          val = i ? 128
                  : 122 + 2 * wave(x + y, 48) + 2 * wave(2 * x - y + 2048, 32) +
                        3 * wave(x + 3 * y, 16);
          // The first pattern repeats at (32,64). For the longer
          // displacements use a second texture without that ambiguity.
          if (frame >= 5 && frame < 8 && !i)
            val = 122 + wave(x + 2 * y, 46) + 2 * wave(2 * x - y + 2048, 30) +
                  3 * wave(x + 3 * y, 16) + wave(5 * x + 4 * y, 37);
          // Thin fixed strokes over the moving texture. Leave the rest
          // of the picture to validate the requested displacement.
          if (lettering && !i && u >= 400 && u < 1168 && v >= 784 &&
              v < 1040 &&
              ((u % 23 == 0 && v % 17 < 10) || (u % 23 < 8 && v % 17 == 1)))
            val = 234;
          // Dim moving strokes should still follow a low-contrast pan.
          if (lettering && !i && u >= 1536 && u < 2048 && v >= 800 &&
              v < 992) {
            const bool stroke = (x % 27 < 2 && y % 29 < 19) ||
                                (x % 27 < 14 && y % 29 < 3);
            val = stroke ? 134 : 116 + (int(val) - 122) / 10;
          }
          // A diagonal grating on the moving texture. Travel of
          // 15 by 10 changes the stripe coordinate by five pixels.
          if (lettering && !i && u >= 320 && u < 2240 &&
              v >= 1120 && v < 1344)
            val = int(val) + ((x - y + 3072) % 3 == 0 ? 24 : -12);
          if (v >= 608 && v < 656) {
            // Simulate modest luma changes between decodes. The right
            // half varies by 2 codes and the last quarter by 10.
            val = i == 1 ? ((u / div) % 2 ? 96 : 160) : 128;
            if (!i && u >= w / 2 && frame % 2)
              val += u >= 3 * w / 4 ? 10 : 2;
          }
        } else if (moving) {
          // 8 px/frame translation, followed by a hold and a hard cut.
          int div = i && !full ? 2 : 1;
          int x = int(n % (w / div)) * div + 64 - 8 * (frame < 3 ? frame : 2);
          int ramp = std::abs((x % 64) - 32) - 16;
          val = i == 0 ? 125 + 4 * ramp : i == 1 ? 128 + ramp : 128 - ramp;
          if (frame == 4)
            val = i ? 128 : 16;
        }
        if (ten)
          ((uint16_t *)planes[i].data())[n] = uint16_t(val * 4 + (n % 3));
        else
          planes[i][n] = uint8_t(val);
      }
    pyrowave_rate_control rc{budget};
#if defined(M7_PYRO_CPU_UNORM16) && PYROWAVE_API_VERSION_MAJOR == 0
    if (pyrowave_encoder_encode_cpu_synchronous(enc, &b, &rc))
#else
    if (pyrowave_encoder_encode_cpu(enc, &b, &rc))
#endif
      return 6;
    size_t count = 0;
    if (pyrowave_encoder_compute_num_packets(enc, 1024, &count))
      return 7;
    std::vector<pyrowave_packet> pk(count);
    std::vector<uint8_t> stream(budget);
    if (pyrowave_encoder_packetize(enc, pk.data(), 1024, &count, stream.data(),
                                   stream.size()))
      return 8;
    unsigned len = 0;
    for (auto &p : pk)
      len += (unsigned)p.size;
    unsigned char be[]{static_cast<unsigned char>(len >> 24),
                       static_cast<unsigned char>(len >> 16),
                       static_cast<unsigned char>(len >> 8),
                       static_cast<unsigned char>(len)};
    if (detail && len <= 1024 * 1024)
      return 9;
    if (!detail)
      fwrite(be, sizeof(be), 1, f);
    for (auto &p : pk)
      fwrite(stream.data() + p.offset, 1, p.size, f);
  }
  fclose(f);
  pyrowave_encoder_destroy(enc);
  pyrowave_device_destroy(dev);
  return 0;
}
