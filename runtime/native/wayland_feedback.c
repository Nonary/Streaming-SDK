// This adapter borrows SDL's surface and connection. Only libwayland reads
// the shared socket. We dispatch our private queue and never commit the surface.
#include <inttypes.h>
#include <time.h>
#include "sdl_timing.h"
#include <stdint.h>
#include <stdio.h>
#include "fsr_trace.h"
#include "x11_pacing.h"

typedef uint64_t (*M7ReadHeader)(uint32_t sequence, uint32_t rtp, uint64_t deadline);

#ifdef MOONLIGHT_WAYLAND_FEEDBACK
#include <errno.h>
#include <poll.h>
#include <SDL3/SDL.h>
#include <stdlib.h>
#include <string.h>
#include <wayland-client.h>
#include "presentation-time-client.h"
#include "commit-timing-client.h"
#include "repair_planning.h"
#include "wayland_cadence.h"
#include "fifo_trials.h"
#include "presentation_timing.h"
#include "stream_stats.h"
// The owning Request keeps this pacing stack alive through the last callback.
// The loader resolves either SDK worker proxies or the chosen native module.
void *ml_pacing_lookup(void *stack, const char *name);

#define MAX_PENDING 8
#define SETTLING_PRESENTS 2

struct feedback {
    struct tracker *owner;
    struct wp_presentation_feedback *proxy;
    uint64_t frame, trace_id, generation;
    int retired;
    uint32_t output;
    // FIFO feedback is asynchronous. These belong to this wl_surface commit,
    // even if a second original or another identical swap ID is now queued.
    uint64_t order, requested_at, period, release;
    M7FlipSlot sent;
    M7Motion motion;
    int retimed;
};

// Display-only history. A GPU query can retire before or after its flip.
enum { HUD_RECENT = 5*1000+32 };
struct hud_flip {
    uint64_t at, target, gpu;
    unsigned packet, submit, intended, interval;
};
struct hud_packet {
    uint64_t id, receive, target, gpu;
    struct hud_flip *displayed;
    M7Motion motion;
    uint64_t previous, intended;
};
struct tracker {
    // A non-null x11.policy selects the independent submit-only backend.
    struct x11_pacing x11;
    SDL_Window *window;
    struct wl_display *display;
    struct wl_surface *surface;
    struct wl_event_queue *queue;
    struct wl_registry *registry;
    struct wp_presentation *presentation;
    struct feedback pending[MAX_PENDING];
    uint32_t global;
    uint32_t clock;
    int clock_known;
    // Diagnostics can share a pacing or timing tracker without changing
    // whether surface transitions reset or permanently stop correlation.
    int reset_on_suspend, log_frames;
    int scheduled, adaptive, latch;
    M7FixedHistory flips;
    uint64_t hud_receive, hud_last, hud_last_id, hud_committed;
    M7Motion hud_motion, hud_previous;
    int hud_retimed;
    struct hud_packet hud_packets[HUD_N];
    unsigned hud_next, hud_count, hud_tolerance;
    struct hud_flip hud_flips[HUD_RECENT];
    const M7PacingV1 *api;
    Policy *policy;
    uint64_t (*last_interval)(Policy *);
    void *pacing_stack;
    uint64_t target, timed, report_at, report_frames;
    unsigned flip_tolerance;
    int trace_slots;
    uint64_t trace_serial, trace_next, trace_callback;
    uint64_t trace_plan, trace_prepared, trace_gate, trace_commit;
    M7WholeTiming schedule;
    M7WholeCadence whole;
    uint64_t retimed;
    uint64_t last_handoff, handoff_pairs, handoff_misses, flip_only_misses;
    // Hardware vblank completion can precede first-pixel scanout on VRR.
    // Keep the original timestamp and motion until our clock reaches it.
    struct {
        uint64_t flip, id, target, handoff, trace_id, clock_error;
        M7Motion motion;
        int retimed;
    } deferred;
    M7FlipSlot next, sent;
    M7FlipSync sync;
    M7FlipStats stats;
    struct wp_commit_timing_manager_v1 *manager;
    struct wp_commit_timer_v1 *timer;
    uint64_t visible_id, visible_us, predictions;
    uint64_t swap_target, swaps;
    uint64_t swap_matched, swap_early, swap_late, swap_error_us;
    uint64_t swap_delay_us, swap_gpu_us, swap_gpu_samples, swap_submit_lead_us;
    uint64_t delay_accepted, delay_rejected, before_submit, after_callback;
    int worker, swap_mode;
    M7DeadlineV1 deadline;
    M7PlayoutV1 playout;
    M7Playout cursor;
    M7PlayoutV2 fifo_playout;
    M7FifoClock fifo_clock;
    M7PlayoutV3 buffered_playout;
    M7FifoBuffer buffer;
    M7PlayoutV4 adaptive_playout;
    M7PlayoutV5 predictive_playout;
    M7FifoTrials *trials;
    unsigned history_seconds;
    M7FifoControl control;
    uint64_t fifo_limit, fifo_allowance, decode_start;
    M7AdaptiveFifo fifo;
    M7ProjectionSlot projection;
    unsigned goal_bp, smooth_timing;
    uint64_t fifo_extra;
    int rtp_valid;
    M7ReadyHistory ready;
    uint64_t fifo_hold, service_offset;
    int32_t service_samples[M7_READY_SAMPLES];
    unsigned service_count, service_cursor, normal_service;
    uint64_t retired_order;
    unsigned outstanding;
    struct {
        uint64_t frame, plan, minimum, header;
        M7ReadHeader read_header;
        uint32_t advance_ticks;
        SdlTiming *timing;
        int hidden;
    } job;
    uint64_t pending_id, pending_since, waits, timeouts;
    uint32_t refresh_us, high_water;
    void (*flush_gpu)(void);
    SdlTiming *timing; // borrowed only during synchronous pending dispatch
    uint32_t output;
    int have_offset;
    int64_t offset;
    int suspended;
    uint32_t surface_id;
    int width, height;
    int submitted_width, submitted_height;
    unsigned settling;
    uint64_t generation;
    uint64_t retired_callbacks, resizing_withheld;
    uint64_t requested, presented, discarded, disposed, capacity, unavailable, inactive;
    uint64_t direct, hardware;
    // Compositor timestamps, independent of when the client drains its queue.
    uint64_t previous_ns, elapsed_ns, intervals, long_intervals, longest_ns;
    uint64_t over20, over25;
    uint32_t period_ns;
};

// Preserve the order in which the policy sees events. A feedback callback can
// run between plan and commit. Never infer its position from the flip time.
// Ordinary controls have no whole-frame release; keep their records distinct.
#define TRACE_PACE(t, fmt, ...) do { \
    if ((t)->trace_slots) \
        fprintf(stderr, "[%s] %" PRIu64 " " fmt "\n", (t)->swap_mode ? "pace-v1" : "pace-control", \
                ++(t)->trace_serial, __VA_ARGS__); \
} while (0)

static void reset_policy(struct tracker *t)
{
    t->cursor = (M7Playout){0};
    t->fifo_clock = (M7FifoClock){0};
    t->buffer = (M7FifoBuffer){0};
    t->fifo = (M7AdaptiveFifo){0};
    t->control = (M7FifoControl){0};
    m7_trials_reset(t->trials);
    t->hud_next = t->hud_count = 0;
    memset(t->hud_packets, 0, sizeof(t->hud_packets));
    t->hud_receive = t->hud_last = t->hud_last_id = t->hud_committed = 0;
    t->hud_previous = t->hud_motion = (M7Motion){0};
    t->hud_retimed = 0;
    t->decode_start = 0;
    t->projection = (M7ProjectionSlot){0};
    t->ready = (M7ReadyHistory){0};
    t->service_offset = t->service_count = t->service_cursor = t->normal_service = 0;
    t->schedule.handoff = t->schedule.period = 0;
    t->schedule.clock = (M7WholeClock){0};
#ifdef M7_SESSION_HOOKS
    extern void m7_presentation(uint64_t, uint64_t, uint64_t, unsigned, unsigned, unsigned);
    m7_presentation(0, 0, 0, 4, 0, 0);
#endif
    if (!t->policy) return;
    t->api->reset(t->policy);
    TRACE_PACE(t, "%s", "reset");
}

static void policy_displayed(struct tracker *t, uint64_t id, uint64_t flip, uint64_t observed)
{
#ifdef M7_SESSION_HOOKS
    extern void m7_presentation(uint64_t, uint64_t, uint64_t, unsigned, unsigned, unsigned);
    m7_presentation(id, flip, observed, 1, 0, 0);
#endif
    if (!t->policy) return;
    t->api->displayed(t->policy, id, flip, observed);
    TRACE_PACE(t, "display %" PRIu64 " %" PRIu64 " %" PRIu64, id, flip, observed);
}

static void record_interval(struct tracker *t, uint64_t seconds, uint32_t nsec)
{
    if (!t->period_ns || nsec >= 1000000000 || seconds >= UINT64_MAX/1000000000)
        return;
    uint64_t next = seconds*1000000000 + nsec;
    if (t->previous_ns && next > t->previous_ns) {
        uint64_t dt = next - t->previous_ns;
        t->elapsed_ns += dt;
        ++t->intervals;
        t->over20 += dt > 20000000;
        t->over25 += dt > 25000000;
        if (dt > t->period_ns*3ULL/2) ++t->long_intervals;
        if (dt > t->longest_ns) t->longest_ns = dt;
    }
    t->previous_ns = next;
}

static void finish(struct feedback *sample)
{
    struct tracker *t = sample->owner;
    wp_presentation_feedback_destroy(sample->proxy);
    sample->proxy = NULL;
    if (!t->scheduled) return;
    t->pending_id = t->pending_since = t->outstanding = 0;
    uint64_t newest = 0;
    for (unsigned i = 0; i < MAX_PENDING; ++i) {
        struct feedback *f = &t->pending[i];
        if (!f->proxy) continue;
        ++t->outstanding;
        if (f->order > newest) {
            newest = f->order;
            t->pending_id = f->frame;
        }
        if (!t->pending_since || f->requested_at < t->pending_since)
            t->pending_since = f->requested_at;
    }
}

static void sync_output(void *data, struct wp_presentation_feedback *feedback,
                        struct wl_output *output)
{
    (void)feedback;
    struct feedback *sample = data;
    if (output) sample->output = wl_proxy_get_id((struct wl_proxy *)output);
}

// KWin on the Deck can deliver a HW_CLOCK | HW_COMPLETION | VSYNC event
// during blanking, about 100 us before its reported first pixel. Don't
// clamp that timestamp, feed future samples to the delay history or wait
// on the presentation thread. Timestamps beyond 1 ms are rejected, so a
// second valid refresh cannot be due inside the same future interval.
static void trace_result(uint64_t serial, const char *reason)
{
    if (serial) m7_fsr_log("[fsr-v1] id=%" PRIu64 " result=%s retired=%" PRIu64 "\n",
                        serial, reason, ml_frame_clock());
}

static void whole_feedback(struct tracker *t, uint64_t flip, uint64_t swap_target)
{
    if (!flip) {
        t->hud_last = t->hud_last_id = 0;
        t->control.flip = t->control.interval = 0;
        m7_trials_display(t->trials, 0, 0, 0, &t->control, 0);
    }
    if (!t->swap_mode || !t->schedule.reserve) return;
    m7_whole_feedback(&t->schedule.clock, flip, t->schedule.handoff, swap_target,
                      t->refresh_us, t->flip_tolerance);
    TRACE_PACE(t, "feedback %" PRIu64 " %" PRIu64 " %u", flip, swap_target, t->refresh_us);
}

static void drop_deferred(struct tracker *t, const char *reason)
{
    if (t->deferred.flip) trace_result(t->deferred.trace_id, reason);
    t->deferred.flip = t->whole.flip = 0;
    whole_feedback(t, 0, 0);
}

// The provider's interval belongs to two specific original commits. A
// replacement splits it into motion steps. Never substitute a late deadline
// or a second difference of display times for missing source evidence.
static uint64_t hud_intended(const struct tracker *t, const struct hud_packet *p,
                             uint64_t id, uint64_t flip)
{
    if (!t->hud_last) return 0;
    if (t->swap_mode && t->whole.flip == t->hud_last) {
        if (!id) return m7_whole_projection_interval(&t->whole, t->deferred.target, flip,
            t->playout ? t->deferred.motion.seq : t->whole.last.seq+1);
        if (t->whole.projected || t->deferred.retimed || t->hud_retimed)
            return m7_whole_original_interval(&t->whole, t->deferred.motion, flip);
    }
    if (!id || id != p->id || !t->hud_last_id || p->previous != t->hud_last_id ||
        !t->hud_previous.valid || !p->motion.valid || p->motion.hdr != t->hud_previous.hdr ||
        p->motion.seq != t->hud_previous.seq+1) return 0;
    if (t->last_interval && id == t->hud_committed) return t->last_interval(t->policy);
    if (m7_pacing_has_intended_interval(t->api)) return p->intended;
    // Older providers cannot report their smoothing. Use adjacent RTP only.
    const uint32_t ticks = p->motion.rtp-t->hud_previous.rtp;
    return ticks && ticks <= 9000 ? (ticks*100+4)/9 : 0;
}

static unsigned hud_flip_record(struct tracker *t, uint64_t id, uint64_t flip)
{
    if (!t->adaptive) return 0;
    if (!flip || flip <= t->hud_last || flip-t->hud_last >= M7_VRR_FEEDBACK_STALE_US)
        t->hud_last = t->hud_last_id = 0;
    if (!flip) return 0;
    const uint64_t gap = t->hud_last ? flip-t->hud_last : 0;
    struct hud_packet *p = &t->hud_packets[id%HUD_N];
    const uint64_t intended = hud_intended(t,p,id,flip);
    struct hud_flip *e = &t->hud_flips[t->hud_next];
    *e = (struct hud_flip){.at=flip, .interval=(unsigned)gap,
        .intended=intended < M7_VRR_FEEDBACK_STALE_US ? (unsigned)intended : 0};
    t->hud_last = flip;
    t->hud_last_id = id;
    t->hud_previous = id && p->id == id ? p->motion : (M7Motion){0};
    t->hud_retimed = id && t->deferred.retimed;
    t->hud_next = (t->hud_next+1)%HUD_RECENT;
    if (t->hud_count < HUD_RECENT) ++t->hud_count;
    if (!id) return e->intended;
    const uint64_t rx = p->receive;
    const M7FixedFrame *f = &t->flips.frames[id%HUD_N];
    if (p->id == id && f->frame == id && rx && rx <= f->submitted && f->submitted < flip && flip-rx < INT32_MAX) {
        e->packet = flip-rx;
        e->submit = flip-f->submitted;
        e->target = p->target;
        e->gpu = p->gpu;
        p->displayed = e;
    }
    return e->intended;
}

static void trace_display(uint64_t serial, const char *result, unsigned intended)
{
    if (serial) m7_fsr_log("[fsr-v1] id=%" PRIu64 " result=%s retired=%" PRIu64
                           " pacing_interval_us=%u\n", serial, result, ml_frame_clock(), intended);
}

static void retire_flip(struct tracker *t, uint64_t now)
{
    const uint64_t flip = t->deferred.flip;
    if (!flip || flip > now) return;
    t->deferred.flip = 0;
    if (t->deferred.target) {
        const unsigned intended = hud_flip_record(t,0,flip);
        if (t->predictive_playout)
            m7_fifo_displayed(&t->control, flip, intended, t->flip_tolerance, t->goal_bp);
        trace_display(t->deferred.trace_id, "swap", intended);
        m7_trials_display(t->trials, 0, flip, intended, &t->control, t->ready.min_phase);
        if (t->playout)
            m7_whole_projection(&t->whole, t->deferred.target, flip,
                                t->flip_tolerance, t->deferred.motion.seq);
        else
            m7_whole_swap(&t->whole, t->deferred.target, flip, t->flip_tolerance);
        return;
    }
    uint64_t id = t->deferred.id;
    int recorded = m7_fixed_match(&t->flips, id, id, flip, now);
    // Core VRR also rejects timestamps later than the observation time.
    // Pass real events exactly once, never a synthetic swap or its target.
    const unsigned intended = hud_flip_record(t,id,recorded ? flip : 0);
    if (recorded) trace_display(t->deferred.trace_id, "original", intended);
    else if (t->deferred.trace_id)
        trace_result(t->deferred.trace_id,
                     m7_match_rejection(&t->flips.frames[id % HUD_N], id, id, flip, now));
    if (recorded) policy_displayed(t, id, flip, now);
    // Match capture latency to the same confirmed original as the score.
    // A premature or rejected callback must not end a capture sample.
    if (recorded && t->trials && t->timing)
        ml_timing_display(t->timing, id, flip, t->deferred.clock_error, 1);
    if (t->predictive_playout)
        m7_fifo_displayed(&t->control, recorded ? flip : 0, intended, t->flip_tolerance, t->goal_bp);
    m7_trials_display(t->trials, id, recorded ? flip : 0, intended, &t->control, t->ready.min_phase);
    if (recorded && t->playout)
        m7_ready_observe(&t->ready, id, 0, flip, t->refresh_us);
    if (!t->swap_mode) return;
    if (recorded) {
        ++t->delay_accepted;
        t->retimed += t->deferred.retimed;
        // Compare the exact same adjacent originals on both clocks. A
        // handoff is a request, never evidence of a displayed picture.
        const uint64_t pairs = t->whole.ordinary, misses = t->whole.ordinary_misses;
        const uint32_t ticks = t->deferred.motion.rtp - t->whole.last.rtp;
        m7_whole_original(&t->whole, t->deferred.motion, flip, t->flip_tolerance);
        const uint64_t handoff = t->deferred.handoff;
        if (pairs != t->whole.ordinary && t->last_handoff && handoff > t->last_handoff) {
            const uint64_t step = (ticks * 100ULL + 4) / 9;
            const uint64_t dt = handoff - t->last_handoff;
            ++t->handoff_pairs;
            if ((dt > step ? dt-step : step-dt) > t->flip_tolerance)
                ++t->handoff_misses;
            else if (misses != t->whole.ordinary_misses)
                ++t->flip_only_misses;
        }
        t->last_handoff = handoff;
    } else {
        ++t->delay_rejected;
        t->whole.flip = 0;
        whole_feedback(t, 0, 0);
    }
    int32_t delay = m7_vrr_submit_to_flip(&t->flips, now);
    t->swap_delay_us = delay > 0 ? (uint64_t)delay : 0;
}

static void observe_sample(struct tracker *t, const struct feedback *sample,
                           uint64_t id, uint64_t flip, uint64_t target, uint64_t now)
{
    // The bridge already rejects offsets over 1 ms. Enforce correlation
    // before deferring, even if another commit arrives before the next poll.
    const M7FlipSlot *sent = sample ? &sample->sent : &t->sent;
    const uint64_t since = sample ? sample->requested_at : t->pending_since;
    const int pending = sample ? sample->frame == id : t->pending_id == id;
    if (!pending || (target ? flip < since : (id != sent->id || flip < sent->submit))) {
        trace_result(t->trace_callback, !pending ? "pending_id" :
                     (!target && id != sent->id) ? "sent_id" : "before_submit");
        if (!target) {
            ++t->delay_rejected;
            t->before_submit += flip < sent->submit;
        }
        t->whole.flip = 0;
        whole_feedback(t, 0, 0);
        return;
    }
    // The hardware event already names the scheduled scanout, even when
    // first pixel is still in the future. Keep score retirement deferred.
    if (t->swap_mode) {
        if (sample)
            m7_whole_feedback(&t->schedule.clock, flip, sample->release, target,
                              t->refresh_us, t->flip_tolerance);
        else
            whole_feedback(t, flip, target);
    }
    t->after_callback += flip > now;
    t->deferred.trace_id = t->trace_callback;
    t->deferred.id = id;
    t->deferred.retimed = sample && sample->retimed;
    t->deferred.motion = sample ? sample->motion : t->schedule.sent;
    t->deferred.handoff = sent->target > sent->submit ? sent->target : sent->submit;
    t->deferred.target = target;
    t->deferred.flip = flip;
    retire_flip(t, now);
}

static void observe_flip(struct tracker *t, uint64_t id, uint64_t flip, uint64_t target, uint64_t now)
{
    observe_sample(t, NULL, id, flip, target, now);
}

static int retire_callback(struct feedback *sample)
{
    if (!sample->retired) {
        return 0;
    }
    ++sample->owner->retired_callbacks;
    printf("[wayland] retired callback frame=%" PRIu64 " generation=%" PRIu64 " feedback=%u\n",
           sample->frame, sample->generation, wl_proxy_get_id((struct wl_proxy *)sample->proxy));
    fflush(stdout);
    finish(sample);
    return 1;
}

static void presented(void *data, struct wp_presentation_feedback *proxy,
                      uint32_t sec_hi, uint32_t sec_lo, uint32_t nsec,
                      uint32_t refresh, uint32_t seq_hi, uint32_t seq_lo, uint32_t flags)
{
    struct feedback *sample = data;
    if (retire_callback(sample)) return;
    struct tracker *t = sample->owner;
    t->trace_callback = sample->trace_id;
    const uint64_t callback = sample->trace_id ? ml_frame_clock() : 0;
    const char *why = "no_clock";
    ++t->presented;
    if (t->playout) {
        if (sample->order <= t->retired_order) {
            trace_result(sample->trace_id, "out_of_order");
            finish(sample);
            return;
        }
        if (sample->order != t->retired_order + 1)
            drop_deferred(t, "feedback_gap");
        t->retired_order = sample->order;
    }
    if (t->deferred.flip) {
        retire_flip(t, ml_frame_clock());
        if (t->deferred.flip) {
            // Two feedback events before the first timestamp: discontinuity.
            drop_deferred(t, "deferred_collision");
        }
    }
    if (refresh >= 1000000 && refresh <= 50000000)
        t->refresh_us = refresh / 1000;
    const uint32_t hw = WP_PRESENTATION_FEEDBACK_KIND_HW_CLOCK |
        WP_PRESENTATION_FEEDBACK_KIND_HW_COMPLETION | WP_PRESENTATION_FEEDBACK_KIND_VSYNC;
    t->direct += !!(flags & WP_PRESENTATION_FEEDBACK_KIND_ZERO_COPY);
    t->hardware += (flags & hw) == hw;
    if (t->output && sample->output && t->output != sample->output) t->previous_ns = 0;
    record_interval(t, (uint64_t)sec_hi << 32 | sec_lo, nsec);
    t->visible_id = 0;
    const int swap = sample->frame == UINT64_MAX-1;
    if (swap) ++t->swaps;
    M7FlipSlot *sent = t->playout ? &sample->sent : &t->sent;
    int matched = t->flip_tolerance && sample->frame == sent->id && sent->period;
    if (!matched) t->sync = (M7FlipSync){0};
    // Retire this presentation through the same one-pending gate, without
    // feeding a synthetic source sample to the pacing controller or HUD.
    if (sample->frame == UINT64_MAX) {
        t->whole.flip = 0;
        whole_feedback(t, 0, 0);
        ++t->predictions;
        finish(sample);
        return;
    }
#ifdef __linux__
    if (t->timing || t->policy) {
        // As in Moonlight 6, bridge the advertised compositor clock with a
        // bracketed read. Never substitute the callback arrival timestamp.
        struct timespec ts;
        uint64_t before = ml_frame_clock();
        int valid = clock_gettime((clockid_t)t->clock, &ts) == 0;
        uint64_t after = ml_frame_clock();
        uint64_t seconds = (uint64_t)sec_hi << 32 | sec_lo;
        why = !valid ? "clock_read" : after < before ? "clock_backwards" :
              after-before > 100 ? "clock_bracket" : "invalid_stamp";
        if (valid && after >= before && after-before <= 100 && nsec < 1000000000 &&
            seconds < INT64_MAX/1000000 && ts.tv_sec >= 0 && ts.tv_sec < INT64_MAX/1000000) {
            int64_t stamp = seconds*1000000 + nsec/1000;
            int64_t clock = (int64_t)ts.tv_sec*1000000 + ts.tv_nsec/1000;
            int64_t offset = (int64_t)(before+(after-before)/2) - clock;
            int changed = (t->have_offset && llabs(offset-t->offset) >= 1000) ||
                          (t->output && sample->output && t->output != sample->output);
            t->offset = offset;
            t->have_offset = 1;
            if (sample->output) t->output = sample->output;
            if (sample->trace_id)
                m7_fsr_log("[fsr-v1] id=%" PRIu64 " callback=%" PRIu64 " flip=%" PRId64
                        " bridge=%" PRIu64 " bracket=%" PRIu64 " flags=%u output=%u vsync=%" PRIu64 "\n",
                        sample->trace_id, callback, stamp+offset, after, after-before, flags,
                        sample->output, ((uint64_t)seq_hi<<32)|seq_lo);
            why = changed ? "clock_or_output_change" : stamp < clock-2000000 ? "stale_stamp" :
                  stamp > clock+1000 ? "future_stamp" : stamp+offset <= 0 ? "invalid_epoch" :
                  (flags&hw)!=hw ? "no_hardware" : "no_swap_target";
            if (changed) {
                t->flips = (M7FixedHistory){0};
                t->swap_delay_us = 0;
                t->sync = (M7FlipSync){0};
                if (t->timing) ml_timing_reset(t->timing);
                reset_policy(t);
            }
            else if (stamp >= clock-2000000 && stamp <= clock+1000 && stamp+offset > 0) {
                // An inserted picture has presentation feedback, but no RTP
                // sample. Keep it out of the ordinary VRR estimator.
                if (swap) {
                    // A queued replacement knows its source duration before
                    // the preceding flip is visible. Score only once both
                    // observations exist. A forecast is never a measured flip.
                    const uint64_t target = t->playout ?
                        (t->whole.flip && sample->period ? t->whole.flip + sample->period : 0)
                        : t->swap_target;
                    if ((flags&hw)==hw && target && t->flip_tolerance) {
                        const int64_t error = stamp + offset - (int64_t)target;
                        uint64_t flip = stamp + offset;
                        t->visible_id = sample->frame;
                        t->visible_us = flip;
                        if (t->playout) observe_sample(t, sample, sample->frame, flip, target, after);
                        else observe_flip(t, sample->frame, flip, target, after);
                        ++t->swap_matched;
                        t->swap_early += error < -(int64_t)t->flip_tolerance;
                        t->swap_late += error > t->flip_tolerance;
                        t->swap_error_us += llabs(error);
                        if (sample->requested_at && sample->requested_at < target)
                            t->swap_submit_lead_us += target - sample->requested_at;
                        if (t->trace_slots)
                            fprintf(stderr, "[judder] swap target=%" PRIu64 " flip=%" PRIu64 "\n",
                                    target, (uint64_t)(stamp+offset));
                    } else {
                        trace_result(sample->trace_id, why);
                        t->whole.flip = 0;
                        whole_feedback(t, 0, 0);
                    }
                    finish(sample);
                    return;
                }
                if ((flags&hw)==hw) {
                    t->visible_id = sample->frame;
                    t->visible_us = stamp+offset;
                    if (t->trace_slots)
                        fprintf(stderr, "[judder] real id=%" PRIu64 " flip=%" PRIu64 "\n",
                                sample->frame, t->visible_us);
                    if (matched) {
                        sent->flip = t->visible_us;
                        m7_flip_observe(&t->sync, &t->stats, *sent, t->flip_tolerance);
                        if (t->trace_slots)
                            fprintf(stderr, "[slot] id=%" PRIu64 " seq=%u rtp=%u motion=%u period=%u"
                                " plan=%" PRIu64 " target=%" PRIu64 " submit=%" PRIu64 " flip=%" PRIu64 "\n",
                                sent->id, sent->seq, sent->source, sent->motion, sent->period,
                                sent->plan, sent->target, sent->submit, sent->flip);
                    }
                    t->deferred.clock_error = (after-before+1)/2+2;
                    if (t->playout)
                        observe_sample(t, sample, sample->frame, t->visible_us, 0, after);
                    else if (t->flip_tolerance)
                        observe_flip(t, sample->frame, t->visible_us, 0, after);
                    else if (t->adaptive) {
                        // OpenGL and ungated VRR have no Vulkan slot. Use the
                        // per-ID submission history, including for earlier
                        // callbacks still pending when a new frame commits.
                        t->deferred.id = sample->frame;
                        t->deferred.trace_id = sample->trace_id;
                        t->deferred.flip = t->visible_us;
                        retire_flip(t, after);
                    } else
                        m7_fixed_match(&t->flips, sample->frame, sample->frame, stamp+offset, after);
                }
                // Software estimates remain useful to the SDL latency feed,
                // but aren't matched display events for the adaptive policy.
                if (!t->adaptive)
                    policy_displayed(t, sample->frame, stamp+offset, after);
                if (t->timing && (!t->trials || (flags&hw)!=hw))
                    ml_timing_display(t->timing, sample->frame, stamp+offset,
                                      (after-before+1)/2+2, (flags&hw)==hw);
            }
        } else if (sample->trace_id) {
            // A failed bridge still has a valid listener arrival time. Keep
            // the raw compositor stamp separate and leave flip unavailable.
            m7_fsr_log("[fsr-v1] id=%" PRIu64 " callback=%" PRIu64 " bridge=%" PRIu64
                       " bracket=%" PRId64 " flags=%u output=%u vsync=%" PRIu64
                       " raw_sec=%" PRIu64 " raw_nsec=%u\n",
                       sample->trace_id, callback, after, (int64_t)after-(int64_t)before,
                       flags, sample->output, ((uint64_t)seq_hi<<32)|seq_lo, seconds, nsec);
        }
    }
#endif
    if (!t->visible_id) {
        trace_result(sample->trace_id, why);
        t->sync = (M7FlipSync){0};
        t->whole.flip = 0;
        whole_feedback(t, 0, 0);
    }
    if (!t->log_frames) { finish(sample); return; }
    printf("[wayland] presented frame=%" PRIu64 " feedback=%u clock=%u seconds=%" PRIu64
           " nanoseconds=%u refresh_ns=%u sequence=%" PRIu64 " flags=0x%x generation=%" PRIu64 "\n",
           sample->frame, wl_proxy_get_id((struct wl_proxy *)proxy), sample->owner->clock,
           (uint64_t)sec_hi << 32 | sec_lo, nsec, refresh,
           (uint64_t)seq_hi << 32 | seq_lo, flags, sample->generation);
    fflush(stdout);
    finish(sample);
}

static void discarded(void *data, struct wp_presentation_feedback *proxy)
{
    struct feedback *sample = data;
    if (retire_callback(sample)) return;
    trace_result(sample->trace_id, "discarded");
    ++sample->owner->discarded;
    if (sample->owner->playout) {
        if (sample->order <= sample->owner->retired_order) {
            finish(sample);
            return;
        }
        sample->owner->retired_order = sample->order;
    }
    sample->owner->visible_id = 0;
    drop_deferred(sample->owner, "discard_overlap");
    sample->owner->sync = (M7FlipSync){0};
    if (!sample->owner->log_frames) { finish(sample); return; }
    printf("[wayland] discarded frame=%" PRIu64 " feedback=%u generation=%" PRIu64 "\n",
           sample->frame, wl_proxy_get_id((struct wl_proxy *)proxy), sample->generation);
    fflush(stdout);
    finish(sample);
}

static const struct wp_presentation_feedback_listener feedback_listener = {
    sync_output, presented, discarded,
};

static void clock_id(void *data, struct wp_presentation *proxy, uint32_t clock)
{
    (void)proxy;
    struct tracker *tracker = data;
    tracker->clock = clock;
    tracker->clock_known = 1;
    printf("[wayland] compositor clock=%u generation=%" PRIu64 "\n", clock, tracker->generation);
}

static const struct wp_presentation_listener presentation_listener = { clock_id };

static void global(void *data, struct wl_registry *registry, uint32_t name,
                   const char *interface, uint32_t version)
{
    struct tracker *tracker = data;
    if (!tracker->manager && version && !strcmp(interface, wp_commit_timing_manager_v1_interface.name))
        tracker->manager = wl_registry_bind(registry, name, &wp_commit_timing_manager_v1_interface, 1);
    if (!tracker->presentation && version && !strcmp(interface, wp_presentation_interface.name)) {
        tracker->presentation = wl_registry_bind(registry, name, &wp_presentation_interface, 1);
        if (tracker->presentation) {
            tracker->global = name;
            wp_presentation_add_listener(tracker->presentation, &presentation_listener, tracker);
        }
    }
}

// Snapshot for the fixture. Reading slots does not dispatch the private queue.
unsigned ml_feedback_pending(struct tracker *tracker, uint64_t frame, uint32_t *id)
{
    unsigned count = 0;
    *id = 0;
    for (unsigned i = 0; i < MAX_PENDING; ++i) {
        struct feedback *sample = &tracker->pending[i];
        if (sample->proxy) {
            ++count;
            if (!sample->retired && sample->frame == frame) {
                *id = wl_proxy_get_id((struct wl_proxy *)sample->proxy);
            }
        }
    }
    return count;
}

static void dispose_pending(struct tracker *tracker)
{
    tracker->visible_id = 0;
    drop_deferred(tracker, "deferred_reset");
    tracker->sync = (M7FlipSync){0};
    for (unsigned i = 0; i < MAX_PENDING; ++i) {
        if (tracker->pending[i].proxy) {
            if (!tracker->pending[i].retired) {
                trace_result(tracker->pending[i].trace_id, "disposed");
                ++tracker->disposed;
                if (tracker->log_frames)
                    printf("[wayland] disposed frame=%" PRIu64 " feedback=%u generation=%" PRIu64 "\n",
                           tracker->pending[i].frame,
                           wl_proxy_get_id((struct wl_proxy *)tracker->pending[i].proxy),
                           tracker->pending[i].generation);
            }
            finish(&tracker->pending[i]);
        }
    }
}

static void suspend_tracker(struct tracker *tracker)
{
    if (!tracker->suspended) {
        tracker->suspended = 1;
        dispose_pending(tracker);
    }
}

// Diagnostic trackers observe SDL renderer dimensions only on the viewer
// thread. Scheduled Vulkan and X11 trackers retain their own reset semantics.
int ml_feedback_diagnostic(const struct tracker *t)
{
    return t->log_frames && !t->reset_on_suspend && !t->scheduled && !t->x11.policy;
}

void ml_feedback_suspend(struct tracker *tracker);

void ml_feedback_resize(struct tracker *tracker)
{
    if (!ml_feedback_diagnostic(tracker)) {
        ml_feedback_suspend(tracker);
        return;
    }
    // Initial configure may resize the window before the first clock event.
    // There is no correlated surface generation to retire until a request.
    if (!tracker->requested) return;
    tracker->previous_ns = 0;
    if (!tracker->suspended) {
        if (!tracker->settling) {
            ++tracker->generation;
            for (unsigned i = 0; i < MAX_PENDING; ++i) {
                struct feedback *sample = &tracker->pending[i];
                if (sample->proxy && !sample->retired) {
                    sample->retired = 1;
                    ++tracker->disposed;
                    printf("[wayland] retired frame=%" PRIu64 " feedback=%u generation=%" PRIu64 "\n",
                           sample->frame, wl_proxy_get_id((struct wl_proxy *)sample->proxy),
                           sample->generation);
                }
            }
            printf("[wayland] resize generation=%" PRIu64 "; withholding until drawable settles\n",
                   tracker->generation);
            fflush(stdout);
        }
        // Old proxies still consume their slots until the compositor responds.
        // Rapid resizes cannot accumulate unbounded server-side objects.
        tracker->settling = SETTLING_PRESENTS;
        tracker->submitted_width = 0;
    }
}

static int same_surface(struct tracker *tracker, struct wl_display *display,
                        struct wl_surface *surface)
{
    if (display != tracker->display || surface != tracker->surface ||
        wl_proxy_get_id((struct wl_proxy *)surface) != tracker->surface_id) {
        suspend_tracker(tracker);
        printf("[wayland] SDL surface identity changed; further correlation disabled\n");
        return 0;
    }
    return 1;
}

static void observe_drawable(struct tracker *tracker, int width, int height)
{
    if (width != tracker->width || height != tracker->height) {
        if (tracker->width) {
            ml_feedback_resize(tracker);
        }
        tracker->width = width;
        tracker->height = height;
    }
}

static int observe_window(struct tracker *tracker)
{
    if (!ml_feedback_diagnostic(tracker)) return !tracker->suspended;
    if (tracker->suspended) {
        return 0;
    }
    int error = wl_display_get_error(tracker->display);
    if (error) {
        suspend_tracker(tracker);
        printf("[wayland] display error=%d; further correlation disabled\n", error);
        fflush(stdout);
        return 0;
    }
    // SDL owns socket reads. Check only terminal readiness, without consuming
    // data or waiting, before dispatching even already-buffered feedback.
    struct pollfd connection = { .fd = wl_display_get_fd(tracker->display) };
    int status = connection.fd >= 0 ? poll(&connection, 1, 0) : -1;
    if (status < 0 || (connection.revents & (POLLHUP | POLLERR | POLLNVAL))) {
        int probe_error = connection.fd < 0 ? EBADF : (status < 0 ? errno : 0);
        suspend_tracker(tracker);
        printf("[wayland] display socket unavailable; revents=0x%x probe_error=%d; further correlation disabled\n",
               (unsigned)connection.revents, probe_error);
        fflush(stdout);
        return 0;
    }
    if (!tracker->window) {
        return 1;
    }
    SDL_PropertiesID properties = SDL_GetWindowProperties(tracker->window);
    if (!same_surface(tracker,
                      SDL_GetPointerProperty(properties, SDL_PROP_WINDOW_WAYLAND_DISPLAY_POINTER, NULL),
                      SDL_GetPointerProperty(properties, SDL_PROP_WINDOW_WAYLAND_SURFACE_POINTER, NULL)) ||
        (SDL_GetWindowFlags(tracker->window) & (SDL_WINDOW_HIDDEN | SDL_WINDOW_MINIMIZED))) {
        suspend_tracker(tracker);
        return 0;
    }
    SDL_Renderer *renderer = SDL_GetRenderer(tracker->window);
    // A Vulkan window has no SDL renderer and observes its own swapchain.
    if (!renderer) return 1;
    int width, height;
    if (!SDL_GetCurrentRenderOutputSize(renderer, &width, &height) || width <= 0 || height <= 0) {
        suspend_tracker(tracker);
        return 0;
    }
    observe_drawable(tracker, width, height);
    return 1;
}

void ml_feedback_after_present(struct tracker *tracker)
{
    if (!tracker->settling || !observe_window(tracker)) {
        return;
    }
    if (tracker->submitted_width == tracker->width &&
        tracker->submitted_height == tracker->height && --tracker->settling == 0) {
        printf("[wayland] drawable stable generation=%" PRIu64 " width=%d height=%d\n",
               tracker->generation, tracker->width, tracker->height);
        fflush(stdout);
    }
}

static void global_remove(void *data, struct wl_registry *registry, uint32_t name)
{
    (void)registry;
    struct tracker *tracker = data;
    if (name == tracker->global) {
        suspend_tracker(tracker);
    }
}

static const struct wl_registry_listener registry_listener = { global, global_remove };

void ml_feedback_poll(struct tracker *tracker)
{
    if (tracker->x11.policy || !observe_window(tracker)) return;
    if (tracker->deferred.flip) retire_flip(tracker, ml_frame_clock());
    if (wl_display_dispatch_queue_pending(tracker->display, tracker->queue) < 0) {
        suspend_tracker(tracker);
    }
}

void ml_feedback_poll_stats(struct tracker *tracker, SdlTiming *timing)
{
    tracker->timing = timing;
    ml_feedback_poll(tracker);
    tracker->timing = NULL;
}

static void log_swaps(const struct tracker *t)
{
    if (!t->swap_mode) return;
    fprintf(stderr, "[judder] Whole-frame swaps displayed=%" PRIu64 "/%" PRIu64
            " matched=%" PRIu64 " early=%" PRIu64 " late=%" PRIu64
            " mean_abs_error_us=%.0f tolerance_us=%u real_submit_to_flip_us=%" PRIu64
            " mean_submit_lead_us=%.0f mean_projection_us=%.0f gpu_samples=%" PRIu64
            " delay_accepted=%" PRIu64 " delay_rejected=%" PRIu64 "\n",
            t->swaps, t->presented, t->swap_matched, t->swap_early, t->swap_late,
            t->swap_matched ? (double)t->swap_error_us/t->swap_matched : 0., t->flip_tolerance,
            t->swap_delay_us, t->swap_matched ? (double)t->swap_submit_lead_us/t->swap_matched : 0.,
            t->swap_gpu_samples ? (double)t->swap_gpu_us/t->swap_gpu_samples : 0., t->swap_gpu_samples,
            t->delay_accepted, t->delay_rejected);
    const M7WholeCadence *c = &t->whole;
    fprintf(stderr, "[judder] Hardware motion misses ordinary=%" PRIu64 "/%" PRIu64
            " into_swap=%" PRIu64 "/%" PRIu64 " recovery=%" PRIu64 "/%" PRIu64
            " tolerance_us=%u evaluated_us=%" PRIu64 "\n", c->ordinary_misses, c->ordinary, c->swap_misses, c->to_swap,
            c->recovery_misses, c->recovery, t->flip_tolerance, c->evaluated_us);
    fprintf(stderr, "[judder] Matched ordinary pairs=%" PRIu64 " handoff_misses=%" PRIu64
            " flip_only_misses=%" PRIu64 "\n", t->handoff_pairs, t->handoff_misses, t->flip_only_misses);
    fprintf(stderr, "[judder] Display intervals=%" PRIu64 " over_1.5_periods=%" PRIu64
            " over20ms=%" PRIu64 " over25ms=%" PRIu64 " longest_us=%" PRIu64
            " before_submit=%" PRIu64 " after_callback=%" PRIu64 "\n",
            t->intervals, t->long_intervals, t->over20, t->over25, t->longest_ns/1000,
            t->before_submit, t->after_callback);
}

void ml_feedback_close(struct tracker *tracker)
{
    if (tracker->x11.policy) {
        tracker->x11.api->close(tracker->x11.policy);
        free(tracker);
        return;
    }
    if (tracker->queue) {
        ml_feedback_poll(tracker);
    }
    dispose_pending(tracker);
    if (tracker->timer) wp_commit_timer_v1_destroy(tracker->timer);
    if (tracker->manager) wp_commit_timing_manager_v1_destroy(tracker->manager);
    if (tracker->policy) tracker->api->close(tracker->policy);
    if (tracker->presentation) {
        wp_presentation_destroy(tracker->presentation);
    }
    if (tracker->registry) {
        wl_registry_destroy(tracker->registry);
    }
    if (tracker->queue) {
        wl_event_queue_destroy(tracker->queue);
    }
    if (tracker->scheduled)
        printf("[ullm] peak pending=%u waits=%" PRIu64 " timeouts=%" PRIu64 "\n",
               tracker->high_water, tracker->waits, tracker->timeouts);
    if (tracker->presented)
        printf("[wayland] feedback zero_copy=%" PRIu64 " hardware_vsync=%" PRIu64 "\n",
               tracker->direct, tracker->hardware);
    if (tracker->adaptive && tracker->intervals)
        printf("[wayland] stall predictions displayed=%" PRIu64 ", intervals >20ms=%" PRIu64
               " >25ms=%" PRIu64 "\n", tracker->predictions, tracker->over20, tracker->over25);
    log_swaps(tracker);
    if (tracker->intervals)
        printf("[wayland] %.3f displayed/s from %" PRIu64 " intervals, %" PRIu64
               " over %.3f ms, longest %.3f ms\n",
               tracker->intervals*1e9/tracker->elapsed_ns, tracker->intervals,
               tracker->long_intervals, tracker->period_ns*1.5e-6, tracker->longest_ns*1e-6);
    printf("[wayland] totals requested=%" PRIu64 " presented=%" PRIu64 " discarded=%" PRIu64
           " pending_disposed=%" PRIu64 " capacity_withheld=%" PRIu64 " unavailable_withheld=%" PRIu64
           " inactive_withheld=%" PRIu64 " resizing_withheld=%" PRIu64 " retired_callbacks=%" PRIu64 "\n",
           tracker->requested, tracker->presented, tracker->discarded, tracker->disposed,
           tracker->capacity, tracker->unavailable, tracker->inactive,
           tracker->resizing_withheld, tracker->retired_callbacks);
    fflush(stdout);
    free(tracker->trials);
    free(tracker);
}

static struct tracker *open_tracker(SDL_Window *window, struct wl_display *display,
                                    struct wl_surface *surface)
{
    struct tracker *tracker = calloc(1, sizeof(*tracker));
    if (!tracker) {
        return NULL;
    }
    tracker->window = window;
    tracker->display = display;
    tracker->surface = surface;
    tracker->surface_id = wl_proxy_get_id((struct wl_proxy *)surface);
    tracker->generation = 1;
    tracker->queue = wl_display_create_queue(tracker->display);
    struct wl_display *wrapper = tracker->queue ? wl_proxy_create_wrapper(tracker->display) : NULL;
    if (!wrapper) {
        ml_feedback_close(tracker);
        return NULL;
    }
    wl_proxy_set_queue((struct wl_proxy *)wrapper, tracker->queue);
    tracker->registry = wl_display_get_registry(wrapper);
    wl_proxy_wrapper_destroy(wrapper);
    if (!tracker->registry) {
        ml_feedback_close(tracker);
        return NULL;
    }
    wl_registry_add_listener(tracker->registry, &registry_listener, tracker);
    return tracker;
}

struct tracker *ml_feedback_open(void *window, int reset_on_suspend)
{
    // Both stay unset on every other video driver.
    SDL_PropertiesID properties = SDL_GetWindowProperties(window);
    struct wl_display *display =
        SDL_GetPointerProperty(properties, SDL_PROP_WINDOW_WAYLAND_DISPLAY_POINTER, NULL);
    struct wl_surface *surface =
        SDL_GetPointerProperty(properties, SDL_PROP_WINDOW_WAYLAND_SURFACE_POINTER, NULL);
    if (!display || !surface) {
        return NULL;
    }
    struct tracker *t = open_tracker(window, display, surface);
    if (t) t->reset_on_suspend = reset_on_suspend;
    return t;
}

uint64_t ml_feedback_replacement_source(struct tracker *tracker, void **display)
{
    if (!observe_window(tracker) || tracker->settling || !tracker->clock_known || !tracker->presented ||
        wl_display_get_error(tracker->display)) {
        return 0;
    }
    *display = tracker->display;
    return tracker->generation;
}

// Only an explicitly owned replacement on the original SDL display can
// continue a retired diagnostic tracker. Never transfer queues or proxies.
struct tracker *ml_feedback_rebind(void *window, void *display, uint64_t generation)
{
    if (!display || !generation || generation == UINT64_MAX) return NULL;
    struct tracker *t = ml_feedback_open(window, 0);
    if (!t) return NULL;
    if (t->display != display) {
        ml_feedback_close(t);
        return NULL;
    }
    t->generation = generation + 1;
    t->log_frames = 1;
    printf("[wayland] owned replacement tracker opened generation=%" PRIu64 "\n", t->generation);
    fflush(stdout);
    return t;
}

int ml_feedback_enable_logging(struct tracker *t)
{
    // Registry discovery is asynchronous. A new Wayland tracker can still
    // be waiting for wp_presentation and its clock when logging is enabled.
    if (!t || t->x11.policy || t->suspended) return 0;
    t->log_frames = 1;
    return 1;
}

void ml_feedback_suspend(struct tracker *tracker)
{
    if (tracker->x11.policy) {
        x11_reset(&tracker->x11);
        return;
    }
    tracker->previous_ns = 0;
    if (tracker->reset_on_suspend || tracker->scheduled) {
        dispose_pending(tracker);
        reset_policy(tracker);
        tracker->flips = (M7FixedHistory){0};
        tracker->swap_delay_us = 0;
        tracker->have_offset = 0;
        tracker->output = 0;
        return;
    }
    if ((tracker->requested || ml_feedback_diagnostic(tracker)) && !tracker->suspended) {
        suspend_tracker(tracker);
        printf("[wayland] surface transition; further correlation suspended\n");
    }
}

static int queue_full(const struct tracker *t)
{
    // ULLM allows one presentation in flight and none queued behind it.
    // Timed FIFO controls the deadline, never the admission depth.
    return t->outstanding != 0;
}

// The whole-frame viewer already pumps SDL once per input pass. A second
// controller/window update in the presentation gate can block a ready flip.
// Cooperate with other readers (including WSI) and leave their events queued.
static void wait_for_flip(struct tracker *t, SdlTiming *timing, uint64_t deadline)
{
    struct pollfd fd = { .fd = wl_display_get_fd(t->display) };
    for (;;) {
        ml_feedback_poll_stats(t, timing);
        if (t->suspended || !queue_full(t)) return;
        uint64_t now = ml_frame_clock();
        if (now >= deadline) return;
        if (wl_display_prepare_read_queue(t->display, t->queue) < 0) {
            if (errno == EAGAIN) continue; // another reader queued feedback
            break;
        }
        fd.events = POLLIN;
        if (wl_display_flush(t->display) < 0) {
            if (errno != EAGAIN) {
                wl_display_cancel_read(t->display);
                break;
            }
            fd.events |= POLLOUT;
        }
        // No periodic input work here. Wake on traffic or the gate deadline.
        int result = poll(&fd, 1, (int)((deadline-now+999)/1000));
        if (result > 0 && (fd.revents & POLLIN)) {
            if (wl_display_read_events(t->display) < 0) break;
        } else {
            int interrupted = result < 0 && errno == EINTR;
            wl_display_cancel_read(t->display);
            if ((result < 0 && !interrupted) ||
                (result > 0 && (fd.revents & (POLLERR | POLLHUP | POLLNVAL)))) break;
        }
    }
    suspend_tracker(t);
}

static void pump_until(struct tracker *t, SdlTiming *timing, uint64_t deadline, int startup)
{
    struct pollfd fd = { .fd = wl_display_get_fd(t->display), .events = POLLIN };
    for (;;) {
        SDL_PumpEvents();
        ml_feedback_poll_stats(t, timing);
        if (t->suspended || (startup ? t->clock_known : !t->pending_id)) break;
        uint64_t now = ml_frame_clock();
        if (now >= deadline) break;
        wl_display_flush(t->display);
        if (poll(&fd, 1, deadline-now > 2000 ? 2 : 1) < 0) break;
    }
}

static void trace_config(struct tracker *t, const char *source, int fps, int hz, int pacing, const int32_t *vrr)
{
    const char *trace = getenv("SOOKI_FRAME_TIMING");
    t->trace_slots = trace && !strcmp(trace, "1");
    if (t->trace_slots)
        fprintf(stderr, "[pace-v1] 0 %s %d %d %d %d %d %d %d %d %d %" PRIu64 "\n",
                source, fps, hz, !!pacing, vrr[0], vrr[1], vrr[2], vrr[3], vrr[4], vrr[5],
                t->schedule.reserve);
}

static void configure_fifo(struct tracker *t, int fps, int hz, const int32_t *vrr)
{
    t->flip_tolerance = vrr[4];
    t->goal_bp = vrr[2];
    t->history_seconds = vrr[3];
    // Only legacy helpers require a quarter to four frames. For example
    // 4 ms at 60 FPS is 240 thousandths, still valid on timed slots.
    const int legacy = vrr[1] > 4000 ? 4000 : vrr[1] < 250 ? 250 : vrr[1];
    t->schedule.reserve = m7_whole_reserve(fps, hz, legacy);
    t->fifo_hold = m7_fifo_hold(fps, hz, legacy);
    t->fifo_extra = m7_fifo_extra(fps, hz, legacy);
    t->fifo_limit = m7_fifo_limit(fps, hz, vrr[1]);
    if (t->fifo_hold) t->fifo_allowance = 1000ULL*vrr[1]/fps;
}

int ml_feedback_schedule(struct tracker *t, int hz, int fps, int ullm, int pacing,
                         const int32_t *vrr, int fixed_budget, void *stack, const M7PacingV1 *table)
{
    if (!t || !t->window || hz < 20 || hz > 1000) return 0;
    pump_until(t, NULL, ml_frame_clock()+100000, 1);
    if (!t->clock_known || t->suspended) return 0;
    t->refresh_us = 1000000/hz;
    t->period_ns = 1000000000u/(fps > 0 && fps < hz ? fps : hz);
    t->scheduled = ullm;
    if (SDL_GetWindowFlags(t->window) & SDL_WINDOW_OPENGL)
        t->flush_gpu = (void (*)(void))SDL_GL_GetProcAddress("glFlush");
    int adaptive = vrr[0] && fps < hz;
    if (stack && m7_pacing_compatible(table)) {
        t->pacing_stack = stack;
        t->api = table;
        t->policy = table->open(fps, hz, adaptive, ullm, 1,
            (pacing ? M7_FIXED_PACING : 0) | (ullm ? M7_FIXED_ONE_PENDING : 0) |
            (fixed_budget ? M7_FIXED_BUFFER_TIME : 0), vrr);
    }
    t->adaptive = t->policy && adaptive;
    // Only the SDK broker can retain a commit's interval across the next
    // plan. Native pacing providers keep their immediate callback contract.
    t->last_interval = NULL;
    if (stack && t->adaptive && m7_pacing_has_intended_interval(t->api))
        t->last_interval = (uint64_t (*)(Policy *))ml_pacing_lookup(stack, "m7_vrr_last_interval_v1");
    if (t->adaptive) {
        t->hud_tolerance = vrr[4] ? (unsigned)vrr[4] : 500;
        t->smooth_timing = !!vrr[5];
    }
    if (!t->policy && !ullm) return 0;
    if (t->adaptive && ullm && (SDL_GetWindowFlags(t->window) & SDL_WINDOW_VULKAN) &&
        vrr[4] >= 250 && vrr[4] <= 2000) {
        configure_fifo(t, fps, hz, vrr);
        trace_config(t, "wayland", fps, hz, pacing, vrr);
    }
    // Vulkan WSI owns the surface's commit timer (Mesa creates one at
    // swapchain setup). Requesting a second timer is a fatal Wayland error.
    // Keep the same CPU release deadline and presentation feedback gate.
    if (t->adaptive && ullm && t->manager && !(SDL_GetWindowFlags(t->window) & SDL_WINDOW_VULKAN))
        t->timer = wp_commit_timing_manager_v1_get_timer(t->manager, t->surface);
    fprintf(stderr, "[pacing] Wayland %d Hz, %d FPS, policy=%s, one-pending=%d, commit timer=%d\n",
            hz, fps, t->adaptive ? "adaptive" : "fixed", ullm, !!t->timer);
    return t->adaptive ? 2 : 1;
}

int ml_feedback_repair_needed(struct tracker *t)
{
    return !t->adaptive || !t->scheduled || !m7_pacing_has_comparison(t->api) ||
           t->api->repair_needed(t->policy);
}

void ml_feedback_gpu_service(struct tracker *t, uint64_t decode, uint64_t draw, uint64_t projection, uint64_t now)
{
    // The repair clock starts at assembly. Budget ordinary GPU work
    // separately from the jitter allowance, without learning projections,
    // admission waits or slow outliers as mandatory service.
    if (t->fifo_playout && !t->suspended && t->fifo_hold < M7_REPAIR_AGE_US &&
        decode && draw && decode < M7_REPAIR_AGE_US && draw < M7_REPAIR_AGE_US-decode) {
        t->service_samples[t->service_cursor] = (int32_t)(decode+draw);
        t->service_cursor = (t->service_cursor+1) % M7_READY_SAMPLES;
        if (t->service_count < M7_READY_SAMPLES) ++t->service_count;
        if (!(t->service_cursor % 16)) {
            int32_t costs[M7_READY_SAMPLES];
            memcpy(costs, t->service_samples, t->service_count*sizeof(*costs));
            qsort(costs, t->service_count, sizeof(*costs), m7_ready_order);
            t->normal_service = costs[t->service_count/20];
        }
    }
    if (t->swap_mode && projection) {
        t->swap_gpu_us += projection;
        ++t->swap_gpu_samples;
    }
    if (t->policy && !t->suspended && m7_pacing_has_recovery(t->api)) {
        t->api->gpu_service(t->policy, decode, draw, now);
        TRACE_PACE(t, "gpu %" PRIu64 " %" PRIu64 " %" PRIu64, decode, draw, now);
    }
}

uint64_t ml_feedback_queue_horizon(struct tracker *t)
{
    if (!t->policy || t->suspended || !m7_pacing_has_recovery(t->api)) return 0;
    const uint64_t now = ml_frame_clock();
    uint64_t horizon = t->api->queue_horizon(t->policy, now);
    // Protect contiguous originals during a real hold only while feedback
    // is fresh. One pending commit lets decode overlap the previous flip.
    // Legacy deep FIFO can have three pending commits.
    if (t->predictive_playout && t->control.flip && now >= t->control.flip &&
        now-t->control.flip < M7_VRR_FEEDBACK_STALE_US) {
        const int slots = t->trials && t->trials->slots;
        const uint64_t offset = slots ? t->fifo.age : t->fifo_limit;
        const uint64_t overlap = slots ? t->refresh_us : 3ULL*t->refresh_us;
        uint64_t queued = offset > overlap ? offset-overlap : 0;
        if (queued > M7_REPAIR_AGE_US) queued = M7_REPAIR_AGE_US;
        if (queued > horizon) horizon = queued;
    }
    return horizon;
}

uint64_t ml_feedback_plan(struct tracker *t, const M7FrameMeta *meta, uint64_t decoded,
                          uint64_t start, uint64_t target, uint32_t period, uint32_t phase, int repaired,
                          uint64_t overlap)
{
    if (t->x11.policy)
        return x11_plan(&t->x11, meta, decoded, start, target, period, phase, repaired);
    if (!t->policy) return t->scheduled ? 0 : target;
    uint64_t now = ml_frame_clock();
    M7RepairScheduleV1 proposal = {decoded, t->refresh_us, period, target};
    t->hud_receive = repaired ? 0 : meta->receive_us;
    t->hud_motion = (M7Motion){meta->tags[0], meta->tags[1], meta->tags[3],
                               meta->tags[2] && !meta->lost_packets};
    t->target = m7_plan_repair(t->api,t->policy,meta,decoded,now,&t->latch,
                                repaired,phase,t->refresh_us,&proposal);
    t->api->prepared(t->policy,start,now);
    if (t->target > now + M7_VRR_QUEUE_HORIZON_US) t->target = 0;
    // Never let an old decode acquire another full interval of presentation
    // delay. Keep the provider's RTP target for frames inside the age budget.
    if (t->scheduled && meta->receive_us && meta->receive_us <= now &&
        t->target > meta->receive_us + M7_REPAIR_AGE_US)
        t->target = meta->receive_us + M7_REPAIR_AGE_US;
    t->next = (M7FlipSlot){0};
    if (t->swap_mode || t->adaptive_playout) {
        if (t->trials && t->trials->slots)
            m7_trials_slot(t->trials,meta->tags[0],t->api->timed_slot(t->policy),t->target);
        t->trace_plan = t->target;
        t->trace_prepared = now;
        t->rtp_valid = !!meta->tags[2];
        t->schedule.next = t->hud_motion;
        t->schedule.receive = meta->receive_us;
        t->schedule.assembled = meta->reassembled_us;
        t->decode_start = meta->decode_submit_us;
    }
    if (t->flip_tolerance && proposal.source_period_us && t->target == target)
        t->next = m7_flip_plan(meta, start, target, proposal.source_period_us,
                               repaired ? phase : meta->tags[1], t->refresh_us, overlap);
    TRACE_PACE(t, "plan %u %u %u %u %" PRIu64 " %" PRIu64 " %" PRIu64 " %u"
               " %" PRIu64 " %" PRIu64 " %" PRIu64 " %" PRIu64,
               meta->tags[0], meta->tags[1], meta->tags[2], meta->tags[3],
               meta->receive_us, meta->reassembled_us, meta->decode_submit_us, meta->lost_packets,
               decoded, start, now, t->target);
    return t->target;
}

static uint64_t predictive_target(const struct tracker *t, M7AdaptiveFifo *clock,
    M7FifoControl *control, const M7WholeTiming *source, uint64_t now, uint64_t header)
{
    const M7FifoWindow w = {t->projection, t->fifo_limit, header,
                            t->refresh_us, t->flip_tolerance, t->goal_bp, M7_REPAIR_AGE_US+t->fifo_extra};
    if (t->trials)
        return m7_trials_plan(t->trials, clock, control, source, &w, now);
    return t->predictive_playout(clock, control, source, &w, now);
}

// Preview on the presentation worker. No feedback, age or projection
// state can be consumed by a decision to wait for a header.
static uint64_t ml_feedback_lookahead(const struct tracker *t, uint64_t now)
{
    if (!t->predictive_playout || (t->trials && t->trials->slots) ||
        t->suspended || !t->schedule.next.valid ||
        t->projection.deadline) return 0;
    M7AdaptiveFifo clock = t->fifo;
    M7FifoControl control = t->control;
    uint64_t due = predictive_target(t, &clock, &control, &t->schedule, now, 0);
    return m7_fifo_lookahead(t->schedule.receive, due, now, t->refresh_us);
}

uint64_t ml_feedback_fifo_interval(const struct tracker *t)
{
    return t->predictive_playout && !t->suspended ? t->fifo.interval : 0;
}

// Evaluate the actual next deadline, including any packet-age clipping,
// without consuming the cursor, reserve or rounding carry before the gate.
uint64_t ml_feedback_pair_target(const struct tracker *t, const M7FrameMeta *meta,
                                 uint64_t now, uint64_t *earliest)
{
    if (!t->buffered_playout || t->suspended || !t->refresh_us ||
        !t->schedule.sent.valid || !meta->tags[2] || meta->lost_packets ||
        t->schedule.sent.seq + 1 != meta->tags[0] ||
        t->schedule.sent.hdr != meta->tags[3] || !t->fifo_clock.cursor.deadline)
        return 0;
    M7FifoClock clock = t->fifo_clock;
    M7FifoBuffer buffer = t->buffer;
    M7WholeTiming source = t->schedule;
    source.next = (M7Motion){meta->tags[0], meta->tags[1], meta->tags[3], 1};
    source.receive = meta->receive_us;
    source.assembled = meta->reassembled_us;
    *earliest = clock.cursor.deadline + buffer.offset + t->refresh_us;
    if (t->adaptive_playout) {
        M7AdaptiveFifo preview = t->fifo;
        if (t->projection.deadline) return 0; // Pair interpolation needs adjacent originals.
        if (t->predictive_playout) {
            M7FifoControl control = t->control;
            return predictive_target(t, &preview, &control, &source, now, 0);
        }
        return m7_adaptive_schedule(t->adaptive_playout, &preview, t->projection, &source, now,
                                    M7_REPAIR_AGE_US+t->fifo_extra, t->refresh_us, t->flip_tolerance);
    }
    return t->buffered_playout(&clock, &buffer, &source, now, t->fifo_hold, t->fifo_extra,
                               t->refresh_us, t->flip_tolerance);
}

// The original hold already includes CPU submission lead. Replace that
// component with measured service and compositor lead. Move the RTP cursor
// with the limit, otherwise its earliest-arrival filter erases the increase.
static uint64_t fifo_service_hold(struct tracker *t)
{
    if (!t->normal_service || t->fifo_hold >= M7_REPAIR_AGE_US) return t->fifo_hold;
    unsigned submit = m7_vrr_submission_lead_us(t->refresh_us);
    unsigned lead = t->ready.calibrated;
    uint64_t goal = t->normal_service + (lead > submit ? lead-submit : 0);
    if (goal > M7_REPAIR_AGE_US-t->fifo_hold) goal = M7_REPAIR_AGE_US-t->fifo_hold;
    uint64_t step = t->flip_tolerance/4;
    uint64_t prior = t->service_offset;
    if (goal > prior+step) goal = prior+step;
    if (prior > goal+step) goal = prior-step;
    if (t->fifo_clock.cursor.deadline)
        t->fifo_clock.cursor.deadline += goal-prior;
    t->service_offset = goal;
    return t->fifo_hold+goal;
}

uint64_t ml_feedback_release(struct tracker *t, uint64_t target, uint64_t now, uint64_t lead,
                             uint64_t earliest, uint64_t minimum)
{
    t->trace_gate = now;
    if (t->adaptive_playout && !t->suspended) {
        M7WholeTiming source = t->schedule;
        source.next.valid = t->rtp_valid;
        if (t->predictive_playout)
            t->target = predictive_target(t, &t->fifo, &t->control, &source, now, t->job.header);
        else
            t->target = m7_adaptive_schedule(t->adaptive_playout, &t->fifo, t->projection, &source,
                now, M7_REPAIR_AGE_US+t->fifo_extra, t->refresh_us, t->flip_tolerance);
        t->projection = (M7ProjectionSlot){0};
        // Previews and replacement admission follow the unshifted original.
        t->fifo_clock.cursor.deadline = t->fifo.deadline;
        uint64_t advance = (t->job.advance_ticks*100ULL+4)/9;
        if (t->swap_mode && t->target > advance) t->target -= advance;
        return t->target;
    }
    if (t->swap_mode && !t->suspended) {
        t->target = target;
        if (t->fifo_playout) {
            // A successfully decoded frame can have damaged pixel blocks
            // and a valid RTP header. Keep its presentation slot. Do not
            // use those pixels for motion prediction or cadence scoring.
            M7WholeTiming source = t->schedule;
            source.next.valid = t->rtp_valid;
            if (t->buffered_playout) {
                t->target = t->buffered_playout(&t->fifo_clock, &t->buffer, &source, now,
                    t->fifo_hold, t->fifo_extra, t->refresh_us, t->flip_tolerance);
                // The decoded planes and FIFO source cursor always retain
                // the original timestamp. Only this image moves earlier.
                uint64_t advance = (t->job.advance_ticks * 100ULL + 4) / 9;
                if (t->target > advance) t->target -= advance;
            } else
                t->target = t->fifo_playout(&t->fifo_clock, &source, now, fifo_service_hold(t));
        } else if (t->playout)
            t->target = t->playout(&t->cursor, &t->schedule, now);
        else if (t->deadline)
            t->target = t->deadline(&t->schedule, M7_SLOT_REAL, target, now, minimum,
                                    t->refresh_us, t->flip_tolerance);
        else if (t->schedule.reserve)
            t->target = m7_whole_target(&t->schedule, target, now, minimum, t->flip_tolerance);
        else if (minimum > target && minimum <= now+M7_REPAIR_AGE_US)
            t->target = minimum;
        TRACE_PACE(t, "release %" PRIu64 " %" PRIu64 " %" PRIu64, now, minimum, t->target);
        return t->target;
    }
    // Only an accepted FSR cadence has a slot to adjust here. Otherwise
    // the gate admits the provider deadline unchanged, including on FIFO.
    // Feedback may have arrived during preparation or in the gate itself.
    if (!t->next.period || t->suspended || t->pending_id || !t->visible_id ||
        t->visible_id != t->sync.last.id || target != t->next.plan) return target;
    if (earliest <= target) t->next.earliest = earliest;
    t->target = t->next.target = m7_flip_target(&t->sync, &t->next, now, lead,
                                                t->refresh_us, t->flip_tolerance);
    return t->target;
}

void ml_feedback_commit(struct tracker *t, uint64_t id, uint64_t submit, uint64_t ready)
{
    if (t->x11.policy) {
        x11_commit(&t->x11, id, submit);
        return;
    }
#ifdef M7_SESSION_HOOKS
    extern void m7_presentation(uint64_t, uint64_t, uint64_t, unsigned, unsigned, unsigned);
    m7_presentation(id, submit, 0, 3, 0, 0);
#endif
    if (t->trace_commit) {
        m7_fsr_log("[fsr-v1] id=%" PRIu64 " prepared=%" PRIu64 " plan=%" PRIu64
                " gate_exit=%" PRIu64 " ready_est=%" PRIu64 " display_lead=%u"
                " fifo_base=%" PRIu64 " fifo_extra=%" PRIu64 " outstanding=%u"
                " fifo_age=%" PRIu64 " smooth_vrr=%u\n",
                t->trace_commit, t->trace_prepared, t->trace_plan, t->trace_gate, ready,
                t->swap_mode && !t->adaptive_playout ? t->ready.lead : t->ready.calibrated,
                t->fifo_clock.cursor.deadline, t->buffer.offset, t->outstanding,
                t->fifo.age, t->smooth_timing);
        t->trace_commit = 0;
    }
    if (t->flip_tolerance) {
        t->sent = t->next;
        if (t->swap_mode) {
            M7WholeTiming *s = &t->schedule;
            uint64_t handoff = t->target > submit ? t->target : submit;
            // DeadlineSwap uses the same forecast for a possible replacement.
            // Only the next anchor moves; keep the original submit and target
            // for the handoff score, timing feedback and latency statistics.
            if (ready > handoff && ready - handoff <= M7_REPAIR_AGE_US) handoff = ready;
            s->period = s->handoff && handoff > s->handoff && s->sent.valid &&
                s->next.valid && s->next.seq == s->sent.seq + 1 && s->sent.hdr == s->next.hdr
                ? handoff - s->handoff : 0;
            s->sent = s->next;
            s->handoff = handoff;
            s->clock.phase = 0;
        }
        t->sent.id = id;
        t->sent.submit = submit;
        if (t->swap_mode || t->adaptive_playout) t->sent.target = t->target;
        if (t->playout) {
            for (unsigned i = 0; i < MAX_PENDING; ++i) {
                struct feedback *f = &t->pending[i];
                if (f->proxy && f->order == t->requested && f->frame == id) {
                    f->sent = t->sent;
                    f->motion = t->schedule.sent;
                    f->motion.rtp -= t->job.advance_ticks;
                    f->retimed = t->job.advance_ticks != 0;
                    m7_trials_submit(t->trials, id, &t->schedule, t->job.header,
                                     t->fifo.deadline, f->retimed ? 0 : t->decode_start, submit, t->fifo.age);
                    if (t->target > submit || t->buffered_playout || t->adaptive_playout)
                        t->ready.pending[id % M7_READY_PENDING] =
                            (M7ReadySample){.id=id, .target=t->target > submit ? t->target : 0,
                                            .base=t->fifo_clock.cursor.deadline,
                                            .receive=t->schedule.receive, .age=t->fifo.age,
                                            .decode_start=f->retimed ? 0 : t->decode_start};
                    break;
                }
            }
        }
        if (!t->sent.period || t->pending_id != id) t->sync = (M7FlipSync){0};
    }
    // Resolve at the first matching display or before the next commit,
    // whichever comes first. Keep older handoffs available for late flips.
    if (t->last_interval && t->hud_committed) {
        struct hud_packet *previous = &t->hud_packets[t->hud_committed%HUD_N];
        previous->intended = t->last_interval(t->policy);
    }
    struct hud_packet *packet = &t->hud_packets[id%HUD_N];
    *packet = (struct hud_packet){.motion=t->hud_motion,.previous=t->hud_committed,
        .id=id, .receive=t->hud_receive, .target=t->target > submit ? t->target : 0};
    t->hud_committed = id;
    t->hud_receive = 0;
    m7_fixed_submit(&t->flips,id,id,0,submit,0);
    if (!t->report_at) t->report_at = submit;
    if (submit-t->report_at >= 5000000) {
        M7StreamStats s;
        ml_stats_read(submit, &s);
        fprintf(stderr, "[pacing] %.1f displayed/s, peak_pending=%u waits=%" PRIu64 " timed=%" PRIu64
                " discarded=%" PRIu64 " timeouts=%" PRIu64 " decode=%.2fms queue=%.2fms render=%.2fms\n",
                (t->presented-t->report_frames)*1000000./(submit-t->report_at), t->high_water, t->waits,
                t->timed, t->discarded, t->timeouts, s.decode_samples ? s.decode_us/(1000.*s.decode_samples) : 0,
                s.decode_samples ? s.decode_queue_us/(1000.*s.decode_samples) : 0,
                s.rendered ? s.render_us/(1000.*s.rendered) : 0);
        if (t->adaptive && t->scheduled) {
            M7PolicyStats hud;
            int32_t flip = -1;
            M7RepaintStats repaint = {0};
            ml_feedback_snapshot(t,submit,&hud,&flip,&repaint,NULL);
            m7_log_pacing_stats(t->api, t->policy, hud, t->swap_mode || ml_stats_repaint().submitted != 0);
            TRACE_PACE(t, "score %" PRIu64 " %" PRIu64 " %" PRIu64 " %" PRIu64,
                       submit, hud.quality_ppm, hud.evaluated_us, hud.tolerance_us);
        }
        if (t->trials) {
            const M7FifoTrials *trials = t->trials;
            const M7FifoLatency *delay = &trials->run.latency;
            fprintf(stderr, "[pacing] FIFO observed misses=%u/%u, goal met=%d,"
                    " estimated added p95=%u/%" PRIu64 " us over %u originals\n",
                    trials->run.misses, trials->run.observed, m7_trials_met(trials),
                    m7_delay_p95(delay), trials->allowance, delay->count);
        }
        if (t->adaptive_playout)
            fprintf(stderr, "[pacing] FIFO adaptive age=%" PRIu64 " us, ceiling=%" PRIu64
                    " us, compositor=%u us, pressure=%u/%u\n", t->fifo.age,
                    t->predictive_playout ? t->fifo_limit : M7_REPAIR_AGE_US+t->fifo_extra,
                    t->ready.calibrated, t->control.pressure, M7_FIFO_PRESSURE_MAX);
        log_swaps(t);
        if (t->stats.pairs) {
            M7FlipStats *m = &t->stats;
            double n = m->pairs;
            fprintf(stderr, "[cadence] matched=%u adjusted=%u max_adjust_us=%" PRIu64
                " mean abs us vs slot: source=%.0f motion=%.0f"
                " target=%.0f submit=%.0f flip=%.0f; flip-motion=%.0f over1ms=%u"
                " tolerance_us=%u over_tolerance=%u\n",
                m->pairs, m->adjusted, m->max_adjustment, m->source/n, m->motion/n, m->target/n,
                m->submit/n, m->flip/n, m->mismatch/n, m->motion_over_1ms,
                t->flip_tolerance, m->over_tolerance);
            *m = (M7FlipStats){0};
        }
        t->report_frames = t->presented;
        t->report_at = submit;
    }
    if (t->policy) {
        t->api->commit(t->policy, id, submit, 1, t->latch, t->target > submit ? t->target : submit);
        if (t->adaptive && !t->last_interval && m7_pacing_has_intended_interval(t->api))
            packet->intended = t->api->intended_interval(t->policy);
        TRACE_PACE(t, "commit %" PRIu64 " %" PRIu64 " %" PRIu64 " %" PRIu64, id, submit, t->target, ready);
    }
}

static int32_t hud_buffer_us(const struct tracker *t, uint64_t now)
{
    // The one-pending gate can delay both decode and submission. Starting
    // at the observed submit would hide that part of a standing buffer.
    // Use the same matched originals and readiness model as the P95 gate.
    if (t->trials && t->trials->allowance) {
        const M7FifoLatency *w = &t->trials->run.latency;
        if (!w->count || now < w->last || now-w->last >= M7_VRR_FEEDBACK_STALE_US) return -1;
        return (int32_t)w->delays[(w->count-1)/2];
    }
    // Older providers only have completion and submission timestamps.
    // Keep separate paced and immediate refresh floors for that estimate.
    if (!t->refresh_us || !t->ready.min_tail) return -1;
    // Late presentation is never a request for extra delay. An early flip
    // can reflect a stable offset from the compositor's deadline.
    const unsigned early = t->ready.min_phase < 0 ? (unsigned)-t->ready.min_phase : 0;
    unsigned lead = t->ready.min_tail + early;
    // If every frame was held, even the shortest observed GPU-to-flip
    // interval includes that hold. Use the FIFO model's compositor bound.
    const unsigned cap = m7_fifo_lead_cap(t->refresh_us);
    if (lead > cap) lead = cap;
    const unsigned tail = lead > early ? lead-early : 0;
    uint64_t immediate = 0, paced = 0, last = 0;
    int64_t delays[HUD_RECENT];
    unsigned n = 0;
    for (unsigned j=0; j<t->hud_count; ++j) {
        const struct hud_flip *e = &t->hud_flips[(t->hud_next+HUD_RECENT-t->hud_count+j)%HUD_RECENT];
        if (e->at > now || now-e->at >= 5000000) continue;
        if (!e->submit || !e->gpu || e->gpu > e->at || e->gpu < e->at-e->packet) {
            // Replacements and missing evidence occupy a slot on both clocks.
            immediate = paced = e->at;
            continue;
        }
        const uint64_t submitted = e->at-e->submit;
        const uint64_t ready = (e->gpu > submitted ? e->gpu : submitted) + tail;
        const uint64_t due = e->target > early ? e->target-early : 0;
        immediate = immediate ? immediate+t->refresh_us : ready;
        if (immediate < ready) immediate = ready;
        if (immediate > e->at) immediate = e->at;
        paced = paced ? paced+t->refresh_us : immediate;
        if (paced < immediate) paced = immediate;
        if (paced < due) paced = due;
        if (paced > e->at) paced = e->at;
        delays[n++] = paced-immediate;
        last = e->at;
    }
    return last && now-last < M7_VRR_FEEDBACK_STALE_US ? m7_quantiles(delays,n).median_us : -1;
}

M7DisplayHud ml_feedback_display_hud(void *tracker, uint64_t now)
{
    const struct tracker *t = tracker;
    M7DisplayHud out = {0};
    if (!t || (!t->adaptive && !t->trials)) return out;
    const M7FifoTrials *trials = t->trials;
    out.smooth = t->smooth_timing;
    out.timed = t->playout != NULL || trials != NULL;
    out.buffer_us = -1;
    if (trials) out.limit_us = trials->window.limit;
    if (t->suspended) return out;
    const uint64_t last = trials ? trials->run.flip : t->hud_last;
    if (trials) out.age_us = t->fifo.age;
    if (!last || now < last || now-last >= M7_VRR_FEEDBACK_STALE_US) return out;
    if (out.timed) out.buffer_us = hud_buffer_us(t,now);

    // Correlate both medians to the same confirmed originals on either path.
    int64_t packet[HUD_RECENT], submit[HUD_RECENT];
    unsigned n = 0;
    if (trials) {
        M7PacingScore recent = {0};
        if (m7_trials_window(trials,now,5000000,&recent,&out.severity)) {
            out.recent = (unsigned)recent.eligible;
            out.missed = (unsigned)recent.failed;
        }
    } else {
        for (unsigned j=0; j<t->hud_count; ++j) {
            const struct hud_flip *e = &t->hud_flips[(t->hud_next+HUD_RECENT-1-j)%HUD_RECENT];
            if (e->at > now || now-e->at >= 5000000) break;
            if (!e->intended) continue;
            m7_add_severity(&out.severity,m7_severity(e->interval,e->intended,t->hud_tolerance));
            ++out.recent;
            out.missed += m7_interval_miss(e->interval,e->intended,t->hud_tolerance);
        }
    }
    const unsigned count = trials ? trials->run.size : t->hud_count;
    for (unsigned j=0; j<count && j<HUD_RECENT; ++j) {
        struct hud_flip sample;
        if (trials) {
            const unsigned i = (trials->run.head+count-1-j)%trials->capacity;
            const M7TrialEvent *e = &trials->events[i];
            sample = (struct hud_flip){.at=e->time,.packet=e->packet_to_flip,
                                       .submit=e->submit_to_flip};
        } else sample = t->hud_flips[(t->hud_next+HUD_RECENT-1-j)%HUD_RECENT];
        if (sample.at > now || now-sample.at >= 5000000) break;
        if (sample.packet) {
            packet[n] = sample.packet;
            submit[n++] = sample.submit;
        }
    }
    if (n) {
        out.packet_median_us = m7_quantiles(packet,n).median_us;
        out.submit_median_us = m7_quantiles(submit,n).median_us;
    }
    return out;
}

int ml_feedback_snapshot(void *tracker, uint64_t now, M7PolicyStats *stats, int32_t *flip,
                         M7RepaintStats *repaint, M7PacingScore *score) {
    struct tracker *t = tracker;
    if (score) *score = (M7PacingScore){0};
    if (t && t->x11.policy) {
        x11_snapshot(&t->x11, now, stats, repaint, score);
        return 0;
    }
    if (!t || !t->policy) return 0;
    t->api->snapshot(t->policy,now,stats,NULL,0);
    if (t->adaptive && !t->playout && !t->trials) m7_pacing_effective_plan(t->api,t->policy,stats);
    if (score && t->adaptive) m7_pacing_score(t->api, t->policy, now, score);
    if (t->trials) {
        // FIFO observes all confirmed motion steps, including projections.
        M7PacingScore measured = {0};
        M7Severity severity = {0};
        if (t->suspended || !m7_trials_window(t->trials,now,t->trials->duration,&measured,&severity))
            measured = (M7PacingScore){.window_us=t->trials->duration,.display=1};
        m7_publish_score(stats,&measured,severity);
        if (score) *score = measured;
    }
    if (repaint->submitted && m7_pacing_has_repaint_stats(t->api))
        t->api->repaint_stats(t->policy,repaint);
    if (t->adaptive && t->scheduled) *flip = m7_vrr_submit_to_flip(&t->flips,now);
    return t->scheduled && !t->adaptive;
}

uint64_t ml_feedback_visible(struct tracker *t, uint64_t id)
{
    if (!t->adaptive || !t->scheduled || t->pending_id || t->suspended ||
        t->visible_id != id || !t->window ||
        (SDL_GetWindowFlags(t->window) & (SDL_WINDOW_HIDDEN | SDL_WINDOW_MINIMIZED)))
        return 0;
    return t->visible_us;
}

int ml_feedback_buffered(const struct tracker *t)
{
    return t->buffered_playout != NULL;
}

uint32_t ml_feedback_gap_refresh(const struct tracker *t)
{
    // An extra picture must never wait for the real-frame queue to drain.
    return t->buffered_playout && t->fifo_clock.cursor.deadline && !t->suspended &&
           !queue_full(t) ? t->refresh_us : 0;
}

uint32_t ml_feedback_swap_refresh(struct tracker *t, uint64_t id, uint64_t period)
{
    // Drawing may overlap the last pending flip. Only the surface commit
    // waits for the gate, just as it does for a decoded picture.
    return t->adaptive && t->scheduled && !t->suspended && period >= t->refresh_us &&
           (t->pending_id ? t->pending_id == id : t->visible_id == id) && t->window &&
           !(SDL_GetWindowFlags(t->window) & (SDL_WINDOW_HIDDEN | SDL_WINDOW_MINIMIZED))
           ? t->refresh_us : 0;
}

// The admission cutoff is fixed before drawing. Once the previous flip
// arrives, use its actual time and the ordinary display delay to refine
// just this submission. Do not move the motion target or recovery clock.
uint64_t ml_feedback_swap_release(struct tracker *t, uint64_t handoff, uint64_t target)
{
    if (t->playout) return handoff;
    if (t->deadline)
        return t->deadline(&t->schedule, M7_SLOT_RELEASE, handoff, 0, target,
                           t->refresh_us, t->flip_tolerance);
    const M7WholeClock *c = &t->schedule.clock;
    if (c->samples != M7_WHOLE_WARMUP || !c->previous ||
        target <= c->previous + t->refresh_us + t->flip_tolerance || target <= c->delay)
        return handoff;
    uint64_t release = target - c->delay;
    if (release > handoff + t->flip_tolerance) return handoff + t->flip_tolerance;
    if (release + t->flip_tolerance < handoff) return handoff - t->flip_tolerance;
    return release;
}

void ml_feedback_enable_swaps(struct tracker *t) { t->swap_mode = 1; }

int ml_feedback_core_slots(struct tracker *t)
{
    if (!t->pacing_stack || !t->flip_tolerance || !t->scheduled || !t->adaptive) return 0;
    // The presentation worker is a transport, not a second VRR planner.
    // Only explicit whole-frame FSR needs projection and recovery slots.
    if (t->swap_mode) {
        if (!t->schedule.reserve) return 0;
        t->deadline = (M7DeadlineV1)ml_pacing_lookup(t->pacing_stack, "m7_vrr_deadline_v1");
        if (!t->deadline) return 0;
    }
    t->worker = 1;
    TRACE_PACE(t, "%s", "core_slots");
    return 1;
}

int ml_feedback_enable_playout(struct tracker *t, int images)
{
    if (!t->pacing_stack || !t->worker || t->requested || images < 3) return 0;
    // Current providers supply the same RTP clock for every allowance.
    // Only older providers still need the five-image FIFO fallback.
    t->playout = (M7PlayoutV1)ml_pacing_lookup(t->pacing_stack, "m7_vrr_playout_v1");
    if (t->swap_mode && t->playout && t->fifo_hold)
        t->fifo_playout = (M7PlayoutV2)ml_pacing_lookup(t->pacing_stack, "m7_vrr_playout_v2");
    const int slots = t->fifo_allowance && m7_pacing_has_timed_slot(t->api);
    if (t->playout && (slots || (images >= 5 && (t->fifo_extra || t->fifo_limit)))) {
        if (t->fifo_playout)
            t->buffered_playout = (M7PlayoutV3)ml_pacing_lookup(t->pacing_stack, "m7_vrr_playout_v3");
        if (!t->swap_mode || t->buffered_playout)
            t->adaptive_playout = (M7PlayoutV4)ml_pacing_lookup(t->pacing_stack, "m7_vrr_playout_v4");
        if (t->adaptive_playout && (slots || t->fifo_limit))
            t->predictive_playout = (M7PlayoutV5)ml_pacing_lookup(t->pacing_stack, "m7_vrr_playout_v5");
        if (t->predictive_playout && !t->trials) {
            M7PlayoutV6 advance = (M7PlayoutV6)ml_pacing_lookup(t->pacing_stack, "m7_vrr_playout_v6");
            if (advance && t->smooth_timing) {
                M7PlayoutV6 smooth = (M7PlayoutV6)ml_pacing_lookup(t->pacing_stack, "m7_vrr_playout_v6_smooth");
                if (smooth) advance = smooth;
                else {
                    t->smooth_timing = 0;
                    fprintf(stderr,"[pacing] Older v6 provider only supports standard FIFO timing\n");
                }
            }
            const uint64_t limit = m7_fifo_capacity(t->refresh_us);
            t->trials = m7_trials_open(advance, limit, t->refresh_us,
                                       t->flip_tolerance, t->goal_bp, t->history_seconds);
            if (t->trials) {
                t->fifo_limit = limit;
                if (slots) m7_trials_use_slots(t->trials, t->fifo_allowance);
                else t->trials->allowance = t->fifo_allowance;
            }
        }
        if (slots && !t->trials) t->predictive_playout = NULL;
        if (!t->predictive_playout && !t->fifo_extra) {
            t->adaptive_playout = NULL;
            t->buffered_playout = NULL;
        }
    }
    if (t->trials && t->trials->slots)
        fprintf(stderr, "[pacing] Core VRR timed slots, allowance=%" PRIu64
                " us, ceiling=%" PRIu64 " us, pending limit=1, goal=%u bp, tolerance=%u us\n",
                t->fifo_allowance, t->fifo_limit, t->goal_bp, t->flip_tolerance);
    else if (t->trials)
        fprintf(stderr, "[pacing] Timed FIFO v11, %u candidate ages over %u s, ceiling=%" PRIu64
                " us, pending limit=1, smooth=%u, goal=%u bp, tolerance=%u us\n",
                t->trials->count, t->history_seconds, t->fifo_limit,
                t->smooth_timing, t->goal_bp, t->flip_tolerance);
    else if (t->predictive_playout)
        fprintf(stderr, "[pacing] Predictive timed FIFO, ceiling=%" PRIu64 " us, pending limit=1\n",
                t->fifo_limit);
    else if (t->adaptive_playout)
        fprintf(stderr, "[pacing] Adaptive timed FIFO, ceiling=%" PRIu64 " us, pending limit=1\n",
                M7_REPAIR_AGE_US+t->fifo_extra);
    else if (t->buffered_playout)
        fprintf(stderr, "[pacing] Timed FIFO v8, real frames first, bounded stall recovery, staged motion, pair smoothing, adaptive reserve=%" PRIu64
                " us, pending limit=1\n", t->fifo_extra);
    else if (t->fifo_playout)
        fprintf(stderr, "[pacing] Timed FIFO v3, real frames first, measured GPU readiness, hold limit=%" PRIu64 " us\n",
                t->fifo_hold);
    return t->predictive_playout ? 2 : t->playout != NULL;
}

// Query timestamps come from already-retired rendering slots. Never block
// the draw thread on a new fence or let a replacement set the lead.
void ml_feedback_ready(struct tracker *t, uint64_t id, uint64_t gpu, uint64_t post_decode)
{
    if (!t->playout || !id || !gpu || t->suspended) return;
    struct hud_packet *p = &t->hud_packets[id%HUD_N];
    if (p->id == id && !p->gpu) {
        p->gpu = gpu;
        if (p->displayed) p->displayed->gpu = gpu;
    }
    M7ReadySample *sample = &t->ready.pending[id % M7_READY_PENDING];
    if (sample->id != id || sample->gpu) return;
    if (t->adaptive_playout && sample->base) {
        if (t->predictive_playout)
            m7_fifo_service(&t->control, sample->decode_start, gpu, t->ready.calibrated);
        m7_trials_gpu(t->trials, id, gpu, &t->control, t->ready.min_phase);
        m7_adaptive_observe(&t->fifo, sample->receive, gpu, sample->base, sample->age,
                            t->ready.calibrated ? t->ready.calibrated : t->refresh_us, t->goal_bp);
        sample->base = 0;
    } else if (t->buffered_playout && sample->base) {
        // Even if the original missed its submission deadline, its
        // completion still tells us how much reserve was missing.
        unsigned lead = t->ready.lead ? t->ready.lead : t->refresh_us;
        m7_fifo_observe(&t->buffer, sample->base, gpu, lead);
        sample->base = 0;
    }
    m7_ready_observe(&t->ready, id, gpu, 0, t->refresh_us);
    if (!t->swap_mode && t->policy && m7_pacing_has_timed_ready(t->api) &&
        post_decode && post_decode < gpu) {
        uint64_t now = ml_frame_clock();
        t->api->timed_ready(t->policy, id, gpu-post_decode, gpu, t->ready.calibrated, now);
        TRACE_PACE(t, "ready %" PRIu64 " %" PRIu64 " %" PRIu64 " %u %" PRIu64,
                   id, gpu-post_decode, gpu, t->ready.calibrated, now);
    }
}

uint64_t ml_feedback_ready_lead(const struct tracker *t)
{
    if (!t->fifo_playout || t->suspended) return 0;
    if (t->adaptive_playout) {
        const uint64_t lead = t->ready.calibrated;
        const uint64_t cap = m7_fifo_lead_cap(t->refresh_us);
        return t->predictive_playout && lead > cap ? cap : lead;
    }
    return t->ready.count >= 16 ? t->ready.lead : 0;
}

void ml_feedback_late_receipt(struct tracker *t, uint32_t sequence, uint32_t rtp,
                              uint64_t receive, uint64_t assembled, uint64_t service)
{
    if (t->suspended) return;
    if (t->adaptive_playout) {
        m7_adaptive_receipt(&t->fifo, sequence, rtp, receive, assembled, service,
                            t->ready.calibrated ? t->ready.calibrated : t->refresh_us, t->goal_bp);
    } else if (t->buffered_playout)
        m7_fifo_receipt(&t->fifo_clock, &t->buffer, sequence, rtp, assembled,
                         service, (unsigned)ml_feedback_ready_lead(t));
}

uint64_t ml_feedback_preview(struct tracker *t, uint64_t motion)
{
    if (t->fifo_playout) {
        uint64_t base = t->fifo_clock.cursor.deadline;
        return !t->suspended && base && motion >= t->refresh_us ?
            base + t->buffer.offset + motion : 0;
    }
    if (t->playout)
        return !t->suspended && t->cursor.deadline && motion >= t->refresh_us
            ? t->cursor.deadline + motion : 0;
    return t->deadline && !t->suspended
        ? t->deadline(&t->schedule, M7_SLOT_PREVIEW, 0, 0, motion,
                      t->refresh_us, t->flip_tolerance) : 0;
}

M7DisplayPacing ml_feedback_display_pacing(void *tracker)
{
    const struct tracker *t = tracker;
    if (!t || !t->swap_mode) return (M7DisplayPacing){0};
    const M7WholeCadence *c = &t->whole;
    return (M7DisplayPacing){t->swaps, t->presented, c->ordinary + c->to_swap + c->recovery,
                             c->evaluated_us, t->retimed, m7_whole_misses(c),
                             t->trials ? 11u : t->predictive_playout ? 10u : t->adaptive_playout ? 9u :
                             t->buffered_playout ? 8u : t->fifo_playout ? 3u : 0u,
                             c->to_swap, c->phase_misses};
}

void ml_feedback_gate(struct tracker *t, SdlTiming *timing)
{
    if (!t->scheduled || t->suspended) return;
    // Preparation overlaps the previous scanout. Flush commands to the GPU
    // before waiting, but keep the next surface commit on this side of the gate.
    if (t->flush_gpu) t->flush_gpu();
    if (t->playout) ml_feedback_poll_stats(t, timing);
    if (!queue_full(t)) return;
    ++t->waits;
    uint64_t deadline = t->pending_since + 3ULL*t->refresh_us;
    if (t->playout) {
        // Begin the watchdog at the oldest image's scheduled release. An
        // intentional GPU-side hold isn't a missing compositor event.
        uint64_t oldest = UINT64_MAX;
        for (unsigned i = 0; i < MAX_PENDING; ++i) {
            struct feedback *f = &t->pending[i];
            if (f->proxy && f->order < oldest) {
                oldest = f->order;
                deadline = (f->release > f->requested_at ? f->release : f->requested_at)
                    + 3ULL*t->refresh_us;
            }
        }
    }
    if (t->worker || t->swap_mode) wait_for_flip(t, timing, deadline);
    else pump_until(t, timing, deadline, 0);
    if (queue_full(t)) {
        // Occlusion and output transitions can suppress callbacks. Retire this
        // generation and probe again without allowing unbounded blocking.
        for (unsigned i=0; i<MAX_PENDING; ++i) {
            struct feedback *f = &t->pending[i];
            if (f->proxy && f->trace_id) {
                trace_result(f->trace_id, "timeout");
                f->trace_id = 0;
            }
        }
        dispose_pending(t);
        if (timing) ml_timing_reset(timing);
        reset_policy(t);
        if (++t->timeouts == 1)
            fprintf(stderr, "[ullm] Wayland feedback overdue, restarting correlation\n");
    }
}

void ml_feedback_trace_next(struct tracker *t, uint64_t serial) { t->trace_next = serial; }

static int hidden(struct tracker *t)
{
    return t->window && (SDL_GetWindowFlags(t->window) & (SDL_WINDOW_HIDDEN | SDL_WINDOW_MINIMIZED));
}

static void request_frame(struct tracker *tracker, uint64_t frame, int inactive,
                          uint64_t release, uint64_t period, uint32_t sequence)
{
    uint64_t serial = tracker->trace_next;
    tracker->trace_next = 0;
    tracker->trace_commit = frame < UINT64_MAX-1 ? serial : 0;
    if (tracker->scheduled && queue_full(tracker)) {
        trace_result(serial, "pending");
        return;
    }
    if (!observe_window(tracker) || inactive) {
        ml_feedback_suspend(tracker);
        trace_result(serial, "inactive");
        ++tracker->inactive;
        return;
    }
    tracker->submitted_width = tracker->width;
    tracker->submitted_height = tracker->height;
    if (tracker->settling) {
        trace_result(serial, "resizing");
        ++tracker->resizing_withheld;
        return;
    }
    if (!tracker->presentation || !tracker->clock_known) {
        trace_result(serial, "unavailable");
        ++tracker->unavailable;
        return;
    }
    for (unsigned i = 0; i < MAX_PENDING; ++i) {
        struct feedback *sample = &tracker->pending[i];
        if (!sample->proxy) {
            *sample = (struct feedback){0};
            sample->owner = tracker;
            sample->period = period;
            sample->motion.seq = sequence;
            sample->release = release;
            sample->trace_id = serial;
            sample->frame = frame;
            sample->generation = tracker->generation;
            sample->output = 0;
            sample->proxy = wp_presentation_feedback(tracker->presentation, tracker->surface);
            if (!sample->proxy) {
                trace_result(serial, "request_failed");
                ++tracker->unavailable;
                return;
            }
            wp_presentation_feedback_add_listener(sample->proxy, &feedback_listener, sample);
            // The following EGL swap or Vulkan present owns the commit. Use the clock
            // advertised by wp_presentation, never the common-c epoch directly.
            if (tracker->timer && tracker->have_offset && tracker->target > ml_frame_clock()) {
                int64_t stamp = (int64_t)tracker->target - tracker->offset;
                if (stamp > 0) {
                    uint64_t sec = stamp/1000000;
                    wp_commit_timer_v1_set_timestamp(tracker->timer, sec>>32, sec, (stamp%1000000)*1000);
                    ++tracker->timed;
                }
            }
            sample->order = ++tracker->requested;
            if (tracker->scheduled) {
                tracker->pending_id = frame;
                sample->requested_at = ml_frame_clock();
                if (!tracker->outstanding++) tracker->pending_since = sample->requested_at;
                if (tracker->outstanding > tracker->high_water)
                    tracker->high_water = tracker->outstanding;
            }
            if (!tracker->log_frames) return;
            printf("[wayland] requested frame=%" PRIu64 " surface=%u feedback=%u generation=%" PRIu64
                   " width=%d height=%d\n",
                   frame, wl_proxy_get_id((struct wl_proxy *)tracker->surface),
                   wl_proxy_get_id((struct wl_proxy *)sample->proxy), tracker->generation,
                   tracker->width, tracker->height);
            fflush(stdout);
            return;
        }
    }
    // Do not evict unresolved objects: the server still owns their lifetimes.
    trace_result(serial, "capacity");
    ++tracker->capacity;
}

void ml_feedback_request(struct tracker *t, uint64_t frame)
{
    if (!t->x11.policy) request_frame(t, frame, hidden(t), t->target, 0, 0);
}

// The viewer samples SDL visibility before transferring exclusive ownership
// to the worker. Only Core VRR and private-queue Vulkan use this path.
void ml_feedback_arm(struct tracker *t, SdlTiming *timing, uint64_t frame,
                     uint64_t plan, uint64_t minimum, uint32_t advance_ticks, M7ReadHeader read_header)
{
    t->job.header = 0;
    t->job.read_header = read_header;
    t->job.frame = frame;
    t->job.advance_ticks = advance_ticks;
    t->job.plan = plan;
    t->job.minimum = minimum;
    t->job.timing = timing;
    t->job.hidden = hidden(t);
}

uint64_t ml_feedback_worker_gate(void *context)
{
    struct tracker *t = context;
    // Both GPU stages are already queued. Read only the transport's
    // published header, leaving input polling on the viewer thread.
    if (t->predictive_playout && !(t->trials && t->trials->slots) &&
        t->job.read_header && !t->job.advance_ticks && !t->suspended) {
        const uint64_t by = ml_feedback_lookahead(t, ml_frame_clock());
        t->job.header = t->job.read_header(t->schedule.next.seq, t->schedule.next.rtp, by);
    }
    ml_feedback_gate(t, t->job.timing);
    t->job.timing = NULL;
    uint64_t target = ml_feedback_release(t, t->job.plan, ml_frame_clock(), 1600, 0, t->job.minimum);
    request_frame(t, t->job.frame, t->job.hidden, target, 0, 0);
    return target;
}

void ml_feedback_request_projection(struct tracker *t, uint64_t period, uint64_t release, uint32_t sequence)
{
    t->visible_id = 0;
    // Projections start from the unmodified planes. Account for the part
    // of the previous frame's motion still to be displayed exactly once.
    const uint64_t advance = (t->job.advance_ticks * 100ULL + 4) / 9;
    t->job.advance_ticks = 0;
    if (t->predictive_playout)
        t->projection = m7_fifo_projection(&t->control, t->projection, t->fifo.deadline,
                                            release, period, advance);
    else if (t->adaptive_playout)
        t->projection = (M7ProjectionSlot){release, period+advance};
    request_frame(t, UINT64_MAX-1, hidden(t), release, period+advance, sequence);
}

void ml_feedback_request_swap(struct tracker *t, uint64_t target)
{
    // Successive projections share an ID. A failed feedback request must
    // not let an earlier event qualify the next projection.
    t->visible_id = 0;
    t->swap_target = target;
    ml_feedback_request(t, UINT64_MAX-1);
}
#else
// A build without libwayland can still run X11 pacing.
struct tracker { struct x11_pacing x11; };
void *ml_feedback_open(void *window, int reset_on_suspend)
{
    (void)reset_on_suspend;
    (void)window;
    return NULL;
}
uint64_t ml_feedback_replacement_source(void *tracker, void **display)
{
    (void)tracker;
    (void)display;
    return 0;
}
unsigned ml_feedback_pending(void *tracker, uint64_t frame, uint32_t *id)
{
    (void)tracker;
    (void)frame;
    *id = 0;
    return 0;
}
void *ml_feedback_rebind(void *window, void *display, uint64_t generation)
{
    (void)window; (void)display; (void)generation;
    return NULL;
}
int ml_feedback_diagnostic(void *tracker) { (void)tracker; return 0; }
void ml_feedback_resize(void *tracker) { (void)tracker; }
void ml_feedback_after_present(void *tracker) { (void)tracker; }
int ml_feedback_enable_logging(void *t) { (void)t; return 0; }
int ml_feedback_schedule(void *t,int hz,int fps,int ullm,int pacing,const int32_t *vrr,int fixed_budget,void *stack,const void *table) {
    (void)t; (void)hz; (void)fps; (void)ullm; (void)pacing; (void)vrr; (void)fixed_budget; (void)stack; (void)table; return 0;
}
int ml_feedback_repair_needed(void *t) { (void)t; return 1; }
void ml_feedback_gpu_service(void *t,uint64_t decode,uint64_t draw,uint64_t projection,uint64_t now) {
    (void)t; (void)decode; (void)draw; (void)projection; (void)now;
}
uint64_t ml_feedback_queue_horizon(void *t) { (void)t; return 0; }
uint64_t ml_feedback_plan(void *t,const M7FrameMeta *meta,uint64_t decoded,uint64_t start,uint64_t target,uint32_t period,uint32_t phase,int repaired,uint64_t overlap) {
    (void)overlap;
    return t ? x11_plan(&((struct tracker *)t)->x11, meta, decoded, start, target, period, phase, repaired) : target;
}
uint64_t ml_feedback_release(void *t,uint64_t target,uint64_t now,uint64_t lead,uint64_t earliest,uint64_t minimum) {
    (void)t; (void)now; (void)lead; (void)earliest; (void)minimum; return target;
}
void ml_feedback_commit(void *t,uint64_t id,uint64_t submit,uint64_t ready) {
    (void)ready;
    if (t) x11_commit(&((struct tracker *)t)->x11, id, submit);
}
M7DisplayHud ml_feedback_display_hud(void *tracker, uint64_t now) {
    (void)tracker; (void)now; return (M7DisplayHud){0};
}
int ml_feedback_snapshot(void *t,uint64_t now,M7PolicyStats *s,int32_t *f,M7RepaintStats *repaint,M7PacingScore *score) {
    if (score) *score = (M7PacingScore){0};
    (void)f;
    if (t) x11_snapshot(&((struct tracker *)t)->x11, now, s, repaint, score);
    return 0;
}
uint64_t ml_feedback_visible(void *t, uint64_t id) { (void)t; (void)id; return 0; }
int ml_feedback_buffered(const void *t) { (void)t; return 0; }
uint32_t ml_feedback_gap_refresh(const void *t) { (void)t; return 0; }
void ml_feedback_late_receipt(void *t, uint32_t seq, uint32_t rtp, uint64_t receive, uint64_t end, uint64_t service)
{ (void)receive; (void)t; (void)seq; (void)rtp; (void)end; (void)service; }
uint32_t ml_feedback_swap_refresh(void *t,uint64_t id,uint64_t period) { (void)t; (void)id; (void)period; return 0; }
uint64_t ml_feedback_swap_release(void *t,uint64_t handoff,uint64_t target) { (void)t; (void)target; return handoff; }
uint64_t ml_feedback_pair_target(const void *t, const M7FrameMeta *m, uint64_t now, uint64_t *earliest)
{ (void)t; (void)m; (void)now; (void)earliest; return 0; }
uint64_t ml_feedback_fifo_interval(const void *t) { (void)t; return 0; }
void ml_feedback_arm(void *t, SdlTiming *timing, uint64_t id, uint64_t plan, uint64_t minimum,
                     uint32_t advance, M7ReadHeader header)
{ (void)t; (void)timing; (void)id; (void)plan; (void)minimum; (void)advance; (void)header; }
uint64_t ml_feedback_worker_gate(void *t) { (void)t; return 0; }
int ml_feedback_core_slots(void *t) { (void)t; return 0; }
int ml_feedback_enable_playout(void *t, int images) { (void)t; (void)images; return 0; }
void ml_feedback_ready(void *t,uint64_t id,uint64_t gpu,uint64_t post_decode) {
    (void)t; (void)id; (void)gpu; (void)post_decode;
}
uint64_t ml_feedback_ready_lead(const void *t) { (void)t; return 0; }
void ml_feedback_request_projection(void *t,uint64_t period,uint64_t release,uint32_t sequence)
{ (void)t; (void)period; (void)release; (void)sequence; }
uint64_t ml_feedback_preview(void *t, uint64_t motion) { (void)t; (void)motion; return 0; }
void ml_feedback_enable_swaps(void *t) { (void)t; }
void ml_feedback_trace_next(void *t, uint64_t serial) { (void)t; (void)serial; }
void ml_feedback_request_swap(void *t,uint64_t target) { (void)t; (void)target; }
M7DisplayPacing ml_feedback_display_pacing(void *t) { (void)t; return (M7DisplayPacing){0}; }
void ml_feedback_gate(void *t, SdlTiming *timing) { (void)t; (void)timing; }
void ml_feedback_poll_stats(void *tracker, SdlTiming *t) { (void)tracker; (void)t; }
void ml_feedback_poll(void *tracker) { (void)tracker; }
void ml_feedback_suspend(void *tracker) {
    if (tracker) x11_reset(&((struct tracker *)tracker)->x11);
}
void ml_feedback_request(void *tracker, uint64_t frame) { (void)tracker; (void)frame; }
void ml_feedback_close(void *tracker) {
    if (!tracker) return;
    struct x11_pacing *x = &((struct tracker *)tracker)->x11;
    x->api->close(x->policy);
    free(tracker);
}
#endif

// The plugin library belongs to Request and outlives this tracker.
struct tracker *ml_x11_pacing_open(int hz, int fps, int vsync, int pacing, const int32_t *vrr,
                                   int fixed_budget, const M7PacingV1 *table)
{
    if (!m7_pacing_compatible(table) || !vrr || fps <= 0 || hz <= 0) return NULL;
    struct tracker *t = calloc(1, sizeof(*t));
    if (!t) return NULL;
    struct x11_pacing *x = &t->x11;
    x->refresh_us = 1000000 / hz;
    x->adaptive = vrr[0] && fps < hz;
    x->api = table;
    x->policy = table->open(fps, hz, x->adaptive, 0, vsync,
        (pacing ? M7_FIXED_PACING : 0) | (fixed_budget ? M7_FIXED_BUFFER_TIME : 0), vrr);
    if (!x->policy) {
        free(t);
        return NULL;
    }
    return t;
}

// Add a pacing provider's per-frame budget and stage offsets only when both
// the frame ID and actual handoff time match. Submit, target and display
// timestamps remain the presenter's own observations.
void ml_feedback_annotate(struct tracker *t, uint64_t now, M7GraphFrame *frames, unsigned count)
{
    if (!t || !count) return;
    const M7PacingV1 *api = t->x11.api;
    Policy *policy = t->x11.policy;
#ifdef MOONLIGHT_WAYLAND_FEEDBACK
    if (!policy) {
        api = t->api;
        policy = t->policy;
    }
#endif
    if (!policy || !api || !api->points) return;
    M7GraphFrame points[64] = {0};
    const unsigned capacity = sizeof points / sizeof points[0];
    unsigned n = api->points(policy, now, points, capacity);
    if (n > capacity) return;
    for (unsigned i = 0; i < count; ++i) {
        M7GraphFrame *f = &frames[i];
        for (unsigned j = 0; j < n; ++j) {
            const M7GraphFrame *p = &points[j];
            if (p->frame != f->frame || p->submitted_us != f->submitted_us) continue;
            f->buffer_us = p->buffer_us;
            f->target_us = p->target_us;
            f->extra_us = p->extra_us;
            f->network_offset_us = p->network_offset_us;
            f->decode_offset_us = p->decode_offset_us;
            f->producer_offset_us = p->producer_offset_us;
            f->valid = p->valid;
            break;
        }
    }
}
