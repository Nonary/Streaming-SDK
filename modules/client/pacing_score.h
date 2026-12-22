#pragma once
#include "policy_stats.h"
#include <algorithm>
#include <cstdint>
#include <deque>

namespace M7Vrr {
using Us = uint64_t;
inline Us excess(Us a, Us b) { return a - std::min(a,b); }

// Compare each gap with its own motion step. Missing evidence earns no vote.
struct Score : M7PacingScore { M7Severity severity{}; };
class ScoreWindow {
public:
    void record(Us time, Us intended, Us tolerance, Us window) {
        if (!time || time <= last) return;
        expire(time, window);
        if (!start) start = time;
        const Us gap = last ? time-last : 0;
        const bool evaluated = gap && intended;
        const bool failed = m7_interval_miss(gap,intended,tolerance);
        if (evaluated) {
            const Us error = m7_interval_error(gap,intended);
            ++counts.eligible;
            counts.failed += failed;
            while (!worst.empty() && worst.back().second <= error) worst.pop_back();
            worst.emplace_back(time, error);
        }
        const auto sample = m7_severity(gap,intended,tolerance);
        m7_add_severity(&counts.severity,sample);
        frames.push_back({time,evaluated,failed,sample});
        last = time;
    }
    void expire(Us now, Us window) {
        const Us cutoff = excess(now,window);
        while (!frames.empty() && frames.front().time <= cutoff) {
            const auto& f = frames.front();
            counts.eligible -= f.evaluated;
            counts.failed -= f.failed;
            m7_remove_severity(&counts.severity,f.sample);
            frames.pop_front();
        }
        while (!worst.empty() && worst.front().first <= cutoff) worst.pop_front();
    }
    // The other repair arm may already have scheduled a later handoff.
    // Reading telemetry must never evict evidence from the live controller.
    Score votesAt(Us now, Us window) const {
        auto s = counts;
        const Us cutoff = excess(now,window);
        for (const auto& f : frames) {
            if (f.time > cutoff) break;
            s.eligible -= f.evaluated;
            s.failed -= f.failed;
            m7_remove_severity(&s.severity,f.sample);
        }
        return s;
    }
    Score snapshot(Us now, Us window) {
        expire(now, window);
        auto s = counts;
        s.history_us = start ? std::min(window,excess(std::max(last,now),start)) : 0;
        s.window_us = window;
        s.worst_us = worst.empty() ? 0 : worst.front().second;
        s.accepted = frames.size();
        return s;
    }
    void breakSequence() { last = 0; }
    Us last = 0;
private:
    struct Event { Us time; bool evaluated, failed; M7Severity sample; };
    Us start = 0;
    Score counts{};
    std::deque<Event> frames;
    std::deque<std::pair<Us,Us>> worst;
};

} // namespace M7Vrr
