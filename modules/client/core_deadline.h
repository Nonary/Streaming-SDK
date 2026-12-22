#pragma once
#include <stdint.h>
#include <stdlib.h>
#include "frame_timing.h"
#include "repair_budget.h"
#include "qt-vrr/app/streaming/video/ffmpeg-renderers/pacer/vrr/scheduledlead.h"

// Optional whole-frame FSR only. Ordinary VRR uses the provider's plan(),
// not this source clock. Never give a projection to the original-frame scheduler.
// Independently measure adjacent hardware flips against their motion steps.
typedef struct {
    uint32_t seq, rtp, hdr, valid;
} M7Motion;

// Estimate the display delay of an ordinary WSI handoff. A refresh-limited
// flip only gives an upper bound. A projection has a different GPU workload:
// use its measured error for recovery, never as a delay training sample.
enum { M7_WHOLE_WARMUP = 8 };
typedef struct {
    uint64_t delay, previous;
    int64_t phase;
    unsigned samples, refresh, constrained;
} M7WholeClock;

static inline void m7_whole_feedback(M7WholeClock *c, uint64_t flip, uint64_t handoff,
                                      uint64_t swap_target, unsigned refresh, unsigned tolerance)
{
    if (!flip || (c->previous && (flip <= c->previous || flip-c->previous > 100000))) {
        *c = (M7WholeClock){0};
        if (!flip) return;
    }
    // Feedback at the refresh floor is censored. Preserve this separately
    // from phase so the slot clock can distinguish it from a true early flip.
    c->constrained = c->previous && flip <= c->previous + refresh + 50;
    if (swap_target) {
        if (c->previous && swap_target > c->previous && flip > c->previous)
            c->phase += (int64_t)flip - (int64_t)swap_target;
        else c->phase = 0;
        c->previous = flip;
        return;
    }
    c->refresh = refresh;
    uint64_t previous = c->previous;
    c->phase = 0;
    c->previous = flip;
    if (!handoff || flip < handoff || flip-handoff > M7_REPAIR_AGE_US || !tolerance)
        return;
    uint64_t delay = flip-handoff;
    if (previous && flip <= previous+refresh+50) {
        if (c->samples == M7_WHOLE_WARMUP) c->phase = (int64_t)delay - (int64_t)c->delay;
        return;
    }
    if (c->samples < M7_WHOLE_WARMUP) {
        c->delay = (c->delay*c->samples + delay)/(c->samples+1);
        ++c->samples;
        return;
    }
    int64_t error = (int64_t)delay - (int64_t)c->delay;
    // Limit the influence of a single GPU stall on the next several frames.
    int64_t limit = tolerance;
    int64_t step = error < -limit ? -limit : error > limit ? limit : error;
    c->delay = (uint64_t)((int64_t)c->delay + step/8);
    c->phase = (int64_t)delay - (int64_t)c->delay;
}

// Track the last effective release, including predicted GPU readiness. Moving the
// reserve in one jump produces a long/short pair even on perfectly even input.
typedef struct {
    M7Motion sent, next;
    uint64_t handoff, receive, assembled, reserve, period;
    M7WholeClock clock;
} M7WholeTiming;

static inline uint64_t m7_whole_reserve(int fps, int hz, int allowance)
{
    if (fps <= 0 || hz <= fps || allowance < 250 || allowance > 4000) return 0;
    uint64_t budget = 1000ULL * allowance / fps;
    uint64_t refresh = 1000000ULL / hz;
    // Leave room to see the next packet across an FPS change when the
    // user has allowed the extra buffering. Preserve one-frame profiles.
    uint64_t hold = allowance > 1000 ? refresh + refresh / 3 : refresh;
    return (budget < hold ? budget : hold) + m7_vrr_submission_lead_us(refresh);
}

static inline uint64_t m7_whole_target(const M7WholeTiming *s, uint64_t target,
                                        uint64_t now, uint64_t minimum, unsigned tolerance)
{
    if (!s->next.valid || !s->receive || s->assembled < s->receive ||
        s->assembled > now || now - s->receive >= M7_REPAIR_AGE_US)
        return target;
    const uint64_t expires = s->receive + M7_REPAIR_AGE_US;
    const uint32_t ticks = s->next.rtp - s->sent.rtp;
    const uint32_t step = s->next.seq - s->sent.seq;
    const int linked = s->handoff && s->sent.valid && s->sent.hdr == s->next.hdr;
    uint64_t desired = s->assembled + s->reserve;
    int follow = 0;
    const int recovery = minimum && minimum <= expires;
    if (recovery) {
        // The missing original was replaced. Its successor's RTP now tells
        // us how much motion the two steps actually covered.
        desired = minimum;
        if (linked && ticks <= 9000 && ((step == 2 && ticks >= 900) ||
                                       (step == 1 && ticks >= 675))) {
            desired = s->handoff + (ticks * 100 + 4) / 9;
            follow = 1;
        }
    } else if (linked && step == 1 && ticks >= 450 && ticks <= 9000) {
        // Continuous whole-frame FSR owns its reserve. Feeding back the
        // provider's deadline here compounds the previous FSR hold.
        follow = 1;
        // Leave most of the tolerance for actual presentation jitter.
        // Follow large rate changes immediately.
        uint64_t period = (ticks * 100 + 4) / 9;
        const uint64_t slew = tolerance / 8;
        int64_t change = (int64_t)period - (int64_t)s->period;
        // The preceding release already includes its phase adjustment.
        // Don't feed that correction back as a change in source speed.
        if (!s->clock.phase && s->period && llabs(change) <= 2 * (tolerance - slew)) {
            int64_t limit = tolerance / 4;
            change /= 2;
            if (change > limit) change = limit;
            if (change < -limit) change = -limit;
            period = (uint64_t)((int64_t)period - change);
        }
        const uint64_t expected = s->handoff + period;
        // Spend the reserve on short arrival excursions.
        if (desired > expected + 1000) desired = expected + slew;
        else if (desired + 1000 < expected) desired = expected - slew;
        else if (desired > expected + 8) desired = expected + 8;
        else if (desired + 8 < expected) desired = expected - 8;
    } else if (target > desired) {
        // On startup or a discontinuity, fall back to ordinary VRR.
        desired = target;
    }
    // Keep this a one-interval correction. The next observation is measured
    // against the corrected request, never against an obsolete nominal plan.
    if (follow && s->clock.samples == M7_WHOLE_WARMUP && s->clock.previous && desired > now) {
        int64_t phase = s->clock.phase;
        int64_t limit = recovery ? 2 * tolerance : tolerance;
        if (!recovery) {
            uint64_t buffered = s->assembled + s->reserve;
            // At the refresh floor another hold cannot fix an early flip.
            // Farther from the floor, a whole tolerance in either direction
            // on consecutive flips can require twice that much correction.
            // Use the extra buffer only on profiles that requested it.
            // Stop adding delay when less than half a reserve remains.
            int floor = desired <= s->handoff + s->clock.refresh + tolerance;
            uint64_t band = 2 * tolerance;
            if (!floor && s->reserve > s->clock.refresh + m7_vrr_submission_lead_us(s->clock.refresh)) {
                band = s->clock.refresh / 3;
                limit = 2 * tolerance;
                if (limit > s->clock.refresh / 8) limit = s->clock.refresh / 8;
            }
            if (phase > 0 && (floor || desired > buffered + band ||
                (desired > buffered && desired + s->reserve/2 >= expires))) phase = 0;
            if (phase < 0 && desired + band < buffered) phase = 0;
        }
        // A late flip followed by an on-time handoff compresses the next
        // motion step. On buffered profiles absorb more of that error, but
        // keep half a refresh free before expiry for the returning picture.
        // Never extend a negative correction or wait at the refresh floor.
        uint64_t refresh = s->clock.refresh;
        if (phase > 0 && refresh && s->reserve >= refresh + refresh/4 + m7_vrr_submission_lead_us(refresh)) {
            uint64_t room = expires > desired + refresh/2 ? expires - desired - refresh/2 : 0;
            uint64_t cap = refresh/4 < 4ULL*tolerance ? refresh/4 : 4ULL*tolerance;
            limit = (int64_t)(room < cap ? room : cap);
        }
        phase = phase < -limit ? -limit : phase > limit ? limit : phase;
        if (phase < 0 && (uint64_t)-phase > desired-now) desired = now;
        else desired = (uint64_t)((int64_t)desired + phase);
    }
    // An exhausted slot is released immediately. No wait can outlive the
    // existing first-packet age limit, even after a stall or a rate change.
    return desired > expires ? expires : desired;
}

// Optional scheduled-VRR entry point. The adapter passes a snapshot only.
// REAL finalizes the ordinary plan, PREVIEW reserves a future source slot,
// RELEASE consumes that slot with the newest confirmed display observation.
enum { M7_SLOT_REAL, M7_SLOT_PREVIEW, M7_SLOT_RELEASE };
typedef uint64_t (*M7DeadlineV1)(const M7WholeTiming *, unsigned kind,
    uint64_t target, uint64_t now, uint64_t motion, unsigned refresh, unsigned tolerance);

// Timed FIFO maps RTP to the client clock once per continuous run. Only
// originals advance this cursor. A speculative image reads it without
// consuming a timestamp. The fractional part carries the 90 kHz conversion
// across both variable frame durations and RTP rollover.
typedef struct {
    M7Motion source;
    uint64_t deadline;
    unsigned remainder;
} M7Playout;

typedef uint64_t (*M7PlayoutV1)(M7Playout *, const M7WholeTiming *, uint64_t now);

static inline uint64_t m7_playout_advance(M7Playout *clock, const M7WholeTiming *s, uint64_t now)
{
    if (!s->next.valid || !s->receive || s->assembled < s->receive ||
        s->assembled > now || now - s->receive >= M7_REPAIR_AGE_US || !s->reserve) {
        *clock = (M7Playout){0};
        return 0;
    }
    const uint64_t expiry = s->receive + M7_REPAIR_AGE_US;
    const uint32_t ticks = s->next.rtp - clock->source.rtp;
    const uint32_t frames = s->next.seq - clock->source.seq;
    uint64_t deadline = s->assembled + s->reserve;
    unsigned remainder = 4;
    if (clock->source.valid && s->next.hdr == clock->source.hdr &&
        frames && frames <= 7 && ticks >= 450 && ticks <= 9000) {
        const uint64_t time = ticks * 100ULL + clock->remainder;
        const uint64_t slot = clock->deadline + time / 9;
        // A late decode uses its original deadline, possibly already in the
        // past. Only a source/arrival discontinuity can start a new epoch.
        if (slot + s->reserve >= s->receive && slot <= expiry) {
            deadline = slot;
            remainder = time % 9;
        }
    }
    clock->source = s->next;
    clock->deadline = deadline < expiry ? deadline : expiry;
    clock->remainder = remainder;
    return clock->deadline;
}

// The controlled hold starts at assembly. The independent first-packet age
// limit also covers time spent in flight and cannot be borrowed twice.
static inline uint64_t m7_fifo_hold(int fps, int hz, int allowance)
{
    if (fps <= 0 || hz <= fps || allowance < 250 || allowance > 4000) return 0;
    uint64_t hold = 1000ULL * allowance / fps + m7_vrr_submission_lead_us(1000000ULL / hz);
    return hold < M7_REPAIR_AGE_US ? hold : M7_REPAIR_AGE_US;
}

typedef struct {
    M7Playout cursor;
    uint64_t room, recover;
    unsigned ticks;
} M7FifoClock;

typedef uint64_t (*M7PlayoutV2)(M7FifoClock *, const M7WholeTiming *, uint64_t now, uint64_t hold);

static inline uint64_t m7_fifo_advance(M7FifoClock *fifo, const M7WholeTiming *s,
                                      uint64_t now, uint64_t hold)
{
    if (!s->next.valid || !s->receive || s->assembled < s->receive ||
        s->assembled > now || !hold) {
        *fifo = (M7FifoClock){0};
        return 0;
    }
    M7Playout *c = &fifo->cursor;
    const uint64_t expires = s->receive + M7_REPAIR_AGE_US;
    const uint64_t limit = s->assembled + hold < expires ? s->assembled + hold : expires;
    const uint32_t frames = s->next.seq - c->source.seq;
    const uint32_t ticks = s->next.rtp - c->source.rtp;
    uint64_t deadline = limit;
    unsigned remainder = 4;
    if (c->source.valid && s->next.hdr == c->source.hdr &&
        frames && frames <= 7 && ticks >= 450 && ticks <= 9000) {
        const uint64_t time = ticks * 100ULL + c->remainder;
        const uint64_t next = c->deadline + time/9;
        // Follow the earliest arrivals. A late packet spends buffer, never
        // restarts a full hold or moves later slots. Clip an early arrival
        // at its limit rather than dropping back to a smaller initial buffer.
        if (next + M7_REPAIR_AGE_US >= s->receive && next <= limit) {
            deadline = next;
            remainder = time % 9;
            // Only recover clock drift if every packet in a full second
            // had headroom. Pay it back at most one RTP tick per frame.
            uint64_t step = fifo->recover < 11 ? fifo->recover : 11;
            if (step > limit - deadline) step = limit - deadline;
            deadline += step;
            fifo->recover -= step;
            if (!fifo->ticks || fifo->room > limit - deadline) fifo->room = limit - deadline;
            fifo->ticks += ticks;
            if (fifo->ticks >= 90000) {
                fifo->recover = fifo->room;
                fifo->ticks = 0;
            }
        } else {
            fifo->recover = fifo->ticks = 0;
        }
    } else {
        fifo->recover = fifo->ticks = 0;
    }
    c->source = s->next;
    c->deadline = deadline;
    c->remainder = remainder;
    // No hold on an expired frame. Keep the nominal RTP cursor for its
    // successor, even when the current image is already late.
    return now < expires ? deadline : 0;
}

// Keep the RTP mapping independent of the extra display queue. In particular,
// never compare the next delayed deadline to the old first-packet limit:
// that would clip away the accumulated reserve on each early arrival.
typedef struct {
    uint64_t epoch, block, peak, second, previous, offset;
} M7FifoBuffer;

// The user specifies a maximum in source frames. Only spend the part above
// the existing 25 ms budget, bounded by one additional 10 ms queue slot.
static inline uint64_t m7_fifo_extra(int fps, int hz, int allowance)
{
    if (!m7_fifo_hold(fps, hz, allowance)) return 0;
    uint64_t budget = 1000ULL * allowance / fps;
    if (budget <= M7_REPAIR_AGE_US) return 0;
    uint64_t extra = budget - M7_REPAIR_AGE_US;
    return extra < 10000 ? extra : 10000;
}

// Measure the shortfall against the unbuffered timestamp saved at commit.
// Retired GPU work includes packet and decode delays. Comparing against the
// adjusted target would make successful buffering switch itself off.
static inline void m7_fifo_observe(M7FifoBuffer *b, uint64_t base, uint64_t gpu,
                                   unsigned lead)
{
    if (!b->epoch || base < b->epoch || base < b->block || !gpu || !lead) return;
    // Use the second-largest shortfall in each two-second window. A lone
    // deschedule must not buy delay for every subsequent picture.
    if (!b->block || base - b->block >= 2000000) {
        b->previous = b->block && base - b->block < 4000000 ? b->second : 0;
        b->block = base;
        b->peak = b->second = 0;
    }
    if (gpu + lead <= base) return;
    uint64_t need = gpu + lead - base;
    if (need > b->peak) {
        b->second = b->peak;
        b->peak = need;
    } else if (need > b->second) {
        b->second = need;
    }
}

// A successful replacement censors the slow end of the real-frame sample
// distribution. Use the actual assembly time and the measured ordinary
// service estimate for these missing observations. Don't train on the
// projection's GPU time or advance the real playout clock.
static inline void m7_fifo_receipt(const M7FifoClock *fifo, M7FifoBuffer *b,
                                    uint32_t sequence, uint32_t rtp, uint64_t assembled,
                                    uint64_t service, unsigned lead)
{
    const M7Playout *c = &fifo->cursor;
    const uint32_t frames = sequence - c->source.seq;
    const uint32_t ticks = rtp - c->source.rtp;
    if (!c->source.valid || !c->deadline || !frames || frames > 7 || ticks < 450 ||
        ticks > 9000 || !assembled || !service || service > M7_REPAIR_AGE_US) return;
    uint64_t base = c->deadline + (ticks * 100ULL + c->remainder) / 9;
    m7_fifo_observe(b, base, assembled + service, lead);
}

typedef uint64_t (*M7PlayoutV3)(M7FifoClock *, M7FifoBuffer *, const M7WholeTiming *,
                               uint64_t now, uint64_t hold, uint64_t extra,
                               unsigned refresh, unsigned tolerance);

static inline uint64_t m7_buffered_advance(M7FifoClock *fifo, M7FifoBuffer *b,
                                          const M7WholeTiming *s, uint64_t now,
                                          uint64_t hold, uint64_t extra,
                                          unsigned refresh, unsigned tolerance)
{
    const M7Playout prior = fifo->cursor;
    uint64_t target = m7_fifo_advance(fifo, s, now, hold);
    const uint64_t base = fifo->cursor.deadline;
    const uint32_t frames = s->next.seq - prior.source.seq;
    const uint32_t ticks = s->next.rtp - prior.source.rtp;
    if (!extra || !base || !prior.source.valid || s->next.hdr != prior.source.hdr ||
        !frames || frames > 7 || ticks < 450 || ticks > 9000 ||
        base <= prior.deadline || base - prior.deadline > 100000 + M7_REPAIR_AGE_US) {
        *b = (M7FifoBuffer){0};
        b->epoch = base;
        return target;
    }
    uint64_t goal = b->second > b->previous ? b->second : b->previous;
    if (b->block && base > b->block + 4000000) goal = 0;
    if (goal > extra) goal = extra;
    // A step change to buffer depth is itself a hitch. Grow within a
    // fraction of the requested tolerance. Return latency more slowly,
    // without requesting an interval shorter than one refresh.
    if (goal > b->offset) {
        uint64_t add = goal - b->offset;
        b->offset += add < tolerance/4 ? add : tolerance/4;
    } else if (goal < b->offset && base - prior.deadline > refresh) {
        uint64_t trim = base - prior.deadline - refresh;
        if (trim > tolerance/16) trim = tolerance/16;
        b->offset -= trim < b->offset - goal ? trim : b->offset - goal;
    }
    if (b->offset > extra) b->offset = extra;
    return now < s->receive + M7_REPAIR_AGE_US + b->offset ? base + b->offset : 0;
}
