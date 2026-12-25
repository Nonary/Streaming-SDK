// Use the Wayland planner, age limit, recovery and handoff code with a
// replay clock. No SDL window, compositor, network or GPU is required.
#define MOONLIGHT_WAYLAND_FEEDBACK
#include "../wayland_feedback.c"

static uint64_t clock_us;
uint64_t ml_frame_clock(void) { return clock_us; }
void ml_stats_read(uint64_t now, M7StreamStats *out) { (void)now; *out = (M7StreamStats){0}; }
M7RepaintStats ml_stats_repaint(void) { return (M7RepaintStats){0}; }
void ml_timing_reset(SdlTiming *t) { (void)t; }
void ml_timing_display(SdlTiming *t, uint64_t id, uint64_t time, uint64_t error, int hw) {
    (void)t; (void)id; (void)time; (void)error; (void)hw;
}

struct tracker *replay_open(const int32_t config[9], int simulate, int baseline)
{
    const char *path = getenv("SOOKI_REPLAY_PLUGIN");
    if (!path || *path != '/') return NULL;
    struct tracker *t = calloc(1, sizeof(*t));
    if (!t) return NULL;
    t->module = dlopen(path, RTLD_NOW | RTLD_LOCAL);
    if (!t->module) {
        fprintf(stderr, "%s\n", dlerror());
        free(t);
        return NULL;
    }
    M7GetPacingV1 query = (M7GetPacingV1)dlsym(t->module, "m7_get_pacing_v1");
    t->api = query ? query() : NULL;
    const int fps = config[0], hz = config[1], pacing = config[2];
    const int32_t *vrr = config + 3;
    if (fps > 0 && fps < hz && hz <= 1000 && vrr[0] &&
        m7_pacing_compatible(t->api) && m7_pacing_has_recovery(t->api))
        t->policy = t->api->open(fps, hz, 1, 1, 1,
                M7_FIXED_ONE_PENDING | (pacing ? M7_FIXED_PACING : 0), vrr);
    if (!t->policy) {
        dlclose(t->module);
        free(t);
        return NULL;
    }
    t->scheduled = t->adaptive = 1;
    t->refresh_us = 1000000 / hz;
    t->flip_tolerance = vrr[4];
    if (!baseline) t->schedule.reserve = m7_whole_reserve(fps, hz, vrr[1]);
    if (simulate) trace_config(t, "model", fps, hz, pacing, vrr);
    const char *mode = simulate ? getenv("SOOKI_REPLAY_BASELINE") : NULL;
    if (!mode || strcmp(mode, "ordinary")) ml_feedback_enable_swaps(t);
    if (simulate && getenv("SOOKI_CORE_SLOTS") && !strcmp(getenv("SOOKI_CORE_SLOTS"), "1")
        && !ml_feedback_core_slots(t)) {
        fprintf(stderr, "Core VRR deadline API unavailable\n");
        t->api->close(t->policy);
        dlclose(t->module);
        free(t);
        return NULL;
    }
    return t;
}

void replay_close(struct tracker *t)
{
    t->api->close(t->policy);
    dlclose(t->module);
    free(t);
}

void replay_reset(struct tracker *t) { reset_policy(t); }

uint64_t replay_horizon(struct tracker *t, uint64_t now)
{
    clock_us = now;
    return ml_feedback_queue_horizon(t);
}

void replay_display(struct tracker *t, uint64_t id, uint64_t flip, uint64_t observed)
{
    policy_displayed(t, id, flip, observed);
}

void replay_feedback(struct tracker *t, uint64_t flip, uint64_t target, uint32_t refresh)
{
    t->refresh_us = refresh;
    whole_feedback(t, flip, target);
}

void replay_motion(struct tracker *t, uint64_t flip, uint64_t swap_target, uint64_t out[6])
{
    whole_feedback(t, flip, swap_target);
    M7WholeCadence *s = &t->whole;
    if (swap_target)
        m7_whole_swap(s, swap_target, flip, t->flip_tolerance);
    else
        m7_whole_original(s, t->schedule.sent, flip, t->flip_tolerance);
    out[0] = s->ordinary;
    out[1] = s->ordinary_misses;
    out[2] = s->to_swap;
    out[3] = s->swap_misses;
    out[4] = s->recovery;
    out[5] = s->recovery_misses;
}

uint64_t replay_plan(struct tracker *t, const uint64_t v[11])
{
    M7FrameMeta meta = {.tags = {v[0],v[1],v[2],v[3]}, .receive_us=v[4],
        .reassembled_us=v[5], .decode_submit_us=v[6], .lost_packets=v[7]};
    // With swaps disabled the production scheduler does not track motion.
    // Save the original only for the independent flip comparison below.
    if (!t->swap_mode) t->schedule.sent = (M7Motion){v[0],v[1],v[3],1};
    clock_us = v[10];
    return ml_feedback_plan(t, &meta, v[8], v[9], 0, 0, 0, 0, 0);
}

void replay_commit(struct tracker *t, uint64_t id, uint64_t submit, uint64_t target, uint64_t ready)
{
    // In verification mode replay the actual post-gate target, including
    // recovery after a replacement. No synthetic frame enters this stream.
    t->target = target;
    if (!t->trace_slots) t->report_at = submit;
    ml_feedback_commit(t, id, submit, ready);
}

uint64_t replay_motion_misses(struct tracker *t, uint64_t *duration)
{
    *duration = t->whole.evaluated_us;
    return m7_whole_misses(&t->whole);
}

void replay_score(struct tracker *t, uint64_t now, uint64_t out[3])
{
    M7PolicyStats hud;
    t->api->snapshot(t->policy, now, &hud, NULL, 0);
    out[0] = hud.quality_ppm;
    out[1] = hud.evaluated_us;
    out[2] = hud.tolerance_us;
}
