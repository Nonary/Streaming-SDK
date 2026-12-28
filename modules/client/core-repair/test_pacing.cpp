// Production timing DLL, simulated 60 FPS delivery and 120 Hz scheduled VRR.
// No GPU or OS display samples. Reproduce the lost submission lead when a
// separate release timer holds each frame for 16.67 + 4 ms.
#undef NDEBUG
#include "../repair_planning.h"
#include "playout.h"
#include <algorithm>
#include <cassert>
#include <cmath>
#include <cstdio>
#include <cstdlib>
#include <vector>
#include <SDL3/SDL_loadso.h>

enum class Mode { Ordinary, Repair, Held };
struct Stats {
  unsigned corrections = 0, lead = 0;
  uint64_t error = 0, latency = 0;
};

static Stats replay(const M7PacingV1 *api, Mode mode, unsigned skew) {
  const int32_t settings[] = {1, 1000, 9950, 120, 500, 1};
  Policy *p = api->open(116, 120, 1, 1, 1, 0, settings);
  assert(p);
  Stats stats;
  Cadence cadence{};
  uint64_t previous = 0, displayed = 0;
  for (unsigned id = 1; id <= 2400; ++id) {
    uint32_t stamp = 1500*id + (id%24 == 12 ? skew : 0);
    uint64_t arrived = 2000000 + uint64_t(stamp)*100/9 + (id%19 == 0 ? 1400 : 0);
    uint64_t decoded = arrived + 4800;
    M7FrameMeta source = {{id, stamp, 1, 1}, arrived-750, arrived, arrived+180};
    uint64_t now = decoded + (mode == Mode::Held ? 20667 : 0);
    uint64_t ready = now + (mode == Mode::Held ? 1700 : 900);
    uint32_t phase = 0, last = cadence.last.tags[1];
    bool corrected = false;
    if (mode == Mode::Repair) {
      bool candidate = repair_candidate(&cadence, 1, id, &source, 500, &phase);
      if (!previous) cadence.count = cadence.cursor = 0;
      if (candidate && repair_has_time(previous, ready, phase-last, 4000)) {
        assert(skew && id%24 == 12 && phase == 1500*id);
        corrected = true;
        ++stats.corrections;
      }
    }
    int latch;
    M7RepairScheduleV1 schedule{};
    uint64_t target = m7_plan_repair(api, p, &source, decoded, now, &latch, corrected, phase, 8333, &schedule);
    previous = corrected ? 0 : target;
    api->prepared(p, now, ready);
    uint64_t enqueue = std::max(ready, target > 1600 ? target-1600 : 0);
    stats.lead += enqueue > ready;
    api->commit(p, id, enqueue, 1, 0, target);
    uint64_t flip = std::max(enqueue+500, target);
    if (displayed) stats.error += std::abs(int64_t(flip)-int64_t(displayed)-16667);
    stats.latency += flip-decoded;
    displayed = flip;
    api->displayed(p, id, flip, flip+50);
  }
  api->close(p);
  return stats;
}

// One reconstructed picture at RTP wrap. The neighboring original gaps
// are 14 and 10 ms. At 12/12 ms both repairs help, at 14/10 both hurt.
static void check_repaint_score(const M7PacingV1 *api) {
  assert(m7_pacing_has_repaint_stats(api));
  auto old = *api;
  old.size = offsetof(M7PacingV1, repaint_stats);
  assert(m7_pacing_compatible(&old) && !m7_pacing_has_repaint_stats(&old));
  const int32_t settings[] = {1, 1000, 9950, 10, 500, 1};
  for (int late : {0, 2000, -1}) {
    Policy *p = api->open(116, 120, 1, 1, 1, 0, settings);
    assert(p);
    M7RepaintStats repaint{};
    unsigned eligible=0;
    for (unsigned id=1; id<=1000; ++id) {
      const bool run = id == 100;
      const uint32_t phase = (id-100)*1080;
      const uint64_t arrival = 2000000+id*12000, target = arrival+10000;
      M7FrameMeta frame = {{id,phase+(run ? 180u : 0u),1,1},arrival-500,arrival,arrival+100};
      M7RepairScheduleV1 slot{arrival+3000,8333,12000,target};
      int latch;
      assert(m7_plan_repair(api,p,&frame,arrival+3000,arrival+3100,&latch,run,phase,8333,&slot)==target);
      api->prepared(p,arrival+3100,arrival+3400);
      api->commit(p,id,run && late>0 ? target+late : target-1600,!run || late>=0,0,target);
      eligible += api->intended_interval(p)!=0;
      if (id != 110) continue;
      M7PolicyStats stats{};
      api->snapshot(p,target+3000,&stats,nullptr,0);
      api->repaint_stats(p,&repaint);
      assert(repaint.submitted == (late<0 ? 109 : 110) && repaint.reconstructed == (late>=0));
      assert(repaint.score_valid == 1 && stats.evaluated_us);
      assert(eligible > 100);
      // A late handoff stretches one interval and compresses the next.
      const unsigned failed = late>0 ? 2 : 0;
      const unsigned comparisons = eligible;
      M7PacingScore jitter{};
      assert(m7_pacing_score(api,p,target+3000,&jitter));
      assert(jitter.eligible == comparisons && jitter.failed == failed);
      const int saved = late<0 ? 0 : late ? -2 : 2;
      assert(repaint.gain_ppm == std::llround(1e6*saved/eligible));
      assert(stats.quality_ppm == std::llround(1e6*(1.-failed*0.125/comparisons)));
    }
    api->repaint_stats(p,&repaint);
    assert(repaint.score_valid && !repaint.gain_ppm && !repaint.reconstructed);
    assert(repaint.submitted > 820 && repaint.submitted < 835);
    api->reset(p);
    api->repaint_stats(p,&repaint);
    assert(!repaint.score_valid && !repaint.submitted);
    api->close(p);
  }
}

// Independently check each flip against the step captured at commit.
static void check_display(const std::vector<uint64_t>& flips, const std::vector<uint64_t>& steps,
                          unsigned tolerance, const M7PacingScore& score, const M7PolicyStats& stats,
                          uint64_t since=0) {
  unsigned n=0, misses=0;
  double lost=0., duration=0.;
  for (size_t i=1;i<flips.size();++i) {
    if (!steps[i] || flips[i]<=since) continue;
    ++n;
    const double gap = flips[i]-flips[i-1];
    const double error = std::abs(gap-steps[i]);
    misses += error > tolerance;
    duration += gap;
    lost += gap * std::clamp((error-tolerance)/steps[i],0.,1.);
  }
  assert(n && score.eligible==n && score.failed==misses);
  assert(stats.quality_ppm==std::llround(1e6*(1.-lost/duration)));
}

// Independent raw variation guard, even when motion changed deliberately.
static uint64_t display_score(const std::vector<uint64_t>& flips, unsigned tolerance,
                              uint64_t since = 0) {
  unsigned eligible = 0, passed = 0;
  for (size_t i=2; i<flips.size(); ++i) {
    if (flips[i] <= since) continue;
    const auto gap = int64_t(flips[i]-flips[i-1]);
    const auto prior = int64_t(flips[i-1]-flips[i-2]);
    ++eligible;
    passed += std::abs(gap-prior) <= tolerance;
  }
  assert(eligible);
  return std::llround(1e6*passed/eligible);
}

// Repeated early/late source pictures and alternating packet delays.
// A scheduled repair should smooth deadlines independently of how often
// the GPU is allowed to replace pixels. Preserve every real decode timestamp.
enum class Pixels { Off, Intermittent, All };
static M7PolicyStats gameplay(const M7PacingV1 *api, int tolerance, Pixels pixels = Pixels::All,
                              bool stalls = false, std::vector<uint64_t> *timeline = nullptr) {
  const int32_t settings[] = {1, 500, 9950, 60, tolerance, 1};
  Policy *p = api->open(116, 120, 1, 1, 1, 0, settings);
  assert(p);
  RepairClock clock{};
  uint64_t previous = 0, enqueue = 0, display = 0, lastGap = 0;
  unsigned early = 0, late = 0, within = 0;
  std::vector<uint64_t> flips, steps;
  for (unsigned id = 1; id <= 1800; ++id) {
    const int skew = id%2 ? 90 : -90;
    const uint32_t stamp = id*1500 + skew;
    uint64_t arrival = 2000000 + uint64_t(stamp)*100/9 + (id%2 ? 5500 : 0);
    uint64_t start = std::max(arrival+100, enqueue+150);
    uint64_t decoded = start+4000, ready = decoded+250;
    M7FrameMeta frame = {{id, stamp, 1, 1}, arrival-500, arrival, start};
    auto slot = repair_slot(&clock, 1, id, &frame, decoded, ready, previous, 8333, settings[4], 4000);
    // Alternate pairs so the GPU budget skips both early and late pictures.
    const bool corrected = slot.run && (pixels == Pixels::All || (pixels == Pixels::Intermittent && id%4 < 2));
    if (corrected) {
      if (slot.phase > stamp) ++early;
      else ++late;
    }
    int latch;
    M7RepairScheduleV1 schedule{decoded, 8333, slot.period, slot.target};
    uint64_t target = m7_plan_repair(api, p, &frame, decoded, decoded+10, &latch,
                                     corrected, slot.phase, 8333, &schedule);
    assert(frame.tags[1] == stamp && (!slot.target || target == slot.target));
    api->prepared(p, decoded+10, ready);
    enqueue = std::max(ready, target-1600)+150;
    if (stalls && id%20 == 0) enqueue = target+3000;
    api->commit(p, id, enqueue, 1, 0, target);
    display = std::max({target, display+8333, enqueue+500, ready+(corrected?3600:1800)});
    api->displayed(p, id, display, display+100);
    steps.push_back(api->intended_interval(p));
    flips.push_back(display);
    if (id>120) {
      assert(slot.target && target > previous && target-ready <= 25000);
      lastGap = target-previous;
      within += std::abs((int64_t)lastGap-16667) <= 500;
    }
    previous = target;
  }
  if (timeline) *timeline = flips;
  assert(within > 1650);
  if (pixels == Pixels::All && tolerance <= 500) assert(early > 700 && late > 700);
  else if (pixels == Pixels::Intermittent) assert(early > 350 && late > 350 && early+late <= 900);
  else assert(!early && !late);
  M7GraphFrame point{};
  assert(api->points(p,display+200,&point,1)==1 && point.frame==1800);
  assert(point.target_interval_us == lastGap);
  M7PolicyStats stats{};
  api->snapshot(p,display+200,&stats,nullptr,0);
  assert(stats.evaluated_us > 29000000 && stats.goal_ppm == 995000);
  if (m7_pacing_has_proposal(api)) {
    M7PacingScore jitter{};
    assert(m7_pacing_score(api,p,display+200,&jitter) && jitter.display && !jitter.unavoidable);
    check_display(flips,steps,tolerance,jitter,stats);
  }
  // Count startup misses in the HUD, but judge sustained performance after
  // the same warmup as the steady-target check above.
  assert((display_score(flips,tolerance,flips[119]) >= stats.goal_ppm) == !stalls);
  if (m7_pacing_has_repaint_stats(api)) {
    M7RepaintStats repaint{};
    api->repaint_stats(p,&repaint);
    assert(repaint.score_valid == 1 && repaint.submitted == 1800 && repaint.reconstructed == early+late);
    assert(early+late ? repaint.gain_ppm > 0 : repaint.gain_ppm == 0);
    std::printf("Repainted %.2f%%, estimated %+.4f pp\n",
                100.*repaint.reconstructed/repaint.submitted,repaint.gain_ppm/10000.);
  }
  std::printf("60 FPS %s%s, %d us tolerance, %u/1680 steady targets, %u forward, %u late, %.4f%% over %llu us\n",
              m7_pacing_has_proposal(api) ? "proposal" : "legacy", stalls ? " + stalls" : "",
              tolerance, within, early, late, stats.quality_ppm / 10000., (unsigned long long)stats.evaluated_us);
  api->close(p);
  return stats;
}

// Keep the production score window full after startup. The same known
// motion oscillates around a steady cadence at several real game rates.
// Check both the independently known interval and the provider's own score.
static void steady_game(const M7PacingV1 *api, unsigned fps, bool smooth) {
  const int32_t settings[] = {1, smooth ? 4000 : 1000, smooth ? 9995 : 9950, smooth ? 300 : 120, 500, 1};
  const unsigned seconds = settings[3];
  Policy *p = api->open(116, 120, 1, 1, 1, 0, settings);
  assert(p);
  RepairClock clock{};
  uint64_t previous = 0, submitted = 0, shown = 0;
  unsigned corrected = 0, intervals = 0;
  const unsigned period = (1000000 + fps/2)/fps;
  for (unsigned id=1; id<=(seconds+10)*fps; ++id) {
    const int skew[] = {0, 65, 0, -65};
    const uint32_t stamp = id*90000/fps + skew[id%4];
    const uint64_t arrival = 2000000 + uint64_t(stamp)*100/9 + id*1747%2700;
    const uint64_t start = std::max(arrival+100, submitted+900);
    const uint64_t decoded = start+3800+id*137%400, now = decoded+100;
    M7FrameMeta frame = {{id, stamp, 1, 1}, arrival-2500, arrival, start};
    auto slot = repair_slot(&clock, 1, id, &frame, decoded, now, previous, 8333, settings[4], 4000);
    M7RepairScheduleV1 schedule{decoded, 8333, slot.period, slot.target};
    int latch;
    uint64_t target = m7_plan_repair(api, p, &frame, decoded, decoded+10, &latch,
                                     slot.run, slot.phase, 8333, &schedule);
    if (id > 10*fps) {
      assert(slot.target && target == slot.target && target > previous);
      assert(std::abs(int(target-previous)-int(period)) <= settings[4]);
      assert(target-frame.receive_us <= 25000);
      corrected += slot.run;
      ++intervals;
    }
    api->prepared(p, decoded+10, now+200);
    submitted = std::max(now+210, target-m7_vrr_submission_lead_us(8333));
    if (id > 10*fps) assert(start-arrival+submitted-(now+210) <= slot.period);
    api->commit(p, id, submitted, 1, 0, target);
    shown = std::max({shown+8333, target, submitted+1300, now+(slot.run?3800:1600)});
    api->displayed(p, id, shown, shown+100);
    previous = target;
  }
  M7PolicyStats stats{};
  api->snapshot(p, shown+200, &stats, nullptr, 0);
  std::printf("%u FPS steady, %u/%u corrected, %.4f%% over %llu us\n", fps, corrected,
              intervals, stats.quality_ppm/10000., (unsigned long long)stats.evaluated_us);
  assert(corrected > intervals/4 && stats.evaluated_us > (seconds-1)*1000000);
  assert(stats.goal_ppm == uint64_t(settings[2])*100);
  assert(stats.quality_ppm == 1000000);
  api->close(p);
}

// 4K Wayland VRR. A 60-80 FPS game running on a 116 FPS stream with a
// repeating pair, delivery jitter, isolated 25 ms gaps and a shared GPU.
// Count every interval including warmup, and compare pixels' requested
// motion with the simulated scanout separately from the rolling VRR HUD.
static void variable_game(const M7PacingV1 *api) {
  const int32_t settings[] = {1, 1000, 9950, 120, 500, 1};
  Policy *p = api->open(116, 120, 1, 1, 1, M7_FIXED_ONE_PENDING, settings);
  assert(p);
  RepairClock clock{};
  clock.async_uhd = clock.elastic = 1;
  constexpr unsigned frames = 14401;
  uint32_t seed = 317, ticks = 0, lastMotion = 0;
  uint64_t previous = 0, submit = 0, gpu = 0, flip = 0, age = 0, hold = 0;
  unsigned missed = 0, passes = 0;
  std::vector<uint64_t> flips, steps;
  for (unsigned id=1; id<=frames; ++id) {
    seed = 1664525*seed+1013904223;
    const unsigned rate = 1125 + std::abs(int(id%750)-375);
    const int swing = id%2 ? 110 : -110;
    ticks += id%151 == 0 ? 2250 : rate+swing+int((seed>>16)%301)-150;
    const uint32_t stamp = UINT32_MAX-900000 + ticks;
    const uint64_t rx = 1000000 + uint64_t(ticks)*100/9 + (seed>>8)%950;
    const uint64_t arrived = rx+2000+seed%1900;
    const uint64_t start = std::max(arrived+100, submit+180);
    const uint64_t decoded = start+310, now = decoded+10, ready = now+340;
    M7FrameMeta frame = {{id, stamp, 1, 1}, rx, arrived, start};
    clock.gpu_decode_us = 4650;
    clock.overlap_us = m7_repair_overlap_us({hold,submit},arrived,start);
    auto slot = repair_slot_impl(&clock,1,id,&frame,decoded,now,previous,8333,500,4000,REPAIR_ADAPTIVE);
    if (slot.run) ++passes;
    M7RepairScheduleV1 schedule{decoded,8333,slot.period,slot.target};
    int latch;
    uint64_t target = m7_plan_repair(api,p,&frame,decoded,ready,&latch,
                                     slot.run,slot.phase,8333,&schedule);
    if (slot.target) assert(slot.target <= rx+25000 && slot.target >= previous+8333);
    api->prepared(p,now,ready);
    target = std::min(target,rx+25000);
    const uint64_t gate = std::max(ready,flip+150);
    submit = std::max(gate,target > 1600 ? target-1600 : 0);
    hold = schedule.source_period_us ? gate : submit;
    previous = submit <= target ? target : submit+1600;
    api->commit(p,id,submit,1,latch,std::max(target,submit));
    gpu = std::max(gpu,start)+4350+(seed>>12)%400+(slot.run ? 3100 : 1200);
    const uint64_t shown = std::max({target,flip+8333,submit+900,gpu});
    const uint32_t motion = slot.run ? slot.phase : stamp;
    if (id>1) {
      const uint32_t step = motion-lastMotion;
      assert(step && step <= 4500);
      const int intended = (step*100+4)/9;
      missed += std::abs(int(shown-flip)-intended) >= settings[4];
    }
    api->displayed(p,id,shown,shown+100);
    age += shown-rx;
    lastMotion = motion;
    steps.push_back(api->intended_interval(p));
    flips.push_back(shown);
    flip = shown;
  }
  M7PolicyStats stats{};
  api->snapshot(p,flip+200,&stats,nullptr,0);
  std::printf("Variable game: %u/%u misses, %u passes, %.4f%% HUD, %.2f ms mean age\n",
              missed,frames-1,passes,stats.quality_ppm/10000.,age/(frames*1000.));
  assert(passes > frames/4);
  assert(stats.evaluated_us > 119000000 && stats.goal_ppm == 995000);
  M7PacingScore jitter{};
  assert(m7_pacing_score(api,p,flip+200,&jitter) && jitter.display && !jitter.unavoidable && jitter.eligible);
  check_display(flips,steps,settings[4],jitter,stats,flip+200-120000000);
  // 99.50% inside the 500 us tolerance, including cold start. A second
  // buffered picture would blow the independent mean latency budget.
  assert((frames-1-missed)*10000 >= (frames-1)*M7_REPAIR_GOAL_BP);
  assert(age <= uint64_t(frames)*20500);
  api->close(p);
}

// A late handoff after a stall used to turn the following 12 ms into
// 8.5 ms. A genuine idle gap still has to discard the transition.
static void check_stall(const M7PacingV1 *api) {
  const int32_t settings[] = {1, 1000, 9950, 120, 500, 1};
  for (unsigned gap : {4500u, 5400u, 9000u, 9009u}) {
    Policy *p = api->open(116, 120, 1, 1, 1, 0, settings);
    assert(p);
    uint64_t previous = 0, arrival = 2000000;
    uint32_t stamp = UINT32_MAX-128*1080;
    for (unsigned id=1; id<=130; ++id) {
      uint32_t ticks = id == 129 ? gap : 1080;
      arrival += (ticks*100+4)/9;
      stamp += ticks;
      M7FrameMeta frame = {{id,stamp,1,1},arrival-1200,arrival,arrival+100};
      uint64_t decoded = arrival+4000;
      M7RepairScheduleV1 schedule{decoded,8333,12000,id==128 ? previous+12000 : 0};
      int latch;
      uint64_t target = m7_plan_repair(api,p,&frame,decoded,decoded+100,&latch,0,0,8333,&schedule);
      if (id==130) {
        if (gap<=9000) assert(target>previous+11500 && target<previous+12500);
        else assert(target<previous+11500);
        assert(!schedule.source_period_us && target<=frame.receive_us+25000);
      }
      uint64_t submit = id==129 ? target+3500 : target-1600;
      api->prepared(p,decoded+100,decoded+300);
      api->commit(p,id,submit,1,0,target);
      previous = std::max(target,submit);
      api->displayed(p,id,previous,previous+100);
    }
    api->close(p);
  }
}

// Move the proposed slots ahead of, then behind, the ordinary reserve.
// Withdrawing a proposal must not repay that entire difference at once.
static void check_transition(const M7PacingV1 *api) {
  const int32_t settings[] = {1, 4000, 9995, 300, 500, 1};
  for (int step : {-250, 250}) {
    Policy *p = api->open(116, 120, 1, 1, 1, 0, settings);
    assert(p);
    uint64_t previous = 0;
    for (unsigned id=1; id<=180; ++id) {
      const uint64_t arrival = 2000000+id*12000, decoded = arrival+4000;
      M7FrameMeta frame = {{id, UINT32_MAX-128*1080+id*1080, 1, 1}, arrival-1200, arrival, arrival+100};
      const bool repair = id > 116 && id <= 128;
      M7RepairScheduleV1 schedule{decoded, 8333, 12000, repair ? previous+12000+step : 0};
      int latch;
      uint64_t target = m7_plan_repair(api, p, &frame, decoded, decoded+100, &latch,
                                       0, 0, 8333, &schedule);
      if (repair) assert(target == schedule.target_us);
      if (id == 129) assert(target == previous+12000);
      if (id > 128) {
        assert(!schedule.source_period_us);
        assert(target >= previous+11500 && target <= previous+12500);
        assert(target <= frame.receive_us+25000);
      }
      api->prepared(p, decoded+100, decoded+300);
      api->commit(p, id, target-1600, 1, 0, target);
      api->displayed(p, id, target, target+100);
      previous = target;
    }
    api->close(p);
  }
}

// Alternating RTP alone must not trigger repair. Inject client stalls later.
static void check_ordinary_comparison(const M7PacingV1 *api) {
  assert(m7_pacing_has_comparison(api));
  auto old = *api;
  old.size = offsetof(M7PacingV1,repair_needed);
  assert(!m7_pacing_has_comparison(&old) && m7_pacing_has_repaint_stats(&old));
  const int32_t settings[] = {1,1000,9950,120,500,1};
  Policy *p = api->open(116,120,1,1,1,M7_FIXED_ONE_PENDING,settings);
  assert(p);
  unsigned active = 0;
  for (unsigned id=1; id<=900; ++id) {
    const bool assist = api->repair_needed(p);
    if (id<=60) assert(!assist);
    if (id<=240) assert(!assist);
    active += assist;
    const uint32_t ticks = id*1500+(id%2 ? 180 : 0);
    uint64_t rx = 1000000 + uint64_t(ticks)*100/9;
    uint64_t arrival = rx+2500;
    M7FrameMeta frame = {{id,UINT32_MAX-300000+ticks,1,1},rx,arrival,arrival+100};
    int latch;
    M7RepairScheduleV1 slot{arrival+400,8333,assist ? 16667u : 0u,
        assist ? 1015000+uint64_t(id)*1000000/60 : 0};
    auto target = m7_plan_repair(api,p,&frame,arrival+400,arrival+800,&latch,
                                 assist,frame.tags[1]-(id%2 ? 180 : 0),8333,&slot);
    api->prepared(p,arrival+450,arrival+800);
    const bool late = id>240 && id<360 && id%4==0;
    uint64_t submit = late ? target+4000 : std::max(target-1600,arrival+800);
    api->commit(p,id,submit,1,latch,std::max(target,submit));
    if (id==240) {
      M7RepaintStats r{};
      api->repaint_stats(p,&r);
      assert(r.score_valid==2 && !r.gain_ppm && !r.reconstructed);
    }
  }
  M7RepaintStats r{};
  api->repaint_stats(p,&r);
  assert(active && r.reconstructed==active && r.score_valid==2);
  assert(!api->repair_needed(p));
  std::printf("Ordinary VRR comparison: %u active frames after injected misses, %+.4f pp\n",
              active,r.gain_ppm/10000.);
  api->reset(p);
  assert(!api->repair_needed(p));
  api->repaint_stats(p,&r);
  assert(!r.score_valid && !r.submitted);
  api->close(p);
}

// Compare the HUD estimate against an independently submitted ordinary
// stream. All cases use the same input, readiness and post-release delays
// for both controllers. Only the deliberate scheduling hold may differ.
static void check_paired_handoffs(const M7PacingV1 *api) {
  const int32_t settings[] = {1,1000,9950,120,500,1};
  enum Case { Clean, Late1ms, Late2500us, AbsorbBurst, UnevenHold };
  for (Case mode : {Clean,Late1ms,Late2500us,AbsorbBurst,UnevenHold}) {
    auto open = [&]() { return api->open(116,120,1,1,1,M7_FIXED_ONE_PENDING,settings); };
    auto *ordinary = open(), *assisted = open();
    assert(ordinary && assisted);
    uint64_t last = 0, lastAssist = 0;
    for (unsigned id=1; id<=5400; ++id) {
      uint64_t t = 2000000+uint64_t(id)*1000000/60;
      const bool trial = id>=1200;
      const uint64_t delayed = mode==AbsorbBurst && trial && id%60==0 ? 11000 : 0;
      M7FrameMeta frame = {{id,id*1500,1,1},t,t+3000+delayed,t+3100+delayed};
      const auto decoded = t+3400+delayed, ready = t+3700+delayed;
      int a,b;
      api->repair_needed(assisted);
      auto base = api->plan(ordinary,&frame,decoded,ready,&a);
      uint64_t requested = base;
      if (mode==AbsorbBurst) requested = t+20000;
      if (mode==UnevenHold) requested = t+14000+(id%2)*2000;
      M7RepairScheduleV1 slot{decoded,8333,16667,trial ? requested : 0};
      auto plan = m7_plan_repair(api,assisted,&frame,decoded,ready,&b,0,0,8333,&slot);
      if (trial) assert(plan==requested);
      const uint64_t delay = trial && id%60==0 && (mode==Late1ms || mode==Late2500us) ?
                             1600+(mode==Late1ms ? 1000 : 2500) : 0;
      auto commit = [&](Policy *p, uint64_t target, uint64_t previous, int latch) {
        api->prepared(p,decoded,ready);
        uint64_t submit = std::max({ready,previous,target-std::min<uint64_t>(target,1600)})+delay;
        uint64_t hand = std::max(submit,target);
        api->commit(p,id,submit,1,latch,hand);
        api->displayed(p,id,hand+500,hand+600);
        return hand;
      };
      last = commit(ordinary,base,last,a);
      lastAssist = commit(assisted,plan,lastAssist,b);
      if (mode!=AbsorbBurst && mode!=UnevenHold) assert(last==lastAssist);
    }
    M7PolicyStats a{},b{};
    M7RepaintStats r{};
    api->snapshot(ordinary,last+600,&a,nullptr,0);
    api->snapshot(assisted,lastAssist+600,&b,nullptr,0);
    api->repaint_stats(assisted,&r);
    assert(r.score_valid==2 && r.submitted==5400 && !r.reconstructed);
    int expected = int(b.quality_ppm)-int(a.quality_ppm);
    std::printf("Paired VRR %d: measured %+.4f pp, estimate %+.4f pp\n",
                mode,expected/10000.,r.gain_ppm/10000.);
    // Each policy rounds its own snapshot to a whole ppm. The estimate
    // rounds the difference once, so those two calculations can differ by 1.
    assert(std::abs(expected-r.gain_ppm)<=1);
    if (mode==AbsorbBurst) assert(r.gain_ppm>0);
    else if (mode==UnevenHold) assert(r.gain_ppm<0);
    else assert(!expected && !r.gain_ppm);
    api->close(ordinary);
    api->close(assisted);
  }
}

int main(int argc, char **argv) {
  assert(argc == 2);
  SDL_SharedObject *module = SDL_LoadObject(argv[1]);
  assert(module);
  auto query = reinterpret_cast<M7GetPacingV1>(SDL_LoadFunction(module, "m7_get_pacing_v1"));
  assert(query && m7_pacing_compatible(query()));
  for (unsigned skew : {0u, 90u, 225u}) {
    auto ordinary = replay(query(), Mode::Ordinary, skew);
    auto repaired = replay(query(), Mode::Repair, skew);
    auto held = replay(query(), Mode::Held, skew);
    assert(repaired.lead > held.lead && repaired.latency < held.latency);
    if (!skew) {
      assert(!repaired.corrections && repaired.lead == ordinary.lead);
      assert(repaired.error == ordinary.error && repaired.latency == ordinary.latency);
    } else {
      assert(repaired.corrections && repaired.corrections < 100);
      assert(repaired.error < ordinary.error);
    }
    std::printf("Simulated skew %u ticks, %u corrections, mean absolute interval error %llu -> %llu us\n",
                skew, repaired.corrections, (unsigned long long)(ordinary.error/2399),
                (unsigned long long)(repaired.error/2399));
  }
  assert(m7_pacing_has_proposal(query()));
  check_paired_handoffs(query());
  check_ordinary_comparison(query());
  check_repaint_score(query());
  check_transition(query());
  check_stall(query());
  variable_game(query());
  M7PacingV1 legacy = *query();
  legacy.size = offsetof(M7PacingV1, plan_with_proposal);
  const auto before = gameplay(&legacy, 500, Pixels::Off);
  const auto beforeMixed = gameplay(&legacy, 500, Pixels::Intermittent);
  const auto beforePixels = gameplay(&legacy, 500);
  const auto timing = gameplay(query(), 500, Pixels::Off);
  const auto mixed = gameplay(query(), 500, Pixels::Intermittent);
  const auto pixels = gameplay(query(), 500);
  const auto late = gameplay(query(), 500, Pixels::Off, true);
  // The proposal supplies the accepted cadence even without pixel repair.
  // The legacy provider only knows the original or reconstructed RTP.
  assert(timing.quality_ppm >= timing.goal_ppm && timing.quality_ppm > before.quality_ppm);
  assert(timing.evaluated_us == before.evaluated_us);
  assert(mixed.quality_ppm > beforeMixed.quality_ppm && mixed.evaluated_us == beforeMixed.evaluated_us);
  assert(mixed.quality_ppm == timing.quality_ppm);
  assert(pixels.evaluated_us == beforePixels.evaluated_us);
  assert(pixels.quality_ppm == timing.quality_ppm && pixels.evaluated_us == timing.evaluated_us);
  assert(late.quality_ppm < late.goal_ppm);
  gameplay(query(), 250);
  gameplay(query(), 2000);
  for (unsigned fps : {40u, 60u, 84u, 104u, 109u}) {
    steady_game(query(), fps, false);
    steady_game(query(), fps, true);
  }
  SDL_UnloadObject(module);
}
