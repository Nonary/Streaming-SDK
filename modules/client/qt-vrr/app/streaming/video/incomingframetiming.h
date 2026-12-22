#pragma once

#include <algorithm>
#include <array>
#include <cstdint>
#include <deque>
#include <optional>

#include "../../../../pacing_metric.h"

// Spacing of adjacent host frames on the 90 kHz RTP clock.
class IncomingFrameTiming
{
public:
    explicit IncomingFrameTiming(uint64_t toleranceUs = 500, uint64_t historySeconds = 20)
        : m_ToleranceUs(toleranceUs), m_WindowTicks(historySeconds * 90000)
    {
    }

    void observe(uint32_t frameNumber, uint32_t rtpTimestamp)
    {
        if (!m_PreviousFrame) {
            m_PreviousFrame = frameNumber;
            m_PreviousTimestamp = rtpTimestamp;
            m_SourceTicks = rtpTimestamp;
            return;
        }
        const uint32_t frames = frameNumber - *m_PreviousFrame;
        if (frames == 0 || frames >= 0x80000000U) return;

        const uint32_t ticks = rtpTimestamp - m_PreviousTimestamp;
        m_PreviousFrame = frameNumber;
        m_PreviousTimestamp = rtpTimestamp;
        if (ticks >= 0x80000000U) {
            // The source clock restarted. Its old history has no age in this epoch.
            m_History.clear();
            m_Count = 0;
            m_SourceTicks = rtpTimestamp;
            return;
        }
        m_SourceTicks += ticks;
        if (frames != 1 || !ticks || ticks >= 90000) {
            commitTail();
            m_Count = 0;
        }
        else {
            if (m_Count == m_Intervals.size()) {
                std::move(m_Intervals.begin() + 1, m_Intervals.end(), m_Intervals.begin());
                --m_Count;
            }
            m_Intervals[m_Count++] = {ticks, m_SourceTicks};
            if (m_Count >= 3) commit(m_Count - 3);
        }
        while (!m_History.empty() && expired(m_History.front().tick)) m_History.pop_front();
    }

    std::optional<double> score() const
    {
        M7Severity total{};
        for (const auto& vote : m_History) m7_add_severity(&total,vote.total);
        // Include the latest frames using the preceding cadence until the
        // following two intervals can confirm a rate change.
        for (size_t i = tailStart(); i < m_Count; ++i) {
            if (!expired(m_Intervals[i].at)) m7_add_severity(&total,evaluate(i));
        }
        if (!total.duration_us) return std::nullopt;
        return 100. * (1. - m7_loss_fraction(total));
    }

private:
    struct Interval { uint32_t ticks; uint64_t at; };
    struct Vote { uint64_t tick; M7Severity total{}; };

    bool expired(uint64_t tick) const { return m_SourceTicks - tick >= m_WindowTicks; }
    size_t tailStart() const { return m_Count > 2 ? m_Count - 2 : 0; }

    M7Severity evaluate(size_t i) const
    {
        // Two adjacent periods average out a long/short alternation. Estimate
        // cadence independently on either side, excluding the interval under
        // test. At a rate transition, accept the range between those fits.
        const bool before = i >= 2, after = i + 2 < m_Count;
        if (!before && !after) return {};
        const auto periodUs = [this](size_t first) {
            return ((m_Intervals[first].ticks + m_Intervals[first + 1].ticks) * 100ULL + 9) / 18;
        };
        const uint64_t left = periodUs(before ? i - 2 : i + 1);
        const uint64_t right = after ? periodUs(i + 1) : left;
        const uint64_t actual = (m_Intervals[i].ticks * 100ULL + 4) / 9;
        const uint64_t intended = std::clamp(actual, std::min(left, right), std::max(left, right));
        return m7_severity(actual,intended,m_ToleranceUs);
    }

    void commit(size_t i)
    {
        const auto vote = evaluate(i);
        if (vote.duration_us) m_History.push_back({m_Intervals[i].at, vote});
    }

    void commitTail()
    {
        for (size_t i = tailStart(); i < m_Count; ++i) commit(i);
    }

    uint64_t m_ToleranceUs, m_WindowTicks;
    std::optional<uint32_t> m_PreviousFrame;
    uint32_t m_PreviousTimestamp = 0;
    uint64_t m_SourceTicks = 0;
    std::array<Interval, 5> m_Intervals{};
    size_t m_Count = 0;
    std::deque<Vote> m_History;
};
