// Graph geometry, ranges, legends and series from Moonlight Qt overlaymanager.cpp
// (revision 4c64ebf9). Replace only the SDL_ttf/pixel primitives with a canvas supplied
// by the renderer. No plugin receives a device, texture or pacing callback.
#include "qt-vrr/app/streaming/video/performancestats.h"

struct GraphColor { unsigned r,g,b,a; unsigned rgb() const { return r | (g<<8) | (b<<16); } };
static int drawTimingGraph(const Overlay::TimingGraphSnapshot& snapshot, const M7GraphCanvas& canvas, int stroke) {
    using namespace Overlay;
    const auto& points = snapshot.points;
    using Layout = TimingGraphLayout;
    const size_t first = points.size() > size_t(Layout::Frames) ? points.size() - Layout::Frames : 0;
    const size_t count = points.size() - first;
    if (count < 2) return 0;
    const auto S = [](double value) { return int(std::lround(value)); };

    std::array<uint64_t, Layout::Frames> planned{};
    size_t plannedCount = 0;
    for (size_t i = first; i < points.size(); ++i) {
        uint64_t interval;
        if (timingGraphInterval(points, i, TimingGraphLane::Target, interval)) planned[plannedCount++] = interval;
    }
    uint64_t nominal = 8333;
    if (plannedCount) {
        auto middle = planned.begin() + plannedCount / 2;
        std::nth_element(planned.begin(), middle, planned.begin() + plannedCount);
        nominal = *middle; // Axis placement only; plotted intervals stay raw.
    }
    const double minimum = std::max(0.0, double(nominal) - Layout::RadiusUs);
    const double maximum = double(nominal) + Layout::RadiusUs;

    const int height = Layout::Height;
    const GraphColor planColor{190, 198, 210, 255}, submitColor{65, 215, 250, 255};
    const GraphColor displayColor{245, 110, 220, 255}, labelColor{225, 230, 235, 255};
    const GraphColor gridColor{45, 53, 65, 255}, referenceColor{105, 113, 125, 255}, clipColor{255, 95, 65, 255};
    const auto label = [&](const char* value, int x, int y, GraphColor c) {
        canvas.label(canvas.ctx, value, x, y, c.rgb());
    };
    const auto line = [&](int x, int y, int xx, int yy, GraphColor c, int stroke=1) {
        canvas.line(canvas.ctx, x,y,xx,yy,c.rgb(),stroke);
    };
    char caption[160];
    std::snprintf(caption, sizeof(caption), "Frametimes: %zu frames, reference %.2f ms%s", count, nominal / 1000.0,
                  snapshot.intervalPolicy ? " | X: handoff failure" : "");
    label(caption, S(10), S(4), labelColor);
    label("ms", S(14), S(28), labelColor);

    const int left = S(Layout::Left), right = S(Layout::Width - Layout::RightMargin);
    const auto xAt = [&](size_t i) {
        return left + int((i - first + Layout::Frames - count) * size_t(right - left) / (Layout::Frames - 1));
    };
    const TimingGraphLane lanes[Layout::Lanes] = {TimingGraphLane::Target, TimingGraphLane::Submit, TimingGraphLane::Display};
    const GraphColor colors[Layout::Lanes] = {planColor, submitColor, displayColor};
    const char* names[Layout::Lanes] = {"Planned cadence", "Client submissions", "Display events"};
    // DXGI's matched refresh is useful measured timing, but it does not
    // timestamp an interval-zero flip in the middle of active scanout.
    for (auto it = points.rbegin(); it != points.rend(); ++it) {
        if (it->generation != points.back().generation) break;
        if (!it->displayUs) continue;
        if (it->displayKind == TimingGraphDisplayKind::ConfirmedRefresh)
            names[2] = "Display refresh (DXGI)";
        break;
    }
    for (int lane = 0; lane < Layout::Lanes; ++lane) {
        const int top = S(Layout::plotTop(lane)), bottom = S(Layout::plotBottom(lane));
        const auto yAt = [&](double v) {
            return int(std::lround(bottom - (std::clamp(v, minimum, maximum) - minimum) / (maximum - minimum) * (bottom - top)));
        };
        size_t valid = 0;
        double latest = 0, peak = 0;
        for (size_t i = first; i < points.size(); ++i) {
            uint64_t interval;
            if (!timingGraphInterval(points, i, lanes[lane], interval)) continue;
            latest = double(interval); peak = std::max(peak, latest); ++valid;
        }
        if (!valid) std::snprintf(caption, sizeof(caption), "%s: unavailable", names[lane]);
        else if (lanes[lane] == TimingGraphLane::Display)
            std::snprintf(caption, sizeof(caption), "%s: %.2f ms, %zu matched, peak %.2f", names[lane], latest / 1000.0, valid, peak / 1000.0);
        else std::snprintf(caption, sizeof(caption), "%s: %.2f ms, peak %.2f", names[lane], latest / 1000.0, peak / 1000.0);
        label(caption, left, S(Layout::titleTop(lane)), colors[lane]);
        for (int tick = 0; tick <= 2; ++tick) {
            const double v = minimum + (maximum - minimum) * tick / 2;
            const int y = yAt(v);
            line(left, y, right, y, gridColor);
            char number[32]; std::snprintf(number, sizeof(number), "%.1f", v / 1000.0);
            label(number, S(8), y - S(8), labelColor);
        }
        const int referenceY = yAt(double(nominal));
        for (int x = left; x < right; x += S(8)) line(x, referenceY, std::min(x + S(3), right), referenceY, referenceColor);

        bool havePrevious = false;
        int previousX = 0, previousY = 0;
        for (size_t i = first; i < points.size(); ++i) {
            uint64_t interval;
            if (!timingGraphInterval(points, i, lanes[lane], interval)) { havePrevious = false; continue; }
            const double v = double(interval);
            const bool hitch = lanes[lane] == TimingGraphLane::Submit && points[i].clientTimingHitch;
            const bool flat = !hitch && std::abs(v - double(nominal)) <= Layout::FlatUs;
            const int x = xAt(i), y = yAt(flat ? double(nominal) : v);
            if (havePrevious) line(previousX, previousY, x, y, colors[lane], stroke);
            else line(x, y, x + 1, y, colors[lane], stroke);
            if (v < minimum || v > maximum) {
                const int inward = v > maximum ? S(4) : -S(4);
                line(x - S(3), y, x, y + inward, clipColor);
                line(x, y + inward, x + S(3), y, clipColor);
            }
            if (hitch) {
                line(x - S(3), y - S(3), x + S(3), y + S(3), clipColor, stroke);
                line(x - S(3), y + S(3), x + S(3), y - S(3), clipColor, stroke);
            }
            previousX = x; previousY = y; havePrevious = true;
        }
    }
    // The input lane uses signed offsets from the cadence slot rather than
    // intervals. Keep its own axis: network delivery can be several ms early,
    // and the actual buffer allowance varies independently of frame rate.
    const GraphColor networkColor{255, 185, 70, 255}, decodeColor{160, 145, 255, 255};
    const GraphColor bufferColor{85, 225, 135, 255}, outputColor{135, 145, 160, 255};
    double inputMinimum = -2000, inputMaximum = 2000;
    const auto& latestPoint = points.back();
    const bool adaptiveInput = latestPoint.inputPercentileEnabled;
    const auto latestInput = bufferGraphSample(latestPoint);
    const auto hitchThresholdUs = [](const TimingGraphPoint& point) {
        const auto tolerance = point.inputPercentileEnabled ? point.inputToleranceUs : point.toleranceUs;
        return double(point.bufferUs) + double(tolerance);
    };
    const GraphColor targetColor{245, 230, 90, 255};
    for (size_t i = first; i < points.size(); ++i) {
        const auto s = bufferGraphSample(points[i]);
        if (!s.valid) continue;
        inputMaximum = std::max(inputMaximum, hitchThresholdUs(points[i]));
        if (points[i].inputPercentileEnabled) inputMaximum = std::max(inputMaximum, double(points[i].inputTargetUs));
        const auto include = [&](double v) {
            inputMinimum = std::min(inputMinimum, v);
            inputMaximum = std::max(inputMaximum, v);
        };
        if (s.producerValid) include(s.producerUs);
        if (s.networkValid) include(s.networkUs);
        if (s.readyValid) include(s.decoderReadyUs);
        else if (s.outputValid) include(s.decoderOutputUs);
    }
    inputMinimum = std::floor(inputMinimum / 1000) * 1000;
    inputMaximum = std::ceil(inputMaximum / 1000) * 1000;
    const int inputTop = S(Layout::plotTop(Layout::BufferLane));
    const int inputBottom = S(Layout::plotBottom(Layout::BufferLane));
    const auto inputY = [&](double v) {
        return int(std::lround(inputBottom - (std::clamp(v, inputMinimum, inputMaximum) - inputMinimum) /
                               (inputMaximum - inputMinimum) * (inputBottom - inputTop)));
    };
    if (latestPoint.netInputRequired) {
        if (!latestInput.producerValid)
            std::snprintf(caption, sizeof(caption), "Net input need: not measured");
        else
            std::snprintf(caption, sizeof(caption), "Net input need: %.2f ms / %.2f ms buffer (%s)",
                          latestInput.producerUs / 1000, latestInput.bufferUs / 1000,
                          latestInput.producerAbsorbed() ? "covered" : "late");
    }
    else if (adaptiveInput) {
        if (!latestInput.producerValid)
            std::snprintf(caption, sizeof(caption), latestInput.valid ? "Frame lateness: not measured (timing/capacity unqualified)" :
                          "Frame lateness: not measured (source timing unavailable)");
        else if (latestInput.producerAbsorbed())
            std::snprintf(caption, sizeof(caption), "Frame lateness: covered (%.2f / %.2f ms)",
                          latestInput.producerUs / 1000, latestInput.bufferLimitUs / 1000);
        else
            std::snprintf(caption, sizeof(caption), "Frame lateness: exceeds allowance by %.2f ms",
                          (latestInput.producerUs - latestInput.bufferLimitUs) / 1000);
    }
    else if (!latestInput.valid)
        std::snprintf(caption, sizeof(caption), "Stage readiness / buffer: unavailable");
    else if (!latestInput.readyValid)
        std::snprintf(caption, sizeof(caption), "Stage readiness: decoder completion unknown");
    else if (latestInput.absorbed())
        std::snprintf(caption, sizeof(caption), "Stage readiness: covered (%.2f / %.2f ms)",
                      latestInput.decoderReadyUs / 1000, latestInput.bufferUs / 1000);
    else
        std::snprintf(caption, sizeof(caption), "Stage readiness: exceeds buffer by %.2f ms",
                      (latestInput.decoderReadyUs - latestInput.bufferUs) / 1000);
    label(caption, left, S(Layout::titleTop(Layout::BufferLane)), labelColor);
    for (int tick = 0; tick <= 2; ++tick) {
        const double v = inputMinimum + (inputMaximum - inputMinimum) * tick / 2;
        const int y = inputY(v);
        line(left, y, right, y, gridColor);
        char number[32]; std::snprintf(number, sizeof(number), "%.1f", v / 1000);
        label(number, S(8), y - S(8), labelColor);
    }
    for (int x = left; x < right; x += S(8))
        line(x, inputY(0), std::min(x + S(3), right), inputY(0), referenceColor);

    const GraphColor allowanceColor{145, 225, 180, 255};
    const GraphColor inputColors[] = {networkColor, decodeColor, outputColor, targetColor, bufferColor, allowanceColor};
    const auto drawInputSeries = [&](int series) {
        bool havePrevious = false;
        int previousX = 0, previousY = 0;
        for (size_t i = first; i < points.size(); ++i) {
            const auto& point = points[i];
            const auto sample = bufferGraphSample(point);
            const bool adaptive = point.inputPercentileEnabled;
            const bool valid = sample.valid && (series == 0 ? sample.networkValid :
                series == 1 ? (adaptive ? sample.producerValid : sample.readyValid) :
                series == 2 ? (adaptive ? sample.readyValid || sample.outputValid : sample.outputValid && !sample.readyValid) :
                series == 3 ? adaptive && point.inputTargetValid :
                series == 5 ? hitchThresholdUs(point) > sample.bufferUs : true);
            if (!valid) { havePrevious = false; continue; }
            if (point.breakBefore) havePrevious = false;
            const double v = series == 0 ? sample.networkUs :
                series == 1 ? (adaptive ? sample.producerUs : sample.decoderReadyUs) :
                series == 2 ? (sample.readyValid ? sample.decoderReadyUs : sample.decoderOutputUs) :
                series == 3 ? double(point.inputTargetUs) : series == 5 ? hitchThresholdUs(point) : sample.bufferUs;
            const int x = xAt(i), y = inputY(v);
            if (series != 5 || (i - first) % 2 == 0) {
                if (havePrevious) line(previousX, previousY, x, y, inputColors[series], series == 5 ? 1 : stroke);
                else line(x, y, x + 1, y, inputColors[series], series == 5 ? 1 : stroke);
            }
            previousX = x; previousY = y; havePrevious = true;
        }
    };
    for (int series = 0; series < 4; ++series) drawInputSeries(series);
    drawInputSeries(5); // Tolerance allowance is distinct from actual buffer delay.
    // Input misses are distinct from the submit lane's handoff failures.
    for (size_t i = first; i < points.size(); ++i) {
        const auto& point = points[i];
        const auto sample = bufferGraphSample(point);
        if (!sample.producerValid) continue;
        const double latenessUs = sample.producerUs;
        if (point.netInputRequired ? !sample.producerMissed() :
            (latenessUs <= sample.bufferUs || latenessUs < hitchThresholdUs(point))) continue;
        const int x = xAt(i), y = inputY(latenessUs);
        line(x - S(2), y - S(2), x + S(2), y + S(2), clipColor, stroke);
        line(x - S(2), y + S(2), x + S(2), y - S(2), clipColor, stroke);
    }
    // Dense exact crossings can round to the same pixel as the buffer.
    // Keep the allowance visible without erasing the X arms above/below it.
    drawInputSeries(4);
    const int legendY = inputBottom + S(8);
    label("Network", left, legendY, networkColor);
    label(latestPoint.netInputRequired ? "Net input need" : adaptiveInput ? "Frame lateness" : "Decode ready", left + S(130), legendY, decodeColor);
    label(adaptiveInput ? "Ready/output" : "Output only", left + S(325), legendY, outputColor);
    label("Buffer", left + S(490), legendY, bufferColor);
    if (adaptiveInput) label("Target", left + S(590), legendY, targetColor);
    std::snprintf(caption, sizeof(caption), adaptiveInput ?
        "Buffer budget %.2f ms | Learned target %.2f ms%s%s" : "Buffer budget %.2f ms | Request %.2f ms%s%s",
        latestPoint.bufferUs / 1000.0,
        (adaptiveInput ? latestPoint.inputTargetUs : latestPoint.requestedBufferUs) / 1000.0,
        adaptiveInput && !latestPoint.inputTargetValid ? " (learning)" : "",
        latestPoint.inputTargetValid && latestPoint.inputTargetCapped ? " (capped)" : "");
    label(caption, S(10), height - S(180), labelColor);
    std::snprintf(caption, sizeof(caption), "Retiming %.2f ms (smoothing/recovery) | Total %.2f ms",
        latestPoint.extraDelayUs / 1000.0,
        (latestPoint.bufferUs + latestPoint.extraDelayUs) / 1000.0);
    label(caption, S(10), height - S(160), labelColor);
    if (adaptiveInput)
        std::snprintf(caption, sizeof(caption), "Dashed stage limit %.2f ms | VRR credit %.2f ms | X: late input",
                      hitchThresholdUs(latestPoint) / 1000.0, latestPoint.inputVrrHeadroomUs / 1000.0);
    else
        std::snprintf(caption, sizeof(caption), "Dashed input allowance %.2f ms (buffer + tolerance)",
                      hitchThresholdUs(latestPoint) / 1000.0);
    label(caption, S(10), height - S(140), labelColor);
    if (adaptiveInput) {
        char coverage[32];
        if (latestPoint.inputSamples)
            std::snprintf(coverage, sizeof(coverage), "%.2f%%",
                100.0 * (latestPoint.inputSamples - std::min(latestPoint.inputSamples, latestPoint.inputMissed)) / latestPoint.inputSamples);
        else std::snprintf(coverage, sizeof(coverage), "N/A");
        std::snprintf(caption, sizeof(caption), "Input coverage (%llus) %s | %llu/%llu missed",
            static_cast<unsigned long long>((latestPoint.inputCoverageWindowUs ?
                latestPoint.inputCoverageWindowUs : latestPoint.inputWindowUs) / 1000000), coverage,
            static_cast<unsigned long long>(latestPoint.inputMissed),
            static_cast<unsigned long long>(latestPoint.inputSamples));
        label(caption, S(10), height - S(120), labelColor);
    }
    else label("Gray: output only when decoder readiness is unknown.", S(10), height - S(120), labelColor);
    const auto& hitches = snapshot.hitches;
    std::snprintf(caption, sizeof(caption), "Stage >%.2f ms (2m): covered %llu | late %llu",
        hitches.toleranceUs / 1000.0,
        static_cast<unsigned long long>(hitches.absorbed), static_cast<unsigned long long>(hitches.missed));
    label(caption, S(10), height - S(100), labelColor);
    std::snprintf(caption, sizeof(caption), "Stage unknown %llu | Worst excess %.2f ms | Measured %.0f%%",
        static_cast<unsigned long long>(hitches.unknown), hitches.worstExcessUs / 1000.0,
        hitches.observedFrames ? hitches.measuredFrames * 100.0 / hitches.observedFrames : 0.0);
    label(caption, S(10), height - S(80), labelColor);

    if (snapshot.intervalPolicy) {
        // Use the full panel width for the score and six-digit sample counts.
        if (snapshot.pacing.goal_ppm) {
            const PerformanceStats::ScoreText score(snapshot.score, snapshot.pacing);
            label(score.heading, S(10), height - S(60), submitColor);
            label(score.counts, S(10), height - S(40), labelColor);
            label(score.history, S(10), height - S(20), labelColor);
            label(score.raw, S(10), height, labelColor);
        }

        const auto& present = snapshot.present;
        const auto fresh = [nowUs = snapshot.nowUs](uint64_t atUs) {
            return atUs && nowUs >= atUs && nowUs - atUs <= 1000000;
        };
        if (present.intervals && fresh(present.lastObservedUs)) {
            std::snprintf(caption, sizeof(caption),
                          "Present timing issues (30s): %.2f%%, %llu hitches, max +%.1fms",
                          present.issuePercent(),
                          static_cast<unsigned long long>(present.hitches), present.worstAddedUs / 1000.0);
        }
        else {
            std::snprintf(caption, sizeof(caption), "Present timing issues (30s): %s",
                          fresh(present.lastPausedUs) ? "paused below VRR range" : "N/A");
        }
        label(caption, S(10), height + S(20), displayColor);
    }
    return height + (snapshot.intervalPolicy ? Layout::DiagnosticsHeight : 0);
}
