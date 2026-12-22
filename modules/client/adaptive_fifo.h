#pragma once
#include "core_deadline.h"

// Deep timed FIFO. Only originals move this cursor. The compositor consumes
// both originals and projections, but their GPU costs are not interchangeable.
typedef struct {
    M7Motion source;
    uint64_t deadline, interval, age;
    uint64_t peak, previous;
    unsigned samples, count;
} M7AdaptiveFifo;

typedef uint64_t (*M7PlayoutV4)(M7AdaptiveFifo *, const M7WholeTiming *, uint64_t,
                                uint64_t, unsigned, unsigned);

// Every goal sees the same blocks. A late frame can spoil three adjacent
// comparisons, so spend (10000-goal)/30000 of the excess per observation.
// Release at least that fraction of a third of the display lead to let a
// small residual expire. The current block always protects fresh evidence.
enum { M7_ADAPTIVE_BLOCK = 32 };

static inline uint64_t m7_adaptive_release(uint64_t previous, uint64_t peak,
                                           unsigned lead, unsigned goal)
{
    if (previous <= peak) return peak;
    const uint64_t excess = previous-peak;
    const uint64_t scale = 3*excess > lead ? 3*excess : lead;
    const uint64_t drop = (scale*M7_ADAPTIVE_BLOCK*(10000-goal)+89999)/90000;
    return excess > drop ? previous-drop : peak;
}

static inline void m7_adaptive_observe(M7AdaptiveFifo *c, uint64_t receive, uint64_t gpu,
                                      uint64_t target, uint64_t age, unsigned lead,
                                      unsigned goal)
{
    if (!receive || gpu <= receive || !age || !lead || target < receive ||
        gpu-receive > M7_VRR_QUEUE_HORIZON_US || goal > 10000) return;
    if (c->count >= M7_ADAPTIVE_BLOCK) {
        c->previous = m7_adaptive_release(c->previous, c->peak, lead, goal);
        c->peak = c->count = 0;
    }
    // Charge the short side of the trajectory, never a deliberate hold.
    // Keep a quarter of the display lead in reserve at the strict end.
    // Reduce this margin as the expected misses per block increase, even
    // when every goal is looking at the very same fresh peak.
    const unsigned budget = M7_ADAPTIVE_BLOCK*(10000-goal);
    const uint64_t margin = lead*10000ULL/(4*(10000+budget));
    uint64_t need = gpu-receive + lead + margin;
    if (target-receive < age) need += age-(target-receive);
    if (need > c->peak) c->peak = need;
    ++c->count;
    if (c->samples < M7_ADAPTIVE_BLOCK) ++c->samples;
}

static inline void m7_adaptive_receipt(M7AdaptiveFifo *c, uint32_t sequence, uint32_t rtp,
                                       uint64_t receive, uint64_t assembled, uint64_t service,
                                       unsigned lead, unsigned goal)
{
    // Replacements censor the late tail. Use the skipped original's
    // actual packet times and the estimate for ordinary GPU work.
    uint32_t ticks = rtp-c->source.rtp;
    if (c->source.valid && sequence == c->source.seq+1 && ticks && ticks <= 9000 &&
        receive && receive <= assembled && service && service <= M7_REPAIR_AGE_US)
        m7_adaptive_observe(c, receive, assembled+service,
            c->deadline+(ticks*100ULL+4)/9, c->age,
            lead, goal);
}

// Follow the prior interval, RTP and receive phase in a 5:2:1 ratio.
// Reserve two fifths of the tolerance for scanout jitter.
static inline uint64_t m7_adaptive_gap(uint64_t prior, uint64_t period, uint64_t phase,
                                       unsigned refresh, unsigned tolerance)
{
    const uint64_t step = 3ULL*tolerance/5;
    uint64_t gap = (phase+2*period+5*prior)/8;
    if (gap+step < prior) gap = prior-step;
    if (gap > prior+step) gap = prior+step;
    return gap < refresh ? refresh : gap;
}

static inline uint64_t m7_adaptive_earliest(const M7WholeTiming *s, unsigned refresh,
                                            unsigned tolerance)
{
    const uint64_t service = refresh+refresh/2;
    return s->assembled + (service > tolerance ? service-tolerance : 0);
}

static inline uint64_t m7_adaptive_advance(M7AdaptiveFifo *c, const M7WholeTiming *s,
    uint64_t now, uint64_t limit, unsigned refresh, unsigned tolerance)
{
    if (!s->next.valid || !s->receive || s->assembled < s->receive ||
        s->assembled > now || !refresh || !tolerance || limit <= M7_REPAIR_AGE_US || limit <= refresh ||
        limit > M7_VRR_QUEUE_HORIZON_US || now >= s->receive+limit) {
        *c = (M7AdaptiveFifo){0};
        return 0;
    }
    const uint32_t ticks = s->next.rtp-c->source.rtp;
    const uint32_t frames = s->next.seq-c->source.seq;
    const uint64_t period = (ticks*100ULL+4)/9;
    const int linked = c->source.valid && c->source.hdr == s->next.hdr &&
        frames && frames <= 7 && ticks && ticks <= 9000;
    if (!linked) *c = (M7AdaptiveFifo){0};
    // Leave just over half a refresh to absorb early packets without clipping the
    // trajectory. Release more slowly than we grow to avoid oscillation.
    const uint64_t ceiling = limit-refresh*7/10;
    if (!c->age) c->age = M7_REPAIR_AGE_US + (limit-M7_REPAIR_AGE_US)/4;
    if (c->samples >= M7_ADAPTIVE_BLOCK) {
        uint64_t goal = (c->peak > c->previous ? c->peak : c->previous) + tolerance;
        if (goal > ceiling) goal = ceiling;
        if (goal > c->age+tolerance/4) goal = c->age+tolerance/4;
        if (goal+tolerance/20 < c->age) goal = c->age-tolerance/20;
        c->age = goal;
    }
    if (c->age > ceiling) c->age = ceiling;
    uint64_t due = s->receive+c->age;
    if (linked && period >= refresh/2 && period <= 3ULL*refresh) {
        uint64_t gap = period < refresh ? refresh : period;
        if (c->interval >= refresh && c->interval <= 3ULL*refresh && frames == 1) {
            const uint64_t phase = due > c->deadline ? due-c->deadline : 0;
            gap = m7_adaptive_gap(c->interval, period, phase, refresh, tolerance);

            // Don't walk through a sequence of impossible deadlines. On
            // underrun, restore enough time for GPU work and display lead.
            // On overflow, drain at the panel floor instead of clipping
            // every subsequent target to the incoming packet timestamp.
            const uint64_t earliest = m7_adaptive_earliest(s, refresh, tolerance);
            if (c->deadline+gap < earliest) {
                gap = (phase+3*c->interval)/4;
                if (c->deadline+gap < earliest) gap = earliest-c->deadline;
                if (gap < refresh) gap = refresh;
            } else if (c->deadline+gap > s->receive+limit) {
                gap = refresh;
            }
        }
        due = c->deadline+gap;
    }
    if (due > s->receive+limit) due = s->receive+limit;
    if (due < now) due = now;
    // A replacement can span multiple source intervals. Feeding the full
    // gap back as a single interval stretches the first real frame after it.
    c->interval = linked && due > c->deadline ? (due-c->deadline)/frames : 0;
    c->deadline = due;
    c->source = s->next;
    return due;
}

// Host-only state. The v4 ABI and the original used for prediction remain
// unchanged while one or more projections occupy intermediate display slots.
typedef struct { uint64_t deadline, interval; } M7ProjectionSlot;

static inline uint64_t m7_adaptive_schedule(M7PlayoutV4 advance, M7AdaptiveFifo *c,
    M7ProjectionSlot slot, const M7WholeTiming *s, uint64_t now, uint64_t limit,
    unsigned refresh, unsigned tolerance)
{
    const uint64_t base = c->deadline;
    const uint32_t ticks = s->next.rtp-c->source.rtp;
    uint64_t due = advance(c, s, now, limit, refresh, tolerance);
    // A reset, expired original or source discontinuity invalidates the slot.
    if (!due || !c->interval || slot.deadline <= base || !slot.interval) return due;

    // The last projection used part of the source interval. Smooth just the
    // remaining motion from that slot, respecting the original age limit.
    const uint64_t end = base+(ticks*100ULL+4)/9;
    const uint64_t remaining = end > slot.deadline ? end-slot.deadline : 0;
    const uint64_t phase = s->receive+c->age;
    due = slot.deadline + m7_adaptive_gap(slot.interval, remaining,
        phase > slot.deadline ? phase-slot.deadline : 0, refresh, tolerance);
    const uint64_t earliest = m7_adaptive_earliest(s, refresh, tolerance);
    if (due < earliest) due = earliest;
    if (due < now) due = now;
    if (due > s->receive+limit) due = s->receive+limit;
    c->interval = due > slot.deadline+refresh ? due-slot.deadline : refresh;
    c->deadline = due;
    return due;
}
