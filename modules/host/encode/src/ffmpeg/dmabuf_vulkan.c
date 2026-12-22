// SPDX-License-Identifier: GPL-3.0-or-later
#include "dmabuf_vulkan.h"

#include <errno.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#ifdef __FreeBSD__
#include <sys/types.h>
#else
#include <sys/sysmacros.h>
#endif

#include <libavutil/hwcontext.h>
#include <libavutil/hwcontext_drm.h>
#include <libavutil/hwcontext_vulkan.h>

#if LIBAVUTIL_VERSION_MAJOR >= 60 && defined(VK_KHR_video_encode_queue)
#include <unistd.h>

#include "dmabuf_vulkan_spv.h"

#define DEVICE_COMMANDS(X) \
  X(GetDeviceQueue2) X(CreateCommandPool) X(DestroyCommandPool) \
  X(AllocateCommandBuffers) X(ResetCommandBuffer) X(BeginCommandBuffer) X(EndCommandBuffer) \
  X(CreateFence) X(DestroyFence) X(ResetFences) X(WaitForFences) \
  X(CreateSampler) X(DestroySampler) X(CreateDescriptorSetLayout) X(DestroyDescriptorSetLayout) \
  X(CreateDescriptorPool) X(DestroyDescriptorPool) X(AllocateDescriptorSets) X(UpdateDescriptorSets) \
  X(CreatePipelineLayout) X(DestroyPipelineLayout) X(CreateShaderModule) X(DestroyShaderModule) \
  X(CreateComputePipelines) X(DestroyPipeline) X(CreateImageView) X(DestroyImageView) \
  X(CmdPipelineBarrier2) X(CmdBindPipeline) X(CmdBindDescriptorSets) X(CmdPushConstants) \
  X(CmdDispatch) X(QueueSubmit2)

struct vk_commands {
#define DECLARE(cmd) PFN_vk##cmd cmd;
  DEVICE_COMMANDS(DECLARE)
#undef DECLARE
};

struct color_push {
  int region[4];
  float coefficients[2], luma_codes[2], chroma_codes[2];
  int swap_red_blue;
};

_Static_assert(sizeof(struct color_push) == 44, "Vulkan push constant layout");

struct vibe_vulkan_dma {
  AVBufferRef *device_ref, *input_frames;
  AVHWDeviceContext *device_ctx;
  AVVulkanDeviceContext *vk;
  struct vk_commands commands;
  VkQueue queue;
  uint32_t family;
  int internally_synchronized;
  VkCommandPool command_pool;
  VkCommandBuffer command;
  VkFence fence;
  VkSampler sampler;
  VkDescriptorSetLayout set_layout;
  VkDescriptorPool descriptor_pool;
  VkDescriptorSet descriptors;
  VkPipelineLayout layout;
  VkPipeline pipeline;
};

struct image_use {
  AVVkFrame *frame;
  int index;
  VkAccessFlags2 access;
};

static int physical_drm_properties(const AVBufferRef *device,
                                   VkPhysicalDeviceDrmPropertiesEXT *drm) {
  const AVHWDeviceContext *context = (const AVHWDeviceContext *)device->data;
  if (context->type != AV_HWDEVICE_TYPE_VULKAN) return AVERROR(EINVAL);
  const AVVulkanDeviceContext *vk = context->hwctx;
  if (!vk->get_proc_addr || !vk->phys_dev) return AVERROR(ENOTSUP);
  int drm_properties = 0;
  for (int i = 0; i < vk->nb_enabled_dev_extensions; ++i)
    drm_properties |= !strcmp(vk->enabled_dev_extensions[i], VK_EXT_PHYSICAL_DEVICE_DRM_EXTENSION_NAME);
  if (!drm_properties) return AVERROR(ENOTSUP);
  PFN_vkGetPhysicalDeviceProperties2 properties =
      (PFN_vkGetPhysicalDeviceProperties2)vk->get_proc_addr(vk->inst, "vkGetPhysicalDeviceProperties2");
  if (!properties) return AVERROR(ENOTSUP);
  *drm = (VkPhysicalDeviceDrmPropertiesEXT){
    .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_DRM_PROPERTIES_EXT,
  };
  properties(vk->phys_dev, &(VkPhysicalDeviceProperties2){
    .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PROPERTIES_2,
    .pNext = drm,
  });
  return 0;
}

int vibe_vulkan_verify_render_node(const AVBufferRef *device, const AVBufferRef *render) {
  const AVHWDeviceContext *render_context = (const AVHWDeviceContext *)render->data;
  if (render_context->type != AV_HWDEVICE_TYPE_DRM) return AVERROR(EINVAL);
  const AVDRMDeviceContext *drm_device = render_context->hwctx;
  if (drm_device->fd < 0) return AVERROR(ENODEV);
  struct stat node;
  if (fstat(drm_device->fd, &node) < 0) return AVERROR(errno);
  if (!S_ISCHR(node.st_mode)) return AVERROR(ENODEV);
  VkPhysicalDeviceDrmPropertiesEXT drm;
  int status = physical_drm_properties(device, &drm);
  if (status < 0) return status;
  const unsigned maj = major(node.st_rdev), min = minor(node.st_rdev);
  if (drm.hasRender && drm.renderMajor == maj && drm.renderMinor == min)
    return 0;
#ifndef __FreeBSD__
  if (drm.hasPrimary && drm.primaryMajor == maj && drm.primaryMinor == min)
    return 0;
#endif
  return AVERROR(ENODEV);
}

#ifdef __linux__
int vibe_vulkan_probe_render_node(const AVBufferRef *device, uint32_t *node_major,
                                  uint32_t *node_minor) {
  VkPhysicalDeviceDrmPropertiesEXT drm;
  int status = physical_drm_properties(device, &drm);
  if (status < 0) return status;
  if (!drm.hasRender || drm.renderMajor != 226 || drm.renderMinor < 128 ||
      drm.renderMinor > UINT32_MAX)
    return AVERROR(ENODEV);
  *node_major = drm.renderMajor;
  *node_minor = drm.renderMinor;
  return 0;
}
#endif

struct vibe_vulkan_dma *vibe_vulkan_dma_create(void) {
  return calloc(1, sizeof(struct vibe_vulkan_dma));
}

void vibe_vulkan_dma_free(struct vibe_vulkan_dma *s) {
  if (!s) return;
  if (s->vk) {
    VkDevice device = s->vk->act_dev;
    const VkAllocationCallbacks *alloc = s->vk->alloc;
    if (s->pipeline) s->commands.DestroyPipeline(device, s->pipeline, alloc);
    if (s->layout) s->commands.DestroyPipelineLayout(device, s->layout, alloc);
    if (s->descriptor_pool) s->commands.DestroyDescriptorPool(device, s->descriptor_pool, alloc);
    if (s->set_layout) s->commands.DestroyDescriptorSetLayout(device, s->set_layout, alloc);
    if (s->sampler) s->commands.DestroySampler(device, s->sampler, alloc);
    if (s->fence) s->commands.DestroyFence(device, s->fence, alloc);
    if (s->command_pool) s->commands.DestroyCommandPool(device, s->command_pool, alloc);
  }
  av_buffer_unref(&s->input_frames);
  av_buffer_unref(&s->device_ref);
  free(s);
}

static int init_converter(struct vibe_vulkan_dma *s, AVHWFramesContext *target) {
  if (s->device_ref)
    return s->pipeline && s->device_ref->data == target->device_ref->data ? 0 : AVERROR(ENOTSUP);

  s->device_ref = av_buffer_ref(target->device_ref);
  if (!s->device_ref) return AVERROR(ENOMEM);
  s->device_ctx = (AVHWDeviceContext *)s->device_ref->data;
  s->vk = s->device_ctx->hwctx;
  VkDevice device = s->vk->act_dev;
  const VkAllocationCallbacks *alloc = s->vk->alloc;
  if (!s->vk->get_proc_addr) return AVERROR(ENOTSUP);
  PFN_vkGetDeviceProcAddr get_command =
      (PFN_vkGetDeviceProcAddr)s->vk->get_proc_addr(s->vk->inst, "vkGetDeviceProcAddr");
  if (!get_command) return AVERROR(ENOTSUP);
#define LOAD(cmd) do { \
    s->commands.cmd = (PFN_vk##cmd)get_command(device, "vk" #cmd); \
    if (!s->commands.cmd) return AVERROR(ENOTSUP); \
  } while (0);
  DEVICE_COMMANDS(LOAD)
#undef LOAD

  const AVVulkanFramesContext *frames = target->hwctx;
  if ((frames->usage & (VK_IMAGE_USAGE_STORAGE_BIT | VK_IMAGE_USAGE_VIDEO_ENCODE_SRC_BIT_KHR)) !=
      (VK_IMAGE_USAGE_STORAGE_BIT | VK_IMAGE_USAGE_VIDEO_ENCODE_SRC_BIT_KHR))
    return AVERROR(ENOTSUP);

  int found_family = 0;
  for (int i = 0; i < s->vk->nb_qf; ++i) {
    const AVVulkanDeviceQueueFamily *family = &s->vk->qf[i];
    if (family->num > 0 && (family->flags & VK_QUEUE_COMPUTE_BIT)) {
      s->family = family->idx;
      found_family = 1;
      break;
    }
  }
  if (!found_family) return AVERROR(ENOTSUP);
  /* FFmpeg 8 creates its queues with zero flags and exports queue locks.
   * Later libavutil also publishes the exact queue creation flags. */
  VkDeviceQueueCreateFlags queue_flags = 0;
#if LIBAVUTIL_VERSION_MAJOR >= 61
  queue_flags = s->vk->queue_flags;
#endif
#ifdef VK_KHR_internally_synchronized_queues
  s->internally_synchronized =
      !!(queue_flags & VK_DEVICE_QUEUE_CREATE_INTERNALLY_SYNCHRONIZED_BIT_KHR);
#if LIBAVUTIL_VERSION_MAJOR < 61
  for (int i = 0; i < s->vk->nb_enabled_dev_extensions; ++i)
    if (!strcmp(s->vk->enabled_dev_extensions[i],
                VK_KHR_INTERNALLY_SYNCHRONIZED_QUEUES_EXTENSION_NAME))
      return AVERROR(ENOTSUP);
#endif
#endif
  int can_submit = s->internally_synchronized;
#if FF_API_VULKAN_SYNC_QUEUES
#pragma GCC diagnostic push
#pragma GCC diagnostic ignored "-Wdeprecated-declarations"
  can_submit |= s->vk->lock_queue && s->vk->unlock_queue;
#pragma GCC diagnostic pop
#endif
  if (!can_submit) return AVERROR(ENOTSUP);
  s->commands.GetDeviceQueue2(device, &(VkDeviceQueueInfo2){
    .sType = VK_STRUCTURE_TYPE_DEVICE_QUEUE_INFO_2,
    .flags = queue_flags,
    .queueFamilyIndex = s->family,
    .queueIndex = 0,
  }, &s->queue);
  if (!s->queue) return AVERROR(ENOTSUP);

#define PREPARE(call) do { if ((call) != VK_SUCCESS) return AVERROR(ENOTSUP); } while (0)
  PREPARE(s->commands.CreateCommandPool(device, &(VkCommandPoolCreateInfo){
    .sType = VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO,
    .flags = VK_COMMAND_POOL_CREATE_RESET_COMMAND_BUFFER_BIT,
    .queueFamilyIndex = s->family,
  }, alloc, &s->command_pool));
  PREPARE(s->commands.AllocateCommandBuffers(device, &(VkCommandBufferAllocateInfo){
    .sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO,
    .commandPool = s->command_pool,
    .level = VK_COMMAND_BUFFER_LEVEL_PRIMARY,
    .commandBufferCount = 1,
  }, &s->command));
  PREPARE(s->commands.CreateFence(device, &(VkFenceCreateInfo){
    .sType = VK_STRUCTURE_TYPE_FENCE_CREATE_INFO,
  }, alloc, &s->fence));
  PREPARE(s->commands.CreateSampler(device, &(VkSamplerCreateInfo){
    .sType = VK_STRUCTURE_TYPE_SAMPLER_CREATE_INFO,
    .magFilter = VK_FILTER_LINEAR,
    .minFilter = VK_FILTER_LINEAR,
    .addressModeU = VK_SAMPLER_ADDRESS_MODE_CLAMP_TO_EDGE,
    .addressModeV = VK_SAMPLER_ADDRESS_MODE_CLAMP_TO_EDGE,
    .addressModeW = VK_SAMPLER_ADDRESS_MODE_CLAMP_TO_EDGE,
  }, alloc, &s->sampler));

  const VkDescriptorSetLayoutBinding bindings[] = {
    {0, VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER, 1, VK_SHADER_STAGE_COMPUTE_BIT, NULL},
    {1, VK_DESCRIPTOR_TYPE_STORAGE_IMAGE, 1, VK_SHADER_STAGE_COMPUTE_BIT, NULL},
    {2, VK_DESCRIPTOR_TYPE_STORAGE_IMAGE, 1, VK_SHADER_STAGE_COMPUTE_BIT, NULL},
  };
  const VkDescriptorPoolSize descriptor_sizes[] = {
    {VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER, 1},
    {VK_DESCRIPTOR_TYPE_STORAGE_IMAGE, 2},
  };
  PREPARE(s->commands.CreateDescriptorSetLayout(device, &(VkDescriptorSetLayoutCreateInfo){
    .sType = VK_STRUCTURE_TYPE_DESCRIPTOR_SET_LAYOUT_CREATE_INFO,
    .bindingCount = 3,
    .pBindings = bindings,
  }, alloc, &s->set_layout));
  PREPARE(s->commands.CreateDescriptorPool(device, &(VkDescriptorPoolCreateInfo){
    .sType = VK_STRUCTURE_TYPE_DESCRIPTOR_POOL_CREATE_INFO,
    .maxSets = 1,
    .poolSizeCount = 2,
    .pPoolSizes = descriptor_sizes,
  }, alloc, &s->descriptor_pool));
  PREPARE(s->commands.AllocateDescriptorSets(device, &(VkDescriptorSetAllocateInfo){
    .sType = VK_STRUCTURE_TYPE_DESCRIPTOR_SET_ALLOCATE_INFO,
    .descriptorPool = s->descriptor_pool,
    .descriptorSetCount = 1,
    .pSetLayouts = &s->set_layout,
  }, &s->descriptors));

  const VkPushConstantRange push = {VK_SHADER_STAGE_COMPUTE_BIT, 0, sizeof(struct color_push)};
  PREPARE(s->commands.CreatePipelineLayout(device, &(VkPipelineLayoutCreateInfo){
    .sType = VK_STRUCTURE_TYPE_PIPELINE_LAYOUT_CREATE_INFO,
    .setLayoutCount = 1,
    .pSetLayouts = &s->set_layout,
    .pushConstantRangeCount = 1,
    .pPushConstantRanges = &push,
  }, alloc, &s->layout));

  const int ten_bit = target->sw_format == AV_PIX_FMT_P010LE;
  VkShaderModule shader = VK_NULL_HANDLE;
  PREPARE(s->commands.CreateShaderModule(device, &(VkShaderModuleCreateInfo){
    .sType = VK_STRUCTURE_TYPE_SHADER_MODULE_CREATE_INFO,
    .codeSize = ten_bit ? sizeof(rgb_to_p010) : sizeof(rgb_to_nv12),
    .pCode = ten_bit ? rgb_to_p010 : rgb_to_nv12,
  }, alloc, &shader));
  VkResult result = s->commands.CreateComputePipelines(device, VK_NULL_HANDLE, 1, &(VkComputePipelineCreateInfo){
    .sType = VK_STRUCTURE_TYPE_COMPUTE_PIPELINE_CREATE_INFO,
    .stage = {
      .sType = VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO,
      .stage = VK_SHADER_STAGE_COMPUTE_BIT,
      .module = shader,
      .pName = "main",
    },
    .layout = s->layout,
  }, alloc, &s->pipeline);
  s->commands.DestroyShaderModule(device, shader, alloc);
#undef PREPARE
  return result == VK_SUCCESS ? 0 : AVERROR(ENOTSUP);
}

static int import_rgba(struct vibe_vulkan_dma *s, AVFrame *mapped, AVFrame *source,
                       enum AVPixelFormat format) {
  AVHWFramesContext *frames = s->input_frames ? (AVHWFramesContext *)s->input_frames->data : NULL;
  if (!frames || frames->width != source->width || frames->height != source->height ||
      frames->sw_format != format) {
    av_buffer_unref(&s->input_frames);
    AVBufferRef *reference = av_hwframe_ctx_alloc(s->device_ref);
    if (!reference) return AVERROR(ENOMEM);
    frames = (AVHWFramesContext *)reference->data;
    frames->format = AV_PIX_FMT_VULKAN;
    frames->sw_format = format;
    frames->width = source->width;
    frames->height = source->height;
    AVVulkanFramesContext *vk_frames = frames->hwctx;
    vk_frames->tiling = VK_IMAGE_TILING_OPTIMAL;
    vk_frames->usage = VK_IMAGE_USAGE_SAMPLED_BIT | VK_IMAGE_USAGE_TRANSFER_SRC_BIT;
    if (av_hwframe_ctx_init(reference) < 0) {
      av_buffer_unref(&reference);
      return AVERROR(ENOTSUP);
    }
    s->input_frames = reference;
  }
  mapped->format = AV_PIX_FMT_VULKAN;
  mapped->hw_frames_ctx = av_buffer_ref(s->input_frames);
  if (!mapped->hw_frames_ctx) return AVERROR(ENOMEM);
  int status = av_hwframe_map(mapped, source, AV_HWFRAME_MAP_READ | AV_HWFRAME_MAP_DIRECT);
  return status < 0 && status != AVERROR(ENOMEM) ? AVERROR(ENOTSUP) : status;
}

static VkResult image_view(struct vibe_vulkan_dma *s, VkImage image, VkFormat format,
                           VkImageAspectFlags aspect, VkImageUsageFlags usage, VkImageView *out) {
  const VkImageViewUsageCreateInfo plane_usage = {
    .sType = VK_STRUCTURE_TYPE_IMAGE_VIEW_USAGE_CREATE_INFO,
    .usage = usage,
  };
  return s->commands.CreateImageView(s->vk->act_dev, &(VkImageViewCreateInfo){
    .sType = VK_STRUCTURE_TYPE_IMAGE_VIEW_CREATE_INFO,
    .pNext = &plane_usage,
    .image = image,
    .viewType = VK_IMAGE_VIEW_TYPE_2D,
    .format = format,
    .subresourceRange = {aspect, 0, 1, 0, 1},
  }, s->vk->alloc, out);
}

static int configure_color(struct color_push *push, const AVCodecContext *codec, AVFrame *source,
                           int ten_bit) {
  if ((source->color_trc == AVCOL_TRC_SMPTE2084) !=
      (codec->color_trc == AVCOL_TRC_SMPTE2084))
    return AVERROR(ENOTSUP);

  switch (codec->colorspace) {
  case AVCOL_SPC_BT709: push->coefficients[0] = 0.2126f; push->coefficients[1] = 0.0722f; break;
  case AVCOL_SPC_BT470BG:
  case AVCOL_SPC_SMPTE170M: push->coefficients[0] = 0.299f; push->coefficients[1] = 0.114f; break;
  case AVCOL_SPC_BT2020_NCL: push->coefficients[0] = 0.2627f; push->coefficients[1] = 0.0593f; break;
  default: return AVERROR(ENOTSUP);
  }

  const int full = codec->color_range == AVCOL_RANGE_JPEG;
  const float scale = ten_bit ? 4.0f : 1.0f;
  const float max_code = ten_bit ? 1023.0f : 255.0f;
  push->luma_codes[0] = full ? max_code : 219.0f * scale;
  push->luma_codes[1] = full ? 0.0f : 16.0f * scale;
  push->chroma_codes[0] = full ? max_code : 224.0f * scale;
  push->chroma_codes[1] = 128.0f * scale;

  int width = codec->width, height = codec->height;
  int64_t horizontal = (int64_t)source->width * height;
  int64_t vertical = (int64_t)source->height * width;
  if (horizontal > vertical) height = (int)(vertical / source->width);
  if (horizontal < vertical) width = (int)(horizontal / source->height);
  if (width < 2 || height < 2) return AVERROR(ENOTSUP);
  width &= ~1;
  height &= ~1;
  push->region[0] = ((codec->width - width) / 2) & ~1;
  push->region[1] = ((codec->height - height) / 2) & ~1;
  push->region[2] = width;
  push->region[3] = height;
  return 0;
}

static VkResult queue_work(struct vibe_vulkan_dma *s, const VkSubmitInfo2 *commands) {
  if (s->internally_synchronized) return s->commands.QueueSubmit2(s->queue, 1, commands, s->fence);
#if FF_API_VULKAN_SYNC_QUEUES
#pragma GCC diagnostic push
#pragma GCC diagnostic ignored "-Wdeprecated-declarations"
  if (s->vk->lock_queue && s->vk->unlock_queue) {
    s->vk->lock_queue(s->device_ctx, s->family, 0);
    VkResult status = s->commands.QueueSubmit2(s->queue, 1, commands, s->fence);
    s->vk->unlock_queue(s->device_ctx, s->family, 0);
    return status;
  }
#pragma GCC diagnostic pop
#endif
  return VK_ERROR_FEATURE_NOT_PRESENT;
}

static int dispatch_rgb(struct vibe_vulkan_dma *s, const struct image_use *images, int count,
                        VkImageView const views[3], const struct color_push *push,
                        int width, int height) {
  VkDevice device = s->vk->act_dev;
  VkDescriptorImageInfo descriptors[] = {
    {s->sampler, views[0], VK_IMAGE_LAYOUT_GENERAL},
    {VK_NULL_HANDLE, views[1], VK_IMAGE_LAYOUT_GENERAL},
    {VK_NULL_HANDLE, views[2], VK_IMAGE_LAYOUT_GENERAL},
  };
  VkWriteDescriptorSet writes[3];
  for (int i = 0; i < 3; ++i)
    writes[i] = (VkWriteDescriptorSet){
      .sType = VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET,
      .dstSet = s->descriptors,
      .dstBinding = i,
      .descriptorCount = 1,
      .descriptorType = i == 0 ? VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER : VK_DESCRIPTOR_TYPE_STORAGE_IMAGE,
      .pImageInfo = &descriptors[i],
    };
  s->commands.UpdateDescriptorSets(device, 3, writes, 0, NULL);

  VkSemaphoreSubmitInfo waits[3], signals[3];
  VkImageMemoryBarrier2 barriers[3];
  for (int i = 0; i < count; ++i) {
    AVVkFrame *frame = images[i].frame;
    int index = images[i].index;
    if (frame->queue_family[index] != VK_QUEUE_FAMILY_IGNORED &&
        frame->queue_family[index] != s->family)
      return AVERROR(ENOTSUP);

    VkSemaphore semaphore = frame->sem[index];
    if (!semaphore || frame->sem_value[index] == UINT64_MAX) return AVERROR(ENOTSUP);
    for (int prior = 0; prior < i; ++prior)
      if (waits[prior].semaphore == semaphore) return AVERROR(ENOTSUP);

    waits[i] = (VkSemaphoreSubmitInfo){
      .sType = VK_STRUCTURE_TYPE_SEMAPHORE_SUBMIT_INFO,
      .semaphore = semaphore,
      .value = frame->sem_value[index],
      .stageMask = VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT,
    };
    signals[i] = waits[i];
    signals[i].value++;
    signals[i].stageMask = VK_PIPELINE_STAGE_2_ALL_COMMANDS_BIT;
    barriers[i] = (VkImageMemoryBarrier2){
      .sType = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER_2,
      .srcStageMask = VK_PIPELINE_STAGE_2_ALL_COMMANDS_BIT,
      .srcAccessMask = frame->access[index],
      .dstStageMask = VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT,
      .dstAccessMask = images[i].access,
      .oldLayout = frame->layout[index],
      .newLayout = VK_IMAGE_LAYOUT_GENERAL,
      .srcQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED,
      .dstQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED,
      .image = frame->img[index],
      .subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1},
    };
  }

  if (s->commands.ResetFences(device, 1, &s->fence) != VK_SUCCESS ||
      s->commands.ResetCommandBuffer(s->command, 0) != VK_SUCCESS ||
      s->commands.BeginCommandBuffer(s->command, &(VkCommandBufferBeginInfo){
        .sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO,
        .flags = VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT,
      }) != VK_SUCCESS)
    return AVERROR_EXTERNAL;

  s->commands.CmdPipelineBarrier2(s->command, &(VkDependencyInfo){
    .sType = VK_STRUCTURE_TYPE_DEPENDENCY_INFO,
    .imageMemoryBarrierCount = count,
    .pImageMemoryBarriers = barriers,
  });
  s->commands.CmdBindPipeline(s->command, VK_PIPELINE_BIND_POINT_COMPUTE, s->pipeline);
  s->commands.CmdBindDescriptorSets(s->command, VK_PIPELINE_BIND_POINT_COMPUTE, s->layout,
                          0, 1, &s->descriptors, 0, NULL);
  s->commands.CmdPushConstants(s->command, s->layout, VK_SHADER_STAGE_COMPUTE_BIT, 0, sizeof(*push), push);
  s->commands.CmdDispatch(s->command, (width + 15) / 16, (height + 15) / 16, 1);
  if (s->commands.EndCommandBuffer(s->command) != VK_SUCCESS) return AVERROR_EXTERNAL;
  const VkCommandBufferSubmitInfo command = {
    .sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_SUBMIT_INFO,
    .commandBuffer = s->command,
  };
  if (queue_work(s, &(VkSubmitInfo2){
      .sType = VK_STRUCTURE_TYPE_SUBMIT_INFO_2,
      .waitSemaphoreInfoCount = count,
      .pWaitSemaphoreInfos = waits,
      .commandBufferInfoCount = 1,
      .pCommandBufferInfos = &command,
      .signalSemaphoreInfoCount = count,
      .pSignalSemaphoreInfos = signals,
    }) != VK_SUCCESS)
    return AVERROR_EXTERNAL;
  for (int i = 0; i < count; ++i) {
    AVVkFrame *frame = images[i].frame;
    int index = images[i].index;
    frame->sem_value[index] = signals[i].value;
    frame->access[index] = images[i].access;
    frame->layout[index] = VK_IMAGE_LAYOUT_GENERAL;
  }
  return 0;
}

static int settle_read(struct vibe_vulkan_dma *s) {
  /* FFmpeg and the SDK own the actual images. No capture lease or image view
   * is released while the accepted compute operation may still read it.
   * The host supervises this worker and can retire it on its own deadline. */
  for (;;) {
    VkResult result = s->commands.WaitForFences(s->vk->act_dev, 1, &s->fence, VK_TRUE, UINT64_MAX);
    if (result == VK_SUCCESS) return 0;
    if (result == VK_ERROR_DEVICE_LOST) return AVERROR_EXTERNAL;
    usleep(1000);
  }
}

int vibe_vulkan_dma_convert(struct vibe_vulkan_dma *s, AVCodecContext *codec, AVFrame *output,
                            AVFrame *source, enum AVPixelFormat source_sw) {
  if (!s) return AVERROR(ENOMEM);
  if (!codec->hw_frames_ctx || codec->pix_fmt != AV_PIX_FMT_VULKAN ||
      source->format != AV_PIX_FMT_DRM_PRIME || !source->data[0] ||
      source->width <= 0 || source->height <= 0 ||
      (codec->width & 1) || (codec->height & 1))
    return AVERROR(ENOTSUP);

  const AVDRMFrameDescriptor *drm = (const AVDRMFrameDescriptor *)source->data[0];
  if (drm->nb_layers != 1 || drm->nb_objects != 1)
    return AVERROR(ENOTSUP);

  /* Check the actual descriptor, since av_hwframe_map uses the DRM layer
   * format to create the image independently of the frames context. */
  const uint32_t layout = drm->layers[0].format;
  VkFormat view_format;
  int swap_red_blue = 0;
  if ((layout == MKTAG('X','R','2','4') || layout == MKTAG('A','R','2','4')) &&
      (source_sw == AV_PIX_FMT_BGRA || source_sw == AV_PIX_FMT_BGR0))
    view_format = VK_FORMAT_B8G8R8A8_UNORM;
  else if ((layout == MKTAG('X','B','2','4') || layout == MKTAG('A','B','2','4')) &&
      (source_sw == AV_PIX_FMT_RGBA || source_sw == AV_PIX_FMT_RGB0))
    view_format = VK_FORMAT_R8G8B8A8_UNORM;
  /* FFmpeg's DRM importer swaps the packed 10-bit Vulkan formats. Keep
   * the image view compatible with that import and correct the channels
   * in the shader. RGB8888 follows the native format channel order. */
  else if ((layout == MKTAG('X','R','3','0') || layout == MKTAG('A','R','3','0')) &&
           source_sw == AV_PIX_FMT_X2RGB10LE) {
    view_format = VK_FORMAT_A2B10G10R10_UNORM_PACK32;
    source_sw = AV_PIX_FMT_X2BGR10LE;
    swap_red_blue = 1;
  } else if ((layout == MKTAG('X','B','3','0') || layout == MKTAG('A','B','3','0')) &&
             source_sw == AV_PIX_FMT_X2BGR10LE) {
    view_format = VK_FORMAT_A2R10G10B10_UNORM_PACK32;
    source_sw = AV_PIX_FMT_X2RGB10LE;
    swap_red_blue = 1;
  } else
    return AVERROR(ENOTSUP);

  AVHWFramesContext *target = (AVHWFramesContext *)codec->hw_frames_ctx->data;
  const int ten_bit = target->sw_format == AV_PIX_FMT_P010LE;
  if (!ten_bit && target->sw_format != AV_PIX_FMT_NV12) return AVERROR(ENOTSUP);
  struct color_push push;
  int status = configure_color(&push, codec, source, ten_bit);
  if (status < 0) return status;
  push.swap_red_blue = swap_red_blue;
  status = init_converter(s, target);
  if (status < 0) return status;

  AVFrame *mapped = av_frame_alloc();
  if (!mapped) return AVERROR(ENOMEM);
  VkImageView views[3] = {VK_NULL_HANDLE, VK_NULL_HANDLE, VK_NULL_HANDLE};
  status = import_rgba(s, mapped, source, source_sw);
  if (status < 0) goto done;
  status = av_hwframe_get_buffer(codec->hw_frames_ctx, output, 0);
  if (status < 0) goto done;

  AVVkFrame *input = (AVVkFrame *)mapped->data[0];
  AVVkFrame *encoded = (AVVkFrame *)output->data[0];
  AVHWFramesContext *input_context = (AVHWFramesContext *)mapped->hw_frames_ctx->data;
  const AVVulkanFramesContext *input_vk = input_context->hwctx;
  const AVVulkanFramesContext *output_vk = target->hwctx;
  status = AVERROR(ENOTSUP);
  if (!input || !encoded || !input->img[0] || input->img[1] ||
      !encoded->img[0] || encoded->img[2] ||
      !input_vk->lock_frame || !input_vk->unlock_frame ||
      !output_vk->lock_frame || !output_vk->unlock_frame)
    goto done;

  const int disjoint = encoded->img[1] != VK_NULL_HANDLE;
  const VkImageUsageFlags sampled = VK_IMAGE_USAGE_SAMPLED_BIT;
  const VkImageUsageFlags storage = VK_IMAGE_USAGE_STORAGE_BIT;
  if (image_view(s, input->img[0], view_format, VK_IMAGE_ASPECT_COLOR_BIT, sampled, &views[0]) != VK_SUCCESS ||
      image_view(s, encoded->img[0], ten_bit ? VK_FORMAT_R16_UNORM : VK_FORMAT_R8_UNORM,
                 disjoint ? VK_IMAGE_ASPECT_COLOR_BIT : VK_IMAGE_ASPECT_PLANE_0_BIT, storage, &views[1]) != VK_SUCCESS ||
      image_view(s, encoded->img[disjoint], ten_bit ? VK_FORMAT_R16G16_UNORM : VK_FORMAT_R8G8_UNORM,
                 disjoint ? VK_IMAGE_ASPECT_COLOR_BIT : VK_IMAGE_ASPECT_PLANE_1_BIT, storage, &views[2]) != VK_SUCCESS)
    goto done;

  const struct image_use images[] = {
    {input, 0, VK_ACCESS_SHADER_READ_BIT},
    {encoded, 0, VK_ACCESS_SHADER_WRITE_BIT},
    {encoded, 1, VK_ACCESS_SHADER_WRITE_BIT},
  };
  input_vk->lock_frame(input_context, input);
  output_vk->lock_frame(target, encoded);
  status = dispatch_rgb(s, images, disjoint ? 3 : 2, views, &push, codec->width, codec->height);
  output_vk->unlock_frame(target, encoded);
  input_vk->unlock_frame(input_context, input);
  if (status == 0) status = settle_read(s);
  if (status == 0) {
    output->width = codec->width;
    output->height = codec->height;
  }

done:
  for (int i = 0; i < 3; ++i)
    if (views[i]) s->commands.DestroyImageView(s->vk->act_dev, views[i], s->vk->alloc);
  av_frame_free(&mapped);
  if (status < 0) av_frame_unref(output);
  return status;
}
#else
struct vibe_vulkan_dma *vibe_vulkan_dma_create(void) { return NULL; }
void vibe_vulkan_dma_free(struct vibe_vulkan_dma *converter) { (void)converter; }
int vibe_vulkan_verify_render_node(const AVBufferRef *device, const AVBufferRef *render) {
  (void)device;
  (void)render;
  return AVERROR(ENOTSUP);
}
#ifdef __linux__
int vibe_vulkan_probe_render_node(const AVBufferRef *device, uint32_t *node_major,
                                  uint32_t *node_minor) {
  (void)device;
  (void)node_major;
  (void)node_minor;
  return AVERROR(ENOTSUP);
}
#endif
int vibe_vulkan_dma_convert(struct vibe_vulkan_dma *converter,
                            AVCodecContext *codec, AVFrame *output, AVFrame *source,
                            enum AVPixelFormat format) {
  (void)converter;
  (void)codec;
  (void)output;
  (void)source;
  (void)format;
  return AVERROR(ENOTSUP);
}
#endif
