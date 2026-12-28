/* Independently compiled against the public header, including all Linux tails. */
#include "repair_provider.h"
#include <math.h>
#include <stdlib.h>

typedef struct {
    uint32_t vulkan;
    uint32_t count;
} State;

static void *start(const M7OpenV1 *info) {
    const M7RepairOpenV1 *args = (const M7RepairOpenV1 *)info;
    if (info->size < sizeof(*args) || args->interval_tolerance_us != 500) return NULL;
    int vulkan = (info->flags & M7_REPAIR_VULKAN_FSR) != 0;
    if (vulkan != !args->device) return NULL;
    State *s = calloc(1, sizeof(*s));
    if (s) s->vulkan = vulkan;
    return s;
}

static void reset(void *ctx) {
    ((State *)ctx)->count = 0;
}

static int32_t repair(void *ctx, const M7RepairFrameV1 *f, uint32_t *rtp) {
    State *s = ctx;
    if (f->size != sizeof(M7AdaptiveRepairFrameV1) || !f->frame || !f->schedule ||
        f->next || f->yuv || f->next_yuv || f->context || f->back || f->target ||
        f->user || f->draw_next || f->epoch != 42 || f->id != UINT64_C(9007199254740993) ||
        f->now_us != 4000 || f->previous_target_us != 2000 || f->frame->tags[0] != 17 ||
        f->frame->reassembled_us != 100 || f->schedule->decoded_us != 3800 ||
        f->schedule->refresh_us != 8333 || f->schedule->source_period_us ||
        f->schedule->target_us || *rtp) return -1;
    const M7AdaptiveRepairFrameV1 *a = (const M7AdaptiveRepairFrameV1 *)f;
    const M7GpuRepairFrameV1 *gpu = &a->base;
    M7StallPlanV1 *stall = gpu->base.stall;
    if (gpu->base.wayland.adaptive != s->vulkan || !!stall != s->vulkan ||
        gpu->overlap_us != 301 || gpu->gpu_decode_us != 450 ||
        gpu->gpu_draw_us != 870 || gpu->handoff_us != 2900 ||
        !gpu->earliest_us || *gpu->earliest_us) return -1;
    ++s->count;
    if (stall) {
        if (stall->wait_us || stall->fraction) return -1;
        stall->wait_us = 10000;
        stall->fraction = 1.625f;
    }
    if (a->observe_only) return 0;
    *gpu->earliest_us = 4800;
    f->schedule->source_period_us = 16667;
    f->schedule->target_us = 10000 + s->count;
    if (f->frame->tags[1] == 0) return 0;
    if (f->frame->tags[1] == 1) return -1;
    if (f->frame->tags[1] == 2) return 2;
    if (s->vulkan) {
        M7VulkanRepairScheduleV1 *v = (M7VulkanRepairScheduleV1 *)f->schedule;
        if (v->fraction) return -1;
        v->fraction = f->frame->tags[1] == 3 ? NAN : 1.125f;
        if (f->frame->tags[1] == 4) stall->fraction = 1.875f;
    }
    *rtp = f->frame->tags[1] + 1;
    return 1;
}

M7_MEDIA_EXPORT const M7MediaV1 *m7_get_media_v1(void) {
    static const M7RepairMediaV1 api = {
        .base = {
            .version = M7_MEDIA_ABI, .size = sizeof(M7RepairMediaV1),
            .id = "core.video-repair.test", .contract = "video-repair/2",
            .capabilities = M7_REPAIR_VULKAN_FSR | M7_REPAIR_DEADLINE_SWAP,
            .open = start, .close = free, .reset = reset
        },
        .repair = repair
    };
    return &api.base;
}
