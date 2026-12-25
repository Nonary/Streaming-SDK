#pragma once
#include "draw_provider.h"
#include <vulkan/vulkan_core.h>

// For M7_DRAW_VULKAN only. The viewer lends its Vulkan 1.3 device during
// open, through close. Load commands via get_proc. No queue operations,
// submissions, waits, resets or ending the host's command buffer.
typedef struct {
    uint32_t size;
    VkInstance instance;
    VkPhysicalDevice physical;
    VkDevice device;
    PFN_vkGetDeviceProcAddr get_proc;
} M7VulkanDeviceV1; // M7DrawOpenV1.device

// Record commands outside a render pass. Dynamic rendering and synchronization2
// are enabled. End your render passes. Rebind all state you need. Resources
// referenced by commands must survive the submission. Keep one copy of mutable
// objects per slot. A new frame on that slot retires its previous commands.
// The effect and layer for the same frame can share a command buffer.
// The host drains outstanding commands before closing a provider.
enum { M7_VULKAN_DRAW_SLOTS = 3 };
typedef struct {
    uint32_t size, slot;
    VkCommandBuffer command;
} M7VulkanFrameV1; // M7DrawFrameV1.context

// M7DrawFrameV1.target and both M7ImageV1.texture and .view point to these
// borrowed descriptions. Layout GENERAL on entry AND return. Inputs are
// readable as sampled images and transfer sources. The output supports
// colour attachment and transfer writes. Single mip, single layer, top left
// origin. A source may supply a persistent immutable view this way or let
// the SDK upload RGBA/BGRA pixels. It owns any supplied GPU image until close.
typedef struct {
    uint32_t size;
    VkImage image;
    VkImageView view;
    VkFormat format;
} M7VulkanImageV1;
