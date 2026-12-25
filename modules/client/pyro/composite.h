#pragma once
#include "../draw_inputs.h"
#include "composite.frag.h"
#include <cmath>

namespace tsuki_vk {

// The video and composition passes all draw an oversized full-screen triangle
// into a dynamic rendering attachment. Only the overlay pass needs blending.
inline void graphicsPipeline(VkDevice device, VkPipeline &out, VkPipelineLayout layout,
                             VkFormat output, VkShaderModule vert, VkShaderModule frag,
                             const VkSpecializationInfo *filters, bool over) {
  VkPipelineShaderStageCreateInfo stages[] = {
      {VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO, nullptr, 0,
       VK_SHADER_STAGE_VERTEX_BIT, vert, "main", nullptr},
      {VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO, nullptr, 0,
       VK_SHADER_STAGE_FRAGMENT_BIT, frag, "main", filters}};
  VkPipelineRenderingCreateInfo rendering{
      VK_STRUCTURE_TYPE_PIPELINE_RENDERING_CREATE_INFO};
  rendering.colorAttachmentCount = 1;
  rendering.pColorAttachmentFormats = &output;
  VkPipelineVertexInputStateCreateInfo vertex{
      VK_STRUCTURE_TYPE_PIPELINE_VERTEX_INPUT_STATE_CREATE_INFO};
  VkPipelineInputAssemblyStateCreateInfo ia{
      VK_STRUCTURE_TYPE_PIPELINE_INPUT_ASSEMBLY_STATE_CREATE_INFO};
  ia.topology = VK_PRIMITIVE_TOPOLOGY_TRIANGLE_LIST;
  VkPipelineViewportStateCreateInfo vp{
      VK_STRUCTURE_TYPE_PIPELINE_VIEWPORT_STATE_CREATE_INFO};
  vp.viewportCount = vp.scissorCount = 1;
  VkPipelineRasterizationStateCreateInfo raster{
      VK_STRUCTURE_TYPE_PIPELINE_RASTERIZATION_STATE_CREATE_INFO};
  raster.lineWidth = 1.f;
  VkPipelineMultisampleStateCreateInfo ms{
      VK_STRUCTURE_TYPE_PIPELINE_MULTISAMPLE_STATE_CREATE_INFO};
  ms.rasterizationSamples = VK_SAMPLE_COUNT_1_BIT;
  VkPipelineColorBlendAttachmentState attachment{};
  attachment.colorWriteMask = 15;
  if (over) {
    attachment.blendEnable = VK_TRUE;
    attachment.srcColorBlendFactor = attachment.srcAlphaBlendFactor = VK_BLEND_FACTOR_ONE;
    attachment.dstColorBlendFactor = attachment.dstAlphaBlendFactor = VK_BLEND_FACTOR_ONE_MINUS_SRC_ALPHA;
  }
  VkPipelineColorBlendStateCreateInfo blend{
      VK_STRUCTURE_TYPE_PIPELINE_COLOR_BLEND_STATE_CREATE_INFO};
  blend.attachmentCount = 1;
  blend.pAttachments = &attachment;
  VkDynamicState dynamic[] = {VK_DYNAMIC_STATE_VIEWPORT,
                              VK_DYNAMIC_STATE_SCISSOR};
  VkPipelineDynamicStateCreateInfo dyn{
      VK_STRUCTURE_TYPE_PIPELINE_DYNAMIC_STATE_CREATE_INFO};
  dyn.dynamicStateCount = 2;
  dyn.pDynamicStates = dynamic;
  VkGraphicsPipelineCreateInfo ci{
      VK_STRUCTURE_TYPE_GRAPHICS_PIPELINE_CREATE_INFO};
  ci.pNext = &rendering;
  ci.stageCount = 2;
  ci.pStages = stages;
  ci.pVertexInputState = &vertex;
  ci.pInputAssemblyState = &ia;
  ci.pViewportState = &vp;
  ci.pRasterizationState = &raster;
  ci.pMultisampleState = &ms;
  ci.pColorBlendState = &blend;
  ci.pDynamicState = &dyn;
  ci.layout = layout;
  VK(vkCreateGraphicsPipelines(device, VK_NULL_HANDLE, 1, &ci, nullptr,
                               &out));
}

// Allocate only when a drawing plugin is active. Nothing is read back to the
// CPU. Placement, layers and the HUD share a single rendering instance.
struct Composite {
  struct Params {
    float source[4];
    int w, h, graph;
    float scale;
    int hdr, pass;
  };
  static_assert(sizeof(Params) == 40);

  // One group per retired command buffer (two real, one speculative).
  // A separate set of groups is reserved for the optional placed picture
  // exposed to plugins before their layers are applied.
  static constexpr unsigned groups = 6, perGroup = M7_MAX_DRAWS + 1;
  VkDevice device{};
  VkDescriptorPool pool{};
  VkDescriptorSetLayout bindings{};
  VkDescriptorSet sets[groups * perGroup]{};
  VkPipelineLayout layout{};
  VkPipeline pipeline{};
  VkShaderModule fragment{};

  void setup(VkDevice dev, VkFormat format, VkShaderModule vert, VkSampler sampler) {
    device = dev;
    const VkDescriptorSetLayoutBinding entries[] = {
        {0, VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER, 1, VK_SHADER_STAGE_FRAGMENT_BIT, &sampler},
        {1, VK_DESCRIPTOR_TYPE_STORAGE_BUFFER, 1, VK_SHADER_STAGE_FRAGMENT_BIT, nullptr}};
    VkDescriptorSetLayoutCreateInfo lc{VK_STRUCTURE_TYPE_DESCRIPTOR_SET_LAYOUT_CREATE_INFO};
    lc.bindingCount = 2;
    lc.pBindings = entries;
    VK(vkCreateDescriptorSetLayout(device, &lc, nullptr, &bindings));

    constexpr unsigned total = groups * perGroup;
    const VkDescriptorPoolSize sizes[] = {{entries[0].descriptorType, total},
                                          {entries[1].descriptorType, total}};
    VkDescriptorPoolCreateInfo dc{VK_STRUCTURE_TYPE_DESCRIPTOR_POOL_CREATE_INFO};
    dc.maxSets = total;
    dc.poolSizeCount = 2;
    dc.pPoolSizes = sizes;
    VK(vkCreateDescriptorPool(device, &dc, nullptr, &pool));
    VkDescriptorSetLayout layouts[total];
    std::fill_n(layouts, total, bindings);
    VkDescriptorSetAllocateInfo alloc{VK_STRUCTURE_TYPE_DESCRIPTOR_SET_ALLOCATE_INFO};
    alloc.descriptorPool = pool;
    alloc.descriptorSetCount = total;
    alloc.pSetLayouts = layouts;
    VK(vkAllocateDescriptorSets(device, &alloc, sets));

    VkPushConstantRange range{VK_SHADER_STAGE_FRAGMENT_BIT, 0, sizeof(Params)};
    VkPipelineLayoutCreateInfo pl{VK_STRUCTURE_TYPE_PIPELINE_LAYOUT_CREATE_INFO};
    pl.setLayoutCount = 1;
    pl.pSetLayouts = &bindings;
    pl.pushConstantRangeCount = 1;
    pl.pPushConstantRanges = &range;
    VK(vkCreatePipelineLayout(device, &pl, nullptr, &layout));
    VkShaderModuleCreateInfo shader{VK_STRUCTURE_TYPE_SHADER_MODULE_CREATE_INFO};
    shader.pCode = composite_frag;
    shader.codeSize = sizeof composite_frag;
    VK(vkCreateShaderModule(device, &shader, nullptr, &fragment));
    graphicsPipeline(device, pipeline, layout, format, vert, fragment, nullptr, true);
    vkDestroyShaderModule(device, fragment, nullptr);
    fragment = {};
  }

  void destroy() {
    if (!device) return;
    vkDestroyShaderModule(device, fragment, nullptr);
    vkDestroyPipeline(device, pipeline, nullptr);
    vkDestroyPipelineLayout(device, layout, nullptr);
    vkDestroyDescriptorPool(device, pool, nullptr);
    vkDestroyDescriptorSetLayout(device, bindings, nullptr);
    *this = {};
  }

  void render(VkCommandBuffer cmd, VkImageView dst, const Settings &settings,
              const Slot &slot, unsigned slotIndex, VkImageView picture,
              const float *source, const float *destination,
              const VkImageView *layers, unsigned count, const float *areas) {
    require(slotIndex < groups && count <= M7_MAX_DRAWS, "invalid Vulkan composite inputs");
    auto *group = sets + slotIndex * perGroup;
    VkDescriptorBufferInfo buffer{slot.hud, 0, VK_WHOLE_SIZE};
    for (unsigned i = 0; i <= count; ++i) {
      VkDescriptorImageInfo image{nullptr, i ? layers[i - 1] : picture,
                                  VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL};
      VkWriteDescriptorSet writes[] = {
          {VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET, nullptr, group[i], 0, 0, 1,
           VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER, &image, nullptr, nullptr},
          {VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET, nullptr, group[i], 1, 0, 1,
           VK_DESCRIPTOR_TYPE_STORAGE_BUFFER, nullptr, &buffer, nullptr}};
      vkUpdateDescriptorSets(device, 2, writes, 0, nullptr);
    }

    VkRenderingAttachmentInfo attachment{VK_STRUCTURE_TYPE_RENDERING_ATTACHMENT_INFO};
    attachment.imageView = dst;
    attachment.imageLayout = VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL;
    attachment.loadOp = VK_ATTACHMENT_LOAD_OP_CLEAR;
    attachment.clearValue.color.float32[3] = 1;
    attachment.storeOp = VK_ATTACHMENT_STORE_OP_STORE;
    VkRenderingInfo ri{VK_STRUCTURE_TYPE_RENDERING_INFO};
    ri.renderArea.extent = settings.output;
    ri.layerCount = 1;
    ri.colorAttachmentCount = 1;
    ri.pColorAttachments = &attachment;
    vkCmdBeginRendering(cmd, &ri);
    vkCmdBindPipeline(cmd, VK_PIPELINE_BIND_POINT_GRAPHICS, pipeline);

    Params params{{}, settings.w, settings.h, settings.graph, settings.scale, settings.hdr, 0};
    std::copy_n(source, 4, params.source);
    auto draw = [&](int pass, unsigned i, const VkRect2D &scissor) {
      params.pass = pass;
      vkCmdPushConstants(cmd, layout, VK_SHADER_STAGE_FRAGMENT_BIT, 0, sizeof params, &params);
      vkCmdSetScissor(cmd, 0, 1, &scissor);
      vkCmdBindDescriptorSets(cmd, VK_PIPELINE_BIND_POINT_GRAPHICS, layout, 0, 1,
                              &group[i], 0, nullptr);
      vkCmdDraw(cmd, 3, 1, 0, 0);
    };
    const float w = settings.output.width, h = settings.output.height;
    VkViewport placed{w * destination[0], h * destination[1],
                      w * destination[2], h * destination[3], 0, 1};
    vkCmdSetViewport(cmd, 0, 1, &placed);
    draw(0, 0, ri.renderArea);

    // A layer is a full-size surface. Clip its visible area to whole pixels,
    // without rescaling text or changing the reported input coordinates.
    VkViewport full{0, 0, w, h, 0, 1};
    vkCmdSetViewport(cmd, 0, 1, &full);
    for (unsigned i = 0; i < count; ++i) {
      const float *a = areas + 4 * i;
      int x = int(std::floor(w * a[0])), y = int(std::floor(h * a[1]));
      int right = int(std::ceil(w * (a[0] + a[2])));
      int bottom = int(std::ceil(h * (a[1] + a[3])));
      draw(1, i + 1, {{x, y}, {uint32_t(right - x), uint32_t(bottom - y)}});
    }
    if ((settings.w && settings.h) || settings.graph >= 0)
      draw(2, 0, ri.renderArea);
    vkCmdEndRendering(cmd);
  }
};

} // namespace tsuki_vk
