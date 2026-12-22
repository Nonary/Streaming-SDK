#pragma once
#include <algorithm>
#include <chrono>
#include <cstdio>
#include <cstring>
#include <thread>
#include <vector>
#include <volk.h>

namespace tsuki_vk {
inline bool hasExtension(const std::vector<VkExtensionProperties> &extensions,
                         const char *name) {
  return std::any_of(extensions.begin(), extensions.end(), [&](auto &ext) {
    return !std::strcmp(ext.extensionName, name);
  });
}

// Mesa owns the Wayland surface commit timer. Express the adaptive policy's
// target through WSI on supporting drivers.
struct PresentTiming {
  VkPhysicalDevicePresentTimingFeaturesEXT features{
      VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PRESENT_TIMING_FEATURES_EXT};
  bool requested{}, enabled{}, available{};
  VkSwapchainCalibratedTimestampInfoEXT stage{
      VK_STRUCTURE_TYPE_SWAPCHAIN_CALIBRATED_TIMESTAMP_INFO_EXT};
  VkCalibratedTimestampInfoKHR clock{
      VK_STRUCTURE_TYPE_CALIBRATED_TIMESTAMP_INFO_KHR};
  uint64_t domain{}, timed{};
  uint64_t (*traceClock)(){};
  uint64_t enter{}, leave{}, requestedNs{}, deviationNs{}, sampleStart{}, sampleEnd{};
  unsigned retries{};
  const char *status{"off"};

  void prepareInstance(std::vector<const char *> &extensions) {
    uint32_t count = 0;
    if (vkEnumerateInstanceExtensionProperties(nullptr, &count, nullptr))
      return;
    std::vector<VkExtensionProperties> available(count);
    if (vkEnumerateInstanceExtensionProperties(nullptr, &count,
                                               available.data()) ||
        !hasExtension(available,
                      VK_KHR_GET_SURFACE_CAPABILITIES_2_EXTENSION_NAME))
      return;
    extensions.push_back(VK_KHR_GET_SURFACE_CAPABILITIES_2_EXTENSION_NAME);
    requested = true;
  }

  void prepareDevice(VkPhysicalDevice gpu, VkSurfaceKHR surface,
                     const std::vector<VkExtensionProperties> &available,
                     std::vector<const char *> &extensions,
                     VkPhysicalDeviceVulkan13Features &base) {
    const char *required[] = {VK_KHR_PRESENT_ID_2_EXTENSION_NAME,
                              VK_KHR_CALIBRATED_TIMESTAMPS_EXTENSION_NAME,
                              VK_EXT_PRESENT_TIMING_EXTENSION_NAME};
    if (!requested || !vkGetPhysicalDeviceSurfaceCapabilities2KHR)
      return;
    for (auto name : required)
      if (!hasExtension(available, name))
        return;
    VkPhysicalDeviceFeatures2 query{
        VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_FEATURES_2};
    query.pNext = &features;
    vkGetPhysicalDeviceFeatures2(gpu, &query);
    if (!features.presentAtAbsoluteTime)
      return;
    VkPhysicalDeviceSurfaceInfo2KHR info{
        VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_SURFACE_INFO_2_KHR};
    info.surface = surface;
    VkSurfaceCapabilities2KHR caps{
        VK_STRUCTURE_TYPE_SURFACE_CAPABILITIES_2_KHR};
    VkPresentTimingSurfaceCapabilitiesEXT timing{
        VK_STRUCTURE_TYPE_PRESENT_TIMING_SURFACE_CAPABILITIES_EXT};
    caps.pNext = &timing;
    if (vkGetPhysicalDeviceSurfaceCapabilities2KHR(gpu, &info, &caps) ||
        !timing.presentAtAbsoluteTimeSupported)
      return;
    for (auto name : required)
      extensions.push_back(name);
    features.presentTiming = features.presentAtRelativeTime = VK_FALSE;
    base.pNext = &features;
    enabled = true;
  }

  void refresh(VkPhysicalDevice gpu, VkDevice device, VkSwapchainKHR chain) {
    available = false;
    if (!enabled || !vkGetSwapchainTimeDomainPropertiesEXT ||
        !vkGetPhysicalDeviceCalibrateableTimeDomainsKHR ||
        !vkGetCalibratedTimestampsKHR)
      return;
    uint32_t n = 0;
    if (vkGetPhysicalDeviceCalibrateableTimeDomainsKHR(gpu, &n, nullptr) || !n)
      return;
    std::vector<VkTimeDomainKHR> clocks(n);
    if (vkGetPhysicalDeviceCalibrateableTimeDomainsKHR(gpu, &n, clocks.data()))
      return;
    VkSwapchainTimeDomainPropertiesEXT props{
        VK_STRUCTURE_TYPE_SWAPCHAIN_TIME_DOMAIN_PROPERTIES_EXT};
    if (vkGetSwapchainTimeDomainPropertiesEXT(device, chain, &props, nullptr) ||
        !props.timeDomainCount)
      return;
    std::vector<VkTimeDomainKHR> types(props.timeDomainCount);
    std::vector<uint64_t> ids(props.timeDomainCount);
    props.pTimeDomains = types.data();
    props.pTimeDomainIds = ids.data();
    if (vkGetSwapchainTimeDomainPropertiesEXT(device, chain, &props, nullptr))
      return;
    for (uint32_t i = 0; i < props.timeDomainCount; ++i) {
      if (types[i] == VK_TIME_DOMAIN_DEVICE_KHR ||
          std::find(clocks.begin(), clocks.end(), types[i]) == clocks.end())
        continue;
      bool local = types[i] == VK_TIME_DOMAIN_PRESENT_STAGE_LOCAL_EXT;
      clock.timeDomain = types[i];
      clock.pNext = local || types[i] == VK_TIME_DOMAIN_SWAPCHAIN_LOCAL_EXT
                        ? &stage
                        : nullptr;
      stage.swapchain = chain;
      stage.timeDomainId = domain = ids[i];
      stage.presentStage =
          local ? VK_PRESENT_STAGE_IMAGE_FIRST_PIXEL_VISIBLE_BIT_EXT : 0;
      available = true;
      std::fprintf(stderr, "[vulkan] adaptive present clock=%d\n", types[i]);
      break;
    }
  }

  // For timed FIFO, bind an absolute client deadline to the calibrated device
  // clock at submission. Queueing can overlap GPU work and previous scanout.
  // The legacy caller supplies only a relative lead after its CPU wait.
  VkResult present(VkDevice device, VkQueue queue, VkPresentInfoKHR &info,
                   uint64_t &leadUs, uint64_t deadline, uint64_t (*clockUs)(),
                   uint64_t *submitted) {
    auto enqueue = [&]() {
      if (clockUs) {
        uint64_t stamp = clockUs();
        // A failed calibration must never submit a queued image a whole
        // frame early. Fall back to a CPU hold for this commit only.
        if (!requestedNs && deadline > stamp) {
          std::this_thread::sleep_for(std::chrono::microseconds(deadline - stamp));
          stamp = clockUs();
        }
        *submitted = stamp;
      }
      if (traceClock) enter = traceClock();
      auto result = vkQueuePresentKHR(queue, &info);
      if (traceClock) leave = traceClock();
      return result;
    };
    requestedNs = deviationNs = sampleStart = sampleEnd = 0;
    retries = 0;
    if (!available || (!clockUs && !leadUs)) {
      status = available ? "no_lead" : "unsupported";
      return enqueue();
    }
    uint64_t now, error;
    auto sample = clockUs ? clockUs : traceClock;
    for (;;) {
      if (sample) sampleStart = sample();
      auto rc = vkGetCalibratedTimestampsKHR(device, 1, &clock, &now, &error);
      if (sample) sampleEnd = sample();
      if (rc || !now) {
        status = "clock_read";
        return enqueue();
      }
      deviationNs = error;
      if (clockUs && sampleEnd - sampleStart > 100) {
        status = "clock_bracket";
      } else {
        // Like M6 on Wayland, explicitly request the next repaint when
        // the deadline has passed. Omitting the timestamp lets Mesa
        // predict a FIFO phase instead. Never subtract an expired deadline.
        if (clockUs)
          leadUs = deadline > sampleEnd
              ? deadline - (sampleStart + (sampleEnd - sampleStart) / 2) : 0;
        if (error < 100000 && (!leadUs || error < leadUs * 1000)) break;
        status = "clock_error";
      }
      // A preempted clock sample must not park the presentation worker
      // for the entire buffer. Take one fresh bracket while time permits.
      // Never relax the accuracy test or retry the actual WSI submission.
      if (!clockUs || retries || sampleEnd >= deadline || deadline - sampleEnd <= 100)
        return enqueue();
      ++retries;
    }
    status = leadUs ? "timed" : "asap";
    // The policy clock is relative to common-c startup. Only the remaining
    // duration is shared between the two monotonic clock domains.
    VkPresentTimingInfoEXT target{VK_STRUCTURE_TYPE_PRESENT_TIMING_INFO_EXT};
    target.timeDomainId = domain;
    target.targetTime = now + leadUs * 1000;
    target.targetTimeDomainPresentStage = stage.presentStage;
    VkPresentTimingsInfoEXT times{VK_STRUCTURE_TYPE_PRESENT_TIMINGS_INFO_EXT};
    times.swapchainCount = 1;
    times.pTimingInfos = &target;
    times.pNext = info.pNext;
    info.pNext = &times;
    requestedNs = target.targetTime;
    ++timed;
    auto result = enqueue();
    info.pNext = times.pNext;
    return result;
  }
};
} // namespace tsuki_vk
