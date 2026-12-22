#pragma once
#include "predictive_fifo.h"
#include "policy_stats.h"
#include "fifo_latency.h"
#include <stdlib.h>
#include <string.h>

// One timing-only run per millisecond of allowed packet age. The presenter
// owns this history, including confirmed repair flips. Never put it in the
// clock copied by previews or allocate on the presentation path.
enum { M7_TRIAL_STEP = 1000, M7_TRIAL_COUNT = M7_FIFO_MAX_AGE_US/M7_TRIAL_STEP,
       M7_TRIAL_PENDING = 8, M7_TRIAL_CLEAN_CREDIT = 6*10000 };
_Static_assert(M7_TRIAL_COUNT <= 64, "one bit per candidate in the history");

typedef struct {
    M7AdaptiveFifo clock;
    M7FifoControl control;
    uint64_t flip, interval;
    unsigned misses;
    M7Severity severity;
} M7FifoTrial;

typedef struct {
    M7Motion motion;
    uint64_t id, receive, assembled, header, deadline, start, gpu, submit, slot, age;
} M7TrialFrame;

typedef struct {
    uint64_t time, id, failures;
    unsigned interval, intended, missed; // A zero intended step means no vote.
    // Store intervals, not rounded losses, to undo exactly the same sample on expiry.
    uint32_t modeled[M7_TRIAL_COUNT];
    unsigned packet_to_flip, submit_to_flip; // confirmed originals only
} M7TrialEvent;

typedef struct {
    M7PlayoutV6 advance;
    M7FifoWindow window;
    uint64_t duration;
    // When the provider exposes a smoothed source slot, trial offsets are
    // relative to it, not the variable arrival time of the first packet.
    uint64_t allowance, slot, fallback;
    uint32_t slot_seq, slots;
    unsigned capacity, first, count;
    struct {
        M7FifoLatency latency;
        uint64_t start, flip, floor_age, min_tail;
        M7Severity severity;
        unsigned head, size, waiting, comparisons, observed, misses, selected;
        unsigned original_pairs, last_original, clean_originals;
        uint64_t floor_min, floor_second;
        uint64_t fast_service, prior_service[4], immediate, immediate_id, last_gpu;
        uint64_t block_tail, prior_tail[4];
        unsigned late_flips;
        unsigned service_samples;
        unsigned floor_samples;
        M7TrialFrame frames[M7_TRIAL_PENDING];
        M7FifoTrial trial[M7_TRIAL_COUNT];
    } run;
    M7TrialEvent events[];
} M7FifoTrials;

static inline unsigned m7_trial_age(const M7FifoTrials *t, unsigned index)
{
    return t->first + index*M7_TRIAL_STEP;
}

static inline void m7_trials_reset(M7FifoTrials *t)
{
    if (!t) return;
    memset(&t->run, 0, sizeof(t->run));
    t->slot = t->fallback = 0;
    t->slot_seq = 0;
    if (t->slots) {
        // Start with a refresh for the GPU and half for presentation.
        // Limit initial slack to two tolerances until the first P95.
        const uint64_t slack = 2*t->window.tolerance;
        const uint64_t budget = t->allowance < slack ? t->allowance : slack;
        while (t->run.selected+1 < t->count &&
               m7_trial_age(t,t->run.selected+1) <= 3*t->window.refresh/2 + budget)
            ++t->run.selected;
        return;
    }
    // Start with the ordinary admission budget and a third of a refresh for
    // scanout so early bursts don't force rescue projections during warmup.
    while (t->run.selected+1 < t->count &&
           m7_trial_age(t,t->run.selected+1) <= M7_REPAIR_AGE_US+t->window.refresh/3)
        ++t->run.selected;
}

static inline M7FifoTrials *m7_trials_open(M7PlayoutV6 advance, uint64_t limit, unsigned refresh,
                                          unsigned tolerance, unsigned goal, unsigned seconds)
{
    if (!advance || limit < M7_REPAIR_AGE_US || limit > M7_FIFO_MAX_AGE_US ||
        refresh < 1000 || refresh >= limit || tolerance < 250 || tolerance > 2000 ||
        goal < 9000 || goal > 9999 || seconds < 10 || seconds > 300) return NULL;
    const uint64_t duration = seconds*1000000ULL;
    const unsigned capacity = (unsigned)(duration/refresh) + 32;
    M7FifoTrials *t = calloc(1, sizeof(*t) + capacity*sizeof(M7TrialEvent));
    if (!t) return NULL;
    t->advance = advance;
    t->window = (M7FifoWindow){.limit=limit, .refresh=refresh, .tolerance=tolerance, .goal=goal};
    t->capacity = capacity;
    t->duration = duration;
    // Leave room for early arrivals on the far side of the queue, and allow
    // candidate ages down to a single refresh so m7_fifo_earliest sets the
    // real hardware floor instead of a hard 2+ refresh minimum.
    const unsigned ceiling = (unsigned)limit-3*refresh/8;
    t->first = refresh;
    if (t->first > M7_REPAIR_AGE_US) t->first = M7_REPAIR_AGE_US;
    if (t->first > ceiling) t->first = ceiling;
    t->count = 1 + (ceiling-t->first)/M7_TRIAL_STEP;
    m7_trials_reset(t);
    return t;
}

static inline void m7_trials_use_slots(M7FifoTrials *t, uint64_t allowance)
{
    t->slots = 1;
    t->allowance = allowance;
    t->first = M7_TRIAL_STEP; // zero means an uninitialized clock
    // Decode can start after the flip two pictures back. Leave two
    // tolerances for callback and scheduling jitter before the 25 ms
    // ingress cutoff. The separate first-packet expiry also needs room
    // for packets that arrived before their smoothed source slot.
    const uint64_t admission = M7_REPAIR_AGE_US + 2ULL*t->window.refresh;
    const uint64_t limit = admission < t->window.limit ? admission : t->window.limit;
    t->count = (unsigned)(limit-2*t->window.tolerance)/M7_TRIAL_STEP;
    m7_trials_reset(t);
}

static inline void m7_trials_slot(M7FifoTrials *t, uint32_t seq, uint64_t slot, uint64_t fallback)
{
    t->slot_seq = seq;
    t->slot = slot;
    t->fallback = fallback;
}

// Price offsets from the smoothed slot on the same clock as the HUD.
// The surface still owns packet expiry and the one-pending admission gate.
static inline uint64_t m7_slot_due(const M7FifoTrials *t, uint64_t slot,
                                   uint64_t receive, uint64_t offset)
{
    const uint64_t expiry = receive+t->window.limit;
    return slot >= expiry || offset >= expiry-slot ? expiry : slot+offset;
}

// A display callback counts immediately, including when the corresponding
// GPU query is still in flight. Compare before rounding for the HUD.
static inline int m7_trials_met(const M7FifoTrials *t)
{
    return m7_severity_met(t->run.severity,100ULL*t->window.goal);
}

static inline int m7_trials_improves(const M7FifoTrials *t, unsigned from, unsigned to)
{
    const M7Severity a = t->run.trial[from].severity, b = t->run.trial[to].severity;
    // Only suppress floating point cancellation from rolling eviction.
    return a.duration_us && b.duration_us && m7_loss_fraction(b)+1e-13 < m7_loss_fraction(a);
}

static inline void m7_trials_choose(M7FifoTrials *t)
{
    if (t->run.comparisons < M7_ADAPTIVE_BLOCK) return;
    const unsigned current = t->run.selected;
    // Keep a release candidate ready even during growth. It can only
    // lower the reserve after measured playback meets the goal.
    unsigned count = t->count;
    if (t->allowance) {
        if (!t->run.floor_age) return;
        // The allowance buys delay above readiness. The packet expiry
        // bound independently limits the number of available trials.
        while (count > 1 && m7_trial_age(t,count-1) > t->run.floor_age+t->allowance) --count;
    }
    const uint64_t min_age = t->run.floor_age ? t->run.floor_age + t->window.tolerance/2 : 0;
    unsigned first = 0;
    while (first+1 < count && m7_trial_age(t,first) < min_age) ++first;

    // Stop at the cheapest lane meeting the target. If none qualifies,
    // take any real reduction in lost time without a second latency price.
    unsigned best = first;
    for (unsigned i=first+1; i<count; ++i) {
        if (m7_severity_met(t->run.trial[best].severity,100ULL*t->window.goal)) break;
        if (m7_trials_improves(t,best,i)) best = i;
    }
    if (best > current) {
        if (m7_trials_met(t)) best = current;
        else for (unsigned i=0; i<=current; ++i)
            if (!m7_trials_improves(t,i,best)) return;
    }
    // Old bursts can keep the shallow trials over budget long after the
    // load has changed. Require a clean run at *every* depth long enough
    // to earn six misses of headroom at this goal.
    // Keep the full measured and modeled windows for subsequent growth.
    if (m7_trials_met(t) && best > first &&
        t->run.clean_originals*(10000ULL-t->window.goal) >= M7_TRIAL_CLEAN_CREDIT)
        best = first;
    // A stream starting with many inserted pictures has little evidence
    // for how short the original decode queue can safely be.
    if (best < current) {
        if (t->run.original_pairs < M7_ADAPTIVE_BLOCK) return;
        // Avoid draining the startup reserve on a partial burst before
        // the display has its first miss. Clean starts qualify immediately.
        if (t->run.start && t->run.flip-t->run.start < 2000000 &&
            t->run.clean_originals < M7_ADAPTIVE_BLOCK) return;
    }
    t->run.selected = best < count ? best : count-1;
}

static inline uint64_t m7_trials_next(const M7FifoTrials *t, uint64_t age, uint64_t now)
{
    const unsigned up = (t->window.tolerance+3)/4;
    const M7FifoLatency *latency = &t->run.latency;
    if (age && t->allowance) {
        if (latency->count < M7_ADAPTIVE_BLOCK || !t->run.observed ||
            !t->run.flip || now < t->run.flip || now-t->run.flip >= M7_VRR_FEEDBACK_STALE_US ||
            now < latency->last || now-latency->last >= M7_VRR_FEEDBACK_STALE_US) return age;
        const unsigned p95 = m7_delay_p95(latency);
        // The fifth percentile of unbuffered offsets estimates the age
        // at which the 95th percentile of holds will reach the limit.
        const uint64_t budget = latency->bases[latency->count/20]+t->allowance;
        const uint64_t down = (t->window.tolerance+19)/20;
        if (p95 > t->allowance) {
            if (age > budget) return age-budget > down ? age-down : budget;
            return age;
        }
        if (!m7_trials_met(t)) {
            if (p95 == t->allowance || t->run.comparisons < M7_ADAPTIVE_BLOCK) return age;
            const uint64_t ceiling = m7_trial_age(t,t->count-1);
            // An early run of fast frames can make the forecast more
            // conservative than the measured P95. Probe the remaining
            // headroom over four blocks instead of stopping short.
            const unsigned probe = 4*M7_ADAPTIVE_BLOCK;
            uint64_t step = age >= budget ? (t->allowance-p95+probe-1)/probe : budget-age;
            if (step > up) step = up;
            if (age >= ceiling) return age;
            return age+step > ceiling ? ceiling : age+step;
        }
    }
    const uint64_t goal = m7_trial_age(t,t->run.selected);
    // Release the startup allowance at the growth rate only when even
    // the shallowest trial has no misses in the entire window.
    const unsigned down = t->run.clean_originals >= 2*M7_ADAPTIVE_BLOCK &&
        !t->run.trial[0].misses ? up : (t->window.tolerance+19)/20;
    if (age && goal > age) {
        if (!t->run.observed || m7_trials_met(t) || !t->run.flip || now < t->run.flip ||
            now-t->run.flip >= M7_VRR_FEEDBACK_STALE_US) return age;
        // Recheck during a ramp. A startup selection or an expired burst
        // cannot justify growth if the cheaper trials now do just as well.
        if (t->run.comparisons < M7_ADAPTIVE_BLOCK) return age;
        for (unsigned i=0; i<t->run.selected && m7_trial_age(t,i)<=age; ++i)
            if (!m7_trials_improves(t,i,t->run.selected)) return age;
    }
    if (age && goal > age+up) return age+up;
    // During the initial five-second display window, a late payload can
    // otherwise be followed by another cut before the burst is modeled.
    // Pause release until a clean block or the end of warmup. This never
    // raises the reserve and clean streams keep the fast release path.
    if (age > goal && t->run.start && now >= t->run.start &&
        now-t->run.start < 5000000 && t->run.misses &&
        t->run.clean_originals < M7_ADAPTIVE_BLOCK) return age;
    if (age > goal+down) return age-down;
    return goal;
}

static inline uint64_t m7_trials_plan(const M7FifoTrials *t, M7AdaptiveFifo *clock,
    M7FifoControl *control, const M7WholeTiming *s, const M7FifoWindow *w, uint64_t now)
{
    uint64_t age = m7_trials_next(t,clock->age,now);
    if (!t->slots) return t->advance(clock,control,s,w,now,age);
    const uint32_t ticks = s->next.rtp-clock->source.rtp;
    const int linked = clock->source.valid && clock->source.seq+1 == s->next.seq &&
        s->next.hdr == clock->source.hdr && ticks && ticks <= 9000;
    // Pair-repair previews can precede plan(). Never consume the prior
    // original's slot for a different picture.
    uint64_t slot = t->slot;
    if (s->next.seq != t->slot_seq) {
        if (!linked || !slot || clock->source.seq != t->slot_seq) return 0;
        slot += (ticks*100ULL+4)/9;
    }
    if (!slot || !s->next.valid || !s->receive || s->assembled < s->receive ||
        now < s->assembled || now-s->receive >= w->limit) {
        // Keep the provider's ordinary startup deadline before RTP locks.
        // A stale packet must never buy itself another interval.
        const uint64_t fallback = !slot && s->next.seq == t->slot_seq && s->receive && now >= s->receive &&
            now-s->receive < w->limit && t->fallback > now &&
            t->fallback <= s->receive+w->limit ? t->fallback : 0;
        *clock = (M7AdaptiveFifo){.age=clock->age};
        return fallback;
    }
    // Share the movement budget with host retiming in both directions.
    // Never amplify a large host swing by moving farther in that direction.
    if (linked && clock->age && !w->slot.deadline) {
        const int64_t gap = (int64_t)(slot+clock->age) - (int64_t)clock->deadline;
        const int64_t raw = (ticks*100ULL+4)/9;
        int64_t low = raw - w->tolerance;
        int64_t high = raw + w->tolerance;
        if (clock->interval) {
            const int64_t prior = clock->interval;
            if (low < prior-w->tolerance) low = prior-w->tolerance;
            if (high > prior+w->tolerance) high = prior+w->tolerance;
        }
        if (low < w->refresh) low = w->refresh;
        if (age > clock->age && gap+(int64_t)(age-clock->age) > high)
            age = clock->age + (gap < high ? high-gap : 0);
        if (age < clock->age && gap-(int64_t)(clock->age-age) < low)
            age = clock->age - (gap > low ? gap-low : 0);
    }
    const uint64_t due = m7_slot_due(t,slot,s->receive,age);
    const uint64_t anchor = w->slot.deadline ? w->slot.deadline : clock->deadline;
    clock->interval = linked && due > anchor ? due-anchor : 0;
    clock->age = age;
    clock->deadline = due;
    clock->source = s->next;
    control->projections = 0;
    return due;
}

static inline void m7_trials_submit(M7FifoTrials *t, uint64_t id, const M7WholeTiming *s,
                                    uint64_t header, uint64_t deadline, uint64_t start, uint64_t submit, uint64_t age)
{
    if (!t || !id) return;
    t->run.frames[id%M7_TRIAL_PENDING] = (M7TrialFrame){
        .id=id, .motion=s->next, .receive=s->receive, .assembled=s->assembled,
        .header=header, .deadline=deadline, .start=start, .submit=submit, .slot=t->slot,
        .age=age};
}

// Match each original once, regardless of which callback arrived first.
// Even a request that missed submission can establish the readiness floor.
static inline unsigned m7_slot_lead(M7FifoTrials *t, const M7TrialFrame *f,
                                    int32_t phase, unsigned cap)
{
    const uint64_t measured = t->run.min_tail + (phase < 0 ? (uint64_t)(-(int64_t)phase) : 0);
    const unsigned lead = measured < cap ? (unsigned)measured : cap;

    // Estimate ordinary work without charging time spent behind our
    // own admission gate. Ignore the single fastest outlier in a block.
    const uint64_t service = f->gpu - f->start;
    const uint64_t earliest = f->assembled + service + lead;
    const uint64_t cost = earliest > f->slot ? earliest-f->slot : 1;
    if (!t->run.floor_min || cost < t->run.floor_min) {
        t->run.floor_second = t->run.floor_min;
        t->run.floor_min = cost;
    } else if (!t->run.floor_second || cost < t->run.floor_second) {
        t->run.floor_second = cost;
    }
    if (++t->run.floor_samples == M7_ADAPTIVE_BLOCK) {
        t->run.floor_age = t->run.floor_second;
        t->run.floor_min = t->run.floor_second = t->run.floor_samples = 0;
    }
    return lead;
}

// A short GPU-to-flip time is direct evidence, but it need not remain
// attainable for the entire session. Only retire a low watermark after
// four complete blocks and corroborating late, non-refresh-bound flips.
// A sequence of deliberate holds alone cannot raise the readiness floor.
static inline void m7_trials_tail(M7FifoTrials *t, uint64_t tail, const M7TrialEvent *e,
                                  uint64_t deadline, int32_t phase)
{
    if (tail && (!t->run.min_tail || tail < t->run.min_tail)) t->run.min_tail = tail;
    if (!t->slots) return;
    if (tail && (!t->run.block_tail || tail < t->run.block_tail)) t->run.block_tail = tail;
    const uint64_t early = phase < 0 ? (uint64_t)-(int64_t)phase : 0;
    if (tail && e->interval > t->window.refresh+50 &&
        e->time+early > deadline+t->window.tolerance) ++t->run.late_flips;
    if (t->run.service_samples+1 != M7_ADAPTIVE_BLOCK) return;

    uint64_t *history = t->run.prior_tail;
    const unsigned blocks = sizeof(t->run.prior_tail)/sizeof(*history);
    memmove(history+1,history,(blocks-1)*sizeof(*history));
    history[0] = t->run.block_tail;
    t->run.block_tail = 0;
    const unsigned late = t->run.late_flips;
    t->run.late_flips = 0;
    const uint64_t cap = m7_fifo_lead_cap(t->window.refresh);
    if (late < 2 || early >= cap) return;
    uint64_t floor = cap-early;
    for (unsigned i=0; i<blocks; ++i)
        if (history[i] < floor) floor = history[i];
    if (floor > t->run.min_tail) t->run.min_tail = floor;
}

static inline void m7_trials_latency(M7FifoTrials *t, const M7TrialEvent *e,
                                     const M7TrialFrame *f, int32_t phase, unsigned lead_cap)
{
    const uint64_t tail = e->time - (f->gpu > f->submit ? f->gpu : f->submit);
    m7_trials_tail(t,tail,e,f->deadline,phase);
    // A queued draw can still be executing when this decode starts.
    // Like the paired replay, charge only this original's GPU work to
    // the no-hold baseline. Never subtract across a missing original.
    uint64_t start = f->start;
    if (t->slots && t->run.immediate_id+1 == f->id &&
        t->run.last_gpu > start && t->run.last_gpu < f->gpu)
        start = t->run.last_gpu;
    t->run.last_gpu = f->gpu;
    const uint64_t service = f->gpu-start;
    if (!t->run.fast_service || service < t->run.fast_service) t->run.fast_service = service;
    if (++t->run.service_samples == M7_ADAPTIVE_BLOCK) {
        memmove(t->run.prior_service+1,t->run.prior_service,3*sizeof(uint64_t));
        t->run.prior_service[0] = t->run.fast_service;
        t->run.fast_service = t->run.service_samples = 0;
    }
    // Never propagate a real held flip into the no-hold timeline.
    const uint64_t prior = t->run.immediate;
    const uint64_t early = phase < 0 ? (uint64_t)-(int64_t)phase : 0;
    const uint64_t cap = lead_cap > early ? lead_cap-early : 0;
    const uint64_t scan = t->run.min_tail < cap ? t->run.min_tail : cap;
    uint64_t work = service;
    // With a deep queue the GPU can wait on older held originals.
    // Use recent unqueued work so this wait is charged to the buffer.
    if (!t->slots) {
        if (t->run.fast_service && work > t->run.fast_service) work = t->run.fast_service;
        for (unsigned i=0; i<4; ++i)
            if (t->run.prior_service[i] && work > t->run.prior_service[i])
                work = t->run.prior_service[i];
    }
    t->run.immediate = f->assembled + work + scan;
    if (prior && t->run.immediate_id+1 == f->id && t->run.immediate < prior+t->window.refresh)
        t->run.immediate = prior+t->window.refresh;
    t->run.immediate_id = f->id;
    if (t->run.immediate > e->time) t->run.immediate = e->time;
    const uint64_t anchor = t->slots ? f->slot : f->receive;
    if (scan && f->deadline > anchor) {
        // Exclude time after the requested deadline. A late compositor
        // callback does not itself represent deliberate buffering.
        const uint64_t paced = f->deadline < e->time ? f->deadline : e->time;
        const uint64_t delay = paced > t->run.immediate ? paced-t->run.immediate : 0;
        // A slot that incurred no hold can still have unused headroom
        // below readiness. Keep it when projecting the next ramp step.
        uint64_t base = f->age > delay ? f->age-delay : 0;
        if (t->slots && !delay) {
            const uint64_t ready = t->run.immediate + early;
            base = ready > anchor ? ready-anchor : 0;
        }
        if (e->time-t->run.latency.last >= M7_VRR_FEEDBACK_STALE_US)
            t->run.latency.count = 0;
        m7_delay_observe(&t->run.latency,e->time,delay,base);
    }
}

// All lanes see the same packet, GPU completion and already-published
// header. Model the scan in request time units: calibrated lead includes
// the display's usual offset from the timed request.
static inline uint64_t m7_trials_model(M7FifoTrials *t, M7TrialEvent *e,
    const M7TrialFrame *f, const M7FifoControl *live, int32_t phase)
{
    M7FifoWindow w = t->window;
    const int valid = e->id && f->id == e->id && f->start && f->deadline &&
        f->motion.valid && f->gpu >= f->start && f->gpu <= e->time && f->start >= f->assembled &&
        (t->slots ? f->slot && f->submit <= e->time : live->lead != 0);
    const int missed = e->missed;
    uint64_t failures = 0;
    w.header = f->header;
    const unsigned lead_cap = (unsigned)m7_fifo_lead_cap(w.refresh);
    unsigned lead = live->lead && live->lead < lead_cap ? live->lead : lead_cap;
    if (valid && t->allowance && f->submit <= e->time) {
        m7_trials_latency(t,e,f,phase,lead_cap);
    }
    if (t->slots && valid) {
        if (phase > 0) phase = 0;
        lead = m7_slot_lead(t,f,phase,lead_cap);
    }
    uint64_t ready = f->gpu+lead;
    // Time deliberately spent waiting behind three queued requests
    // would otherwise teach every candidate to pay that same delay again.
    const int queued_frame = !t->slots && valid && f->start > f->assembled+w.tolerance &&
        f->deadline > f->receive+3ULL*w.refresh;
    if (queued_frame) {
        uint64_t queued = f->start-f->assembled-w.tolerance;
        uint64_t extra = f->deadline-f->receive-3ULL*w.refresh;
        ready -= queued < extra ? queued : extra;
    }
    if (valid && !t->slots && !queued_frame && ready > f->receive &&
        ready-f->receive < M7_FIFO_MAX_AGE_US &&
        (!t->run.floor_age || ready-f->receive < t->run.floor_age))
        t->run.floor_age = ready-f->receive;
    if (t->slots && valid && ready < f->submit+lead) ready = f->submit+lead;
    const int64_t error = (int64_t)e->time - (int64_t)f->deadline - phase;
    // A single flip cannot tell whether a phase excursion would repeat
    // at a different deadline. Use the midpoint between zero and full
    // recurrence in reserve trials only. Keep the full measured change
    // for the HUD and pressure. Reapply both physical floors below.
    const int64_t jitter = e->interval > w.refresh+50 && live->lead && f->gpu+lead < f->deadline &&
        error > -(int64_t)w.refresh && error < (int64_t)w.refresh ? error/2 : 0;
    for (unsigned i=0; i<t->count; ++i) {
        M7FifoTrial *v = &t->run.trial[i];
        int fail = missed;
        const int projected = !e->id && e->interval && v->flip;
        if (!e->interval || (!valid && !projected)) {
            // Never infer savings across unknown GPU time or a feedback gap.
            v->flip = v->interval = 0;
            v->clock = (M7AdaptiveFifo){0};
            v->control = (M7FifoControl){0};
        }
        if (projected) {
            // Hold the repair decision fixed, including the actual duration
            // of the replacement. Re-evaluate the return to the original.
            if (v->flip && e->intended)
                fail = m7_interval_miss(e->interval,e->intended,w.tolerance);
            v->flip += e->interval;
            v->interval = e->interval;
            ++v->control.projections;
        } else if (valid) {
            M7WholeTiming s = {.next=f->motion,.receive=f->receive,.assembled=f->assembled};
            w.slot = v->control.projections ? (M7ProjectionSlot){v->flip,v->interval} : (M7ProjectionSlot){0};
            v->control.lead = lead;
            v->control.service = live->service;
            v->control.pressure = live->pressure;
            v->clock.samples = M7_ADAPTIVE_BLOCK;
            uint64_t due = t->slots ? m7_slot_due(t,f->slot,f->receive,m7_trial_age(t,i)) :
                t->advance(&v->clock,&v->control,&s,&w,f->assembled,m7_trial_age(t,i));
            uint64_t flip = due ? (uint64_t)((int64_t)due+jitter) : ready;
            if (flip < ready) flip = ready;
            if (t->slots && v->flip && v->interval && !v->control.projections) {
                // With one pending commit the previous submission waited
                // for the flip two slots back. Moving that flip also moves
                // the earliest start of this job. Both clocks here include
                // the same compositor phase offset, so add only the tail.
                const uint64_t tail = t->run.min_tail < lead ? t->run.min_tail : lead;
                const uint64_t gate = v->flip-v->interval + (f->gpu-f->start) + tail;
                if (flip < gate) flip = gate;
            }
            if (flip < v->flip+w.refresh) flip = v->flip+w.refresh;
            const uint64_t interval = v->flip ? flip-v->flip : 0;
            // Every depth must reproduce the same motion. Without a prior
            // simulated flip, charge the observed outcome.
            if (v->flip && e->intended)
                fail = m7_interval_miss(interval,e->intended,w.tolerance);
            v->interval = interval;
            v->flip = flip;
            if (t->slots) v->control.projections = 0;
        }
        const unsigned dt = valid && v->interval ? (unsigned)v->interval : e->interval;
        e->modeled[i] = dt;
        failures |= (uint64_t)fail << i;
    }
    if (!valid || !e->intended || missed || failures) t->run.clean_originals = 0;
    else if (t->run.clean_originals < M7_TRIAL_CLEAN_CREDIT) ++t->run.clean_originals;
    return failures;
}

static inline void m7_trials_pop(M7FifoTrials *t)
{
    const M7TrialEvent *e = &t->events[t->run.head];
    if (e->intended) {
        --t->run.observed;
        t->run.misses -= e->missed;
        m7_remove_severity(&t->run.severity,m7_severity(e->interval,e->intended,t->window.tolerance));
    }
    if (t->run.size == t->run.waiting) --t->run.waiting;
    else if (e->intended) {
        --t->run.comparisons;
        for (unsigned i=0;i<t->count;++i) {
            t->run.trial[i].misses -= (e->failures>>i)&1;
            m7_remove_severity(&t->run.trial[i].severity,
                m7_severity(e->modeled[i],e->intended,t->window.tolerance));
        }
    }
    t->run.head = (t->run.head+1)%t->capacity;
    --t->run.size;
}

// Fence retirement can precede or follow its callback. Consume each pair
// once, in display order. A missing query cannot stall the next window.
static inline void m7_trials_drain(M7FifoTrials *t, const M7FifoControl *live, int32_t phase)
{
    while (t->run.waiting) {
        M7TrialEvent *e = &t->events[(t->run.head+t->run.size-t->run.waiting)%t->capacity];
        M7TrialFrame *f = &t->run.frames[e->id%M7_TRIAL_PENDING];
        if (e->id && f->id == e->id && !f->gpu && t->run.waiting < M7_TRIAL_PENDING) return;
        --t->run.waiting;
        e->failures = m7_trials_model(t,e,f,live,phase);
        if (e->id && e->interval && t->run.last_original &&
            t->run.original_pairs < M7_ADAPTIVE_BLOCK) ++t->run.original_pairs;
        t->run.last_original = e->id != 0;
        if (!e->intended) continue;
        ++t->run.comparisons;
        for (unsigned i=0;i<t->count;++i) {
            t->run.trial[i].misses += (e->failures>>i)&1;
            m7_add_severity(&t->run.trial[i].severity,
                m7_severity(e->modeled[i],e->intended,t->window.tolerance));
        }
        m7_trials_choose(t);
    }
}

static inline void m7_trials_gpu(M7FifoTrials *t, uint64_t id, uint64_t gpu,
                                 const M7FifoControl *live, int32_t phase)
{
    if (!t || !id) return;
    M7TrialFrame *f = &t->run.frames[id%M7_TRIAL_PENDING];
    if (f->id != id || f->gpu) return;
    f->gpu = gpu;
    m7_trials_drain(t,live,phase);
}

static inline void m7_trials_display(M7FifoTrials *t, uint64_t id, uint64_t flip, unsigned intended,
                                     const M7FifoControl *live, int32_t phase)
{
    if (!t) return;
    const uint64_t last = t->run.size ?
        t->events[(t->run.head+t->run.size-1)%t->capacity].time : 0;
    if (flip <= last) {
        t->run.flip = 0;
        t->run.latency.count = 0;
        t->run.latency.last = 0;
        t->run.clean_originals = 0;
        return;
    }
    if (last && flip-last >= t->duration) m7_trials_reset(t);
    if (!t->run.start) t->run.start = flip;
    while (t->run.size && (t->run.size == t->capacity ||
            flip-t->events[t->run.head].time >= t->duration)) m7_trials_pop(t);
    const uint64_t dt = t->run.flip ? flip-t->run.flip : 0;
    M7TrialEvent *e = &t->events[(t->run.head+t->run.size)%t->capacity];
    *e = (M7TrialEvent){.time=flip,.id=id,.interval=(unsigned)dt,
        .intended=dt ? intended : 0, .missed=m7_interval_miss(dt,intended,t->window.tolerance)};
    const M7TrialFrame *f = &t->run.frames[id%M7_TRIAL_PENDING];
    if (id && f->id == id && f->receive && f->receive <= f->submit &&
        flip > f->submit && flip-f->receive < INT32_MAX) {
        e->packet_to_flip = (unsigned)(flip-f->receive);
        e->submit_to_flip = (unsigned)(flip-f->submit);
    }
    if (e->intended) {
        ++t->run.observed;
        t->run.misses += e->missed;
        m7_add_severity(&t->run.severity,m7_severity(e->interval,e->intended,t->window.tolerance));
    }
    t->run.flip = flip;
    ++t->run.size;
    ++t->run.waiting;
    m7_trials_drain(t,live,phase);
}

// A projection has a display timestamp but no original provider sample.
// Read the measured sequence, including callbacks still waiting for a GPU
// query. Keep provider match coverage separate from this denominator.
static inline int m7_trials_window(const M7FifoTrials *t, uint64_t now, uint64_t window,
                                 M7PacingScore *score, M7Severity *severity)
{
    if (!t || !t->run.flip || now < t->run.flip ||
        now-t->run.flip >= M7_VRR_FEEDBACK_STALE_US) return 0;
    uint64_t total = 0, missed = 0, worst = 0;
    for (unsigned j=t->run.size; j; --j) {
        const M7TrialEvent *e = &t->events[(t->run.head+j-1)%t->capacity];
        if (now-e->time >= window) break;
        if (!e->intended) continue;
        if (severity) m7_add_severity(severity,m7_severity(e->interval,e->intended,t->window.tolerance));
        ++total;
        missed += e->missed;
        const uint64_t error = m7_interval_error(e->interval,e->intended);
        if (error > worst) worst = error;
    }
    if (!total) return 0;
    const uint64_t elapsed = now-t->run.start;
    score->display = 1;
    score->eligible = total;
    score->failed = missed;
    score->unavoidable = 0;
    score->worst_us = worst;
    score->history_us = elapsed < window ? elapsed : window;
    score->window_us = window;
    return 1;
}

static inline int m7_trials_score(const M7FifoTrials *t, uint64_t now, M7PacingScore *score)
{
    return t && m7_trials_window(t, now, t->duration, score, NULL);
}
