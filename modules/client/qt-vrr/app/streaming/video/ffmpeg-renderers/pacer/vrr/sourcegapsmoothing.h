#pragma once

#include <algorithm>
#include <array>
#include <cstdint>
#include <limits>

namespace Vrr13 {

// Causal average of consecutive 90 kHz host gaps. No client clock or
// negotiated frame rate participates in the replay cadence.
class RtpGapSmoother {
public:
    // Only consider consecutive gaps in the current RTP averaging window.
    bool hasGapBelowUs(uint64_t intervalUs) const
    {
        for (int i = 0; i < m_Count; ++i) {
            if (uint64_t(m_Gaps[i]) * 100 / 9 < intervalUs) return true;
        }
        return false;
    }

    int64_t phaseUs() const { return m_Phase / Scale; }

    void observe(uint32_t gapTicks, uint64_t toleranceUs)
    {
        m_Gaps[m_Next] = gapTicks;
        m_Next = (m_Next + 1) % Window;
        m_Count = std::min(m_Count + 1, Window);

        // Average the differences from this gap, including its own zero.
        // Two gaps can share at most 2T of correction. Once their separation
        // exceeds twice that, fade the contribution to zero over the next
        // 4T. Otherwise even a stall votes for a longer gap on every frame
        // until it leaves the window, including a run of identical gaps.
        const int64_t limit = int64_t(std::min<uint64_t>(toleranceUs, UINT32_MAX)) * Scale;
        const int64_t pairLimit = 2 * limit / Window;
        int64_t sum = 0;
        for (int i = 0; i < m_Count; ++i) {
            const int64_t difference = (int64_t(m_Gaps[i]) - gapTicks) * 100;
            const int64_t magnitude = difference < 0 ? -difference : difference;
            const int64_t weight = std::clamp(2 * pairLimit - magnitude / 2, int64_t(0), pairLimit);
            sum += std::clamp(difference, -weight, weight);
        }
        // Aim at the recent mean only when it brings the next interval
        // closer to the preceding replay interval. Don't cross it.
        const int64_t raw = int64_t(gapTicks) * 100 * Window;
        const int64_t difference = m_LastGap - raw;
        const int64_t desired = std::clamp(sum * Window / m_Count,
            std::min<int64_t>(0, difference), std::max<int64_t>(0, difference));

        // A reversal must obey the same interval limit as a first step.
        // Taper movement towards the phase limit, never borrow the previous
        // frame's shift to pay for a larger step in the opposite direction.
        const int64_t before = m_Phase;
        const int64_t budget = limit * 7 / 8;
        const int64_t step = std::clamp(desired, std::max(-limit, -budget - before / 2),
                                       std::min(limit, budget - before / 2));
        m_Phase = std::clamp(before + step, -limit, limit);
        m_LastGap = raw + m_Phase - before;
    }

private:
    // About 69 ms at 116 FPS. Retain fractional microseconds across the
    // window so rounding individual 100/9 us ticks cannot walk the phase.
    static constexpr int Window = 8;
    static constexpr int Scale = 9 * Window;
    std::array<uint32_t, Window> m_Gaps{};
    int m_Next = 0, m_Count = 0;
    int64_t m_Phase = 0;
    int64_t m_LastGap = 0;
};

// Historical replay only. Gaps inside T retain the prior phase.
inline int64_t sourceGapSmoothingUs(uint64_t gapUs, uint64_t referenceUs,
                                  uint64_t toleranceUs, int64_t previousUs,
                                  bool leaveMargin = false)
{
    const auto limit = static_cast<int64_t>(std::min<uint64_t>(
        toleranceUs, uint64_t(std::numeric_limits<int64_t>::max() / 2)));
    previousUs = std::clamp(previousUs, -limit, limit);
    const auto error = gapUs > referenceUs ? gapUs - referenceUs : referenceUs - gapUs;
    const auto excess = static_cast<int64_t>(std::min<uint64_t>(
        uint64_t(limit), error > toleranceUs ? error - toleranceUs : 0));
    // Landing exactly on the edge leaves no room for RTP rounding or
    // presentation jitter. Move as far inside the band as the gap was
    // outside, still spending at most T and never crossing the reference.
    const auto step = leaveMargin ? std::min(limit, 2 * excess) : excess;
    return std::clamp(previousUs + (gapUs > referenceUs ? -step : step), -limit, limit);
}

} // namespace Vrr13
