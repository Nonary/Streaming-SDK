// Multi-minute interval-feedback replay. An independent RTP clock floats around
// each band. Delivery is serial (late frames bunch up), decode has service
// cost, and feedback is delivered later by ID. Never reset on rate changes.
#include "../pacing.h"
#include "score_reference.h"
#include "../presentation_timing.h"
#include "../qt-vrr/app/streaming/video/incomingframetiming.h"
#include <algorithm>
#include <array>
#include <cassert>
#include <cmath>
#include <cstdio>
#include <deque>
#include <cstring>
#include <utility>
struct Result { uint64_t valid=0, early=0, peak=0, end=0; };
using Sweep=std::array<Result,9>;
static Sweep sweep(bool impaired, bool smooth) {
    constexpr unsigned rates[]={119,116,100,90,70,90,100,116,119};
    int settings[]={1,1000,9950,10,500,smooth}; // shorter quality history for the recovery test
    auto *p=ml_pace_open(120,120,1,1,1,0,settings); assert(p);
    uint64_t slot=10000000, seq=0,prevArrival=0,available=0,lastFlip=0;
    std::deque<std::pair<uint64_t,uint64_t>> events;
    Sweep result{};
    for (unsigned leg=0;leg<result.size();leg++) {
        auto& r=result[leg]; const auto start=slot;
        // 20 s clean, 50 s impairment, then 80 s clean (beyond goal and release windows).
        while (slot-start < 150000000) {
            const auto age=slot-start;
            const double rate=rates[leg]+.8*std::sin(double(age)/1500000);
            uint64_t delay=0;
            if (impaired && age>=20000000 && age<70000000) {
                delay=seq%239==0 ? 26000 : seq%9<2 ? 6300 : (seq*1009)%1800;
            }
            const auto arrival=std::max(prevArrival+1,slot+delay); prevArrival=arrival;
            const auto submit=std::max(available,arrival+40);
            const auto output=submit+800+seq%300, prep=output+350;
            while(!events.empty() && events.front().second<=output) {
                ml_pace_displayed(p,events.front().first,events.front().second,output);events.pop_front();
            }
            M7FrameMeta f={{uint32_t(seq),uint32_t(0xffff0000ULL+slot*9/100),1,0},arrival-200,arrival,submit,0,0};
            int latch=0; const auto target=ml_pace_plan(p,&f,output,output+10,&latch);
            ml_pace_prepared(p,output+10,prep); available=prep+50;
            ml_pace_commit(p,++seq,available,1,0,target);
            lastFlip=std::max({target,available+100,lastFlip+8333});events.emplace_back(seq,lastFlip);
            M7PolicyStats s{};ml_pace_snapshot(p,available,&s,nullptr,0);
            assert(s.active && s.goal_ppm==995000 && s.applied_us<=s.cap_us);
            if(age<20000000) r.early=s.applied_us;
            else if(age<70000000) r.peak=std::max(r.peak,s.applied_us);
            r.end=s.applied_us; r.valid=std::max(r.valid,s.evaluated_us);
            slot+=uint64_t(std::llround(1000000./rate));
        }
        assert(r.valid>1000000);
        std::printf("%3u FPS %s: pre %5llu, stress peak %5llu, recovered %5llu us\n",rates[leg],impaired?"jitter":"clean ",(unsigned long long)r.early,(unsigned long long)r.peak,(unsigned long long)r.end);
    }
    ml_pace_close(p); return result;
}

// Compare the same 90 kHz cadence score on input, scheduled deadlines and
// modeled flips. The HUD's client interval score measures a different thing:
// faithfully reproducing uneven host intervals can already score 100% there.
static void reduceJudder(bool enabled, uint64_t flipCost) {
    int settings[]={1,1000,9950,120,500,enabled};
    auto *p=ml_pace_open(100,120,1,1,1,0,settings); assert(p);
    IncomingFrameTiming host, deadlines, flips;
    uint64_t previousFlip=0;
    std::deque<std::pair<uint64_t,uint64_t>> events;
    for (uint32_t i=0;i<10000;++i) {
        // Run down the startup buffer, then alternate 10.9/9.1 ms. Start
        // long so the first advance has no slack. Cross RTP wrap in the run.
        const uint64_t ticks=900ULL*i+(i>=7000 && i%2 ? 81 : 0);
        const uint32_t rtp=uint32_t(0xffff0000ULL+ticks);
        const uint64_t arrival=10000000+ticks*100/9, output=arrival+840;
        while (!events.empty() && events.front().second<=output) {
            ml_pace_displayed(p,events.front().first,events.front().second,output);
            events.pop_front();
        }
        M7FrameMeta f={{i,rtp,1,0},arrival-200,arrival,arrival+40,0,0};
        int latch=0;
        const auto target=ml_pace_plan(p,&f,output,output+10,&latch);
        ml_pace_prepared(p,output+10,output+250);
        const auto submitted=output+300;
        ml_pace_commit(p,i+1,submitted,1,0,target);
        assert(target>=output+10);
        previousFlip=std::max({target,submitted+flipCost,previousFlip+8333});
        events.emplace_back(i+1,previousFlip);
        host.observe(i,rtp);
        deadlines.observe(i,uint32_t((target*9+50)/100));
        flips.observe(i,uint32_t((previousFlip*9+50)/100));
        if (i>=7000) {
            M7PolicyStats s{}; ml_pace_snapshot(p,submitted,&s,nullptr,0);
            assert(s.tolerance_us==500 && s.goal_ppm==995000 && s.applied_us==0);
            assert(s.extra_us<=(enabled ? 500u : 0u));
        }
    }
    ml_pace_close(p);
    const auto raw=host.score().value(), planned=deadlines.score().value(), shown=flips.score().value();
    std::printf("Reduce judder %s (+%llu us after submit): host %.2f%%, targets %.2f%%, modeled flips %.2f%%\n",
                enabled?"on":"off",(unsigned long long)flipCost,raw,planned,shown);
    assert(std::abs(raw-96.) < 0.001); // 400 us excess per 10 ms step.
    if (enabled) {
        assert(planned>=99.50);
        // The extra 100 us pushes every alternating gap outside the
        // cadence band. The client score uses the accepted step instead.
        if (flipCost) assert(shown > raw && shown < planned);
        else assert(shown >= 99.50);
    } else assert(std::abs(shown-raw)<0.05 && std::abs(planned-raw)<0.05);
}

// Composition with a 116 FPS request and a slower, varying source. The
// alternating gaps exceed the steady-cadence tolerance even when every
// picture arrives on time. Releasing must still depend on delivery cost.
static void scheduledRecovery(unsigned fps, bool smooth, bool pressure) {
    int settings[]={1,1000,9950,120,500,smooth};
    auto *p=ml_pace_open(116,120,1,1,1,0,settings); assert(p);
    HandoffReference handoffs;
    uint64_t slot=10000000, initial=0;
    M7PolicyStats s{};
    for (unsigned i=0; i<fps*60; ++i) {
        slot+=1000000 / int(fps) + (i%2 ? 1500 : -1500);
        const auto variation=pressure && i%10==1 ? 7000 : i%3==1 ? 2400 : 0;
        const uint64_t arrival=slot+variation+3000, output=arrival+4000, prepared=output+300;
        M7FrameMeta f={{i,uint32_t(slot*9/100),1,0},arrival-3000,arrival,arrival+100,0,0};
        int latch=0;
        const auto target=ml_pace_plan(p,&f,output,output+25,&latch);
        ml_pace_prepared(p,output,prepared);
        ml_pace_commit(p,i+1,prepared+10,1,0,target);
        handoffs.record(std::max(target,prepared+10),ml_pace_intended_interval(p),500);
        ml_pace_snapshot(p,prepared+10,&s,nullptr,0);
        assert(s.active && s.goal_ppm==995000 && s.applied_us<=s.cap_us);
        if (!i) initial=s.applied_us;
        if (i<fps*8) assert(s.applied_us==initial);
    }
    std::printf("Scheduled %u FPS, judder %d, pressure %d: %llu -> %llu us, %.3f%%\n",
                fps,smooth,pressure,(unsigned long long)initial,(unsigned long long)s.applied_us,
                s.quality_ppm/10000.);
    M7PacingScore score{};
    assert(ml_pace_score(p,0,&score));
    assert(score.eligible==handoffs.pairs.size() && score.failed==handoffs.misses && s.quality_ppm==handoffs.ppm());
    assert(s.evaluated_us>50000000 && handoffs.ppm()>=995000);
    if (pressure) assert(s.applied_us>=7000);
    else assert(s.applied_us+2500<initial);
    ml_pace_close(p);
}

// Leg 10 needs its own session: the other nine negotiate 120/120, where
// the client cannot leave headroom. Use the normal 116/120 request here.
static void nearRefresh(bool smooth, unsigned reportDelayUs, bool lowLatency, bool fineWait,
                        unsigned lateFlipUs = 0, bool earlyAfterHold = false) {
    constexpr uint64_t second = 1000000, refresh = second / 120;
    constexpr unsigned fps = 116, warm = 30 * fps, end = warm + 60 * fps, resume = end + 5 * 120;
    int settings[] = {1, lowLatency ? 500 : 1000, lowLatency ? 9900 : 9950, lowLatency ? 60 : 120, 500, smooth};
    auto* p = ml_pace_open(fps, 120, 1, 1, 1, 0, settings);
    assert(p);
    // Use serial decode and the qualified early-flip guard with 780 us
    // between submit and decode, 280 us wake delay and 1390 us to flip.
    PresentationTiming timing{};
    timing.fixed.period_us = refresh;
    timing.early_flips = M7_EARLY_FLIPS;
    timing.early_after_hold = earlyAfterHold;
    std::deque<std::pair<uint64_t, uint64_t>> events;
    std::array<uint64_t, 12> history{};
    uint64_t previous = 0, available = 0, peak = 0, steady = 0, tail = 0, burstSpan = 0;
    unsigned spikes = 0, rounded = 0, ceiling = 0, windows = 0;
    M7PolicyStats stats{};
    for (unsigned i = 0; i < resume + 20 * fps; ++i) {
        // Every half second, 4, 8 or 12 fast gaps followed by equally
        // many slower ones. Each pair of runs still averages 116 FPS.
        uint64_t at = uint64_t(std::min(i, end)) * second / fps;
        if (i >= warm && i < end) {
            const unsigned phase = (i - warm) % 58, width = 4 + 4 * ((i - warm) / 58 % 3);
            if (phase < 2 * width) at -= 285 * std::min(phase, 2 * width - phase);
        }
        // A genuinely sustained 120 FPS run must not grow a queue.
        if (i >= end) at += uint64_t(std::min(i, resume) - end) * second / 120;
        if (i >= resume) at += uint64_t(i - resume) * second / fps;
        const auto slot = 10000000 + at;
        const auto arrival = slot + 3000 + (i * 137) % 300;
        const auto start = std::max(available, arrival + 100);
        const auto decoded = start + 3900, ready = decoded + 300;
        while (!events.empty() && events.front().second + reportDelayUs <= decoded) {
            const auto e = events.front();
            events.pop_front();
            ml_pace_displayed(p, e.first, e.second, decoded);
            const bool matched = m7_fixed_match(&timing.fixed, e.first, e.first, e.second, decoded);
            assert(matched);
            timing.last_flip = e.second;
        }
        M7FrameMeta frame = {
            {i, uint32_t(0xffff0000ULL + (at * 9 + 50) / 100), 1, 0}, slot, arrival, start, 0, 0, 0};
        int latch = 0;
        const auto target = ml_pace_plan(p, &frame, decoded, decoded + 25, &latch);
        assert(target >= decoded + 25 && target <= ready + M7_VRR_QUEUE_HORIZON_US);
        ml_pace_prepared(p, decoded, ready);
        m7_vrr_observe_source(&timing.source, frame.tags);
        const auto wait = m7_vrr_wait_us(&timing, target, ready, second / fps, start - arrival);
        // Exercise both the late timer and the precise handoff. An
        // on-time enqueue can otherwise look like a slower GPU in the
        // next frame's estimate, particularly with delayed feedback.
        const auto fine = fineWait ? m7_vrr_fine_wait_us(&timing, target, wait) : 0;
        constexpr uint64_t setup = 10;
        const auto overrun = wait > setup + fine && fine < 280 ? 280 - fine : 0;
        const auto submitted = ready + std::max(wait, setup) + overrun;
        ml_pace_commit(p, i + 1, submitted, 1, latch, target);
        m7_fixed_submit(&timing.fixed, i + 1, i + 1, decoded, submitted, 0);
        timing.last_submit = submitted;
        available = submitted + 780;
        // Delay the third flip of each eight-gap burst. The next five
        // slots must absorb the error without moving a spike downstream.
        const bool slip = i >= warm && i < end && (i - warm) % (3 * 58) == 58 + 3;
        const auto flip = std::max({target, submitted + 1390, previous + refresh}) + (slip ? lateFlipUs : 0);
        events.emplace_back(i + 1, flip);
        ml_pace_snapshot(p, submitted, &stats, nullptr, 0);
        assert(stats.active && stats.applied_us <= stats.cap_us && events.size() <= 3);
        const auto latency = flip - slot;
        if (i >= warm - fps && i < warm) steady = std::max(steady, latency);
        if (i >= warm && i < end) {
            const auto gap = flip - previous;
            assert(gap >= refresh);
            burstSpan += gap;
            // A single 117.5 Hz interval can already read as 118 on an OSD.
            rounded += gap * 235 <= 2 * second;
            spikes += gap * 118 <= second;
            ceiling += gap == refresh;
            // A 12-interval rate that rounds to 118 Hz or higher.
            const auto span = flip - history[i % history.size()];
            windows += span * 235 <= 2 * history.size() * second;
        }
        if (i >= end + 120 && i < resume) assert(flip - previous <= refresh + 20);
        if (i >= warm) peak = std::max(peak, latency);
        if (i >= resume + fps) tail = std::max(tail, latency);
        history[i % history.size()] = flip;
        previous = flip;
    }
    ml_pace_close(p);
    std::printf("Leg 10, 116/120, buffer %d/1000, judder %d, fine wait %d, early after hold %d, report delay %u us, flip slip %u us: %u/%u >=118 Hz, %u at ceiling, %u rounded >=118, "
                "%u high windows, latency %llu/%llu/%llu us, score %.3f%%\n",
                settings[1], smooth, fineWait, earlyAfterHold, reportDelayUs, lateFlipUs, spikes, end - warm, ceiling, rounded, windows,
                (unsigned long long)steady, (unsigned long long)peak, (unsigned long long)tail,
                stats.quality_ppm / 10000.);
    // Keep the steady run close to its 9 ms service cost and relinquish
    // temporary delay within a second after the sustained burst.
    assert(steady <= 9500 && peak <= steady + 4000 && tail <= steady + 500);
    assert(stats.evaluated_us >= (lowLatency ? 59 : 100) * second && stats.quality_ppm >= stats.goal_ppm);
    assert(rounded == 0 && spikes == 0 && ceiling == 0 && windows == 0);
    assert(std::abs(double(burstSpan)-double((end-warm)*second/fps)) <= double(refresh));
}

// A 116 FPS request can carry 60 FPS content. A late Windows flip
// shortens the next gap even though the sender is nowhere near 120.
static void lateFlipRecovery(bool smooth, unsigned lateUs, unsigned releaseFrames) {
    int settings[] = {1, 500, 9900, 60, 500, smooth};
    auto* p = ml_pace_open(116, 120, 1, 1, 1, 0, settings);
    assert(p);
    uint64_t previous = 0, steady = 0;
    unsigned tested = 0, rounded = 0;
    for (unsigned i = 0; i < 60 * 40; ++i) {
        const auto slot = UINT64_C(10000000) + uint64_t(i) * 1000000 / 60;
        const auto decoded = slot + 7000;
        if (previous) {
            assert(previous <= decoded);
            ml_pace_displayed(p, i, previous, decoded);
        }
        M7FrameMeta frame = {{i, 1500 * i, 1, 0}, slot, slot + 3000, slot + 3100, 0, 0, 0};
        int latch = 0;
        const auto target = ml_pace_plan(p, &frame, decoded, decoded + 25, &latch);
        const auto ready = decoded + 300;
        ml_pace_prepared(p, decoded, ready);
        const auto submitted = std::max(ready + 10, target - 1300);
        ml_pace_commit(p, i + 1, submitted, 1, latch, target);
        const bool late = i >= 20 * 60 && i % 60 == 30;
        const auto flip = std::max({target, submitted + 1390, previous + 8333}) + (late ? lateUs : 0);
        if (i >= 20 * 60 && i % 60 == 29) steady = flip - slot;
        if (i >= 20 * 60 && i % 60 == 30 + releaseFrames) assert(flip - slot <= steady + 500);
        if (i >= 20 * 60 && i % 60 == 31) {
            ++tested;
            rounded += (flip - previous) * 235 <= 2000000;
        }
        previous = flip;
    }
    ml_pace_close(p);
    std::printf("Leg 10, 60 FPS content, judder %d, %u/%u gaps rounding to 118 Hz after %u us late flips\n",
                smooth, rounded, tested, lateUs);
    assert(tested == 20 && !rounded);
}

int main(int argc, char** argv) {
    if (argc == 2 && std::strcmp(argv[1], "--near-refresh") == 0) {
        for (bool smooth : {false, true}) {
            lateFlipRecovery(smooth, 8300, 3);
            // A miss longer than a refresh uses more of the same
            // bounded carry. Give it time to drain at 250 us per slot.
            lateFlipRecovery(smooth, 10000, 10);
        }
        for (bool lowLatency : {false, true}) {
            for (bool smooth : {false, true}) {
                for (unsigned delay : {0u, 8000u})
                    for (bool fineWait : {false, true})
                        nearRefresh(smooth, delay, lowLatency, fineWait);
                nearRefresh(smooth, 0, lowLatency, true, 420);
                // A previously early output can now miss a flip with a
                // shorter submission lead. It still needs the full recovery.
                nearRefresh(smooth, 0, lowLatency, true, 420, true);
            }
        }
        return 0;
    }
    if (argc != 1) return 2;
    for (unsigned fps : {30u,60u,90u})
        for (bool smooth : {false,true})
            for (bool pressure : {false,true})
                scheduledRecovery(fps,smooth,pressure);
    for (bool enabled : {false,true}) {
        reduceJudder(enabled,0);
        reduceJudder(enabled,100);
    }
    for (bool smooth : {false,true}) {
        std::printf("Reduce Judder %s\n", smooth ? "on" : "off");
        const auto clean=sweep(false,smooth), jitter=sweep(true,smooth);
        unsigned responses=0,releases=0;
        for(size_t i=0;i<jitter.size();++i) {
            responses+=jitter[i].peak>clean[i].peak+500;
            releases+=jitter[i].end+500<jitter[i].peak;
        }
        std::printf("%u/9 legs requested more protection than clean control, %u/9 released >0.5 ms after impairment\n",responses,releases);
        assert(responses==jitter.size() && releases==jitter.size());
    }
}
