#pragma once

#include <algorithm>
#include <array>
#include <cstddef>
#include <cstdint>
#include <limits>
#include <unordered_set>

#include "../../timinggraph.h"
#include "vrr/presentationtiming.h"

struct CaptureLatencyWindow {
    uint64_t medianLowUs = 0, medianHighUs = 0, p95LowUs = 0, p95HighUs = 0;
    bool valid = false;
};

struct CaptureLatencyStats {
    bool valid = false;
    Vrr13::PresentationTimeKind displayKind = Vrr13::PresentationTimeKind::Unavailable;
    uint64_t medianUs = 0;
    uint64_t p95Us = 0;
    uint64_t uncertaintyUs = 0;
    size_t eligible = 0;
    size_t displayed = 0;
};

// PacerTelemetry serializes access. The present ID can arrive several frames
// later, so keep the submission and its display result in the same record.
class CaptureLatency {
public:
    void clear()
    {
        m_Next = m_Size = 0;
        m_LastId = 0;
        m_HaveId = false;
        m_Captures.clear();
    }

    void clearDisplayEstimates()
    {
        for (size_t i = 0; i < m_Size; ++i) {
            auto& sample = m_Samples[i];
            if (sample.displayKind != Vrr13::PresentationTimeKind::DisplayEstimate) continue;
            sample.displayKind = Vrr13::PresentationTimeKind::Unavailable;
            sample.displayUs = sample.displayUncertaintyUs = sample.displayObservedUs = 0;
        }
    }

    void record(const Overlay::TimingGraphInput& event, uint64_t hostStartUs,
                int64_t offsetUs, uint64_t uncertaintyUs, uint64_t displayUncertaintyUs,
                Vrr13::PresentationTimeKind displayKind = Vrr13::PresentationTimeKind::DisplayEvent)
    {
        using Vrr13::PresentationTimeKind;
        if (event.backend && event.backend != m_Backend) {
            clear();
            m_Backend = event.backend;
        }

        bool newSubmission = event.submitted && event.submissionUs;
        if (newSubmission && event.idValid) {
            if (m_HaveId && event.submissionId < m_LastId) {
                clear();
            }
            newSubmission = !m_HaveId || event.submissionId != m_LastId;
            m_LastId = event.submissionId;
            m_HaveId = true;
        }

        if (newSubmission && hostStartUs && m_Captures.count(hostStartUs) == 0) {
            uint64_t captureUs;
            if (mapCaptureTime(hostStartUs, offsetUs, captureUs) &&
                    captureUs <= event.submissionUs &&
                    event.submissionUs - captureUs < WindowUs) {
                if (m_Size == m_Samples.size()) {
                    m_Captures.erase(m_Samples[m_Next].hostStartUs);
                }
                m_Captures.insert(hostStartUs);
                m_Samples[m_Next] = {event.submissionUs, event.submissionId,
                                     hostStartUs, captureUs, uncertaintyUs, 0, 0, 0, event.idValid,
                                     PresentationTimeKind::Unavailable};
                m_Next = (m_Next + 1) % m_Samples.size();
                m_Size = (std::min)(m_Size + 1, m_Samples.size());
            }
        }

        if (!event.displayValid || !event.displayUs ||
                (displayKind != PresentationTimeKind::DisplayEvent &&
                 displayKind != PresentationTimeKind::DisplayEstimate)) {
            return;
        }

        for (size_t i = 0; i < m_Size; ++i) {
            auto& sample = m_Samples[(m_Next + m_Samples.size() - 1 - i) % m_Samples.size()];
            if (sample.idValid && sample.id < event.displayId) {
                break;
            }
            if (sample.idValid && sample.id == event.displayId &&
                    (!sample.displayUs || (displayKind == PresentationTimeKind::DisplayEvent &&
                     sample.displayKind == PresentationTimeKind::DisplayEstimate)) &&
                    event.displayUs >= sample.submissionUs &&
                    event.displayUs - sample.submissionUs < DisplayFreshnessUs) {
                sample.displayUs = event.displayUs;
                sample.displayUncertaintyUs = displayUncertaintyUs;
                sample.displayObservedUs = displayKind == PresentationTimeKind::DisplayEstimate &&
                    event.refreshValid && event.refreshReportedId == event.displayId &&
                    event.refreshObservedUs >= event.displayUs ? event.refreshObservedUs : 0;
                sample.displayKind = displayKind;
                break;
            }
        }
    }

    CaptureLatencyStats stats(uint64_t nowUs, CaptureLatencyWindow* window = nullptr) const
    {
        using Vrr13::PresentationTimeKind;
        CaptureLatencyStats stats;
        for (size_t i = 0; i < m_Size; ++i) {
            const auto& sample = m_Samples[i];
            if (!inWindow(nowUs, sample.displayUs, DisplayFreshnessUs)) continue;
            stats.displayKind = sample.displayKind;
            if (sample.displayKind == PresentationTimeKind::DisplayEvent) break;
        }
        const bool useDisplay = stats.displayKind != PresentationTimeKind::Unavailable;
        const auto coverageKind = useDisplay ? stats.displayKind : PresentationTimeKind::DisplayEvent;

        if (window) *window = {};
        const bool boundDisplay = window && stats.displayKind == PresentationTimeKind::DisplayEstimate;
        std::array<uint64_t, Capacity> sorted, earliest, latest;
        size_t count = 0, bounded = 0;
        for (size_t i = 0; i < m_Size; ++i) {
            const auto& sample = m_Samples[i];
            if (!inWindow(nowUs, sample.submissionUs, WindowUs)) {
                continue;
            }
            ++stats.eligible;
            const bool displayed = sample.displayKind == coverageKind &&
                inWindow(nowUs, sample.displayUs, WindowUs);
            stats.displayed += displayed;
            if (useDisplay && !displayed) continue;

            const uint64_t endUs = useDisplay ? sample.displayUs : sample.submissionUs;
            sorted[count++] = endUs - sample.captureUs;
            stats.uncertaintyUs = (std::max)(stats.uncertaintyUs, addSaturating(sample.clockUncertaintyUs,
                useDisplay ? sample.displayUncertaintyUs : 0));
            if (boundDisplay && sample.displayObservedUs && sample.displayObservedUs <= nowUs) {
                // The matched event cannot precede this frame's Present entry
                // or follow this poll. Expand only for clock/µs quantization;
                // never reflect late polling back across the point estimate.
                const uint64_t error = addSaturating(sample.clockUncertaintyUs, 1);
                const uint64_t submit = sample.submissionUs - sample.captureUs;
                earliest[bounded] = submit - (std::min)(submit, error);
                latest[bounded] = addSaturating(sample.displayObservedUs - sample.captureUs, error);
                ++bounded;
            }
        }

        if (count) {
            std::sort(sorted.begin(), sorted.begin() + count);
            stats.valid = true;
            const size_t median = (count - 1) / 2, p95 = (count * 95 + 99) / 100 - 1;
            stats.medianUs = sorted[median];
            stats.p95Us = sorted[p95];
            if (boundDisplay && bounded == count) {
                // Quantile bounds use the same frames, but the order of the
                // lower, estimated and upper timestamps need not agree.
                std::sort(earliest.begin(), earliest.begin() + count);
                std::sort(latest.begin(), latest.begin() + count);
                *window = {earliest[median], latest[median], earliest[p95], latest[p95], true};
            }
        }
        return stats;
    }

private:
    static constexpr uint64_t WindowUs = 5000000;
    static constexpr uint64_t DisplayFreshnessUs = 2000000;
    // Keep the full five seconds at the CLI's 480 FPS limit.
    static constexpr size_t Capacity = 2560;

    static uint64_t addSaturating(uint64_t a, uint64_t b)
    {
        return a + (std::min)(b, (std::numeric_limits<uint64_t>::max)() - a);
    }

    static bool inWindow(uint64_t nowUs, uint64_t sampleUs, uint64_t windowUs)
    {
        return sampleUs && nowUs >= sampleUs && nowUs - sampleUs < windowUs;
    }

public:
    static bool mapCaptureTime(uint64_t hostUs, int64_t offsetUs, uint64_t& clientUs)
    {
        if (offsetUs < 0) {
            const auto magnitude = static_cast<uint64_t>(-(offsetUs + 1)) + 1;
            if (magnitude >= hostUs) {
                return false;
            }
            clientUs = hostUs - magnitude;
        }
        else {
            const auto offset = static_cast<uint64_t>(offsetUs);
            if (hostUs > (std::numeric_limits<uint64_t>::max)() - offset) {
                return false;
            }
            clientUs = hostUs + offset;
        }
        return true;
    }

private:
    struct Sample {
        uint64_t submissionUs, id, hostStartUs, captureUs, clockUncertaintyUs;
        uint64_t displayUs, displayUncertaintyUs, displayObservedUs;
        bool idValid;
        Vrr13::PresentationTimeKind displayKind;
    };

    std::array<Sample, Capacity> m_Samples;
    std::unordered_set<uint64_t> m_Captures;
    size_t m_Next = 0, m_Size = 0;
    uint64_t m_LastId = 0;
    uint32_t m_Backend = 0;
    bool m_HaveId = false;
};
