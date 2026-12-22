#pragma once
#include "cadence.h"
#include "../repair_budget.h"
#include "../qt-vrr/app/streaming/video/ffmpeg-renderers/pacer/vrr/scheduledlead.h"

// Fit a local source clock from real RTP samples. A stable game rate below
// the display ceiling leaves space to schedule the same number of presents.
// This has no sleeper or FIFO. The presenter owns the one final deadline.
enum { REPAIR_WINDOW = 32, REPAIR_RECENT = 16, REPAIR_WARMUP = 12, REPAIR_RECOVERY = 6 };
// FSR's 99.50% target is one miss per 200 consecutive real handoffs.
// It is independent of the user's time-weighted VRR goal. A full window
// of clean intervals releases reserve. One miss keeps it unchanged.
typedef struct {
  uint64_t handoff;
  uint32_t motion, intervals, missed, reserve_us;
  int late;
} RepairQuality;

static inline void repair_observe(RepairQuality *q, uint64_t handoff, uint32_t motion,
                                  uint32_t tolerance) {
  uint32_t ticks = motion-q->motion;
  if (!q->handoff || handoff <= q->handoff || !ticks || ticks > 4500 ||
      handoff-q->handoff > 100000) {
    *q = (RepairQuality){0};
  } else {
    int32_t error = (int32_t)(handoff-q->handoff) - (int32_t)((ticks*100+4)/9);
    if (error >= (int32_t)tolerance) q->late = 1;
    if (error >= (int32_t)tolerance || error <= -(int32_t)tolerance) ++q->missed;
    if (++q->intervals == 200) {
      // Extra lead helps late work only. The usual age and queue caps
      // still apply, and reserve changes slew through repair_reserve().
      if (q->late && (q->intervals-q->missed)*10000 < M7_REPAIR_GOAL_BP*q->intervals) {
        if (q->reserve_us < 1000) q->reserve_us += 500;
      } else if (!q->missed && q->reserve_us) q->reserve_us -= 500;
      q->intervals = q->missed = q->late = 0;
    }
  }
  q->handoff = handoff;
  q->motion = motion;
}

typedef struct {
  RepairQuality quality;
  uint32_t epoch, count, sequence, hdr, refresh, recovering;
  uint64_t id, target;
  uint32_t phase, shown, lost, adaptive_remaining, tail, last_period;
  int32_t original_offset_us, rounding;
  uint32_t elastic, async_uhd, spike_period, spike_remaining;
  uint32_t gpu_decode_us, gpu_draw_us, light;
  uint64_t prepare_us, overlap_us, handoff_us;
  struct { uint32_t rtp; uint64_t received, ready; } history[REPAIR_WINDOW];
} RepairClock;

typedef struct {
  uint64_t target;
  uint32_t period, phase;
  int candidate, run;
} RepairSlot;

typedef struct {
  double period, next; // RTP ticks per frame and predicted offset from the last real frame
} RepairFit;

static inline uint64_t repair_received(const M7FrameMeta *frame) {
  return frame->receive_us && frame->receive_us <= frame->reassembled_us ?
      frame->receive_us : frame->reassembled_us;
}

// All paths, including partial repairs and fallback originals, share the
// same one-period queue allowance and the same first-packet limit.
static inline uint64_t repair_latest(const RepairClock *clock, const M7FrameMeta *frame,
    uint64_t now, uint32_t period, uint32_t refresh) {
  uint64_t queued = frame->decode_submit_us - frame->reassembled_us;
  if (queued >= period) return 0;
  uint64_t charge = m7_repair_queue_charge_for_hold_us(queued, period, clock->overlap_us);
  uint64_t latest = now-charge+period+m7_vrr_submission_lead_us(refresh);
  uint64_t expires = repair_received(frame)+M7_REPAIR_AGE_US;
  return latest < expires ? latest : expires;
}

// Fit only prior real pictures. Current-frame error must not influence its
// own prediction. Differences from the newest timestamp handle RTP wrap.
static inline RepairFit repair_fit(const RepairClock *clock, unsigned n) {
  const unsigned end = clock->count - 1;
  const uint32_t last = clock->history[end].rtp;
  int64_t sum = 0, weighted = 0;
  for (unsigned age = 0; age < n; ++age) {
    uint32_t ticks = last - clock->history[end-age].rtp;
    sum += ticks;
    weighted += (int64_t)ticks * (2*(int)age + 1 - (int)n);
  }
  double period = 6.0*weighted / (n*(n*n-1));
  RepairFit fit = {period, period*(n+1)/2 - (double)sum/n};
  return fit;
}

static inline RepairFit repair_predict(const RepairClock *clock) {
  RepairFit fit = repair_fit(clock, clock->count);
  // Wait for at least eight older samples to distinguish the two trends.
  if (clock->count >= REPAIR_RECENT + 8 && fit.period > 0) {
    RepairFit recent = repair_fit(clock, REPAIR_RECENT);
    double shift = recent.next - fit.next;
    // Measure disagreement in sixteenths of a frame. Ignore the first
    // sixteenth, then blend over two more for phase and five for rate.
    // Rate needs more damping since it shifts every projected arrival.
    double drift = 16 * (shift < 0 ? -shift : shift) / fit.period - 1;
    if (drift > 0) {
      fit.next += shift * (drift < 2 ? drift/2 : 1);
      fit.period += (recent.period - fit.period) * (drift < 5 ? drift/5 : 1);
    }
  }
  return fit;
}

// A repeating short/long pair has a stable two-frame span. A straight line
// through alternating samples biases the slope, and clamping each half
// independently preserves the judder. Check four complete pairs before
// using their mean and require the new gap to match the expected side.
static inline int32_t repair_pair(const RepairClock *clock, uint32_t gap,
    uint32_t threshold, RepairFit *fit) {
  if (clock->count < 9) return 0;
  unsigned end = clock->count-1;
  int32_t delta[8], sum[2] = {0};
  for (unsigned i=0; i<8; ++i) {
    delta[i] = clock->history[end-i].rtp - clock->history[end-i-1].rtp;
    sum[i%2] += delta[i];
  }
  // Difference between either real gap and the pair mean, in RTP ticks.
  int32_t swing = (sum[1]-sum[0])/8;
  int32_t width = swing < 0 ? -swing : swing;
  if (width*100 < (int32_t)threshold*(clock->elastic ? 9 : 18)) return 0;
  int32_t band = (int32_t)threshold*9/200;
  if (band > width/4) band = width/4;
  for (unsigned i=0; i<=8; ++i) {
    int32_t error = i==8 ? (int32_t)gap - sum[1]/4 : delta[i] - sum[i%2]/4;
    if (error < -band || error > band) return 0;
  }
  fit->period = (sum[0]+sum[1])/8.;
  fit->next = fit->period + swing/2.;
  return swing;
}

// Only shorten warmup after an established cadence. Require five
// consistent intervals before using a shorter fit after a hitch.
static inline unsigned repair_warmup(const RepairClock *clock) {
  return clock->recovering ? REPAIR_RECOVERY : REPAIR_WARMUP;
}

static inline int repair_settled(const RepairClock *clock, unsigned n, double period) {
  for (unsigned i=clock->count-n+1; i<clock->count; ++i) {
    uint32_t gap = clock->history[i].rtp - clock->history[i-1].rtp;
    if (gap < period*.85 || gap > period*1.15) return 0;
  }
  return 1;
}

// Motion is measured between successive intended RTP phases. Keep this
// independent of network arrival, CPU readiness and deadline adjustments.
static inline uint32_t repair_motion_slot(const RepairClock *clock, RepairFit fit,
    int32_t offset, uint32_t gap, uint32_t refresh) {
  // The last original is the motion anchor when entering from ordinary VRR.
  // Steer a fifth of the way toward the fit on each frame, including entry.
  int32_t predicted = (int32_t)((4*(offset + fit.period) + fit.next)/5 + .5);
  // During sustained variation keep forward projection within a tenth
  // of a period. On Wayland VRR we can interpolate a late picture farther
  // between two known originals without extending the prediction range.
  for (unsigned i=clock->count-5; i<clock->count; ++i) {
    uint32_t delta = clock->history[i].rtp - clock->history[i-1].rtp;
    if (delta < fit.period*.9375 || delta > fit.period*1.0625) {
      int interpolate = clock->adaptive_remaining && predicted < (int32_t)gap;
      int32_t limit = (int32_t)(fit.period / (interpolate ? 6 : 10));
      if (predicted > (int32_t)gap + limit) predicted = (int32_t)gap + limit;
      if (predicted < (int32_t)gap - limit) predicted = (int32_t)gap - limit;
      break;
    }
  }
  // Keep adjacent motion samples strictly ordered, including at RTP wrap.
  int32_t ticks = predicted - offset;
  int32_t minimum = (int32_t)(((refresh+1)*9 + 99)/100);
  // A long interval in an otherwise faster sequence can miss a flip
  // around the second refresh. Bring that picture forward in time with
  // interpolation. Don't force steady slower games onto a faster clock.
  int32_t slow = (int32_t)((2*refresh-m7_vrr_submission_lead_us(refresh))*9/100);
  if (fit.period < slow && ticks > slow) {
    int32_t earliest = (int32_t)((3*gap+3)/4) - offset;
    int32_t limited = earliest > slow ? earliest : slow;
    if (ticks > limited) ticks = limited;
  }
  if (ticks < minimum) ticks = minimum;
  if (ticks > 2250) ticks = 2250;
  return ticks + offset > 0 ? (uint32_t)(ticks + offset) : gap;
}

static inline void repair_insert(uint64_t *sorted, unsigned n, uint64_t sample) {
  while (n && sorted[n-1] > sample) { sorted[n] = sorted[n-1]; --n; }
  sorted[n] = sample;
}

// Project delivery costs using the original RTP samples. The previous
// shader's phase shift is not a change in packet or decode latency.
static inline uint64_t repair_reserve(const RepairClock *clock, uint32_t phase,
    uint32_t nominal, uint32_t margin, uint64_t next, uint32_t threshold) {
  uint64_t ready[REPAIR_WINDOW], received[REPAIR_WINDOW];
  for (unsigned i=0; i<clock->count; ++i) {
    int32_t ticks = (int32_t)(phase - clock->history[i].rtp);
    int64_t delta = (int64_t)ticks*100/9;
    repair_insert(ready, i, clock->history[i].ready + delta);
    repair_insert(received, i, clock->history[i].received + delta);
  }
  // Cover the observed spread of packet completion and decode work.
  // Keep the low-jitter allowance at 2 ms and leave room for upload
  // during bursts, bounded by this interval and the absolute age cap.
  uint64_t early = ready[clock->count/5], late = ready[(clock->count*95-1)/100];
  uint64_t extra = late-early;
  if (extra < 2000) extra = 2000;
  if (extra > 4000) extra = 4000;
  uint64_t reserve = late + margin + extra;
  uint64_t cap = early + nominal*9/8;
  if (reserve > cap) reserve = cap;
  if (clock->async_uhd) {
    // Vulkan reports CPU submission, not GPU completion. Leave room for
    // decode, reconstruction and a late source frame within the same hold.
    uint64_t budget = nominal + M7_REPAIR_OVERLAP_US;
    if (clock->elastic && nominal >= 9300 && nominal <= 17500) {
      // With a fallback available the normal path only needs GPU time
      // and a small allowance for delivery variation. Retain a little
      // more headroom while the source itself is uneven.
      uint64_t limit = clock->adaptive_remaining ? 17800 : 10500;
      if (budget > limit) budget = limit;
    }
    if (clock->light) budget = (clock->gpu_decode_us ? clock->gpu_decode_us : 4300) + 4800;
    if (budget > clock->prepare_us) budget -= clock->prepare_us;
    else budget = 0;
    if (budget > 18500) budget = 18500;
    if (reserve < early + budget) reserve = early + budget;
  }
  // A run of unusually early first packets can exhaust the age budget
  // even while completion time stays stable. Leave 2 ms for that swing.
  reserve += clock->quality.reserve_us;
  uint64_t expires = received[clock->count/10] + M7_REPAIR_AGE_US - 2000;
  if (reserve > expires) reserve = expires;
  // Ignore small fluctuations. Never deliberately slew past tolerance.
  uint64_t delta = reserve > next ? reserve-next : next-reserve;
  uint64_t step = delta > 750 ? (delta-750)/8 : 0;
  // Build gently while the history is short. With a full window the
  // measured spread can justify using the whole tolerance in either direction.
  uint32_t limit = clock->count < REPAIR_WINDOW && reserve > next ? threshold/2 : threshold;
  if (step > limit) step = limit;
  return reserve > next ? next+step : next-step;
}

// Two originals can each be inside tolerance and still show almost twice
// that error between them. Split the difference between steady cadence and
// the real picture's position. Limit each side to a quarter millisecond.
static inline int32_t repair_original_offset_us(uint32_t gap, uint32_t slot, uint32_t tolerance) {
  uint32_t ticks = gap > slot ? gap-slot : slot-gap;
  uint32_t shift = ticks*50/9;
  if (shift > 250) shift = 250;
  // On Wayland VRR, don't feed small RTP fluctuations back into deadlines.
  // Each original may keep half the interval tolerance as residual error.
  // Round up to avoid losing another microsecond to quantization.
  if (tolerance) {
    uint32_t error = (ticks*100+8)/9;
    if (error <= tolerance/2) return 0;
    if (shift > error-tolerance/2) shift = error-tolerance/2;
  }
  return gap < slot ? -(int32_t)shift : (int32_t)shift;
}

// CPU preparation can overlap Vulkan decode but not the following draw.
// Keep the original Deck estimate when GPU timestamps are unavailable.
static inline uint64_t repair_gpu_ready(const RepairClock *clock, uint64_t now,
    uint32_t margin, int reconstruct) {
  uint32_t upload = margin > 2000 ? 1850 : 1500;
  uint64_t ready = now + (reconstruct ? margin : upload);
  uint32_t decode = clock->gpu_decode_us ? clock->gpu_decode_us : 4300;
  if (clock->async_uhd && clock->prepare_us < decode)
    ready += decode-clock->prepare_us;
  return ready;
}

// Fit one of two pictures into the available time. The intended interval
// always comes from motion, before any adjustment for delivery or upload.
static inline uint64_t repair_deadline(const RepairClock *clock, uint32_t phase,
    uint32_t nominal, uint32_t period, uint32_t motion, uint64_t previous, uint64_t now,
    uint64_t latest, uint32_t refresh, uint32_t threshold, uint32_t margin,
    int reconstruct, int starting, int32_t offset_change_us) {
  uint64_t intended = previous + period;
  uint64_t floor = repair_gpu_ready(clock, now, margin,
                                    reconstruct || (starting && clock->async_uhd && !clock->light));
  if (floor < previous+refresh) floor = previous+refresh;
  // Cold start only. If the first original is already late, leave enough
  // lead to avoid alternating between a late original and an early repair.
  // This initial miss is still charged against its full motion interval.
  if (starting && !reconstruct && floor > intended+threshold && floor < now+margin)
    floor = now+margin;
  // Original pixels still depict their real RTP phase. Bound the interval
  // against both that motion and the proposed cadence. Otherwise reserve
  // slew and the change in original offset can add up to twice tolerance.
  if (!starting || reconstruct) {
    uint32_t band = threshold - 1;
    if (floor < intended-band) floor = intended-band;
    if (latest > intended+band) latest = intended+band;
    if (latest < floor) return 0;
    if (reconstruct && (previous+motion+band < floor || previous+motion > latest+band)) return 0;
    // With an already late upload take the closest reachable time.
    if (floor < previous+motion-band)
      floor = previous+motion-band < latest ? previous+motion-band : latest;
    if (latest > previous+motion+band)
      latest = previous+motion+band > floor ? previous+motion+band : floor;
  }
  if (latest < floor) return 0;
  uint64_t target = repair_reserve(clock, phase, nominal, margin, intended, threshold);
  // Move only by the change in offset. Equal offsets cancel and a return
  // to a corrected picture removes the previous original's offset once.
  if (!starting) target = (uint64_t)((int64_t)target + offset_change_us);
  if (target < floor) target = floor;
  if (target > latest) target = latest;
  return target;
}

// Use two known pictures for an isolated late frame. Project the next
// reachable motion time, then return to the real phase over several slots.
// Never invent another present or wait for a future picture.
static inline RepairSlot repair_spike(const RepairClock *clock, const M7FrameMeta *frame,
    uint32_t gap, uint32_t nominal, uint64_t now, uint64_t previous,
    uint32_t refresh, uint32_t threshold, uint32_t margin) {
  RepairSlot none = {0};
  if (frame->lost_packets || clock->lost || clock->target != previous ||
      gap > 3600 || gap*2 > 7*nominal || gap < nominal/2) return none;
  int32_t offset = (int32_t)(clock->shown - (frame->tags[1]-gap));
  int32_t distance = (int32_t)gap - offset;
  int32_t step = (int32_t)nominal;
  if (clock->spike_remaining) step += (distance-step)/4;
  // Interpolate at least halfway. Leave at most one period to recover.
  int32_t earliest = distance - (int32_t)gap/2;
  int32_t repay = distance - (int32_t)nominal;
  if (earliest < repay) earliest = repay;
  if (step < earliest) step = earliest;
  uint64_t gpu = repair_gpu_ready(clock, now, margin, 1);
  if (gpu > previous) {
    uint64_t wait = gpu - previous;
    if (wait > 25000 + 4000) return none;
    int32_t ready = (int32_t)((wait*9+99)/100);
    // 25 ms is the largest motion interval the pacing ABI accepts.
    // Charge any remaining GPU delay against that interval.
    if (ready > 2250) ready = 2250;
    if (step < ready) step = ready;
  }
  if (step > 2250 || step <= 0 || (distance-step)*100 < (int32_t)threshold*9)
    return none;
  uint32_t period = (uint32_t)(step*100+4)/9;
  uint64_t target = previous + period;
  if (target < gpu) target = gpu;
  if (period <= refresh || target > repair_latest(clock,frame,now,period,refresh)) return none;
  RepairSlot slot = {target,period,clock->shown+(uint32_t)step,1,1};
  return slot;
}

typedef enum { REPAIR_DXGI, REPAIR_FIXED, REPAIR_ADAPTIVE } RepairMode;

// A rate change invalidates the fit, but a successful correction still
// depicts a known instant. While collecting new samples, schedule originals
// directly from that instant. No shader, new rate prediction or extra hold.
static inline RepairSlot repair_handoff(const RepairClock *clock, const M7FrameMeta *frame,
    uint64_t previous, uint64_t now, uint32_t refresh, uint32_t threshold, uint32_t margin) {
  RepairSlot none = {0};
  uint32_t ticks = frame->tags[1] - clock->shown;
  if (ticks > 2250 || frame->lost_packets || clock->lost) return none;
  uint32_t period = (ticks*100+4)/9;
  if (period <= refresh) return none;
  uint64_t latest = repair_latest(clock,frame,now,period,refresh);
  uint64_t floor = repair_gpu_ready(clock, now, margin, 0);
  if (floor > latest) return none;
  uint64_t target = previous+period;
  if (target > latest) target = latest;
  if (target < floor) target = floor;
  // If asynchronous decode alone misses the deadline, anchor the next
  // picture to that finish. Charge the late interval in full.
  if (target < previous+refresh || target+threshold <= previous+period ||
      (!clock->async_uhd && target >= previous+period+threshold)) return none;
  RepairSlot original = {target,period,frame->tags[1],0,0};
  return original;
}

// Continue the last known motion across a tight submission or a change
// of rate. Only two consecutive real pictures are usable. Intersect their
// valid shader phases with the panel, upload and single-hold constraints.
static inline RepairSlot repair_continue(const RepairClock *clock, const M7FrameMeta *frame,
    uint32_t gap, uint32_t nominal, uint64_t previous, uint64_t now,
    uint32_t refresh, uint32_t threshold, uint32_t margin) {
  RepairSlot none = {0};
  if (!nominal || !gap || gap > 2250 || frame->lost_packets || clock->lost || !clock->tail) return none;
  int32_t offset = (int32_t)(clock->shown-(frame->tags[1]-gap));
  uint64_t rx = repair_received(frame);
  uint64_t gpu = repair_gpu_ready(clock, now, margin, 1);
  uint64_t queued = frame->decode_submit_us-frame->reassembled_us;
  if (gpu > rx+M7_REPAIR_AGE_US || gpu > previous+M7_REPAIR_AGE_US ||
      previous+refresh >= rx+M7_REPAIR_AGE_US || queued >= M7_REPAIR_AGE_US) return none;
  uint64_t first = previous + (queued > refresh ? queued : refresh) + 1;
  if (gpu > first) first = gpu;
  uint64_t last = previous+M7_REPAIR_AGE_US;
  if (last > rx+M7_REPAIR_AGE_US) last = rx+M7_REPAIR_AGE_US;
  if (first > last) return none;
  int32_t low = (int32_t)(((first-previous)*9+99)/100);
  int32_t high = (int32_t)((last-previous)*9/100);
  int32_t start = (int32_t)((gap+1)/2)-offset;
  int32_t end = (int32_t)(gap*5/4)-offset;
  if (low < start) low = start;
  if (high > end) high = end;
  if (low > high) return none;
  int32_t raw = (int32_t)gap-offset;
  int32_t step = (3*(int32_t)nominal+raw)/4;
  if (step < low) step = low;
  if (step > high) step = high;
  int32_t difference = step > raw ? step-raw : raw-step;
  if (difference*100 < (int32_t)threshold*9) return none;
  uint32_t period = (uint32_t)(step*100+4)/9;
  uint64_t target = previous+period;
  if (target > repair_latest(clock,frame,now,period,refresh)) return none;
  RepairSlot correction = {target,period,clock->shown+(uint32_t)step,1,1};
  return correction;
}

static inline RepairSlot repair_slot_impl(RepairClock *clock, uint32_t epoch, uint64_t id,
    const M7FrameMeta *frame, uint64_t decoded, uint64_t now, uint64_t previous,
    uint32_t refresh, uint32_t threshold, uint32_t margin, RepairMode mode) {
  RepairSlot out = {0};
  uint32_t rtp = frame->tags[1], count = clock->count;
  uint32_t last = count ? clock->history[count-1].rtp : rtp;
  uint32_t gap = rtp - last;
  if (!refresh || !frame->tags[2] || !decoded || decoded > now ||
      !frame->reassembled_us || frame->reassembled_us > frame->decode_submit_us ||
      frame->decode_submit_us > decoded) {
    clock->count = clock->recovering = clock->tail = 0;
    clock->overlap_us = 0;
    clock->quality = (RepairQuality){0};
    return out;
  }
  if (clock->epoch != epoch || clock->refresh != refresh ||
      clock->id+1 != id || clock->sequence+1 != frame->tags[0] ||
      clock->hdr != frame->tags[3] || !previous || !gap || gap > 9000) {
    clock->recovering = count = 0;
  } else if (gap > 4500) {
    clock->recovering = clock->recovering || count >= REPAIR_WARMUP;
    count = 0;
  }
  clock->epoch = epoch;
  clock->refresh = refresh;
  clock->id = id;
  clock->sequence = frame->tags[0];
  clock->hdr = frame->tags[3];

  uint32_t prior_rate = 0;
  if (!count || mode == REPAIR_FIXED) {
    clock->tail = 0;
    clock->quality = (RepairQuality){0};
  } else {
    repair_observe(&clock->quality, clock->handoff_us ? clock->handoff_us : previous,
                   clock->shown, threshold);
  }
  if (!count || clock->target != previous) clock->overlap_us = 0;
  clock->prepare_us = now - frame->decode_submit_us;
  if (!count || !clock->async_uhd) clock->spike_remaining = 0;
  if (clock->adaptive_remaining) --clock->adaptive_remaining;
  if (count >= repair_warmup(clock)) {
    RepairFit fit = repair_predict(clock);
    // A catch-up burst may precede five good intervals. Use that clean
    // tail for a fast restart. Otherwise keep samples for normal warmup
    // so a variable game cannot get stuck waiting for five perfect gaps.
    if (count < REPAIR_WARMUP && !repair_settled(clock, count, fit.period)) {
      RepairFit tail = repair_fit(clock, REPAIR_RECOVERY);
      if (!repair_settled(clock, REPAIR_RECOVERY, tail.period)) goto remember;
      for (unsigned i=0; i<REPAIR_RECOVERY; ++i)
        clock->history[i] = clock->history[count-REPAIR_RECOVERY+i];
      clock->count = count = REPAIR_RECOVERY;
      fit = tail;
    }
    int32_t pair = repair_pair(clock, gap, threshold, &fit);
    double slope = fit.period, prediction = fit.next;
    uint32_t short_span = last - clock->history[count-6].rtp;
    // Near refresh both VRR paths yield to ordinary pacing on quiet input.
    // Even on an active correction two flips still need a full period.
    // A fixed-refresh compositor accepts a submission before the next
    // flip. Allow one-to-one content with up to 1% source clock variation.
    // Leave room to slew the submission time without claiming a VRR flip.
    uint32_t spacing = mode == REPAIR_FIXED ? refresh*9/10 : refresh;
    const double ample_spacing = refresh*1.1*9/100;
    double rate_floor = refresh*9./100;
    if (mode == REPAIR_FIXED) rate_floor = refresh*.99*9/100;
    if (rate_floor < 720) rate_floor = 720;
    // RTP resolution is one tick. At a rate boundary, periodic jitter
    // can bias each short fit in the same direction after every reset.
    if (slope < rate_floor && slope >= rate_floor-.5) fit.period = slope = rate_floor;
    if (slope > 2250 && slope <= 2250.5) fit.period = slope = 2250;
    int eligible_rate = slope >= rate_floor && slope <= 2250;
    if (eligible_rate && clock->tail && (clock->shown != last || clock->adaptive_remaining ||
        !repair_settled(clock, 6, slope) || gap >= slope*1.3))
      prior_rate = (uint32_t)(slope+.5);
    // Try one bounded correction before the normal long-gap reset. Keep
    // the pre-hitch cadence until six fresh intervals can replace it.
    if (pair) clock->spike_remaining = 0;
    if (!pair && clock->async_uhd && (clock->spike_remaining ||
        (eligible_rate && count >= REPAIR_WARMUP && slope >= ample_spacing &&
         gap > slope*1.3 && short_span >= slope*4.2 && short_span <= slope*5.8))) {
      uint32_t nominal = clock->spike_remaining ? clock->spike_period : (uint32_t)(slope+.5);
      out = repair_spike(clock, frame, gap, nominal, now, previous, refresh, threshold, margin);
      if (out.run) {
        clock->original_offset_us = clock->rounding = 0;
        clock->spike_period = nominal;
        if (!clock->spike_remaining) clock->spike_remaining = REPAIR_RECOVERY;
        else --clock->spike_remaining;
        if (!clock->spike_remaining) {
          for (unsigned i=0; i<REPAIR_RECOVERY; ++i)
            clock->history[i] = clock->history[count-REPAIR_RECOVERY+i];
          clock->count = count = REPAIR_RECOVERY;
          clock->recovering = 1;
        }
        goto remember;
      }
      clock->spike_remaining = 0;
    }
    // Drop lock promptly on sustained rate changes, gaps, desktop idle,
    // or a source close enough to refresh that waiting could block decode.
    if (!eligible_rate && count < REPAIR_WINDOW && rate_floor <= 2250 &&
        slope >= rate_floor-4 && slope <= 2254) {
      // Keep collecting originals until the full fit can settle the rate.
      clock->recovering = 0;
    } else if (!eligible_rate ||
        short_span < slope*4.2 || short_span > slope*5.8 ||
        gap < slope*.42 || gap > slope*1.75 || prediction < slope*.5 || prediction > slope*1.5) {
      clock->recovering = eligible_rate;
      count = 0;
    } else {
      int starting = !clock->target && ((clock->async_uhd && !clock->tail) ||
                                       (count == REPAIR_WARMUP && !clock->recovering));
      if (count >= REPAIR_WARMUP) clock->recovering = 0;
      const uint32_t nominal = (uint32_t)(slope*100/9 + .5);
      // An early original followed by a late one can span more than
      // tolerance even when neither warrants repair alone. Look for a
      // short/long pair exceeding 1.5 tolerances on both intervals. Only
      // interpolate the late half; don't project small early originals.
      double deviation = gap - prediction;
      uint32_t prior_gap = last - clock->history[count-2].rtp;
      double half_band = threshold*9./200;
      int swing = mode != REPAIR_DXGI && !frame->lost_packets && !clock->lost &&
          slope-prior_gap >= 3*half_band && gap-slope >= 3*half_band &&
          deviation >= half_band && deviation < 2*half_band;

      // A small change in game rate can put every picture outside the
      // fitted phase for several frames. If adjacent intervals still agree
      // with each other and the rate, don't renew the extra GPU reserve.
      const int flexible = mode == REPAIR_ADAPTIVE && slope >= ample_spacing &&
          !pair && !swing && !frame->lost_packets && !clock->lost;
      const int32_t change = (int32_t)gap - (int32_t)prior_gap;
      const int32_t tolerance = (int32_t)((threshold*9-1)/100); // strictly inside, in RTP ticks
      const int steady = flexible && gap > slope-2*half_band && gap < slope+2*half_band &&
          change >= -tolerance && change <= tolerance;
      // Near refresh let ordinary VRR own clean originals. Test the source
      // against its fitted phase, independent of the last retimed picture.
      // Stay active for one fit window after an outlier so recurring jitter
      // doesn't repeatedly switch clocks and lose the GPU reserve.
      if (mode == REPAIR_ADAPTIVE || (mode == REPAIR_DXGI && slope < ample_spacing)) {
        if (pair || swing || (!steady && !frame->lost_packets && !clock->lost &&
            (deviation < 0 ? -deviation : deviation)*100 >= threshold*9))
          clock->adaptive_remaining = REPAIR_WINDOW;
        if (slope < ample_spacing && !clock->adaptive_remaining) {
          // A quiet near-refresh source has deliberately left repair.
          // Do not treat it as a missed slot and start a recovery hold.
          clock->tail = 0;
          goto remember;
        }
      }
      const int32_t offset = clock->target == previous ? (int32_t)(clock->phase - last) : 0;
      int32_t width = pair < 0 ? -pair : pair;
      clock->light = clock->async_uhd && pair && width < 3*half_band &&
                     slope < ample_spacing && slope - width + half_band*1.8 > rate_floor;
      uint32_t slot = repair_motion_slot(clock, fit, offset, gap, spacing);
      if (pair) {
        // Split the displacement equally until the short side reaches its
        // projection limit. Take the remainder from the two known images
        // on the long side. Both sides then advance by one mean period.
        int32_t forward = width/2;
        if (forward > slope/10) forward = (int32_t)(slope/10);
        if (forward < half_band*2) forward = 0;
        int32_t desired = (int32_t)gap + forward - (pair > 0 ? width : 0);
        int32_t minimum = (int32_t)(((spacing+1)*9+99)/100);
        if (desired < offset+minimum) desired = offset+minimum;
        if (desired > offset+2250) desired = offset+2250;
        if (desired > 0) slot = (uint32_t)desired;
      }
      uint32_t error = gap > slot ? gap-slot : slot-gap;
      if (flexible && error > (uint32_t)tolerance) {
        const int32_t center = offset + (int32_t)(slope+.5);
        const int32_t delta = (int32_t)gap - center;
        const int32_t slew = (int32_t)half_band;
        int32_t adjusted = (int32_t)slot;
        if (steady) {
          // Follow the real interval and unwind the previous phase offset
          // by at most half a tolerance per frame after a discontinuity.
          adjusted = (int32_t)gap;
          if (offset < -slew) adjusted += offset+slew;
          if (offset > slew) adjusted += offset-slew;
        } else if (delta >= -tolerance-slew && delta <= tolerance+slew &&
                   change >= -6*half_band && change <= 6*half_band) {
          // For modest variation, move the nominal slot just far enough to
          // keep the original. Leave pronounced short/long swings alone.
          adjusted = center;
          if (delta < -tolerance) adjusted = (int32_t)gap+tolerance;
          if (delta > tolerance) adjusted = (int32_t)gap-tolerance;
        }
        int32_t step = adjusted-offset;
        if (adjusted > 0 && step*100 > (int32_t)spacing*9 && step <= 2250) {
          uint32_t distance = adjusted > (int32_t)gap ? adjusted-gap : gap-adjusted;
          if (distance < error) {
            slot = (uint32_t)adjusted;
            error = distance;
          }
        }
      }
      int needs_repair = error*100 >= threshold*9 ||
          (swing && gap > slot && error >= half_band);
      out.candidate = needs_repair && !frame->lost_packets && !clock->lost;
      int reconstruct = out.candidate && slot*2 >= gap && slot*4 <= gap*5;
      // A deadline can fit once even when the GPU cannot sustain the
      // source rate. Pace originals until the observed work fits again.
      if (clock->gpu_draw_us && clock->gpu_decode_us + clock->gpu_draw_us >= nominal) {
        reconstruct = 0;
        prior_rate = 0;
      }
      if (needs_repair && !reconstruct) slot = gap;
      // If a late picture cannot reach the full interpolation, take the
      // earliest phase the GPU can still finish. Going straight back to
      // the original can also make the next short gap unpresentable.
      uint64_t gpu = repair_gpu_ready(clock, now, margin, 1);
      if (reconstruct && slot < gap && gpu > previous &&
          now + m7_vrr_submission_lead_us(refresh) < previous + ((int32_t)slot-offset)*100/9 &&
          gpu-previous <= M7_REPAIR_AGE_US) {
        int32_t real = clock->target == previous ? (int32_t)(clock->shown-last) : 0;
        int32_t reachable = (real > offset ? real : offset) + (int32_t)(((gpu-previous)*9+99)/100);
        if (reachable > (int32_t)slot && (int32_t)gap-reachable >= threshold*9./100)
          slot = (uint32_t)reachable;
      }

      // The CPU releases before the display target. Share the presenter's
      // queue budget and cap the whole slot from the first packet.
      int32_t prior_offset_us = clock->target == previous ? clock->original_offset_us : 0;
      for (;;) {
        // A shader miss must not leave an unmodified picture on the
        // corrected motion clock. Try the real RTP phase once instead.
        int32_t ticks = (int32_t)slot - offset;
        if (ticks > 0 && ticks <= 2250) {
          uint32_t period = (uint32_t)(ticks*100+4)/9;
          uint32_t prior = clock->target == previous ? clock->shown : last;
          uint32_t motion = (((reconstruct ? last+slot : rtp)-prior)*100+4)/9;
          uint64_t latest = repair_latest(clock,frame,now,period,refresh);
          // Suppress small offsets on quiet input only. During repair,
          // split the error when crossing between corrected and real frames.
          int quiet = mode == REPAIR_ADAPTIVE && !clock->adaptive_remaining;
          int32_t offset_us = reconstruct || starting ? 0 :
              repair_original_offset_us(gap, slot, quiet ? threshold : 0);
          // Keep the ABI's nearest-microsecond motion interval. Carry only
          // its rounding error (ninths of a microsecond) into the deadline.
          // Otherwise even exact 60 FPS drifts by 1 ms every 50 seconds.
          int32_t remainder = (clock->target == previous ? clock->rounding : 0) +
                              ticks*100 - (int32_t)period*9;
          int32_t correction = remainder > 4 ? 1 : remainder < -4 ? -1 : 0;
          uint64_t target = period > spacing && latest ? repair_deadline(clock, last+slot,
              nominal, period, motion, previous, now, latest, spacing, threshold, margin,
              reconstruct, starting, offset_us-prior_offset_us+correction) : 0;
          if (target) {
            clock->rounding = remainder - correction*9;
            clock->original_offset_us = offset_us;
            out.target = target;
            out.phase = last+slot;
            out.period = period;
            out.run = reconstruct;
            break;
          }
        }
        if (slot == gap) break;
        slot = gap;
        reconstruct = 0;
      }
      // A missed delivery budget does not invalidate the RTP rate fit.
    }
  }
remember:
  if (clock->tail) --clock->tail;
  if (out.target && mode != REPAIR_FIXED) {
    clock->tail = REPAIR_WINDOW;
    clock->last_period = (out.period*9+50)/100;
  }
  int recovering = count < REPAIR_WARMUP || clock->recovering;
  if (!out.target && clock->tail) {
    int candidate = out.candidate;
    if (recovering) {
      out = repair_handoff(clock, frame, previous, now, refresh, threshold, margin);
      if (!prior_rate) prior_rate = clock->last_period;
    }
    if (!out.target && prior_rate)
      out = repair_continue(clock, frame, gap, prior_rate, previous, now, refresh, threshold, margin);
    if (!out.target && clock->async_uhd && !recovering)
      out = repair_handoff(clock, frame, previous, now, refresh, threshold, margin);
    out.candidate |= candidate;
    clock->original_offset_us = clock->rounding = 0;
  }
  if (!count) clock->adaptive_remaining = 0;
  clock->lost = frame->lost_packets;
  clock->target = out.target;
  clock->phase = out.phase;
  clock->shown = out.run ? out.phase : rtp;
  if (count == REPAIR_WINDOW) {
    for (unsigned i=1; i<count; ++i) clock->history[i-1] = clock->history[i];
    --count;
  }
  clock->history[count].rtp = rtp;
  clock->history[count].received = repair_received(frame);
  clock->history[count].ready = frame->reassembled_us + (now-frame->decode_submit_us);
  clock->count = count+1;
  return out;
}

static inline RepairSlot repair_slot(RepairClock *clock, uint32_t epoch, uint64_t id,
    const M7FrameMeta *frame, uint64_t decoded, uint64_t now, uint64_t previous,
    uint32_t refresh, uint32_t threshold, uint32_t margin) {
  return repair_slot_impl(clock, epoch, id, frame, decoded, now, previous,
                          refresh, threshold, margin, REPAIR_DXGI);
}
