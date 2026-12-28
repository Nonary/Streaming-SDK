// The viewer owns Vulkan except during a worker handoff. Only presentation
// waits for the Wayland pacing gate.
#include <volk.h>
#include "deck_performance.h"

#include "motion.comp.h"
#include "present.h"
#include "present_worker.h"
#include "present_timing.h"
#include "repair.frag.h"
#include "measured.frag.h"
#include "resolve.frag.h"
#include "shared.h"
#include "video.frag.h"
#include "video.vert.h"
#include <SDL3/SDL_vulkan.h>
#include <algorithm>
#include <cstdio>
#include "../colour.h"
#include "../fsr_trace.h"
#include <cinttypes>
#include <cstring>
#include <memory>
#include <vector>

namespace tsuki_vk {
void require(bool ok, const char *why) {
  if (!ok)
    throw why;
}
void check(VkResult result, const char *what) {
  if (result != VK_SUCCESS) {
    std::fprintf(stderr, "[vulkan] %s: %d\n", what, result);
    throw what;
  }
}
#define VK(call) check((call), #call)
constexpr VkImageSubresourceRange color = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0,
                                           1};
constexpr uint64_t timeout = 2000000000;
constexpr size_t hudWords = 1180 * 676 + 100;
constexpr size_t lutWords = 1024;
// video.frag binding 1: luma, overlay, ST 2084 and SDR curves, optional counters.
constexpr size_t toneWords = 1024 + 4096;
constexpr size_t counterOffset = hudWords + toneWords; // relative to Slot::mapped
constexpr size_t counterWords = 256;
constexpr VkShaderStageFlags videoStages =
    VK_SHADER_STAGE_COMPUTE_BIT | VK_SHADER_STAGE_FRAGMENT_BIT;
constexpr VkPipelineStageFlags2 videoReads =
    VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT | VK_PIPELINE_STAGE_2_FRAGMENT_SHADER_BIT;
constexpr VkFormat fieldFormat = VK_FORMAT_R16G16B16A16_SFLOAT;

// Opt-in experiment for AMD. The codec's 8-bit SSBO path avoids graphics-
// initialized linear image aliases. Its timestamp mask is shared by all queues.
uint32_t decodeFamily(const char *optIn, uint32_t vendor, bool storage8,
                      const std::vector<VkQueueFamilyProperties> &queues,
                      uint32_t graphics) {
  if (!optIn || std::strcmp(optIn, "1") || vendor != 0x1002 || !storage8)
    return graphics;
  for (uint32_t i = 0; i < queues.size(); ++i) {
    const auto &q = queues[i];
    if (q.queueCount && (q.queueFlags & VK_QUEUE_COMPUTE_BIT) &&
        !(q.queueFlags & VK_QUEUE_GRAPHICS_BIT) && q.timestampValidBits &&
        q.timestampValidBits == queues[graphics].timestampValidBits)
      return i;
  }
  return graphics;
}
struct Settings {
  int ten, pq, hdr;
  float scale;
  int w, h, graph;
  float phase;
  VkExtent2D output;
  float intervalRatio;
  // Keep in sync with the motion and resolve push constants.
  enum FieldUse : int { Normal, Adjacent, Recheck } fieldUse;
  // Distance to the previous search, in frames and current pair durations.
  float steps, periods;
};
static_assert(sizeof(Settings) == 56);
static_assert(sizeof(M7Hdr) == 26);

// The two plane slots always hold originals. The grid can be older because
// an uncorrected picture skips both motion passes. Never use a different
// epoch, format or a missing picture to infer the speed of the current pair.
struct MotionHistory {
  uint32_t sequence{}, rtp{}, hdr{};
  uint32_t fieldSequence{}, fieldTicks{}, fieldRtp{};
  bool valid{};

  void advance(const M7FrameMeta *frame, Settings &settings) {
    if (!frame || !frame->tags[2] || frame->lost_packets) {
      *this = {};
      return;
    }
    // Unsigned differences handle wrap in both counters.
    const uint32_t current = frame->tags[0];
    const uint32_t ticks = frame->tags[1] - rtp;
    const bool pair = valid && current == sequence + 1 &&
                      frame->tags[3] == hdr && ticks && ticks <= 4500;
    // After two intervening originals, start a fresh search. A recent
    // vector can still be checked against this pair for up to 150 ms.
    constexpr uint32_t maxAge = 150 * 90;
    if (!pair || frame->tags[1] - fieldRtp > maxAge)
      fieldTicks = 0;
    if (fieldTicks) {
      settings.intervalRatio = float(ticks) / fieldTicks;
      settings.steps = float(current - fieldSequence);
      settings.periods = float(frame->tags[1] - fieldRtp) / ticks;
      if (current - fieldSequence > 3)
        settings.fieldUse = Settings::Recheck;
      else if (current == fieldSequence + 1)
        settings.fieldUse = Settings::Adjacent;
    }
    if (settings.phase != 0) {
      fieldSequence = current;
      fieldRtp = frame->tags[1];
      fieldTicks = pair ? ticks : 0;
    }
    valid = true;
    sequence = current;
    rtp = frame->tags[1];
    hdr = frame->tags[3];
  }
};

struct Image {
  VkImage image{};
  VkDeviceMemory memory{};
  VkImageView view{};
  VkSemaphore ready{}; // Per swapchain image, reused only after reacquisition.
};
struct Slot {
  VkCommandBuffer decode{}, draw{};
  VkFence fence{}, decoded{};
  VkSemaphore acquired{};
  VkSemaphore planesReady{}, historyDone{};
  bool decodePending{};
  Image planes[3]{};
  pyrowave_gpu_buffers buffers{};
  VkBuffer hud{};
  VkDeviceMemory memory{};
  uint32_t *mapped{};
  // Only present for a planar provider. The per-slot draw fence protects
  // both this upload area and the existing mapped HUD.
  VkDeviceSize uploadOffset[3]{};
  size_t planeBytes[3]{};
  uint64_t revision{};
  VkQueryPool timestamps{};
  unsigned recordedQueries{};
  bool motionMeasured{}, staged{}, interpolated{};
  // Original plus up to six projections can reuse the same retired slot.
  uint64_t traceIds[7]{};
  uint64_t originalId{}, decodeCall{}, projectionCall{};
  uint32_t measuredPixels{};
  bool measuredPass{};
  VkDescriptorSet descriptors{};
};
void transition(VkCommandBuffer cmd, VkImage image, VkImageLayout oldLayout,
                VkImageLayout layout, VkPipelineStageFlags2 src,
                VkAccessFlags2 writes, VkPipelineStageFlags2 dst,
                VkAccessFlags2 access) {
  VkImageMemoryBarrier2 b{VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER_2};
  b.srcStageMask = src;
  b.srcAccessMask = writes;
  b.dstStageMask = dst;
  b.dstAccessMask = access;
  b.oldLayout = oldLayout;
  b.newLayout = layout;
  b.srcQueueFamilyIndex = b.dstQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED;
  b.image = image;
  b.subresourceRange = color;
  VkDependencyInfo info{VK_STRUCTURE_TYPE_DEPENDENCY_INFO};
  info.imageMemoryBarrierCount = 1;
  info.pImageMemoryBarriers = &b;
  vkCmdPipelineBarrier2(cmd, &info);
}
void begin(VkCommandBuffer cmd) {
  VK(vkResetCommandBuffer(cmd, 0));
  VkCommandBufferBeginInfo info{VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO};
  info.flags = VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT;
  VK(vkBeginCommandBuffer(cmd, &info));
}
} // namespace tsuki_vk
using namespace tsuki_vk;

#include "composite.h"
#include "draw_vulkan_stage.h"

struct M7Display {
  std::unique_ptr<PluginStage> plugins;
  PluginPass pass{};
  float hudScale = 1.f;
  DeckPerformance performance;
  SDL_Window *window{};
  bool ten{}, hdr{}, vsync{}, rebuild{}, smoothing{}, hasHistory{},
      historyRead{};
  VkInstance instance{};
  VkPhysicalDevice gpu{};
  VkDevice device{};
  VkQueue queue{}, compute{};
  VkSurfaceKHR surface{};
  VkSwapchainKHR chain{};
  VkSurfaceFormatKHR format{};
  VkExtent2D extent{}, drawable{}, tileGrid{};
  uint32_t index{};
  std::vector<Image> targets;
  VkCommandPool pool{}, computePool{};
  VkDescriptorPool descriptors{};
  VkDescriptorSetLayout setLayout{};
  VkPipelineLayout layout{};
  VkPipeline pipeline{}, motion{}, resolve{}, repair{};
  Image candidates{}, field{}, fallback{};
  PresentWorker worker;
  bool timedFifo{}, playout{};
  bool bufferedFifo{};
  uint64_t (*serviceClock)(){};
  uint64_t retiredId{}, retiredReady{}, realService{}, projectionService{};
  VkCommandBuffer speculative{};
  VkFence rendered{};
  Slot *reading{};
  bool prepared{}, motionPrepared{}, copySupported{};
  uint64_t motionUs{}, finishUs{}, interpolationUs{};
  float preparedPhase{};
  unsigned preparedStep{};
  bool fieldReady{};
  MotionHistory history{};
  VkShaderModule vert{}, frag{};
  VkSampler sampler{};
  Slot slots[2]{};
  Settings lastSettings{};
  bool canPredict{};
  unsigned projectedSteps{};
  bool measurePixels{};
  uint32_t retiredPixels{}, changedPixels{};
  uint32_t filterSettings[2]{};
  unsigned current{};
  uint64_t decodeSubmit{}, traceDecodeSubmit{}, acquireStart{}, acquireEnd{}, drawSubmit{}, traceId{};
  PFN_vkGetCalibratedTimestampsKHR deviceClock{};
  float tickNs{};
  uint64_t tickMask{}, decodeUs{}, drawUs{}, projectionUs{}, originalUs{};
  Provider *codec{};
  int input = M7_INPUT_DIRECT;

  // PyroWave borrows these structures for the entire device lifetime.
  VkApplicationInfo app{VK_STRUCTURE_TYPE_APPLICATION_INFO};
  std::vector<const char *> extensions;
  VkInstanceCreateInfo ici{VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO};
  std::vector<const char *> deviceExtensions;
  PFN_vkSetHdrMetadataEXT setMetadata{};
  M7Hdr mastering{}, applied{};
  PresentTiming timing;
  float priority = 1.f;
  VkDeviceQueueCreateInfo qci[2]{};
  VkPhysicalDeviceFeatures2 features{
      VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_FEATURES_2};
  VkPhysicalDeviceVulkan11Features f11{
      VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VULKAN_1_1_FEATURES};
  VkPhysicalDeviceVulkan12Features f12{
      VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VULKAN_1_2_FEATURES};
  VkPhysicalDeviceVulkan13Features f13{
      VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VULKAN_1_3_FEATURES};
  VkDeviceCreateInfo dci{VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO};

  void release(Image &i, bool owned = true) {
    vkDestroySemaphore(device, i.ready, nullptr);
    vkDestroyImageView(device, i.view, nullptr);
    if (owned)
      vkDestroyImage(device, i.image, nullptr);
    vkFreeMemory(device, i.memory, nullptr);
  }
  void clearTargets() {
    if (plugins) plugins->clear(*this);
    prepared = false;
    release(fallback);
    fallback = {};
    for (auto &t : targets)
      release(t, !window);
    targets.clear();
    if (chain)
      vkDestroySwapchainKHR(device, chain, nullptr);
    chain = {};
  }
  ~M7Display() {
    worker.stop();
    if (timing.timed)
      std::fprintf(stderr, "[vulkan] %llu adaptive present timestamps\n",
                   (unsigned long long)timing.timed);
    if (device) {
      if (timing.traceClock) m7_display_end_trace(this);
      else vkDeviceWaitIdle(device);
      if (plugins) plugins->composite.destroy();
      m7_pyro_close(codec);
      vkDestroyFence(device, rendered, nullptr);
      vkDestroyCommandPool(device, pool, nullptr);
      vkDestroyCommandPool(device, computePool, nullptr);
      vkDestroyPipeline(device, pipeline, nullptr);
      vkDestroyPipeline(device, motion, nullptr);
      vkDestroyPipeline(device, resolve, nullptr);
      vkDestroyPipeline(device, repair, nullptr);
      vkDestroyShaderModule(device, vert, nullptr);
      vkDestroyShaderModule(device, frag, nullptr);
      vkDestroyPipelineLayout(device, layout, nullptr);
      vkDestroyDescriptorPool(device, descriptors, nullptr);
      vkDestroyDescriptorSetLayout(device, setLayout, nullptr);
      vkDestroySampler(device, sampler, nullptr);
      release(candidates);
      release(field);
      for (auto &s : slots) {
        for (auto &p : s.planes)
          release(p);
        vkDestroyQueryPool(device, s.timestamps, nullptr);
        vkDestroyFence(device, s.fence, nullptr);
        vkDestroyFence(device, s.decoded, nullptr);
        vkDestroySemaphore(device, s.acquired, nullptr);
        vkDestroySemaphore(device, s.planesReady, nullptr);
        vkDestroySemaphore(device, s.historyDone, nullptr);
        if (s.mapped)
          vkUnmapMemory(device, s.memory);
        vkDestroyBuffer(device, s.hud, nullptr);
        vkFreeMemory(device, s.memory, nullptr);
      }
      clearTargets();
      vkDestroyDevice(device, nullptr);
    }
    if (surface)
      vkDestroySurfaceKHR(instance, surface, nullptr);
    if (instance)
      vkDestroyInstance(instance, nullptr);
  }
  bool selectGpu(VkPhysicalDevice candidate, const char *optIn) {
    VkPhysicalDeviceProperties props;
    vkGetPhysicalDeviceProperties(candidate, &props);
    if (props.apiVersion < VK_API_VERSION_1_3 ||
        (props.deviceType == VK_PHYSICAL_DEVICE_TYPE_CPU && window &&
         (!SDL_getenv("STREAMING_TEST_VULKAN_CPU") ||
          std::strcmp(SDL_getenv("STREAMING_TEST_VULKAN_CPU"), "1"))))
      return false;
    uint32_t count = 0;
    vkGetPhysicalDeviceQueueFamilyProperties(candidate, &count, nullptr);
    std::vector<VkQueueFamilyProperties> queues(count);
    vkGetPhysicalDeviceQueueFamilyProperties(candidate, &count, queues.data());
    const unsigned flags = VK_QUEUE_GRAPHICS_BIT | VK_QUEUE_COMPUTE_BIT;
    for (uint32_t i = 0; i < count; ++i) {
      if ((queues[i].queueFlags & flags) != flags)
        continue;
      VkBool32 supported = VK_TRUE;
      if (surface)
        VK(vkGetPhysicalDeviceSurfaceSupportKHR(candidate, i, surface,
                                                &supported));
      if (!supported)
        continue;
      features.pNext = &f11;
      f11.pNext = &f12;
      f12.pNext = &f13;
      vkGetPhysicalDeviceFeatures2(candidate, &features);
      VkPhysicalDeviceSubgroupProperties subgroup{VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_SUBGROUP_PROPERTIES};
      VkPhysicalDeviceProperties2 properties{VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PROPERTIES_2};
      properties.pNext = &subgroup;
      vkGetPhysicalDeviceProperties2(candidate, &properties);
      measurePixels = smoothing && features.features.fragmentStoresAndAtomics &&
          (subgroup.supportedStages & VK_SHADER_STAGE_FRAGMENT_BIT) &&
          (subgroup.supportedOperations & VK_SUBGROUP_FEATURE_BALLOT_BIT);
      if (!f13.dynamicRendering || !f13.synchronization2 ||
          !f13.subgroupSizeControl || !f13.computeFullSubgroups ||
          !f12.timelineSemaphore)
        continue;
      unsigned bits = queues[i].timestampValidBits;
      if (bits) {
        tickNs = props.limits.timestampPeriod;
        tickMask = UINT64_MAX >> (64 - bits);
      }
      gpu = candidate;
      qci[0] = {VK_STRUCTURE_TYPE_DEVICE_QUEUE_CREATE_INFO};
      qci[0].queueFamilyIndex = i;
      qci[0].queueCount = 1;
      qci[0].pQueuePriorities = &priority;
      qci[1] = qci[0];
      qci[1].queueFamilyIndex = decodeFamily(optIn, props.vendorID,
                                            f12.storageBuffer8BitAccess, queues, i);
      std::fprintf(stderr, "[vulkan] %s\n", props.deviceName);
      return true;
    }
    return false;
  }
  void selectSurface(const std::vector<VkSurfaceFormatKHR> &formats, bool colorSpaces) {
    // Prefer native HDR10 regardless of driver enumeration order. Color space
    // and mastering metadata describe the swapchain, not the decoded planes.
    if (hdr && colorSpaces) {
      for (auto f : formats) {
        if (f.colorSpace == VK_COLOR_SPACE_HDR10_ST2084_EXT &&
            (f.format == VK_FORMAT_A2B10G10R10_UNORM_PACK32 ||
             f.format == VK_FORMAT_A2R10G10B10_UNORM_PACK32)) {
          format = f;
          return;
        }
      }
    }
    for (auto f : formats) {
      if (f.colorSpace == VK_COLOR_SPACE_SRGB_NONLINEAR_KHR &&
          (f.format == VK_FORMAT_B8G8R8A8_UNORM || f.format == VK_FORMAT_R8G8B8A8_UNORM)) {
        if (hdr)
          std::fprintf(stderr, "[vulkan] HDR10 unavailable, tone mapping PQ video to SDR\n");
        hdr = false;
        format = f;
        return;
      }
    }
    throw "no compatible Vulkan surface format";
  }

  void init(int width, int height, bool full, bool timed, const char *optIn) {
    bool colorSpaces = false;
    if (window) {
      auto proc = reinterpret_cast<PFN_vkGetInstanceProcAddr>(
          SDL_Vulkan_GetVkGetInstanceProcAddr());
      require(proc, "SDL Vulkan loader");
      volkInitializeCustom(proc);
      unsigned n = 0;
      const char *const *names = SDL_Vulkan_GetInstanceExtensions(&n);
      require(names, "SDL Vulkan extensions");
      extensions.assign(names, names + n);
      if (hdr) {
        uint32_t count = 0;
        VK(vkEnumerateInstanceExtensionProperties(nullptr, &count, nullptr));
        std::vector<VkExtensionProperties> available(count);
        VK(vkEnumerateInstanceExtensionProperties(nullptr, &count, available.data()));
        colorSpaces = hasExtension(available, VK_EXT_SWAPCHAIN_COLOR_SPACE_EXTENSION_NAME);
        if (colorSpaces)
          extensions.push_back(VK_EXT_SWAPCHAIN_COLOR_SPACE_EXTENSION_NAME);
      }
      if (timed && vsync)
        timing.prepareInstance(extensions);
    } else
      VK(volkInitialize());
    app.apiVersion = VK_API_VERSION_1_3;
    const char *title = window ? SDL_GetWindowTitle(window) : nullptr;
    app.pApplicationName = title && *title ? title : "Streaming SDK";
    ici.pApplicationInfo = &app;
    ici.enabledExtensionCount = extensions.size();
    ici.ppEnabledExtensionNames = extensions.data();
    VK(vkCreateInstance(&ici, nullptr, &instance));
    volkLoadInstance(instance);
    if (window)
      require(SDL_Vulkan_CreateSurface(window, instance, nullptr, &surface),
              "SDL Vulkan surface");
    uint32_t count = 0;
    VK(vkEnumeratePhysicalDevices(instance, &count, nullptr));
    std::vector<VkPhysicalDevice> devices(count);
    VK(vkEnumeratePhysicalDevices(instance, &count, devices.data()));
    for (auto candidate : devices)
      if (selectGpu(candidate, optIn))
        break;
    require(gpu, "no compatible Vulkan 1.3 graphics queue");
    dci.queueCreateInfoCount = qci[1].queueFamilyIndex == qci[0].queueFamilyIndex ? 1 : 2;
    dci.pQueueCreateInfos = qci;
    bool metadata = false;
    if (window) {
      VK(vkGetPhysicalDeviceSurfaceFormatsKHR(gpu, surface, &count, nullptr));
      std::vector<VkSurfaceFormatKHR> formats(count);
      VK(vkGetPhysicalDeviceSurfaceFormatsKHR(gpu, surface, &count,
                                              formats.data()));
      selectSurface(formats, colorSpaces);
      deviceExtensions.push_back(VK_KHR_SWAPCHAIN_EXTENSION_NAME);
      if (hdr || timing.requested) {
        VK(vkEnumerateDeviceExtensionProperties(gpu, nullptr, &count, nullptr));
        std::vector<VkExtensionProperties> available(count);
        VK(vkEnumerateDeviceExtensionProperties(gpu, nullptr, &count,
                                                available.data()));
        metadata =
            hdr && hasExtension(available, VK_EXT_HDR_METADATA_EXTENSION_NAME);
        if (metadata)
          deviceExtensions.push_back(VK_EXT_HDR_METADATA_EXTENSION_NAME);
        timing.prepareDevice(gpu, surface, available, deviceExtensions, f13);
      }
    }
    bool calibrate = timing.enabled;
    if (!calibrate && (timed || !window) &&
        !vkEnumerateDeviceExtensionProperties(gpu, nullptr, &count, nullptr)) {
      std::vector<VkExtensionProperties> available(count);
      if (!vkEnumerateDeviceExtensionProperties(gpu, nullptr, &count, available.data()) &&
          hasExtension(available, VK_KHR_CALIBRATED_TIMESTAMPS_EXTENSION_NAME)) {
        deviceExtensions.push_back(VK_KHR_CALIBRATED_TIMESTAMPS_EXTENSION_NAME);
        calibrate = true;
      }
    }
    dci.enabledExtensionCount = deviceExtensions.size();
    dci.ppEnabledExtensionNames = deviceExtensions.data();
    dci.pNext = &features;
    VkDevice created{};
    VK(vkCreateDevice(gpu, &dci, nullptr, &created));
    device = created;
    if (calibrate && vkGetPhysicalDeviceCalibrateableTimeDomainsKHR &&
        !vkGetPhysicalDeviceCalibrateableTimeDomainsKHR(gpu, &count, nullptr) && count) {
      std::vector<VkTimeDomainKHR> domains(count);
      if (!vkGetPhysicalDeviceCalibrateableTimeDomainsKHR(gpu, &count, domains.data()) &&
          std::find(domains.begin(), domains.begin()+count, VK_TIME_DOMAIN_DEVICE_KHR) != domains.begin()+count)
        deviceClock = reinterpret_cast<PFN_vkGetCalibratedTimestampsKHR>(
            vkGetDeviceProcAddr(device, "vkGetCalibratedTimestampsKHR"));
    }
    if (metadata)
      setMetadata = reinterpret_cast<PFN_vkSetHdrMetadataEXT>(
          vkGetDeviceProcAddr(device, "vkSetHdrMetadataEXT"));
    vkGetDeviceQueue(device, qci[0].queueFamilyIndex, 0, &queue);
    pyrowave_device_create_info info{};
    info.GetInstanceProcAddr = vkGetInstanceProcAddr;
    info.instance = instance;
    info.device = device;
    info.physical_device = gpu;
    info.instance_create_info = &ici;
    info.device_create_info = &dci;
    const bool asyncDecode = dci.queueCreateInfoCount == 2;
    if (input != M7_INPUT_DECODER) {
      codec = m7_shared_open(info, width, height, full, ten, asyncDecode);
      require(codec, "PyroWave shared device initialization failed");
    }
    if (asyncDecode)
      vkGetDeviceQueue(device, qci[1].queueFamilyIndex, 0, &compute);
    if (input != M7_INPUT_DIRECT)
      std::fprintf(stderr, "[vulkan] planar upload (%s)\n",
                   codec ? "CPU filters, synchronous readback" : "planar decoder");
    else
      std::fprintf(stderr, "[vulkan] PyroWave decode on %s queue, family %u\n",
                   compute ? "dedicated compute" : "graphics",
                   qci[compute ? 1 : 0].queueFamilyIndex);
    if (!window) {
      extent = {uint32_t(width), uint32_t(height)};
      format.format = VK_FORMAT_A2B10G10R10_UNORM_PACK32;
      copySupported = true;
      targets.resize(2);
      for (auto &t : targets)
        createImage(t, extent, format.format,
                    VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT |
                        VK_IMAGE_USAGE_TRANSFER_SRC_BIT | VK_IMAGE_USAGE_TRANSFER_DST_BIT);
    }
    const unsigned tile = width > 1920 || height > 1080 ? 32 : 16;
    tileGrid = {(width + tile - 1) / tile, (height + tile - 1) / tile};
    setupPipeline();
    for (auto &s : slots)
      setupSlot(s, width, height, full);
    // Allocate both sets of decode planes before the initial swapchain.
    // Five 4K scanout images can otherwise claim ~160 MiB of the Deck's
    // local heap before the planes used by every decode are allocated.
    if (window)
      resize();
    if (smoothing) {
      createImage(candidates, tileGrid, fieldFormat,
                  VK_IMAGE_USAGE_STORAGE_BIT | VK_IMAGE_USAGE_SAMPLED_BIT);
      createImage(field, tileGrid, fieldFormat,
                  VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT |
                      VK_IMAGE_USAGE_SAMPLED_BIT);
      bindHistory(slots[0], slots[1]);
      bindHistory(slots[1], slots[0]);
      if (bufferedFifo || !window) {
        setupProjection();
        reserveFallback();
      }
    }
    // A Wayland present can attach a buffer even to a hidden SDL window.
    // Only warm a visible surface. Launcher handoff waits for actual video.
    if (window && !(SDL_GetWindowFlags(window) & SDL_WINDOW_HIDDEN)) {
      beginDraw(slots[0]);
      if (fallback.image)
        render(slots[0].draw, fallback, extent, VK_NULL_HANDLE);
      render(slots[0].draw, targets[index], extent, VK_NULL_HANDLE);
      submitDraw(slots[0], 0);
      present();
    }
  }
  VkExtent2D size() {
    int w = 0, h = 0;
    SDL_GetWindowSizeInPixels(window, &w, &h);
    return {uint32_t(std::max(w, 1)), uint32_t(std::max(h, 1))};
  }
  void resize() {
    VK(vkDeviceWaitIdle(device));
    clearTargets();
    VkSurfaceCapabilitiesKHR caps{};
    VK(vkGetPhysicalDeviceSurfaceCapabilitiesKHR(gpu, surface, &caps));
    drawable = size();
    extent = caps.currentExtent;
    if (extent.width == UINT32_MAX) {
      extent.width = std::clamp(drawable.width, caps.minImageExtent.width,
                                caps.maxImageExtent.width);
      extent.height = std::clamp(drawable.height, caps.minImageExtent.height,
                                 caps.maxImageExtent.height);
    }
    VkSwapchainCreateInfoKHR ci{VK_STRUCTURE_TYPE_SWAPCHAIN_CREATE_INFO_KHR};
    ci.surface = surface;
    ci.imageFormat = format.format;
    ci.imageColorSpace = format.colorSpace;
    ci.imageExtent = extent;
    ci.imageArrayLayers = 1;
    const bool buffered = bufferedFifo && timing.enabled && vsync &&
                          (!caps.maxImageCount || caps.maxImageCount >= 5);
    ci.minImageCount = std::max(buffered ? 5u : 3u, caps.minImageCount);
    if (caps.maxImageCount)
      ci.minImageCount = std::min(ci.minImageCount, caps.maxImageCount);
    ci.imageUsage = VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT;
    copySupported = smoothing && (caps.supportedUsageFlags & VK_IMAGE_USAGE_TRANSFER_DST_BIT);
    if (copySupported) ci.imageUsage |= VK_IMAGE_USAGE_TRANSFER_DST_BIT;
    ci.preTransform = caps.currentTransform;
    ci.compositeAlpha = VK_COMPOSITE_ALPHA_OPAQUE_BIT_KHR;
    ci.presentMode = VK_PRESENT_MODE_FIFO_KHR;
    if (!vsync) {
      uint32_t n = 0;
      VK(vkGetPhysicalDeviceSurfacePresentModesKHR(gpu, surface, &n, nullptr));
      std::vector<VkPresentModeKHR> modes(n);
      VK(vkGetPhysicalDeviceSurfacePresentModesKHR(gpu, surface, &n,
                                                   modes.data()));
      for (auto m : modes)
        if (m == VK_PRESENT_MODE_IMMEDIATE_KHR)
          ci.presentMode = m;
    }
    ci.clipped = VK_TRUE;
    if (timing.enabled)
      ci.flags |= VK_SWAPCHAIN_CREATE_PRESENT_TIMING_BIT_EXT;
    auto result = vkCreateSwapchainKHR(device, &ci, nullptr, &chain);
    if (buffered && caps.minImageCount < 5 &&
        (result == VK_ERROR_OUT_OF_DEVICE_MEMORY || result == VK_ERROR_OUT_OF_HOST_MEMORY)) {
      ci.minImageCount = std::max(3u, caps.minImageCount);
      result = vkCreateSwapchainKHR(device, &ci, nullptr, &chain);
    }
    VK(result);
    timing.refresh(gpu, device, chain);
    applied = {};
    uint32_t n = 0;
    VK(vkGetSwapchainImagesKHR(device, chain, &n, nullptr));
    timedFifo = ci.presentMode == VK_PRESENT_MODE_FIFO_KHR && n >= 3 && timing.available;
    std::vector<VkImage> images(n);
    VK(vkGetSwapchainImagesKHR(device, chain, &n, images.data()));
    targets.resize(n);
    for (unsigned i = 0; i < n; ++i) {
      targets[i].image = images[i];
      view(targets[i], format.format);
      VkSemaphoreCreateInfo sem{VK_STRUCTURE_TYPE_SEMAPHORE_CREATE_INFO};
      VK(vkCreateSemaphore(device, &sem, nullptr, &targets[i].ready));
    }
    // The initial allocation follows setup of the required decoder
    // resources. Later swapchain rebuilds replace the sized image here.
    if (bufferedFifo && speculative) reserveFallback();
    rebuild = false;
    std::fprintf(
        stderr,
        "[vulkan] drawable %ux%u, swapchain %ux%u %s format=%d %s images=%u\n",
        drawable.width, drawable.height, extent.width, extent.height,
        hdr ? "RGB10 HDR10 ST2084" : "RGB8 SDR", format.format,
        ci.presentMode == VK_PRESENT_MODE_FIFO_KHR ? "FIFO" : "Immediate", n);
  }
  void updateMetadata() {
    if (!hdr || !setMetadata || !std::memcmp(&applied, &mastering, sizeof(applied)))
      return;
    // A host can provide display luminance without gamut or content data.
    // Leave unknown groups unset rather than describing a partial triangle.
    const auto valid = [](const uint16_t *p) {
      return p[0] && p[1] && p[0] + p[1] <= 50000;
    };
    const auto xy = [](const uint16_t *p) {
      return VkXYColorEXT{p[0] / 50000.f, p[1] / 50000.f};
    };
    VkHdrMetadataEXT md{VK_STRUCTURE_TYPE_HDR_METADATA_EXT};
    if (valid(mastering.white) && valid(mastering.rgb[0]) &&
        valid(mastering.rgb[1]) && valid(mastering.rgb[2])) {
      md.displayPrimaryRed = xy(mastering.rgb[0]);
      md.displayPrimaryGreen = xy(mastering.rgb[1]);
      md.displayPrimaryBlue = xy(mastering.rgb[2]);
      md.whitePoint = xy(mastering.white);
    }
    if (mastering.peak <= 10000 && mastering.peak * 10000 > mastering.black) {
      md.maxLuminance = mastering.peak;
      md.minLuminance = mastering.black / 10000.f;
    }
    if (mastering.cll <= 10000)
      md.maxContentLightLevel = mastering.cll;
    if (mastering.fall <= 10000 &&
        (!mastering.cll || mastering.fall <= mastering.cll))
      md.maxFrameAverageLightLevel = mastering.fall;
    if (applied.peak != mastering.peak)
      std::fprintf(stderr,
                   "[vulkan] HDR mastering peak=%.0f nits (0=unknown)\n",
                   md.maxLuminance);
    setMetadata(device, 1, &chain, &md);
    applied = mastering;
  }
  void view(Image &image, VkFormat fmt) {
    VkImageViewCreateInfo ci{VK_STRUCTURE_TYPE_IMAGE_VIEW_CREATE_INFO};
    ci.image = image.image;
    ci.viewType = VK_IMAGE_VIEW_TYPE_2D;
    ci.format = fmt;
    ci.subresourceRange = color;
    VK(vkCreateImageView(device, &ci, nullptr, &image.view));
  }
  void allocate(VkDeviceMemory &mem, VkMemoryRequirements req,
                VkMemoryPropertyFlags flags) {
    VkPhysicalDeviceMemoryProperties props;
    vkGetPhysicalDeviceMemoryProperties(gpu, &props);
    for (unsigned i = 0; i < props.memoryTypeCount; ++i) {
      if (!(req.memoryTypeBits & (1u << i)) ||
          (props.memoryTypes[i].propertyFlags & flags) != flags)
        continue;
      VkMemoryAllocateInfo ai{VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO};
      ai.allocationSize = req.size;
      ai.memoryTypeIndex = i;
      VK(vkAllocateMemory(device, &ai, nullptr, &mem));
      return;
    }
    throw "no matching GPU memory type";
  }
  void createImage(Image &image, VkExtent2D dims, VkFormat fmt,
                   VkImageUsageFlags usage, bool sharedPlane = false) {
    VkImageCreateInfo ci{VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO};
    ci.imageType = VK_IMAGE_TYPE_2D;
    ci.format = fmt;
    ci.extent = {dims.width, dims.height, 1};
    ci.mipLevels = ci.arrayLayers = 1;
    ci.samples = VK_SAMPLE_COUNT_1_BIT;
    ci.usage = usage;
    const uint32_t families[] = {qci[0].queueFamilyIndex, qci[1].queueFamilyIndex};
    if (sharedPlane) {
      ci.sharingMode = VK_SHARING_MODE_CONCURRENT;
      ci.queueFamilyIndexCount = 2;
      ci.pQueueFamilyIndices = families;
    }
    VK(vkCreateImage(device, &ci, nullptr, &image.image));
    VkMemoryRequirements req;
    vkGetImageMemoryRequirements(device, image.image, &req);
    allocate(image.memory, req, VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT);
    VK(vkBindImageMemory(device, image.image, image.memory, 0));
    view(image, fmt);
  }
  void setupProjection() {
    VkCommandBufferAllocateInfo ai{VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO};
    ai.commandPool = pool;
    ai.level = VK_COMMAND_BUFFER_LEVEL_PRIMARY;
    ai.commandBufferCount = 1;
    VK(vkAllocateCommandBuffers(device, &ai, &speculative));
    VkFenceCreateInfo fi{VK_STRUCTURE_TYPE_FENCE_CREATE_INFO};
    VK(vkCreateFence(device, &fi, nullptr, &rendered));
  }
  void setupFallback() {
    createImage(fallback, extent, format.format, VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT |
                                                VK_IMAGE_USAGE_TRANSFER_SRC_BIT);
  }
  void reserveFallback() {
    if (!copySupported) return;
    // The first full 4K preparation can otherwise allocate and map the
    // image in the middle of playback. Keep the motion-only path usable
    // if device memory cannot accommodate an optional extra image.
    try {
      setupFallback();
    } catch (const char *reason) {
      release(fallback);
      fallback = {};
      copySupported = false;
      std::fprintf(stderr, "[vulkan] Offscreen projection unavailable: %s\n", reason);
    }
  }
  void primeProjection() {
    // Some drivers finish compiling the motion and repair passes when the
    // first command buffer is recorded. Do that while connecting, before
    // the first deadline. Clear both inputs and draw only into the spare
    // image. No swapchain acquire, decoder history, queries or HUD samples.
    if (!fallback.image || !speculative) return;
    begin(speculative);
    for (auto &s : slots) {
      for (unsigned i = 0; i < 3; ++i) {
        const auto &plane = s.buffers.planes[i];
        render(speculative, s.planes[i], {plane.width, plane.height}, VK_NULL_HANDLE);
        transition(speculative, s.planes[i].image, VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL,
                   VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL,
                   VK_PIPELINE_STAGE_2_COLOR_ATTACHMENT_OUTPUT_BIT,
                   VK_ACCESS_2_COLOR_ATTACHMENT_WRITE_BIT, videoReads,
                   VK_ACCESS_2_SHADER_SAMPLED_READ_BIT);
      }
    }
    Slot warm{};
    warm.descriptors = slots[0].descriptors;
    Settings settings{ten, hdr, hdr, 1, 0, 0, -1, 1.5f, extent, -1, Settings::Normal, 0, 0};
    renderVideo(warm, settings, false, false, true);
    VK(vkWaitForFences(device, 1, &rendered, VK_TRUE, timeout));
  }
  void setupPipeline() {
    VkCommandPoolCreateInfo pc{VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO};
    pc.queueFamilyIndex = qci[0].queueFamilyIndex;
    pc.flags = VK_COMMAND_POOL_CREATE_RESET_COMMAND_BUFFER_BIT;
    VK(vkCreateCommandPool(device, &pc, nullptr, &pool));
    if (compute) {
      pc.queueFamilyIndex = qci[1].queueFamilyIndex;
      VK(vkCreateCommandPool(device, &pc, nullptr, &computePool));
    }
    VkSamplerCreateInfo sc{VK_STRUCTURE_TYPE_SAMPLER_CREATE_INFO};
    sc.magFilter = sc.minFilter = VK_FILTER_LINEAR;
    sc.addressModeU = sc.addressModeV = sc.addressModeW =
        VK_SAMPLER_ADDRESS_MODE_CLAMP_TO_EDGE;
    VK(vkCreateSampler(device, &sc, nullptr, &sampler));
    VkDescriptorSetLayoutBinding bindings[] = {
        {0, VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER, 3, videoStages, nullptr},
        {1, VK_DESCRIPTOR_TYPE_STORAGE_BUFFER, 1, VK_SHADER_STAGE_FRAGMENT_BIT,
         nullptr},
        {2, VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER, 3, videoStages, nullptr},
        {3, VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER, 1, videoStages, nullptr},
        {4, VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER, 1,
         VK_SHADER_STAGE_FRAGMENT_BIT, nullptr},
        {5, VK_DESCRIPTOR_TYPE_STORAGE_IMAGE, 1, VK_SHADER_STAGE_COMPUTE_BIT,
         nullptr}};
    VkDescriptorSetLayoutCreateInfo lc{
        VK_STRUCTURE_TYPE_DESCRIPTOR_SET_LAYOUT_CREATE_INFO};
    lc.bindingCount = smoothing ? 6 : 2;
    lc.pBindings = bindings;
    VK(vkCreateDescriptorSetLayout(device, &lc, nullptr, &setLayout));
    VkDescriptorPoolSize sizes[] = {
        {bindings[0].descriptorType, smoothing ? 16u : 6u},
        {bindings[1].descriptorType, 2},
        {bindings[5].descriptorType, 2}};
    VkDescriptorPoolCreateInfo dc{
        VK_STRUCTURE_TYPE_DESCRIPTOR_POOL_CREATE_INFO};
    dc.maxSets = 2;
    dc.poolSizeCount = smoothing ? 3 : 2;
    dc.pPoolSizes = sizes;
    VK(vkCreateDescriptorPool(device, &dc, nullptr, &descriptors));
    VkPushConstantRange range{videoStages, 0, sizeof(Settings)};
    VkPipelineLayoutCreateInfo pl{
        VK_STRUCTURE_TYPE_PIPELINE_LAYOUT_CREATE_INFO};
    pl.setLayoutCount = 1;
    pl.pSetLayouts = &setLayout;
    pl.pushConstantRangeCount = 1;
    pl.pPushConstantRanges = &range;
    VK(vkCreatePipelineLayout(device, &pl, nullptr, &layout));
    VkShaderModuleCreateInfo shader{
        VK_STRUCTURE_TYPE_SHADER_MODULE_CREATE_INFO};
    shader.pCode = video_vert;
    shader.codeSize = sizeof video_vert;
    VK(vkCreateShaderModule(device, &shader, nullptr, &vert));
    createPipeline(pipeline, format.format, video_frag, sizeof video_frag);
    if (smoothing) {
      // Motion stays on the combined graphics/compute queue.
      shader.pCode = motion_comp;
      shader.codeSize = sizeof motion_comp;
      VK(vkCreateShaderModule(device, &shader, nullptr, &frag));
      VkComputePipelineCreateInfo info{
          VK_STRUCTURE_TYPE_COMPUTE_PIPELINE_CREATE_INFO};
      info.stage = {VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO,
                    nullptr, 0, VK_SHADER_STAGE_COMPUTE_BIT, frag, "main"};
      info.layout = layout;
      VK(vkCreateComputePipelines(device, {}, 1, &info, nullptr, &motion));
      vkDestroyShaderModule(device, frag, nullptr);
      frag = {};

      createPipeline(resolve, fieldFormat, resolve_frag, sizeof resolve_frag);
      if (measurePixels)
        createPipeline(repair, format.format, measured_frag, sizeof measured_frag);
      else
        createPipeline(repair, format.format, repair_frag, sizeof repair_frag);
      std::fprintf(stderr,"[vulkan] FSR output comparison %s\n",measurePixels ? "active" : "unavailable");
    }
  }
  void createPipeline(VkPipeline &out, VkFormat output, const uint32_t *code,
                      size_t bytes) {
    VkShaderModuleCreateInfo shader{
        VK_STRUCTURE_TYPE_SHADER_MODULE_CREATE_INFO};
    shader.pCode = code;
    shader.codeSize = bytes;
    VK(vkCreateShaderModule(device, &shader, nullptr, &frag));
    // Specialize once so disabled filters have no per-pixel work.
    const VkSpecializationMapEntry entries[] = {
        {0, 0, sizeof(uint32_t)}, {1, sizeof(uint32_t), sizeof(uint32_t)}};
    const VkSpecializationInfo filters{2, entries, sizeof filterSettings,
                                       filterSettings};
    graphicsPipeline(device, out, layout, output, vert, frag, &filters, false);
    vkDestroyShaderModule(device, frag, nullptr);
    frag = {};
  }
  void bindHistory(Slot &s, const Slot &previous) {
    VkDescriptorImageInfo imgs[3]{};
    for (int i = 0; i < 3; ++i)
      imgs[i] = {sampler, previous.planes[i].view,
                 VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL};
    VkDescriptorImageInfo resolved{sampler, field.view,
                                   VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL};
    VkDescriptorImageInfo raw{sampler, candidates.view,
                              VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL};
    VkDescriptorImageInfo out{nullptr, candidates.view, VK_IMAGE_LAYOUT_GENERAL};
    VkWriteDescriptorSet writes[] = {
        {VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET, nullptr, s.descriptors, 2, 0,
         3, VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER, imgs, nullptr, nullptr},
        {VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET, nullptr, s.descriptors, 3, 0,
         1, VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER, &resolved, nullptr,
         nullptr},
        {VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET, nullptr, s.descriptors, 4, 0,
         1, VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER, &raw, nullptr, nullptr},
        {VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET, nullptr, s.descriptors, 5, 0,
         1, VK_DESCRIPTOR_TYPE_STORAGE_IMAGE, &out, nullptr, nullptr}};
    vkUpdateDescriptorSets(device, 4, writes, 0, nullptr);
  }
  void setupSlot(Slot &s, unsigned width, unsigned height, bool full) {
    if (tickMask) {
      VkQueryPoolCreateInfo qc{VK_STRUCTURE_TYPE_QUERY_POOL_CREATE_INFO};
      qc.queryType = VK_QUERY_TYPE_TIMESTAMP;
      qc.queryCount = 18; // Decode, original draw, six projections, motion search.
      VK(vkCreateQueryPool(device, &qc, nullptr, &s.timestamps));
    }
    VkCommandBufferAllocateInfo ai{
        VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO};
    ai.commandPool = compute ? computePool : pool;
    ai.commandBufferCount = 1;
    VK(vkAllocateCommandBuffers(device, &ai, &s.decode));
    ai.commandPool = pool;
    VK(vkAllocateCommandBuffers(device, &ai, &s.draw));
    VkFenceCreateInfo fi{VK_STRUCTURE_TYPE_FENCE_CREATE_INFO};
    fi.flags = VK_FENCE_CREATE_SIGNALED_BIT;
    VK(vkCreateFence(device, &fi, nullptr, &s.fence));
    if (smoothing) VK(vkCreateFence(device, &fi, nullptr, &s.decoded));
    VkSemaphoreCreateInfo sem{VK_STRUCTURE_TYPE_SEMAPHORE_CREATE_INFO};
    VK(vkCreateSemaphore(device, &sem, nullptr, &s.acquired));
    if (compute) {
      VK(vkCreateSemaphore(device, &sem, nullptr, &s.planesReady));
      VK(vkCreateSemaphore(device, &sem, nullptr, &s.historyDone));
    }
    VkDescriptorImageInfo imgs[3]{};
    for (int i = 0; i < 3; ++i) {
      auto &p = s.buffers.planes[i];
      unsigned div = i && !full ? 2 : 1;
      p.width = width / div;
      p.height = height / div;
      p.image_format = p.view_format =
          ten ? VK_FORMAT_R16_UNORM : VK_FORMAT_R8_UNORM;
      p.aspect = VK_IMAGE_ASPECT_COLOR_BIT;
      p.layout = VK_IMAGE_LAYOUT_GENERAL;
      createImage(s.planes[i], {p.width, p.height}, p.view_format,
                  VK_IMAGE_USAGE_STORAGE_BIT | VK_IMAGE_USAGE_SAMPLED_BIT |
                      VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT |
                      (input == M7_INPUT_DIRECT ? 0 : VK_IMAGE_USAGE_TRANSFER_DST_BIT) |
                      (window ? 0 : VK_IMAGE_USAGE_TRANSFER_SRC_BIT), compute != VK_NULL_HANDLE);
      p.image = s.planes[i].image;
      imgs[i] = {sampler, s.planes[i].view,
                 VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL};
    }
    VkBufferCreateInfo bi{VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO};
    bi.size = (lutWords + counterOffset + (measurePixels ? counterWords : 0)) * sizeof(uint32_t);
    bi.usage = VK_BUFFER_USAGE_STORAGE_BUFFER_BIT;
    const auto hudSize = bi.size;
    if (input != M7_INPUT_DIRECT) {
      bi.usage |= VK_BUFFER_USAGE_TRANSFER_SRC_BIT;
      for (int i = 0; i < 3; ++i) {
        const auto &p = s.buffers.planes[i];
        s.planeBytes[i] = size_t(p.width) * p.height * (ten ? 2 : 1);
        s.uploadOffset[i] = (bi.size + 3) & ~VkDeviceSize(3);
        bi.size = s.uploadOffset[i] + s.planeBytes[i];
      }
    }
    VK(vkCreateBuffer(device, &bi, nullptr, &s.hud));
    VkMemoryRequirements req;
    vkGetBufferMemoryRequirements(device, s.hud, &req);
    allocate(s.memory, req,
             VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT |
                 VK_MEMORY_PROPERTY_HOST_COHERENT_BIT);
    VK(vkBindBufferMemory(device, s.hud, s.memory, 0));
    void *ptr = nullptr;
    VK(vkMapMemory(device, s.memory, 0, VK_WHOLE_SIZE, 0, &ptr));
    s.mapped = static_cast<uint32_t *>(ptr) + lutWords;
    VkDescriptorSetAllocateInfo alloc{
        VK_STRUCTURE_TYPE_DESCRIPTOR_SET_ALLOCATE_INFO};
    alloc.descriptorPool = descriptors;
    alloc.descriptorSetCount = 1;
    alloc.pSetLayouts = &setLayout;
    VK(vkAllocateDescriptorSets(device, &alloc, &s.descriptors));
    VkDescriptorBufferInfo buffer{s.hud, 0, hudSize};
    VkWriteDescriptorSet writes[] = {
        {VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET, nullptr, s.descriptors, 0, 0,
         3, VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER, imgs, nullptr, nullptr},
        {VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET, nullptr, s.descriptors, 1, 0,
         1, VK_DESCRIPTOR_TYPE_STORAGE_BUFFER, nullptr, &buffer, nullptr}};
    vkUpdateDescriptorSets(device, 2, writes, 0, nullptr);
  }
  // Retire with the existing fence. Bracket the device-clock sample in
  // stream microseconds. Never label relative ticks as an absolute time.
  void sampleGpu(Slot &s, const uint64_t *ticks) {
    auto clock = serviceClock ? serviceClock : timing.traceClock;
    if (!clock || (!s.originalId && !s.traceIds[0])) return;
    VkCalibratedTimestampInfoKHR info{VK_STRUCTURE_TYPE_CALIBRATED_TIMESTAMP_INFO_KHR};
    info.timeDomain = VK_TIME_DOMAIN_DEVICE_KHR;
    uint64_t sample = 0, error = 0;
    auto before = clock();
    bool mapped = deviceClock && deviceClock(device, 1, &info, &sample, &error) == VK_SUCCESS;
    auto after = clock();
    auto at = [&](unsigned i) -> uint64_t {
      if (!mapped || after < before) return 0;
      auto delta = (sample - ticks[i]) & tickMask;
      if (delta > tickMask/2) return 0;
      auto age = uint64_t(double(delta)*tickNs/1000. + .5);
      auto mid = before + (after-before)/2;
      return mid > age ? mid-age : 0;
    };
    // The pacing clock must also work when diagnostics are off. Include
    // CPU recording, queueing and GPU execution in the admission cost.
    if (serviceClock && mapped && s.originalId && s.recordedQueries >= 4 &&
        after >= before && after-before <= 100 && error <= 100000) {
      const auto ready = at(3);
      if (s.decodeCall && ready > s.decodeCall && ready <= after) {
        retiredId = s.originalId;
        retiredReady = ready;
        realService = ready - s.decodeCall;
      }
      if (s.projectionCall && s.recordedQueries >= 6) {
        const auto end = at(5);
        if (end > s.projectionCall && end <= after)
          projectionService = end - s.projectionCall;
      }
    }
    if (!timing.traceClock) return;
    for (unsigned i=2; i<s.recordedQueries; i+=2) {
      auto id = s.traceIds[i/2-1];
      if (!id) continue;
      m7_fsr_log("[fsr-v1] id=%" PRIu64 " gpu_start=%" PRIu64 " gpu_end=%" PRIu64
                   " decode_start=%" PRIu64 " decode_end=%" PRIu64 " gpu_ns=%.0f"
                   " calibration_us=%" PRIu64 " deviation_ns=%" PRIu64 " sampled=%" PRIu64 "\n",
                   id, at(i), at(i+1), i==2 ? at(0) : 0, i==2 ? at(1) : 0,
                   double((ticks[i+1]-ticks[i]) & tickMask)*tickNs,
                   after-before, error, after);
    }
  }
  // Called after retiring this slot, with no queue access to its staging area.
  void upload(Slot &s, const uint8_t *bytes, size_t length) {
    require(bytes && length == s.planeBytes[0] + s.planeBytes[1] + s.planeBytes[2],
            "invalid planar frame length");
    auto *base = reinterpret_cast<uint8_t *>(s.mapped - lutWords);
    for (int i = 0; i < 3; ++i) {
      auto *dst = base + s.uploadOffset[i];
      if (ten) {
        // Public CPU planes are right-aligned LE 10-bit, the GPU samples R16 UNORM.
        auto *out = reinterpret_cast<uint16_t *>(dst);
        for (size_t j = 0; j < s.planeBytes[i]; j += 2) {
          unsigned code = bytes[j] | (unsigned(bytes[j+1]) << 8);
          out[j/2] = uint16_t((std::min(code, 1023u) * 65535u + 511u) / 1023u);
        }
      } else {
        std::memcpy(dst, bytes, s.planeBytes[i]);
      }
      bytes += s.planeBytes[i];
      const auto &p = s.buffers.planes[i];
      VkBufferImageCopy copy{};
      copy.bufferOffset = s.uploadOffset[i];
      copy.imageSubresource = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 0, 1};
      copy.imageExtent = {p.width, p.height, 1};
      vkCmdCopyBufferToImage(s.decode, s.hud, p.image,
                             VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL, 1, &copy);
    }
  }
  int decode(const uint8_t *bytes, size_t length, const M7PyroPacket *packets,
             size_t count, uint32_t critical) {
    prepared = motionPrepared = canPredict = false;
    projectedSteps = 0;
    Slot &s = slots[current];
    require(!s.decodePending, "previous compute decode was not drawn");
    if (reading == &s) {
      VK(vkWaitForFences(device, 1, &rendered, VK_TRUE, timeout));
      reading = nullptr;
    }
    VK(vkWaitForFences(device, 1, &s.fence, VK_TRUE, timeout));
    // The coherent, per-slot buffer is already retired for decoder reuse.
    // Originals count in the denominator without running a comparison.
    retiredPixels = s.measuredPixels;
    changedPixels = 0;
    if (retiredPixels && s.measuredPass)
      for (size_t i=0; i<counterWords; ++i) changedPixels += s.mapped[counterOffset+i];
    s.measuredPixels = 0;
    // Read completed work only, two submissions later. Measuring command
    // recording on the CPU would hide most of the cost of asynchronous decode.
    decodeUs = drawUs = projectionUs = originalUs = motionUs = finishUs = interpolationUs = 0;
    retiredId = retiredReady = realService = projectionService = 0;
    if (s.recordedQueries) {
      uint64_t ticks[16];
      VK(vkGetQueryPoolResults(device, s.timestamps, 0, s.recordedQueries, sizeof ticks, ticks,
                               sizeof(uint64_t), VK_QUERY_RESULT_64_BIT));
      sampleGpu(s, ticks);
      auto us = [&](int i, int span = 1) {
        return uint64_t(double((ticks[i + span] - ticks[i]) & tickMask) * tickNs /
                            1000. +
                        0.5);
      };
      decodeUs = us(0);
      drawUs = us(2);
      if (s.interpolated) interpolationUs = drawUs;
      // TOP of draw can overlap BOTTOM of decode, or follow an acquire
      // stall. The deadline needs elapsed time, including any gap, and
      // must stop before optional projections reuse this slot.
      originalUs = us(0, 3);
      if (s.recordedQueries >= 6) projectionUs = us(4);
      if (s.motionMeasured) {
        // Reading the retired slot also retires a discarded motion search.
        // Keep any idle time between the two submissions out of GPU costs.
        VK(vkGetQueryPoolResults(device, s.timestamps, 16, 2, sizeof ticks, ticks,
                                 sizeof(uint64_t), VK_QUERY_RESULT_64_BIT));
        motionUs = us(0);
        if (s.staged && projectionUs) {
          finishUs = projectionUs;
          projectionUs += motionUs;
          if (projectionService) projectionService += motionUs;
        } else if (projectionUs > motionUs) {
          finishUs = projectionUs - motionUs;
        }
      }
      s.recordedQueries = 0;
    }
    s.motionMeasured = s.staged = false;
    s.originalId = s.decodeCall = s.projectionCall = 0;
    begin(s.decode);
    if (s.timestamps) {
      if (timing.traceClock) std::fill_n(s.traceIds, 7, 0);
      vkCmdResetQueryPool(s.decode, s.timestamps, 0, timing.traceClock ? 16 : 6);
      vkCmdResetQueryPool(s.decode, s.timestamps, 16, 2);
      vkCmdWriteTimestamp2(s.decode, VK_PIPELINE_STAGE_2_TOP_OF_PIPE_BIT,
                           s.timestamps, 0);
    }
    const bool planar = input != M7_INPUT_DIRECT;
    const auto layout = planar ? VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL : VK_IMAGE_LAYOUT_GENERAL;
    const auto stages = planar ? VK_PIPELINE_STAGE_2_COPY_BIT :
        VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT |
        (compute ? 0 : VK_PIPELINE_STAGE_2_COLOR_ATTACHMENT_OUTPUT_BIT);
    const auto access = planar ? VK_ACCESS_2_TRANSFER_WRITE_BIT :
        VK_ACCESS_2_SHADER_STORAGE_WRITE_BIT |
        (compute ? 0 : VK_ACCESS_2_COLOR_ATTACHMENT_WRITE_BIT);
    // Graphics stages are invalid on a compute-only family. Semaphores
    // provide visibility across queues for the concurrently shared planes.
    const bool localHistory = historyRead && !compute;
    for (auto &plane : s.planes)
      transition(s.decode, plane.image, VK_IMAGE_LAYOUT_UNDEFINED,
                 layout,
                 localHistory ? videoReads : 0,
                 localHistory ? VK_ACCESS_2_SHADER_SAMPLED_READ_BIT : 0, stages,
                 access);
    if (planar) {
      upload(s, bytes, length);
    } else {
      int status = m7_shared_decode(codec, bytes, length, packets, count,
                                   critical, s.decode, s.buffers);
      if (status != 1) {
        SDL_SetError("%s", m7_pyro_last_failure(codec));
        return status;
      }
    }
    for (auto &plane : s.planes)
      transition(s.decode, plane.image, layout,
                 VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL, stages, access,
                 compute ? 0 : videoReads,
                 compute ? 0 : VK_ACCESS_2_SHADER_SAMPLED_READ_BIT);
    if (s.timestamps)
      vkCmdWriteTimestamp2(s.decode, VK_PIPELINE_STAGE_2_BOTTOM_OF_PIPE_BIT,
                           s.timestamps, 1);
    VK(vkEndCommandBuffer(s.decode));
    submitDecode(s);
    return 1;
  }
  void submitDecode(Slot &s) {
    VkSubmitInfo submit{VK_STRUCTURE_TYPE_SUBMIT_INFO};
    submit.commandBufferCount = 1;
    submit.pCommandBuffers = &s.decode;
    const VkPipelineStageFlags wait = VK_PIPELINE_STAGE_ALL_COMMANDS_BIT;
    if (compute) {
      // The slot fence covers its own draw, but a later interpolation or
      // projection may still be sampling these planes as history. Signal
      // after the last such read, even when a prepared guess was discarded.
      if (historyRead) {
        VkSubmitInfo release{VK_STRUCTURE_TYPE_SUBMIT_INFO};
        release.signalSemaphoreCount = 1;
        release.pSignalSemaphores = &s.historyDone;
        VK(vkQueueSubmit(queue, 1, &release, VK_NULL_HANDLE));
        submit.waitSemaphoreCount = 1;
        submit.pWaitSemaphores = &s.historyDone;
        submit.pWaitDstStageMask = &wait;
      }
      submit.signalSemaphoreCount = 1;
      submit.pSignalSemaphores = &s.planesReady;
    }
    if (timing.traceClock) decodeSubmit = timing.traceClock();
    // Only optional cadence corrections need the current decode boundary.
    VkFence decoded = playout ? s.decoded : VK_NULL_HANDLE;
    if (decoded) VK(vkResetFences(device, 1, &decoded));
    VK(vkQueueSubmit(compute ? compute : queue, 1, &submit, decoded));
    s.decodePending = compute != VK_NULL_HANDLE;
  }
  void render(VkCommandBuffer cmd, const Image &dst, VkExtent2D dims,
              VkPipeline pass) {
    // Both motion grids are shared across the two slots on one queue.
    // Discard old contents only after all preceding samples have finished.
    VkPipelineStageFlags2 prior =
        VK_PIPELINE_STAGE_2_COLOR_ATTACHMENT_OUTPUT_BIT;
    if (&dst == &fallback) prior |= VK_PIPELINE_STAGE_2_TRANSFER_BIT;
    if (plugins && this->pass.inputs)
      prior |= VK_PIPELINE_STAGE_2_ALL_COMMANDS_BIT;
    if (&dst == &field)
      prior |= videoReads;
    transition(cmd, dst.image, VK_IMAGE_LAYOUT_UNDEFINED,
               VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL, prior, 0,
               VK_PIPELINE_STAGE_2_COLOR_ATTACHMENT_OUTPUT_BIT,
               VK_ACCESS_2_COLOR_ATTACHMENT_WRITE_BIT);
    VkRenderingAttachmentInfo attachment{
        VK_STRUCTURE_TYPE_RENDERING_ATTACHMENT_INFO};
    attachment.imageView = dst.view;
    attachment.imageLayout = VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL;
    attachment.loadOp =
        pass ? VK_ATTACHMENT_LOAD_OP_DONT_CARE : VK_ATTACHMENT_LOAD_OP_CLEAR;
    attachment.clearValue.color.float32[3] = 1;
    attachment.storeOp = VK_ATTACHMENT_STORE_OP_STORE;
    VkRenderingInfo ri{VK_STRUCTURE_TYPE_RENDERING_INFO};
    ri.renderArea.extent = dims;
    ri.layerCount = 1;
    ri.colorAttachmentCount = 1;
    ri.pColorAttachments = &attachment;
    vkCmdBeginRendering(cmd, &ri);
    if (!pass) {
      vkCmdEndRendering(cmd);
      return;
    }
    VkViewport vp{0, 0, float(dims.width), float(dims.height), 0, 1};
    vkCmdSetViewport(cmd, 0, 1, &vp);
    vkCmdSetScissor(cmd, 0, 1, &ri.renderArea);
    vkCmdBindPipeline(cmd, VK_PIPELINE_BIND_POINT_GRAPHICS, pass);
    vkCmdDraw(cmd, 3, 1, 0, 0);
    vkCmdEndRendering(cmd);
  }
  bool beginDraw(Slot &s, bool prediction = false) {
    if (timing.traceClock) acquireStart = timing.traceClock();
    if (window) {
      auto dims = size();
      if (rebuild || dims.width != drawable.width ||
          dims.height != drawable.height) {
        if (prediction) return false;
        resize();
      }
      auto acquire = [&]() {
        return vkAcquireNextImageKHR(device, chain, prediction ? 0 : timeout, s.acquired,
                                     VK_NULL_HANDLE, &index);
      };
      auto result = acquire();
      if (prediction && (result == VK_NOT_READY || result == VK_TIMEOUT))
        return false;
      if (result == VK_ERROR_OUT_OF_DATE_KHR) {
        if (prediction) {
          rebuild = true;
          return false;
        }
        resize();
        result = acquire();
      }
      if (result == VK_SUBOPTIMAL_KHR)
        rebuild = true;
      else
        VK(result);
      updateMetadata();
    } else
      index = prediction ? current ^ 1 : current;
    if (timing.traceClock) acquireEnd = timing.traceClock();
    begin(s.draw);
    return true;
  }
  void submitDraw(Slot &s, unsigned endQuery, bool copy = false) {
    auto &target = targets[index];
    auto cmd = s.draw;
    transition(cmd, target.image, copy ? VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL : VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL,
               window ? VK_IMAGE_LAYOUT_PRESENT_SRC_KHR
                      : VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
               copy ? VK_PIPELINE_STAGE_2_TRANSFER_BIT : VK_PIPELINE_STAGE_2_COLOR_ATTACHMENT_OUTPUT_BIT,
               copy ? VK_ACCESS_2_TRANSFER_WRITE_BIT : VK_ACCESS_2_COLOR_ATTACHMENT_WRITE_BIT,
               window ? 0 : VK_PIPELINE_STAGE_2_TRANSFER_BIT,
               window ? 0 : VK_ACCESS_2_TRANSFER_READ_BIT);
    if (endQuery && s.timestamps)
      vkCmdWriteTimestamp2(cmd, VK_PIPELINE_STAGE_2_BOTTOM_OF_PIPE_BIT,
                           s.timestamps, endQuery);
    VK(vkEndCommandBuffer(cmd));
    queueDraw(s, target, copy);
    if (endQuery && s.timestamps) s.recordedQueries = endQuery + 1;
  }
  void queueDraw(Slot &s, const Image &target, bool copy) {
    VkSubmitInfo submit{VK_STRUCTURE_TYPE_SUBMIT_INFO};
    VkSemaphore waits[2]{};
    VkPipelineStageFlags stages[2]{};
    // Wait before the first timestamp too: decode resets the query pool.
    // Only an original consumes this signal. Its fence retires both binary
    // semaphore waits before the same slot can be submitted again.
    if (s.decodePending) {
      waits[0] = s.planesReady;
      stages[0] = VK_PIPELINE_STAGE_ALL_COMMANDS_BIT;
      ++submit.waitSemaphoreCount;
    }
    if (window) {
      waits[submit.waitSemaphoreCount] = s.acquired;
      stages[submit.waitSemaphoreCount++] = copy ? VK_PIPELINE_STAGE_TRANSFER_BIT
                                                : VK_PIPELINE_STAGE_COLOR_ATTACHMENT_OUTPUT_BIT;
      submit.signalSemaphoreCount = 1;
      submit.pSignalSemaphores = &target.ready;
    }
    submit.pWaitSemaphores = waits;
    submit.pWaitDstStageMask = stages;
    submit.commandBufferCount = 1;
    submit.pCommandBuffers = &s.draw;
    VK(vkResetFences(device, 1, &s.fence));
    if (timing.traceClock) drawSubmit = timing.traceClock();
    VK(vkQueueSubmit(queue, 1, &submit, s.fence));
    s.decodePending = false;
  }
  void draw(int pq, float fraction, const uint32_t *pixels, int w, int h,
            int stride, uint64_t revision, const uint8_t *graph, int count,
            const M7FrameMeta *frame) {
    Slot &s = slots[current];
    require(fraction == 0 || (smoothing && hasHistory && fraction >= .5f &&
                              fraction <= 1.25f),
            "invalid Vulkan FSR motion phase");
    require(!(pq & 1) || ten, "HDR requires ten bits");
    require(w >= 0 && h >= 0 && w <= 1180 && h <= 676 && stride >= w &&
                (!w || pixels) && count >= -1 && count <= 100 &&
                (count <= 0 || graph),
            "invalid HUD dimensions");
    if (!h)
      s.revision = 0;
    if (h && (revision != s.revision || !revision)) {
      for (int y = 0; y < h; ++y)
        std::memcpy(s.mapped + y * w, pixels + y * stride,
                    w * sizeof(uint32_t));
      s.revision = revision;
    }
    for (int i = 0; i < count; ++i)
      s.mapped[w * h + i] = graph[i];
    beginDraw(s);
    s.interpolated = fraction > 0 && fraction < 1;
    if (measurePixels) {
      s.measuredPixels = extent.width*extent.height;
      s.measuredPass = fraction != 0;
      if (s.measuredPass) std::fill_n(s.mapped+counterOffset,counterWords,0u);
    }
    float scale = hudScale * (extent.width >= 3840 && extent.height >= 2160 ? 1.3f : 1.f);
    if (w && h)
      scale = std::max(0.01f, std::min({scale, (float(extent.width) - 16) / w,
                                        (float(extent.height) - 16) / h}));
    lastSettings = {ten, pq, hdr, scale, w, h, count, fraction,
                    extent, 0, Settings::Normal, 0, 0};
    if (smoothing)
      history.advance(frame, lastSettings);
    pass.meta = frame;
    renderVideo(s, lastSettings, true);
    pass.meta = nullptr;
    canPredict = smoothing && hasHistory;
    hasHistory = true;
    current ^= 1;
  }
  int redraw() {
    // Reuse the last original without advancing decode history, overwriting
    // retired timestamps, or remapping a HUD buffer still in flight.
    require(pass.inputs, "Vulkan redraw requires a draw provider");
    Slot &s = slots[current ^ 1];
    VK(vkWaitForFences(device, 1, &s.fence, VK_TRUE, timeout));
    prepared = motionPrepared = canPredict = false;
    beginDraw(s);
    auto settings = lastSettings;
    settings.output = extent;
    settings.phase = 0;
    vkCmdBindDescriptorSets(s.draw, VK_PIPELINE_BIND_POINT_GRAPHICS, layout, 0, 1,
                            &s.descriptors, 0, nullptr);
    plugins->run(*this, pass, s.draw, targets[index], pipeline, settings, s, current ^ 1);
    submitDraw(s, 0);
    return 0;
  }
  // Reuse the last HUD and planes. Never wait for a GPU slot or swapchain
  // image when preparing speculative work.
  int prepareProjection(float phase, bool motionOnly = false, unsigned stallStep = 0) {
    if (!(phase > 1.f && phase <= 13.f)) return 0;
    if ((!motionOnly && !copySupported) || prepared || rebuild ||
        (motionPrepared && stallStep != 1) || stallStep > 6) return 0;
    if (stallStep > 1 ? stallStep != projectedSteps + 1 : !canPredict) return 0;
    auto &s = slots[current ^ 1];
    if (vkGetFenceStatus(device, s.fence) != VK_SUCCESS ||
        (reading && vkGetFenceStatus(device, rendered) != VK_SUCCESS)) return 0;
    if (!speculative) setupProjection();
    if (!motionOnly && !fallback.image) setupFallback();
    Settings settings = lastSettings;
    settings.phase = phase;
    settings.steps = settings.periods = 0;
    settings.intervalRatio = -1.f;
    settings.fieldUse = Settings::Normal;
    history.fieldTicks = 0;
    begin(speculative);
    // Finish a staged search or sample the same immutable real pair again.
    // Neither path writes the field or advances the plane slots.
    if (stallStep == 1 && motionPrepared) s.staged = true;
    renderVideo(s, settings, false, motionPrepared || stallStep > 1, true, motionOnly);
    preparedStep = stallStep ? stallStep : 1;
    preparedPhase = phase;
    prepared = !motionOnly;
    motionPrepared = motionOnly;
    reading = &s;
    return 1;
  }
  int predict(float fraction, unsigned step = 0) {
    // Only the first whole step performs the motion search. Further draws
    // must advance this exact original pair, in order, before another decode.
    if (step > 6 || (step > 1 ? step != projectedSteps + 1 : !canPredict))
      return 0;
    if (step && !(fraction > 1.f && fraction <= 13.f)) return 0;
    if (prepared && (step != preparedStep || fraction != preparedPhase)) return 0;
    if (!step && !(fraction > 1.f && fraction <= 1.75f)) return 0;
    canPredict = false;
    Slot &s = slots[current ^ 1];
    if (serviceClock && step == 1 && !prepared) s.projectionCall = serviceClock();
    if (prepared) {
      prepared = false;
      if (!beginDraw(s, true)) return 0;
      auto &dst = targets[index];
      transition(s.draw, dst.image, VK_IMAGE_LAYOUT_UNDEFINED,
                 VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL, 0, 0,
                 VK_PIPELINE_STAGE_2_TRANSFER_BIT, VK_ACCESS_2_TRANSFER_WRITE_BIT);
      VkImageCopy region{};
      region.srcSubresource = region.dstSubresource = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 0, 1};
      region.extent = {extent.width, extent.height, 1};
      vkCmdCopyImage(s.draw, fallback.image, VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
                     dst.image, VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL, 1, &region);
      submitDraw(s, 0, true);
      projectedSteps = step;
      return 1;
    }
    auto status = vkGetFenceStatus(device, s.fence);
    if (status == VK_NOT_READY) return 0;
    VK(status);
    if (!beginDraw(s, true)) return 0;
    Settings settings = lastSettings;
    settings.phase = fraction;
    // A projection reuses the same pair. Skip both the temporal
    // comparison (positive ratio) and wide first search (zero).
    settings.steps = settings.periods = 0;
    settings.intervalRatio = -1.f;
    settings.fieldUse = Settings::Normal;
    history.fieldTicks = 0;
    if (step <= 1) s.staged = motionPrepared && step == 1;
    renderVideo(s, settings, false, step > 1 || s.staged);
    motionPrepared = false;
    projectedSteps = step;
    return 1;
  }
  void renderVideo(Slot &s, const Settings &settings, bool measure, bool reuseField = false,
                   bool prepare = false, bool motionOnly = false) {
    const float fraction = settings.phase;
    auto &target = prepare ? fallback : targets[index];
    auto cmd = prepare ? speculative : s.draw;
    // The same fence retires the original and its optional projection.
    // Keep their costs separate so the next real decode isn't overcharged.
    // Only tracing allocates additional timestamp indices for later steps.
    // Preserve the original and first projection measurements in both modes.
    const bool record = !motionOnly && (!reuseField || s.recordedQueries == 4 || timing.traceClock);
    const unsigned firstQuery = measure ? 2 : reuseField ? s.recordedQueries : 4;
    // Preserve both the original and the first (full-cost) projection.
    if (s.timestamps && record)
      vkCmdWriteTimestamp2(cmd, VK_PIPELINE_STAGE_2_TOP_OF_PIPE_BIT,
                           s.timestamps, firstQuery);
    vkCmdBindDescriptorSets(cmd, VK_PIPELINE_BIND_POINT_GRAPHICS, layout, 0, 1,
                            &s.descriptors, 0, nullptr);
    vkCmdPushConstants(cmd, layout, videoStages, 0,
                       sizeof settings, &settings);
    if (fraction != 0 && !reuseField) {
      if (!measure && s.timestamps) {
        s.motionMeasured = true;
        vkCmdWriteTimestamp2(cmd, VK_PIPELINE_STAGE_2_TOP_OF_PIPE_BIT, s.timestamps, 16);
      }
      auto writeField = [&](VkPipeline pass) {
        render(cmd, field, tileGrid, pass);
        transition(cmd, field.image, VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL,
                   VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL,
                   VK_PIPELINE_STAGE_2_COLOR_ATTACHMENT_OUTPUT_BIT,
                   VK_ACCESS_2_COLOR_ATTACHMENT_WRITE_BIT, videoReads,
                   VK_ACCESS_2_SHADER_SAMPLED_READ_BIT);
      };
      if (!fieldReady) {
        writeField(VK_NULL_HANDLE);
        fieldReady = true;
      }
      // Search reads the previous field and writes the candidate grid.
      // Resolve reads the candidates and overwrites the field. Reuse on
      // the same queue only after the previous reader has finished.
      transition(cmd, candidates.image, VK_IMAGE_LAYOUT_UNDEFINED,
                 VK_IMAGE_LAYOUT_GENERAL, VK_PIPELINE_STAGE_2_FRAGMENT_SHADER_BIT,
                 0, VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT,
                 VK_ACCESS_2_SHADER_STORAGE_WRITE_BIT);
      vkCmdBindDescriptorSets(cmd, VK_PIPELINE_BIND_POINT_COMPUTE, layout, 0,
                              1, &s.descriptors, 0, nullptr);
      vkCmdBindPipeline(cmd, VK_PIPELINE_BIND_POINT_COMPUTE, motion);
      vkCmdDispatch(cmd, tileGrid.width, tileGrid.height, 1);
      transition(cmd, candidates.image, VK_IMAGE_LAYOUT_GENERAL,
                 VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL,
                 VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT,
                 VK_ACCESS_2_SHADER_STORAGE_WRITE_BIT,
                 VK_PIPELINE_STAGE_2_FRAGMENT_SHADER_BIT,
                 VK_ACCESS_2_SHADER_SAMPLED_READ_BIT);
      writeField(resolve);
      if (!measure && s.timestamps)
        vkCmdWriteTimestamp2(cmd, VK_PIPELINE_STAGE_2_BOTTOM_OF_PIPE_BIT, s.timestamps, 17);
    }
    if (!motionOnly) {
      auto shader = fraction != 0 ? repair : pipeline;
      if (pass.inputs) {
        plugins->run(*this, pass, cmd, target, shader, settings, s,
                     prepare ? 2 : unsigned(&s - slots));
      } else {
        render(cmd, target, extent, shader);
      }
    }
    if (measure && measurePixels && fraction != 0) {
      VkMemoryBarrier2 visibility{VK_STRUCTURE_TYPE_MEMORY_BARRIER_2};
      visibility.srcStageMask = VK_PIPELINE_STAGE_2_FRAGMENT_SHADER_BIT;
      visibility.srcAccessMask = VK_ACCESS_2_SHADER_STORAGE_WRITE_BIT;
      visibility.dstStageMask = VK_PIPELINE_STAGE_2_HOST_BIT;
      visibility.dstAccessMask = VK_ACCESS_2_HOST_READ_BIT;
      VkDependencyInfo dep{VK_STRUCTURE_TYPE_DEPENDENCY_INFO};
      dep.memoryBarrierCount = 1;
      dep.pMemoryBarriers = &visibility;
      vkCmdPipelineBarrier2(cmd,&dep);
    }
    if (prepare) {
      // No WSI image or acquire semaphore is consumed by a discarded guess.
      if (!motionOnly) {
        transition(cmd, fallback.image, VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL,
                   VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL, VK_PIPELINE_STAGE_2_COLOR_ATTACHMENT_OUTPUT_BIT,
                   VK_ACCESS_2_COLOR_ATTACHMENT_WRITE_BIT, VK_PIPELINE_STAGE_2_TRANSFER_BIT,
                   VK_ACCESS_2_TRANSFER_READ_BIT);
        if (s.timestamps && record)
          vkCmdWriteTimestamp2(cmd, VK_PIPELINE_STAGE_2_BOTTOM_OF_PIPE_BIT, s.timestamps, firstQuery + 1);
      }
      VK(vkEndCommandBuffer(cmd));
      VkSubmitInfo submit{VK_STRUCTURE_TYPE_SUBMIT_INFO};
      submit.commandBufferCount = 1;
      submit.pCommandBuffers = &cmd;
      VK(vkResetFences(device, 1, &rendered));
      VK(vkQueueSubmit(queue, 1, &submit, rendered));
      if (record && s.timestamps) s.recordedQueries = firstQuery + 2;
    } else {
      submitDraw(s, record ? firstQuery + 1 : 0);
    }
    historyRead = fraction != 0;
  }
  int present(uint64_t leadUs = 0, uint64_t deadline = 0,
              uint64_t (*clock)() = nullptr, uint64_t *submitted = nullptr) {
    if (!window)
      return 0;
    VkPresentInfoKHR p{VK_STRUCTURE_TYPE_PRESENT_INFO_KHR};
    p.waitSemaphoreCount = 1;
    p.pWaitSemaphores = &targets[index].ready;
    p.swapchainCount = 1;
    p.pSwapchains = &chain;
    p.pImageIndices = &index;
    auto result = timing.present(device, queue, p, leadUs, deadline, clock, submitted);
    if (timing.traceClock && traceId) {
      m7_fsr_log("[fsr-v1] id=%" PRIu64 " decode_queue=%" PRIu64
                   " acquire=%" PRIu64 " acquired=%" PRIu64 " draw_queue=%" PRIu64
                   " vk_enter=%" PRIu64 " vk_leave=%" PRIu64 " vk_result=%d lead=%" PRIu64
                   " wsi_ns=%" PRIu64 " wsi_domain=%d wsi_error_ns=%" PRIu64 " image=%u"
                   " wsi=%s wsi_before=%" PRIu64 " wsi_after=%" PRIu64 " wsi_retries=%u\n",
                   traceId, traceDecodeSubmit, acquireStart, acquireEnd,
                   drawSubmit, timing.enter, timing.leave, int(result), leadUs,
                   timing.requestedNs, int(timing.clock.timeDomain), timing.deviationNs, index,
                   timing.status, timing.sampleStart, timing.sampleEnd, timing.retries);
      traceId = 0;
    }
    if (result == VK_SUBOPTIMAL_KHR || result == VK_ERROR_OUT_OF_DATE_KHR)
      rebuild = true;
    else
      VK(result);
    // SUBOPTIMAL accepts the image. OUT_OF_DATE did not queue a present.
    return result == VK_ERROR_OUT_OF_DATE_KHR ? 1 : 0;
  }
};

// SDL_SetError() returns false in SDL 3, which would read as success here.
static int failure(const char *why) {
  SDL_SetError("%s", why);
  return -1;
}
template <class F> static int protect(F run) {
  try {
    return run();
  } catch (const char *why) {
    return failure(why);
  } catch (...) {
    return failure("Vulkan presenter exception");
  }
}
M7Display *m7_display_open(SDL_Window *window, int profile, int width,
                           int height, int hdr, int vsync, int smoothing,
                           uint32_t desaturate, const uint32_t *luma,
                           int timedImages, int fps) {
  return m7_display_open_input(window, profile, width, height, hdr, vsync,
                                smoothing, desaturate, luma, timedImages, fps,
                                M7_INPUT_DIRECT);
}
M7Display *m7_display_open_input(SDL_Window *window, int profile, int width,
                                 int height, int hdr, int vsync, int smoothing,
                                 uint32_t desaturate, const uint32_t *luma,
                                 int timedImages, int fps, int input) {
  M7Display *out = nullptr;
  protect([&]() {
    require(profile == 0x10000 || profile == 0x20000 || profile == 0x40000 ||
                profile == 0x80000,
            "invalid PyroWave profile");
    require(!hdr || profile >= 0x40000, "HDR requires ten bits");
    require(desaturate <= 100, "invalid grayscale strength");
    require(input >= M7_INPUT_DIRECT && input <= M7_INPUT_DECODER, "invalid plane source");
    const bool full = profile == 0x20000 || profile == 0x80000;
    require(width >= 256 && height >= 256 && width <= 8192 && height <= 8192 &&
            width * height <= 3840 * 2160 && (full || !((width | height) & 1)),
            "invalid PyroWave dimensions");
    const char *optIn = input == M7_INPUT_DIRECT ? SDL_getenv("SOOKI_PYRO_ASYNC_COMPUTE") : nullptr;
    for (;;) {
      auto d = std::make_unique<M7Display>();
      d->window = window;
      d->input = input;
      d->ten = profile >= 0x40000;
      d->hdr = hdr;
      d->vsync = vsync;
      d->smoothing = smoothing;
      d->filterSettings[0] = desaturate;
      d->filterSettings[1] = luma != nullptr;
      d->bufferedFifo = timedImages >= 5;
      try {
        d->init(width, height, profile == 0x20000 || profile == 0x80000,
                timedImages > 0, optIn);
        // 4K 4:4:4 compute decode can exceed one 116 Hz frame during
        // clock transitions. Keep the request scoped to this display.
        const char *hold = SDL_getenv("SOOKI_DECK_GPU_HOLD");
        if (profile == 0x80000 && width >= 3840 && height >= 2160 && fps >= 100 &&
            (!hold || std::strcmp(hold, "0")))
          d->performance.request(d->gpu);
        if (luma)
          for (auto &s : d->slots)
            std::copy_n(luma, lutWords, s.mapped - lutWords);
        if (d->ten && !d->hdr) {
          // Match the D3D11 curves even if the stream switches to PQ later.
          ToneMap tone;
          tone_init(&tone);
          for (auto &s : d->slots) {
            auto *curve = s.mapped + hudWords;
            std::memcpy(curve, tone.pq, sizeof(tone.pq));
            std::copy_n(tone.gamma, 4096, curve + 1024);
          }
        }
        if (d->bufferedFifo && d->smoothing)
          d->primeProjection();
        out = d.release();
        return 0;
      } catch (const char *why) {
        // Retry only a failed dual-queue setup. Recreate the device and
        // codec together so their borrowed queue descriptions stay valid.
        if (d->dci.queueCreateInfoCount != 2)
          throw;
        std::fprintf(stderr, "[vulkan] Compute setup failed (%s), retrying graphics\n", why);
        optIn = nullptr;
      }
    }
  });
  return out;
}
int m7_display_readback(M7Display *d, const uint8_t *bytes, size_t length,
                        const M7PyroPacket *packets, size_t count, uint32_t critical,
                        uint8_t *planes, size_t capacity) {
  if (!d || d->input != M7_INPUT_FILTER)
    return failure("not a filter display");
  int r = m7_pyro_decode_v2(d->codec, bytes, length, packets, count, critical, planes, capacity);
  if (r <= 0) SDL_SetError("%s", m7_pyro_last_failure(d->codec));
  return r;
}
int m7_display_upload(M7Display *d, const uint8_t *planes, size_t length) {
  if (!d || d->input == M7_INPUT_DIRECT)
    return failure("not a planar display");
  return protect([&]() { return d->decode(planes, length, nullptr, 0, 0); });
}
// During a timed present the worker owns the swapchain and graphics
// queue. Only an independent decode on the separate compute queue can
// overlap it. A history release would submit to graphics as well.
int m7_display_can_overlap_decode(const M7Display *d) {
  return d->input == M7_INPUT_DIRECT && d->playout && d->timedFifo && d->compute && d->compute != d->queue &&
         !d->historyRead && !d->reading && !d->slots[d->current].decodePending;
}
int m7_display_decode(M7Display *d, const uint8_t *bytes, size_t length,
                      const M7PyroPacket *packets, size_t count,
                      uint32_t critical) {
  if (!d || d->input != M7_INPUT_DIRECT)
    return failure("not a direct display");
  return protect(
      [&]() { return d->decode(bytes, length, packets, count, critical); });
}
void m7_display_hud_scale(M7Display *d, unsigned percent) {
  if (d && percent >= 75 && percent <= 175)
    d->hudScale = percent / 100.f;
}
int m7_display_draw(M7Display *d, int pq, float fraction,
                    const uint32_t *pixels, int w, int h, int stride,
                    uint64_t revision, const uint8_t *graph, int count) {
  return m7_display_draw_frame(d, pq, fraction, pixels, w, h, stride, revision,
                               graph, count, nullptr);
}
int m7_display_draw_frame(M7Display *d, int pq, float fraction,
                          const uint32_t *pixels, int w, int h, int stride,
                          uint64_t revision, const uint8_t *graph, int count,
                          const M7FrameMeta *frame) {
  return protect([&]() {
    d->draw(pq, fraction, pixels, w, h, stride, revision, graph, count, frame);
    return 0;
  });
}
void *m7_display_draw_device(M7Display *d) {
  if (protect([&]() {
      if (!d->plugins) {
        d->plugins = std::make_unique<PluginStage>();
        d->plugins->composite.setup(d->device, d->format.format, d->vert, d->sampler);
      }
      auto &out = d->plugins->deviceInfo;
      out = {sizeof(out), d->instance, d->gpu, d->device, vkGetDeviceProcAddr};
      return 0;
    })) return nullptr;
  return &d->plugins->deviceInfo;
}
void m7_display_set_draw(M7Display *d, void *inputs, uint64_t id, uint64_t now) {
  d->pass = {static_cast<DrawInputs *>(inputs), id, now, nullptr};
}
void m7_display_finish_draw(M7Display *d) {
  if (d->plugins) vkDeviceWaitIdle(d->device);
}
int m7_display_redraw(M7Display *d) {
  return protect([&] { return d->redraw(); });
}
void m7_display_reset_motion(M7Display *d) {
  if (d->plugins) {
    d->plugins->hasPrevious = false;
    ++d->plugins->epoch;
    for (auto &layer : d->plugins->layers) layer.valid = false;
  }
  for (auto& slot : d->slots) slot.measuredPixels = 0;
  d->retiredPixels = 0;
  d->history = {};
  d->prepared = d->motionPrepared = d->hasHistory = d->canPredict = false;
  d->projectedSteps = 0;
  // Leave the device layout and any in-flight reads intact.
}
int m7_display_predict(M7Display *d, float fraction) {
  return protect([&]() { return d->predict(fraction); });
}
int m7_display_replace(M7Display *d) {
  return m7_display_replace_step(d, 1);
}
int m7_display_replace_step(M7Display *d, unsigned step) {
  return m7_display_project(d, step, 1.f + step);
}
int m7_display_project(M7Display *d, unsigned step, float phase) {
  return protect([&]() { return step ? d->predict(phase, step) : 0; });
}
int m7_display_prepare_projection(M7Display *d, float phase) {
  return protect([&] { return d->prepareProjection(phase); });
}
int m7_display_prepare_stall(M7Display *d, unsigned step, float phase) {
  return protect([&] { return step ? d->prepareProjection(phase, false, step) : 0; });
}
int m7_display_prepare_motion(M7Display *d) {
  // Only the final pixel pass uses phase. Search and resolve are pair-relative.
  return protect([&] { return d->prepareProjection(2.f, true); });
}
uint64_t m7_display_motion_time(const M7Display *d, uint64_t *finish) {
  *finish = d->finishUs;
  return d->motionUs;
}
int m7_display_timed_fifo(const M7Display *d) {
  return d->timedFifo ? int(d->targets.size()) : 0;
}
int m7_display_start_worker(M7Display *d, uint64_t (*clock)(), int playout) {
  return protect([&] {
    d->playout = playout != 0;
    d->serviceClock = d->playout ? clock : nullptr;
    d->worker.start(clock, [](void *p, uint64_t deadline, uint64_t (*now)(), uint64_t &stamp) {
      auto *display = static_cast<M7Display *>(p);
      if (display->playout && display->timedFifo)
        return display->present(0, deadline, now, &stamp);
      // Single-flight compatibility path, also used if a recreated swapchain
      // no longer has an absolute presentation clock.
      const auto start = now();
      const uint64_t lead = display->playout ? 0 : 1600;
      if (deadline > start + lead)
        std::this_thread::sleep_for(std::chrono::microseconds(deadline - start - lead));
      stamp = now();
      return display->present(deadline > stamp ? deadline - stamp : 0);
    }, d);
    return 0;
  });
}
int m7_display_enqueue(M7Display *d, uint64_t target, uint64_t (*gate)(void *), void *tracker) {
  return d->worker.enqueue(target, gate, tracker) ? 0 : failure("Vulkan handoff still pending");
}
int m7_display_finish(M7Display *d, uint64_t *stamp, uint64_t *target) {
  int status = d->worker.finish(*stamp, *target);
  return status < 0 ? failure("Vulkan presentation worker failed") : status;
}
int m7_display_timed(const M7Display *d) {
  return d->timing.available;
}
void m7_display_tag_original(M7Display *d, uint64_t id, uint64_t decodeCall) {
  auto &s = d->slots[d->current ^ 1];
  s.originalId = id;
  s.decodeCall = decodeCall;
}
uint64_t m7_display_retired_ready(const M7Display *d, uint64_t *id, uint64_t *real,
                                  uint64_t *projection) {
  *id = d->retiredId;
  *real = d->realService;
  *projection = d->projectionService;
  return d->retiredReady;
}
void m7_display_end_trace(M7Display *d) {
  // The display outlives Playback. Retire the last two GPU slots before
  // its diagnostic writer closes, without waiting during frame delivery.
  if (d->timing.traceClock && vkDeviceWaitIdle(d->device) == VK_SUCCESS) {
    for (auto &s : d->slots) {
      uint64_t ticks[16];
      if (s.recordedQueries && !vkGetQueryPoolResults(d->device, s.timestamps, 0,
          s.recordedQueries, sizeof ticks, ticks, sizeof(uint64_t), VK_QUERY_RESULT_64_BIT))
        d->sampleGpu(s, ticks);
    }
  }
  d->timing.traceClock = nullptr;
}
void m7_display_trace(M7Display *d, uint64_t (*clock)(), uint64_t serial) {
  d->timing.traceClock = clock;
  d->traceId = serial;
  // The next compute submission may precede this image's presentation.
  d->traceDecodeSubmit = d->projectedSteps ? 0 : d->decodeSubmit;
  auto &s = d->slots[d->current ^ 1];
  if (serial && s.recordedQueries >= 4 && s.recordedQueries <= 16)
    s.traceIds[s.recordedQueries/2-2] = serial;
}
int m7_display_present(M7Display *d, uint64_t leadUs) {
  return protect([&]() { return d->present(leadUs); });
}
void m7_display_close(M7Display *d) { delete d; }

void m7_display_hdr(M7Display *d, const M7Hdr *metadata) {
  d->mastering = metadata ? *metadata : M7Hdr{};
}

void m7_display_extent(const M7Display *d, uint32_t *width, uint32_t *height) {
  *width = d->extent.width;
  *height = d->extent.height;
}

uint64_t m7_display_gpu_time(M7Display *d, uint64_t *draw) {
  *draw = d->drawUs;
  return d->decodeUs;
}
uint64_t m7_display_original_time(const M7Display *d) {
  return d->originalUs;
}
uint64_t m7_display_decode_ready(const M7Display *d, uint64_t by) {
  const auto fence = d->slots[d->current].decoded;
  if (!d->serviceClock || !fence) return 0;
  const uint64_t now = d->serviceClock();
  if (now > by) return 0;
  // The caller has a confirmed shorter successor. A timeout simply keeps
  // the normal picture on the queue, with its original presentation time.
  const auto result = vkWaitForFences(d->device, 1, &fence, VK_TRUE, (by-now)*1000);
  return result == VK_SUCCESS ? d->serviceClock() : 0;
}
uint64_t m7_display_interpolation_time(const M7Display *d) {
  return d->interpolationUs;
}
uint64_t m7_display_projection_time(const M7Display *d) {
  return d->projectionUs;
}
uint32_t m7_display_changed_pixels(M7Display *d, uint32_t *changed) {
  *changed = d->changedPixels;
  auto total = d->retiredPixels;
  d->retiredPixels = 0;
  return total;
}
