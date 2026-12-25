#include "../../../modules/client/qt-vrr/app/streaming/video/ffmpeg-renderers/pacer/vrr/refreshslots.h"
#include <cassert>
#include <cstdio>
#include <deque>

using Vrr13::RefreshSlots;

int main() {
    RefreshSlots slots;
    constexpr uint64_t period = 8333, origin = 2000000;
    RefreshSlots::Config config;
    config.periodUs = period;
    slots.configure(config);
    for (size_t i = 0; i < RefreshSlots::GridSamplesRequired; ++i) {
        assert(!slots.planScheduled(origin + i * period, i * period, period, origin + i * period).refreshUs);
        slots.observeRefresh(origin + i * period);
    }
    const auto base = origin + RefreshSlots::GridSamplesRequired * period;
    // Ready crosses a cutoff once; the following early frames keep one slot
    // of standing lead instead of switching back and forth between refreshes.
    uint64_t prev = 0;
    for (unsigned i = 0; i < 300; ++i) {
        const auto frame = base + i * period;
        slots.observeRefresh(frame - period);
        const auto p = slots.planScheduled(frame - (i % 5 == 1 ? 3000 : 5600),
            frame + (i % 3 == 0 ? 1100 : 0), period, frame - 5600);
        assert(p.targetUs > p.refreshUs - period && p.targetUs < p.refreshUs);
        assert(p.standingUs <= period);
        if (i >= 2) assert(p.refreshUs == prev + period);
        assert(slots.commitScheduled(true) == p.refreshUs);
        prev = p.refreshUs;
    }
    // A rejected outlier must not move the next successful frame's phase.
    const auto frame = base + 300 * period;
    slots.observeRefresh(frame - period);
    slots.planScheduled(frame + 3 * period, frame + 3 * period, period, frame + 3 * period);
    assert(slots.commitScheduled(false) == 0);
    assert(slots.planScheduled(frame - 5600, frame, period, frame - 5600).refreshUs == prev + period);
    slots.breakSequence();
    assert(slots.commitScheduled(true) == 0);
    assert(!slots.planScheduled(frame + 1000000, frame + 1000000, period, frame + 1000000).refreshUs);
    assert(!slots.gridValid());

    // A 1.4-frame delivery spike and then a catch-up burst. After the one
    // unavoidable stall, retain both slots: no duplicate target to shed lead
    // and no repeated stalls on later bursts. Clean startup buys zero lead.
    slots.reset();
    for (unsigned i=0;i<8;++i) slots.observeRefresh(origin+i*period);
    for (unsigned i=0;i<250;++i) {
        const auto src = base+i*period;
        const auto ready = src-5100+(i%50==10 ? 11700 : i%50==11 ? 6400 : 0);
        slots.observeRefresh(origin+(ready-origin)/period*period);
        const auto p = slots.planScheduled(ready, src, period, ready);
        if (!i) assert(!p.standingUs);
        if (i==12) assert(p.standingUs==2*period);
        if (i>10) assert(p.refreshUs==prev+period);
        assert(p.targetUs<=ready+40000 && p.standingUs<=p.capUs && p.capUs<=20000);
        prev=slots.commitScheduled(true);
    }
    // Horizon room is measured from plan time, not predicted preparation.
    const auto late=base+251*period;
    const auto tight=slots.planScheduled(late+27000,late,period,late);
    assert(tight.refreshUs && tight.capUs<2*period && tight.targetUs<=late+40000);

    // 60 fps on 144 Hz must use both two- and three-refresh intervals, not
    // round every source interval independently to two refreshes.
    config.periodUs = 6944;
    slots.configure(config);
    for (unsigned i = 0; i < 8; ++i) slots.observeRefresh(origin + i * config.periodUs);
    const auto begin = origin + 10 * config.periodUs;
    unsigned twos = 0, threes = 0;
    for (unsigned i = 0; i < 301; ++i) {
        auto source = begin + i * 1000000ULL / 60;
        auto ready = source - config.periodUs;
        slots.observeRefresh(origin + (ready - origin) / config.periodUs * config.periodUs);
        auto p = slots.planScheduled(ready, source, 16667, ready);
        assert(slots.commitScheduled(true) == p.refreshUs);
        if (i) {
            twos += p.refreshUs == prev + 2 * config.periodUs;
            threes += p.refreshUs == prev + 3 * config.periodUs;
        }
        prev = p.refreshUs;
    }
    assert(twos == 180 && threes == 120);
    // The absolute latency limit matters on slower displays. It permits one
    // spare refresh at 60 Hz and none at 30 Hz, not two frames everywhere.
    for (const uint64_t slowPeriod : {16667ULL,33333ULL}) {
        config.periodUs=slowPeriod; slots.configure(config);
        for (unsigned i=0;i<8;++i) slots.observeRefresh(origin+i*slowPeriod);
        const auto ready=origin+8*slowPeriod-slowPeriod/2;
        const auto p=slots.planScheduled(ready,ready,slowPeriod,ready);
        assert(p.refreshUs && !p.standingUs);
        assert(p.capUs==(slowPeriod<=20000 ? slowPeriod : 0));
    }
}
