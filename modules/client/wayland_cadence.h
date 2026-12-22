#pragma once
#include "core_deadline.h"

// GPU-query retirement and Wayland feedback can arrive in either order.
// Keep them by original presentation ID. Replacements never train this
// estimate and an old query cannot be assigned to a newer frame.
enum { M7_READY_PENDING = 8, M7_READY_SAMPLES = 128 };
typedef struct {
    uint64_t id, target, gpu, flip, base, receive, age, decode_start;
} M7ReadySample;
typedef struct {
    M7ReadySample pending[M7_READY_PENDING];
    int32_t tail[M7_READY_SAMPLES], phase[M7_READY_SAMPLES];
    unsigned count, cursor, lead;
    int32_t min_tail, min_phase;
    unsigned calibrated;
} M7ReadyHistory;

static inline int m7_ready_order(const void *a, const void *b)
{
    const int32_t x = *(const int32_t *)a, y = *(const int32_t *)b;
    return (x > y) - (x < y);
}

static inline void m7_ready_observe(M7ReadyHistory *history, uint64_t id, uint64_t gpu,
                                    uint64_t flip, unsigned refresh)
{
    M7ReadySample *p = &history->pending[id % M7_READY_PENDING];
    if (!id || p->id != id || !p->target || !refresh) return;
    if (gpu) p->gpu = gpu;
    if (flip) p->flip = flip;
    if (!p->gpu || !p->flip) return;
    p->id = 0;
    if (p->flip < p->gpu || p->flip - p->gpu > 4ULL * refresh ||
        p->flip + refresh < p->target || p->flip > p->target + 4ULL * refresh) return;
    history->tail[history->cursor] = (int32_t)(p->flip - p->gpu);
    history->phase[history->cursor] = (int32_t)((int64_t)p->flip - (int64_t)p->target);
    history->cursor = (history->cursor + 1) % M7_READY_SAMPLES;
    if (history->count < M7_READY_SAMPLES) ++history->count;
    if (history->cursor % 16) return;
    // With ample headroom the compositor follows the timed request. With
    // a late GPU it instead follows the image-ready semaphore. The lower
    // envelopes of those two delays reveal where the constraint changes.
    int32_t tails[M7_READY_SAMPLES], phases[M7_READY_SAMPLES];
    const unsigned n = history->count;
    for (unsigned i = 0; i < n; ++i) {
        tails[i] = history->tail[i];
        phases[i] = history->phase[i];
    }
    qsort(tails, n, sizeof(*tails), m7_ready_order);
    qsort(phases, n, sizeof(*phases), m7_ready_order);
    const int64_t lead = (int64_t)tails[n/20] - phases[n/20];
    history->lead = lead < 0 ? 0 : lead > refresh ? refresh : (unsigned)lead;
    // Ordinary VRR can hold every picture until its deadline. The extra
    // hold then inflates flip-gpu without changing the compositor cost.
    // Track the two lower envelopes independently until a surface reset:
    // one is visible on GPU-limited frames, the other on early frames.
    if (!history->min_tail || tails[n/20] < history->min_tail) history->min_tail = tails[n/20];
    if (!history->calibrated || phases[n/20] < history->min_phase) history->min_phase = phases[n/20];
    const int64_t measured = (int64_t)history->min_tail - history->min_phase;
    history->calibrated = measured < 0 ? 0 : measured > refresh ? refresh : (unsigned)measured;
}

typedef struct {
    M7Motion last;
    uint64_t flip;
    unsigned projected;
    uint64_t ordinary, to_swap, recovery;
    uint64_t ordinary_misses, swap_misses, recovery_misses;
    uint64_t evaluated_us;
    uint64_t projection_target, phase_misses;
} M7WholeCadence;

// FSR diagnostics compare displayed motion to the requested step, including
// projections. Keep coverage time separate from the number of failed pairs.
// These are not the provider's rolling VRR score or controller input.
static inline int m7_whole_miss(M7WholeCadence *s, uint64_t actual, uint64_t intended,
                                unsigned tolerance)
{
    s->evaluated_us += actual;
    return (actual > intended ? actual - intended : intended - actual) > tolerance;
}

static inline uint64_t m7_whole_misses(const M7WholeCadence *s)
{
    return s->ordinary_misses + s->swap_misses + s->recovery_misses;
}

static inline uint64_t m7_whole_original_interval(const M7WholeCadence *s, M7Motion motion, uint64_t flip)
{
    const uint32_t step = motion.seq - s->last.seq;
    const uint32_t ticks = motion.rtp - s->last.rtp;
    // A returning original may share the last projected sequence or follow
    // it. Several predictions during a source stall can all share one ID.
    if (s->flip && flip > s->flip && motion.valid && motion.hdr == s->last.hdr &&
        (step == s->projected + 1 || (s->projected && step == s->projected)) &&
        ticks && ticks <= 9000) return (ticks * 100 + 4) / 9;
    return 0;
}

static inline void m7_whole_original(M7WholeCadence *s, M7Motion motion, uint64_t flip,
                                     unsigned tolerance)
{
    const uint64_t intended = m7_whole_original_interval(s, motion, flip);
    if (intended) {
        uint64_t actual = flip - s->flip;
        int miss = m7_whole_miss(s, actual, intended, tolerance);
        if (s->projected) {
            ++s->recovery;
            s->recovery_misses += miss;
        } else {
            ++s->ordinary;
            s->ordinary_misses += miss;
        }
    }
    s->last = motion;
    s->flip = motion.valid ? flip : 0;
    s->projected = 0;
}

static inline uint64_t m7_whole_projection_interval(const M7WholeCadence *s, uint64_t target,
                                                    uint64_t flip, uint32_t sequence)
{
    uint32_t covered = sequence - s->last.seq;
    if (!s->flip || flip <= s->flip || target <= s->flip ||
        target - s->flip > 50000 || !covered ||
        (covered != s->projected && covered != s->projected + 1)) return 0;
    return target - s->flip;
}

static inline void m7_whole_projection(M7WholeCadence *s, uint64_t target, uint64_t flip,
                                       unsigned tolerance, uint32_t sequence)
{
    if (!m7_whole_projection_interval(s, target, flip, sequence)) {
        s->flip = 0;
        return;
    }
    ++s->to_swap;
    // A chain samples the same two decoded images. Keep its requested
    // motion clock anchored to the original flip, even after a late swap.
    // The first period already includes any advance of that original.
    if (!s->projected) s->projection_target = s->flip;
    s->projection_target += target - s->flip;
    const uint64_t phase_error = flip > s->projection_target ?
        flip - s->projection_target : s->projection_target - flip;
    s->phase_misses += phase_error > tolerance;
    s->swap_misses += m7_whole_miss(s, flip - s->flip, target - s->flip, tolerance);
    // Advance motion by the predicted whole step, independent of flip error.
    s->last.rtp += ((target - s->flip) * 9 + 50) / 100;
    s->flip = flip;
    s->projected = sequence - s->last.seq;
}

static inline void m7_whole_swap(M7WholeCadence *s, uint64_t target, uint64_t flip,
                                 unsigned tolerance)
{
    m7_whole_projection(s, target, flip, tolerance, s->last.seq + 1);
}

// One pending Vulkan present. The next picture may already be planned when
// the previous feedback arrives. Keep its source clock and WSI target separate.
typedef struct {
    uint64_t id, plan, target, submit, flip, latest, earliest, expires;
    uint32_t seq, hdr, source, motion, period, refresh;
} M7FlipSlot;

enum { M7_FLIP_WINDOW = 8, M7_FLIP_MAX_CYCLE = 16, M7_FLIP_HISTORY = 3*M7_FLIP_MAX_CYCLE };
typedef struct {
    M7FlipSlot last;
    int64_t offsets[M7_FLIP_HISTORY];
    unsigned count, cursor, aligned, quantized, steady;
} M7FlipSync;

typedef struct {
    unsigned pairs, adjusted, motion_over_1ms, over_tolerance;
    uint64_t max_adjustment;
    uint64_t source, motion, target, submit, flip, mismatch;
} M7FlipStats;

// Only an accepted, on-time FSR proposal gets to use its remaining hold.
static inline M7FlipSlot m7_flip_plan(const M7FrameMeta *meta, uint64_t start,
    uint64_t plan, unsigned period, unsigned motion, unsigned refresh, uint64_t overlap)
{
    if (!plan || period <= refresh || period > M7_REPAIR_AGE_US || !meta->tags[2] ||
        meta->lost_packets || !meta->receive_us || meta->receive_us > meta->reassembled_us ||
        meta->reassembled_us > meta->decode_submit_us || meta->decode_submit_us > start)
        return (M7FlipSlot){0};
    uint64_t queued = meta->decode_submit_us-meta->reassembled_us;
    if (queued >= period) return (M7FlipSlot){0};
    uint64_t latest = start + period + m7_vrr_submission_lead_us(refresh)
                    - m7_repair_queue_charge_for_hold_us(queued,period,overlap);
    uint64_t expires = meta->receive_us + M7_REPAIR_AGE_US;
    return (M7FlipSlot){.seq=meta->tags[0], .hdr=meta->tags[3], .source=meta->tags[1],
        .motion=motion, .plan=plan, .target=plan, .period=period, .refresh=refresh,
        .expires=expires, .latest=latest < expires ? latest : expires};
}

static inline int m7_flip_adjacent(const M7FlipSlot *a, const M7FlipSlot *b)
{
    return a->flip && a->period && b->period && a->hdr == b->hdr &&
           a->seq+1 == b->seq && b->source-a->source > 0 && b->source-a->source <= 4500 &&
           b->motion-a->motion > 0 && b->motion-a->motion <= 4500 && b->plan > a->plan;
}

static inline int m7_flip_steady(const M7FlipSlot *a, const M7FlipSlot *b, unsigned tolerance)
{
    return llabs((int64_t)b->period-a->period) < tolerance/2 &&
           llabs((int64_t)(b->plan-a->plan)-b->period) < tolerance/2 &&
           b->plan >= b->earliest+2*tolerance && b->plan+2*tolerance <= b->latest;
}

// Compare only adjacent, hardware-confirmed presentations. A prediction,
// missed callback or output change breaks the chain in the Wayland adapter.
static inline void m7_flip_observe(M7FlipSync *s, M7FlipStats *stats, M7FlipSlot b,
                                   unsigned tolerance)
{
    const M7FlipSlot *a = &s->last;
    if (!b.period || !b.submit || b.flip < b.submit || !b.target) {
        *s = (M7FlipSync){0};
        return;
    }
    if (m7_flip_adjacent(a, &b) && b.id == a->id+1 && b.flip > a->flip &&
        b.submit > a->submit && b.target > a->target) {
        int64_t source = ((b.source-a->source)*100+4)/9;
        int64_t motion = ((b.motion-a->motion)*100+4)/9;
        int64_t flip = b.flip-a->flip;
        // Allow more phase travel only after a full history of stable
        // spacing, with room to reach every requested slot.
        if (m7_flip_steady(a,&b,tolerance)) {
            if (s->steady < M7_FLIP_HISTORY-1) ++s->steady;
        } else s->steady = 0;
        ++stats->pairs;
        uint64_t adjustment = llabs((int64_t)b.target-(int64_t)b.plan);
        stats->adjusted += adjustment != 0;
        if (adjustment > stats->max_adjustment) stats->max_adjustment = adjustment;
        stats->source += llabs(source-b.period);
        stats->motion += llabs(motion-b.period);
        stats->target += llabs((int64_t)(b.target-a->target)-b.period);
        stats->submit += llabs((int64_t)(b.submit-a->submit)-b.period);
        stats->flip += llabs(flip-b.period);
        stats->mismatch += llabs(flip-motion);
        stats->motion_over_1ms += llabs(flip-motion) > 1000;
        stats->over_tolerance += llabs(flip-motion) > tolerance;
        // A VRR request can still be scanned out at a fixed rate. Look
        // for hardware flips on the refresh grid while requests drift
        // through it. Stable delay alone is no evidence of quantization.
        unsigned refresh = b.refresh;
        if (refresh && a->refresh == refresh && llabs(flip - (flip+refresh/2)/refresh*refresh) <= 50) {
            if (s->aligned < M7_FLIP_WINDOW-1) ++s->aligned;
            if (!s->quantized && s->aligned == M7_FLIP_WINDOW-1) {
                unsigned first = (s->cursor+M7_FLIP_HISTORY-(M7_FLIP_WINDOW-1)) % M7_FLIP_HISTORY;
                int64_t delay = (int64_t)b.flip - (int64_t)b.target;
                s->quantized = llabs(delay-s->offsets[first]) >= tolerance;
            }
        } else s->aligned = s->quantized = 0;
    } else {
        *s = (M7FlipSync){0};
    }
    s->last = b;
    // Learn the delay relative to the request we actually made. Including
    // the previous correction here would feed it back as another miss.
    s->offsets[s->cursor] = (int64_t)b.flip - (int64_t)b.target;
    s->cursor = (s->cursor+1) % M7_FLIP_HISTORY;
    if (s->count < M7_FLIP_HISTORY) ++s->count;
}

// Age 1 is the last confirmed presentation, relative to its own request.
static inline int64_t m7_flip_offset(const M7FlipSync *s, unsigned age)
{
    return s->offsets[(s->cursor+M7_FLIP_HISTORY-age) % M7_FLIP_HISTORY];
}

static inline int64_t m7_flip_delay(const M7FlipSync *s, unsigned tolerance, int *periodic)
{
    *periodic = 0;
    // Don't integrate a persistent change in compositor latency. Two
    // matching observations already agree on the new display delay.
    int64_t last = m7_flip_offset(s,1);
    int64_t prev = m7_flip_offset(s,2);

    // A compositor can impose a periodic wait with many ordinary flips
    // between peaks. Require three complete cycles to match, including
    // every intervening sample. Check a fourth cycle when available to
    // reject short accidental repeats in otherwise noisy feedback.
    for (unsigned period=3; period*3<=s->count; ++period) {
        int64_t next = m7_flip_offset(s,period);
        if (llabs(next-last) < tolerance) continue;
        unsigned age = 1;
        for (; age<=period; ++age) {
            int64_t x = m7_flip_offset(s,age);
            if (llabs(x-m7_flip_offset(s,age+period)) > tolerance/4 ||
                llabs(x-m7_flip_offset(s,age+2*period)) > tolerance/4 ||
                (period*4 <= s->count &&
                 llabs(x-m7_flip_offset(s,age+3*period)) > tolerance/4)) break;
        }
        if (age > period) { *periodic = 1; return next; }
    }
    if (llabs(last-prev) < tolerance) return last;

    // A steady short/long pattern can be over tolerance even when each
    // side is close to the average. Require four distinct, repeating pairs
    // before predicting the other side instead of the usual delay.
    unsigned i = 0;
    for (; i<M7_FLIP_WINDOW; i+=2) {
        int64_t x = m7_flip_offset(s,i+2);
        int64_t y = m7_flip_offset(s,i+1);
        if (llabs(x-prev) >= tolerance || llabs(y-last) >= tolerance ||
            (last > prev ? y-x : x-y) < tolerance) break;
    }
    if (i == M7_FLIP_WINDOW) { *periodic = 1; return prev; }

    // The middle four ignore isolated stalls without discarding their
    // actual flip timestamps.
    int64_t sorted[M7_FLIP_WINDOW];
    for (unsigned i=0; i<M7_FLIP_WINDOW; ++i) {
        int64_t sample = m7_flip_offset(s,i+1);
        unsigned j=i;
        while (j && sorted[j-1] > sample) { sorted[j]=sorted[j-1]; --j; }
        sorted[j]=sample;
    }
    return (sorted[2] + sorted[3] + sorted[4] + sorted[5])/4;
}

// Independent variations in two adjacent scanouts can add up to a miss
// even when neither delay moves a full tolerance from the usual value.
// A phase correction is only useful if the delay is not simply drifting.
static inline int m7_flip_variable_delay(const M7FlipSync *s, unsigned tolerance,
                                         int64_t *forecast, unsigned *slack)
{
    unsigned n = s->steady == M7_FLIP_HISTORY-1 ? M7_FLIP_HISTORY : 3*M7_FLIP_WINDOW;
    if (s->count < n) return 0;
    int64_t last = m7_flip_offset(s,1);
    int64_t low = last, high = last, total = 0;
    unsigned changes = 0;
    for (unsigned i=1; i<=n; ++i) {
        int64_t x = m7_flip_offset(s,i);
        if (x < -M7_REPAIR_AGE_US || x > M7_REPAIR_AGE_US) return 0;
        if (x < low) low = x;
        if (x > high) high = x;
        total += x;
        if (i > 1) {
            int64_t change = llabs(x-m7_flip_offset(s,i-1));
            changes += change >= tolerance/4;
        }
    }
    // An isolated stall or a step in latency does not establish jitter.
    if (changes < n/3 || high-low <= tolerance) return 0;
    int64_t center = (total-low-high)/(n-2);
    if (llabs(last-center) > tolerance && llabs(last-m7_flip_offset(s,2)) < tolerance)
        return 0;

    // Positive lag-one correlation moves the forecast toward the latest
    // delay. Twice the cross product cannot exceed the sum of squares.
    int64_t mean = total/n, cross = 0, energy = 0;
    for (unsigned i=1; i<n; ++i) {
        int64_t x = m7_flip_offset(s,i)-mean, y = m7_flip_offset(s,i+1)-mean;
        cross += 2*x*y;
        energy += x*x+y*y;
    }
    // Unpredictable variation wider than the entire correction budget
    // still gets the existing outlier and periodic correction.
    if (energy-(cross > 0 ? cross : 0) > 2LL*(n-1)*tolerance*tolerance) return 0;
    // With a stable source and bounded noise, the midpoint minimizes
    // the worst error across observed delays. Ignore weak correlation.
    *slack = 0;
    if (n == M7_FLIP_HISTORY && high-low < 2*tolerance) {
        *slack = tolerance-(unsigned)(high-low)/2;
        center = (high+low)/2;
        cross = 2*cross-energy;
    }
    *forecast = center + (cross > 0 ? (last-center)*cross/energy : 0);
    return 1;
}

// Follow a small displacement from the previous flip only when variation
// persists and there is room on both sides. Keep large, recurring delays
// on the normal correction path.
static inline int64_t m7_flip_follow(const M7FlipSync *s, const M7FlipSlot *b,
                                     int64_t interval, unsigned lead, unsigned tolerance,
                                     int64_t fallback)
{
    const M7FlipSlot *a = &s->last;
    int64_t delay;
    unsigned slack;
    if (!m7_flip_variable_delay(s,tolerance,&delay,&slack)) return fallback;
    if (!m7_flip_steady(a,b,tolerance)) slack = 0;
    int64_t plan = (int64_t)b->plan;
    int64_t carry = (int64_t)a->target-(int64_t)a->plan;
    int64_t motion = (int64_t)a->target+interval;
    int64_t target = (int64_t)a->flip+interval-delay;
    if (llabs(target-plan-carry) >= tolerance+tolerance/2) return fallback;

    // Keep the motion interval and slot inside tolerance. With an
    // unstable source, protect GPU time by limiting phase advances.
    // Leave a submission lead before the first-packet age limit.
    int64_t slot = (int64_t)a->target+b->period;
    int64_t low = (motion > slot ? motion : slot)-tolerance+1;
    int64_t high = (motion < slot ? motion : slot)+tolerance-1;
    int64_t advance = slack ? 2*lead : tolerance/4;
    int64_t hold = slack ? lead : tolerance;
    // A change in the estimate must not force a one-frame phase reset.
    if (-carry > advance+tolerance/4 && -carry <= 2*lead) advance = -carry-tolerance/4;
    if (carry > hold+tolerance/4 && carry <= lead) hold = carry-tolerance/4;
    if (low < plan-advance) low = plan-advance;
    if (high > plan+hold) high = plan+hold;
    int64_t expires = (int64_t)b->expires-lead;
    if (high > expires) high = expires > plan ? expires : plan;
    if (low > high) return fallback;

    int64_t pull = carry/M7_FLIP_WINDOW;
    if (slack) {
        // Center within the usable phase range. A slow return preserves
        // room for variations in the next scanout.
        int64_t available = plan - (int64_t)b->earliest;
        if (available > advance) available = advance;
        int64_t offset = available > hold ? (available-hold)/2 : 0;
        pull = (carry+offset)/4;
        int64_t step = slack;
        if (step > tolerance/16) step = tolerance/16;
        if (pull < -step) pull = -step;
        if (pull > step) pull = step;
    }
    target -= pull;
    return target < low ? low : target > high ? high : target;
}

// Called after the one-pending gate, before the existing admission sleep.
// Work in the previous confirmed flip's clock, without moving the RTP fit.
static inline uint64_t m7_flip_target(const M7FlipSync *s, const M7FlipSlot *b,
                                     uint64_t now, unsigned lead, unsigned refresh,
                                     unsigned tolerance)
{
    const M7FlipSlot *a = &s->last;
    if (s->count < M7_FLIP_WINDOW || !m7_flip_adjacent(a,b) || !tolerance || !refresh ||
        b->period <= refresh || b->period > M7_REPAIR_AGE_US || a->flip > now ||
        now-a->flip > M7_REPAIR_AGE_US || b->plan > b->latest)
        return b->plan;

    // Forecast the next visible interval if we keep the existing phase.
    // Periodic delays and large single errors get the full correction.
    int64_t carry = (int64_t)a->target - (int64_t)a->plan;
    // An unmodified picture still depicts its original RTP instant, even
    // when the provider proposed a slightly different nominal interval.
    int64_t interval = ((b->motion-a->motion)*100+4)/9;
    if (interval < refresh) interval = refresh;
    int64_t plan = (int64_t)b->plan;
    int periodic;
    int64_t ideal = (int64_t)a->flip + interval - m7_flip_delay(s,tolerance,&periodic);
    // For content close to an integer divisor, keep both the CPU release
    // and the WSI request inside the same refresh. Chasing the last delay
    // here causes a late flip followed by a one-refresh catch-up.
    int64_t span = (interval+refresh/2)/refresh*refresh;
    int locked = s->quantized && b->refresh == refresh && span >= 2*refresh &&
                 llabs(span-interval) < tolerance;
    if (locked) {
        ideal = (int64_t)a->flip + span - ((int64_t)refresh-lead)/2;
        int64_t center = (int64_t)a->target + b->period;
        if (ideal < center-tolerance+1) ideal = center-tolerance+1;
        if (ideal > center+tolerance-1) ideal = center+tolerance-1;
    }
    // A 120 Hz output can't show a shortfall of 500 us on an 8620 us
    // interval: even an immediately ready flip takes at least 8333 us.
    if (ideal > plan+carry && interval-refresh < tolerance) ideal = plan+carry;
    int64_t target = ideal;
    int64_t change = llabs(ideal-(plan+carry));
    if (!locked && change < tolerance) {
        // No new miss. Ease back to the source plan inside the deadband
        // rather than introducing a short frame right after a long one.
        int64_t recovery = tolerance/2;
        target = !carry ? plan : plan < ideal-recovery ? ideal-recovery :
                 plan > ideal+recovery ? ideal+recovery : plan;
    }
    if (!periodic && !s->quantized && interval-refresh >= 2*tolerance &&
        change < tolerance+tolerance/2)
        target = m7_flip_follow(s,b,interval,lead,tolerance,target);
    if (!locked && !carry && target == plan) return b->plan;

    uint64_t earliest = a->target + refresh;
    if (earliest < now+lead) earliest = now+lead;
    if (earliest < b->earliest) earliest = b->earliest;
    if (earliest > b->latest) return b->plan;
    if (target < (int64_t)earliest) return earliest;
    return (uint64_t)target > b->latest ? b->latest : (uint64_t)target;
}
