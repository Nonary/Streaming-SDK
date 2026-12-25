// Paired, virtual-clock video-pacing/1 replay. No controller code is linked here.
// Compare each provider's own accepted deadlines and modeled independent flips;
// the original RTP, arrivals and service costs are common, the schedules are not.
#include "../pacing_provider.h"
#include "../../../modules/client/tests/score_reference.h"
#include "../../../modules/client/qt-vrr/app/streaming/video/ffmpeg-renderers/pacer/vrr/scheduledlead.h"
#include <dlfcn.h>

#include <algorithm>
#include <deque>
#include <fstream>
#include <iomanip>
#include <iostream>
#include <memory>
#include <sstream>
#include <stdexcept>
#include <string>
#include <vector>

namespace {
using Us = uint64_t;
constexpr Us second = 1000000;
// Measure 20 s steady + 30 s under load (shorter than every score history).
// A separate 125 s clean tail times release without diluting the scores. For
// recordings, raw counts span all epochs. The count-based provider reports
// its last rolling window at the last measured flip, before any clean tail.
// Legacy providers only expose their snapshot at the last measured handoff.
constexpr unsigned warm = 20, measure = 50, tail = 125; // Longer than Balanced history to test expiry.

struct Plugin {
    std::unique_ptr<void, int (*)(void*)> module;
    const M7PacingV1* api;
    explicit Plugin(const char* path) : module(dlopen(path, RTLD_NOW | RTLD_LOCAL), dlclose) {
        if (!module) throw std::runtime_error(dlerror());
        auto query = reinterpret_cast<M7GetPacingV1>(dlsym(module.get(), "m7_get_pacing_v1"));
        if (!query || !m7_pacing_compatible(api = query()))
            throw std::runtime_error(std::string("Not a video-pacing/1 provider: ") + path);
    }
};

// Windows launcher presets, plus a narrower band with the other knobs fixed.
struct Profile {
    const char* name;
    int allowance, goal, history, tolerance;
};
constexpr Profile low{"low", 500, 9900, 60, 500}, balanced{"balanced", 1000, 9950, 120, 500},
    smooth{"smooth", 4000, 9995, 300, 500}, tight{"tight", 1000, 9950, 120, 200};
struct Input {
    M7FrameMeta meta;
    Us decode, prepare, epoch;
};
using Trace = std::vector<Input>;

enum class Load { Clean, Alternating, Spikes, Large, Recorded };
Trace generate(unsigned fps, Load load) {
    Trace rows;
    Us assembled = 0;
    for (unsigned i = 0; i < fps * (measure + (load == Load::Clean ? 0 : tail)); ++i) {
        const Us slot = (i * second + fps / 2) / fps;
        const Us first = 10000000 + slot;
        Us jitter = 0;
        if (i >= warm * fps && i < measure * fps) {
            if (load == Load::Alternating && i % 2) jitter = 420;
            if (load == Load::Spikes || load == Load::Large)
                jitter = i % 11 == 1 ? (load == Load::Large ? 7000 : 2600) : (i * 137) % 200;
        }
        assembled = std::max(assembled + 1, first + 1700 + jitter);
        const auto rtp = uint32_t(0xffff0000ULL + (slot * 9 + 50) / 100);
        rows.push_back({{{i + 1, rtp, 1, 0}, first, assembled, 0, 0, 0, 0}, 1800, 250, 1});
    }
    return rows;
}

// Append-only frames.csv from the 120 Hz Windows scheduled VRR recorder. Keep
// source tags and measured decode/preparation durations, not the old decoder
// queue, targets, submission waits or display outcomes. No private logs bundled.
Trace recording(const char* path) {
    std::ifstream file(path);
    std::string line;
    const std::string header = "frame,sequence,rtp,decoded_us,target_us,submitted_us,immediate,adaptive_eligible,"
                               "result,epoch,receive_us,reassembled_us,decode_submit_us,lost_packets,fixed_mode,"
                               "period_us,present_id,prepared_us,";
    if (!std::getline(file, line) || line.compare(0, header.size(), header))
        throw std::runtime_error(std::string("Cannot read extended frames.csv: ") + path);
    Trace rows;
    unsigned skipped = 0;
    while (std::getline(file, line)) {
        std::istringstream row(line);
        std::string f[18];
        for (auto& field : f)
            if (!std::getline(row, field, ',')) throw std::runtime_error("Truncated frames.csv row");
        if (f[8] != "0") {
            ++skipped;
            continue;
        } // no preparation cost on failed presents
        const auto number = [&](int i) -> Us { return std::stoull(f[i]); };
        const Us receive = number(10), assembled = number(11), start = number(12);
        const Us decoded = number(3), prepared = number(17);
        if (f[7] != "1" || !f[14].empty() || number(15) != 8333 || !receive || receive > assembled ||
            assembled > start || start > decoded || decoded > prepared)
            throw std::runtime_error("Expected complete scheduled VRR 120 Hz frame timings");
        const M7FrameMeta meta{
            {uint32_t(number(1)), uint32_t(number(2)), 1, 0}, receive, assembled, 0, uint32_t(number(13)), 0, 0};
        rows.push_back({meta, decoded - start, prepared - decoded, number(9)});
    }
    if (!file.eof() || rows.size() < 3) throw std::runtime_error("Incomplete frames.csv");
    std::cerr << path << ": " << rows.size() << " recorded inputs, " << skipped
              << " failed records excluded; re-modeling 116/120 VRR, not measuring panel output\n";
    return rows;
}

// Two adjacent intervals (three consecutive pictures), inclusive band. No RTP
// comparison, duration weighting, smoothing or discount for unavoidable misses.
struct Score {
    Us last = 0, gap = 0, worst = 0;
    size_t pairs = 0, failed = 0;
    bool observe(Us stamp, Us tolerance, bool adjacent) {
        if (!adjacent) last = gap = 0;
        if (last && stamp <= last) throw std::runtime_error("Non-monotonic presentation");
        const Us next = last ? stamp - last : 0;
        const Us change = gap ? std::max(gap, next) - std::min(gap, next) : 0;
        pairs += gap != 0;
        failed += change > tolerance;
        worst = std::max(worst, change);
        last = stamp;
        gap = next;
        return change <= tolerance;
    }
    double percent() const { return 100.0 * (pairs - failed) / pairs; }
};

bool replay(const M7PacingV1& api, bool candidate, const std::string& name, const Trace& rows, Load load,
            unsigned fps, unsigned hz, Profile profile) {
    const int32_t settings[]{1, profile.allowance, profile.goal, profile.history, profile.tolerance, 1};
    const unsigned request = hz - 4;
    std::unique_ptr<Policy, void (*)(Policy*)> session(api.open(request, hz, 1, 1, 1, 0, settings), api.close);
    auto* p = session.get();
    if (!p) throw std::runtime_error("Cannot open scheduled VRR");
    const Us refresh = second / hz, lead = m7_vrr_submission_lead_us(refresh);
    const size_t end = load == Load::Recorded ? rows.size() : measure * fps;
    struct Flip {
        Us id, at;
    };
    std::deque<Flip> pending;
    M7PolicyStats stats{}, report{};
    M7PacingScore counts{};
    HandoffReference measured;
    const bool hasSchedule = m7_pacing_has_intended_interval(&api);
    bool counted = false;
    auto feedback = [&](Us now) {
        while (!pending.empty() && pending.front().at <= now) {
            const auto flip = pending.front();
            api.displayed(p, flip.id, flip.at, now);
            if (flip.id == end) {
                counted = m7_pacing_score(&api, p, now, &counts);
                // Sample severity at the same boundary as the counts, before
                // the clean recovery tail starts changing the measured score.
                if (counted && counts.display && hasSchedule) {
                    measured.expire(now, second * profile.history);
                    api.snapshot(p, now, &report, nullptr, 0);
                }
            }
            pending.pop_front();
        }
    };
    Us available = 0, shown = 0, sum = 0, peak = 0, pressurePeak = 0;
    Score accepted, display, recovery;
    std::vector<Us> latency;
    size_t stableFrom = end, drops = 0;
    bool continuous = false;
    for (size_t i = 0; i < rows.size(); ++i) {
        const auto& input = rows[i];
        if (i && input.epoch != rows[i - 1].epoch) {
            feedback(shown);
            api.reset(p);
            continuous = false;
            available = shown = 0;
        }
        auto frame = input.meta;
        frame.decode_submit_us = std::max(available, frame.reassembled_us + 100);
        const Us decoded = frame.decode_submit_us + input.decode, ready = decoded + input.prepare;
        feedback(decoded);
        int latch = 0;
        const bool busy = pending.size() >= 5; // Composition has five buffers
        const Us now = std::min(ready, decoded + 10);
        const Us target = busy ? 0 : api.plan(p, &frame, decoded, now, &latch);
        if (busy || target > ready + M7_VRR_QUEUE_HORIZON_US) {
            if (!busy) api.reset(p);
            available = ready;
            continuous = false;
            if (i < end)
                ++drops;
            else
                stableFrom = i + 1;
            continue;
        }
        if (target < now) throw std::runtime_error("Invalid target");
        api.prepared(p, decoded, ready);
        // Serial decode, guarded enqueue, 1 ms upload, one panel refresh floor.
        const Us submitted = std::max(ready + 10, target - lead);
        api.commit(p, i + 1, submitted, 1, latch, target);
        const Us intended = hasSchedule ? api.intended_interval(p) : 0;
        available = submitted + 200;
        const Us handoff = std::max(target, submitted);
        shown = std::max({handoff, submitted + 1000, shown + refresh});
        pending.push_back({i + 1, shown});
        api.snapshot(p, submitted, &stats, nullptr, 0);
        if (!stats.active || stats.applied_us > stats.cap_us || stats.quality_ppm > 1000000 ||
            stats.goal_ppm != Us(profile.goal) * 100 || stats.tolerance_us != Us(profile.tolerance))
            throw std::runtime_error("Invalid scheduled VRR snapshot");
        const bool adjacent = continuous && frame.tags[0] - rows[i - 1].meta.tags[0] == 1;
        continuous = true;
        if (i < end) {
            accepted.observe(handoff, profile.tolerance, adjacent);
            display.observe(shown, profile.tolerance, adjacent);
            // Keep raw adjacent-interval variation in the CSV. The provider
            // scores each measured flip interval against its own committed
            // source interval, including zero on a cadence discontinuity.
            if (hasSchedule && load != Load::Recorded)
                measured.record(shown, intended, profile.tolerance, second * profile.history);
            latency.push_back(shown - frame.receive_us);
            sum += stats.applied_us;
            peak = std::max(peak, stats.applied_us);
            if (fps && i >= warm * fps) pressurePeak = std::max(pressurePeak, stats.applied_us);
            report = stats;
            recovery = display;
        } else if (!recovery.observe(shown, profile.tolerance, adjacent) || stats.applied_us > 250) {
            stableFrom = i + 1;
        }
    }
    feedback(shown);
    if (!accepted.pairs || !report.evaluated_us) throw std::runtime_error("No pacing evidence");
    std::sort(latency.begin(), latency.end());
    // Recovery is the start of a sustained clean tail (at least one second),
    // with <=250 us reserve and flip variation in band. -1 means not recovered.
    const bool recovered = stableFrom + fps <= rows.size();
    const auto n = latency.size();
    std::cout << name << ',' << (candidate ? "new" : "old") << ',' << (fps ? std::to_string(fps) : "") << ','
              << request << ',' << hz << ',' << profile.name << ',' << profile.tolerance << ',' << end << ',' << n
              << ',' << drops << ',' << accepted.pairs << ',' << accepted.failed << ',' << accepted.percent() << ','
              << display.failed << ',' << display.percent() << ',';
    std::cout << report.quality_ppm / 10000. << ',' << report.evaluated_us << ',' << double(sum) / n << ',' << peak << ',' << report.cap_us << ','
              << (fps ? std::to_string(pressurePeak) : "") << ',' << latency[(n - 1) / 2] << ','
              << latency[(95 * n + 99) / 100 - 1] << ',' << accepted.worst << ',' << display.worst << ',';
    if (rows.size() > end) std::cout << (recovered ? 1000.0 * (stableFrom - end) / fps : -1.0);
    std::cout << ',' << stats.applied_us;
    if (counted)
        std::cout << ',' << (counts.display ? "display" : "handoff") << ',' << counts.eligible << ','
                  << counts.failed << ',' << counts.unavoidable << ',' << counts.matched << ',' << counts.accepted;
    else std::cout << ",,,,,,";
    std::cout << '\n';

    if (!candidate || load == Load::Recorded) return true;
    const char* failure = nullptr;
    if (drops || accepted.pairs != end - 2 || report.evaluated_us < 45 * second)
        failure = "missing synthetic frames or coverage";
    if (!counted || !counts.display || counts.matched != end)
        failure = "missing synthetic display feedback";
    else if (hasSchedule) {
        // History includes startup and unscored gaps. Only eligible intervals
        // contribute to severity. A miss must never round up to perfection.
        if (measured.elapsed < 45 * second || counts.unavoidable ||
            counts.eligible != measured.pairs.size() || counts.failed != measured.misses ||
            report.evaluated_us != counts.history_us || counts.window_us != second * profile.history) {
            failure = "scheduled coverage disagrees with independent synthetic flips";
        } else {
            const Us goal = Us(profile.goal) * 100;
            Us expected = measured.ppm();
            if (measured.misses && expected == 1000000) --expected;
            if (expected >= goal && measured.penalty * 1000000 > double(1000000 - goal) * measured.elapsed)
                expected = goal - 1;
            if (report.quality_ppm != expected)
                failure = "scheduled severity disagrees with independent synthetic flips";
        }
    } else if (counts.eligible + counts.unavoidable != display.pairs ||
               counts.failed + counts.unavoidable != display.failed) {
        failure = "legacy jitter counts disagree with independent synthetic flips";
    }
    if (load == Load::Clean && (accepted.percent() < 99 || display.percent() < 99 || report.quality_ppm < 990000 ||
                                stats.applied_us > 250))
        failure = "clean cadence did not settle";
    if (load == Load::Large && profile.allowance == balanced.allowance && (pressurePeak < 1000 || !recovered))
        failure = "missing response to recoverable spikes or release";
    if (failure) std::cerr << name << ' ' << fps << '/' << hz << ' ' << profile.name << ": " << failure << '\n';
    return !failure;
}
} // namespace

int main(int argc, char** argv) try {
    if (argc < 3) {
        std::cerr << "usage: " << argv[0] << " OLD.so NEW.so [frames.csv ...]\n";
        return 2;
    }
    Score check;
    for (Us at : {100, 1100, 2600, 3599}) check.observe(at, 500, true);
    if (check.pairs != 2 || check.failed != 1 || check.worst != 501)
        throw std::runtime_error("Independent tolerance boundary check failed");
    const Plugin old(argv[1]), candidate(argv[2]);
    unsigned failures = 0;
    std::cout
        << std::fixed << std::setprecision(4)
        << "case,provider,source_fps,request_fps,hz,preset,tolerance_us,input,accepted,drops,pairs,failed,raw_pct,"
           "flip_failed,flip_pct,reported_pct,evaluated_us,avg_buffer_us,max_buffer_us,end_cap_us,pressure_peak_us,"
           "rx_flip_p50_us,rx_flip_p95_us,worst_us,flip_worst_us,recovery_ms,end_buffer_us,score_source,"
           "eligible,preventable,unavoidable,window_matched,window_accepted\n";
    auto pair = [&](const std::string& name, const Trace& rows, Load load, unsigned fps, unsigned hz,
                    Profile profile) {
        replay(*old.api, false, name, rows, load, fps, hz, profile);
        if (!replay(*candidate.api, true, name, rows, load, fps, hz, profile)) ++failures;
    };
    struct Case {
        unsigned fps, hz;
        Profile profile;
    };
    constexpr Case cases[] = {{60, 120, balanced}, {116, 120, low},   {116, 120, balanced},
                              {116, 120, smooth},  {116, 120, tight}, {138, 144, balanced}};
    for (const auto& [fps, hz, profile] : cases) {
        pair("clean", generate(fps, Load::Clean), Load::Clean, fps, hz, profile);
        pair("spikes", generate(fps, Load::Spikes), Load::Spikes, fps, hz, profile);
    }
    for (auto profile : {balanced, tight})
        pair("alternating", generate(116, Load::Alternating), Load::Alternating, 116, 120, profile);
    // Identical 7 ms spikes exceed the low cap (4.31 ms) but fit one frame (8.62 ms).
    const auto large = generate(116, Load::Large);
    pair("over-cap", large, Load::Large, 116, 120, low);
    pair("recoverable", large, Load::Large, 116, 120, balanced);
    for (int i = 3; i < argc; ++i) {
        const auto trace = recording(argv[i]);
        for (auto profile : {low, balanced, smooth, tight})
            pair("recorded-" + std::to_string(i - 2), trace, Load::Recorded, 0, 120, profile);
    }
    return failures != 0;
} catch (const std::exception& e) {
    std::cerr << "tolerance replay: " << e.what() << '\n';
    return 1;
}
