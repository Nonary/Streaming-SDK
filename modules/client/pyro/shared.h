#pragma once
#include "renderer.h"
#include <pyrowave.h>
Provider *m7_shared_open(const pyrowave_device_create_info &, int width,
                         int height, bool full, bool ten, bool asyncDecode);
int m7_shared_decode(Provider *, const uint8_t *, size_t, const M7PyroPacket *,
                     size_t, uint32_t, VkCommandBuffer,
                     const pyrowave_gpu_buffers &);
