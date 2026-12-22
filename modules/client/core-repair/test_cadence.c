#undef NDEBUG
#include <assert.h>
#include "playout.h"
#include "../presentation_timing.h"

static M7FrameMeta frame(uint32_t seq, uint32_t time) {
  M7FrameMeta f = {.tags = {seq, time, 1, 0}};
  return f;
}

// A game accelerates from 73 to 83 FPS on a 120 Hz panel while packet
// completion jitters. Include the real presenter's one-frame wait limit
// and feed each submission back into the next decode start.
static void check_acceleration(unsigned step) {
  RepairClock clock = {0};
  PresentationTiming timing = {0};
  timing.fixed.period_us = 8333;
  timing.early_flips = M7_EARLY_FLIPS;
  uint64_t previous = 0, submitted = 0;
  uint32_t ticks = 0;
  unsigned clipped = 0, misses = 0;
  for (unsigned i = 1; i <= 240; ++i) {
    unsigned change = i > 80 ? (i-80)*step : 0;
    unsigned interval = 1240 - (change < 160 ? change : 160);
    ticks += interval;
    // Cross the 90 kHz timestamp wrap during the acceleration.
    M7FrameMeta m = frame(i, UINT32_MAX - 110000 + ticks);
    m.reassembled_us = 1000000 + (uint64_t)ticks*100/9 + i*1747%3700;
    m.decode_submit_us = m.reassembled_us + 150;
    if (submitted + 900 > m.decode_submit_us) m.decode_submit_us = submitted + 900;
    uint64_t ready = m.decode_submit_us + 4000;
    RepairSlot slot = repair_slot(&clock, 1, i, &m, ready-200, ready, previous, 8333, 500, 4000);
    m7_vrr_observe_source(&timing.source, m.tags);
    if (i <= REPAIR_WARMUP) {
      previous = m.reassembled_us + 10000;
      submitted = previous - m7_vrr_submission_lead_us(8333);
      continue;
    }
    assert(slot.target >= previous + 8333 && slot.period);
    timing.last_flip = submitted + 1300;
    timing.last_submit = submitted;
    uint64_t queued = m.decode_submit_us - m.reassembled_us;
    uint64_t wait = m7_vrr_repair_wait_us(&timing, slot.target, ready, 8620, slot.period,
                                           queued, m.reassembled_us, 0);
    uint64_t next = ready + wait;
    assert(next > submitted && (!wait || wait + m7_repair_queue_charge_us(queued, slot.period) <= slot.period));
    assert(!wait || (wait <= slot.period && next <= m.reassembled_us+25000));
    clipped += slot.target >= next + m7_vrr_submission_lead_us(8333) + 500;
    int error = (int)(next - submitted) - (int)(interval*100/9);
    misses += error <= -500 || error >= 500;
    previous = slot.target;
    submitted = next;
  }
  // Temporary phase error during a ramp must not turn into a prolonged
  // series of early releases after the game settles at its new rate.
  assert(clipped <= 6);
  assert(misses <= 24);
}

// During a fast sequence a late picture would otherwise spend more than
// two refreshes on screen. Repair that outlier without moving a slower
// game's steady cadence or synthesizing more than a quarter-frame shift.
static void check_long_interval(void) {
  RepairClock clock = {.count=6};
  for (unsigned i=0; i<6; ++i) clock.history[i].rtp = 1200*i+(i==2 ? 180 : 0);
  RepairFit fit = {1200,1200};
  uint32_t slot = repair_motion_slot(&clock, fit, 0, 1650, 8333);
  assert(slot >= 3*1650/4 && slot*100/9 <= 2*8333-1600);
  slot = repair_motion_slot(&clock, fit, 0, 2060, 8333);
  assert(slot >= 3*2060/4 && slot < 2060);
  fit = (RepairFit){1500,1500};
  assert(repair_motion_slot(&clock, fit, 0, 1500, 8333) == 1500);
  fit = (RepairFit){2250,2250};
  assert(repair_motion_slot(&clock, fit, 0, 2250, 8333) == 2250);
}

static void check_playout(void) {
  RepairClock s = {0};
  uint64_t previous = 0;
  // Cover the wrapping source clock. Delivery jitter alone must never
  // synthesize a frame, even when the GPU has lots of time.
  uint32_t base = UINT32_MAX-9000;
  for (unsigned i=1; i<=90; ++i) {
    uint64_t arrival = 1000000 + (uint64_t)i*1000000/60 + (i%3==1 ? 5000 : 0);
    M7FrameMeta m = frame(i, base+i*1500);
    m.reassembled_us = m.decode_submit_us = arrival;
    RepairSlot a = repair_slot(&s, 1, i, &m, arrival+4000, arrival+4200, previous, 8333, 500, 4000);
    assert(!a.candidate && !a.run);
    if (i > REPAIR_WARMUP) {
      assert(a.period == 16667 && a.target >= arrival+7200);
      assert(a.target-previous >= 16406 && a.target-previous <= 16928);
    } else assert(!a.target);
    previous = a.target ? a.target : 1000000+(uint64_t)i*1000000/60+13000;
  }
  for (int skew=-46; skew<=46; ++skew) {
    RepairClock trial = s;
    M7FrameMeta m = frame(91, base+91*1500+skew);
    m.reassembled_us = m.decode_submit_us = previous+3000;
    RepairSlot a = repair_slot(&trial, 1, 91, &m, previous+7000, previous+7200, previous, 8333, 500, 4000);
    assert(a.target && a.phase == base+91*1500);
    assert(a.run == (skew <= -45 || skew >= 45));
    trial = s;
    a = repair_slot(&trial, 1, 91, &m, previous+14500, previous+15000, previous, 8333, 500, 4000);
    assert(!a.run && a.candidate == (skew <= -45 || skew >= 45));
    // With no shader time, the early original cannot make the upload
    // floor. A late original has enough time at its real phase.
    if (skew <= -45) assert(!a.target);
    else if (skew >= 45) assert(a.target && a.phase == m.tags[1] && a.period > 16667);
    else assert(a.target && a.period == 16667);
  }
  for (int fault=0; fault<7; ++fault) {
    RepairClock trial = s;
    M7FrameMeta m = frame(91, base+91*1500+90);
    m.reassembled_us = m.decode_submit_us = previous+3000;
    if (fault==0) m.tags[1] += 3000;
    if (fault==1) ++m.tags[0];
    if (fault==2) m.tags[2] = 0;
    if (fault==3) m.tags[3] = 1;
    RepairSlot a = repair_slot(&trial, fault==4?2:1, 91, &m, previous+7000, previous+7200,
                               fault==5?0:previous, fault==6?16667:8333, 500, 4000);
    assert(!a.target && !a.run);
  }
  // Packet assembly has already spent the whole budget. Even an apparently
  // early decode relative to the last deadline must not start a new hold.
  RepairClock delayed = s;
  M7FrameMeta stalled = frame(91, base+91*1500+90);
  stalled.reassembled_us = stalled.decode_submit_us = previous+3000;
  stalled.receive_us = stalled.reassembled_us-60000;
  RepairSlot skipped = repair_slot(&delayed, 1, 91, &stalled, previous+7000,
                                   previous+7200, previous, 8333, 500, 4000);
  assert(!skipped.target && !skipped.run);
  assert(delayed.count == REPAIR_WINDOW);
  // There is still time to decode, but the intended deadline itself
  // would put this picture beyond 25 ms from first packet.
  delayed = s;
  stalled.receive_us = previous-10000;
  skipped = repair_slot(&delayed, 1, 91, &stalled, previous+7000,
                        previous+7200, previous, 8333, 500, 4000);
  assert(!skipped.target && !skipped.run);
  // The original can fit when the shader cannot. Follow its actual
  // motion through the next picture, including a lost reference.
  for (int lost=0; lost<2; ++lost) {
    delayed = s;
    M7FrameMeta late = stalled;
    late.receive_us = late.reassembled_us;
    late.lost_packets = lost;
    uint64_t now = previous+(lost ? 7200 : 14500);
    RepairSlot original = repair_slot(&delayed, 1, 91, &late, now-200, now,
                                       previous, 8333, 500, 4000);
    assert(original.target && !original.run && original.candidate == !lost);
    assert(original.phase == late.tags[1] && original.period == 17667);
    M7FrameMeta next = frame(92, base+92*1500);
    next.reassembled_us = next.decode_submit_us = previous+22000;
    RepairSlot after = repair_slot(&delayed, 1, 92, &next, previous+26000,
                                    previous+26200, original.target, 8333, 500, 4000);
    assert(after.target && after.period == ((after.phase-original.phase)*100+4)/9);
    assert(after.run == !lost);
    if (lost) assert(after.phase == next.tags[1] && after.period == 15667);
  }
  // An upload that cannot fit even at the original phase uses ordinary
  // VRR. The real source history is still useful on the very next picture.
  delayed = s;
  stalled.receive_us = stalled.reassembled_us;
  skipped = repair_slot(&delayed, 1, 91, &stalled, previous+16800, previous+17000,
                        previous, 8333, 500, 4000);
  assert(!skipped.target && !skipped.run);
  M7FrameMeta recovered = frame(92, base+92*1500);
  recovered.reassembled_us = recovered.decode_submit_us = previous+22000;
  RepairSlot resumed = repair_slot(&delayed, 1, 92, &recovered, previous+26000,
                                   previous+26200, previous+17000, 8333, 500, 4000);
  assert(resumed.target && resumed.period);
  // Desktop at 15 FPS, 30 FPS content, and a near-ceiling 116 FPS stream.
  const unsigned rates[] = {15,30,39,110,116};
  for (unsigned n=0; n<sizeof(rates)/sizeof(rates[0]); ++n) {
    for (unsigned i=91; i<=240; ++i) {
      uint64_t arrival = 4000000 + (uint64_t)i*1000000/rates[n];
      M7FrameMeta m = frame(i,i*90000/rates[n]);
      m.reassembled_us = m.decode_submit_us = arrival;
      RepairSlot a = repair_slot(&s, 1, i, &m, arrival+4000, arrival+4200, previous, 8333, 500, 4000);
      assert(!a.target && !a.run);
      previous = arrival + 9000;
    }
  }
}

// The same picture must have the same intended motion whatever its
// delivery time. When the shader does not fit, use the original phase.
static void check_motion_clock(void) {
  RepairClock clock = {0};
  uint64_t previous = 1000000;
  uint32_t stamp = UINT32_MAX-35000;
  for (unsigned i=1; i<=150; ++i) {
    uint32_t gap = (i%4 < 2) ? 975 : 1100;
    stamp += gap;
    M7FrameMeta m = frame(i, stamp);
    m.reassembled_us = m.decode_submit_us = previous+1200;
    RepairClock trial = clock;
    RepairSlot a = repair_slot(&clock, 1, i, &m, previous+5000, previous+5200,
                               previous, 8333, 500, 4000);
    if (i > REPAIR_WARMUP+1) {
      assert(a.target && a.period > 8333);
      uint32_t prior_phase = trial.phase;
      assert(a.period == ((a.phase-prior_phase)*100+4)/9);
      assert(a.target+500 >= previous+a.period && a.target <= previous+a.period+500);
      RepairSlot b = repair_slot(&trial, 1, i, &m, previous+9100, previous+9300,
                                 previous, 8333, 500, 4000);
      if (b.target && a.run == b.run) {
        assert(a.phase == b.phase && a.period == b.period);
      } else if (b.target) {
        assert(a.run && !b.run && b.candidate && b.phase == m.tags[1]);
        assert(b.period == ((b.phase-prior_phase)*100+4)/9);
      }
    }
    previous = a.target ? a.target : previous+11528;
  }
}

// Alternating +/-0.4 ms pictures each pass the 0.5 ms test. Their visible
// motion can still alternate by 0.8 ms even with a perfect handoff score.
// Also exercise the boundary where some pictures use the shader.
static void check_original_motion(unsigned nominal, unsigned skew) {
  RepairClock clock = {0};
  uint32_t last = UINT32_MAX-180000;
  const uint32_t base = last;
  uint64_t previous = 2000000;
  unsigned passes = 0;
  for (unsigned i=1; i<=400; ++i) {
    const uint32_t stamp = base + i*nominal + (i%2 ? skew : 0u-skew);
    M7FrameMeta m = frame(i, stamp);
    m.receive_us = 2000000 + (i*nominal*100+4)/9;
    m.reassembled_us = m.decode_submit_us = m.receive_us+1800;
    const uint64_t now = m.decode_submit_us+4000;
    RepairSlot a = repair_slot(&clock, 1, i, &m, now-200, now, previous, 8333, 500, 4000);
    const uint32_t shown = a.run ? a.phase : stamp;
    if (i >= 100) {
      assert(a.target > previous && a.target <= m.receive_us+25000);
      const uint64_t delta = a.target-previous;
      const uint32_t motion = ((shown-last)*100+4)/9;
      const uint32_t steady = (nominal*100+4)/9;
      assert(delta+500 >= motion && delta <= motion+500);
      assert(delta+500 >= steady && delta <= steady+500);
      assert(delta+500 >= a.period && delta <= a.period+500);
      passes += a.run;
    }
    previous = a.target ? a.target : m.receive_us+11800;
    last = shown;
  }
  if (skew == 36) assert(!passes);
  else assert(passes > 0 && passes < 301);
}

// At 60 FPS, hitches recur before a full cold warmup can finish.
// A short catch-up burst must not contaminate the recovered slope.
static void check_recovery(void) {
  RepairClock clock = {0};
  uint32_t stamp = UINT32_MAX-70000;
  uint64_t arrival = 1000000, previous = 0;
  for (unsigned i=1; i<=95; ++i) {
    unsigned index = i < 36 ? 11 : (i-36)%12;
    unsigned gap = index == 0 ? 5400 : index == 1 ? 750 : 1500;
    stamp += gap;
    arrival += gap*100/9;
    M7FrameMeta m = frame(i, stamp);
    m.reassembled_us = m.decode_submit_us = arrival;
    RepairSlot a = repair_slot(&clock, 1, i, &m, arrival+4000, arrival+4200,
                               previous, 8333, 500, 4000);
    if (i >= 36) {
      if (index < 7) assert(!a.target && !a.run);
      else {
        assert(a.period == 16667 && !a.candidate);
        assert(a.target >= previous+16167 && a.target <= previous+17167);
      }
    }
    previous = a.target ? a.target : arrival+11000;
  }
  // Hold source phase constant while varying pre-decode queue age.
  for (unsigned queue=0; queue<=60000; queue+=500) {
    RepairClock trial = clock;
    M7FrameMeta m = frame(96, stamp+1590);
    m.reassembled_us = arrival+16667;
    m.decode_submit_us = m.reassembled_us+queue;
    uint64_t now = m.decode_submit_us+4200;
    RepairSlot a = repair_slot(&trial, 1, 96, &m, now-200, now, previous, 8333, 500, 4000);
    if (!queue) assert(a.run);
    if (queue >= 15000) assert(!a.target && !a.run);
    if (a.target) {
      assert(a.target >= now+1850 && a.target <= m.reassembled_us+25000);
      assert(!a.run || a.target >= now+4000);
      uint64_t lead = m7_vrr_submission_lead_us(8333);
      assert(queue < a.period && queue+a.target-now-lead <= a.period);
    }
  }
}

// The fast path cannot qualify these alternating 13.3/20 ms gaps. A
// normal fit must still recover after a hitch, across the RTP wrap.
static void check_uneven_recovery(void) {
  RepairClock clock = {0};
  uint32_t stamp = UINT32_MAX-63000;
  uint64_t arrival = 1000000, previous = 0;
  unsigned corrected = 0;
  for (unsigned i=1; i<=180; ++i) {
    unsigned gap = i < 36 ? 1500 : i == 36 ? 5400 : i%2 ? 1200 : 1800;
    stamp += gap;
    arrival += (gap*100+4)/9;
    M7FrameMeta m = frame(i, stamp);
    m.receive_us = arrival;
    m.reassembled_us = m.decode_submit_us = arrival+i*997%2100;
    uint64_t now = m.decode_submit_us+4200;
    RepairSlot a = repair_slot(&clock, 1, i, &m, now-200, now, previous, 8333, 500, 4000);
    if (i >= 36 && i < 36+REPAIR_WARMUP) assert(!a.target && !a.run);
    if (i >= 36+REPAIR_WARMUP) {
      assert(a.target && a.target <= arrival+25000 && a.target >= now+1850);
      assert(a.target+500 >= previous+a.period && a.target <= previous+a.period+500);
      if (i > 80) {
        assert(a.target-previous >= 15600 && a.target-previous <= 17700);
        corrected += a.run;
      }
    }
    previous = a.target ? a.target : arrival+13000;
  }
  assert(corrected >= 95);
}

// 60 FPS on 120 Hz. A slow change of rate puts the fitted phase outside
// tolerance even though every source interval remains smooth. Compare
// deadlines against the original motion across RTP wrap. Separately
// inject real steps and require correction followed by prompt recovery.
static void check_linux_drift(unsigned drift) {
  RepairClock clock = {0};
  clock.async_uhd = clock.elastic = 1;
  uint64_t previous = 0;
  uint32_t prior = 0;
  unsigned passes = 0;
  for (unsigned i=1; i<=1320; ++i) {
    unsigned pos = i%80;
    unsigned skew = drift ? drift*(pos < 40 ? 40-pos : pos-40) : 120*(i/60%2);
    uint32_t elapsed = i*1500+skew;
    uint32_t stamp = UINT32_MAX-900000+elapsed;
    M7FrameMeta m = frame(i,stamp);
    m.receive_us = 1000000+(uint64_t)elapsed*100/9;
    m.reassembled_us = m.receive_us+3000;
    m.decode_submit_us = m.reassembled_us+100;
    clock.gpu_decode_us = 2000;
    uint64_t now = m.decode_submit_us+320;
    RepairSlot a = repair_slot_impl(&clock,1,i,&m,now-10,now,previous,8333,500,5500,REPAIR_ADAPTIVE);
    uint32_t shown = a.run ? a.phase : stamp;
    if (i>120) {
      assert(a.target >= previous+8333 && a.target <= m.receive_us+25000);
      uint64_t interval = a.target-previous;
      uint32_t motion = ((shown-prior)*100+4)/9;
      assert(interval+500 > motion && interval < motion+500);
      if (drift) {
        assert(!a.candidate && !a.run && !clock.adaptive_remaining);
        assert(a.target < m.receive_us+16000);
      } else {
        if (!(i%60)) assert(a.run);
        if (i%60 >= 8) assert(!a.run);
      }
      passes += a.run;
    }
    previous = a.target ? a.target : m.receive_us+13000;
    prior = shown;
  }
  if (!drift) assert(passes && passes <= 120);
}

// Deck fixed panels and an external 120 Hz VRR display. Alternate
// +/-400 us around the source clock and queue behind the last submit.
static void check_linux_swing(unsigned fps, unsigned hz, RepairMode mode) {
  RepairClock clock = {0};
  clock.async_uhd = clock.elastic = mode == REPAIR_ADAPTIVE;
  uint64_t previous = 0;
  uint32_t last = 0;
  const uint32_t refresh = (1000000+hz/2)/hz, steady = (1000000+fps/2)/fps;
  for (unsigned i=1; i<=360; ++i) {
    uint32_t elapsed = i*90000/fps + (i%2 ? 36 : -36);
    uint32_t stamp = UINT32_MAX-250000 + elapsed;
    uint64_t arrival = 1000000 + (uint64_t)elapsed*100/9;
    M7FrameMeta m = frame(i, stamp);
    m.receive_us = arrival-2000;
    m.reassembled_us = arrival;
    m.decode_submit_us = arrival+100;
    if (previous > m.decode_submit_us+1500) m.decode_submit_us = previous-1500;
    uint64_t now = m.decode_submit_us+400;
    RepairSlot slot = repair_slot_impl(&clock, 1, i, &m, now-100, now, previous,
                                       refresh, 500, 4000, mode);
    uint32_t shown = slot.run ? slot.phase : stamp;
    if (i>120) {
      assert(slot.target > previous && slot.target <= m.receive_us+25000);
      assert(slot.run == (i%2));
      if (slot.run) assert((int32_t)(stamp-shown) > 0);
      uint32_t motion = ((shown-last)*100+4)/9;
      uint64_t delta = slot.target-previous;
      if (mode == REPAIR_ADAPTIVE) assert(delta >= refresh);
      assert(motion+500 >= steady && motion <= steady+500);
      assert(delta+250 >= steady && delta <= steady+250);
      assert(delta+250 >= motion && delta <= motion+250);
    }
    previous = slot.target ? slot.target : arrival+6500;
    last = shown;
  }
}

// Alternating one millisecond early/late pictures, including a wrap.
// Check phase and elapsed wall time independently. Rounding every 90 kHz
// period separately loses several milliseconds over this run.
static void check_pair_precision(uint32_t ticks) {
  RepairClock clock = {0};
  uint64_t previous = 0, anchor = 0;
  for (unsigned i=1; i<=12000; ++i) {
    uint32_t phase = UINT32_MAX-2000000+i*ticks;
    int skew = i%2 ? 90 : -90;
    M7FrameMeta m = frame(i, phase+skew);
    m.receive_us = 2000000 + (uint64_t)(i*ticks+skew)*100/9;
    m.reassembled_us = m.decode_submit_us = m.receive_us+1800;
    uint64_t now = m.decode_submit_us+4000;
    RepairSlot a = repair_slot(&clock,1,i,&m,now-200,now,previous,8333,500,4000);
    if (i==200) anchor = a.target;
    if (i>200) {
      assert(a.run && a.phase == phase && a.period == (ticks*100+4)/9);
      assert(a.target >= now+4000 && a.target <= m.receive_us+25000);
      int64_t error = (int64_t)(a.target-anchor)*9 - (int64_t)(i-200)*ticks*100;
      assert(error >= -9 && error <= 9);
    }
    previous = a.target ? a.target : m.receive_us+12000;
  }
  // A different gap cannot inherit the repeating pair's phase.
  RepairFit fit = repair_predict(&clock);
  assert(!repair_pair(&clock,ticks,500,&fit));
}

static void check_quality(void) {
  RepairQuality quality = {0};
  uint32_t stamp = UINT32_MAX-150000;
  uint64_t handoff = 1000000;
  repair_observe(&quality,handoff,stamp,500);
  // Count actual handoffs across wrap. +/-499 us is inside the band,
  // +/-500 us is a miss. Early-only misses cannot buy more queue time.
  static const struct { int late, early; unsigned reserve; } windows[] = {
    {0,2,0}, {1,0,0}, {1,1,500}, {1,0,500}, {2,0,1000},
    {2,0,1000}, {0,0,500}, {0,0,0}
  };
  assert(M7_REPAIR_GOAL_BP == 9950);
  for (unsigned w=0; w<sizeof(windows)/sizeof(*windows); ++w) {
    for (int i=0; i<200; ++i) {
      int delta = i<windows[w].late ? 500 : i>=200-windows[w].early ? -500 : i%2 ? 499 : -499;
      unsigned before = quality.reserve_us;
      stamp += 900;
      handoff += 10000+delta;
      repair_observe(&quality,handoff,stamp,500);
      assert(quality.reserve_us == (i==199 ? windows[w].reserve : before));
    }
    assert(!quality.intervals && !quality.missed);
  }
  quality.reserve_us = 1000;
  repair_observe(&quality,handoff,stamp+900,500);
  assert(!quality.intervals && !quality.reserve_us);
}

static void check_partial_repair(void) {
  RepairClock clock = {0};
  uint64_t previous = 0;
  for (unsigned i=1; i<=60; ++i) {
    M7FrameMeta m = frame(i, UINT32_MAX-91000 + i*1500);
    m.receive_us = 2000000 + i*1000000/60;
    m.reassembled_us = m.decode_submit_us = m.receive_us+2500;
    RepairSlot a = repair_slot(&clock,1,i,&m,m.receive_us+6300,m.receive_us+6500,
                               previous,8333,500,4000);
    previous = a.target ? a.target : m.receive_us+12500;
  }
  assert(clock.tail && clock.target == previous);
  // 16.667 ms cannot fit, but 17.4 ms is attainable between the two
  // originals. Taking the 19 ms picture would rush its successor.
  M7FrameMeta m = frame(61, clock.shown+1710);
  m.receive_us = previous+7000;
  m.reassembled_us = m.decode_submit_us = previous+9400;
  RepairClock trial = clock;
  RepairSlot a = repair_slot(&trial,1,61,&m,previous+13200,previous+13400,previous,8333,500,4000);
  assert(a.run && a.phase-clock.shown == 1566 && a.period == 17400);
  assert(a.target >= previous+17400 && a.target <= previous+17899);
  // When relearning a game rate, a pair may have less room left than
  // the normal period. Check the exact point at the packet-age boundary.
  m.tags[1] = clock.shown+1500;
  m.receive_us = previous-10000;
  m.reassembled_us = m.decode_submit_us = previous+1000;
  a = repair_continue(&clock,&m,1500,1500,previous,previous+5000,8333,500,4000);
  assert(a.run && a.target == m.receive_us+25000 && a.phase-clock.shown == 1350);
  m.lost_packets = 1;
  assert(!repair_continue(&clock,&m,1500,1500,previous,previous+5000,8333,500,4000).run);
  m.lost_packets = 0;
  m.receive_us = previous+1000;
  m.tags[1] = clock.shown+900;
  trial = clock;
  a = repair_slot(&trial,1,61,&m,previous+4800,previous+5000,previous,8333,500,4000);
  assert(a.target && a.period == 10000 && !a.run && a.phase == m.tags[1]);
  // No correction or carried queue credit survives a mode change,
  // failed commit or incomplete timing sample.
  for (int fault=0; fault<4; ++fault) {
    trial = clock;
    trial.overlap_us = 8000;
    a = repair_slot(&trial,1,61,&m,fault==0 ? 0 : previous+4800,previous+5000,
                    fault==1 ? 0 : previous+(fault==3),fault==2 ? 8400 : 8333,500,4000);
    assert(!trial.overlap_us);
    if (fault==3) assert(a.target);
    else assert(!a.target && !a.run && !trial.tail);
  }
}

int main(void) {
  check_quality();
  check_pair_precision(1000);
  check_pair_precision(1500);
  check_partial_repair();
  check_linux_drift(6);
  check_linux_drift(18);
  check_linux_drift(0);
  check_linux_swing(60, 60, REPAIR_FIXED);
  check_linux_swing(90, 90, REPAIR_FIXED);
  check_linux_swing(72, 120, REPAIR_ADAPTIVE);
  check_linux_swing(116, 120, REPAIR_ADAPTIVE);
  check_motion_clock();
  check_original_motion(1500, 36);
  check_original_motion(900, 36);
  check_original_motion(1500, 44);
  check_recovery();
  check_uneven_recovery();
  check_long_interval();
  check_playout();
  check_acceleration(4);
  check_acceleration(8);
  check_acceleration(12);
  Cadence s = {0};
  uint32_t t = 0;
  for (uint32_t i = 0; i < 1000; ++i) {
    M7FrameMeta f = frame(i, i*900);
    f.reassembled_us = i*10000 + (i % 2)*4500;
    assert(!repair_candidate(&s, 1, i+1, &f, 500, &t));
  }
  Cadence clean = s;
  for (int offset = -900; offset < 900; ++offset) {
    s = clean;
    M7FrameMeta b = frame(1000, 900000+offset);
    int wanted = offset >= 180 && offset <= 450;
    assert(repair_candidate(&s, 1, 1001, &b, 2000, &t) == wanted);
    if (wanted) assert(t == 900000);
  }
  for (int fault = 0; fault < 11; ++fault) {
    s = clean;
    M7FrameMeta b = frame(1000, 900225);
    if (fault == 0) b.tags[2] = 0;
    if (fault == 1) s.count = 4;
    if (fault == 2) ++b.tags[0];
    if (fault == 3) ++b.tags[3];
    if (fault == 4) b.lost_packets = 1;
    if (fault == 5) s.gaps[(s.cursor+6)%7] = 675; // recovery after an early frame
    if (fault == 6) s.gaps[(s.cursor+6)%7] = 850; // residual error below threshold
    if (fault == 7) s.cooldown = 1;
    if (fault == 10) b.tags[1] = s.last.tags[1];
    assert(!repair_candidate(&s, fault == 8 ? 2 : 1, fault == 9 ? 1002 : 1001, &b, 2000, &t));
  }
  s = clean;
  assert(repair_has_time(10000, 16000, 900, 4000));
  assert(!repair_has_time(10000, 16001, 900, 4000));
  assert(!repair_has_time(0, 500, 900, 4000));
  assert(!repair_has_time(10000, 22000, 900, 2000));
  assert(!repair_has_time(80000, 22000, 900, 2000));
  s.last = frame(UINT32_MAX, UINT32_MAX-449);
  M7FrameMeta b = frame(0, 675), c = frame(1, 1800);
  assert(repair_candidate(&s, 1, 1001, &b, 2000, &t) && t == 450);
  assert(!repair_candidate(&s, 1, 1002, &c, 2000, &t));
}
