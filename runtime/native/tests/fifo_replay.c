// Single-viewer clock for scripts/replay-stalls.rs. Keep the rounding carry,
// adaptive reserve and hold limits in the production scheduler.
#include "../fifo_trials.h"
#include "../wayland_cadence.h"
#include "../pacing_provider.h"
#include <dlfcn.h>

static M7FifoClock fifo;
static M7FifoBuffer buffer;

static M7AdaptiveFifo adaptive;
static M7FifoControl control;
static uint64_t limit, base_limit;
static M7ProjectionSlot projection;
static M7ReadyHistory ready;
static unsigned goal, tolerance;
static M7FifoTrials *trials;
static M7PlayoutV6 trial_advance = m7_predictive_at_age;
static M7PlayoutV6 trial_smooth = m7_predictive_smooth;
static M7WholeTiming source;
static uint64_t source_header;
static M7PlayoutV5 advance = m7_predictive_advance;
static M7PlayoutV4 legacy;
static const M7PacingV1 *api;
static Policy *policy;
static int latch, repair, no_hold;
static M7PacingScore score;
static uint64_t exact;
static M7WholeCadence displayed;
static int retimed;
static uint64_t projection_period;
static uint32_t projection_sequence;

// Optionally run the actual provider and its original-only pacing metric.
// Use the host code from this checkout for retirement, previews and repair.
int replay_provider(const char *path)
{
    void *module = dlopen(path, RTLD_NOW | RTLD_LOCAL);
    if (!module) return 0;
    M7GetPacingV1 query = (M7GetPacingV1)dlsym(module, "m7_get_pacing_v1");
    trial_advance = (M7PlayoutV6)dlsym(module, "m7_vrr_playout_v6");
    trial_smooth = (M7PlayoutV6)dlsym(module, "m7_vrr_playout_v6_smooth");
    advance = (M7PlayoutV5)dlsym(module, "m7_vrr_playout_v5");
    legacy = (M7PlayoutV4)dlsym(module, "m7_vrr_playout_v4");
    api = query ? query() : NULL;
    return (advance || legacy) && m7_pacing_compatible(api) &&
           m7_pacing_has_timed_ready(api) && api->score;
}

int replay_reset(unsigned goal_bp, int use_repair, int allowance, unsigned history, unsigned band, int smooth, int immediate, int pending)
{
    no_hold = immediate;
    limit = m7_fifo_limit(116, 120, allowance);
    // Three-pending simulations exercise the legacy provider clock.
    const int slots = pending == 1 && m7_pacing_has_timed_slot(api);
    if (!limit && slots) limit = M7_REPAIR_AGE_US;
    base_limit = M7_REPAIR_AGE_US+m7_fifo_extra(116, 120, allowance > 4000 ? 4000 : allowance);
    if (goal_bp && (!limit || (!advance && allowance > 4000))) return 0;
    goal = goal_bp;
    tolerance = band;
    if (goal && advance && trial_advance) {
        limit = m7_fifo_capacity(8333);
        trials = m7_trials_open(smooth && trial_smooth ? trial_smooth : trial_advance, limit, 8333, tolerance, goal, history);
        if (!trials) return 0;
        if (slots) m7_trials_use_slots(trials,1000ULL*allowance/116);
        else trials->allowance = 1000ULL*allowance/116;
    }
    displayed = (M7WholeCadence){0};
    retimed = 0;
    repair = use_repair;
    latch = exact = 0;
    score = (M7PacingScore){0};
    if (api) {
        const int32_t settings[] = {1,allowance,(int32_t)goal,(int32_t)history,(int32_t)tolerance,smooth};
        policy = api->open(116,120,1,1,1,M7_FIXED_ONE_PENDING,settings);
        if (!policy) {
            free(trials);
            trials = NULL;
            return 0;
        }
    }
    adaptive = (M7AdaptiveFifo){0};
    control = (M7FifoControl){0};
    projection = (M7ProjectionSlot){0};
    ready = (M7ReadyHistory){0};
    fifo = (M7FifoClock){0};
    buffer = (M7FifoBuffer){0};
    return 1;
}

int replay_finish(uint64_t now, uint64_t out[10])
{
    const int measured_path = trials != NULL;
    M7PacingScore measured = {0};
    if (trials) {
        M7Severity severity = {0};
        M7PolicyStats stats = {.goal_ppm=100ULL*goal};
        m7_trials_window(trials,trials->run.flip,trials->duration,&measured,&severity);
        m7_publish_score(&stats,&measured,severity);
        out[9] = stats.quality_ppm;
    }
    out[5] = measured.failed;
    out[6] = measured.eligible;
    M7PolicyStats hud = {0};
    if (policy) api->snapshot(policy,now,&hud,NULL,0);
    out[7] = hud.quality_ppm;
    out[8] = hud.evaluated_us;
    free(trials);
    trials = NULL;
    if (policy) api->close(policy);
    policy = NULL;
    out[0] = score.failed;
    out[1] = score.eligible;
    out[2] = score.unavoidable;
    out[3] = score.display;
    out[4] = exact;
    return measured_path;
}

void replay_plan(uint32_t seq, uint32_t rtp, uint64_t first, uint64_t assembled,
                 uint64_t start, uint64_t decoded, uint64_t prepared)
{
    if (!policy) return;
    M7FrameMeta meta = {.tags={seq,rtp,1,0}, .receive_us=first, .reassembled_us=assembled,
                        .decode_submit_us=start};
    uint64_t target = api->plan(policy, &meta, decoded, prepared, &latch);
    api->prepared(policy, decoded, prepared);
    if (trials && trials->slots) {
        if (target > prepared+M7_VRR_QUEUE_HORIZON_US) target = 0;
        if (target > first+M7_REPAIR_AGE_US) target = first+M7_REPAIR_AGE_US;
        m7_trials_slot(trials,seq,api->timed_slot(policy),target);
    }
}

void replay_projection(uint64_t deadline, uint64_t motion, uint64_t shift, uint32_t sequence)
{
    projection_period = motion + shift;
    projection_sequence = sequence;
    projection = advance ?
        m7_fifo_projection(&control, projection, adaptive.deadline, deadline, motion, shift) :
        (M7ProjectionSlot){deadline, motion+shift};
}

uint64_t replay_interval(void) { return advance ? adaptive.interval : 0; }
uint64_t replay_age(void) { return adaptive.age; }
unsigned replay_pressure(void) { return advance ? control.pressure : 0; }
uint64_t replay_lookahead(uint64_t first, uint64_t due, uint64_t now)
{
    if (no_hold || (trials && trials->slots)) return 0;
    return advance ? m7_fifo_lookahead(first, due, now, 8333) : 0;
}

uint64_t replay_frame(uint32_t seq, uint32_t rtp, uint64_t first, uint64_t assembled,
                      uint64_t now, int commit, uint64_t header)
{
    M7WholeTiming s = {.next = {seq, rtp, 0, 1}, .receive = first, .assembled = assembled};
    if (goal) {
        M7AdaptiveFifo clock = adaptive;
        M7FifoControl preview = control;
        if (!commit && projection.deadline) return 0;
        const M7FifoWindow w = {projection, limit, header, 8333, tolerance, goal, base_limit};
        uint64_t due = trials ? m7_trials_plan(trials, &clock, &preview, &s, &w, now) : advance ? advance(&clock, &preview, &s, &w, now) :
            m7_adaptive_schedule(legacy, &clock, projection, &s, now, limit, 8333, tolerance);
        if (no_hold) clock.deadline = due = now;
        if (commit) {
            source = s;
            source_header = header;
            adaptive = clock;
            control = preview;
            projection = (M7ProjectionSlot){0};
        }
        return due;
    }
    M7FifoClock clock = fifo;
    M7FifoBuffer b = buffer;
    uint64_t due = m7_buffered_advance(&clock, &b, &s, now, m7_fifo_hold(116, 120, 4000),
                                        m7_fifo_extra(116, 120, 4000), 8333, 500);
    if (commit) {
        fifo = clock;
        buffer = b;
    }
    return due;
}

uint64_t replay_base(int delayed)
{
    if (goal) return adaptive.deadline;
    return fifo.cursor.deadline + (delayed ? buffer.offset : 0);
}

uint64_t replay_lead(void)
{
    if (goal) {
        const uint64_t lead = ready.calibrated;
        const uint64_t cap = m7_fifo_lead_cap(8333);
        return advance && lead > cap ? cap : lead;
    }
    return 8333;
}

void replay_commit(uint64_t id, uint64_t receive, uint64_t target, uint64_t submit, uint64_t start)
{
    if (policy) api->commit(policy, id, submit, 1, latch, target > submit ? target : submit);
    m7_trials_submit(trials, id, &source, source_header, adaptive.deadline, start, submit, adaptive.age);
    ready.pending[id % M7_READY_PENDING] = (M7ReadySample){
        .id=id, .target=target, .base=replay_base(0), .receive=receive, .age=adaptive.age,
        .decode_start=start};
}

// Match the live motion clock for an inserted picture and its return.
// Resolve while the original commit is current, before queuing feedback.
uint32_t replay_intended(uint32_t seq, uint32_t rtp, int projection_step, int shifted,
                         uint64_t flip)
{
    if (displayed.flip && flip-displayed.flip >= M7_VRR_FEEDBACK_STALE_US) displayed.flip = 0;
    if (projection_step) {
        // The Wayland callback adds the requested motion period to the
        // preceding confirmed flip, independent of the submission deadline.
        const uint64_t due = displayed.flip + projection_period;
        const uint32_t sequence = projection_sequence;
        const unsigned intended = m7_whole_projection_interval(&displayed,due,flip,sequence);
        m7_whole_projection(&displayed,due,flip,tolerance,sequence);
        return intended;
    }
    const M7Motion motion = {seq,rtp,0,1};
    unsigned intended = m7_whole_original_interval(&displayed,motion,flip);
    if (!displayed.projected && !retimed && !shifted && displayed.flip &&
        seq == displayed.last.seq+1 && policy && m7_pacing_has_intended_interval(api))
        intended = api->intended_interval(policy);
    m7_whole_original(&displayed,motion,flip,tolerance);
    retimed = shifted;
    return intended;
}

void replay_flip(uint64_t id, uint64_t flip, uint64_t now, unsigned intended)
{
    if (!goal) return;
    m7_fifo_displayed(&control, flip, intended, tolerance, goal);
    m7_trials_display(trials, id, flip, intended, &control, ready.min_phase);
    if (!id) return;
    m7_ready_observe(&ready, id, 0, flip, 8333);
    if (policy) {
        api->displayed(policy, id, flip, now);
        if (m7_pacing_score(api, policy, now, &score) && score.display && score.eligible) {
            const uint64_t passes = score.eligible-score.failed;
            exact += (10000*passes+score.eligible/2)/score.eligible == goal;
        }
    }
}

void replay_retire(uint64_t id, uint64_t gpu, uint64_t now)
{
    M7ReadySample *p = &ready.pending[id % M7_READY_PENDING];
    if (p->id != id || !p->base) return;
    if (goal) {
        if (advance) m7_fifo_service(&control, p->decode_start, gpu, ready.calibrated);
        m7_trials_gpu(trials, id, gpu, &control, ready.min_phase);
        m7_adaptive_observe(&adaptive, p->receive, gpu, p->base, p->age,
                            ready.calibrated ? ready.calibrated : 8333, goal);
        m7_ready_observe(&ready, id, gpu, 0, 8333);
        if (policy && !repair)
            api->timed_ready(policy, id, gpu-1000, gpu, ready.calibrated, now);
    } else {
        m7_fifo_observe(&buffer, p->base, gpu, 8333);
    }
}

void replay_receipt(uint32_t seq, uint32_t rtp, uint64_t receive, uint64_t assembled, uint64_t service)
{
    if (goal)
        m7_adaptive_receipt(&adaptive, seq, rtp, receive, assembled, service,
                            ready.calibrated ? ready.calibrated : 8333, goal);
    else
        m7_fifo_receipt(&fifo, &buffer, seq, rtp, assembled, service, 8333);
}
