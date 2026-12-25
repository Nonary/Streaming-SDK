// Private socketpair compositor for exercising the actual feedback adapter.
#define MOONLIGHT_WAYLAND_FEEDBACK
#include "../wayland_feedback.c"
#include "presentation-time-server.h"
#include <assert.h>
#include <sys/socket.h>
#include <wayland-server.h>

struct SdlTiming { uint64_t id, display; int hardware; };
static SdlTiming observed;
static unsigned pumps;
void SDL_PumpEvents(void) { ++pumps; }
static void default_done(void *data, struct wl_callback *cb, uint32_t serial)
{
    (void)serial;
    ++*(unsigned *)data;
    wl_callback_destroy(cb);
}
static const struct wl_callback_listener default_listener = {default_done};
void ml_stats_read(uint64_t now, M7StreamStats *out) { (void)now; *out = (M7StreamStats){0}; }
M7RepaintStats ml_stats_repaint(void) { return (M7RepaintStats){0}; }
static uint64_t client_time = 5000000;
uint64_t ml_frame_clock(void) { return client_time; }
void ml_timing_reset(SdlTiming *t) { *t = (SdlTiming){0}; }
void ml_timing_display(SdlTiming *t, uint64_t id, uint64_t time, uint64_t error, int hw) {
    assert(error == 2);
    *t = (SdlTiming){id, time, hw};
}

struct fixture {
    struct wl_display *server;
    struct wl_display *client;
    struct wl_resource *surface;
    struct wl_resource *held[9];
    unsigned requests;
};

static void destroy_presentation(struct wl_client *client, struct wl_resource *resource)
{
    (void)client;
    wl_resource_destroy(resource);
}

static void request_feedback(struct wl_client *client, struct wl_resource *resource,
                             struct wl_resource *surface, uint32_t id)
{
    struct fixture *fixture = wl_resource_get_user_data(resource);
    assert(surface == fixture->surface);
    assert(fixture->requests < 9);
    fixture->held[fixture->requests] =
        wl_resource_create(client, &wp_presentation_feedback_interface, 1, id);
    assert(fixture->held[fixture->requests]);
    ++fixture->requests;
}

static const struct wp_presentation_interface presentation_requests = {
    destroy_presentation, request_feedback,
};

static void bind_presentation(struct wl_client *client, void *data, uint32_t version,
                              uint32_t id)
{
    assert(version == 1);
    struct wl_resource *presentation = wl_resource_create(client, &wp_presentation_interface, 1, id);
    assert(presentation);
    wl_resource_set_implementation(presentation, &presentation_requests, data, NULL);
    wp_presentation_send_clock_id(presentation, 1);
}

static void pump(struct fixture *fixture, struct tracker *tracker)
{
    assert(wl_display_flush(fixture->client) >= 0);
    assert(wl_event_loop_dispatch(wl_display_get_event_loop(fixture->server), 0) == 0);
    wl_display_flush_clients(fixture->server);
    // Simulate a read by SDL before the viewer checks for pending feedback.
    assert(wl_display_prepare_read_queue(fixture->client, tracker->queue) == 0);
    assert(wl_display_read_events(fixture->client) == 0);
    ml_feedback_poll_stats(tracker, &observed);
}

// The first-pixel timestamp is 125 us ahead of the completion event.
// Verify that a later poll scores exactly that time, not the callback,
// the poll, or the next commit's source motion.
static unsigned original_events;
static void check_policy_flip(Policy *policy, uint64_t id, uint64_t flip, uint64_t now)
{
    (void)policy;
    assert(flip <= now);
    assert((original_events == 0 && id == 1 && flip == 10000) ||
           (original_events == 1 && id == 3 && flip == 31001));
    ++original_events;
}

static void early_hardware_event(void)
{
    struct tracker t = {.adaptive=1, .swap_mode=1, .flip_tolerance=500, .hud_tolerance=500, .pending_id=1};
    const M7PacingV1 api = {.displayed=check_policy_flip};
    t.api = &api;
    t.policy = (Policy *)&t;
    t.sent = (M7FlipSlot){.id=1, .submit=8000};
    t.schedule.sent = (M7Motion){1, 900, 1, 1};
    m7_fixed_submit(&t.flips, 1, 1, 0, 8000, 0);
    observe_flip(&t, 1, 10000, 0, 9875);
    t.schedule.sent.seq = 2;
    retire_flip(&t, 9999);
    assert(!t.whole.flip && !t.flips.matched && !t.delay_accepted && !original_events);
    retire_flip(&t, 11000);
    assert(t.whole.flip == 10000 && t.whole.last.seq == 1);
    assert(t.swap_delay_us == 2000 && t.delay_accepted == 1 && !t.delay_rejected);
    t.pending_id = UINT64_MAX-1;
    t.pending_since = 16000;
    observe_flip(&t, t.pending_id, 20500, 20000, 20375);
    assert(!t.whole.to_swap);
    retire_flip(&t, 22000);
    assert(t.whole.to_swap == 1 && !t.whole.swap_misses && original_events == 1);
    t.pending_id = 3;
    t.sent = (M7FlipSlot){.id=3, .submit=28000};
    t.schedule.sent = (M7Motion){3, 2700, 1, 1};
    m7_fixed_submit(&t.flips, 3, 3, 0, 28000, 0);
    observe_flip(&t, 3, 31001, 0, 30876);
    retire_flip(&t, 32000);
    retire_flip(&t, 33000);
    assert(t.whole.recovery == 1 && t.whole.recovery_misses == 1);
    M7DisplayHud hud = ml_feedback_display_hud(&t,32000);
    assert(hud.recent == 2 && hud.missed == 1); // Projection +500, return +501.
    assert(t.after_callback == 3 && t.delay_accepted == 2);
    observe_flip(&t, 3, 27999, 0, 27900);
    assert(!t.whole.flip && !t.deferred.flip && t.before_submit == 1);
    observe_flip(&t, 3, 34000, 0, 33875);
    dispose_pending(&t);
    retire_flip(&t, 35000);
    assert(!t.whole.flip && t.delay_accepted == 2 && original_events == 2);
}

static void send_flip(struct fixture *f, unsigned i, uint64_t stamp)
{
    wp_presentation_feedback_send_presented(f->held[i], 0, stamp/1000000,
        (stamp%1000000)*1000, 8333333, 0, i+1, 7);
    wl_resource_destroy(f->held[i]);
}

// Exercise the production worker and hardware feedback path with a provider
// deadline distinguishable from both the FSR reserve and the recovery floor.
struct Policy { uint64_t committed, displayed, flip; unsigned events, completions; };
static void timed_ready(Policy *p, uint64_t id, uint64_t decode, uint64_t gpu, uint64_t lead, uint64_t now)
{
    assert(id == 1 && gpu == 4984400 && decode == 4983300);
    assert(!lead && now == client_time);
    ++p->completions;
}
static uint64_t plan(Policy *p, const M7FrameMeta *m, uint64_t decoded, uint64_t now, int *latch)
{
    (void)p; (void)m; (void)decoded; (void)latch;
    return now+4300;
}
static void prepared(Policy *p, uint64_t start, uint64_t now) { (void)p; (void)start; (void)now; }
static void committed(Policy *p, uint64_t id, uint64_t submit, int accepted, int latch, uint64_t target)
{
    (void)latch;
    assert(accepted && target == submit+4300);
    p->committed = id;
}
static void displayed(Policy *p, uint64_t id, uint64_t flip, uint64_t now)
{
    assert(flip && flip <= now);
    p->displayed = id;
    p->flip = flip;
    ++p->events;
}
static void snapshot(Policy *p, uint64_t now, M7PolicyStats *out, char *buf, size_t size)
{
    (void)p; (void)now; (void)buf; (void)size;
    *out = (M7PolicyStats){.quality_ppm=995800, .evaluated_us=73000};
}
static int score(Policy *p, uint64_t now, M7PacingScore *out)
{
    assert(now == client_time);
    *out = (M7PacingScore){.window_us=300000000, .matched=p->events, .display=1};
    return 1;
}

static void submit_original(struct tracker *t, unsigned i)
{
    M7FrameMeta m = {.tags={i,900*i,1,0}, .receive_us=client_time-1500,
                     .reassembled_us=client_time-1000};
    uint64_t target = ml_feedback_plan(t, &m, client_time, client_time, 0, 0, 0, 0, 0);
    ml_feedback_arm(t, &observed, i, target, client_time+8000, 0, 0);
    assert(ml_feedback_worker_gate(t) == client_time+4300);
    ml_feedback_commit(t, i, client_time, 0);
}

static void ordinary_vrr(struct fixture *f, struct wl_surface *surface)
{
    f->requests = 0;
    struct tracker *t = open_tracker(NULL, f->client, surface);
    assert(t);
    pump(f, t);
    pump(f, t);
    Policy policy = {0};
    M7PacingV1 api = {.size=sizeof(api), .plan=plan, .prepared=prepared, .commit=committed,
                      .displayed=displayed, .snapshot=snapshot, .score=score, .timed_ready=timed_ready};
    t->api = &api;
    t->policy = &policy;
    assert(!t->log_frames);
    t->scheduled = t->adaptive = 1;
    t->flip_tolerance = 500;
    t->refresh_us = 8333;
    t->module = dlopen(NULL, RTLD_NOW);
    assert(ml_feedback_core_slots(t));
    assert(t->worker && !t->swap_mode && !t->deadline);
    t->schedule.reserve = 14000;
    t->playout = m7_playout_advance;
    client_time = 4980000;
    submit_original(t, 1);
    assert(policy.committed == 1 && queue_full(t) && t->outstanding == 1 && !t->cursor.deadline);
    assert(wl_display_flush(f->client) >= 0);
    assert(!wl_event_loop_dispatch(wl_display_get_event_loop(f->server), 0));
    struct timespec ts;
    assert(f->requests == 1 && !clock_gettime(CLOCK_MONOTONIC, &ts));
    client_time = 5000000;
    // Original GPU completion can retire before hardware feedback. Neither
    // a stale query for a reused slot nor a duplicate is a new delivery.
    ml_feedback_ready(t, 1+M7_READY_PENDING, 4984400, 1100);
    ml_feedback_ready(t, 1, 4984400, 1100);
    ml_feedback_ready(t, 1, 4984600, 1100);
    assert(policy.completions == 1 && !t->ready.count);
    t->trials = m7_trials_open(m7_predictive_smooth, 34482, 8333, 500, 9950, 120);
    assert(t->trials);
    send_flip(f, 0, ts.tv_sec*1000000ULL + ts.tv_nsec/1000 - 13000);
    wl_display_flush_clients(f->server);
    // The second worker submission must consume the first flip and
    // retain the Core VRR deadline, even with timed FIFO enabled.
    submit_original(t, 2);
    assert(policy.committed == 2 && t->high_water == 1 && !t->timeouts);
    assert(wl_display_flush(f->client) >= 0);
    assert(!wl_event_loop_dispatch(wl_display_get_event_loop(f->server), 0));
    assert(f->requests == 2 && !clock_gettime(CLOCK_MONOTONIC, &ts));
    assert(!pumps && t->outstanding == 1 && policy.events == 1 && policy.displayed == 1);
    assert(policy.flip == observed.display && policy.flip == t->flips.frames[1].display);
    assert(t->trials->run.flip == observed.display && observed.hardware);
    assert(!t->schedule.clock.previous && !t->delay_accepted);
    assert(t->ready.count == 1);
    ml_feedback_ready(t, 1, 4984400, 1100);
    assert(policy.completions == 1);
    // A compositor estimate belongs to SDL's latency telemetry, not VRR.
    wp_presentation_feedback_send_presented(f->held[1], 0, ts.tv_sec, ts.tv_nsec, 8333333, 0, 2, 1);
    wl_resource_destroy(f->held[1]);
    pump(f, t);
    assert(observed.id == 2 && !observed.hardware && policy.events == 1);
    free(t->trials);
    t->trials = NULL;
    // No Vulkan slots (OpenGL). Drop unmatched callbacks, and correlate a
    // real event via the submit history even after a later commit.
    t->playout = NULL;
    t->flip_tolerance = t->scheduled = 0;
    ml_feedback_request(t, 3);
    ml_feedback_trace_next(t, 104);
    ml_feedback_request(t, 4);
    m7_fixed_submit(&t->flips, 4, 4, 0, 4980000, 0);
    m7_fixed_submit(&t->flips, 5, 5, 0, 4990000, 0);
    assert(wl_display_flush(f->client) >= 0);
    assert(!wl_event_loop_dispatch(wl_display_get_event_loop(f->server), 0));
    assert(f->requests == 4 && !clock_gettime(CLOCK_MONOTONIC, &ts));
    uint64_t stamp = ts.tv_sec*1000000ULL + ts.tv_nsec/1000;
    send_flip(f, 2, stamp-10000);
    send_flip(f, 3, stamp);
    pump(f, t);
    assert(policy.events == 2 && policy.displayed == 4 && policy.flip == observed.display);
    assert(t->deferred.trace_id == 104);
    M7PacingScore result;
    M7PolicyStats stats;
    M7RepaintStats repaint = {0};
    int32_t flip = -1;
    ml_feedback_snapshot(t, client_time, &stats, &flip, &repaint, &result);
    assert(result.matched == 2 && result.display && result.window_us);
    api.size = offsetof(M7PacingV1, score);
    ml_feedback_snapshot(t, client_time, &stats, &flip, &repaint, &result);
    assert(!result.window_us && !result.matched);
    // The adaptive hardware filter must not change fixed-refresh feedback.
    api.size = sizeof(api);
    t->adaptive = 0;
    ml_feedback_request(t, 5);
    assert(wl_display_flush(f->client) >= 0);
    assert(!wl_event_loop_dispatch(wl_display_get_event_loop(f->server), 0));
    assert(f->requests == 5 && !clock_gettime(CLOCK_MONOTONIC, &ts));
    wp_presentation_feedback_send_presented(f->held[4], 0, ts.tv_sec, ts.tv_nsec, 8333333, 0, 5, 1);
    wl_resource_destroy(f->held[4]);
    pump(f, t);
    assert(policy.events == 3 && policy.displayed == 5 && !observed.hardware);
    ml_feedback_snapshot(t, client_time, &stats, &flip, &repaint, &result);
    assert(!result.window_us);
    t->policy = NULL;
    ml_feedback_close(t);
}

static void adaptive_goal_test(void)
{
    // Hold evidence constant, including stalls on both sides of rollover.
    // The old goal-dependent block lengths could forget a stall sooner
    // at a higher goal. Exercise every adjacent setting, including ties.
    M7AdaptiveFifo clocks[1000] = {0};
    int increased = 0;
    for (unsigned i=1; i<=2400; ++i) {
        const uint64_t rx = 1000000+10000*i;
        M7WholeTiming s = {.next={i,900*i,0,1}, .receive=rx, .assembled=rx+3000};
        const uint64_t gpu = rx+(i==32 || i==33 || i==601 || i==1199 ? 21000 : 9000);
        for (unsigned j=0; j<1000; ++j) {
            M7AdaptiveFifo *c = clocks+j;
            uint64_t due = m7_adaptive_advance(c,&s,rx+4000,34482,8333,500);
            assert(due>=rx+4000 && due<=rx+34482);
            m7_adaptive_observe(c,rx,gpu,rx+25000,25000,8333,9000+j);
            if (j) {
                assert(c->peak>=clocks[j-1].peak);
                assert(c->previous>=clocks[j-1].previous);
                assert(c->age>=clocks[j-1].age);
            }
        }
        if (clocks[900].age<clocks[950].age && clocks[950].age<clocks[995].age)
            increased = 1;
    }
    assert(increased);

    // A replaced picture already occupied one of these two intervals.
    M7AdaptiveFifo c = {.source={10,9000,0,1}, .deadline=100000, .interval=10000, .age=27000};
    M7WholeTiming s = {.next={12,10800,0,1}, .receive=93000, .assembled=97000};
    assert(m7_adaptive_advance(&c,&s,99000,34482,8333,500)==120000);
    assert(c.interval==10000);
    s = (M7WholeTiming){.next={13,11700,0,1}, .receive=103000, .assembled=107000};
    assert(m7_adaptive_advance(&c,&s,109000,34482,8333,500)==130000);
}

static void smooth_near_refresh_test(void)
{
    const M7FifoWindow w = {.limit=34482, .refresh=8333, .tolerance=500, .goal=9950};
    M7AdaptiveFifo c = {0};
    M7FifoControl p = {0};
    for (unsigned i=0; i<160; ++i) {
        const uint64_t rx = 100000 + 8622*i;
        M7WholeTiming s = {.next={1+i,776*i,0,1}, .receive=rx, .assembled=rx+3400};
        if (i == 2) {
            M7AdaptiveFifo ordinary = c, recovery = c;
            M7FifoControl a = p, b = p;
            // A 2 ms phase deficit and an otherwise steady 116 FPS source.
            // With a 300 us display delay the old 250 us correction fails.
            assert(m7_predictive_at_age(&ordinary,&a,&s,&w,rx+4000,27000) == rx+25250);
            assert(m7_interval_miss(ordinary.interval+300,c.interval,w.tolerance));
            // A half-refresh backlog must retain the fast recovery path.
            ordinary = c;
            a = p;
            assert(m7_predictive_smooth(&recovery,&b,&s,&w,rx+4000,20000) ==
                   m7_predictive_at_age(&ordinary,&a,&s,&w,rx+4000,20000));
        }
        const uint64_t due = m7_predictive_smooth(&c,&p,&s,&w,rx+4000,i<2 ? 25000 : 27000);
        assert(due <= rx+w.limit && due >= rx+4000);
        if (i == 2) {
            assert(due == rx+25008);
            assert(!m7_interval_miss(c.interval+300,8622,w.tolerance));
        }
        if (i >= 128) assert(due >= rx+26850 && due <= rx+27150);
    }
}

static void predictive_goal_test(int allowance)
{
    // Replay identical evidence across every adjacent goal. Neither the
    // metered hitch budget nor the requested reserve may go backwards.
    M7AdaptiveFifo clocks[1000] = {0};
    M7FifoControl control[1000] = {0};
    M7FifoWindow window = {.limit=m7_fifo_limit(116,120,allowance), .refresh=8333,
                           .tolerance=500, .base_limit=m7_fifo_limit(116,120,4000)};
    uint64_t flip = 100000;
    int grew = 0;
    for (unsigned i=0; i<1800; ++i) {
        const uint64_t rx = 100000+10000*i;
        const uint64_t service = i==127 || i==128 || i==529 ? 23000 : 9000;
        M7WholeTiming s = {.next={i,900*i,0,1}, .receive=rx, .assembled=rx+3400};
        flip += i==96 || i==120 || i==555 ? 16500 : 10000;
        for (unsigned j=0; j<1000; ++j) {
            window.goal = 9000+j;
            M7AdaptiveFifo *c = &clocks[j];
            uint64_t due = m7_predictive_advance(c,&control[j],&s,&window,rx+4000);
            assert(due>=rx+4000 && due<=rx+window.limit);
            m7_adaptive_observe(c,rx,rx+service,rx+25000,25000,8333,window.goal);
            m7_fifo_displayed(&control[j],flip,10000,500,window.goal);
            if (j) {
                assert(control[j].pressure>=control[j-1].pressure);
                assert(c->age>=clocks[j-1].age);
            }
        }
        if (clocks[900].age<clocks[950].age && clocks[950].age<clocks[995].age)
            grew = 1;
    }
    assert(grew && !control[950].pressure && clocks[950].age<21000);
    assert(control[995].pressure>0 && clocks[995].age>clocks[950].age);
}

static void trial_choice_test(void)
{
    const uint64_t limit = m7_fifo_limit(116,120,6000);
    M7FifoTrials *t = m7_trials_open(m7_predictive_at_age, limit, 8333, 500, 9950, 120);
    assert(t && t->count > 4 && m7_trial_age(t,t->count-1) <= limit);
    assert(!m7_trials_open(NULL, limit, 8333, 500, 9950, 120));
    assert(!m7_trials_open(m7_predictive_at_age, limit, 8333, 500, 9950, 0));
    t->run.observed = t->run.comparisons = 10000;
    t->run.flip = 100000;
    t->run.misses = 120; // Raw counts stay fixed as severity changes.
    t->run.trial[0].misses = 1;
    t->run.original_pairs = M7_ADAPTIVE_BLOCK;
    t->run.severity = (M7Severity){120,10000};
    // An unavoidable stall, or no usable GPU evidence, costs the same at
    // every depth. Even an unreachable goal must release excess latency.
    for (unsigned i=0; i<t->count; ++i) t->run.trial[i].severity = (M7Severity){120,10000};
    m7_trials_choose(t);
    assert(t->run.selected == 0);
    t->run.trial[9].severity = (M7Severity){119,10000};
    m7_trials_choose(t);
    assert(t->run.selected == 9); // Even a small severity saving can justify 9 ms.
    t->run.trial[9].severity = (M7Severity){116,10000};
    m7_trials_choose(t);
    assert(t->run.selected == 9); // A supported gain even below the goal.
    t->run.trial[1].severity = (M7Severity){100,10000};
    t->run.trial[2].severity = (M7Severity){50,10000};
    t->run.trial[3].severity = (M7Severity){50,10000};
    t->run.trial[4].severity = (M7Severity){5,10000};
    for (unsigned goal=9000; goal<=9999; ++goal) {
        t->window.goal = goal;
        t->run.selected = 0;
        m7_trials_choose(t);
        assert(t->run.selected == (goal<=9880 ? 0u : goal<=9900 ? 1u : goal<=9950 ? 2u : 4u));
    }
    t->window.goal = 9950;
    t->run.selected = 0;
    t->run.severity = (M7Severity){50,10000};
    m7_trials_choose(t);
    assert(t->run.selected == 0); // Measured score already meets the goal.
    t->run.severity = (M7Severity){51,10000};
    m7_trials_choose(t);
    assert(t->run.selected == 2);
    const uint64_t age = m7_trial_age(t,0);
    assert(m7_trials_next(t,age,100000) == age+125);
    assert(m7_trials_next(t,age,100000+M7_VRR_FEEDBACK_STALE_US) == age);
    t->run.severity = (M7Severity){50,10000};
    assert(m7_trials_next(t,age,100000) == age); // Stop even partway through a ramp.
    t->run.trial[0].severity = (M7Severity){50,10000};
    t->run.severity = (M7Severity){51,10000};
    assert(m7_trials_next(t,age,100000) == age); // No predicted benefit remains.
    t->run.severity = (M7Severity){50,10000};
    m7_trials_choose(t);
    assert(t->run.selected == 0 && m7_trials_next(t,age+1000,100000) == age+975);
    t->run.start = 100000;
    assert(m7_trials_next(t,age+1000,200000) == age+1000);
    assert(m7_trials_next(t,age+1000,5100000) == age+975);
    t->run.clean_originals = M7_ADAPTIVE_BLOCK;
    assert(m7_trials_next(t,age+1000,200000) == age+975);
    t->run.start = t->run.clean_originals = 0;
    // Shrink past a better-than-goal current delay to the shallowest candidate
    // within the allowed severity budget.
    t->window.goal = 9950;
    t->run.observed = t->run.comparisons = 10000;
    t->run.severity = (M7Severity){15,10000};
    t->run.selected = 5;
    for (unsigned i=0; i<t->count; ++i) t->run.trial[i].severity = (M7Severity){15,10000};
    t->run.trial[0].severity = (M7Severity){51,10000};
    t->run.trial[1].severity = (M7Severity){38,10000};
    t->run.trial[2].severity = (M7Severity){37,10000};
    m7_trials_choose(t);
    assert(t->run.selected == 1);
    // Earlier bursts are still counted. A clean run at all depths
    // can release the reserve only once measured playback meets the goal.
    t->run.clean_originals = 1199;
    m7_trials_choose(t);
    assert(t->run.selected == 1);
    t->run.clean_originals = 1200;
    m7_trials_choose(t);
    assert(t->run.selected == 0 && t->run.trial[0].severity.loss_us == 51 && t->run.severity.loss_us == 15);
    assert(m7_trials_next(t,age+1000,100000) == age+975);
    t->run.trial[0].severity = (M7Severity){0,10000};
    t->run.trial[0].misses = 0;
    assert(m7_trials_next(t,age+1000,100000) == age+875);
    m7_trials_display(t,0,0,0,NULL,0);
    assert(!t->run.clean_originals);
    // Verify single-refresh floor, warmup start bound, and bitmask bound.
    assert(m7_trial_age(t,0) == 8333);
    m7_trials_reset(t);
    assert(m7_trial_age(t,t->run.selected) <= M7_REPAIR_AGE_US+t->window.refresh/3);
    free(t);
    M7FifoTrials *t60 = m7_trials_open(m7_predictive_at_age, 50000, 16666, 500, 9950, 120);
    assert(t60 && m7_trial_age(t60,0) == 16666 && t60->count <= M7_TRIAL_COUNT);
    free(t60);
    M7FifoTrials *tmax = m7_trials_open(m7_predictive_at_age, M7_FIFO_MAX_AGE_US, 1000, 500, 9950, 120);
    assert(tmax && m7_trial_age(tmax,0) == 1000 && tmax->count <= M7_TRIAL_COUNT);
    free(tmax);
    // Predictive FIFO ready lead must agree with m7_fifo_earliest's 5/6 refresh cap.
    struct tracker cap_test = {.fifo_playout=m7_fifo_advance, .adaptive_playout=m7_adaptive_advance,
                               .predictive_playout=m7_predictive_advance, .refresh_us=8333,
                               .ready={.calibrated=8333}};
    assert(ml_feedback_ready_lead(&cap_test) == m7_fifo_lead_cap(8333));
    cap_test.ready.calibrated = 5300;
    assert(ml_feedback_ready_lead(&cap_test) == 5300);
    cap_test.predictive_playout = NULL;
    cap_test.ready.calibrated = 8333;
    assert(ml_feedback_ready_lead(&cap_test) == 8333);

    // Unmet goal with tied unavoidable stalls must stay at or above min_age,
    // and m7_trials_model must skip floor_age updates for uncalibrated lead or
    // queued frames and cap lead at m7_fifo_lead_cap(refresh).
    M7FifoTrials *ft = m7_trials_open(m7_predictive_at_age, m7_fifo_limit(116,120,6000),
                                      8333, 500, 9950, 120);
    assert(ft);
    M7FifoControl uncal = {.lead=0, .service=4000};
    M7FifoControl inflated = {.lead=8333, .service=4000};
    M7TrialEvent ev = {.time=120000, .id=1, .interval=8621, .intended=8621};
    M7TrialFrame fr = {.motion={1,900,0,1}, .id=1, .receive=100000, .assembled=104000,
                       .deadline=127000, .start=104200, .gpu=108500, .submit=108000};
    // The measured flip remains 600 us late. A different trial deadline
    // carries half of that excursion, subject to the full readiness floor.
    M7TrialEvent late = {.time=127600, .id=1, .interval=9221, .intended=8621, .missed=1};
    (void)m7_trials_model(ft, &late, &fr, &inflated, 0);
    assert(late.missed && ft->run.trial[20].flip == 100000+m7_trial_age(ft,20)+300);
    assert(ft->run.trial[0].flip == fr.gpu+m7_fifo_lead_cap(8333));
    m7_trials_reset(ft);
    (void)m7_trials_model(ft, &ev, &fr, &uncal, 0);
    assert(!ft->run.floor_age);
    M7TrialFrame qfr = fr;
    qfr.start = 105000;
    qfr.deadline = 126000;
    qfr.gpu = 109500;
    (void)m7_trials_model(ft, &ev, &qfr, &inflated, 0);
    assert(!ft->run.floor_age);
    (void)m7_trials_model(ft, &ev, &fr, &inflated, 0);
    assert(ft->run.floor_age == (108500 + m7_fifo_lead_cap(8333)) - 100000);
    ft->run.observed = ft->run.comparisons = 10000;
    ft->run.original_pairs = M7_ADAPTIVE_BLOCK;
    ft->run.severity = (M7Severity){120,10000};
    for (unsigned i=0; i<ft->count; ++i) ft->run.trial[i].severity = (M7Severity){120,10000};
    ft->run.selected = 10;
    m7_trials_choose(ft);
    assert(m7_trial_age(ft, ft->run.selected) >= ft->run.floor_age + ft->window.tolerance/2);
    assert(m7_trial_age(ft, ft->run.selected) == 16333);
    // The safety margin rounds past a trial which already covers the
    // same stalls. A worse result at 16.33 ms cannot justify 30.33 ms.
    ft->run.trial[7].severity = (M7Severity){90,10000};
    ft->run.trial[22].severity = (M7Severity){90,10000};
    m7_trials_choose(ft);
    assert(ft->run.selected == 8);
    ft->run.trial[22].severity = (M7Severity){80,10000};
    m7_trials_choose(ft);
    assert(ft->run.selected == 22);
    free(ft);
}

// Retire GPU work on either side of the flip. Neither CPU preparation
// nor a change in compositor delay alone tells us which holds would help.
static void timed_slot_test(void)
{
    M7FifoTrials *t = m7_trials_open(m7_predictive_smooth,M7_REPAIR_AGE_US,8333,500,9950,10);
    assert(t);
    m7_trials_use_slots(t,8620);
    M7FifoControl control = {0};
    M7AdaptiveFifo clock = {0};
    M7WholeTiming s = {.next={1,900,0,1},.receive=100000,.assembled=103000};
    // The fallback still expires at packet age. The first slot uses the startup offset.
    m7_trials_slot(t,1,0,117000);
    assert(m7_trials_plan(t,&clock,&control,&s,&t->window,104000)==117000);
    m7_trials_slot(t,1,103000,117000);
    assert(m7_trials_plan(t,&clock,&control,&s,&t->window,104000)==116000);
    assert(!m7_trials_plan(t,&clock,&control,&s,&t->window,125000));
    // Same 10 ms source with intermittent 3 ms late GPU completions.
    // Actual flips currently show the entire excursion. Holding until
    // the late completion can remove it. No calibrated lead at startup.
    for (unsigned i=1; i<=512; ++i) {
        const uint64_t slot = 200000+10000*i;
        const uint64_t gpu = slot+6000+(i%8==0 ? 3000 : 0);
        s = (M7WholeTiming){.next={i,900*i,0,1},.receive=slot-3000,.assembled=slot};
        m7_trials_slot(t,i,slot,0);
        m7_trials_submit(t,i,&s,0,slot+10000,slot+100,slot+1000,10000);
        if (i%2) m7_trials_gpu(t,i,gpu,&control,0);
        m7_trials_display(t,i,gpu+4000,10000,&control,0);
        if (!(i%2)) m7_trials_gpu(t,i,gpu,&control,0);
        m7_trials_gpu(t,i,gpu+9999,&control,0);
    }
    assert(t->run.misses && !t->run.waiting && t->run.comparisons==511);
    assert(t->run.floor_age==9900 && t->run.min_tail==4000);
    // 5.9 ms execution and 4 ms scanout leave just 100 us of hold.
    assert(m7_delay_p95(&t->run.latency)==100);
    assert(m7_trial_age(t,t->run.selected)==13000);
    assert(m7_trials_next(t,10000,t->run.flip)==10125);
    assert(m7_trials_next(t,10000,t->run.flip+M7_VRR_FEEDBACK_STALE_US)==10000);
    const uint64_t now = t->run.flip;
    clock = (M7AdaptiveFifo){.source={512,460800,0,1},.age=10000,.deadline=now,.interval=10000};
    s = (M7WholeTiming){.next={513,461700,0,1},.receive=now-3000,.assembled=now};
    // The source correction already spent 450 of the 500 us.
    m7_trials_slot(t,513,now+450,0);
    assert(m7_trials_plan(t,&clock,&control,&s,&t->window,now)==now+10500);
    assert(clock.age==10050);
    s.next.seq++; s.next.rtp+=900;
    s.receive+=10000; s.assembled+=10000;
    M7AdaptiveFifo preview = clock;
    assert(m7_trials_plan(t,&preview,&control,&s,&t->window,now+10000)>clock.deadline);
    assert(clock.age==10050 && t->slot_seq==513);
    m7_trials_slot(t,514,now+10000,0);
    // Once the measured goal is met, a shallower trial can guide release.
    t->run.severity.loss_us=0;
    clock.age=14000;
    clock.deadline=now+14490;
    clock.interval=10000;
    assert(m7_trials_plan(t,&clock,&control,&s,&t->window,now+10000)==now+23990);
    assert(clock.age==13990);
    m7_trials_reset(t);
    assert(!t->run.latency.count && !t->slot && !t->run.floor_age && !t->run.min_tail);
    free(t);
}

static void latency_goal_test(void)
{
    M7FifoTrials *t = m7_trials_open(m7_predictive_smooth,25000,8333,500,9900,60);
    assert(t);
    m7_trials_use_slots(t,4310);
    M7FifoLatency *w = &t->run.latency;
    t->run.selected = 0; // All deeper modeled scores tie.
    t->run.observed = t->run.comparisons = 100;
    t->run.severity = (M7Severity){101,10000};
    const uint64_t now = 6000000;
    t->run.flip = now;
    for (unsigned i=0; i<40; ++i)
        m7_delay_observe(w,now-40+i,i<2 ? 6000 : 300,12000);
    // Exactly 5% may exceed the limit. Growth does not depend on the
    // model's preferred depth, but pauses on stale GPU or display data.
    assert(m7_delay_p95(w)==300);
    assert(m7_trials_next(t,15000,now)==15125);
    assert(m7_trials_next(t,15000,now+M7_VRR_FEEDBACK_STALE_US)==15000);
    t->run.severity.loss_us=100;
    assert(m7_trials_next(t,15000,now)<=15000);
    t->run.severity.loss_us=101;
    m7_delay_observe(w,now,4310,12000);
    assert(m7_delay_p95(w)==4310 && m7_trials_next(t,15000,now)==15000);
    m7_delay_observe(w,now+1,5310,12000);
    assert(m7_delay_p95(w)==5310 && m7_trials_next(t,17000,now+1)==16975);
    // Expire duplicates at the exact window edge, then wrap the ring.
    m7_delay_observe(w,now+M7_DELAY_WINDOW_US,200,12500);
    assert(w->count==2 && m7_delay_p95(w)==5310);
    for (unsigned i=1; i<=2*M7_DELAY_COUNT; ++i)
        m7_delay_observe(w,now+M7_DELAY_WINDOW_US+1000*i,200+i%20,12500);
    assert(w->count==5000 && m7_delay_p95(w)==218);
    m7_trials_reset(t);
    assert(!w->count && !w->last && !m7_delay_p95(w));
    // A queued decode spends 1 ms behind the preceding GPU job. The
    // paired no-hold replay prices only the 7 ms of new work.
    M7TrialFrame f = {.id=1, .slot=100000, .assembled=100000, .start=105000,
                      .submit=106000, .gpu=113000, .deadline=118000, .age=18000};
    M7TrialEvent e = {.time=118000};
    m7_trials_latency(t,&e,&f,0,6944);
    assert(t->run.immediate==113000);
    f = (M7TrialFrame){.id=2, .slot=110000, .assembled=110000, .start=112000,
                       .submit=118000, .gpu=120000, .deadline=128000, .age=18000};
    e.time=128000;
    m7_trials_latency(t,&e,&f,0,6944);
    assert(t->run.immediate==122000 && m7_delay_p95(w)==6000);
    free(t);

    // Deep FIFO uses the same measured gate. A projection can lower the
    // score but has no matching original from which to infer added delay.
    t = m7_trials_open(m7_predictive_smooth,52776,8333,500,9995,300);
    assert(t);
    t->allowance = 34482;
    M7FifoControl control = {.lead=6700};
    for (unsigned i=1; i<=40; ++i) {
        const uint64_t rx = 1000000+10000*i;
        const M7WholeTiming s = {.next={i,900*i,0,1},.receive=rx,.assembled=rx+3000};
        m7_trials_submit(t,i,&s,0,rx+30000,rx+3000,rx+4000,30000);
        m7_trials_gpu(t,i,rx+8000,&control,-1400);
        m7_trials_display(t,i,rx+28600,10000,&control,-1400);
    }
    assert(t->run.latency.count==40 && m7_trials_met(t));
    assert(m7_trials_next(t,30000,t->run.flip)<=30000);
    m7_trials_display(t,0,t->run.flip+14000,10000,&control,-1400);
    assert(t->run.latency.count==40 && !m7_trials_met(t));
    assert(m7_trials_next(t,30000,t->run.flip)==30125);
    m7_trials_display(t,0,0,0,&control,0);
    assert(!t->run.latency.count && m7_trials_next(t,30000,2000000)==30000);
    free(t);
}

static void timed_slot_tail_test(void)
{
    M7FifoTrials *t = m7_trials_open(m7_predictive_smooth,25000,8333,500,9900,60);
    assert(t);
    m7_trials_use_slots(t,4310);
    M7FifoControl control = {0};
    // Reproduce an early 4.14 ms path followed by 5.4 ms readiness.
    // First show deliberate holds, then late flips. The phase is -1.4 ms.
    for (unsigned i=1; i<=6*M7_ADAPTIVE_BLOCK+1; ++i) {
        const uint64_t slot = 100000+12000*i;
        const uint64_t gpu = slot+6000;
        const int held = i>M7_ADAPTIVE_BLOCK && i<=5*M7_ADAPTIVE_BLOCK;
        const unsigned tail = i<=M7_ADAPTIVE_BLOCK ? 4140 :
            i>6*M7_ADAPTIVE_BLOCK ? 4100 : 5400;
        const uint64_t deadline = gpu+(held ? tail+1400 : 5500);
        M7WholeTiming s = {.next={i,1080*i,0,1},.receive=slot-3000,.assembled=slot};
        m7_trials_slot(t,i,slot,0);
        m7_trials_submit(t,i,&s,0,deadline,slot,slot+1000,deadline-slot);
        m7_trials_display(t,i,gpu+tail,12000,&control,-1400);
        m7_trials_gpu(t,i,gpu,&control,-1400);
        if (i<6*M7_ADAPTIVE_BLOCK) assert(t->run.min_tail==4140);
        if (i==6*M7_ADAPTIVE_BLOCK) {
            assert(t->run.min_tail==5400);
            assert(t->run.immediate==slot+6000+5400);
        }
    }
    assert(t->run.min_tail==4100);
    m7_trials_reset(t);
    assert(!t->run.block_tail && !t->run.prior_tail[0] && !t->run.late_flips);
    free(t);
}

static void trial_history_test(unsigned seconds, unsigned tolerance)
{
    M7FifoTrials *t = m7_trials_open(m7_predictive_at_age, 34482, 8333, tolerance, 9950, seconds);
    M7FifoControl live = {.lead=6800, .service=4500};
    M7PacingScore score = {0};
    assert(t);
    M7WholeTiming s = {.next={1,900,0,1},.receive=100000,.assembled=103000};
    m7_trials_submit(t,1,&s,0,125000,103100,105000,25000);
    m7_trials_display(t,1,125000,0,&live,0);
    m7_trials_display(t,0,135000,0,&live,0);
    assert(t->run.waiting == 2);
    m7_trials_gpu(t,1,109000,&live,0);
    assert(!t->run.waiting && t->run.trial[0].control.projections == 1);
    s = (M7WholeTiming){.next={2,2745,0,1},.receive=120500,.assembled=123500};
    m7_trials_submit(t,2,&s,0,145500,124500,125500,25000);
    m7_trials_gpu(t,2,129500,&live,0);
    m7_trials_display(t,2,145500,10000,&live,0);
    m7_trials_gpu(t,2,129500,&live,0);
    assert(t->run.comparisons == 1 && t->run.misses == 0);
    assert(t->run.trial[0].control.projections == 0);
    m7_trials_display(t,0,156501,10500,&live,0); // 501 us change after exactly 500.
    m7_trials_display(t,0,190000,11001,&live,0); // A large hitch still costs one.
    assert(m7_trials_score(t,190000,&score) && score.display);
    assert(score.eligible == 3 && score.failed == (tolerance==500 ? 2u : 1u));
    assert(score.worst_us == 22498 && score.window_us == seconds*1000000ULL);
    assert(score.failed == t->run.misses);
    M7PacingV1 api = {.size=sizeof(api), .snapshot=snapshot};
    Policy policy = {0};
    struct tracker tracker = {.api=&api,.policy=&policy,.trials=t,.fifo={.age=27054},.smooth_timing=1};
    M7PolicyStats hud;
    M7RepaintStats repaint = {0};
    int32_t flip = -1;
    ml_feedback_snapshot(&tracker,190000,&hud,&flip,&repaint,&score);
    const double lost = 33499. + (tolerance==500 ? 11001./10500. : 0.);
    assert(hud.quality_ppm == (unsigned)(1000000.5-1000000.*lost/55000) && hud.evaluated_us == 65000);
    assert(score.display && score.eligible == 3 && score.failed == t->run.misses);
    M7DisplayHud view = ml_feedback_display_hud(&tracker,190000);
    assert(view.limit_us == 34482 && view.age_us == 27054 && view.smooth);
    assert(view.recent == score.eligible && view.missed == score.failed && view.packet_median_us == 25000);
    assert(view.severity.duration_us == 55000 && view.severity.loss_us == lost);
    assert(view.submit_median_us == 20000 && view.timed && view.buffer_us == -1);
    view = ml_feedback_display_hud(&tracker,190000+M7_VRR_FEEDBACK_STALE_US);
    assert(!view.recent && !view.packet_median_us && view.buffer_us == -1);
    assert(!m7_trials_score(t,190000+M7_VRR_FEEDBACK_STALE_US,&score));
    ml_feedback_snapshot(&tracker,190000+M7_VRR_FEEDBACK_STALE_US,&hud,&flip,&repaint,&score);
    assert(!score.eligible && !hud.quality_ppm && !hud.evaluated_us);
    // A gap cannot create a free pass or a hitch, including after a
    // duplicate callback. Older comparisons expire exactly at the boundary.
    m7_trials_display(t,0,0,0,&live,0);
    m7_trials_display(t,0,185000,0,&live,0);
    m7_trials_display(t,0,145500+t->duration,0,&live,0);
    assert(t->run.comparisons == 2 && !t->run.trial[0].flip);
    m7_trials_display(t,0,156501+t->duration,10000,&live,0);
    // The 190000 us hitch remains in history alongside the new miss.
    assert(t->run.comparisons == 2 && t->run.misses == 2);
    assert(t->run.severity.duration_us == 33499+11001);
    for (unsigned i=0; i<t->count; ++i) {
        assert(t->run.trial[i].severity.duration_us == t->run.severity.duration_us);
        assert(t->run.trial[i].severity.loss_us == t->run.severity.loss_us);
    }
    view = ml_feedback_display_hud(&tracker,156501+t->duration);
    assert(view.recent == 1 && view.missed == 1 && !view.packet_median_us && view.buffer_us == -1);
    m7_trials_reset(t);
    assert(!t->run.size && !t->run.comparisons && !t->run.misses);
    assert(!m7_trials_score(t,200000+t->duration,&score));
    free(t);
}

static void predictive_feedback_test(void)
{
    M7FifoControl p = {0};
    m7_fifo_service(&p, 1000, 6000, 6800);
    assert(p.service==5000);
    m7_fifo_service(&p, 3000, 11000, 6800);
    assert(p.service==5000); // 3 ms spent queued behind the previous draw.
    m7_fifo_service(&p, 0, 18000, 6800);
    assert(p.completed==18000 && p.service==5000); // Pair interpolation.
    m7_fifo_service(&p, 12000, 16700, 7800);
    assert(p.completed==18000 && p.lead==6800); // Stale query.
    m7_fifo_service(&p, 17000, 24600, 6800);
    assert(p.service==5100);
    M7AdaptiveFifo clock = {.samples=M7_ADAPTIVE_BLOCK};
    M7FifoWindow window = {.refresh=8333, .tolerance=500};
    M7WholeTiming input = {.assembled=25000};
    assert(m7_fifo_earliest(&clock,&p,&input,&window)==25000+5100+6944);
    m7_fifo_displayed(&p,10000,10000,500,9950);
    m7_fifo_displayed(&p,20000,10000,500,9950);
    m7_fifo_displayed(&p,30500,10000,500,9950);
    assert(!p.pressure); // A difference of exactly 500 us is in band.
    m7_fifo_displayed(&p,41501,10500,500,9950);
    assert(!p.pressure); // One microsecond of excess is below the allowed loss.
    m7_fifo_displayed(&p,71501,10000,500,9950);
    assert(p.pressure==29850); // Three intended periods on screen, fully lost.
    m7_fifo_displayed(&p,0,10000,500,9950);
    m7_fifo_displayed(&p,100000,10000,500,9950);
    m7_fifo_displayed(&p,110000,0,500,9950);
    assert(p.pressure==29850);
    m7_fifo_displayed(&p,120000,10000,500,9950);
    assert(p.pressure==29800);
    m7_fifo_displayed(&p,110000,0,500,9950);
    assert(!p.flip && !p.interval);
    m7_fifo_displayed(&p,130000,10000,500,9950);
    m7_fifo_displayed(&p,140000,0,500,9950);
    assert(p.pressure==29800);

    assert(m7_fifo_limit(116,120,4000)==34482);
    assert(m7_fifo_limit(116,120,6000)==51724);
    assert(!m7_fifo_limit(116,120,6001) && !m7_fifo_limit(120,120,4000));
    assert(!m7_fifo_limit(116,120,2500));
    assert(m7_fifo_limit(60,120,6000)<=M7_FIFO_MAX_AGE_US);
    assert(!m7_fifo_lookahead(10000,22000,13000,8333));
    assert(!m7_fifo_lookahead(10000,45000,24000,8333));
    assert(m7_fifo_lookahead(10000,45000,13000,8333)==18000);

    M7WholeTiming source = {.next={UINT32_MAX,UINT32_MAX-449,0,1}};
    assert(m7_fifo_forecast(&source,450)==10000);
    assert(!m7_fifo_forecast(&source,0));
    assert(!m7_fifo_forecast(&source,(9ULL<<32)|450));
    assert(!m7_fifo_forecast(&source,(1ULL<<32)|10000));

    // Display time and motion time can differ. An advance belongs only
    // to the first projection. Further samples use the previous handoff.
    M7ProjectionSlot slot = m7_fifo_projection(&p,(M7ProjectionSlot){0},100000,110000,8500,400);
    assert(slot.interval==10400 && p.projections==1);
    slot = m7_fifo_projection(&p,slot,100000,119000,8500,0);
    assert(slot.interval==9000 && p.projections==2);
}

static uint64_t test_header(uint32_t sequence, uint32_t rtp, uint64_t by)
{
    assert(by > client_time && by <= client_time+5000);
    return ((uint64_t)(sequence+1)<<32) | (rtp+1350);
}

static void predictive_worker_test(void)
{
    const uint64_t start = client_time;
    for (int repair=0; repair<=1; ++repair) {
        struct tracker t = {.swap_mode=repair, .rtp_valid=1, .refresh_us=8333, .flip_tolerance=500,
            .goal_bp=9950, .fifo_limit=51724, .fifo_extra=9482, .playout=m7_playout_advance,
            .adaptive_playout=m7_adaptive_advance, .predictive_playout=m7_predictive_advance};
        if (repair) {
            t.fifo_playout = m7_fifo_advance;
            t.buffered_playout = m7_buffered_advance;
        }
        for (uint32_t i=1; i<=12; ++i) {
            client_time = start+i*10000;
            t.schedule.next = (M7Motion){i,900*i,0,1};
            t.schedule.receive = client_time-4000;
            t.schedule.assembled = client_time-500;
            M7AdaptiveFifo previous;
            M7FifoControl control;
            memcpy(&previous, &t.fifo, sizeof(previous));
            memcpy(&control, &t.control, sizeof(control));
            assert(ml_feedback_lookahead(&t,client_time)>client_time);
            assert(!memcmp(&previous,&t.fifo,sizeof(previous)) && !memcmp(&control,&t.control,sizeof(control)));
            ml_feedback_arm(&t,NULL,i,0,0,0,test_header);
            assert(!t.job.header);
            uint64_t due = ml_feedback_worker_gate(&t);
            assert(due>client_time && due<=t.schedule.receive+t.fifo_limit);
            assert((t.job.header>>32)==i+1 && t.fifo.source.seq==i);
            if (i>1) assert(ml_feedback_fifo_interval(&t)>=8333);
            t.schedule.sent = t.schedule.next;
        }
        // A pending projection is part of the display clock only. Neither
        // an interpolation preview nor a second hint may consume its slot.
        const uint64_t base = t.fifo.deadline;
        t.projection = m7_fifo_projection(&t.control,t.projection,base,base+10000,9000,0);
        assert(!ml_feedback_lookahead(&t,client_time));
        t.schedule.next = (M7Motion){14,12600,0,1};
        t.schedule.receive += 20000;
        t.schedule.assembled += 20000;
        client_time += 20000;
        uint64_t due = ml_feedback_release(&t,0,client_time,0,0,0);
        assert(!t.projection.deadline && !t.control.projections && t.fifo.source.seq==14);
        assert(due>=base+18333 && due<=t.schedule.receive+t.fifo_limit);
        t.control.pressure = M7_FIFO_PRESSURE_MAX;
        t.schedule.next.hdr = 1;
        assert(ml_feedback_release(&t,0,client_time,0,0,0));
        assert(!t.control.pressure && !ml_feedback_fifo_interval(&t));
        assert(!ml_feedback_release(&t,0,t.schedule.receive+t.fifo_limit,0,0,0));
        assert(!t.fifo.age && !t.control.arrival);
        reset_policy(&t);
        assert(!t.fifo.deadline && !t.control.scan && !t.control.flip);
    }
    client_time = start;
}

static void adaptive_projection_test(void)
{
    // Two insertions in one source interval. The second is the anchor for
    // display spacing, but neither consumes an original or a GPU observation.
    struct tracker t = {.swap_mode=1, .rtp_valid=1, .refresh_us=8333, .flip_tolerance=500,
        .goal_bp=9950, .fifo_extra=9482, .playout=m7_playout_advance,
        .adaptive_playout=m7_adaptive_advance, .fifo_playout=m7_fifo_advance,
        .buffered_playout=m7_buffered_advance};
    const M7AdaptiveFifo prior = {.source={1,900,0,1}, .deadline=100000, .interval=10000, .age=27000};
    t.fifo = prior;
    t.fifo_clock.cursor.deadline = prior.deadline;
    t.schedule.sent = prior.source;
    t.schedule.next = (M7Motion){2,3600,0,1};
    t.schedule.receive = 103000;
    t.schedule.assembled = 107000;
    t.projection = (M7ProjectionSlot){120000,10000};
    M7FrameMeta f = {.tags={2,3600,1,0}, .receive_us=103000, .reassembled_us=107000};
    uint64_t floor=0;
    assert(!ml_feedback_pair_target(&t,&f,108000,&floor));
    assert(t.fifo.deadline==100000 && t.projection.deadline==120000);
    assert(ml_feedback_release(&t,0,108000,0,0,0)==130000);
    assert(t.fifo.interval==10000 && t.fifo.source.seq==2 && !t.fifo.samples);
    assert(!t.projection.deadline && t.fifo_clock.cursor.deadline==130000);

    // An infeasible slot cannot extend first-packet age. Ignore stale
    // projection state across a format change, expiry and surface reset.
    t.fifo = prior;
    t.projection = (M7ProjectionSlot){135000,10000};
    assert(ml_feedback_release(&t,0,108000,0,0,0)==137482);
    assert(t.fifo.interval==8333);
    t.fifo = prior;
    t.schedule.next.hdr = 1;
    t.projection = (M7ProjectionSlot){135000,10000};
    assert(ml_feedback_release(&t,0,108000,0,0,0)==130370);
    t.projection = (M7ProjectionSlot){135000,10000};
    assert(!ml_feedback_release(&t,0,137482,0,0,0));
    assert(!t.projection.deadline);
    t.projection = (M7ProjectionSlot){135000,10000};
    reset_policy(&t);
    assert(!t.projection.deadline);
}

static void adaptive_fifo_test(void)
{
    // A late body consumes the release margin on a perfectly regular
    // source. Recover in this slot. An early body at the age limit should
    // drain at panel cadence rather than following the packet timestamp.
    M7AdaptiveFifo prior = {.source={1,900,0,1}, .deadline=100000, .interval=10000, .age=27000};
    M7WholeTiming source = {.next={2,1800,0,1}, .receive=83000, .assembled=101000};
    M7AdaptiveFifo clock = prior;
    assert(m7_adaptive_advance(&clock,&source,101500,34482,8333,500)==112999);
    source.receive=75000;
    source.assembled=79000;
    clock=prior;
    assert(m7_adaptive_advance(&clock,&source,80500,34482,8333,500)==108333);
    assert(!m7_adaptive_advance(&clock,&source,109482,34482,8333,500));
    assert(!clock.deadline && !clock.age);
    for (int repair=0; repair<=1; ++repair) {
        struct tracker t = {.swap_mode=repair, .rtp_valid=1, .refresh_us=8333,
            .flip_tolerance=500, .goal_bp=9950, .fifo_extra=9482,
            .playout=m7_playout_advance, .adaptive_playout=m7_adaptive_advance};
        if (repair) {
            t.fifo_playout = m7_fifo_advance;
            t.buffered_playout = m7_buffered_advance;
        }
        uint64_t last=0, gap=0;
        for (unsigned i=1; i<=2400; ++i) {
            uint64_t rx = 1000000+10000*i;
            t.schedule.next = (M7Motion){i,UINT32_MAX-90000+900*i,0,1};
            t.schedule.receive = rx;
            t.schedule.assembled = rx+3000;
            uint64_t preview=0, floor=0;
            if (repair && last) {
                M7FrameMeta f = {.tags={i,t.schedule.next.rtp,1,0},
                    .receive_us=rx,.reassembled_us=rx+3000};
                preview=ml_feedback_pair_target(&t,&f,rx+3300,&floor);
                assert(t.fifo.deadline==last && floor==last+8333);
            }
            uint64_t due=ml_feedback_release(&t,0,rx+3300,0,0,0);
            assert(due>rx+3300 && due<=rx+34482);
            if (last) {
                if (repair) assert(preview==due);
                if (gap) assert(llabs((int64_t)(due-last)-(int64_t)gap)<=250);
                gap=due-last;
            }
            last=due;
            t.schedule.sent=t.schedule.next;
            t.ready.pending[i%M7_READY_PENDING]=(M7ReadySample){.id=i,.target=due,
                .base=due,.receive=rx,.age=t.fifo.age};
            uint64_t gpu=rx+(i==100 ? 23000 : 9000);
            ml_feedback_ready(&t,i,gpu,1000);
            ml_feedback_ready(&t,i,gpu+1,1000);
            if (i==100) assert(t.fifo.count==100%M7_ADAPTIVE_BLOCK);
            if (i==300) assert(t.fifo.age==28649);
        }
        assert(t.fifo.age<20000);
        if (repair) {
            uint64_t before=t.fifo.deadline;
            ml_feedback_late_receipt(&t,2401,t.fifo.source.rtp+900,25010000,25025000,6000);
            assert(t.fifo.deadline==before && t.fifo.peak>=29000);
        }
        reset_policy(&t);
        assert(!t.fifo.deadline && !t.fifo.age && !t.fifo.samples);
    }
}

static void repair_service_budget(void)
{
    struct tracker t = {.swap_mode=1, .fifo_playout=m7_fifo_advance, .rtp_valid=1,
                        .refresh_us=8333, .flip_tolerance=500, .fifo_hold=m7_fifo_hold(116,120,1000)};
    t.ready.calibrated = 6750;
    uint64_t last = 0;
    for (unsigned i=1; i<=160; ++i) {
        uint64_t now = 1000000 + i*10000;
        t.schedule.receive = now-4000;
        t.schedule.assembled = now;
        t.schedule.next = (M7Motion){i,i*900,0,1};
        ml_feedback_gpu_service(&t, i==12 ? 16000 : 2300, 1100, 9000, now);
        uint64_t due = ml_feedback_release(&t,0,now+100,0,0,0);
        if (last) assert(due-last >= 10000 && due-last <= 10125);
        if (i<16) assert(due == now+10220);
        if (i>100) assert(due == now+8620+3400+6750);
        assert(due <= t.schedule.receive+M7_REPAIR_AGE_US);
        assert(ml_feedback_preview(&t,10000)==due+10000);
        last = due;
    }
    reset_policy(&t);
    assert(!t.service_offset && !t.normal_service && !t.service_count);
}

// Deliver a hardware flip through the worker gate before admitting another commit.
static void retire_fifo(struct fixture *f, struct tracker *t, unsigned index, uint64_t age)
{
    assert(queue_full(t) && t->outstanding == 1 && t->high_water == 1);
    assert(wl_display_flush(f->client) >= 0);
    assert(!wl_event_loop_dispatch(wl_display_get_event_loop(f->server), 0));
    struct timespec ts;
    assert(f->requests == index+1 && !clock_gettime(CLOCK_MONOTONIC, &ts));
    send_flip(f, index, ts.tv_sec*1000000ULL + ts.tv_nsec/1000 - age);
    wl_display_flush_clients(f->server);
    // Keep a fixed callback clock across the batch. SDL has read the
    // events, but only the gate can dispatch them on the private queue.
    assert(wl_display_prepare_read_queue(f->client, t->queue) == 0);
    assert(wl_display_read_events(f->client) == 0);
    ml_feedback_gate(t, &observed);
    assert(!queue_full(t) && !t->timeouts && !t->pending_id);
}

static void timed_fifo(struct fixture *f, struct wl_surface *surface)
{
    f->requests = 0;
    struct tracker *t = open_tracker(NULL, f->client, surface);
    assert(t);
    pump(f, t);
    pump(f, t);
    assert(!t->log_frames);
    t->scheduled = t->adaptive = t->swap_mode = 1;
    t->flip_tolerance = 500;
    // Start at 60 Hz, then learn the 120 Hz output from feedback. Put
    // the first release inside the watchdog while allowing four timestamps
    // in the past relative to the fixture's fixed observation clock.
    t->refresh_us = 16666;
    t->playout = m7_playout_advance;
    t->fifo_playout = m7_fifo_advance;
    t->fifo_hold = m7_fifo_hold(116, 120, 4000);
    t->schedule.reserve = 12000;
    t->schedule.next = (M7Motion){0,0,0,0};
    t->rtp_valid = 1;
    t->schedule.receive = 4910000;
    t->schedule.assembled = 4914000;
    assert(ml_feedback_release(t, 0, 4915000, 0, 0, 0) == 4935000);
    assert(!t->schedule.next.valid && t->fifo_clock.cursor.deadline == 4935000);
    for (unsigned i=1; i<=2; ++i) {
        client_time = 4938000 + i*10000;
        t->schedule.next = (M7Motion){i,900*i,0,1};
        t->target = client_time+5000;
        ml_feedback_gate(t, &observed);
        ml_feedback_request(t, i);
        ml_feedback_commit(t, i, client_time, 0);
        ml_feedback_request(t, i+1);
        assert(t->requested == i);
        ml_feedback_ready(t, i, client_time+3000, 1000);
        client_time = 5000000;
        retire_fifo(f, t, i-1, 55000-i*10000);
        assert(t->whole.last.seq == i);
        if (i == 1) assert(t->delay_accepted == 1 && t->ready.count == 1);
    }
    assert(t->ready.count == 2);
    assert(t->whole.last.seq == 2 && t->whole.ordinary == 1 && !t->outstanding);
    // Two swaps share a public ID. Correlate by proxy, preserving durations.
    client_time = 4966000;
    ml_feedback_request_projection(t, 10000, 4970000, 3);
    client_time = 5000000;
    retire_fifo(f, t, 2, 25000);
    client_time = 4976000;
    ml_feedback_request_projection(t, 15000, 4985000, 4);
    client_time = 5000000;
    retire_fifo(f, t, 3, 10000);
    assert(t->whole.to_swap == 2 && t->whole.last.rtp == 4050);
    assert(t->delay_accepted == 2 && !t->pending_id && !t->outstanding);
    // A deeper surface still permits only one pending commit. Use real
    // deadlines and retire work by ID, including a duplicate GPU query.
    ml_feedback_suspend(t);
    t->buffered_playout = m7_buffered_advance;
    t->fifo_extra = m7_fifo_extra(116, 120, 4000);
    t->refresh_us = 8333;
    for (unsigned i = 5; i <= 7; ++i) {
        t->schedule.next = (M7Motion){i,900*i,0,1};
        t->schedule.receive = 4950000 + 10000*i;
        t->schedule.assembled = t->schedule.receive + 4000;
        client_time = t->schedule.assembled + 500;
        ml_feedback_gate(t, &observed);
        ml_feedback_release(t, 0, client_time, 0, 0, 0);
        ml_feedback_request(t, i);
        ml_feedback_commit(t, i, client_time, 0);
        assert(!ml_feedback_gap_refresh(t));
        client_time = 5040000;
        retire_fifo(f, t, i-1, 80000-i*10000);
        assert(t->whole.last.seq == i);
    }
    ml_feedback_ready(t, 5, 5022000, 1000);
    ml_feedback_ready(t, 5, 5023000, 1000);
    assert(t->buffer.peak == 5333 && !t->buffer.second);
    ml_feedback_ready(t, 6, 5032000, 1000);
    assert(t->buffer.second == 5333);
    assert(ml_feedback_gap_refresh(t) == 8333);
    t->schedule.next = (M7Motion){8,7200,0,1};
    t->schedule.receive = 5030000;
    t->schedule.assembled = 5034000;
    M7FrameMeta picture = {.tags={8,7200,1,0}, .receive_us=5030000, .reassembled_us=5034000};
    uint64_t floor = 0;
    assert(ml_feedback_pair_target(t, &picture, 5035000, &floor) == 5055125);
    assert(floor == 5053333);
    ml_feedback_arm(t, NULL, 8, 0, 0, 90, 0);
    assert(ml_feedback_release(t, 0, 5035000, 0, 0, 0) == 5054125);
    assert(ml_feedback_preview(t, 10000) == 5065125);
    ml_feedback_suspend(t);
    assert(!t->buffer.epoch && !t->buffer.offset);
    assert(!ml_feedback_gap_refresh(t));
    assert(!t->outstanding && !t->pending_id && !t->fifo_clock.cursor.deadline && !t->whole.flip);
    assert(!t->ready.count && !ml_feedback_ready_lead(t));
    ml_feedback_close(t);
}

static void matched_handoff_clock(void)
{
    struct tracker t = {.swap_mode=1, .flip_tolerance=500};
    for (unsigned i=1; i<=4; ++i) {
        uint64_t target = i*10000;
        uint64_t submit = i==3 ? target+600 : target-1500;
        uint64_t flip = target + (i==1 ? 2000 : 2800);
        t.pending_id = i;
        t.sent = (M7FlipSlot){.id=i, .submit=submit, .target=target};
        t.schedule.sent = (M7Motion){i, i*900, 1, 1};
        m7_fixed_submit(&t.flips, i, i, 0, submit, 0);
        observe_flip(&t, i, flip, 0, flip-100);
        t.sent.target = 0; // A subsequent commit must not alter the sample.
        retire_flip(&t, flip+100);
    }
    assert(t.handoff_pairs == 3 && t.handoff_misses == 2);
    assert(t.whole.ordinary_misses == 1 && t.flip_only_misses == 1);
}

static void ordinary_hud_test(void)
{
    struct tracker t = {.adaptive=1, .smooth_timing=1, .hud_tolerance=500};
    uint64_t stamp = 100000;
    const unsigned gaps[] = {0,10000,10500,9499};
    for (unsigned i=0;i<4;++i) {
        stamp += gaps[i];
        t.hud_packets[i+1] = (struct hud_packet){.id=i+1,.receive=stamp-7000,
            .previous=i,.motion={i,UINT32_MAX-899+i*900,0,1}};
        m7_fixed_submit(&t.flips,i+1,i+1,0,stamp-3000,0);
        hud_flip_record(&t,i+1,stamp);
    }
    M7DisplayHud v = ml_feedback_display_hud(&t,stamp);
    assert(!v.limit_us && v.smooth && v.recent==3 && v.missed==1);
    assert(v.packet_median_us==7000 && v.submit_median_us==3000);
    v = ml_feedback_display_hud(&t,stamp+M7_VRR_FEEDBACK_STALE_US);
    assert(!v.recent && !v.packet_median_us);
    // Keep one fresh baseline. No pair bridges a feedback hole, and a
    // previous failure expires exactly five seconds after its ending flip.
    hud_flip_record(&t,0,0);
    hud_flip_record(&t,4,stamp+4999999);
    v = ml_feedback_display_hud(&t,stamp+4999999);
    assert(v.recent==1 && v.missed==1);
    v = ml_feedback_display_hud(&t,stamp+5000000);
    assert(!v.recent && !v.missed);
}

static uint64_t intended_interval(Policy *p)
{
    // Intervals reflect the provider's accepted source smoothing, even if
    // feedback comes after another original with a different reference.
    const unsigned intervals[] = {0,0,8600,10200,8500,10000,10000,10000,0,10000,10000};
    return intervals[p->committed];
}

static void source_relative_hud_test(int fifo)
{
    Policy policy = {0};
    M7PacingV1 api = {.size=sizeof(api),.commit=committed,.intended_interval=intended_interval};
    struct tracker t = {.adaptive=1,.hud_tolerance=500,.smooth_timing=1,.api=&api,.policy=&policy};
    if (fifo) {
        t.trials = m7_trials_open(m7_predictive_smooth,34482,8333,500,9950,120);
        assert(t.trials);
    }
    // Genuine host change, both edges of tolerance, a one-us excess, an
    // ineligible interval, and an invalid source. Use a late commit clock
    // unrelated to either the actual flip or the intended source gap.
    const unsigned gaps[] = {0,0,8600,10200,9000,9500,10501,10000,10000,10000,10000};
    const unsigned ticks[] = {0,0,774,918,720,900,900,900,900,900,900};
    uint64_t stamp=100000;
    uint32_t rtp=0;
    for (unsigned i=1;i<=10;++i) {
        const uint64_t submit=60000+i*10000;
        rtp+=ticks[i];
        t.hud_motion = (M7Motion){i,rtp,0,i!=9};
        t.target=submit+4300;
        ml_feedback_commit(&t,i,submit,0);
        if (i==1) continue;
        const unsigned id=i-1;
        stamp+=gaps[id];
        unsigned step = hud_flip_record(&t,id,stamp);
        m7_trials_display(t.trials,id,stamp,step,&t.control,0);
        const M7DisplayHud hud=ml_feedback_display_hud(&t,stamp);
        assert(hud.recent == (id<=7 ? id-1 : 6));
        assert(hud.missed == (id>=6));
        if (fifo) assert(t.trials->run.observed == hud.recent && t.trials->run.misses == hud.missed);
    }
    unsigned step = hud_flip_record(&t,10,stamp+10000);
    m7_trials_display(t.trials,10,stamp+10000,step,&t.control,0);
    assert(ml_feedback_display_hud(&t,stamp+10000).recent==6);
    if (fifo) assert(t.trials->run.observed==6 && t.trials->run.misses==1);
    whole_feedback(&t,0,0);
    assert(!ml_feedback_display_hud(&t,stamp+10000).recent);
    free(t.trials);
}

static void buffer_hud_test(void)
{
    struct tracker t = {.adaptive=1, .playout=m7_playout_advance, .refresh_us=8333};
    const uint64_t start = 1000000;
    // Flip 1.45 ms before the request, or at least 5.25 ms after GPU completion.
    // Low and Balanced both fit. A deeper request adds just the excess.
    const unsigned requests[] = {4300, 8200, 13700};
    for (unsigned mode=0; mode<3; ++mode) {
        reset_policy(&t);
        t.ready.min_phase = -1450;
        t.ready.min_tail = 5250;
        assert(ml_feedback_display_hud(&t,start).buffer_us < 0);
        for (unsigned i=1; i<=650; ++i) {
            const uint64_t submit = start + i*8621;
            const uint64_t gpu = submit+2000;
            const uint64_t flip = gpu+5250+(mode==2 ? 5000 : 0);
            t.hud_receive = submit-3000;
            t.target = submit+requests[mode];
            ml_feedback_commit(&t,i,submit,0);
            if (i%2) ml_feedback_ready(&t,i,gpu,0);
            hud_flip_record(&t,i,flip);
            ml_feedback_ready(&t,i+HUD_N,gpu-500,0); // wrong ID
            ml_feedback_ready(&t,i,gpu,0);
            ml_feedback_ready(&t,i,gpu+500,0); // duplicate
            if (i==1 || i==650) {
                M7DisplayHud hud = ml_feedback_display_hud(&t,flip);
                assert(hud.timed && hud.buffer_us == (mode==2 ? 5000 : 0));
                assert(ml_feedback_display_hud(&t,flip+M7_VRR_FEEDBACK_STALE_US).buffer_us < 0);
            }
        }
    }
    // A long stall, or a projection which already occupies the display,
    // cannot be attributed to the buffer. A missing GPU result stays unknown.
    reset_policy(&t);
    t.ready.min_tail = 5000;
    t.hud_receive = start-1000;
    t.target = start+5000;
    ml_feedback_commit(&t,1,start,0);
    hud_flip_record(&t,1,start+18000);
    assert(hud_buffer_us(&t,start+18000) < 0);
    ml_feedback_ready(&t,1,start+2000,0);
    assert(hud_buffer_us(&t,start+18000) == 0);
    hud_flip_record(&t,0,start+6000000);
    t.hud_receive = start+5999000;
    t.target = start+6008000;
    ml_feedback_commit(&t,2,start+6000000,0);
    ml_feedback_ready(&t,2,start+6001000,0);
    hud_flip_record(&t,2,start+6008333);
    assert(hud_buffer_us(&t,start+6008333) == 0);
    reset_policy(&t);
    assert(hud_buffer_us(&t,start+6008333) < 0);

    // Both streams have a 2 ms hold after readiness. In the second
    // stream a previous timed commit also holds up decode by 6 ms.
    // Fixed submission/GPU timestamps would hide the entire difference.
    for (int deep=0; deep<=1; ++deep) {
        t.trials = m7_trials_open(m7_predictive_smooth,deep ? 52776 : 25000,8333,500,9950,120);
        assert(t.trials);
        if (deep) t.trials->allowance = 34482;
        else m7_trials_use_slots(t.trials,8620);
        M7FifoControl live = {.lead=5000};
        for (unsigned wait=0; wait<=6000; wait+=6000) {
            m7_trials_reset(t.trials);
            assert(hud_buffer_us(&t,start)<0);
            for (unsigned i=1; i<=40; ++i) {
                const uint64_t rx = start+12000*i;
                const M7WholeTiming s = {.next={i,1080*i,0,1},.receive=rx,.assembled=rx+3000};
                const uint64_t decode = s.assembled+wait;
                const uint64_t gpu = decode+7000;
                // Calibrate on an unheld original, then hold by 2 ms.
                const uint64_t at = gpu+5000+(i>1 ? 2000 : 0);
                m7_trials_slot(t.trials,i,s.assembled,0);
                m7_trials_submit(t.trials,i,&s,0,at,decode,gpu,at-(deep ? rx : s.assembled));
                m7_trials_display(t.trials,i,at,12000,&live,0);
                if (i==1) assert(ml_feedback_display_hud(&t,at).buffer_us<0);
                m7_trials_gpu(t.trials,i,gpu,&live,0);
            }
            const uint64_t at = t.trials->run.flip;
            t.trials->run.min_tail = 4100; // Do not reprice retired samples.
            assert(ml_feedback_display_hud(&t,at).buffer_us==(int32_t)wait+2000);
            assert(m7_delay_p95(&t.trials->run.latency)==wait+2000);
            m7_trials_display(t.trials,0,at+M7_VRR_FEEDBACK_STALE_US,12000,&live,0);
            assert(ml_feedback_display_hud(&t,t.trials->run.flip).buffer_us<0);
        }
        free(t.trials);
    }
}

static void timed_slot_provider_test(const char *path)
{
    void *module = dlopen(path,RTLD_NOW|RTLD_LOCAL);
    assert(module);
    M7GetPacingV1 query = (M7GetPacingV1)dlsym(module,"m7_get_pacing_v1");
    assert(query && m7_pacing_has_timed_slot(query()));
    const int32_t presets[][6] = {
        {1,500,9900,120,500,1}, {1,1000,9950,120,500,1}, {1,4000,9995,120,500,1}
    };
    const uint64_t start = client_time;
    for (unsigned mode=0; mode<3; ++mode) for (int repair=0; repair<=1; ++repair) {
        const int32_t *settings = presets[mode];
        const int budget = settings[1];
        struct tracker t = {.module=module, .api=query(), .scheduled=1, .adaptive=1, .worker=1,
            .swap_mode=repair, .smooth_timing=1, .refresh_us=8333, .flip_tolerance=500,
            .goal_bp=settings[2], .history_seconds=120, .fifo_allowance=1000ULL*budget/116,
            .fifo_limit=m7_fifo_limit(116,120,budget), .fifo_extra=m7_fifo_extra(116,120,budget),
            .fifo_hold=m7_fifo_hold(116,120,budget)};
        t.policy = t.api->open(116,120,1,1,1,M7_FIXED_ONE_PENDING,settings);
        assert(t.policy && !ml_feedback_enable_playout(&t,2));
        assert(ml_feedback_enable_playout(&t,repair ? 3 : 5)==2 && t.trials && t.trials->slots);
        assert(t.trials->allowance==1000ULL*budget/116 && t.fifo_limit==m7_fifo_capacity(8333));
        assert(!!t.buffered_playout==repair);
        for (unsigned i=1; i<=4; ++i) {
            client_time = start+8622*i;
            M7FrameMeta meta = {.tags={i,776*i,1,0}, .receive_us=client_time-4000,
                                .reassembled_us=client_time-1000,.decode_submit_us=client_time-900};
            uint64_t target = ml_feedback_plan(&t,&meta,client_time,client_time,0,0,0,0,0);
            uint64_t due = ml_feedback_release(&t,target,client_time,0,0,0);
            assert(due<=meta.receive_us+t.fifo_limit);
            if (i>1) assert(t.trials->slot && t.trials->slot_seq==i && due>client_time);
            t.api->commit(t.policy,i,client_time,1,t.latch,due);
        }
        // An offset near 25 ms used to turn every deadline into receive+25 ms.
        // The same slot must survive different arrival jitter on all presets.
        for (unsigned early=3000; early<=4500; early+=1500) {
            const uint64_t slot = client_time+10000;
            M7WholeTiming s = {.next={5,3880,0,1},.receive=slot-early,.assembled=slot};
            M7AdaptiveFifo clock = {.age=25000};
            m7_trials_slot(t.trials,5,slot,0);
            assert(m7_trials_plan(t.trials,&clock,&t.control,&s,&t.trials->window,slot+1000)==slot+25000);
        }
        t.fifo.age = m7_trial_age(t.trials,t.trials->count-1);
        assert(t.fifo.age==40000);
        t.control.flip = client_time;
        assert(ml_feedback_queue_horizon(&t)==M7_REPAIR_AGE_US);
        client_time += M7_VRR_FEEDBACK_STALE_US;
        assert(ml_feedback_queue_horizon(&t)==t.api->queue_horizon(t.policy,client_time));
        t.api->close(t.policy);
        free(t.trials);
    }
    client_time = start;
    dlclose(module);
}

int main(int argc, char **argv)
{
    buffer_hud_test();
    ordinary_hud_test();
    source_relative_hud_test(0);
    source_relative_hud_test(1);
    matched_handoff_clock();
    early_hardware_event();
    struct tracker t = {.refresh_us=8333, .flip_tolerance=500};
    assert(ml_feedback_swap_release(&t, 110000, 115800) == 110000);
    t.schedule.clock = (M7WholeClock){.samples=M7_WHOLE_WARMUP, .previous=105800, .delay=5000};
    assert(ml_feedback_swap_release(&t, 110000, 115800) == 110500);
    assert(ml_feedback_swap_release(&t, 111000, 115800) == 110800);
    assert(ml_feedback_swap_release(&t, 112000, 115800) == 111500);
    assert(ml_feedback_swap_release(&t, 110000, 114133) == 110000);
    assert(ml_feedback_swap_release(&t, 110000, 0) == 110000);
    adaptive_goal_test();
    smooth_near_refresh_test();
    predictive_goal_test(4000);
    predictive_goal_test(5500);
    predictive_goal_test(6000);
    trial_choice_test();
    timed_slot_test();
    timed_slot_tail_test();
    latency_goal_test();
    if (argc>1) timed_slot_provider_test(argv[1]);
    trial_history_test(10,500);
    trial_history_test(120,550);
    trial_history_test(300,500);
    predictive_feedback_test();
    predictive_worker_test();
    adaptive_projection_test();
    adaptive_fifo_test();
    repair_service_budget();
    int sockets[2];
    assert(socketpair(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0, sockets) == 0);
    struct fixture fixture = {
        .server = wl_display_create(),
        .client = wl_display_connect_to_fd(sockets[0]),
    };
    assert(fixture.server && fixture.client);
    struct wl_client *peer = wl_client_create(fixture.server, sockets[1]);
    assert(peer);
    struct wl_proxy *surface = wl_proxy_create((struct wl_proxy *)fixture.client, &wl_surface_interface);
    assert(surface);
    fixture.surface = wl_resource_create(peer, &wl_surface_interface, 1, wl_proxy_get_id(surface));
    assert(fixture.surface);
    assert(wl_global_create(fixture.server, &wp_presentation_interface, 1, &fixture, bind_presentation));
    struct tracker *tracker = open_tracker(NULL, fixture.client, (struct wl_surface *)surface);
    assert(tracker && !tracker->log_frames);
    // Enable before the compositor announces its clock. Reusing the tracker
    // must preserve the original listener and the accounting for pending IDs.
    assert(!ml_feedback_enable_logging(NULL));
    assert(ml_feedback_enable_logging(tracker) && tracker->log_frames);
    ml_feedback_request(tracker, 1);
    assert(tracker->unavailable == 1);
    pump(&fixture, tracker);
    pump(&fixture, tracker);
    assert(tracker->clock_known && tracker->clock == 1);
    for (unsigned i = 2; i <= 10; ++i) {
        ml_feedback_request(tracker, i);
    }
    assert(ml_feedback_enable_logging(tracker));
    assert(tracker->requested == 8 && tracker->capacity == 1);
    assert(wl_display_flush(fixture.client) >= 0);
    assert(wl_event_loop_dispatch(wl_display_get_event_loop(fixture.server), 0) == 0);
    assert(fixture.requests == 8);
    struct timespec ts;
    assert(clock_gettime(CLOCK_MONOTONIC,&ts)==0);
    wp_presentation_feedback_send_presented(fixture.held[0], 0, ts.tv_sec, ts.tv_nsec, 16666667, 0, 45, 7);
    wl_resource_destroy(fixture.held[0]);
    wp_presentation_feedback_send_discarded(fixture.held[1]);
    wl_resource_destroy(fixture.held[1]);
    pump(&fixture, tracker);
    assert(observed.id == 2 && observed.hardware && observed.display <= 5000000 && observed.display > 3000000);
    assert(tracker->presented == 1 && tracker->discarded == 1);
    assert(tracker->hardware == 1 && !tracker->direct);
    assert(!tracker->pending[0].proxy && !tracker->pending[1].proxy);
    for (unsigned i = 2; i < 8; ++i) {
        assert(tracker->pending[i].proxy);
    }
    ml_feedback_suspend(tracker);
    assert(!ml_feedback_enable_logging(tracker));
    assert(tracker->disposed == 6);
    for (unsigned i = 0; i < 8; ++i) {
        assert(!tracker->pending[i].proxy);
    }
    ml_feedback_request(tracker, 11);
    assert(tracker->inactive == 1 && tracker->requested == 8);
    ml_feedback_close(tracker);

    // A scheduled viewer must hold the next commit even with the HUD off.
    fixture.requests = 0;
    tracker = open_tracker(NULL, fixture.client, (struct wl_surface *)surface);
    assert(tracker);
    pump(&fixture, tracker);
    pump(&fixture, tracker);
    assert(!tracker->log_frames);
    tracker->scheduled = 1;
    for (unsigned id=1; id<=3; ++id) {
        ml_feedback_request(tracker,id);
        ml_feedback_request(tracker,id+1);
        assert(tracker->requested == id && tracker->pending_id == id);
        assert(wl_display_flush(fixture.client)>=0);
        assert(wl_event_loop_dispatch(wl_display_get_event_loop(fixture.server),0)==0);
        assert(fixture.requests == id);
        if (id == 3) {
            ml_feedback_suspend(tracker);
            assert(!tracker->pending_id && !tracker->suspended);
            break;
        }
        if (id == 1)
            wp_presentation_feedback_send_presented(fixture.held[0],0,ts.tv_sec,ts.tv_nsec,8333333,0,46,15);
        else
            wp_presentation_feedback_send_discarded(fixture.held[1]);
        wl_resource_destroy(fixture.held[id-1]);
        wl_display_flush_clients(fixture.server);
        assert(wl_display_prepare_read_queue(fixture.client,tracker->queue)==0);
        assert(wl_display_read_events(fixture.client)==0);
        ml_feedback_poll_stats(tracker,NULL);
        assert(!tracker->pending_id && tracker->high_water == 1);
    }
    assert(tracker->presented == 1 && tracker->discarded == 1 && tracker->disposed == 1);
    assert(tracker->hardware == 1 && tracker->direct == 1);
    tracker->period_ns = 8333333;
    record_interval(tracker, 4, 999999999);
    record_interval(tracker, 5, 8333332);
    record_interval(tracker, 5, 24999998);
    assert(tracker->intervals == 2 && tracker->elapsed_ns == 24999999);
    assert(tracker->longest_ns == 16666666 && tracker->long_intervals == 1);
    ml_feedback_suspend(tracker);
    record_interval(tracker, 7, 0);
    assert(tracker->intervals == 2);

    // An inserted picture uses the same one-pending gate, but must never
    // produce a source timing observation or count an unconfirmed attempt.
    tracker->previous_ns = 0;
    ml_feedback_enable_swaps(tracker);
    tracker->flip_tolerance = 500;
    const uint64_t previous_id = observed.id;
    M7DisplayPacing display = ml_feedback_display_pacing(tracker);
    assert(!display.swaps && display.presented == 1);
    ml_feedback_trace_next(tracker, 101);
    // Queue a default-queue event on the same connection as the feedback.
    // Leave both unread until the production gate runs.
    unsigned dispatched = 0;
    struct wl_callback *callback = wl_display_sync(fixture.client);
    assert(callback && !wl_callback_add_listener(callback, &default_listener, &dispatched));
    tracker->refresh_us = 8333;
    ml_feedback_request_swap(tracker, 5010000);
    ml_feedback_request(tracker, 4);
    assert(tracker->pending_id == UINT64_MAX-1 && tracker->requested == 4);
    assert(wl_display_flush(fixture.client) >= 0);
    assert(wl_event_loop_dispatch(wl_display_get_event_loop(fixture.server), 0) == 0);
    assert(fixture.requests == 4 && clock_gettime(CLOCK_MONOTONIC, &ts) == 0);
    wp_presentation_feedback_send_presented(fixture.held[3], 0, ts.tv_sec, ts.tv_nsec, 8333333, 0, 47, 7);
    wl_resource_destroy(fixture.held[3]);
    wl_display_flush_clients(fixture.server);
    ml_feedback_gate(tracker, &observed);
    assert(!pumps && !dispatched && tracker->waits == 1 && !tracker->timeouts);
    assert(wl_display_dispatch_pending(fixture.client) > 0 && dispatched == 1);
    assert(!tracker->pending_id && tracker->high_water == 1 && observed.id == previous_id);
    display = ml_feedback_display_pacing(tracker);
    assert(display.swaps == 1 && display.presented == 2 && !display.evaluated_us);
    assert(tracker->swap_matched == 1 && tracker->swap_early == 1 && !tracker->swap_late);
    assert(tracker->swap_error_us >= 10000);
    assert(tracker->swap_delay_us == 0);
    assert(tracker->swap_submit_lead_us == 10000);
    assert(tracker->visible_id == UINT64_MAX-1);
    ml_feedback_gpu_service(tracker, 2000, 1000, 0, 5000000);
    ml_feedback_gpu_service(tracker, 2000, 1000, 2300, 5000000);
    assert(tracker->swap_gpu_samples == 1 && tracker->swap_gpu_us == 2300);
    // Only a correlated real presentation may set the compositor estimate.
    // Keep scoring the following swap against the original visible target.
    uint64_t real_delay = 0;
    for (int i = 4; i <= 5; ++i) {
        ml_feedback_trace_next(tracker, 98+i);
        if (i == 4) {
            ml_feedback_request(tracker, 5);
            ml_feedback_commit(tracker, 5, 4989000, 4992000);
            assert(tracker->schedule.handoff == 4992000);
            assert(tracker->sent.submit == 4989000);
        } else {
            ml_feedback_request_swap(tracker, 4991000);
        }
        assert(wl_display_flush(fixture.client) >= 0);
        assert(wl_event_loop_dispatch(wl_display_get_event_loop(fixture.server), 0) == 0);
        assert(fixture.requests == (unsigned)i+1 && clock_gettime(CLOCK_MONOTONIC, &ts) == 0);
        wp_presentation_feedback_send_presented(fixture.held[i], 0, ts.tv_sec, ts.tv_nsec, 8333333, 0, 48+i, 7);
        wl_resource_destroy(fixture.held[i]);
        pump(&fixture, tracker);
        if (i == 4) real_delay = tracker->visible_us - 4989000;
        assert(tracker->swap_delay_us == real_delay);
        assert(tracker->flips.matched == 5 && tracker->high_water == 1);
    }
    assert(tracker->swap_matched == 2 && tracker->swap_late == 1 && tracker->swap_early == 1);
    // A callback with no matching submit must not overwrite a recent median
    // or count toward either side of a projection.
    uint64_t delay = tracker->swap_delay_us;
    assert(delay && tracker->delay_accepted == 1 && !tracker->delay_rejected);
    ml_feedback_trace_next(tracker, 104);
    ml_feedback_request(tracker, 7);
    assert(wl_display_flush(fixture.client) >= 0);
    assert(wl_event_loop_dispatch(wl_display_get_event_loop(fixture.server), 0) == 0);
    assert(fixture.requests == 7 && clock_gettime(CLOCK_MONOTONIC, &ts) == 0);
    wp_presentation_feedback_send_presented(fixture.held[6], 0, ts.tv_sec, ts.tv_nsec, 8333333, 0, 55, 7);
    wl_resource_destroy(fixture.held[6]);
    pump(&fixture, tracker);
    assert(tracker->delay_accepted == 1 && tracker->delay_rejected == 1);
    assert(tracker->swap_delay_us == delay && !tracker->whole.flip);
    assert(m7_vrr_submit_to_flip(&tracker->flips, 5250001) < 0);
    ml_feedback_trace_next(tracker, 105);
    ml_feedback_request_swap(tracker, 5010000);
    assert(!tracker->visible_id);
    assert(wl_display_flush(fixture.client) >= 0);
    assert(wl_event_loop_dispatch(wl_display_get_event_loop(fixture.server), 0) == 0);
    wp_presentation_feedback_send_discarded(fixture.held[7]);
    wl_resource_destroy(fixture.held[7]);
    pump(&fixture, tracker);
    assert(!tracker->pending_id && !tracker->visible_id && tracker->swaps == 2);
    // A failed compositor clock read must retain the dispatch timestamp
    // without turning it into a synthetic flip.
    ml_feedback_trace_next(tracker, 106);
    ml_feedback_request(tracker, 9);
    assert(wl_display_flush(fixture.client) >= 0);
    assert(wl_event_loop_dispatch(wl_display_get_event_loop(fixture.server), 0) == 0);
    assert(fixture.requests == 9);
    tracker->clock = UINT32_MAX;
    wp_presentation_feedback_send_presented(fixture.held[8], 0, 5, 123, 8333333, 0, 56, 7);
    wl_resource_destroy(fixture.held[8]);
    pump(&fixture, tracker);
    assert(!tracker->pending_id && !tracker->visible_id);
    ml_feedback_suspend(tracker);
    assert(!tracker->swap_delay_us);
    assert(ml_feedback_release(tracker, 5010000, 5000000, 1600, 0, 5020000) == 5020000);
    assert(ml_feedback_release(tracker, 5010000, 5000000, 1600, 0, 5026000) == 5010000);

    ml_feedback_close(tracker);
    ordinary_vrr(&fixture, (struct wl_surface *)surface);
    timed_fifo(&fixture, (struct wl_surface *)surface);
    wl_proxy_destroy(surface);
    wl_display_disconnect(fixture.client);
    wl_display_destroy_clients(fixture.server);
    wl_display_destroy(fixture.server);
    return 0;
}
