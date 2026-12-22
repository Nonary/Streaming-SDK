#pragma once

#include <algorithm>
#include <vector>
#include <cstdio>
#include <cstring>
#if defined(__linux__) && __has_include(<libdrm/amdgpu_drm.h>)
#include <libdrm/amdgpu_drm.h>
#include <fcntl.h>
#include <sys/ioctl.h>
#include <unistd.h>
#endif

// One private DRM context per viewer. Closing the fd releases the request,
// including on process death. Never write a global sysfs power setting.
class DeckPerformance {
  int fd = -1;

public:
  DeckPerformance() = default;
  DeckPerformance(const DeckPerformance &) = delete;
  DeckPerformance &operator=(const DeckPerformance &) = delete;
  ~DeckPerformance() {
#ifdef AMDGPU_CTX_OP_SET_STABLE_PSTATE
    if (fd >= 0) close(fd);
#endif
  }

  void request(VkPhysicalDevice gpu) {
#if defined(AMDGPU_CTX_OP_GET_STABLE_PSTATE) && defined(AMDGPU_CTX_STABLE_PSTATE_PEAK)
    VkPhysicalDeviceProperties props;
    vkGetPhysicalDeviceProperties(gpu, &props);
    if (fd >= 0 || props.vendorID != 0x1002 || props.deviceID != 0x1435)
      return;
    uint32_t n = 0;
    if (vkEnumerateDeviceExtensionProperties(gpu, nullptr, &n, nullptr) || !n)
      return;
    std::vector<VkExtensionProperties> extensions(n);
    if (vkEnumerateDeviceExtensionProperties(gpu, nullptr, &n, extensions.data()) ||
        !std::any_of(extensions.begin(), extensions.end(), [](const auto &e) {
          return !std::strcmp(e.extensionName, VK_EXT_PHYSICAL_DEVICE_DRM_EXTENSION_NAME);
        })) return;
    VkPhysicalDeviceDrmPropertiesEXT drm{VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_DRM_PROPERTIES_EXT};
    VkPhysicalDeviceProperties2 p{VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PROPERTIES_2};
    p.pNext = &drm;
    vkGetPhysicalDeviceProperties2(gpu, &p);
    if (!drm.hasRender) return;
    char path[128], level[32]{};
    std::snprintf(path, sizeof path, "/sys/class/drm/renderD%lld/device/power_dpm_force_performance_level",
                  (long long)drm.renderMinor);
    auto *file = std::fopen(path, "r");
    if (!file) return;
    bool automatic = std::fscanf(file, "%31s", level) == 1 && !std::strcmp(level, "auto");
    std::fclose(file);
    if (!automatic) return;
    std::snprintf(path, sizeof path, "/dev/dri/renderD%lld", (long long)drm.renderMinor);
    int node = open(path, O_RDWR | O_CLOEXEC);
    if (node < 0) return;
    union drm_amdgpu_ctx ctx{};
    ctx.in.op = AMDGPU_CTX_OP_ALLOC_CTX;
    ctx.in.priority = AMDGPU_CTX_PRIORITY_NORMAL;
    if (!ioctl(node, DRM_IOCTL_AMDGPU_CTX, &ctx)) {
      const auto id = ctx.out.alloc.ctx_id;
      ctx = {};
      ctx.in.op = AMDGPU_CTX_OP_SET_STABLE_PSTATE;
      ctx.in.ctx_id = id;
      ctx.in.flags = AMDGPU_CTX_STABLE_PSTATE_PEAK;
      if (!ioctl(node, DRM_IOCTL_AMDGPU_CTX, &ctx)) {
        ctx = {};
        ctx.in.op = AMDGPU_CTX_OP_GET_STABLE_PSTATE;
        ctx.in.ctx_id = id;
        if (!ioctl(node, DRM_IOCTL_AMDGPU_CTX, &ctx) &&
            (ctx.out.pstate.flags & AMDGPU_CTX_STABLE_PSTATE_FLAGS_MASK) == AMDGPU_CTX_STABLE_PSTATE_PEAK) {
          fd = node;
          std::fprintf(stderr, "[vulkan] Deck GPU performance hold active\n");
          return;
        }
      }
    }
    close(node);
    std::fprintf(stderr, "[vulkan] Deck GPU performance hold unavailable\n");
#else
    (void)gpu;
#endif
  }
};
