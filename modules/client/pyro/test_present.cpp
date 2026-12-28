// Exercise the production decoder, barriers and draw. Only this test reads back
// the RGB10 target, after the timed loop, for comparison to the planar ABI.
#include "present.cpp"
#include <chrono>
#include <cmath>
#include <fstream>
#include <iterator>

// Frame 5749 had a 114 us clock bracket with 18.535 ms still available.
// Exercise the actual WSI request builder without committing a surface.
static void clockRetryTest() {
  const auto calibrate = vkGetCalibratedTimestampsKHR;
  const auto present = vkQueuePresentKHR;
  static uint64_t us, requested;
  static unsigned reads, submissions;
  static bool alwaysSlow;
  vkGetCalibratedTimestampsKHR = [](VkDevice, uint32_t,
      const VkCalibratedTimestampInfoKHR *, uint64_t *now, uint64_t *error) {
    unsigned duration = !reads++ || alwaysSlow ? 114 : 2;
    *now = (us + duration/2) * 1000;
    *error = 200;
    us += duration;
    return VK_SUCCESS;
  };
  vkQueuePresentKHR = [](VkQueue, const VkPresentInfoKHR *info) {
    const auto *times = static_cast<const VkPresentTimingsInfoEXT *>(info->pNext);
    requested = times ? times->pTimingInfos->targetTime : 0;
    ++submissions;
    return VK_SUCCESS;
  };
  PresentTiming timing;
  timing.available = true;
  for (bool fail : {false, true}) {
    alwaysSlow = fail;
    reads = submissions = 0;
    us = 96870790;
    const uint64_t deadline = fail ? us + 219 : 96889439;
    uint64_t lead = 0, stamp = 0;
    VkPresentInfoKHR info{VK_STRUCTURE_TYPE_PRESENT_INFO_KHR};
    VK(timing.present(nullptr, nullptr, info, lead, deadline, [] { return us; }, &stamp));
    require(reads == 2 && submissions == 1 && timing.retries == 1,
            "clock calibration must not duplicate a present");
    require(fail ? !requested && stamp >= deadline && !std::strcmp(timing.status, "clock_bracket")
                 : requested == deadline * 1000 && stamp == 96870906 && timing.sampleStart == 96870904,
            "clock retry changed the target or accepted an invalid calibration");
  }
  // A stale deadline or one crossed during calibration must still carry
  // an explicit swapchain timestamp. Zero delegates phase choice to WSI.
  alwaysSlow = false;
  for (uint64_t deadline : {0u, 9900u, 10001u, 11000u}) {
    us = 10000;
    reads = 1; // one good 2 us calibration, centered at 10001
    submissions = 0;
    uint64_t lead = 0, stamp = 0;
    VkPresentInfoKHR info{VK_STRUCTURE_TYPE_PRESENT_INFO_KHR};
    VK(timing.present(nullptr, nullptr, info, lead, deadline, [] { return us; }, &stamp));
    const bool late = deadline <= stamp;
    require(submissions == 1 && reads == 2 && stamp == 10002 && !info.pNext &&
                requested == (late ? 10001 : deadline) * 1000 &&
                lead == (late ? 0 : deadline - 10001) &&
                !std::strcmp(timing.status, late ? "asap" : "timed"),
            "timed FIFO must request the next repaint for expired targets");
  }
  VkPresentInfoKHR ordinary{VK_STRUCTURE_TYPE_PRESENT_INFO_KHR};
  uint64_t lead = 0;
  VK(timing.present(nullptr, nullptr, ordinary, lead, 0, nullptr, nullptr));
  require(!requested && reads == 2, "untimed presents must not acquire a target");
  vkGetCalibratedTimestampsKHR = calibrate;
  vkQueuePresentKHR = present;
}

// Inspect the actual Vulkan submissions without requiring an AMD device.
static void decodeQueueTest() {
  std::vector<VkQueueFamilyProperties> families(3);
  for (auto &f : families) {
    f.queueCount = 1;
    f.queueFlags = VK_QUEUE_COMPUTE_BIT;
    f.timestampValidBits = 64;
  }
  families[0].queueFlags |= VK_QUEUE_GRAPHICS_BIT;
  families[1].timestampValidBits = 32;
  require(decodeFamily("1", 0x1002, true, families, 0) == 2 &&
              !decodeFamily(nullptr, 0x1002, true, families, 0) &&
              !decodeFamily("0", 0x1002, true, families, 0) &&
              !decodeFamily("1", 0x10de, true, families, 0) &&
              !decodeFamily("1", 0x1002, false, families, 0), "decode family selection");
  families[2].queueCount = 0;
  require(!decodeFamily("1", 0x1002, true, families, 0), "incompatible timestamp width");

  const auto reset = vkResetFences;
  const auto submit = vkQueueSubmit;
  struct Call {
    VkQueue queue;
    VkFence fence;
    VkSemaphore signal, waits[2];
    VkPipelineStageFlags stages[2];
    unsigned count;
  };
  static std::vector<Call> calls;
  vkResetFences = [](VkDevice, uint32_t, const VkFence *) { return VK_SUCCESS; };
  vkQueueSubmit = [](VkQueue queue, uint32_t n, const VkSubmitInfo *s, VkFence fence) {
    require(n == 1 && s->signalSemaphoreCount <= 1 && s->waitSemaphoreCount <= 2,
            "invalid queue submission");
    Call c{queue, fence};
    c.count = s->waitSemaphoreCount;
    if (s->signalSemaphoreCount) c.signal = *s->pSignalSemaphores;
    for (unsigned i = 0; i < c.count; ++i) {
      c.waits[i] = s->pWaitSemaphores[i];
      c.stages[i] = s->pWaitDstStageMask[i];
    }
    calls.push_back(c);
    return VK_SUCCESS;
  };
  M7Display d;
  d.queue = VkQueue(1);
  d.window = reinterpret_cast<SDL_Window *>(&d);
  d.playout = true;
  Slot &s = d.slots[0];
  s.fence = VkFence(1);
  s.decoded = VkFence(2);
  s.acquired = VkSemaphore(1);
  s.planesReady = VkSemaphore(2);
  s.historyDone = VkSemaphore(3);
  Image image;
  image.ready = VkSemaphore(4);
  for (bool dedicated : {false, true}) {
    d.compute = dedicated ? VkQueue(2) : VK_NULL_HANDLE;
    for (bool history : {false, true}) {
      calls.clear();
      d.historyRead = history;
      d.submitDecode(s);
      d.queueDraw(s, image, false);
      d.queueDraw(s, image, true); // A later projection reuses the decoded image.
      const bool release = dedicated && history;
      require(calls.size() == 3u + release && !s.decodePending, "decode submission count");
      if (release)
        require(calls[0].queue == d.queue && calls[0].signal == s.historyDone,
                "previous history read was not retired");
      const auto &decode = calls[release];
      require(decode.queue == (dedicated ? d.compute : d.queue) && decode.fence == s.decoded &&
                  decode.count == release && (!release || (decode.waits[0] == s.historyDone &&
                  decode.stages[0] == VK_PIPELINE_STAGE_ALL_COMMANDS_BIT)) &&
                  decode.signal == (dedicated ? s.planesReady : VK_NULL_HANDLE), "decode dependency");
      const auto &draw = calls[release + 1];
      require(draw.queue == d.queue && draw.fence == s.fence && draw.count == 1u + dedicated &&
                  (!dedicated || (draw.waits[0] == s.planesReady &&
                   draw.stages[0] == VK_PIPELINE_STAGE_ALL_COMMANDS_BIT)) &&
                  draw.waits[dedicated] == s.acquired && draw.signal == image.ready &&
                  draw.stages[dedicated] == VK_PIPELINE_STAGE_COLOR_ATTACHMENT_OUTPUT_BIT,
              "draw must wait for decode and WSI");
      const auto &copy = calls.back();
      require(copy.count == 1 && copy.waits[0] == s.acquired &&
                  copy.stages[0] == VK_PIPELINE_STAGE_TRANSFER_BIT,
              "projection waited on a consumed signal");
    }
  }
  vkResetFences = reset;
  vkQueueSubmit = submit;
}

// Exercise the overlap gate without requiring two Vulkan queue families.
static void overlapTest() {
  M7Display d;
  d.playout = true;
  d.timedFifo = true;
  d.queue = reinterpret_cast<VkQueue>(&d.slots[0]);
  require(!m7_display_can_overlap_decode(&d), "missing compute queue");
  d.compute = d.queue;
  require(!m7_display_can_overlap_decode(&d), "graphics owns the same queue");
  d.compute = reinterpret_cast<VkQueue>(&d.slots[1]);
  require(m7_display_can_overlap_decode(&d), "separate compute queue unavailable");
  d.historyRead = true;
  require(!m7_display_can_overlap_decode(&d), "history release uses graphics");
  d.historyRead = false;
  d.slots[d.current].decodePending = true;
  require(!m7_display_can_overlap_decode(&d), "overwriting an undrawn picture");
  d.slots[d.current].decodePending = false;
  d.input = M7_INPUT_FILTER;
  require(!m7_display_can_overlap_decode(&d), "planar provider needs synchronous decode");
  d.input = M7_INPUT_DIRECT;
  d.timedFifo = false;
  require(!m7_display_can_overlap_decode(&d), "FIFO clock unavailable");
}

static void metadataTest() {
  overlapTest();
  decodeQueueTest();
  clockRetryTest();
  static VkHdrMetadataEXT sent;
  static int updates;
  // Regular tracking spans at most two intervening originals.
  // A sparse comparison also needs the span since the previous search.
  M7Display d;
  M7FrameMeta frame{{UINT32_MAX - 1, UINT32_MAX - 1000, 1, 1}};
  auto advance = [&](float phase, unsigned ticks) {
    Settings settings{};
    settings.phase = phase;
    ++frame.tags[0];
    frame.tags[1] += ticks;
    d.history.advance(&frame, settings);
    return settings;
  };
  require(!advance(0, 0).intervalRatio && !advance(.8f, 1500).intervalRatio,
          "cold motion history");
  auto next = advance(.8f, 1200);
  require(next.intervalRatio == .8f && next.fieldUse == Settings::Adjacent &&
              next.steps == 1 && next.periods == 1,
          "adjacent motion history");
  advance(0, 900);
  advance(0, 900);
  next = advance(1.2f, 1500);
  require(next.intervalRatio == 1.25f && next.fieldUse == Settings::Normal &&
              next.steps == 3 && next.periods == 2.2f,
          "bypassed original");
  advance(0, 900);
  advance(0, 900);
  advance(0, 900);
  next = advance(.8f, 1200);
  require(next.intervalRatio == .8f && next.fieldUse == Settings::Recheck &&
              next.steps == 4 && next.periods == 3.25f,
          "recheck a recent field on the new pair");
  for (int i = 0; i < 8; ++i)
    advance(0, 1500);
  require(advance(.8f, 1500).fieldUse == Settings::Recheck,
          "last usable motion hint");
  for (int i = 0; i < 8; ++i)
    advance(0, 1500);
  next = advance(.8f, 1501);
  require(!next.intervalRatio && next.fieldUse == Settings::Normal &&
              !next.steps && !next.periods,
          "expired motion history");
  frame.tags[3] = 0;
  require(!advance(.8f, 1200).intervalRatio, "HDR transition");
  advance(.8f, 1500);
  ++frame.tags[0];
  require(!advance(.8f, 1500).intervalRatio, "sequence break");
  advance(.8f, 1500);
  require(!advance(.8f, 9001).intervalRatio, "paused source");
  advance(.8f, 1500);
  frame.lost_packets = 1;
  require(!advance(.8f, 1500).intervalRatio, "loss");
  frame.lost_packets = 0;
  advance(0, 1500);
  advance(.8f, 1500);
  m7_display_reset_motion(&d);
  require(!advance(.8f, 1500).intervalRatio, "suspended motion history");
  d.setMetadata = [](VkDevice, uint32_t count, const VkSwapchainKHR *,
                     const VkHdrMetadataEXT *metadata) {
    require(count == 1, "unexpected metadata targets");
    sent = *metadata;
    ++updates;
  };
  M7Hdr host{{{35400, 14600}, {8500, 39850}, {6550, 2300}},
             {15635, 16450},
             1000,
             50,
             800,
             350,
             470};
  const VkSurfaceFormatKHR sdr{VK_FORMAT_B8G8R8A8_UNORM, VK_COLOR_SPACE_SRGB_NONLINEAR_KHR};
  const VkSurfaceFormatKHR pq{VK_FORMAT_A2B10G10R10_UNORM_PACK32, VK_COLOR_SPACE_HDR10_ST2084_EXT};
  m7_display_hdr(&d, &host);
  d.selectSurface({pq, sdr}, true);
  require(!d.hdr && d.format.format == sdr.format, "SDR output forced to HDR");
  d.hdr = true;
  d.selectSurface({sdr, pq}, false);
  require(!d.hdr && d.format.format == sdr.format, "HDR without color space extension");
  d.hdr = true;
  d.selectSurface({sdr}, true);
  d.updateMetadata();
  require(!d.hdr && d.format.format == sdr.format && !updates, "HDR metadata on SDR fallback");
  d.hdr = true;
  d.selectSurface({sdr, pq}, true);
  require(d.hdr && d.format.format == pq.format, "native HDR output not preferred");
  d.updateMetadata();
  d.updateMetadata();
  require(updates == 1 && sent.displayPrimaryRed.x == .708f &&
              sent.displayPrimaryGreen.y == .797f &&
              sent.displayPrimaryBlue.x == .131f &&
              sent.whitePoint.y == .329f && sent.minLuminance == .005f &&
              sent.maxLuminance == 1000 && sent.maxContentLightLevel == 800 &&
              sent.maxFrameAverageLightLevel == 350,
          "mastering units, order or duplicate update");
  host.rgb[1][0] = 60000;
  host.fall = 900;
  m7_display_hdr(&d, &host);
  d.updateMetadata();
  require(!sent.displayPrimaryRed.x && !sent.whitePoint.y &&
              sent.maxLuminance == 1000 && !sent.maxFrameAverageLightLevel,
          "invalid gamut or content light levels");
  host.peak = 1;
  host.black = 10000;
  m7_display_hdr(&d, &host);
  d.updateMetadata();
  require(!sent.maxLuminance && !sent.minLuminance, "invalid black level");
  m7_display_hdr(&d, nullptr);
  d.updateMetadata();
  require(updates == 4 && !sent.maxLuminance && !sent.maxContentLightLevel,
          "stale HDR metadata after SDR transition");
}

template <class T = uint32_t>
static std::vector<T> readback(M7Display &d, int plane = -1) {
  std::vector<T> pixels(d.extent.width * d.extent.height);
  VkBufferCreateInfo ci{VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO};
  ci.size = pixels.size() * sizeof(T);
  ci.usage = VK_BUFFER_USAGE_TRANSFER_DST_BIT;
  VkBuffer buffer{};
  VK(vkCreateBuffer(d.device, &ci, nullptr, &buffer));
  VkMemoryRequirements req;
  vkGetBufferMemoryRequirements(d.device, buffer, &req);
  VkDeviceMemory memory{};
  d.allocate(memory, req,
             VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT |
                 VK_MEMORY_PROPERTY_HOST_COHERENT_BIT);
  VK(vkBindBufferMemory(d.device, buffer, memory, 0));
  auto cmd = d.slots[d.index].draw;
  begin(cmd);
  VkBufferImageCopy copy{};
  copy.imageSubresource = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 0, 1};
  copy.imageExtent = {d.extent.width, d.extent.height, 1};
  auto image = d.targets[d.index].image;
  if (plane >= 0) {
    image = d.slots[d.index].planes[plane].image;
    transition(cmd, image, VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL,
               VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
               VK_PIPELINE_STAGE_2_ALL_COMMANDS_BIT,
               VK_ACCESS_2_MEMORY_WRITE_BIT | VK_ACCESS_2_MEMORY_READ_BIT,
               VK_PIPELINE_STAGE_2_TRANSFER_BIT, VK_ACCESS_2_TRANSFER_READ_BIT);
  }
  vkCmdCopyImageToBuffer(cmd, image, VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
                         buffer, 1, &copy);
  VkMemoryBarrier barrier{VK_STRUCTURE_TYPE_MEMORY_BARRIER};
  barrier.srcAccessMask = VK_ACCESS_TRANSFER_WRITE_BIT;
  barrier.dstAccessMask = VK_ACCESS_HOST_READ_BIT;
  vkCmdPipelineBarrier(cmd, VK_PIPELINE_STAGE_TRANSFER_BIT,
                       VK_PIPELINE_STAGE_HOST_BIT, 0, 1, &barrier, 0, nullptr,
                       0, nullptr);
  VK(vkEndCommandBuffer(cmd));
  VkSubmitInfo submit{VK_STRUCTURE_TYPE_SUBMIT_INFO};
  submit.commandBufferCount = 1;
  submit.pCommandBuffers = &cmd;
  VK(vkQueueSubmit(d.queue, 1, &submit, VK_NULL_HANDLE));
  VK(vkDeviceWaitIdle(d.device));
  void *p = nullptr;
  VK(vkMapMemory(d.device, memory, 0, ci.size, 0, &p));
  std::memcpy(pixels.data(), p, ci.size);
  vkUnmapMemory(d.device, memory);
  vkDestroyBuffer(d.device, buffer, nullptr);
  vkFreeMemory(d.device, memory, nullptr);
  return pixels;
}

static std::vector<uint8_t> unit(std::ifstream &in) {
  unsigned char be[4];
  require(bool(in.read(reinterpret_cast<char *>(be), 4)), "missing fixture");
  uint32_t len = uint32_t(be[0]) << 24 | uint32_t(be[1]) << 16 |
                 uint32_t(be[2]) << 8 | be[3];
  require(len > 4 && len <= 2 * 1024 * 1024, "invalid fixture size");
  std::vector<uint8_t> wire(len);
  require(bool(in.read(reinterpret_cast<char *>(wire.data()), len)),
          "short fixture");
  return wire;
}

// Two 8px displacements, a hold and a cut. Compare to the decoded
// originals, so codec quantization cannot hide a no-op shader.
static void motionTest(const char *file, bool ten, bool full) {
  constexpr int w = 3840, h = 2160;
  const int profile = 0x10000 << (int(ten) * 2 + int(full));
  std::unique_ptr<M7Display> d(
      m7_display_open(nullptr, profile, w, h, ten, 1, 1, 0, nullptr));
  if (!d)
    throw SDL_GetError();
  std::ifstream in(file, std::ios::binary);
  std::vector<std::vector<uint8_t>> clips;
  for (int i = 0; i < 5; ++i)
    clips.push_back(unit(in));
  std::vector<int> expected;
  auto sample = [&](int i, float phase) {
    auto &wire = clips[i];
    if (m7_display_decode(d.get(), wire.data(), wire.size(), nullptr, 0, 0) !=
        1)
      throw SDL_GetError();
    if (d->measurePixels && ten && expected.size() >= 2) {
      uint32_t changed = 0;
      require(m7_display_changed_pixels(d.get(), &changed) == w*h, "missing retired pixel count");
      const int reference = expected[expected.size()-2];
      // At 4K the one-pixel HUD scales to 2x2 and can mask four edits.
      if (reference >= 0) std::printf("GPU %u vs readback %d\n",changed,reference);
      if (reference >= 0)
        require(changed >= uint32_t(reference) && changed <= uint32_t(reference+4),
                "GPU edit count differs from RGB10 readback");
      require(!m7_display_changed_pixels(d.get(), &changed), "duplicate retired count");
    }
    expected.push_back(phase ? -1 : 0);
    const uint32_t white = 0xffffffff;
    if (m7_display_draw(d.get(), ten, phase, &white, 1, 1, 1, 1, nullptr, -1) ||
        m7_display_present(d.get()))
      throw SDL_GetError();
    VK(vkDeviceWaitIdle(d->device));
    return readback(*d);
  };
  std::vector<std::vector<uint32_t>> originals;
  for (int i = 0; i < 5; ++i)
    originals.push_back(sample(i, 0));
  sample(0, 0);
  for (int i = 1; i < 5; ++i) {
    auto pixels = sample(i, i == 2 ? 1.25f : .75f);
    int edits = 0;
    for (int j=0; j<w*h; ++j) edits += pixels[j] != originals[i][j];
    expected.back() = edits;
    std::printf("Video RGB readback frame %d: %d changed pixels\n",i,edits);
    require(pixels[8 * w + 8] == originals[i][8 * w + 8],
            "HUD changed during repair");
    int offset = i == 1 ? 2 : i == 2 ? -2 : 0;
    int correct = 0, changed = 0, total = 0, maxError = 0;
    for (int y = 16; y < h - 16; y += 7)
      for (int x = 16; x < w - 16; x += 3) {
        int j = y * w + x;
        int error = 0;
        for (int c = 0; c < 3; ++c) {
          auto channel = [c](uint32_t rgb) {
            return int((rgb >> (10 * c)) & 1023);
          };
          error = std::max(error, std::abs(channel(pixels[j]) -
                                           channel(originals[i][j + offset])));
        }
        maxError = std::max(maxError, error);
        correct += error <= (offset ? 12 : 0);
        changed += pixels[j] != originals[i][j];
        ++total;
      }
    std::printf(
        "4K FSR %d-bit %s frame %d: %d/%d match, %d changed, max error %d\n",
        ten ? 10 : 8, full ? "444" : "420", i, correct, total, changed,
        maxError);
    require(offset ? correct * 100 >= total * 95 && changed * 100 >= total * 95
                   : correct == total,
            "incorrect motion, projection or fallback");
  }
  auto traceClock = +[]() -> uint64_t {
    return std::chrono::duration_cast<std::chrono::microseconds>(
        std::chrono::steady_clock::now().time_since_epoch()).count();
  };
  const bool trace = SDL_getenv("SOOKI_FRAME_TIMING") && !std::strcmp(SDL_getenv("SOOKI_FRAME_TIMING"), "1");
  uint64_t serial = 0;
  if (trace) m7_display_trace(d.get(), traceClock, 0);
  // Emergency projections with no extra decode. The next normal
  // interpolation must still use the preceding real image as its history.
  sample(0, 0);
  for (int i = 1; i < 5; ++i) {
    auto real = sample(i, i < 3 ? .75f : 0);
    if (trace) m7_display_trace(d.get(), traceClock, ++serial);
    if (d->tickMask) {
      uint64_t draw;
      require(m7_display_gpu_time(d.get(), &draw) && draw &&
                  (m7_display_projection_time(d.get()) != 0) == (i >= 3),
              "retired projection timing must preserve the real frame");
    }
    auto slot = d->current;
    const bool fullInterval = i >= 2;
    require(!m7_display_replace_step(d.get(), 2) &&
                !m7_display_predict(d.get(), 1.8f) &&
                (fullInterval ? m7_display_replace(d.get())
                              : m7_display_predict(d.get(), 1.75f)) == 1 &&
                !m7_display_present(d.get()) && slot == d->current &&
                !m7_display_replace(d.get()) && !m7_display_predict(d.get(), 1.75f),
            "only one first prediction is allowed per pair");
    for (unsigned step = 1; step <= (fullInterval ? 6u : 1u); ++step) {
      if (step > 1)
        require(!m7_display_replace_step(d.get(), step + 1) &&
                    m7_display_replace_step(d.get(), step) == 1 &&
                    !m7_display_present(d.get()) && slot == d->current &&
                    !m7_display_replace_step(d.get(), step),
                "projection skipped or duplicated a step");
      if (trace) {
        m7_display_trace(d.get(), traceClock, ++serial);
        if (d->tickMask)
          require(d->slots[slot ^ 1].recordedQueries == 4 + 2*step, "projection timestamp overwritten");
      }
      VK(vkDeviceWaitIdle(d->device));
      auto pixels = readback(*d);
      require(pixels[8*w+8] == originals[i][8*w+8], "prediction changed HUD");
      int matches = 0, total = 0;
      for (int y = 24; y < h-24; y += 7)
        for (int x = 64; x < w-64; x += 3) {
          int j = y*w+x;
          auto close = [](uint32_t a, uint32_t b, int limit) {
            for (int shift : {0,10,20})
              if (std::abs(int(a>>shift & 1023) - int(b>>shift & 1023)) > limit)
                return false;
            return true;
          };
          if (i < 3)
            matches += close(pixels[j], originals[i][j-(fullInterval ? 8*step : 6)], 12) &&
                       close(real[j], originals[i][j+2], 12);
          else
            matches += pixels[j] == originals[i][j];
          ++total;
        }
      std::printf("stall %d step %u: %d/%d match\n", i, step, matches, total);
      require(i < 3 ? matches*100 >= total*95 : matches == total,
              "wrong prediction, real history, hold or cut");
    }
    require(!m7_display_replace_step(d.get(), fullInterval ? 7 : 2),
            "projection exceeded history limit");
  }
  // Exercise a non-identity LUT with a color input and full desaturation.
  expected.clear();
  d.reset();
  uint32_t luma[1024];
  std::fill_n(luma, 1024, ten ? 356 : 89);
  d.reset(m7_display_open(nullptr, profile, w, h, ten, 1, 1, 100, luma));
  if (!d)
    throw SDL_GetError();
  sample(0, 0);
  auto filtered = sample(1, .75f);
  for (int i = w * 16; i < w * h; i += 127)
    for (int c = 0; c < 3; ++c)
      require(((filtered[i] >> (10 * c)) & 1023) == 341,
              "GPU filters changed luma or kept color");
  std::puts("Vulkan luma LUT and grayscale passed");
}

// Exercise the whole-frame path with real draws on both sides. Unlike the
// fractional tests, no prior repair has primed the field for this pair.
// Use the Deck workload (1440p 10-bit 4:2:0 to a 4K RGB10 target). Query
// completed GPU work separately from readback and host-side fence waits.
static void projectionTest(const char *file) {
  std::unique_ptr<M7Display> d(
      m7_display_open(nullptr, 0x40000, 2560, 1440, 1, 1, 1, 0, nullptr));
  if (!d) throw SDL_GetError();
  require(d->tickMask, "GPU timestamps required");
  require(d->fallback.image && d->speculative && d->rendered, "projection setup incomplete");
  d->clearTargets();
  d->extent = {3840, 2160};
  d->reserveFallback(); // Match swapchain resize after replacing the test targets.
  d->primeProjection();
  require(!d->prepared && !d->motionPrepared && !d->hasHistory && !d->canPredict &&
              !d->slots[0].recordedQueries && !d->slots[1].recordedQueries &&
              !m7_display_project(d.get(), 1, 2.f), "warmup entered real history");
  d->targets.resize(2);
  for (auto &t : d->targets)
    d->createImage(t, d->extent, d->format.format,
                   VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT | VK_IMAGE_USAGE_TRANSFER_SRC_BIT | VK_IMAGE_USAGE_TRANSFER_DST_BIT);
  std::ifstream in(file, std::ios::binary);
  std::vector<std::vector<uint8_t>> clips;
  for (int i = 0; i < 24; ++i)
    clips.push_back(unit(in));
  std::vector<uint64_t> original, projected;
  std::vector<int64_t> spanDelta;
  auto draw = [&](unsigned i, float phase = 0.f) {
    const auto &wire = clips[i];
    if (m7_display_decode(d.get(), wire.data(), wire.size(), nullptr, 0, 0) != 1 ||
        m7_display_draw(d.get(), 1, phase, nullptr, 0, 0, 0, 0, nullptr, -1) ||
        m7_display_present(d.get()))
      throw SDL_GetError();
    VK(vkDeviceWaitIdle(d->device));
    if (auto us = m7_display_projection_time(d.get())) {
      uint64_t drawUs = 0;
      auto decodeUs = m7_display_gpu_time(d.get(), &drawUs);
      require(drawUs && decodeUs, "missing original timings");
      auto elapsed = m7_display_original_time(d.get());
      require(elapsed && elapsed >= decodeUs, "invalid original GPU span");
      spanDelta.push_back(int64_t(elapsed) - int64_t(decodeUs + drawUs));
      original.push_back(elapsed);
      projected.push_back(us);
    }
  };
  // Compare a 15 by 10 source-pixel pan to the next independently
  // decoded picture. Check the fixed panel and lettering separately.
  draw(21);
  const auto next = readback(*d);
  m7_display_reset_motion(d.get());
  draw(19);
  draw(20);
  const auto current = readback(*d);
  auto replace = [&]() {
    require(m7_display_replace(d.get()) == 1 && !m7_display_present(d.get()),
            "whole-frame replacement unavailable");
    VK(vkDeviceWaitIdle(d->device));
  };
  replace();
  const auto actual = readback(*d);
  struct Comparison {
    unsigned moving = 0, matches = 0, fixed = 0, altered = 0;
  };
  auto compare = [](const auto &base, const auto &reference, const auto &image) {
    Comparison c;
    auto green = [](uint32_t v) { return int((v >> 10) & 1023); };
    for (int y = 72; y < 2088; y += 3)
      for (int x = 72; x < 3768; x += 3) {
        int j = y * 3840 + x;
        // Use the fixture's fixed mask. Bright moving pixels can look like text.
        int u = x * 2 / 3, v = y * 2 / 3;
        bool letter = u >= 400 && u < 1168 && v >= 784 && v < 1040 &&
                      ((u % 23 == 0 && v % 17 < 10) || (u % 23 < 8 && v % 17 == 1));
        if ((y >= 920 && y < 975) || letter) {
          ++c.fixed;
          c.altered += base[j] != image[j];
        } else if (y < 835 && std::abs(green(reference[j]) - green(base[j])) > 32) {
          ++c.moving;
          c.matches += std::abs(green(image[j]) - green(reference[j])) <= 16;
        }
      }
    return c;
  };
  const auto [moving, matches, fixed, altered] = compare(current, next, actual);
  std::printf("4K projection: %u/%u moving matches, %u/%u fixed changes\n",
              matches, moving, altered, fixed);
  for (int i = 0; i < 41; ++i) {
    draw(19);
    draw(20);
    replace();
  }
  for (auto *v : {&original, &projected}) {
    require(v->size() == 41, "missing retired GPU sample");
    v->erase(v->begin()); // cold pair
    std::sort(v->begin(), v->end());
    std::printf("%s GPU us (40 pairs): median %llu p95 %llu\n",
                v == &original ? "original" : "projection",
                (unsigned long long)(*v)[19], (unsigned long long)(*v)[37]);
  }
  std::sort(spanDelta.begin() + 1, spanDelta.end());
  std::printf("GPU span minus stage sum (us): min %lld median %lld max %lld\n",
              (long long)spanDelta[1], (long long)spanDelta[20], (long long)spanDelta.back());
  require(moving > 100000 && matches * 10 >= moving * 9, "incorrect whole-frame pan");
  require(fixed > 20000 && !altered, "projection moved fixed UI");
  // Render the same pair offscreen. Rejection must leave the visible image
  // intact and acceptance must produce exactly the direct projection.
  m7_display_reset_motion(d.get());
  draw(19);
  draw(20);
  const VkImage preallocated = d->fallback.image;
  require(preallocated && d->speculative && d->rendered, "late fallback allocation");
  require(m7_display_prepare_projection(d.get()) == 1 &&
          !m7_display_prepare_projection(d.get()), "duplicate preparation");
  require(d->fallback.image == preallocated, "first projection reallocated fallback");
  VK(vkDeviceWaitIdle(d->device));
  require(readback(*d) == current, "preparation changed visible image");
  replace();
  require(readback(*d) == actual, "offscreen replacement differs from direct");
  draw(19);
  draw(20);
  require(m7_display_prepare_projection(d.get()) == 1, "second preparation");
  draw(21);
  require(!d->prepared && readback(*d) == next, "real picture lost to prediction");
  draw(19);
  draw(20);
  require(m7_display_prepare_motion(d.get()) == 1 &&
              !m7_display_prepare_motion(d.get()) && !m7_display_prepare_projection(d.get()),
          "motion preparation must not be repeated");
  draw(21);
  require(!d->motionPrepared && readback(*d) == next, "motion search displaced the real picture");
  draw(22);
  uint64_t finish = 0;
  require(m7_display_motion_time(d.get(), &finish) && !finish && !m7_display_projection_time(d.get()),
          "discarded motion search was counted as a projection");

  // Clips 20..23 pan by (15,10), (9,6), then (15,10). At constant
  // velocity a 15 ms pair needs only 60% of its displacement after 9 ms.
  // Compare both directions to the actual next decode at 4K, including
  // stationary lettering. An on-time flip alone cannot test this.
  auto variable = [&](unsigned last, float phase) {
    draw(last + 1);
    const auto reference = readback(*d);
    auto pair = [&] {
      m7_display_reset_motion(d.get());
      draw(last - 1);
      draw(last);
    };
    pair();
    const auto base = readback(*d);
    replace();
    const auto whole = readback(*d);
    pair();
    require(m7_display_project(d.get(), 1, phase) == 1 && !m7_display_present(d.get()),
            "variable projection unavailable");
    VK(vkDeviceWaitIdle(d->device));
    const auto corrected = readback(*d);
    pair();
    require(m7_display_prepare_projection(d.get(), phase) == 1 &&
                !m7_display_project(d.get(), 1, 2.f) &&
                m7_display_project(d.get(), 1, phase) == 1 && !m7_display_present(d.get()),
            "speculative image lost its motion timestamp");
    VK(vkDeviceWaitIdle(d->device));
    require(readback(*d) == corrected, "offscreen retiming differs from direct");
    pair();
    require(m7_display_prepare_motion(d.get()) == 1 &&
                m7_display_project(d.get(), 1, phase) == 1 && !m7_display_present(d.get()),
            "staged motion lost the requested phase");
    VK(vkDeviceWaitIdle(d->device));
    require(readback(*d) == corrected, "staged motion differs from direct projection");
    draw(last + 1);
    require(readback(*d) == reference, "staged motion damaged the next original");
    draw(last);
    uint64_t finish = 0;
    const auto motion = m7_display_motion_time(d.get(), &finish);
    require(motion && finish && motion + finish == m7_display_projection_time(d.get()),
            "staged projection timing lost a pass");
    std::printf("4K staged phase %.4f: motion %llu us, finish %llu us\n", phase,
                static_cast<unsigned long long>(motion), static_cast<unsigned long long>(finish));
    const auto before = compare(base, reference, whole);
    const auto after = compare(base, reference, corrected);
    std::printf("4K phase %.4f: whole %u, retimed %u of %u, fixed changes %u/%u\n",
                phase, before.matches, after.matches, after.moving, after.altered, after.fixed);
    require(after.moving > 100000 && after.matches > before.matches &&
                after.matches * 10 >= 9 * after.moving, "incorrect variable-rate displacement");
    require(after.fixed > 20000 && !after.altered, "variable projection moved fixed UI");
    // Alternate both algorithms on identical originals after warming each
    // pipeline. Read the GPU query directly, outside the readback loop.
    std::vector<uint64_t> durations[2];
    for (unsigned i = 0; i < 80; ++i) {
      pair();
      require(m7_display_project(d.get(), 1, (i % 2) ? phase : 2.f) == 1 &&
                  !m7_display_present(d.get()), "projection benchmark failed");
      VK(vkDeviceWaitIdle(d->device));
      uint64_t ticks[2];
      VK(vkGetQueryPoolResults(d->device, d->slots[d->current ^ 1].timestamps, 4, 2,
                               sizeof ticks, ticks, sizeof(uint64_t), VK_QUERY_RESULT_64_BIT));
      durations[i % 2].push_back(uint64_t(((ticks[1] - ticks[0]) & d->tickMask) * d->tickNs / 1000. + .5));
    }
    for (auto &times : durations) std::sort(times.begin(), times.end());
    std::printf("4K phase %.4f GPU us median/p95: whole %llu/%llu, retimed %llu/%llu\n",
                phase, (unsigned long long)durations[0][19], (unsigned long long)durations[0][37],
                (unsigned long long)durations[1][19], (unsigned long long)durations[1][37]);
  };
  variable(21, 1.f + 9.f / 15.f);
  variable(22, 1.f + 15.f / 9.f);

  // Make a 15 ms step followed by 11 ms even. The desired instant is
  // 13/15 of the way from 20 to 21. A 15 x 10 source pan on this 1.5x
  // output lands exactly three output pixels left and two up from 21.
  draw(22);
  const auto untouched = readback(*d);
  m7_display_reset_motion(d.get());
  draw(20);
  draw(21, 13.f / 15.f);
  auto shifted = next;
  for (int y = 0; y < 835; ++y)
    for (int x = 0; x < 3837; ++x)
      shifted[y*3840+x] = next[(y+2)*3840+x+3];
  const auto sampled = readback(*d);
  const auto corrected = compare(next, shifted, sampled);
  std::printf("4K cadence: %u/%u moving matches, %u/%u fixed changes\n",
              corrected.matches, corrected.moving, corrected.altered, corrected.fixed);
  require(corrected.moving > 100000 && corrected.matches*10 >= corrected.moving*9,
          "incorrect two-frame motion");
  require(corrected.fixed > 20000 && !corrected.altered, "two-frame repair moved fixed UI");
  draw(22);
  require(readback(*d) == untouched, "two-frame correction leaked into the next decode");

  // Four samples from the same two real pictures. The last one is almost
  // six measured displacements ahead. Look at the actual pixels, not just
  // whether the CPU submitted four different presentation timestamps.
  const int distance[] = {7, 18, 30, 43, 69, 90};
  unsigned changedFixed = 0;
  for (bool stage : {false, true}) {
    m7_display_reset_motion(d.get());
    draw(19);
    draw(20);
    if (stage) {
      require(m7_display_prepare_motion(d.get()) == 1, "stall search unavailable");
      VK(vkDeviceWaitIdle(d->device));
    }
    for (unsigned step = 1; step <= 6; ++step) {
      int k = distance[step-1];
      float phase = 1.f + 2.f*k/15.f;
      if (stage && step != 3) {
        require(m7_display_prepare_stall(d.get(), step, phase) == 1 &&
                !m7_display_prepare_stall(d.get(), step, phase) &&
                !m7_display_project(d.get(), step, phase + .01f), "stall phase lost");
      }
      require(m7_display_project(d.get(), step, phase) == 1 && !m7_display_present(d.get()),
              "stall projection unavailable");
      VK(vkDeviceWaitIdle(d->device));
      auto reference = current;
      for (int y = 2*k; y < 835; ++y)
        for (int x = 3*k; x < 3840; ++x)
          reference[y*3840+x] = current[(y-2*k)*3840+x-3*k];
      const auto result = compare(current, reference, readback(*d));
      std::printf("4K stall step %u phase %.4f staged %u: %u/%u moving matches, %u/%u fixed changes\n",
                  step, phase, unsigned(stage), result.matches, result.moving, result.altered, result.fixed);
      require(result.moving > 100000 && result.matches*10 >= result.moving*9,
              "incorrect long-stall displacement");
      require(result.fixed > 20000, "insufficient fixed samples");
      changedFixed += result.altered;
    }
    require(d->slots[d->current ^ 1].recordedQueries == 6, "untraced stall overwrote a GPU query");
    draw(21);
    require(readback(*d) == next, "stall history contaminated real picture");
  }
  require(!changedFixed, "long stall moved fixed UI");
  draw(19);
  draw(20);
  replace();
  require(m7_display_prepare_stall(d.get(), 2, 3.25f) == 1, "return preparation unavailable");
  draw(21);
  require(!d->prepared && !d->projectedSteps && readback(*d) == next,
          "late header could not cancel a stall picture");
}

// Compare full RGB10 samples to the independently decoded originals. Both
// signs of correction move by whole pixels, even on the odd diagonal.
static void diagonalTest(const char *file, bool ten, bool full) {
  constexpr int w = 2560, h = 1440;
  const int profile = 0x10000 << (int(ten) * 2 + int(full));
  std::unique_ptr<M7Display> d(
      m7_display_open(nullptr, profile, w, h, ten, 1, 1, 0, nullptr));
  if (!d)
    throw SDL_GetError();
  std::ifstream in(file, std::ios::binary);
  std::vector<std::vector<uint8_t>> clips;
  for (int i = 0; i < 24; ++i)
    clips.push_back(unit(in));
  auto sample = [&](int i, float phase, const M7FrameMeta *frame = nullptr) {
    auto &wire = clips[i];
    if (m7_display_decode(d.get(), wire.data(), wire.size(), nullptr, 0, 0) !=
            1 ||
        m7_display_draw_frame(d.get(), ten, phase, nullptr, 0, 0, 0, 0, nullptr,
                              -1, frame) ||
        m7_display_present(d.get()))
      throw SDL_GetError();
    VK(vkDeviceWaitIdle(d->device));
    return readback(*d);
  };
  std::vector<std::vector<uint32_t>> original;
  for (int i = 0; i < 13; ++i)
    original.push_back(sample(i, 0));
  auto check = [&](int i, const std::vector<uint32_t> &actual, int offset) {
    int matches = 0, total = 0, altered = 0, stationary = 0;
    for (int y = 48; y < h - 48; y += 5)
      for (int x = 48; x < w - 48; x += 7) {
        int p = y * w + x;
        if (y >= 612 && y < 652) {
          ++stationary;
          altered += actual[p] != original[i][p];
          continue;
        }
        if (y >= 560 && y < 704)
          continue;
        int worst = 0;
        for (int s : {0, 10, 20}) {
          auto code = [s](uint32_t v) { return int((v >> s) & 1023); };
          worst = std::max(
              worst, std::abs(code(actual[p]) - code(original[i][p + offset])));
        }
        ++total;
        matches += worst <= 12;
      }
    std::printf("Diagonal %d offset %d: %d/%d match, %d/%d panel changes\n", i,
                offset, matches, total, altered, stationary);
    require(matches * 10 >= total * 9, "incorrect diagonal motion");
    require(altered == 0, "stationary panel moved");
  };
  // Equal intervals alone must not cancel a requested correction. Then
  // give the same first two displacements unequal intervals across RTP
  // wrap. Only that pair should remain steady. The last two steps follow
  // the new source timing and must resume correction in both directions.
  const float phases[] = {0, .8f, 1.2f, 2.f / 3, 1.2f};
  const unsigned gaps[] = {0, 900, 1500, 900, 1500};
  for (bool uneven : {false, true}) {
    M7FrameMeta frame{{1, UINT32_MAX - 1100, 1, unsigned(ten)}};
    sample(0, 0, &frame);
    for (int i = 1; i < 5; ++i) {
      ++frame.tags[0];
      frame.tags[1] += uneven ? gaps[i] : 1500;
      int offset = uneven && i == 2 ? 0 : (i % 2 ? 1 : -1) * (3 + 2 * w);
      check(i, sample(i, phases[i], &frame), offset);
    }
  }
  // Three unmodified originals separate two corrections. Distinguish
  // a steady forward or reversed step at a different interval from a
  // reversed 9 x 6 timed step. With identical intervals keep retiming.
  struct AfterBypass {
    int picture;
    unsigned ticks;
    float phase;
    int offset;
  };
  const AfterBypass cases[] = {{11, 900, .8f, 0},
                               {9, 900, .8f, 0},
                               {12, 900, 2.f / 3, -3 - 2 * w},
                               {9, 1500, .8f, -3 - 2 * w}};
  for (auto test : cases) {
    m7_display_reset_motion(d.get());
    M7FrameMeta frame{{0, 0, 1, unsigned(ten)}};
    auto draw = [&](int i, float phase, unsigned ticks) {
      ++frame.tags[0];
      frame.tags[1] += ticks;
      return sample(i, phase, &frame);
    };
    draw(0, 0, 0);
    draw(1, .8f, 900);
    draw(2, 1.2f, 1500);
    for (int i : {8, 9, 10})
      draw(i, 0, 1500);
    check(test.picture, draw(test.picture, test.phase, test.ticks), test.offset);
  }
  // A shorter intervening interval separates 15,9,15 from 15,15,15.
  // With steady travel, change the period after the first measurement.
  // The elapsed time alone can then agree with either measured period.
  struct SparsePan {
    int start;
    unsigned middle, last;
  };
  for (auto pan : {SparsePan{1, 900, 1500}, SparsePan{8, 900, 1500},
                   SparsePan{8, 1590, 1590}, SparsePan{8, 1410, 1590}}) {
    const int start = pan.start;
    m7_display_reset_motion(d.get());
    M7FrameMeta frame{{1, UINT32_MAX - 1900, 1, unsigned(ten)}};
    sample(start, 0, &frame);
    for (int i = 1; i <= 3; ++i) {
      ++frame.tags[0];
      frame.tags[1] += i == 2 ? pan.middle : i == 3 ? pan.last : 1500;
      auto pixels = sample(start + i, i == 2 ? 0.f : .8f, &frame);
      if (i == 3)
        check(start + i, pixels, start == 1 ? 3 + 2 * w : 0);
    }
  }
  // Correct the first pair after a reset, with no motion field to
  // seed the search. The longer pans move by 30 x 20 and 39 x 26.
  for (int i : {6, 7}) {
    const float steps = i == 6 ? 10.f : 13.f;
    M7FrameMeta frame{{100, 0, 1, unsigned(ten)}};
    m7_display_reset_motion(d.get());
    sample(5, 0, &frame);
    ++frame.tags[0];
    frame.tags[1] = 2400;
    check(i, sample(i, 1.f - 2.f / steps, &frame), 6 + 4 * w);
  }

  // A short gap can also hide a sharp turn. Reuse the decoded pair
  // above but precede it with a distinct measured displacement.
  for (int i : {6, 7}) {
    m7_display_reset_motion(d.get());
    M7FrameMeta frame{{1, 1500, 1, unsigned(ten)}};
    auto draw = [&](int index, float phase) {
      ++frame.tags[0];
      frame.tags[1] += 1500;
      return sample(index, phase, &frame);
    };
    draw(6, 0);
    draw(7, 2.f / 3);
    draw(5, 0);
    check(i, draw(i, 1.f - 2.f / (i == 6 ? 10 : 13)), 6 + 4 * w);
  }

  // The pan's own pixels are the wrong reference for a stationary
  // overlay. Measure copied strokes and real dim motion separately.
  original.clear();
  for (int i = 0; i < 5; ++i)
    original.push_back(sample(19 + i, 0));
  m7_display_reset_motion(d.get());
  M7FrameMeta frame{{1, 0, 1, unsigned(ten)}};
  sample(19, 0, &frame);
  int candidates = 0, copied = 0, dimSamples = 0, dimMatches = 0;
  auto green = [](uint32_t v) { return int((v >> 10) & 1023); };
  for (int i = 1; i < 5; ++i) {
    ++frame.tags[0];
    frame.tags[1] += i == 3 ? 900 : 1500;
    const auto actual = sample(19 + i, phases[i], &frame);
    const int offset = (i % 2 ? 1 : -1) * (3 + 2 * w);
    // Test only a dark pixel which would sample a bright fixed stroke.
    for (int y = 792; y < 1032; ++y)
      for (int x = 408; x < 1160; ++x) {
        const int p = y * w + x, q = p + offset;
        const int here = green(original[i][p]), other = green(original[i][q]);
        if (other > 960 && other - here > 240) {
          ++candidates;
          copied += green(actual[p]) > (here + other) / 2;
        }
      }
    for (int y = 832; y < 960; ++y)
      for (int x = 1600; x < 1984; ++x) {
        const int p = y * w + x;
        const int wanted = green(original[i][p + offset]);
        if (std::abs(wanted - green(original[i][p])) >= 32) {
          ++dimSamples;
          dimMatches += std::abs(wanted - green(actual[p])) <= 12;
        }
      }
  }
  std::printf("Fixed strokes: %d/%d copies\n", copied, candidates);
  std::printf("Dim strokes: %d/%d match\n", dimMatches, dimSamples);

  require(candidates > 20000 && copied * 500 < candidates,
          "copied stationary stroke");
  require(dimSamples > 20000 && dimMatches * 10 >= dimSamples * 9,
          "dim strokes did not move");

  // A horizontal half-sample shift of the three-pixel grating
  // loses half its contrast with bilinear filtering. Compare the
  // projected amplitude to the actual decoded original on this GPU.
  if (full) {
    m7_display_reset_motion(d.get());
    sample(19, 0);
    const auto corrected = sample(20, .9f);
    int64_t base = 0, moved = 0, cross = 0;
    for (int y = 1160; y < 1304; ++y)
      for (int x = 380; x < 2180; ++x) {
        // Original x-y-5. The target is half a sample to the right.
        const int i = y * w + x, k = (x - y - 5 + 3072) % 3;
        base += (k == 0 ? 2 : -1) * green(original[1][i]);
        moved += (k == 1 ? -2 : 1) * green(corrected[i]);
        cross += (1 - k) * green(corrected[i]);
      }
    require(base > 1000000, "missing grating in decoded source");
    std::printf("Half-sample contrast: %.3f, quadrature %.3f\n",
                double(moved) / base, std::sqrt(3.) * cross / base);
    require(moved * 10 > 6 * base && std::abs(cross) * 20 < base,
            "lost fractional motion detail");
  }

  // The same fractional displacements, with and without timestamp
  // jitter. Skip one correction before probing the next pair.
  const auto last = sample(18, 0);
  auto panError = [&](bool jitter) {
    m7_display_reset_motion(d.get());
    M7FrameMeta frame{{1, 0, 1, unsigned(ten)}};
    sample(13, 0, &frame);
    const unsigned intervals[] = {1300, 1750, 1300, 1500, 1500};
    const float phases[] = {1.1f, .9f, 1.1f, 0, .875f};
    uint64_t error = 0;
    for (int i = 0; i < 5; ++i) {
      ++frame.tags[0];
      frame.tags[1] += jitter ? intervals[i] : 1500;
      auto pixels = sample(14 + i, phases[i], &frame);
      if (i == 4)
        for (int y = 48; y < h - 48; y += 5)
          for (int x = 48; x < w - 48; x += 7) {
            int p = y * w + x;
            error += std::abs(int(pixels[p] >> 10 & 1023) -
                              int(last[p] >> 10 & 1023));
          }
    }
    return error;
  };
  auto regular = panError(false), jitter = panError(true);
  std::printf("Fractional pan error: %llu regular, %llu fixed\n",
              static_cast<unsigned long long>(regular), static_cast<unsigned long long>(jitter));
  require(regular > 50000 && jitter * 3 < regular, "fractional step lost after bypass");

  // Two equal 15 x 10 steps on opposite sides of a stationary panel.
  // Different timestamps must not retime the pan next to its edges.
  for (float phase : {.8f, 1.2f}) {
    m7_display_reset_motion(d.get());
    M7FrameMeta frame{{1, 1500, 1, unsigned(ten)}};
    sample(0, 0, &frame);
    ++frame.tags[0];
    frame.tags[1] += 900;
    sample(1, .8f, &frame);
    ++frame.tags[0];
    frame.tags[1] += 1500;
    const auto actual = sample(2, phase, &frame);
    int changed = 0, total = 0;
    for (int y = 520; y < 740; ++y)
      for (int x = 64; x < w - 80; ++x) {
        const int p = y * w + x;
        ++total;
        changed += std::abs(green(actual[p]) - green(original[2][p])) > 16;
      }
    std::printf("Fixed step near panel: %d changes at %.1f\n", changed, phase);
    require(changed * 200 < total, "fixed step retimed near a panel");
  }
}

// fixture.cpp generates five shifted gray ramps. Exercise slot reuse,
// dropped critical data, recovery and each supported depth/chroma combination.
static void ramps(const char *file, bool ten, bool full) {
  constexpr int w = 1280, h = 720;
  const int profile = 0x10000 << (int(ten) * 2 + int(full));
  std::unique_ptr<M7Display> d(
      m7_display_open(nullptr, profile, w, h, ten, 1, 0, 0, nullptr));
  if (!d)
    throw SDL_GetError();
  std::ifstream in(file, std::ios::binary);
  for (int frame = 0; frame < 5; ++frame) {
    auto wire = unit(in);
    const auto len = uint32_t(wire.size());
    M7PyroPacket bad[] = {{len - 4, M7_PYRO_RECORD_START}, {4, M7_PYRO_LOST}};
    require(m7_display_decode(d.get(), wire.data(), len, bad, 2, 2) ==
                M7_PYRO_SKIP_FRAME,
            "critical loss");
    M7PyroPacket packet{len, M7_PYRO_RECORD_START};
    if (m7_display_decode(d.get(), wire.data(), len, &packet, 1, 1) != 1)
      throw SDL_GetError();
    // White, transparent (nonzero RGB), and a translucent glyph edge.
    const uint32_t hud[] = {0xffffffff, 0x00ffffff, 0x80ffffff};
    uint8_t graph[] = {10, 20};
    if (m7_display_draw(d.get(), ten, 0, hud, 3, 1, 3, 1, graph, 2) ||
        m7_display_present(d.get()))
      throw SDL_GetError();
    VK(vkDeviceWaitIdle(d->device));
    auto pixels = readback(*d);
    require((pixels[8 * w + 8] & 1023) > (ten ? 500 : 1000),
            "HUD overlay missing");
    if (!frame) {
      // Compare with the same video, not an adjacent pixel of the ramp.
      if (m7_display_decode(d.get(), wire.data(), len, &packet, 1, 1) != 1 ||
          m7_display_draw(d.get(), ten, 0, nullptr, 0, 0, 0, 0, nullptr, -1) ||
          m7_display_present(d.get()))
        throw SDL_GetError();
      VK(vkDeviceWaitIdle(d->device));
      auto video = readback(*d);
      const int start = 8 * w + 8;
      require(pixels[start + 1] == video[start + 1], "transparent HUD changed video");
      const auto edge = pixels[start + 2] & 1023;
      require(edge > (video[start + 2] & 1023) && edge < (pixels[start] & 1023),
              "HUD edge did not blend");
    }
    for (int i = w * 100; i < w * h; i += 113) {
      const int code = (i % w + frame * 37) % 210;
      const int expected = int(std::round(code * 1023. / 219));
      for (int channel = 0; channel < 3; ++channel)
        require(std::abs(int((pixels[i] >> (channel * 10)) & 1023) - expected) <
                    65,
                "wrong ramp or stale frame");
    }
  }
  std::printf(
      "GPU ramps passed: %d-bit %s, loss, recovery, HUD and slot reuse\n",
      ten ? 10 : 8, full ? "444" : "420");
}

// Decode the withheld third picture separately. A perfect phase argument
// cannot show whether the shader actually moved the pixels that far.
static void swapMotionTest(const char *file) {
  std::unique_ptr<M7Display> d(
      m7_display_open(nullptr, 0x40000, 3840, 2160, 1, 1, 1, 0, nullptr));
  if (!d) throw SDL_GetError();
  std::ifstream in(file, std::ios::binary);
  auto draw = [&](const auto &wire) {
    if (m7_display_decode(d.get(), wire.data(), wire.size(), nullptr, 0, 0) != 1 ||
        m7_display_draw(d.get(), 1, 0, nullptr, 0, 0, 0, 0, nullptr, -1) ||
        m7_display_present(d.get()))
      throw SDL_GetError();
    VK(vkDeviceWaitIdle(d->device));
  };
  bool passed = true;
  for (int i = 0; i < 10; ++i) {
    auto first = unit(in), second = unit(in), withheld = unit(in);
    draw(withheld);
    auto reference = readback(*d);
    m7_display_reset_motion(d.get());
    draw(first);
    draw(second);
    auto base = readback(*d);
    const float phase = 1.f + (i%2 ? 9144.f/13400 : 13611.f/10067);
    require(m7_display_prepare_motion(d.get()) == 1 &&
                m7_display_project(d.get(), 1, phase) == 1 && !m7_display_present(d.get()),
            "staged 4K swap unavailable");
    VK(vkDeviceWaitIdle(d->device));
    auto image = readback(*d);
    auto green = [](uint32_t v) { return int((v >> 10) & 1023); };
    uint64_t moving = 0, stale = 0, error = 0, holdError = 0, fixed = 0, changed = 0;
    for (int y = 80; y < 2080; y += 2)
      for (int x = 80; x < 3760; x += 2) {
        int j = y*3840 + x;
        if (y >= 900 && y < 980) {
          if (x%23 == 0 || y%17 == 1) {
            ++fixed;
            changed += image[j] != base[j];
          }
          continue;
        }
        int delta = std::abs(green(base[j]) - green(reference[j]));
        if (delta <= 20) continue;
        ++moving;
        stale += image[j] == base[j];
        error += std::abs(green(image[j]) - green(reference[j]));
        holdError += delta;
      }
    require(moving > 1000000 && fixed > 5000, "incomplete 4K motion fixture");
    std::printf("4K swap %d phase %.6f: stale %lu/%lu, green MAE %.2f vs hold %.2f, fixed changes %lu/%lu\n",
                i, phase, stale, moving, double(error)/moving, double(holdError)/moving, changed, fixed);
    // Require at least 75% less error than a repeat at each speed, with
    // fewer than 10% stale moving samples and 5% changed fixed samples.
    passed &= stale*10 < moving && 4*error < holdError && changed*20 < fixed;
  }
  require(passed, "4K swap did not follow the recorded motion time");
}

// No codec required. Exercise the public planar format through the actual
// Vulkan texture upload, shader, presentation slots and final RGB10 readback.
static void planarTest() {
  for (int profile : {0x10000, 0x20000, 0x40000, 0x80000}) {
    const bool ten = profile >= 0x40000;
    const bool full = profile & 0xa0000;
    // Odd chroma stride tests buffer copy alignment between planes.
    constexpr int width = 258, height = 258;
    const int pixels = width * height;
    const int samples = full ? 3 * pixels : pixels + pixels / 2;
    std::unique_ptr<M7Display> d(m7_display_open_input(
        nullptr, profile, width, height, ten, 1, 0, 0, nullptr, 0, 0, M7_INPUT_DECODER));
    if (!d) throw SDL_GetError();
    require(!d->codec, "a replacement decoder must not open the built-in codec");
    std::vector<uint8_t> planes(samples * (ten ? 2 : 1));
    require(m7_display_upload(d.get(), planes.data(), planes.size() - 1) < 0,
            "short provider frame admitted");
    for (int level : {16, 235, 126, 60, 196}) {
      for (int i = 0; i < samples; ++i) {
        const int v = i < pixels ? level : 128;
        if (ten) {
          planes[2*i] = uint8_t(v << 2);
          planes[2*i+1] = uint8_t(v >> 6);
        } else {
          planes[i] = uint8_t(v);
        }
      }
      if (m7_display_upload(d.get(), planes.data(), planes.size()) != 1 ||
          m7_display_draw(d.get(), ten, 0, nullptr, 0, 0, 0, 0, nullptr, -1) ||
          m7_display_present(d.get()))
        throw SDL_GetError();
      VK(vkDeviceWaitIdle(d->device));
      const auto rgb = readback(*d);
      const int want = int(std::round((level - 16) * 1023. / 219));
      for (int i = 0; i < pixels; i += 137)
        for (int shift : {0, 10, 20})
          require(std::abs(int((rgb[i] >> shift) & 1023) - want) <= 1,
                  "provider planes lost depth, chroma or slot identity");
    }
  }
  std::puts("Planar provider upload passed at both depths and chroma modes");
}

// Exercise both slots and live range/transfer changes on one SDR display.
// The headless target stores RGB10 so we can compare before RGB8 quantization.
static void toneTest() {
  ToneMap tone;
  tone_init(&tone);
  constexpr int w = 256, n = w * w;
  std::unique_ptr<M7Display> d(m7_display_open_input(
      nullptr, 0x80000, w, w, 0, 1, 0, 0, nullptr, 0, 0, M7_INPUT_DECODER));
  require(bool(d), SDL_GetError());
  std::vector<uint16_t> planes(3 * n);
  auto render = [&](int flags, int y, int u, int v, uint32_t want) {
    std::fill_n(planes.data(), n, y);
    std::fill_n(planes.data() + n, n, u);
    std::fill_n(planes.data() + 2*n, n, v);
    const uint32_t blue = 0xff0000ff;
    if (m7_display_upload(d.get(), reinterpret_cast<const uint8_t *>(planes.data()),
                          planes.size() * sizeof(uint16_t)) != 1 ||
        m7_display_draw(d.get(), flags, 0, &blue, 1, 1, 1, 0, nullptr, -1) ||
        m7_display_present(d.get()))
      throw SDL_GetError();
    VK(vkDeviceWaitIdle(d->device));
    const auto rgb = readback(*d);
    require((rgb[8*w+8] & 0x3fffffff) == 1023u << 20, "tone mapping changed SDR HUD");
    for (int shift : {0, 10, 20})
      require(std::abs(int((rgb[n/2] >> shift) & 1023) -
                       int((want >> shift) & 1023)) <= 1, "PQ to SDR pixel mismatch");
  };
  constexpr uint32_t gray = 1 + (1 << 10) + (1 << 20);
  render(1, 64, 512, 512, 0);
  render(1, 940, 512, 512, tone_pixel(&tone, 1023 * gray));
  render(3, 594, 512, 512, tone_pixel(&tone, 594 * gray));
  // BT.2020 full-range (Y, Cb, Cr) = (500, -50, 40).
  render(3, 500, 462, 552, tone_pixel(&tone, 559 | (485 << 10) | (406 << 20)));
  render(2, 594, 512, 512, 594 * gray);
  std::puts("Vulkan PQ to SDR, transfer switch and HUD passed");
}

// Simulate a plugin recording transfer commands on the presenter's device.
// Both source and target keep GENERAL layout throughout the callback.
static void pluginCopy(const M7DrawFrameV1 *frame, const M7ImageV1 &image) {
  const auto &context = *static_cast<const M7VulkanFrameV1 *>(frame->context);
  const auto &target = *static_cast<const M7VulkanImageV1 *>(frame->target);
  const auto &source = *static_cast<const M7VulkanImageV1 *>(image.view);
  VkImageBlit blit{};
  blit.srcSubresource = blit.dstSubresource = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 0, 1};
  blit.srcOffsets[1] = {int(image.width), int(image.height), 1};
  blit.dstOffsets[1] = {int(frame->width), int(frame->height), 1};
  vkCmdBlitImage(context.command, source.image, VK_IMAGE_LAYOUT_GENERAL,
                 target.image, VK_IMAGE_LAYOUT_GENERAL, 1, &blit, VK_FILTER_NEAREST);
}

static void pluginTest(bool hdr) {
  std::unique_ptr<M7Display> d(m7_display_open_input(nullptr, 0x40000, 256, 256,
      hdr, 1, 0, 0, nullptr, 0, 0, M7_INPUT_DECODER));
  require(bool(d), SDL_GetError());
  auto *device = static_cast<M7VulkanDeviceV1 *>(m7_display_draw_device(d.get()));
  require(device && device->device == d->device && device->get_proc, "missing Vulkan draw device");
  SourceInput source{};
  source.name = "core.video-source.test";
  source.context = &hdr;
  source.read = [](void *context, uint64_t, M7SourceImageV1 *out) {
    static const uint8_t green[] = {0, 128, 0, 128};
    static const uint8_t dark[] = {0, 8, 0, 128};
    *out = {sizeof(*out), 1, 1, M7_SOURCE_RGBA8, 4,
            *static_cast<bool *>(context) ? dark : green, nullptr, 1};
    return 1;
  };
  LayerInput layer{};
  layer.id = "core.video-draw.test";
  layer.flags = M7_DRAW_PICTURE;
  layer.run = [](void *, const M7DrawFrameV1 *frame, M7LayerV1 *state) {
    auto *src = m7_find_image(frame, M7_IMAGE_SOURCE, "core.video-source.test");
    auto *picture = m7_find_image(frame, M7_IMAGE_PICTURE, nullptr);
    if (!src || !picture || picture->content[2] != .5f ||
        bool(frame->fresh) != (frame->id == 1)) return -1;
    if (!frame->fresh) return 0; // Retain both the surface and its input region.
    pluginCopy(frame, *src);
    *state = {sizeof(*state), M7_LAYER_POINTER, {0, 0, 1, .5f}};
    return 1;
  };
  DrawInputs in{};
  in.moves = in.layers = in.sources = 1;
  in.layer = &layer;
  in.source = &source;
  in.view = {{.5f, 0, .5f, 1}, {0, 0, .5f, 1}};
  in.effect.flags = M7_DRAW_PREVIOUS;
  in.effect.run = [](void *, const M7DrawFrameV1 *frame) {
    auto *picture = m7_find_image(frame, M7_IMAGE_PICTURE, nullptr);
    auto *previous = m7_find_image(frame, M7_IMAGE_PREVIOUS, nullptr);
    const auto expected = m7_generated(frame->frame) ? 1 : frame->id - 1;
    if (!picture || picture->id != frame->id ||
        (expected ? !previous || previous->id != expected : previous != nullptr))
      return -1;
    pluginCopy(frame, previous ? *previous : *picture);
    return 1;
  };

  std::vector<uint16_t> planes(256 * 256 * 3 / 2, 512);
  for (unsigned id = 1; id <= 4; ++id) {
    // First original is white on the right. Two black frames exercise
    // previous-picture access, including a second use of the first slot.
    // Turn off all plugins on the last picture and check its full extent.
    std::fill_n(planes.begin(), 256 * 256, id == 4 ? 940 : 64);
    if (id == 1)
      for (int row = 0; row < 256; ++row)
        std::fill_n(planes.begin() + row * 256 + 128, 128, 940);
    if (m7_display_upload(d.get(), reinterpret_cast<const uint8_t *>(planes.data()),
                          planes.size() * sizeof(uint16_t)) != 1)
      throw SDL_GetError();
    const uint32_t blue = 0xff0000ff;
    M7FrameMeta meta{{id, id * 1500, 1, 0}};
    in.ran = 0;
    if (id < 4) m7_display_set_draw(d.get(), &in, id, id * 16667);
    int result = m7_display_draw_frame(d.get(), hdr, 0, &blue, 1, 1, 1, id, nullptr, -1, &meta);
    m7_display_set_draw(d.get(), nullptr, 0, 0);
    require(!result, SDL_GetError());
    m7_display_finish_draw(d.get());
    auto pixels = readback(*d);
    auto check = [&](int x, int y, int r, int g, int b) {
      uint32_t p = pixels[y*256 + x];
      require(std::abs(int(p & 1023) - r) <= 3 &&
              std::abs(int((p >> 10) & 1023) - g) <= 3 &&
              std::abs(int((p >> 20) & 1023) - b) <= 3,
              "Vulkan draw pixel mismatch");
    };
    // Opaque blue HUD above everything else (203 nit white in HDR).
    if (hdr) check(8, 8, 296, 201, 582);
    else check(8, 8, 0, 0, 1023);
    if (id == 4) {
      require(!in.ran, "unexpected plugin callback");
      check(9, 8, 1023, 1023, 1023);
      check(255, 255, 1023, 1023, 1023);
      continue;
    }
    require(in.ran && source.result == 1 && in.effect.result == 1 &&
            layer.result == int(id == 1) && layer.shown == M7_LAYER_POINTER &&
            layer.area[3] == .5f, "Vulkan plugin callback failed");
    // Dark sRGB green (8/128) at 203 nits, converted to BT.2020 PQ
    // and premultiplied again. SDR uses the original full green.
    auto layerOver = [&](int x, int under) {
      if (hdr) check(x, 127, under + 53, under + 76, under + 31);
      else check(x, 127, under, under + 514, under);
    };
    layerOver(128, 0); // Layer over a black bar.
    check(128, 128, 0, 0, 0);
    if (id <= 2) {
      check(127, 128, 1023, 1023, 1023);
      layerOver(127, 509);
      if (id == 1) {
        // A redraw has its own ID but must not advance the source history.
        in.ran = 0;
        m7_display_set_draw(d.get(), &in, 99, 25000);
        int redrawn = m7_display_redraw(d.get());
        m7_display_set_draw(d.get(), nullptr, 0, 0);
        m7_display_finish_draw(d.get());
        require(!redrawn && in.ran && in.effect.result == 1 && layer.result == 0 &&
                readback(*d) == pixels, "redraw changed the picture");
      }
    } else {
      check(127, 128, 0, 0, 0);
      layerOver(127, 0);
    }
  }
  std::printf("Vulkan draw (%s): source, effect, previous, viewport, redraw, retained layer, pointer, HUD and bypass passed\n",
              hdr ? "HDR" : "SDR");
}

// The stock decoder and presenter must share one device even when a CPU
// filter requires readback. Feed fixture.cpp's ramps, then blacken half.
static void filteredTest(const char *file, bool ten, bool full) {
  constexpr int w = 1280, h = 720, y = w * h;
  const int profile = 0x10000 << (int(ten) * 2 + int(full));
  std::unique_ptr<M7Display> d(m7_display_open_input(
      nullptr, profile, w, h, ten, 1, 0, 0, nullptr, 0, 0, M7_INPUT_FILTER));
  if (!d) throw SDL_GetError();
  std::vector<uint8_t> planes((full ? 3*y : y + y/2) * (ten ? 2 : 1));
  std::ifstream in(file, std::ios::binary);
  for (int frame = 0; frame < 5; ++frame) {
    auto wire = unit(in);
    M7PyroPacket packet{uint32_t(wire.size()), M7_PYRO_RECORD_START};
    if (m7_display_readback(d.get(), wire.data(), wire.size(), &packet, 1, 1,
                            planes.data(), planes.size()) != int(planes.size()))
      throw SDL_GetError();
    if (ten) {
      for (size_t i = 1; i < planes.size(); i += 2)
        require(planes[i] <= 3, "CPU planes are not right-aligned 10-bit");
      for (int i = 0; i < y/2; ++i) {
        planes[2*i] = 64;
        planes[2*i+1] = 0;
      }
    } else std::fill_n(planes.data(), y/2, 16);
    if (m7_display_upload(d.get(), planes.data(), planes.size()) != 1 ||
        m7_display_draw(d.get(), ten, 0, nullptr, 0, 0, 0, 0, nullptr, -1) ||
        m7_display_present(d.get()))
      throw SDL_GetError();
    VK(vkDeviceWaitIdle(d->device));
    const auto rgb = readback(*d);
    for (int i = 0; i < y; i += 113) {
      const int code = i < y/2 ? 0 : (i % w + frame * 37) % 210;
      const int want = int(std::round(code * 1023. / 219));
      for (int shift : {0, 10, 20})
        require(std::abs(int((rgb[i] >> shift) & 1023) - want) < 65,
                "CPU-filtered picture was lost or stale");
    }
  }
  std::puts("Shared-device decode, filter and re-upload passed");
}

int main(int argc, char **argv) try {
  if (argc == 5 && !std::strcmp(argv[1], "filtered")) {
    filteredTest(argv[4], std::atoi(argv[2]), std::atoi(argv[3]));
    return 0;
  }
  if (argc == 2 && !std::strcmp(argv[1], "plugins")) {
    pluginTest(false);
    pluginTest(true);
    return 0;
  }
  if (argc == 2 && !std::strcmp(argv[1], "planar")) {
    planarTest();
    toneTest();
    return 0;
  }
  if (argc == 3 && !std::strcmp(argv[1], "swaps")) {
    swapMotionTest(argv[2]);
    return 0;
  }
  if (argc == 2 && !std::strcmp(argv[1], "metadata")) {
    metadataTest();
    return 0;
  }
  if (argc == 5 && !std::strcmp(argv[1], "motion")) {
    motionTest(argv[4], std::atoi(argv[2]), std::atoi(argv[3]));
    return 0;
  }
  if (argc == 3 && !std::strcmp(argv[1], "projection")) {
    projectionTest(argv[2]);
    return 0;
  }
  if (argc == 5 && !std::strcmp(argv[1], "diagonal")) {
    diagonalTest(argv[4], std::atoi(argv[2]), std::atoi(argv[3]));
    return 0;
  }
  if (argc == 5 && !std::strcmp(argv[1], "ramps")) {
    ramps(argv[4], std::atoi(argv[2]), std::atoi(argv[3]));
    return 0;
  }
  if (argc != 3 && argc != 4)
    return 2;
  int n = std::atoi(argv[2]);
  require(n > 0, "expected frame count");
  std::ifstream in(argv[1], std::ios::binary);
  const bool paced = argc == 3 && std::getenv("SOOKI_BENCH_116");
  const bool moving = std::getenv("SOOKI_BENCH_MOTION") != nullptr;
  const bool subsampled = std::getenv("SOOKI_BENCH_420") != nullptr;
  // The single-picture CPU reference below requires full-size chroma planes.
  require(!subsampled || moving, "use SOOKI_BENCH_MOTION with a 4:2:0 motion clip");
  std::vector<uint8_t> bytes, other;
  if (moving) {
    bytes = unit(in);
    other = unit(in);
  } else {
    bytes.assign(std::istreambuf_iterator<char>(in), {});
  }
  require(!bytes.empty(), "expected a 3840x2160 PyroWave access unit");
  constexpr int W = 3840, H = 2160, N = W * H;
  SDL_Window *window = nullptr;
  if (argc == 4) {
    require(!std::strcmp(argv[3], "hdr") || !std::strcmp(argv[3], "sdr"),
            "expected hdr or sdr");
    require(SDL_Init(SDL_INIT_VIDEO), SDL_GetError());
    window =
        SDL_CreateWindow("Tsuki GPU test", W, H,
                         SDL_WINDOW_HIGH_PIXEL_DENSITY |
                             SDL_WINDOW_FULLSCREEN | SDL_WINDOW_VULKAN);
    require(window, "window");
  }
  const bool pq = !window || !std::strcmp(argv[3], "hdr");
  const bool repair = std::getenv("SOOKI_BENCH_REPAIR") != nullptr;
  std::unique_ptr<M7Display> d(
      m7_display_open(window, subsampled ? 0x40000 : 0x80000, W, H, pq, 1, repair, 0, nullptr, 0,
                      paced || std::getenv("SOOKI_BENCH_DECK_HOLD") ? 116 : 0));
  std::printf("3840x2160 %s RGB10, %s, FSR %s\n", subsampled ? "420" : "444",
              moving ? "alternating motion" : "repeated unit",
              repair ? "forced on every measured frame" : "off");
  if (!d)
    throw SDL_GetError();
  require(d->extent.width == W && d->extent.height == H,
          "expected real 4K target");
  require(m7_display_decode(d.get(), nullptr, 0, nullptr, 0, 0) ==
              M7_PYRO_SKIP_FRAME,
          "invalid frame did not skip");
  using Clock = std::chrono::steady_clock;
  std::vector<uint64_t> decode, draw, totalUs;
  auto start = Clock::now();
  for (int i = -12; i < n; ++i) {
    if (window)
      SDL_PumpEvents();
    if (!i) {
      VK(vkDeviceWaitIdle(d->device));
      start = Clock::now();
    }
    if (paced && i >= 0)
      std::this_thread::sleep_until(start + std::chrono::microseconds(i * 1000000LL / 116));
    const auto &wire = moving && (i & 1) ? other : bytes;
    if (m7_display_decode(d.get(), wire.data(), wire.size(), nullptr, 0, 0) !=
        1)
      throw SDL_GetError();
    if (i >= 0 && d->decodeUs) {
      decode.push_back(d->decodeUs);
      draw.push_back(d->drawUs);
      totalUs.push_back(m7_display_original_time(d.get()));
    }
    uint32_t hud = 0xffffffff;
    if (m7_display_draw(d.get(), pq, repair && i > -12 ? .75f : 0.f, &hud,
                        i < 0 ? 1 : 0, i < 0 ? 1 : 0, 1, 1, nullptr, -1))
      throw SDL_GetError();
    if (m7_display_present(d.get()))
      throw SDL_GetError();
  }
  VK(vkDeviceWaitIdle(d->device));
  double sec = std::chrono::duration<double>(Clock::now() - start).count();
  std::printf("%d frames, %.3f ms/frame, %.2f fps (%s)\n", n, sec * 1000 / n,
              n / sec, window ? "WSI submissions" : "GPU completed offscreen");
  if (window) {
    d.reset();
    SDL_DestroyWindow(window);
    SDL_Quit();
    return 0;
  }
  if (!totalUs.empty()) {
    auto report = [](const char *label, std::vector<uint64_t> &v) {
      std::sort(v.begin(), v.end());
      std::printf(
          "%s GPU us: median %lu p95 %lu p99 %lu above 8333 us %zu/%zu\n",
          label, v[v.size() / 2], v[v.size() * 95 / 100],
          v[v.size() * 99 / 100],
          size_t(v.end() - std::upper_bound(v.begin(), v.end(), 8333)),
          v.size());
    };
    report("decode", decode);
    report("draw", draw);
    report("sum", totalUs);
  }
  // Compare separate builds before the reference path rounds R16 to 10 bits.
  // With alternating motion, run both even and odd counts to cover both units.
  const char *dump = std::getenv("SOOKI_BENCH_DUMP");
  if (moving && !dump)
    return 0; // Pixel accuracy is checked by motionTest.
  require(!subsampled, "raw comparison requires full-size chroma planes");
  auto pixels = readback(*d);
  std::vector<uint16_t> original[3];
  for (int j = 0; j < 3; j++)
    original[j] = readback<uint16_t>(*d, j);
  if (dump) {
    std::ofstream output(dump, std::ios::binary);
    auto write = [&](const auto &plane) {
      output.write(reinterpret_cast<const char *>(plane.data()),
                   plane.size() * sizeof(plane[0]));
    };
    write(pixels);
    for (const auto &plane : original)
      write(plane);
    output.close();
    require(output.good(), "could not write RGB10 and R16 comparison frame");
    return 0;
  }
  d.reset();
  std::unique_ptr<Provider, decltype(&m7_pyro_close)> ref(
      m7_pyro_open_v2(0x80000, W, H), m7_pyro_close);
  std::vector<uint16_t> yuv(3 * N);
  require(ref && m7_pyro_decode(ref.get(), bytes.data(), bytes.size(),
                                reinterpret_cast<uint8_t *>(yuv.data()),
                                6 * N) == 6 * N,
          "reference decode failed");
  int rounds = std::min(90, n);
  start = Clock::now();
  for (int i = 0; i < rounds; i++)
    require(m7_pyro_decode(ref.get(), bytes.data(), bytes.size(),
                           reinterpret_cast<uint8_t *>(yuv.data()),
                           6 * N) == 6 * N,
            "readback failed");
  sec = std::chrono::duration<double>(Clock::now() - start).count();
  std::printf(
      "CPU readback path, decode only: %d frames %.3f ms/frame %.2f fps\n",
      rounds, sec * 1000 / rounds, rounds / sec);
  int worst = 0, rawWorst = 0, planeWorst = 0;
  uint64_t mismatches = 0;
  double total = 0;
  for (int i = 0; i < N; ++i) {
    for (int j = 0; j < 3; ++j) {
      auto code = int((original[j][i] * 1023u + 32767) / 65535);
      auto diff = std::abs(code - int(yuv[i + j * N]));
      mismatches += diff != 0;
      planeWorst = std::max(planeWorst, diff);
    }
    double a = (original[0][i] * (1023. / 65535.) - 64) / 876.;
    double b = (original[1][i] * (1023. / 65535.) - 512) / 896.;
    double c = (original[2][i] * (1023. / 65535.) - 512) / 896.;
    double raw[] = {a + 1.4746 * c, a - .164553 * b - .571353 * c,
                    a + 1.8814 * b};
    double y = (yuv[i] - 64) / 876., u = (yuv[i + N] - 512) / 896.,
           v = (yuv[i + 2 * N] - 512) / 896.;
    double rgb[] = {y + 1.4746 * v, y - .164553 * u - .571353 * v,
                    y + 1.8814 * u};
    for (int j = 0; j < 3; ++j) {
      int delta = std::abs(int((pixels[i] >> (j * 10)) & 1023) -
                           int(std::round(std::clamp(rgb[j], 0., 1.) * 1023)));
      total += delta;
      worst = std::max(worst, delta);
      rawWorst = std::max(
          rawWorst,
          std::abs(int((pixels[i] >> (j * 10)) & 1023) -
                   int(std::round(std::clamp(raw[j], 0., 1.) * 1023))));
    }
  }
  std::printf("RGB10 vs rounded 10-bit CPU path: max %d mean %.4f codes\n",
              worst, total / (3 * N));
  std::printf(
      "RGB10 vs R16 input: max %d, packed planes vs CPU: %lu changed max %d\n",
      rawWorst, (unsigned long)mismatches, planeWorst);
  require(!mismatches, "decoded GPU planes differ from packed CPU reference");
  require(rawWorst <= 1, "RGB10 conversion differs from decoded R16 inputs");
  // At most half a code of input rounding per channel before matrix expansion.
  require(worst <= 2, "GPU output mismatch");
  return 0;
} catch (const char *reason) {
  std::fprintf(stderr, "test failed: %s\n", reason);
  return 1;
}
