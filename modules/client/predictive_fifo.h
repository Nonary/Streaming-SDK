#pragma once
#include "adaptive_fifo.h"
#include "pacing_metric.h"

// v5 adds a separate control loop. The v4 clock, including its ABI, is also
// used by older hosts that have no way to report interleaved scanouts.
typedef struct {
    uint64_t arrival, rate, scan;
    uint64_t early, peak;
    unsigned count, projections;
    uint64_t flip, interval;
    uint64_t completed, service;
    unsigned lead;
    unsigned pressure;
} M7FifoControl;

typedef struct {
    M7ProjectionSlot slot;
    uint64_t limit, header;
    unsigned refresh, tolerance, goal;
    uint64_t base_limit;
} M7FifoWindow;

typedef uint64_t (*M7PlayoutV5)(M7AdaptiveFifo *, M7FifoControl *, const M7WholeTiming *,
                                const M7FifoWindow *, uint64_t);
// v6 keeps the same cadence planner, but takes an independently selected
// first-packet age. Do not enlarge any of the structures shared with v5.
typedef uint64_t (*M7PlayoutV6)(M7AdaptiveFifo *, M7FifoControl *, const M7WholeTiming *,
                                const M7FifoWindow *, uint64_t, uint64_t);

enum { M7_FIFO_PRESSURE_MAX = 30000, M7_FIFO_MAX_AGE_US = 54000 };

// The shader follows RTP. The slope used for recovery follows the actual
// spacing of requests, including a prior original moved by interpolation.
static inline M7ProjectionSlot m7_fifo_projection(M7FifoControl *p, M7ProjectionSlot previous,
    uint64_t base, uint64_t release, uint64_t motion, uint64_t advance)
{
    const uint64_t from = previous.deadline ? previous.deadline : base;
    const uint64_t gap = from && release > from ? release-from : motion;
    ++p->projections;
    return (M7ProjectionSlot){release, gap+advance};
}

// Three timed commits can wait on the compositor. Keep any excess in the
// existing bounded ingress queue. This is a safety limit on packet age.
static inline uint64_t m7_fifo_capacity(unsigned refresh)
{
    const uint64_t capacity = M7_REPAIR_AGE_US + 3ULL*refresh + refresh/3;
    return capacity < M7_FIFO_MAX_AGE_US ? capacity : M7_FIFO_MAX_AGE_US;
}

// Legacy clocks use a single packet-age limit.
static inline uint64_t m7_fifo_limit(int fps, int hz, int allowance)
{
    if (fps <= 0 || hz <= fps || allowance < 250 || allowance > 6000) return 0;
    uint64_t budget = 1000ULL*allowance/fps;
    const uint64_t refresh = 1000000/hz;
    const uint64_t capacity = m7_fifo_capacity(refresh);
    if (budget > capacity) budget = capacity;
    return budget > M7_REPAIR_AGE_US ? budget : 0;
}

// Short-term pressure uses the same lost time as long-term selection.
// Express the net loss in units of the intended step for the v5 ABI.
// A break in feedback invalidates the comparison, without earning credit.
static inline void m7_fifo_displayed(M7FifoControl *p, uint64_t flip, unsigned intended, unsigned tolerance,
                                     unsigned goal)
{
    if (!flip || flip <= p->flip || !tolerance || goal < 9000 || goal >= 10000) {
        // A stale callback must not become the baseline for a new pair.
        p->flip = p->interval = 0;
        return;
    }
    p->interval = p->flip ? flip-p->flip : 0;
    if (p->interval && intended) {
        const M7Severity sample = m7_severity(p->interval,intended,tolerance);
        const double net = (10000.*sample.loss_us-(10000.-goal)*sample.duration_us)/intended;
        const double pressure = p->pressure + net;
        p->pressure = pressure <= 0 ? 0 : pressure >= (double)M7_FIFO_PRESSURE_MAX ?
            M7_FIFO_PRESSURE_MAX : (unsigned)(pressure+0.5);
    }
    p->flip = flip;
}

// Estimate the service of one original, excluding time spent behind the
// previous GPU job. A retimed pair advances the fence but has a different
// rendering cost, so its caller passes a zero start time.
static inline void m7_fifo_service(M7FifoControl *p, uint64_t start, uint64_t gpu, unsigned lead)
{
    if (gpu <= p->completed) return;
    if (start && start < p->completed) start = p->completed;
    p->completed = gpu;
    p->lead = lead;
    if (!start || gpu <= start || gpu-start >= M7_REPAIR_AGE_US) return;
    const uint64_t sample = gpu-start;
    p->service = p->service ? (15*p->service+sample+8)/16 : sample;
}

static inline uint64_t m7_fifo_lead_cap(unsigned refresh)
{
    return 5ULL*refresh/6;
}

static inline uint64_t m7_fifo_earliest(const M7AdaptiveFifo *c, const M7FifoControl *p,
                                       const M7WholeTiming *s, const M7FifoWindow *w)
{
    if (!p->service || c->samples < M7_ADAPTIVE_BLOCK)
        return m7_adaptive_earliest(s, w->refresh, w->tolerance);
    // A lightly loaded display may never have shown a GPU-bound frame.
    // Bound the inferred compositor delay until a tighter sample arrives.
    const uint64_t cap = m7_fifo_lead_cap(w->refresh);
    uint64_t lead = p->lead ? p->lead+w->tolerance/2 : cap;
    if (lead > cap) lead = cap;
    uint64_t work = p->service + lead;
    if (work < 5ULL*w->refresh/4) work = 5ULL*w->refresh/4;
    if (work > 2ULL*w->refresh) work = 2ULL*w->refresh;
    return s->assembled + work;
}

// Filter receive jitter against the RTP clock. Early arrivals consume space
// on the far side of the buffer. Learn that tail separately from GPU demand.
static inline void m7_fifo_arrival(M7FifoControl *p, uint64_t receive, uint64_t period,
                                   unsigned refresh)
{
    const uint64_t predicted = p->arrival+period;
    const uint64_t error = predicted > receive ? predicted-receive : receive-predicted;
    if (!p->arrival || error > 2ULL*refresh) {
        p->arrival = receive;
        return;
    }
    if (predicted > receive && error > p->peak) p->peak = error;
    p->arrival = predicted > receive ? predicted-error/16 : predicted+error/16;
    if (++p->count == M7_ADAPTIVE_BLOCK) {
        p->early = p->peak >= p->early ? p->peak : p->early-(p->early-p->peak+7)/8;
        p->peak = p->count = 0;
    }
}

static inline void m7_fifo_adjust(M7AdaptiveFifo *c, const M7FifoControl *p, const M7FifoWindow *w)
{
    const uint64_t refresh = w->refresh;
    const uint64_t extra = w->limit > w->base_limit ? w->limit-w->base_limit : 0;
    const uint64_t budget = M7_ADAPTIVE_BLOCK*(10000-w->goal);
    uint64_t guard = 3*refresh/8 + (p->early > p->peak ? p->early : p->peak);
    if (guard > 5*refresh/8) guard = 5*refresh/8;
    // Use three fifths of the extra queue for late frames. Keep room on
    // the other side to return smoothly when the source speeds up again.
    guard += 2*extra/5 + 2*refresh*budget/(5*(10000+budget));
    const uint64_t ceiling = w->limit > guard+refresh ? w->limit-guard : refresh;
    if (!c->age) {
        uint64_t start = (w->limit-M7_REPAIR_AGE_US)/4;
        if (start > refresh/3) start = refresh/3;
        c->age = M7_REPAIR_AGE_US+start;
        if (c->age > ceiling) c->age = ceiling;
    }
    if (c->samples < M7_ADAPTIVE_BLOCK) return;
    uint64_t need = (c->peak > c->previous ? c->peak : c->previous) + w->tolerance;
    // One displaced flip can spoil both neighbouring comparisons. Two
    // outstanding misses ask for the extra queue, still subject to the
    // early guard and the same gradual growth as a rise in GPU demand.
    need += (3*extra/2+refresh/2)*p->pressure/M7_FIFO_PRESSURE_MAX;
    if (need > ceiling) need = ceiling;
    const uint64_t up = (w->tolerance+3)/4;
    // Keep the deeper reserve between recurring bursts. Once back within
    // the original allowance, return to the normal release speed so a
    // high ceiling doesn't slow the final return to low latency.
    const uint64_t scale = 20*w->limit;
    const uint64_t release = c->age > w->base_limit ? w->limit-extra : w->limit;
    const uint64_t down = (w->tolerance*release+scale-1)/scale;
    if (need > c->age+up) need = c->age+up;
    if (need+down < c->age) need = c->age-down;
    c->age = need;
}

// header is the sequence and RTP timestamp already published by transport.
// The worker may see more than one queued packet. Use their mean period.
static inline uint64_t m7_fifo_forecast(const M7WholeTiming *s, uint64_t header)
{
    uint32_t frames = (uint32_t)(header >> 32)-s->next.seq;
    uint32_t ticks = (uint32_t)header-s->next.rtp;
    if (!header || !frames || frames > 7 || !ticks || ticks > 9000) return 0;
    const uint64_t period = (ticks*100ULL+4)/9/frames;
    return period >= 5000 ? period : 0;
}

static inline uint64_t m7_predictive_plan(M7AdaptiveFifo *c, M7FifoControl *p,
    const M7WholeTiming *s, const M7FifoWindow *w, uint64_t now, uint64_t age, int smooth)
{
    const uint64_t rx = s->receive, limit = w->limit, refresh = w->refresh;
    if (!s->next.valid || !rx || s->assembled < rx || s->assembled > now ||
        !refresh || !w->tolerance || w->goal < 9000 || w->goal >= 10000 ||
        limit <= M7_REPAIR_AGE_US || limit <= refresh || limit > M7_FIFO_MAX_AGE_US ||
        now-rx >= limit || rx > UINT64_MAX-limit) {
        *c = (M7AdaptiveFifo){0};
        *p = (M7FifoControl){0};
        return 0;
    }
    const uint32_t frames = s->next.seq-c->source.seq;
    const uint32_t ticks = s->next.rtp-c->source.rtp;
    const uint64_t period = (ticks*100ULL+4)/9;
    const int linked = c->source.valid && c->source.hdr == s->next.hdr &&
        frames && frames <= 7 && ticks && ticks <= 9000;
    if (!linked) {
        *c = (M7AdaptiveFifo){0};
        *p = (M7FifoControl){0};
    }
    m7_fifo_arrival(p, rx, period, w->refresh);
    if (age) c->age = age < limit ? age : limit;
    else m7_fifo_adjust(c, p, w);

    const int projected = linked && w->slot.deadline > c->deadline && w->slot.interval;
    const uint64_t anchor = projected ? w->slot.deadline : p->scan;
    const uint64_t prior = projected ? w->slot.interval : c->interval;
    const unsigned parts = projected ? p->projections+1 : frames;
    const uint64_t expires = rx+limit;
    uint64_t due = rx+c->age;
    if (linked && period >= refresh/2) {
        uint64_t sample = period/parts;
        // A single long source stall should spend buffer, not turn into a
        // new frame rate. Bound its influence on the eight-sample filter.
        if (p->rate) {
            if (sample > p->rate+refresh) sample = p->rate+refresh;
            if (sample+refresh < p->rate) sample = p->rate-refresh;
        }
        p->rate = p->rate ? (7*p->rate+sample+4)/8 : sample;
        if (p->rate < refresh) p->rate = refresh;
        uint64_t next = m7_fifo_forecast(s, w->header);
        if (projected && next > 20000) next /= parts;
        if (!next && now > p->arrival+p->rate) next = now-p->arrival+w->tolerance;
        const uint64_t rate = next ? (2*p->rate+next)/3 : p->rate;
        uint64_t gap = projected ? sample : period;
        if (prior >= refresh && (projected || frames == 1)) {
            // Damped correction of both speed and phase. Keep the rest of
            // the tolerance available for independent scanout variation.
            const uint64_t phase = p->arrival+c->age > anchor ? p->arrival+c->age-anchor : 0;
            // With an explicit reserve, keep the nominal correction at
            // v5's default 99.50% setting across the entire goal sweep.
            // This keeps the tolerance for planned motion stable.
            const uint64_t misses = 10000-w->goal;
            uint64_t step = age ? 8ULL*w->tolerance/15 :
                w->tolerance/2 + w->tolerance*misses/(10*(100+misses));
            // With outstanding hitches and a slower source, there is
            // more than a quarter refresh of usable catch-up per slot.
            // Recover faster while retaining headroom for flip noise.
            if (4*(p->rate-refresh)*p->pressure >= refresh*M7_FIFO_PRESSURE_MAX)
                step = 13ULL*w->tolerance/20;
            // At slower cadences, hold small corrections and use the
            // near-expiry recovery budget for larger changes.
            const uint64_t floor = refresh+2ULL*w->tolerance;
            const int damp = smooth && prior > floor && p->rate > floor;
            if (damp) step = 3ULL*w->tolerance/5;
            uint64_t down = step;
            if (anchor+prior+refresh/2 >= expires && down < 3ULL*w->tolerance/5)
                down = 3ULL*w->tolerance/5;
            if (smooth && age && !projected && frames == 1 &&
                period <= floor && p->rate <= floor && phase+refresh/2 >= prior) {
                // Near refresh a late scan can be followed by a minimum
                // interval before feedback reaches us. Leave room for that
                // swing instead of spending the tolerance on request jitter.
                // For steady input the unclipped phase error has a double
                // pole at 15/16. Correct drift without oscillating. Return
                // to fast recovery once we fall half a refresh behind.
                gap = (phase + 30*rate + 225*prior + 128)/256;
            } else {
                gap = (phase+4*rate+3*prior)/8;
            }
            if (damp && (gap > prior ? gap-prior : prior-gap) < w->tolerance/10)
                gap = prior;
            if (gap+down < prior) gap = prior-down;
            if (gap > prior+step) gap = prior+step;
            // Near refresh a single forced long interval can take many
            // frames to unwind. The remaining steps E-D, E-2D, ... add
            // at least E*(E-D)/(2D) delay. If we are already half a
            // refresh behind and that ramp would add another half, resume
            // source cadence now. Keep the readiness and scan floors below.
            if (age && !projected && frames == 1 && p->rate <= refresh+w->tolerance &&
                prior > rate+2ULL*w->tolerance && phase+refresh/2 < rate) {
                const uint64_t excess = prior-rate;
                if (excess*(excess-down) > down*refresh) gap = rate;
            }
            // A source pause can push the rate filter up by one eighth
            // of a refresh. When RTP is back near refresh after missing
            // a full slot, don't reproduce the pause in the next interval.
            const int resuming = age && !projected && frames == 1 && period <= refresh+w->tolerance &&
                prior > 2*refresh && p->rate <= refresh+refresh/8+w->tolerance;
            if (resuming) gap = period;
            const uint64_t earliest = m7_fifo_earliest(c, p, s, w);
            if (anchor+gap < earliest) {
                if (!projected && !resuming) gap = (phase+3*prior)/4;
                if (anchor+gap < earliest) gap = earliest-anchor;
            } else if (!projected && anchor+gap > expires) {
                gap = next ? next : p->rate;
            }
        }
        // Bound deliberate retiming against this source step, including
        // the first normal interval after a long host frame. Readiness
        // and the display floor can still force a miss.
        if (age && projected && frames == 1 && c->deadline+period > anchor) {
            // A projection already spent part of the source interval.
            // Preserve the remaining motion instead of pulling an original
            // forward and paying the missing time on a later picture.
            const uint64_t remaining = c->deadline+period-anchor;
            if (gap+w->tolerance/2 < remaining) gap = remaining-w->tolerance/2;
        }
        if (age && !projected && frames == 1) {
            const uint64_t margin = w->tolerance/2;
            if (gap+margin < period) gap = period-margin;
            if (gap > period+margin) gap = period+margin;
            const uint64_t earliest = m7_fifo_earliest(c,p,s,w);
            if (anchor+gap < earliest) gap = earliest-anchor;
        }
        due = anchor+(gap > refresh ? gap : refresh);
    } else {
        p->rate = 0;
    }
    if (due > expires) due = expires;
    if (due < now) due = now;
    // The panel cannot scan faster than refresh, even if an early packet
    // clips the requested deadline. Never feed that impossible short step
    // into the following comparison or issue a request beyond the limit.
    p->scan = linked && anchor+refresh > due ? anchor+refresh : due;
    c->interval = linked ? (p->scan-anchor)/(projected ? 1 : frames) : 0;
    c->deadline = due;
    c->source = s->next;
    p->projections = 0;
    return due;
}

static inline uint64_t m7_predictive_at_age(M7AdaptiveFifo *c, M7FifoControl *p,
    const M7WholeTiming *s, const M7FifoWindow *w, uint64_t now, uint64_t age)
{
    return m7_predictive_plan(c,p,s,w,now,age,0);
}

static inline uint64_t m7_predictive_smooth(M7AdaptiveFifo *c, M7FifoControl *p,
    const M7WholeTiming *s, const M7FifoWindow *w, uint64_t now, uint64_t age)
{
    return m7_predictive_plan(c,p,s,w,now,age,1);
}

static inline uint64_t m7_predictive_advance(M7AdaptiveFifo *c, M7FifoControl *p,
    const M7WholeTiming *s, const M7FifoWindow *w, uint64_t now)
{
    return m7_predictive_at_age(c, p, s, w, now, 0);
}

// After submitting the GPU draw, spend only existing slack on the next
// header. Leave a refresh plus a third for submission and the compositor.
static inline uint64_t m7_fifo_lookahead(uint64_t receive, uint64_t due, uint64_t now,
                                          unsigned refresh)
{
    const uint64_t margin = refresh+refresh/3;
    if (!refresh || !receive || receive > now || due <= now || due-now <= margin ||
        now-receive >= margin) return 0;
    uint64_t latest = due-margin;
    if (latest > receive+margin) latest = receive+margin;
    return latest-now > 5000 ? now+5000 : latest;
}
