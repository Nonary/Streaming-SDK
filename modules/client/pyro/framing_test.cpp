// Reproduce the live parser error using the actual Moonlight 7 packet adapter.
#include "framing.h"
#include <cassert>

static void word(std::vector<uint8_t> &frame, uint32_t value) {
  for (int shift = 0; shift < 32; shift += 8)
    frame.push_back(uint8_t(value >> shift));
}

static void block(std::vector<uint8_t> &frame, uint32_t index, uint32_t words) {
  word(frame, 0x10000001u | (words << 16));  // Frame tag 1.
  word(frame, index << 8);
  for (uint32_t i = 2; i < words; ++i)
    word(frame, 0x5a5a5a5a);
}

int main() {
  const PyroWaveFraming::StreamGeometry geometry{1280, 720, false};
  const uint32_t detail = PyroWaveFraming::coarseBlockCount(geometry);
  std::vector<uint8_t> data;
  word(data, 0x90000000u | (719u << 14) | 1279u);
  word(data, 3); // Three blocks: coarse, lost detail, surviving detail.
  block(data, 0, 4);
  data.resize(data.size() + 32); // Missing packet placeholder, not a block.
  block(data, detail + 1, 2);

  M7PyroPacket packets[] = {
      {24, M7_PYRO_RECORD_START}, {32, M7_PYRO_LOST}, {8, M7_PYRO_RECORD_START}};
  PyroWaveFraming::Frame frame;
  std::vector<PyroWaveFraming::Segment> segments;
  std::string error;
  const auto parse = [&](const M7PyroPacket *map, size_t count, uint32_t critical) {
    return m7_parse_pyro_frame(data.data(), data.size(), map, count, critical,
                              geometry, segments, frame, error);
  };
  assert(!parse(nullptr, 0, 0));
  assert(error == "block record from another frame");
  assert(parse(packets, 3, 1));
  assert(frame.partial && frame.coarseLevelIntact && frame.blockRecords == 2);
  assert(frame.spans.size() == 2 && frame.spans[1].offset == 56);

  assert(parse(packets, 3, 2) && !frame.coarseLevelIntact);
  assert(!parse(packets, 3, 4));
  assert(!parse(packets, 2, 1)); // Map must tile the frame.
  data[59] ^= 0x10; // A real mismatched tag on the packet that arrived.
  assert(!parse(packets, 3, 1) && error == "block record from another frame");
}
