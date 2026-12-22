// Scheduled Composition contracts independent of the M6 worker fixtures.
#include "../../app/streaming/video/ffmpeg-renderers/pacer/vrr/intervalbuffer.h"
#include "../../app/streaming/video/ffmpeg-renderers/pacer/vrr/phasetrajectory.h"

#include <cassert>
#include <cstdio>

namespace {
using Us = uint64_t;
constexpr Us second = 1000000;
using Buffer = Vrr13::IntervalBuffer;

enum class Case { Covered, Unknown, Gap, Overloaded, Deficit };

void fractionalRelease(Us revision, Us rate, Case scenario)
{
    Buffer buffer;
    const Us period = second / rate;
    Us reserve = 2000, firstRelease = 0, elapsed = 0;
    bool broken = false;
    for (Us frame = 1; elapsed < 20 * second; ++frame) {
        elapsed += frame % 2 ? period - 300 : period + 300;
        const Us slot = 10 * second + elapsed;
        Buffer::Sample s{};
        s.frame = frame;
        s.buffer = reserve;
        s.deadline = s.submitted = slot + reserve;
        // Force a long score deficit. The first window has real misses.
        if (scenario == Case::Deficit && elapsed < 2 * second && frame % 5 == 1) s.submitted += 600;
        s.smoothedRtpSlotUs = s.intended = slot;
        s.sourcePeriodUs = period;
        s.inputOnTime = s.valid = s.absorbable = true;
        s.serialService = scenario == Case::Overloaded ? 6000 : 250;
        s.submissionLeadUs = s.advanceLeadUs = 250;
        // A real input tail rules out both the clean-start shortcut and zero.
        s.ready = slot + (frame % 5 == 2 ? 700 : 100);
        s.independentReadyUs = scenario == Case::Unknown ? 0 : s.ready;
        if (scenario == Case::Gap && elapsed > 5 * second && !broken) {
            s.valid = false;
            broken = true;
        }
        // Smooth, 200 us tolerance. Disable the legacy linear release to
        // exercise only time earned by the two completed trial windows.
        buffer.observe(s, 0, 3000, 60 * second, 0, true, 999900, 200, 300 * second, 0, 2,
                       true, 0, true, true, true, true, true, true, true, revision, true, false, true);
        const Us next = buffer.demand(reserve);
        assert(next <= reserve && reserve - next <= 1);
        if (next < reserve && !firstRelease) firstRelease = elapsed;
        reserve = next;
    }
    if (revision == Vrr18ScheduledReleaseHistory || scenario == Case::Unknown || scenario == Case::Overloaded) {
        assert(!firstRelease && reserve == 2000);
        return;
    }
    const Us earliest = scenario == Case::Gap ? 14 : scenario == Case::Deficit ? 12 : 8;
    assert(firstRelease >= earliest * second && firstRelease < earliest * second + 50000);
    assert(reserve >= 700 && reserve <= 1450);
    if (scenario == Case::Deficit) assert(buffer.stats().qualityPercent() < 99.99);
    else assert(buffer.stats().qualityPercent() == 100);
}

// A recurring late delivery pins every subsequent slot until the next
// delivery. No target within the cap can change those handoffs. A single
// interruption must invalidate the proof, even if the score stays poor.
enum class Mask { Continuous, Gap, MissingInput, Queued, Recoverable, SingleStall, Overloaded };

void maskedReserve(Mask test)
{
    Buffer buffer;
    constexpr Us period = 10000, reserve = 2000, minimum = 300;
    Us previous = 10 * second + 6500;
    for (Us frame = 1; frame <= 125; ++frame) {
        const Us slot = 10 * second + frame * period;
        const bool burst = frame % 10 == 0 && (test != Mask::SingleStall || frame == 10);
        Buffer::Sample s{};
        s.frame = frame;
        s.buffer = reserve;
        s.smoothedRtpSlotUs = s.intended = slot;
        s.sourcePeriodUs = period;
        s.valid = s.absorbable = s.floorFollowsPrevious = true;
        s.submissionLeadUs = 1600;
        s.deadline = slot + reserve;
        s.spacingFloor = previous + 9900;
        s.ready = s.independentReadyUs = slot + (burst ? 6470 : 0);
        s.submitted = std::max(s.spacingFloor, s.ready + 30);
        previous = s.submitted;
        if (test == Mask::Queued) s.independentReadyUs = slot;
        if (test == Mask::Overloaded) s.serialService = period + 1;
        if (frame == 65) {
            if (test == Mask::Gap) s.valid = false;
            if (test == Mask::MissingInput) s.independentReadyUs = 0;
        }
        const Us cap = test == Mask::Recoverable ? 5000 : 3000;
        buffer.observe(s, minimum, cap, 60 * second, 0, true, 999900, 500, 120 * second, 0, 2,
                       true, 0, true, true, true, true, true, true, true, Vrr18ScheduledRecovery);
        if (test == Mask::Continuous && frame >= 110) assert(buffer.demand(reserve) == minimum);
        else assert(buffer.demand(reserve) == reserve);
    }
}

void committedPhase()
{
    Vrr13::PhaseTrajectory trajectory;
    trajectory.setDrainAtAllowance(true, true);
    auto plan = [&](Us frame, Us nominal, Us refresh = 8333) {
        return trajectory.plan(frame, 100000 + frame * 16000, nominal, nominal, nominal,
                               refresh, 0, 500, 16000, true);
    };
    plan(1, 117000);
    trajectory.commit(1, 116000, 117000, 117000, true, false, true);
    plan(2, 132000); // Releasing 1 ms of reserve cannot create recovery.
    assert(!trajectory.remainingSlipUs(4000, false));
    trajectory.commit(2, 132000, 135000, 135000, true, false, true);
    plan(3, 148000);
    const Us owed = trajectory.remainingSlipUs(4000, false);
    assert(owed == 2750 && trajectory.remainingSlipUs(700, false) == 700);
    // Speculative planning does not spend credit.
    plan(3, 148000);
    assert(trajectory.remainingSlipUs(4000, false) == owed);
    trajectory.applyTargetLimit(148000 + owed, 148000 + owed, owed);
    trajectory.commit(3, 148000, 152000, 152000, true, false, true);
    plan(4, 164000);
    assert(trajectory.remainingSlipUs(4000, false) == 2500);
    plan(4, 164000, 16000);
    assert(!trajectory.remainingSlipUs(4000, true));
    trajectory.commit(4, 164000, 170000, 170000, true, true, true);
    plan(5, 180000);
    assert(!trajectory.remainingSlipUs(4000, true));
    trajectory.commit(5, 180000, 184000, 184000, true, false, true);
    plan(7, 212000);
    assert(!trajectory.remainingSlipUs(4000, true));
}
} // namespace

int main()
{
    for (Us rate : {240, 360, 480}) {
        fractionalRelease(Vrr18ScheduledReleaseHistory, rate, Case::Covered);
        for (auto scenario : {Case::Covered, Case::Unknown, Case::Gap, Case::Overloaded, Case::Deficit})
            fractionalRelease(Vrr18ScheduledRecovery, rate, scenario);
    }
    for (auto scenario : {Mask::Continuous, Mask::Gap, Mask::MissingInput, Mask::Queued,
                          Mask::Recoverable, Mask::SingleStall, Mask::Overloaded})
        maskedReserve(scenario);
    committedPhase();
    std::puts("Passed scheduled release, readiness, debt, discontinuity and phase contracts.");
}
