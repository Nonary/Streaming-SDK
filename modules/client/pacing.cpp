// Session-scoped timing provider; no DXGI, sockets, UI or threads here.
#include <algorithm>
#include <memory>
#include "qt-vrr/app/streaming/video/ffmpeg-renderers/pacer/vrr/vrrtimingcontroller.h"
#include "qt-vrr/app/streaming/video/ffmpeg-renderers/pacer/vrr/scheduledlead.h"
#include "pacing.h"
#include "pacing_score.h"
#include "repair_budget.h"
#include "qt-vrr/app/streaming/video/ffmpeg-renderers/pacer/vrr/vrrframedroppolicy.h"
#include "detailed_policy_stats.h"
#include "dxgi_refresh_estimate.h"
#include "qt-vrr/app/streaming/video/timinggraph.h"
#include "graph_draw.h"
#include "qt-vrr/app/streaming/video/ffmpeg-renderers/pacer/capturelatency.h"
// Configuration and open are synchronous calls on the presenter thread.
// Each policy captures a private immutable width for its HUD worker.
static thread_local int graphWidth = 2;
struct HudPicture {
  Overlay::TimingGraphSnapshot snapshot;
  const int stroke = graphWidth;
};

// After a repair, the ordinary VRR deadline can include several milliseconds
// of reserve that the last accepted slot didn't use. Return to that reserve
// gradually. Keep the controller's source timing and score reference intact.
struct RepairTransition {
  static constexpr unsigned window = 32;
  uint64_t handoff = 0, source = 0;
  uint32_t sequence = 0, hdr = 0, rtp = 0, phase = 0;
  unsigned remaining = 0;

  uint64_t plan(const VrrTimingDecision& d, const M7FrameMeta& frame, uint64_t now,
                uint64_t refresh, uint64_t tolerance, const M7TimingProposalV1 *slot) {
    const uint64_t current = d.sourceTimeUs + d.cadenceSmoothingUs;
    const uint64_t cadence = current - source;
    // The original following a correction must advance from the motion
    // actually shown. Two smoothed source timestamps can omit several ms.
    const uint32_t ticks = frame.tags[1] - phase;
    const uint32_t gap = frame.tags[1] - rtp;
    const uint64_t interval = (uint64_t(ticks)*100+4)/9;
    const uint64_t lead = m7_vrr_submission_lead_us(refresh);
    const bool adjacent = remaining && handoff && refresh && tolerance && frame.tags[2] &&
        sequence+1 == frame.tags[0] && hdr == frame.tags[3] && gap && gap <= 9000 &&
        frame.reassembled_us && frame.reassembled_us <= frame.decode_submit_us &&
        frame.decode_submit_us <= now;
    uint64_t target = d.targetUs;
    if (slot) {
      target = slot->target_us;
      remaining = window; // At most one source-fit window after the last repair.
    } else if (adjacent && d.usedRtpTimestamp && !d.rebased && gap <= 4500 && ticks <= 4500 &&
               interval >= refresh-lead) {
      const uint64_t intended = handoff + interval;
      uint64_t desired = intended;
      // Where both tolerance windows overlap, split the error between
      // the ordinary smoothed cadence and the departing picture's motion.
      // Use only the remaining slack to ease back to the VRR reserve.
      const uint64_t band = tolerance - 1;
      const uint64_t difference = interval > cadence ? interval-cadence : cadence-interval;
      const bool overlap = !d.phaseDiscontinuity && difference <= 2*band;
      if (overlap) desired = handoff + (interval+cadence)/2;
      if (remaining < window) {
        const uint64_t slack = overlap ? band - (difference+1)/2 : band;
        const uint64_t slew = std::min(tolerance/2, slack);
        desired = std::clamp(target, desired-slew, desired+slew);
      }
      const uint64_t earliest = std::max(handoff+refresh, now+lead);
      // Protect a rushed original from losing its upload lead.
      const uint64_t upload = now+lead+lead/2;
      const uint64_t end = overlap ? handoff+std::min(interval,cadence) : intended;
      desired = std::max(desired, std::min(end+band, upload));
      const uint64_t queued = frame.decode_submit_us-frame.reassembled_us;
      const uint64_t received = frame.receive_us && frame.receive_us <= frame.reassembled_us ?
                                frame.receive_us : frame.reassembled_us;
      const uint64_t budget = std::min<uint64_t>(interval, M7_REPAIR_AGE_US);
      const uint64_t charge = m7_repair_queue_charge_us(queued, budget);
      // A stall may already have consumed a refresh with a prediction.
      // Never spend another full source gap holding the returning original.
      const uint64_t latest = std::min({received+M7_REPAIR_AGE_US, now-charge+budget+lead,
                                        handoff+refresh+M7_REPAIR_AGE_US});
      // Never extend an exhausted queue or insist on a fresh submission
      // lead when ordinary VRR is ready to release a late original.
      if (target > desired) target = std::min(target, std::max(earliest, desired));
      else if (queued < budget) target = std::max(target, std::min(latest, desired));
      --remaining;
    } else if (adjacent) {
      // A 50–100 ms gap can invalidate the cadence fit without breaking RTP
      // continuity. Leave that slot alone. Its successful handoff is still a
      // valid starting point for the first ordinary interval after the stall.
      --remaining;
    } else remaining = 0;
    handoff = 0; // Commit must succeed before another interval can use this plan.
    source = current;
    sequence = frame.tags[0];
    hdr = frame.tags[3];
    rtp = frame.tags[1];
    phase = slot && (slot->flags & M7_TIMING_RECONSTRUCTED) ? slot->intended_rtp : frame.tags[1];
    return target;
  }
};
// M7 submits through DXGI directly. The Qt worker keeps its recorded
// release behavior, including its distinct readiness and queue ownership.
static VrrTimingParameters presentationParameters(const VrrSessionConfig& config, bool vrr,
                                                  bool vsync, bool scheduled) {
  auto parameters = vrrTimingParametersForSession(config, config.fixedRefresh || scheduled,
                                                 scheduled, vrr && !vsync);
  if (vrr && !scheduled && parameters.playoutVrr18IntervalFeedback == Vrr18LatchedDirectGrowthBudget)
    parameters.playoutVrr18IntervalFeedback = Vrr18DxgiReleaseHistory;
  return parameters;
}
// Judge ordinary scheduling in short blocks, independently of the HUD's
// much longer history. A single late frame must not buy minutes of GPU work.
struct RepairComparison {
  uint64_t target = 0, last = 0, duration = 0;
  uint64_t planned = 0, lastActual = 0;
  unsigned interventionTail = 0;
  unsigned pairs = 0, loss = 0, assistedLoss = 0;
  int latch = 0;
  bool needed = false, proposed = false;
  unsigned clean = 0, cooldown = 0;
  // Remove only the difference in intentional holds. A late wake or a
  // delay after preparation can affect either path. Identical releases
  // must use the same submission, even if both missed their deadline.
  uint64_t ordinarySubmit(uint64_t ready, uint64_t submitted, uint64_t scheduled,
                          uint64_t lead) const {
    // Wayland commits max(submission, target). When submission wins, the
    // original plan is the best available estimate of the release time.
    const auto deadline = scheduled == submitted ? planned : scheduled;
    const auto actualRelease = std::max({ready,lastActual,deadline-std::min(lead,deadline)});
    const auto ordinaryRelease = std::max({ready,last,target-std::min(lead,target)});
    const auto delay = submitted - std::min(submitted,actualRelease);
    return ordinaryRelease + delay;
  }
  struct Pair {
    uint64_t elapsed = 0, ordinaryError = 0, assistedError = 0;
    bool intervention = false;
  };
  Pair prepare(uint64_t ordinary, uint64_t assisted, uint64_t baselineStep, uint64_t assistedStep) {
    if (!ordinary || !assisted) return {};
    const auto gap = ordinary-last, actualGap = assisted-lastActual;
    const bool warm = last && lastActual && ordinary>last && assisted>lastActual;
    last = ordinary;
    lastActual = assisted;
    if (!warm || gap >= M7_VRR_FEEDBACK_STALE_US || actualGap >= M7_VRR_FEEDBACK_STALE_US) {
      duration = 0;
      pairs = loss = assistedLoss = 0;
      needed = false;
      clean = cooldown = interventionTail = 0;
      return {};
    }
    // A changed presentation affects the incoming and outgoing intervals.
    if (proposed) interventionTail = 2;
    Pair pair;
    if (baselineStep && assistedStep)
      pair = {gap, m7_interval_error(gap,baselineStep),
              m7_interval_error(actualGap,assistedStep), interventionTail != 0};
    if (interventionTail) --interventionTail;
    return pair;
  }
  void observe(Pair pair, uint64_t tolerance, uint64_t goal) {
    const auto elapsed = pair.elapsed;
    if (!elapsed) return;
    duration += elapsed;
    ++pairs;
    loss += pair.ordinaryError > tolerance;
    assistedLoss += pair.assistedError > tolerance;
    if (duration >= 1000000) {
      const auto budget = pairs*(1000000ULL-goal)/1000000;
      // Don't sustain a harmful intervention. Otherwise let the reserve
      // settle and require four good blocks before switching clocks again.
      if (needed && assistedLoss > loss+budget) {
        needed = false;
        cooldown = 1;
      } else if (cooldown) {
        --cooldown;
      } else if (goal && loss > budget && loss >= 2) {
        // Require corroboration before buying GPU work for an isolated miss.
        needed = true;
        clean = 0;
      } else if (needed && ++clean >= 4) needed = false;
      duration = 0;
      pairs = loss = assistedLoss = 0;
    }
  }
};
// The input reserve is a coverage threshold on the retimed source clock.
// Only its part above BOTH readiness and the preceding display slot can
// move this frame's deadline. Keep that attribution out of the control loop.
struct EffectivePlan {
  uint64_t adaptive = 0, extra = 0;
  bool valid = false;

  void record(const VrrTimingDecision& d, uint64_t prepared, uint64_t target) {
    const auto slot = d.originalTargetUs - std::min(d.originalTargetUs, d.playoutDelayUs);
    const auto baseline = d.cadenceSmoothingUs >= 0
        ? slot - std::min(slot, uint64_t(d.cadenceSmoothingUs))
        : slot + uint64_t(-(d.cadenceSmoothingUs + 1)) + 1;
    const auto ready = std::max({baseline, prepared, d.readyTargetUs, d.spacingFloorUs});
    const auto floor = std::max(ready, slot);
    const auto end = std::min(target, d.originalTargetUs);
    adaptive = end - std::min(end, floor);
    extra = target - std::min(target, ready) - adaptive;
    valid = true;
  }
};
// Compare successive gaps on either complete display evidence
// or the accepted handoffs. Never splice the two clock sequences.
struct PacingObserver {
  struct Pending {
    uint64_t id, serial, submitted, intended;
    RepairComparison::Pair comparison;
  };
  M7Vrr::ScoreWindow handoffs, displays;
  std::deque<Pending> pending;
  uint64_t serial = 0, matchedSerial = 0, missingAt = 0;

  void commit(uint64_t id, uint64_t submitted, uint64_t scheduled, bool ok,
              uint64_t intended, uint64_t tolerance, uint64_t window, RepairComparison::Pair comparison) {
    if (!ok) return;
    const uint64_t time = std::max(submitted, scheduled);
    if (time <= handoffs.last) return;
    handoffs.record(time, intended, tolerance, window);
    pending.push_back({id, ++serial, submitted, intended, comparison});
    if (pending.size() > 64) pending.pop_front();
  }
  void displayed(uint64_t id, uint64_t time, uint64_t now,
                 uint64_t tolerance, uint64_t window, RepairComparison& repair, uint64_t goal) {
    auto it = std::find_if(pending.begin(), pending.end(),
                           [id](const Pending& p) { return p.id == id; });
    if (it == pending.end() || time < it->submitted || time > now || time <= displays.last) return;
    if (it->serial != matchedSerial + 1) {
      missingAt = time;
      displays.breakSequence();
    }
    matchedSerial = it->serial;
    if (displays.last && it->intended && it->comparison.elapsed) {
      // Once confirmation is available, judge the displayed result exactly
      // once. During ordinary playback both arms share the same flip.
      auto pair = it->comparison;
      pair.assistedError = m7_interval_error(time-displays.last,it->intended);
      if (!pair.intervention) pair.ordinaryError = pair.assistedError;
      repair.observe(pair,tolerance,goal);
    }
    displays.record(time, it->intended, tolerance, window);
    pending.erase(pending.begin(), std::next(it));
  }
  void disjoint() {
    pending.clear();
    displays.breakSequence();
    missingAt = handoffs.last;
    handoffs.breakSequence();
  }
  M7Vrr::Score snapshot(uint64_t now, uint64_t window) {
    auto cpu = handoffs.snapshot(now, window);
    auto shown = displays.snapshot(now, window);
    // Use one whole series. Holes in the observed sequence invalidate
    // the display estimate for that window, but not our handoff history.
    const bool useDisplay = shown.eligible + shown.unavoidable &&
        (!missingAt || M7Vrr::excess(now, missingAt) >= window) &&
        M7Vrr::excess(now, displays.last) < M7_VRR_FEEDBACK_STALE_US;
    auto s = useDisplay ? shown : cpu;
    s.display = useDisplay;
    s.accepted = cpu.accepted;
    s.matched = shown.accepted;
    return s;
  }
};
struct Policy {
  Overlay::TimingGraphHistory history;
  Overlay::TimingGraphSnapshot graph;
  HudPicture hudGraph;
  Overlay::TimingGraphInput point{};
  CaptureLatency latency, modeled;
  uint64_t modeledStart = 0;
  DxgiRefreshEstimate dxgiRefresh;
  M7CaptureClockReader readClock = nullptr;
  M7CaptureClock previous{};
  uint64_t captureHost = 0, previousHost = 0, lastSubmit = 0;
  void clearCapture() { latency.clear(); previousHost = lastSubmit = 0; }
  void captureSubmission(const Overlay::TimingGraphInput& g) {
    if (!g.submitted || !captureHost || !readClock) return;
    M7CaptureClock clock{};
    if (!readClock(captureHost, &clock)) { clearCapture(); return; }
    const auto distance = captureHost < previousHost ? previousHost-captureHost : captureHost-previousHost;
    if (previousHost && (clock.generation != previous.generation || g.submissionUs < lastSubmit ||
        std::abs(static_cast<long double>(clock.offset_us) - previous.offset_us) >
            static_cast<long double>(clock.uncertainty_us) + previous.uncertainty_us + distance / 2000.0L)) clearCapture();
    previous = clock; previousHost = captureHost; lastSubmit = g.submissionUs;
    latency.record(g,captureHost,clock.offset_us,clock.uncertainty_us,0);
  }
  bool observe_delivery, onePending = false, havePlan = false;
  const unsigned fixedDxgiHz;
  const bool adaptive, scheduledVrr, captureBounds, dxgiWindow;
  const VrrSessionConfig config;
  std::unique_ptr<Policy> ordinary;
  RepairComparison comparison{};
  VrrTimingController controller;
  VrrTimingDecision plan{};
  EffectivePlan effective{};
  PacingObserver observer{};
  RepairTransition transition{};
  Vrr13::IntervalBuffer::Picture picture{};
  uint64_t ready = 0;
  uint64_t recoverableAt = 0, intendedInterval = 0;
  uint64_t scoreTolerance() const {
    const auto& params = controller.parameters();
    return params.playoutIntervalToleranceUs ? params.playoutIntervalToleranceUs : controller.intervalToleranceUs();
  }
  uint64_t scoreWindow() const {
    return controller.parameters().playoutReadinessWindowUs;
  }
  Policy(VrrSessionConfig c, bool vrr, bool vsync, bool scheduled, int capabilities)
      : observe_delivery(vrr || scheduled),
        fixedDxgiHz(c.fixedRefresh && !scheduled && c.displayRefreshHz > 1 ? c.displayRefreshHz : 0),
        adaptive(vrr),
        scheduledVrr(vrr && scheduled),
        captureBounds((capabilities & M7_ACCEPTS_CAPTURE_BOUNDS) != 0),
        dxgiWindow(!scheduled && ((!vsync && (capabilities & M7_ACCEPTS_DXGI_PRESENT_WINDOW)) ||
                                 (vrr && captureBounds))),
        config(c), controller(c, vsync, presentationParameters(c, vrr, vsync, scheduled)) {
    graph.points.reserve(Overlay::TimingGraphHistory::SnapshotPoints);
    hudGraph.snapshot.points.reserve(Overlay::TimingGraphHistory::SnapshotPoints);
  }
};
extern "C" {
void ml_pace_graph_width(int pixels) { graphWidth = pixels; }
Policy *ml_pace_open(int fps,int refresh, int adaptive, int scheduled, int vsync, int fixedOptions, const int32_t *settings) {
  try {
    VrrSessionConfig c{};
    c.streamRateHz = fps;
    c.displayRefreshHz = refresh;
    c.fixedRefresh = !adaptive && vsync;
    c.allowTearing = adaptive && !scheduled;
    c.presentAtSourceDeadline = adaptive && !vsync;
    if (!adaptive) c.smoothFrameTiming = (fixedOptions & M7_FIXED_PACING) != 0;
    if (adaptive && settings) {
      c.timingOptions = {settings[1], settings[2], settings[3], settings[4]};
      c.smoothFrameTiming = settings[5] != 0;
    }
    c = vrrProductionSessionConfig(c);
    // Use the vendored Qt production controller's interval-feedback policy.
    auto *p = new Policy(c, adaptive, vsync, scheduled, fixedOptions);
    p->onePending = c.fixedRefresh && scheduled && vsync && (fixedOptions & M7_FIXED_ONE_PENDING);
    return p;
  } catch (...) {
    return nullptr;
  }
}
void ml_pace_close(Policy *p) { delete p; }
void ml_pace_reset(Policy *p) {
  if (p->ordinary) ml_pace_reset(p->ordinary.get());
  p->comparison = {};
  p->observer = {};
  p->clearCapture(); p->modeled.clear(); p->modeledStart = 0; p->dxgiRefresh.reset(); p->captureHost = 0;
  p->intendedInterval = 0;
  p->controller.reset(); p->recoverableAt = 0; p->transition = {}; p->havePlan = false; p->effective = {};
  p->history = Overlay::TimingGraphHistory{};
}
int ml_pace_repair_needed(Policy *p) {
  if (!p->scheduledVrr) return 1;
  if (!p->ordinary) {
    try {
      p->ordinary = std::make_unique<Policy>(p->config,true,true,true,0);
    } catch (...) { return 1; }
  }
  return p->comparison.needed;
}
uint64_t ml_pace_plan(Policy *p, const M7FrameMeta *meta,
                      uint64_t decoded, uint64_t now, int *latched) {
  return ml_pace_plan_with_proposal(p, meta, decoded, now, latched, nullptr);
}
uint64_t ml_pace_plan_with_proposal(Policy *p, const M7FrameMeta *meta, uint64_t decoded,
                                   uint64_t now, int *latched, const M7TimingProposalV1 *proposal) {
  const auto flags = proposal && proposal->size >= sizeof(*proposal) ? proposal->flags : 0u;
  const bool reconstructed = flags & M7_TIMING_RECONSTRUCTED;
  p->picture = {meta->tags[1], false, reconstructed};
  const bool cadence = p->scheduledVrr && (flags & M7_TIMING_CADENCE) &&
      proposal->target_us > now && proposal->target_us - now <= M7_VRR_QUEUE_HORIZON_US &&
      proposal->source_period_us && proposal->source_period_us <= 25000;
  if (p->ordinary) {
    auto& c = p->comparison;
    c.proposed = cadence || reconstructed || p->transition.remaining;
    c.target = ml_pace_plan(p->ordinary.get(),meta,decoded,now,&c.latch);
    if (c.target > now + M7_VRR_QUEUE_HORIZON_US) c.target = 0;
    if (meta->receive_us && meta->receive_us <= now)
      c.target = std::min(c.target,meta->receive_us+M7_REPAIR_AGE_US);
  }
  // A scheduled cadence has its own interval reference. Keep source learning
  // on original RTP. Phase-only reconstruction retains the v1 timing behavior.
  const uint32_t rtp = reconstructed && !cadence ? proposal->intended_rtp : meta->tags[1];
  PacedFrame f(nullptr, int(meta->tags[0] & 0x7fffffff), rtp, meta->tags[2], decoded);
  if (p->observe_delivery) {
    f.setDeliveryTimeline(meta->receive_us, meta->reassembled_us, meta->decode_submit_us);
    f.setLostPackets(meta->lost_packets);
  }
  f.setDecoderOutputComplete(true); // CPU-accessible planar output on all M7 decoders
  p->captureHost = reconstructed ? 0 : meta->capture_host_us;
  p->modeledStart = !reconstructed && meta->modeled_lead_us && meta->receive_us > meta->modeled_lead_us ?
      meta->receive_us - meta->modeled_lead_us : 0;
  p->recoverableAt = 0;
  p->ready = decoded;
  p->plan = p->controller.schedule(f, now, cadence ? proposal->source_period_us : 0);
  p->havePlan = true;
  const auto& d = p->plan;
  auto& g = p->point;
  g = {};
  g.sourceTimingValid = d.usedRtpTimestamp && !d.rebased && !d.phaseDiscontinuity;
  g.discontinuity = d.rebased || d.phaseDiscontinuity;
  g.sourceTimeUs = d.sourceTimeUs;
  g.cadenceRetimingUs = d.cadenceSmoothingUs + d.readinessBudgetUs;
  g.networkReadyUs = meta->receive_us ? meta->reassembled_us : 0; // no network in fixture
  g.decoderOutputUs = g.decoderReadyUs = decoded;
  g.sourcePeriodUs = d.sourcePeriodUs;
  g.bufferUs = d.playoutDelayUs;
  g.requestedBufferUs = d.requestedPlayoutDelayUs;
  g.extraDelayUs = d.plannedExtraDelayUs();
  g.trajectoryCarryUs = d.trajectory.carryUs;
  g.toleranceUs = p->scoreTolerance();
  g.inputToleranceUs = p->controller.parameters().playoutInputPercentileToleranceUs;
  // Same causal stage-miss observations as the Qt worker. A deliberate queue
  // wait is not a new input requirement; the controller qualifies its own input.
  if (p->observe_delivery && !meta->lost_packets && g.sourceTimingValid && g.sourceTimeUs) {
    double limit = double(g.sourceTimeUs) + g.cadenceRetimingUs + g.bufferUs + g.inputToleranceUs;
    bool network = g.networkReadyUs && g.networkReadyUs > limit;
    bool decode = decoded >= meta->reassembled_us && decoded > limit;
    if (network || decode) p->controller.noteInputBufferMiss(now, network, decode);
  }
  *latched = p->plan.latchedPresentation;
  uint64_t target = p->onePending ? 0 : d.targetUs;
  if (cadence || p->transition.remaining)
    target = p->transition.plan(d, *meta, now, p->controller.displayPeriodUs(),
                                g.toleranceUs, cadence ? proposal : nullptr);
  if (p->ordinary) p->comparison.planned = target;
  return target;
}
void ml_pace_timed_ready(Policy *p, uint64_t id, uint64_t decodeEnd, uint64_t ready,
                         uint64_t displayLead, uint64_t observed) {
  // Retained for video-pacing/1 compatibility. Timed Wayland matches
  // these IDs to confirmed flips in fifo_trials.h, including repairs.
  // Feeding the same misses into both reserves would double charge them.
  (void)p; (void)id; (void)decodeEnd; (void)ready; (void)displayLead; (void)observed;
}
void ml_pace_gpu_service(Policy *p, uint64_t decode, uint64_t draw, uint64_t observed) {
  if (p->ordinary) ml_pace_gpu_service(p->ordinary.get(),decode,draw,observed);
  if (!p->scheduledVrr || !decode || !draw || decode > UINT64_MAX - draw) return;
  p->controller.noteGpuService(decode + draw, observed);
}
uint64_t ml_pace_queue_horizon(Policy *p, uint64_t now) {
  if (!p->recoverableAt || now < p->recoverableAt ||
      now - p->recoverableAt >= M7_VRR_FEEDBACK_STALE_US) return 0;
  // Tsuki decodes only after admission. Leave its hard age cap intact.
  return std::min<uint64_t>(M7_REPAIR_AGE_US, VrrFrameDropPolicy::staleHorizonUs(
      p->controller.sourcePeriodUs(), 2, p->controller.protectedQueueDelayUs(now)));
}
void ml_pace_prepared(Policy *p, uint64_t start, uint64_t finish) {
  if (p->ordinary) ml_pace_prepared(p->ordinary.get(),start,finish);
  p->ready = finish; // CPU preparation complete; not a GPU fence.
  p->controller.notePreparationDuration(finish - start, 0, finish);
}
void ml_pace_commit(Policy *p, uint64_t id, uint64_t submitted, int ok,
                    int latch, uint64_t scheduled) {
  if (p->transition.remaining)
    p->transition.handoff = ok && scheduled ? std::max(submitted, scheduled) : 0;
  p->recoverableAt = ok && scheduled && p->scheduledVrr && p->plan.scheduledFloorRecoverable ?
      submitted : 0;
  const auto& plan = p->plan;
  const bool retimed = scheduled && !p->onePending && scheduled != plan.targetUs;
  auto& g = p->point;
  uint64_t appliedLimit = UINT64_MAX;
  if (ok && p->scheduledVrr && scheduled) {
    // Wayland passes max(target, submit). A late CPU enqueue is not a
    // request for more buffering. Keep the actual handoff in graph timing.
    const auto deadline = scheduled == submitted ? std::min(scheduled, plan.targetUs) : scheduled;
    if (deadline != plan.targetUs) {
      // Shorten the requested phase first, then the input reserve if the
      // override crosses the original slot. Never charge readiness overruns.
      auto adjusted = plan;
      adjusted.requestedPhaseTargetUs = deadline > plan.targetUs ? deadline :
          std::min(deadline, plan.requestedPhaseTargetUs);
      g.extraDelayUs = adjusted.plannedExtraDelayUs();
      if (deadline < plan.originalTargetUs) {
        g.bufferUs -= std::min(plan.originalTargetUs - deadline, g.bufferUs);
        appliedLimit = g.bufferUs;
      }
    }
    p->effective.record(plan, p->ready, deadline);
  } else if (ok && p->adaptive && !p->scheduledVrr) {
    p->effective.record(plan, p->ready, plan.targetUs);
  }
  // Feedback is asynchronous. Use only completed pairs known before this
  // submission.
  bool confirmed = false;
  RepairComparison::Pair comparison;
  if (p->adaptive) {
    const auto score = p->observer.snapshot(submitted,p->scoreWindow());
    confirmed = score.display;
    p->controller.setPacingEvidence(score.severity.loss_us,score.severity.duration_us);
  }
  p->controller.noteSubmission(ok, false, std::max(submitted, scheduled), submitted,
                               p->picture, appliedLimit);
  const auto interval = p->controller.intervalStats();
  const bool current = interval.update.frame == plan.frameNumber &&
      interval.update.atUs == std::max(submitted, scheduled);
  p->intendedInterval = ok && p->adaptive && current ? interval.update.intendedIntervalUs : 0;
  if (p->ordinary) {
    // Use measured submissions directly outside a repair or its transition.
    auto& c = p->comparison;
    auto enqueue = submitted, target = scheduled;
    if (c.proposed) {
      target = c.target;
      enqueue = c.ordinarySubmit(p->ready,submitted,scheduled,
                                m7_vrr_submission_lead_us(p->controller.displayPeriodUs()));
    }
    auto *base = p->ordinary.get();
    ml_pace_commit(base,id,enqueue,ok,c.latch,target);
    const auto& i = base->controller.intervalStats();
    if (ok) comparison = c.prepare(std::max(enqueue,target),std::max(submitted,scheduled),
                                   base->intendedInterval,p->intendedInterval);
    if (!confirmed) {
      c.observe(comparison,i.toleranceUs,base->controller.parameters().playoutOnTimeTargetPerMillion);
      comparison = {};
    }
  }
  Vrr13::PresentationObservation o{};
  o.smoothness = p->controller.smoothnessSample(p->plan);
  o.idValid = o.submitted = ok;
  o.dxgi = !scheduled;
  o.latched = latch;
  o.id = id;
  o.submission = submitted;
  o.ready = p->ready;
  o.deadline = (p->onePending || retimed) ? scheduled :
      scheduled ? p->plan.originalScanoutUs : p->plan.targetUs;
  p->controller.notePresentation(o);
  const auto& in = interval.inputPercentile;
  g.inputPercentileEnabled = p->observe_delivery && interval.inputPercentileEnabled;
  if (p->adaptive)
    p->observer.commit(id, submitted, scheduled, ok, p->intendedInterval,
                       p->scoreTolerance(), p->scoreWindow(), comparison);
  g.clientTimingHitch = current && interval.update.clientTimingHitch;
  g.producerEligible = g.inputPercentileEnabled && in.lastInputObservationUs == submitted && in.lastInputEligible;
  g.producerRequiredUs = in.lastInputRequiredUs;
  g.inputVrrHeadroomUs = in.vrrHeadroomUs;
  g.inputTargetUs = in.targetUs; g.inputTargetValid = in.evidenceValid;
  g.inputTargetCapped = in.clipped; g.inputProbabilityPpm = in.probabilityPpm;
  g.inputWindowUs = in.windowUs; g.inputCoverageWindowUs = in.reportingWindowUs;
  g.inputSamples = in.reportingWindowUs ? in.reportingEligible : in.recentEligible;
  g.inputMissed = in.reportingWindowUs ? in.reportingMissed : in.recentMissed;
  g.inputAbsorbed = in.reportingWindowUs ? in.reportingAbsorbed : in.recentAbsorbed;
  g.submitted = g.idValid = ok; g.submissionId = id; g.submissionUs = submitted;
  g.targetUs = p->observe_delivery ? (retimed ? scheduled : plan.targetUs) : 0;
  g.backend = scheduled ? 1 : 2;
  if (p->onePending) {
    g.targetUs = scheduled; // actual target, not the ordinary standing-lead plan
    g.bufferUs = g.requestedBufferUs = g.extraDelayUs = g.trajectoryCarryUs = 0;
  }
  p->history.record(g);
  if (ok && !scheduled && (p->fixedDxgiHz || p->dxgiWindow)) p->dxgiRefresh.submitted(id, submitted);
  p->captureSubmission(g);
  if (p->captureBounds && p->modeledStart && ok && (!p->captureHost || !p->previousHost)) p->modeled.record(g,p->modeledStart,0,0,0);
}
void ml_pace_displayed(Policy *p, uint64_t id, uint64_t display_us, uint64_t now) {
  Vrr13::PresentationObservation o{};
  o.sampleValid = true;
  o.timeKind = Vrr13::PresentationTimeKind::DisplayEvent;
  o.sampleId = id;
  o.sampleTime = display_us;
  o.observed = now;
  Overlay::TimingGraphInput g{};
  g.backend = 1; g.displayId = id; g.displayUs = display_us; g.displayValid = true;
  p->history.record(g);
  p->controller.notePresentation(o);
  if (p->adaptive) {
    p->observer.displayed(id, display_us, now, p->scoreTolerance(), p->scoreWindow(),
                          p->comparison,p->controller.parameters().playoutOnTimeTargetPerMillion);
  }
  // Independent flip timestamp in the same QPC domain, truncated to microseconds.
  if (p->point.backend == 1) {
    if (p->previousHost) p->latency.record(g,0,0,0,1);
    if (p->captureBounds) p->modeled.record(g,0,0,0,1);
  }
}
void ml_pace_capture_reader(Policy *p, M7CaptureClockReader read) {
  p->clearCapture(); p->readClock = read;
}
int ml_pace_capture_stats_with_window(Policy *p, uint64_t now, M7CaptureStats *out, M7CaptureWindow *window) {
  *out = {};
  if (window) *window = {};
  if (!p->captureBounds && (p->fixedDxgiHz || p->dxgiWindow))
    out->dxgi_queue_us_plus_one = p->dxgiRefresh.medianDelayPlusOne(now); // v1 aggregate fallback
  M7CaptureClock clock{};
  if (p->previousHost && (!p->readClock(0,&clock) || clock.generation != p->previous.generation)) p->clearCapture();
  CaptureLatencyWindow interval;
  auto s = p->previousHost ? p->latency.stats(now, window ? &interval : nullptr) : CaptureLatencyStats{};
  const bool modeled = !s.valid && p->captureBounds;
  if (modeled) s = p->modeled.stats(now);
  if (!s.valid) return 0;
  using Vrr13::PresentationTimeKind;
  const bool matched = s.displayKind != PresentationTimeKind::Unavailable;
  uint32_t endpoint = M7_CAPTURE_SUBMIT;
  if (s.displayKind == PresentationTimeKind::DisplayEvent)
    endpoint = modeled ? M7_CAPTURE_MODELED_RENDER : M7_CAPTURE_DISPLAY;
  else if (modeled) endpoint = matched ? M7_CAPTURE_MODELED_PRESENT : M7_CAPTURE_MODELED_SUBMIT;
  else if (matched) endpoint = p->dxgiWindow ? M7_CAPTURE_PRESENT_WINDOW :
                               p->captureBounds ? M7_CAPTURE_BOUNDED_REFRESH : M7_CAPTURE_REFRESH_ESTIMATE;
  *out = {s.medianUs,s.p95Us,s.uncertaintyUs,s.eligible,s.displayed,endpoint,out->dxgi_queue_us_plus_one};
  if (!window || !interval.valid || modeled) return 0;
  *window = {interval.medianLowUs, interval.medianHighUs, interval.p95LowUs, interval.p95HighUs};
  return 1;
}
void ml_pace_capture_stats(Policy *p, uint64_t now, M7CaptureStats *out) {
  ml_pace_capture_stats_with_window(p, now, out, nullptr);
}
void ml_pace_feedback(Policy *p, uint64_t id, uint64_t qpc,
                      uint32_t presentRefresh, uint32_t syncRefresh,
                      uint64_t now) {
  Vrr13::PresentationObservation o{};
  o.dxgi = o.sampleValid = true;
  o.timeKind = Vrr13::PresentationTimeKind::RefreshReference;
  o.sampleId = id;
  o.sampleTime = qpc;
  o.presentRefresh = presentRefresh;
  o.syncRefresh = syncRefresh;
  o.observed = now;
  Overlay::TimingGraphInput g{};
  g.backend = 2; g.refreshReportedId = id; g.refreshValid = true;
  g.refreshPresentSequence = presentRefresh; g.refreshSyncSequence = syncRefresh;
  g.refreshTimeUs = qpc; g.refreshObservedUs = now;
  p->history.record(g);
  p->controller.notePresentation(o);
  if (!p->fixedDxgiHz && !p->dxgiWindow) return;
  if (!qpc || qpc > now) return;
  // Bound either DXGI estimate by its own submit/observation window.
  uint64_t radius = 0;
  const uint64_t estimate = p->dxgiWindow ? p->dxgiRefresh.matchWindow(id,now,radius) :
      p->dxgiRefresh.match(id,qpc,presentRefresh,syncRefresh,now,p->fixedDxgiHz,radius);
  if (estimate && p->point.backend == 2) {
    g.displayId = id; g.displayUs = estimate; g.displayValid = true;
    if (p->previousHost) p->latency.record(g,0,0,0,radius+1,Vrr13::PresentationTimeKind::DisplayEstimate);
    if (p->captureBounds) p->modeled.record(g,0,0,0,radius+1,Vrr13::PresentationTimeKind::DisplayEstimate);
  }
}
void ml_pace_repaint_stats(Policy *p, M7RepaintStats *out) {
  if (!p->scheduledVrr) return;
  const auto i = p->controller.intervalStats();
  *out = {i.repaint.submitted, i.repaint.reconstructed, 0, 0};
  if (p->ordinary) {
    // Compare like clocks. There is no observed display for the
    // counterfactual ordinary plan, so estimate the gain at handoff.
    const auto& assisted = p->observer.handoffs;
    const auto& ordinary = p->ordinary->observer.handoffs;
    const auto now = std::max(assisted.last,ordinary.last);
    const auto a = assisted.votesAt(now,p->scoreWindow());
    const auto b = ordinary.votesAt(now,p->scoreWindow());
    if (a.eligible && b.eligible) {
      out->gain_ppm = int32_t(std::llround(1e6*(m7_loss_fraction(b.severity)-m7_loss_fraction(a.severity))));
      out->score_valid = 2;
    }
  } else if (i.pairs) {
    out->gain_ppm = int32_t(std::llround(1e6 * i.repaint.savedPairs / i.pairs));
    out->score_valid = 1;
  }
}
uint64_t ml_pace_timed_slot(Policy *p) {
  if (!p->scheduledVrr || !p->havePlan || !p->plan.usedRtpTimestamp) return 0;
  const auto &d = p->plan;
  // Keep this identical to the reference captured in intervalIntendedUs.
  const auto slot = int64_t(d.sourceTimeUs) + d.cadenceSmoothingUs;
  return slot > 0 ? uint64_t(slot) : 0;
}
uint64_t ml_pace_intended_interval(Policy *p) {
  return p->intendedInterval;
}
int ml_pace_score(Policy *p, uint64_t now, M7PacingScore *out) {
  *out = {};
  if (!p->adaptive || !p->havePlan) return 0;
  *out = p->observer.snapshot(now, p->scoreWindow());
  return 1;
}
void ml_pace_snapshot(Policy *p, uint64_t now, M7PolicyStats *out, char *text, size_t size) {
  *out = {};
  const auto i = p->controller.intervalStats();
  const auto& input = i.inputPercentile;
  const auto& d = p->plan;
  DetailedPolicyStats::Snapshot snap{};
  snap.vrr = p->observe_delivery && p->havePlan;
  // Slot pacing has no VRR percentage goal, producer percentile or tolerance
  // knob. Do not display those as if they had bought this standing buffer.
  if (snap.vrr && p->controller.parameters().fixedRefreshSlots == 2) {
    out->active = 1;
    out->applied_us = d.playoutDelayUs; out->requested_us = d.requestedPlayoutDelayUs;
    out->cap_us = d.playoutDelayMaximumUs;
    if (DetailedPolicyStats::fresh(i.present.lastObservedUs,now)) {
      out->present_intervals = i.present.intervals; out->present_hitches = i.present.hitches;
      out->worst_added_us = i.present.worstAddedUs;
    }
    if (p->onePending) {
      out->applied_us = out->requested_us = out->cap_us = 0;
      if (text && size) std::snprintf(text,size,"Fixed refresh: no standing lead requested\n");
      return;
    }
    if (text && size) std::snprintf(text,size,"Fixed-refresh buffer: %.2f ms (automatic)\n",
        d.playoutDelayUs / 1000.0);
    return;
  }
  if (snap.vrr) {
    snap.adaptive = i.inputPercentileEnabled;
    snap.input = input; snap.nowUs = now;
    snap.bufferUs = p->effective.adaptive; snap.smoothingUs = p->effective.extra;
    snap.atLimit = d.playoutCapacityLimited;
    const auto scored = p->observer.snapshot(now, p->scoreWindow());
    snap.score = scored;
    snap.present = i.present;
    // Keep raw coverage amounts in the provider snapshot and graph.
    out->active = 1; out->applied_us = p->point.bufferUs; out->extra_us = p->point.extraDelayUs;
    out->requested_us = d.requestedPlayoutDelayUs; out->cap_us = d.playoutDelayMaximumUs;
    out->target_us = input.targetUs; out->samples = input.samples; out->evidence_valid = input.evidenceValid;
    out->coverage_frames = input.recentEligible; out->coverage_misses = input.recentMissed;
    out->coverage_window_us = input.windowUs;
    out->goal_ppm = p->controller.parameters().playoutOnTimeTargetPerMillion;
    m7_publish_score(out,&snap.score,scored.severity);
    out->tolerance_us = p->scoreTolerance();
    snap.pacing = *out;
    if (DetailedPolicyStats::fresh(i.present.lastObservedUs,now)) {
      out->present_intervals = i.present.intervals; out->present_hitches = i.present.hitches;
      out->worst_added_us = i.present.worstAddedUs;
    }
  }
  if (text && size) std::snprintf(text,size,"%s",DetailedPolicyStats::formatVrr(snap).c_str());
}
void ml_pace_effective_plan(Policy *p, M7PolicyStats *out) {
  if (!p->effective.valid) return;
  out->applied_us = p->effective.adaptive;
  out->extra_us = p->effective.extra;
}
void ml_pace_disjoint(Policy *p) {
  p->effective = {};
  p->observer.disjoint();
  if (p->ordinary) ml_pace_disjoint(p->ordinary.get());
  p->comparison = {};
  p->recoverableAt = 0;
  p->transition = {};
  Overlay::TimingGraphInput g{}; g.refreshDisjoint = true; p->history.record(g);
  if (p->fixedDxgiHz || p->dxgiWindow) {
    p->dxgiRefresh.reset();
    p->latency.clearDisplayEstimates();
    p->modeled.clearDisplayEstimates();
  }
}
unsigned ml_pace_points(Policy *p,uint64_t now,M7GraphFrame *out,unsigned capacity) {
  p->history.copyTo(p->graph,now);
  const auto& pts=p->graph.points;
  size_t n=std::min<size_t>(capacity,pts.size());
  for(size_t k=0;k<n;k++) {
    size_t i=pts.size()-n+k;
    const auto& a=pts[i]; const auto v=Overlay::bufferGraphSample(a);
    auto& b=out[k]; b={}; b.frame=a.submissionId; b.submitted_us=a.submissionUs;
    Overlay::timingGraphInterval(pts,i,Overlay::TimingGraphLane::Target,b.target_interval_us);
    Overlay::timingGraphInterval(pts,i,Overlay::TimingGraphLane::Submit,b.submit_interval_us);
    if (Overlay::timingGraphInterval(pts,i,Overlay::TimingGraphLane::Display,b.display_interval_us))
      b.display_kind=a.displayKind==Overlay::TimingGraphDisplayKind::ConfirmedRefresh ? 2 : 1;
    b.buffer_us=a.bufferUs; b.target_us=a.inputTargetUs; b.extra_us=a.extraDelayUs;
    b.network_offset_us=int64_t(v.networkUs); b.decode_offset_us=int64_t(v.decoderReadyUs);
    b.producer_offset_us=int64_t(v.producerUs);
    b.valid=(v.networkValid?1U:0U)|(v.readyValid?2U:0U)|(v.producerValid?4U:0U)|(a.inputTargetValid?8U:0U);
  }
  return unsigned(n);
}
const void *ml_pace_capture_graph(Policy *p,uint64_t now) {
  // Only the owner captures, and only when the HUD worker is idle. The
  // immutable picture stays separate from both live history and SDK reads.
  auto& view = p->hudGraph.snapshot;
  p->history.copyTo(view,now);
  const auto interval = p->controller.intervalStats();
  view.intervalPolicy = p->adaptive && p->havePlan;
  view.nowUs = now;
  if (view.intervalPolicy) {
    const auto scored = p->observer.snapshot(now, p->scoreWindow());
    view.score = scored;
    view.pacing = {};
    view.pacing.goal_ppm = p->controller.parameters().playoutOnTimeTargetPerMillion;
    m7_publish_score(&view.pacing,&view.score,scored.severity);
    view.pacing.tolerance_us = p->scoreTolerance();
    view.present = interval.present;
  }
  return &p->hudGraph;
}
int ml_pace_draw_graph(const void *snapshot,const M7GraphCanvas *canvas) {
  const auto& picture = *static_cast<const HudPicture *>(snapshot);
  return drawTimingGraph(picture.snapshot, *canvas, picture.stroke);
}
}
