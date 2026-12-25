// X11 SDL and Vulkan share a submit-side planner. There is no matched
// presentation event here: never signal displayed/feedback or request
// one-pending mode from a plugin. The window system still owns V-Sync.
#pragma once
#include <stdlib.h>
#include "repair_planning.h"

struct x11_pacing {
    const M7PacingV1 *api;
    Policy *policy;
    uint64_t refresh_us, target;
    int latch, adaptive;
};

static void x11_reset(struct x11_pacing *x)
{
    x->api->reset(x->policy);
    x->target = 0;
    x->latch = 0;
#ifdef M7_SESSION_HOOKS
    extern void m7_presentation(uint64_t, uint64_t, uint64_t, unsigned, unsigned, unsigned);
    m7_presentation(0, 0, 0, 4, 0, 0);
#endif
}

static uint64_t x11_plan(struct x11_pacing *x, const M7FrameMeta *meta, uint64_t decoded,
                         uint64_t start, uint64_t target, uint32_t period, uint32_t phase, int repaired)
{
    uint64_t now = ml_frame_clock();
    M7RepairScheduleV1 proposal = {decoded, (uint32_t)x->refresh_us, period, target};
    x->latch = 0;
    x->target = m7_plan_repair(x->api, x->policy, meta, decoded, now, &x->latch,
                               repaired, phase, x->refresh_us, &proposal);
    x->api->prepared(x->policy, start, now);
    if (x->target > now && x->target - now > M7_VRR_QUEUE_HORIZON_US) x->target = 0;
    return x->target;
}

static void x11_commit(struct x11_pacing *x, uint64_t id, uint64_t submit)
{
#ifdef M7_SESSION_HOOKS
    extern void m7_presentation(uint64_t, uint64_t, uint64_t, unsigned, unsigned, unsigned);
    m7_presentation(id, submit, 0, 3, 0, 0);
#endif
    x->api->commit(x->policy, id, submit, 1, x->latch, x->target > submit ? x->target : submit);
}

static void x11_snapshot(struct x11_pacing *x, uint64_t now, M7PolicyStats *stats,
                         M7RepaintStats *repaint, M7PacingScore *score)
{
    x->api->snapshot(x->policy, now, stats, NULL, 0);
    if (x->adaptive) {
        m7_pacing_effective_plan(x->api, x->policy, stats);
        if (score) m7_pacing_score(x->api, x->policy, now, score);
    }
    if (repaint && repaint->submitted && m7_pacing_has_repaint_stats(x->api))
        x->api->repaint_stats(x->policy, repaint);
}
