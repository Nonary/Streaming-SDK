// M7 integration tests through the real video-pacing/1 provider. The M6 worker tests remain a separate gate.
// All deadlines and feedback in this file live on the same virtual clock.
#include "../pacing_provider.h"
#include "score_reference.h"
#include <SDL3/SDL_loadso.h>
#include <SDL3/SDL_error.h>
#include "../presentation_timing.h"
#include "../qt-vrr/app/settings/vrrtimingoptions.h"

#include <algorithm>
#include <array>
#include <cassert>
#include <cmath>
#include <cstdio>
#include <cstdint>
#include <deque>
#include <memory>
#include <random>

namespace {
using Us = uint64_t;
constexpr Us Second = 1000000;
constexpr Us Origin = 10000000;
unsigned failures;
const M7PacingV1* api;
using Session = std::unique_ptr<Policy, void (*)(Policy*)>;

struct Fixture {
    const unsigned fps, hz;
    const VrrTimingOptions options;
    const bool smooth;
    Session policy{nullptr, api->close};
    HandoffReference referenceScore;
    PresentationTiming presentation{};
    M7PolicyStats stats{};
    struct Event { Us id, shown, target, intended; };
    std::deque<Event> events;
    // Independent oracle, not controller statistics. Match the display
    // callback sequence and expire by time even on a short custom window.
    HandoffReference measured;
    void display(Us frame, Us flip, Us now, Us intended) {
        api->displayed(policy.get(), frame, flip, now);
        measured.record(flip,intended,options.toleranceUs,Second*options.historySeconds);
    }
    void verifyScore(unsigned source) {
        measured.expire(submitted,Second*options.historySeconds);
        M7PacingScore score{};
        assert(m7_pacing_score(api,policy.get(),submitted,&score));
        check(score.display && !score.unavoidable && score.eligible==measured.pairs.size() &&
              score.failed==measured.misses && !measured.pairs.empty() &&
              stats.quality_ppm == measured.ppm(),
              "matched flip tally",source);
    }
    Us id = 0, available = 0, latestArrival = 0, submitted = 0;
    Us accepted = 0, shown = 0, target = 0, held = 0, previousShown = 0;
    Us latestDrop = 0, largestDrop = 0, lastAboveFloor = 0;
    unsigned skipped = 0, oversized = 0, spacingErrors = 0;
    Fixture(unsigned requested, unsigned display, VrrTimingOptions timing, bool judder)
        : fps(requested), hz(display), options(timing), smooth(judder) {
        int32_t settings[]{1, timing.bufferPerMille, timing.targetHundredths, timing.historySeconds,
                           timing.toleranceUs, judder};
        policy.reset(api->open(fps, hz, 1, 1, 1, 0, settings));
        assert(policy);
        presentation.fixed.period_us = Second / hz;
    }

    void step(Us at, Us jitter, bool guarded, Us forceLate = 0, bool lost = false) {
        // Serial delivery, decode and preparation. A later requested deadline
        // may hold up the following decode. Sender time is unaffected.
        const Us slot = at + Origin;
        latestArrival = std::max(latestArrival + 1, slot + 1100 + jitter);
        const Us start = std::max(latestArrival + 50, available);
        const Us decoded = start + 800;
        const Us ready = decoded + 220;
        while (!events.empty() && events.front().shown <= decoded) {
            const auto e = events.front();
            events.pop_front();
            display(e.id,e.shown,decoded,e.intended);
            presentation.last_flip = e.shown;
        }
        ++id;
        M7FrameMeta frame{{uint32_t(id), uint32_t(0xffff0000ULL + (at * 9 + 50) / 100), 1, 0},
                          slot + 800, latestArrival, start, uint32_t(lost), 0, 0};
        int latch = 0;
        target = api->plan(policy.get(), &frame, decoded, decoded + 10, &latch);
        assert(target >= decoded + 10);
        api->prepared(policy.get(), decoded, ready);
        m7_vrr_observe_source(&presentation.source, frame.tags);
        // Test both immediate enqueue and an already qualified early-flip guard.
        presentation.early_flips = guarded ? M7_EARLY_FLIPS : 0;
        held = m7_vrr_wait_us(&presentation, target, ready, Second / fps, start - latestArrival);
        // Queued time is part of the absolute target. Never hold past it, and
        // never beyond the queue horizon, however slow the source is.
        assert(ready + held <= std::max(ready, target) && held <= M7_VRR_QUEUE_HORIZON_US);
        if (!guarded) assert(held == 0);
        if (target > ready + 40000) ++oversized;
        submitted = forceLate ? std::max(ready, target) + forceLate : ready + held + 10;
        const Us last = accepted;
        accepted = std::max(submitted, target);
        if (last && accepted < last + Second / hz) ++spacingErrors;
        api->commit(policy.get(), id, submitted, 1, latch, target);
        referenceScore.record(accepted,api->intended_interval(policy.get()),options.toleranceUs);
        available = submitted + 120;
        previousShown = shown;
        shown = std::max({target, submitted + 150, shown + Second / hz});
        events.push_back({id, shown, target, api->intended_interval(policy.get())});
        if (events.size() > 5) ++skipped;
        const auto previous = stats.applied_us;
        api->snapshot(policy.get(), submitted, &stats, nullptr, 0);
        assert(stats.active && stats.applied_us <= stats.cap_us);
        assert(stats.tolerance_us == Us(options.toleranceUs));
        assert(stats.goal_ppm == Us(options.targetHundredths) * 100);
        latestDrop = previous - std::min(previous, stats.applied_us);
        largestDrop = std::max(largestDrop, latestDrop);
        if (stats.applied_us > 250) lastAboveFloor = at;
    }
    void check(bool ok, const char* what, unsigned source) const {
        if (ok) return;
        ++failures;
        std::fprintf(stderr, "FAIL %s  source=%u requested=%u Hz=%u judder=%d goal=%d T=%d "
                     "last-high=%.3fs max-drop=%llu buffer=%llu score=%.4f%% horizon=%u slots=%u spacing=%u\n",
                     what, source, fps, hz, smooth, options.targetHundredths, options.toleranceUs,
                     double(lastAboveFloor)/Second, (unsigned long long)largestDrop,
                     (unsigned long long)stats.applied_us, stats.quality_ppm/10000.,
                     oversized, skipped, spacingErrors);
    }
};

void clean(unsigned source, unsigned hz, const VrrTimingOptions& options, bool smooth) {
    Fixture f(std::max(source, hz - 4), hz, options, smooth);
    std::mt19937 rng(17 + source);
    for (Us i = 1; i <= 28 * source; ++i) {
        const Us at = (i * Second + source / 2) / source;
        f.step(at, rng() % std::min(options.toleranceUs, 400), true);
    }
    f.check(!f.oversized && !f.spacingErrors && !f.skipped, "admission", source);
    f.check(f.stats.evaluated_us > 9000000, "missing score coverage", source);
    f.check(f.lastAboveFloor <= 20 * Second, "clean release deadline", source);
    f.check(f.largestDrop <= Us(options.toleranceUs), "voluntary movement", source);
    f.verifyScore(source);
    f.check(f.referenceScore.ppm() >= f.stats.goal_ppm, "clean handoff cost", source);
}

void late(unsigned source, bool smooth) {
    Fixture f(116, 120, {1000,9950,120,500}, smooth);
    const Us period = Second / source;
    Us minGap = period, excess = 0, peak = 0;
    for (Us i=1; i<=40*source; ++i) {
        const bool oversleep = i == 30*source;
        f.step((i*Second + source/2)/source, 0, false, oversleep ? 3000 : 0);
        if (i > 30*source && i <= 31*source) {
            const auto gap = f.shown - f.previousShown;
            minGap = std::min(minGap, gap);
            excess += period - std::min(period, gap);
            peak = std::max(peak, f.stats.extra_us);
        }
    }
    f.check(!f.oversized && !f.spacingErrors && !f.skipped, "late admission", source);
    f.check(minGap + 500 + 20 >= period, "compressed successor", source);
    f.check(excess >= 2800 && peak <= 3000, "phase did not drain", source);
    f.check(f.stats.applied_us == 0 && f.stats.extra_us <= 20, "late enqueue bought delay", source);
}

// A drop in producer work can put a regular, consecutive RTP slot far
// ahead of the new arrival time. Check both sides of queue admission.
// A genuinely stale unbuffered timestamp must still reach the reset guard.
void checkQueue(unsigned source, Us delay, bool smooth, bool guarded, bool stale) {
    Fixture f(116, 120, {1000,9950,120,500}, smooth);
    Us paid = 0, minGap = Second / source;
    for (Us i = 1; i <= 36 * source; ++i) {
        const auto tail = i % 9 == 2 ? (Second / source) * 4 / 10 : 0;
        const auto before = f.accepted;
        if (i == 12 * source) paid = f.stats.applied_us;
        f.step((i * Second + source / 2) / source, i <= 12 * source ? delay + tail : 0, guarded);
        if (i > 12 * source) minGap = std::min(minGap, f.accepted - before);
        if (f.oversized) break; // The real renderer would reset here.
    }
    f.check(paid + delay > 40000, "queue test never reached pressure", source);
    f.check(bool(f.oversized) == stale, "wrong queue admission", source);
    if (stale) return;
    f.check(!f.skipped && !f.spacingErrors, "queue spacing", source);
    f.check(minGap + paid >= Second / source, "advanced past reserve", source);
    f.check(f.stats.applied_us <= 250 && f.stats.evaluated_us >= 28 * Second, "queue release", source);
}

// A regular delay every eleven frames arrives just before a timed CPU
// deadline. The modeled GPU still needs time to finish the upload. Price
// this separately from the panel's much shorter interval headroom.
void checkUpload(unsigned source, unsigned hz) {
    Fixture f(hz - 4, hz, {1000,9950,120,500}, true);
    const Us refresh = Second / hz;
    const Us upload = std::min<Us>(1390, refresh / 6);
    const Us overhead = std::min<Us>(780, refresh / 10);
    const Us wake = std::min<Us>(280, refresh / 30);
    Us late = 0, tested = 0, lastFlip = 0, next = 0;
    for (Us i = 0; i < 90 * source; ++i) {
        const Us delta = std::min<Us>(1600, 140000 / source);
        const Us at = ((i + 1) * Second + source / 2) / source - (i % 2 ? 0 : delta);
        const Us slot = Origin + at;
        const Us jitter = i % 11 == 1 ? std::min<Us>(5200, refresh * 68 / 100) :
            i % 3 == 1 ? std::min<Us>(2200, refresh / 4) : 0;
        const Us arrival = slot + refresh / 3 + jitter;
        const Us start = std::max(arrival + 100, next);
        const Us decoded = start + refresh / 3, ready = decoded + 300;
        while (!f.events.empty() && f.events.front().shown <= decoded) {
            auto e = f.events.front();
            f.events.pop_front();
            f.display(e.id,e.shown,decoded,e.intended);
        }
        M7FrameMeta meta{{uint32_t(i), uint32_t(0xffff0000ULL + (at * 9 + 50) / 100), 1, 0},
                         slot, arrival, start, 0, 0, 0};
        int latch = 0;
        const auto target = api->plan(f.policy.get(), &meta, decoded, decoded + 25, &latch);
        assert(target <= ready + 40000);
        api->prepared(f.policy.get(), decoded, ready);
        m7_vrr_observe_source(&f.presentation.source, meta.tags);
        f.presentation.early_flips = M7_EARLY_FLIPS;
        f.presentation.last_flip = lastFlip && lastFlip <= ready ? lastFlip : ready - 1000;
        const auto wait = m7_vrr_wait_us(&f.presentation, target, ready, Second / f.fps, start - arrival);
        const auto submitted = ready + (wait ? wait + wake : 10);
        api->commit(f.policy.get(), i + 1, submitted, 1, 0, target);
        next = submitted + overhead;
        lastFlip = std::max({target, submitted + upload, lastFlip + refresh});
        f.events.push_back({i + 1, lastFlip, target, api->intended_interval(f.policy.get())});
        if (at > 20 * Second) {
            ++tested;
            late += lastFlip > target + f.options.toleranceUs;
        }
    }
    api->snapshot(f.policy.get(), next, &f.stats, nullptr, 0);
    std::printf("Upload at %u/%u Hz, >T late %llu/%llu, reserve %llu us\n", source, hz,
                (unsigned long long)late, (unsigned long long)tested, (unsigned long long)f.stats.applied_us);
    f.check(tested >= 69 * source && late * 200 <= tested, "insufficient upload lead", source);
    f.check(f.stats.applied_us < refresh, "retained full refresh", source);
}

enum class FlipTiming { Scheduled, Early, EarlyVariableUpload };

// Judge visible spacing separately from the interval score. A 420 us
// error can swing a 116 FPS stream by several Hz while still inside T.
void checkNearRefresh(bool smooth, VrrTimingOptions options, Us reportDelay, FlipTiming path, unsigned seed = 214) {
    constexpr unsigned fps = 116, warm = 30 * fps, stop = warm + 23 * fps;
    constexpr Us period = Second / 120;
    const bool early = path != FlipTiming::Scheduled;
    const Us spread = path == FlipTiming::Early ? 50 : 250;
    Fixture f(fps, 120, options, smooth);
    std::mt19937 rng(seed);
    Us previousGap = 0, minGap = Second, maxGap = 0, jerk = 0, peak = 0, tail = 0;
    Us reference = 0, previousReferenceGap = 0, referenceJerk = 0;
    unsigned intervals = 0, fast = 0, slow = 0, referenceFast = 0;
    for (unsigned i = 0; i < stop + 2 * fps; ++i) {
        const bool noisy = i >= warm && i < stop;
        const Us at = Us(i) * Second / fps + (noisy && i % 2 ? 420 : 0);
        const Us slot = Origin + at;
        const Us arrival = slot + 3000 + (noisy ? rng() % 250 : (i * 137) % 300);
        const Us wake = noisy ? rng() % 550 : 280;
        const Us upload = noisy ? 1390 - spread/2 + rng() % spread : 1390;
        const Us start = std::max(f.available, arrival + 100);
        const Us decoded = start + 3900, ready = decoded + 300;
        while (!f.events.empty() && f.events.front().shown + reportDelay <= decoded) {
            const auto e = f.events.front();
            f.events.pop_front();
            f.display(e.id,e.shown,decoded,e.intended);
            const bool matched = m7_fixed_match(&f.presentation.fixed, e.id, e.id, e.shown, decoded);
            assert(matched);
            m7_vrr_observe_flip(&f.presentation, e.target, e.shown);
            f.presentation.last_flip = e.shown;
        }
        M7FrameMeta meta{{i, uint32_t(0xffff0000ULL + (at * 9 + 50) / 100), 1, 0},
                         slot, arrival, start, 0, 0, 0};
        int latch = 0;
        const Us target = api->plan(f.policy.get(), &meta, decoded, decoded + 25, &latch);
        assert(target >= decoded + 25 && target <= ready + M7_VRR_QUEUE_HORIZON_US);
        api->prepared(f.policy.get(), decoded, ready);
        m7_vrr_observe_source(&f.presentation.source, meta.tags);
        const Us wait = m7_vrr_wait_us(&f.presentation, target, ready, Second / fps, start - arrival);
        const Us fine = m7_vrr_fine_wait_us(&f.presentation, target, wait);
        // Buffer setup precedes the wait. The timer runs only for the
        // remaining coarse part, and its overshoot consumes the fine window.
        const Us setup = 3 + i * 137 % 28;
        const Us overrun = wait > setup + fine && wake > fine ? wake - fine : 0;
        const Us submitted = ready + std::max(wait, setup) + overrun;
        api->commit(f.policy.get(), i + 1, submitted, 1, latch, target);
        f.referenceScore.record(std::max(submitted,target),api->intended_interval(f.policy.get()),options.toleranceUs);
        m7_fixed_submit(&f.presentation.fixed, i + 1, i + 1, decoded, submitted, 0);
        f.presentation.last_submit = submitted;
        f.submitted = submitted;
        f.available = submitted + 780;
        // An independently flipping surface may ignore the target and
        // expose a compressed enqueue directly on the panel.
        const Us flip = std::max({early ? 0 : target, submitted + upload, f.shown + period});
        f.events.push_back({i + 1, flip, target, api->intended_interval(f.policy.get())});
        api->snapshot(f.policy.get(), submitted, &f.stats, nullptr, 0);
        assert(f.stats.active && f.stats.applied_us <= f.stats.cap_us && f.events.size() <= 3);
        const Us gap = flip - f.shown;
        // Even perfectly periodic enqueues can cross 117.5 Hz if the OS
        // ignores the target and the next upload takes 110 us less.
        const Us ideal = Origin + Us(i) * Second / fps + upload;
        const Us referenceGap = ideal - reference;
        if (noisy) peak = std::max(peak, flip - slot);
        if (noisy && i >= warm + fps) {
            ++intervals;
            minGap = std::min(minGap, gap);
            maxGap = std::max(maxGap, gap);
            fast += gap * 235 <= 2 * Second; // rounds to at least 118 Hz
            slow += gap * 221 > 2 * Second;  // rounds to at most 110 Hz
            jerk += std::max(gap, previousGap) - std::min(gap, previousGap);
            referenceFast += referenceGap * 235 <= 2 * Second;
            referenceJerk += std::max(referenceGap, previousReferenceGap) - std::min(referenceGap, previousReferenceGap);
        }
        if (i >= stop + fps) tail = std::max(tail, flip - slot);
        reference = ideal;
        previousReferenceGap = referenceGap;
        previousGap = gap;
        f.shown = flip;
    }
    std::printf("116/120 noise, judder %d buffer %d tolerance %d delay %u early %d upload spread %u: %u/%u slow/fast in %u, "
                "%.2f-%.2f Hz, mean gap change %.1f us, peak/tail %u/%u us, score %.3f%%, seed %u\n",
                smooth, options.bufferPerMille, options.toleranceUs, unsigned(reportDelay), early, unsigned(spread), slow, fast, intervals,
                double(Second)/maxGap, double(Second)/minGap, double(jerk)/intervals,
                unsigned(peak), unsigned(tail), f.stats.quality_ppm/10000., seed);
    if (path == FlipTiming::EarlyVariableUpload) {
        // Compare the same GPU costs at exactly 116 submissions per second.
        f.check(!slow && fast * 100 <= referenceFast * 105 && jerk * 100 <= referenceJerk * 105,
                "early flips amplified upload jitter", fps);
    } else {
        f.check(!slow && !fast && jerk <= 100 * intervals, "small-error oscillation", fps);
    }
    f.check(bool(f.presentation.early_after_hold) == early, "early handoff detection", fps);
    f.check(peak <= 10000 && tail <= 9500, "small errors retained delay", fps);
    f.verifyScore(fps);
    // A perfectly uniform output differs from this sender by 420 us for
    // 23 of 55 seconds. A tight score band counts that deliberate change.
    // Require the normal goal at 500 us and stay within 0.1 percentage
    // point of uniform output for the two tighter bands.
    const auto referenceLoss = std::max(0, 420 - options.toleranceUs) * fps * 23 / 55;
    const auto minimumScore = referenceLoss ? 1000000 - referenceLoss - 1000 : f.stats.goal_ppm;
    f.check(f.stats.tolerance_us == Us(options.toleranceUs) && f.stats.evaluated_us >= 50 * Second &&
            f.referenceScore.ppm() >= minimumScore,
            "small-error score", fps);
}

enum class Path { Composition, Guarded, Tearing };
enum class Input { Steady, Alternating, Late };

// Exercise lower source rates within a near-refresh request and a 120 Hz
// guarded or unsynchronized DXGI session. The 1.5 ms alternating offset
// describes the source. Only the separate 4.8 ms delay is delivery jitter.
void cadence(unsigned source, Path path, bool smooth, Input input) {
    const bool composition = path == Path::Composition;
    const bool sync = path != Path::Tearing;
    const int32_t settings[]{1, 1000, 9950, 120, 500, smooth};
    Session policy(api->open(composition ? 116 : 120, 120, 1, composition, sync, 0, settings), api->close);
    assert(policy);
    HandoffReference handoffs;
    M7PolicyStats stats{};
    Us previousSubmit = 0, slot = 100 * Second, startReserve = 0, previousReserve = 0;
    Us largestDrop = 0;
    for (Us i = 1; i <= 75 * source; ++i) {
        slot += Second / source;
        const Us at = slot + (input != Input::Steady && i % 2 ? 1500 : 0);
        const Us jitter = input == Input::Late && i % 11 == 1 ? 4800 : i % 4 == 0 ? 200 : 0;
        const Us arrival = at + 2000 + jitter;
        const Us start = std::max(arrival + 100, previousSubmit + 300);
        const Us decoded = start + 1500, ready = decoded + 200;
        M7FrameMeta frame{{uint32_t(i), uint32_t(at * 9 / 100), 1, 0},
                          arrival - 1000, arrival, start, 0, 0, 0};
        int latch = 0;
        const Us target = api->plan(policy.get(), &frame, decoded, decoded + 12, &latch);
        api->prepared(policy.get(), decoded, ready);
        assert(target <= ready + 40000);
        const Us lead = composition ? m7_vrr_submission_lead_us(Second / 120) : 0;
        previousSubmit = std::max(ready, target - std::min(target, lead)) + 10;
        api->commit(policy.get(), i, previousSubmit, 1, !composition && sync, composition ? target : 0);
        handoffs.record(composition ? std::max(target,previousSubmit) : previousSubmit,api->intended_interval(policy.get()),500);
        api->snapshot(policy.get(), previousSubmit, &stats, nullptr, 0);
        assert(stats.active && stats.applied_us <= stats.cap_us);
        if (i == 1) startReserve = stats.applied_us;
        largestDrop = std::max(largestDrop, previousReserve - std::min(previousReserve, stats.applied_us));
        previousReserve = stats.applied_us;
    }
    const bool floorLimited = composition && source > 100 && input != Input::Steady;
    const bool held = input == Input::Late ? stats.applied_us >= 3500 :
        stats.applied_us <= (floorLimited ? 2000u : 250u);
    // Verify the headline against every adjacent handoff gap change.
    M7PacingScore score{};
    assert(m7_pacing_score(api,policy.get(),previousSubmit,&score));
    assert(score.eligible==handoffs.pairs.size() && score.failed==handoffs.misses && !score.unavoidable && !score.display);
    assert(stats.quality_ppm == handoffs.ppm());
    // The score still charges gaps the display cannot physically realize.
    const bool scored = floorLimited ? handoffs.ppm() >= 850000 &&
        (source < 116 || handoffs.ppm() < stats.goal_ppm) : handoffs.ppm() >= 990000;
    if (!held || !scored || largestDrop > 500 || stats.evaluated_us < 50 * Second) {
        ++failures;
        std::fprintf(stderr, "FAIL cadence path=%d input=%d source=%u judder=%d "
                     "start=%llu final=%llu drop=%llu score=%.4f%% coverage=%.2fs\n",
                     int(path), int(input), source, smooth, (unsigned long long)startReserve,
                     (unsigned long long)stats.applied_us, (unsigned long long)largestDrop,
                     stats.quality_ppm / 10000., stats.evaluated_us / double(Second));
    }
}

// A long clean history can conceal a sudden increase in delivery cost.
// Move from a steady 46 FPS to an alternating 88 FPS cadence, then
// measure how quickly the reserve responds to repeated delivery jitter.
void checkTransition(Path path, bool smooth) {
    const bool scheduled = path == Path::Composition;
    const bool sync = path != Path::Tearing;
    const int32_t settings[]{1, 4000, 9999, 300, 200, smooth};
    Session p(api->open(scheduled ? 116 : 120, 120, 1, scheduled, sync,
                        M7_ACCEPTS_DXGI_PRESENT_WINDOW | M7_ACCEPTS_CAPTURE_BOUNDS, settings), api->close);
    assert(p);
    std::mt19937 rng(811359);
    M7PolicyStats stats{};
    Us slot = 100 * Second, next = 0, clean = 0, before = 0, recovered = 0, samples = 0;
    HandoffReference recovery;
    for (Us i = 1; i <= 60 * 46 + 35 * 88; ++i) {
        const bool pressure = i > 60 * 46;
        slot += Second / (pressure ? 88 : 46);
        const Us at = slot + (pressure && i % 2 ? 1400 : 0);
        const Us jitter = pressure ? (i % 19 == 1 ? 5700 : rng() % 1388) : rng() % 120;
        const Us arrival = at + 2500 + jitter;
        const Us start = std::max(next, arrival + 80);
        const Us decoded = start + 2499, ready = decoded + 250;
        M7FrameMeta frame{{uint32_t(i), uint32_t((at * 9 + 50) / 100), 1, 0}, at, arrival, start, 0, 0, 0};
        int latch = 0;
        const Us target = api->plan(p.get(), &frame, decoded, decoded + 10, &latch);
        assert(target <= ready + M7_VRR_QUEUE_HORIZON_US);
        api->prepared(p.get(), decoded, ready);
        const auto lead = scheduled ? m7_vrr_submission_lead_us(Second / 120) : 0;
        const auto submitted = std::max(ready, target - std::min(target, lead)) + 30 + (i * 23) % 65;
        api->commit(p.get(), i, submitted, 1, !scheduled && sync, scheduled ? target : 0);
        recovery.record(scheduled ? std::max(target,submitted) : submitted,api->intended_interval(p.get()),settings[4]);
        next = submitted + 450;
        api->snapshot(p.get(), submitted, &stats, nullptr, 0);
        assert(stats.active && stats.applied_us <= stats.cap_us);
        if (!pressure) clean = stats.applied_us;
        if (pressure && i > 60 * 46 + 10 * 88) {
            ++samples;
            if (stats.applied_us >= 5000) ++recovered;
        }
        if (i == 60 * 46 + 1) before = stats.applied_us;
    }
    std::printf("Pressure path=%d smooth=%d clean=%llu first=%llu protected=%llu/%llu score=%.4f%%\n",
                int(path), smooth, (unsigned long long)clean, (unsigned long long)before,
                (unsigned long long)recovered, (unsigned long long)samples, stats.quality_ppm / 10000.);
    if (clean > 250 || before > clean + 200 || recovered * 10 < 9 * samples ||
            stats.quality_ppm != recovery.ppm() || recovery.ppm() < 998000 || stats.evaluated_us < 50 * Second) {
        ++failures;
        std::fputs("FAIL recovery from clean delivery\n", stderr);
    }
}

// GPU queries describe a retired slot. Compare the same CPU schedule with
// constant work, one spike and recurring spikes. No synthetic fence waits.
void checkServiceRecovery() {
    assert(m7_pacing_has_recovery(api));
    auto old = *api;
    old.size = offsetof(M7PacingV1, gpu_service);
    assert(m7_pacing_compatible(&old) && m7_pacing_has_proposal(&old) && !m7_pacing_has_recovery(&old));
    for (int mode : {0, 1, 2}) {
        Fixture f(116, 120, VrrTimingOptions::preset(1), false);
        auto p = f.policy.get();
        assert(!api->queue_horizon(p, Origin));
        for (unsigned i = 1; i <= 116 * 60; ++i) {
            const Us at = i * Second / 116;
            const bool spike = mode == 2 ? i % 58 == 0 : mode == 1 && i == 116;
            api->gpu_service(p, 1000, spike ? 3500 : 500, Origin + at);
            f.step(at, 0, false);
        }
        auto horizon = api->queue_horizon(p, f.submitted);
        assert(horizon >= 2 * (Second / 116) && horizon <= 25000);
        assert(!api->queue_horizon(p, f.submitted + 250000));
        assert(mode == 2 ? f.stats.applied_us >= 3000 : f.stats.applied_us < 3000);
        for (unsigned j = 1; j <= 4; ++j) {
            const Us at = (116 * 60 + j) * Second / 116;
            api->gpu_service(p, 6000, 4000, Origin + at);
            f.step(at, 0, false);
            assert(bool(api->queue_horizon(p, f.submitted)) == (j < 4));
        }
        f.step((116 * 60 + 5) * Second / 116, 0, false);
        api->disjoint(p);
        assert(!api->queue_horizon(p, f.submitted));
        api->reset(p);
        assert(!api->queue_horizon(p, f.submitted));
    }
}

} // namespace

int main(int argc, char** argv) {
    if (argc != 2) return 2;
    auto module = SDL_LoadObject(argv[1]);
    if (!module) {
        std::fprintf(stderr, "%s\n", SDL_GetError());
        return 2;
    }
    const auto query = reinterpret_cast<M7GetPacingV1>(SDL_LoadFunction(module, "m7_get_pacing_v1"));
    if (!query || !m7_pacing_compatible(api = query())) {
        std::fputs("Incompatible video-pacing/1 provider\n", stderr);
        SDL_UnloadObject(module);
        return 2;
    }
    checkServiceRecovery();
    unsigned cases = 0;
    struct Pair { unsigned rate, refresh; };
    constexpr Pair rates[] = {{15,60},{24,60},{30,60},{40,60},{50,60},{58,60},
        {60,90},{72,90},{86,90},{60,120},{90,120},{100,120},{110,120},
        {116,120},{119,120},{120,120},{138,144},{162,165},{180,240},
        {225,240},{236,240},{300,360},{355,360}};
    // This delivery sequence exposes short enqueue leads while the
    // previous display result is still in flight on a tight score band.
    for (const auto options : {VrrTimingOptions{1000,9950,120,250}, VrrTimingOptions::preset(0)})
        checkNearRefresh(true, options, 8000, FlipTiming::EarlyVariableUpload, 1);
    for (bool smooth : {false,true}) {
        for (const auto options : {VrrTimingOptions{500,9900,60,500}, VrrTimingOptions{1000,9950,120,500},
                                   VrrTimingOptions{1000,9950,120,250}, VrrTimingOptions::preset(0)})
            for (Us delay : {0, 8000})
                for (auto path : {FlipTiming::Scheduled, FlipTiming::Early, FlipTiming::EarlyVariableUpload})
                    checkNearRefresh(smooth, options, delay, path);
        for (const auto p : rates) {
            for (int preset : {0,1,2}) clean(p.rate,p.refresh,VrrTimingOptions::preset(preset),smooth);
            clean(p.rate,p.refresh,{250,9750,10,750},smooth);
        }
        for (unsigned source : {24u,30u,60u,72u}) late(source,smooth);
        for (bool guarded : {false, true}) {
            checkQueue(15, 20000, smooth, guarded, false);
            checkQueue(24, 30000, smooth, guarded, false);
            checkQueue(30, 32000, smooth, guarded, false);
            checkQueue(15, 45000, smooth, guarded, true);
        }
    }
    for (auto path : {Path::Composition, Path::Guarded, Path::Tearing})
        for (bool smooth : {false,true}) checkTransition(path, smooth);
    checkUpload(115, 120);
    checkUpload(138, 144);
    for (auto path : {Path::Composition, Path::Guarded, Path::Tearing})
        for (auto input : {Input::Steady, Input::Alternating, Input::Late})
            for (bool smooth : {false, true})
                for (unsigned rate : {24u,30u,45u,60u,85u,100u,110u,116u,119u,120u}) {
                    // Requests at refresh select guarded DXGI.
                    if (path == Path::Composition && rate == 120) continue;
                    cadence(rate, path, smooth, input);
                    ++cases;
                }
    SDL_UnloadObject(module);
    std::printf("M7 provider: %zu clean starts, 50 near-refresh cases, 8 oversleeps, 16 queue cases, 2 uploads, 6 transitions, %u cadence cases, %u failures\n",
                std::size(rates)*8, cases, failures);
    return failures != 0;
}
