#pragma once

#include <stdint.h>

// Same per-present projection for the pacing plugin and the viewer's
// fixed V-Sync telemetry. Call only after matching PresentCount.
static inline uint64_t m7_project_refresh(uint64_t submitted, uint64_t qpc, uint32_t present,
                                          uint32_t sync, uint64_t now, unsigned hz) {
    const uint64_t max_age_us = 100000;
    if (!submitted || hz < 2 || !qpc || qpc > now || now - qpc > max_age_us)
      return 0;

    // DXGI counters are 32-bit and may wrap. Unwrap only the short signed
    // distance between the reported present's refresh and the QPC reference.
    const uint32_t ticks = present - sync;
    const int64_t delta = ticks <= INT32_MAX ? (int64_t)ticks : (int64_t)ticks - (1LL << 32);
    const uint64_t offset = ((uint64_t)(delta < 0 ? -delta : delta) * 1000000 + hz/2) / hz;
    if (offset > max_age_us || (delta < 0 ? offset >= qpc : offset > now - qpc)) return 0;
    const uint64_t refresh = delta < 0 ? qpc - offset : qpc + offset;
    if (refresh < submitted || refresh - submitted > max_age_us || now - refresh > max_age_us) return 0;

    return refresh;
}

#ifdef __cplusplus
#include <algorithm>
#include <array>
#include <cstddef>
#include <cstdint>

// HUD-only estimates for exactly matched DXGI presents. Neither the refresh
// projection nor the unsynchronized observation window is a flip timestamp.
class DxgiRefreshEstimate {
public:
  void reset() { pending = {}; delays = {}; next = 0; }

  void submitted(uint64_t id, uint64_t at) { pending[id % pending.size()] = {id, at}; }

  // With SyncInterval=0 DXGI may report an image that tore mid-refresh.
  // Its refresh QPC is NOT a timestamp for the tear. A successful matched
  // report does put the OS presentation between Present entry and this poll.
  // Return the interval midpoint and retain its full half-width (round up).
  uint64_t matchWindow(uint64_t id, uint64_t observed, uint64_t& radius) {
    radius = 0;
    auto& frame = pending[id % pending.size()];
    if (!frame.at || frame.id != id || observed < frame.at || observed - frame.at > MaxAgeUs)
      return 0;
    radius = (observed - frame.at + 1) / 2;
    const uint64_t midpoint = frame.at + radius;
    accept(frame, midpoint, radius);
    return midpoint;
  }

  uint64_t match(uint64_t id, uint64_t qpc, uint32_t present, uint32_t sync,
                 uint64_t now, unsigned hz, uint64_t& radius) {
    auto& frame = pending[id % pending.size()];
    if (frame.id != id) return 0;
    const auto refresh = m7_project_refresh(frame.at, qpc, present, sync, now, hz);
    if (!refresh) return 0;

    // The projection is a point estimate, but the same matched notification
    // brackets the OS event even if the nominal period or driver QPC is off.
    radius = (std::max)(refresh - frame.at, now - refresh);
    accept(frame, refresh, refresh - frame.at);
    return refresh;
  }

  // Used only by the modeled fallback when the host cannot timestamp capture.
  // Encode zero as 1, and no fresh queue estimate as 0.
  uint32_t medianDelayPlusOne(uint64_t now) const {
    std::array<uint64_t, 64> sorted;
    std::size_t n = 0;
    for (const auto& d : delays)
      if (d.at && d.at <= now && now - d.at < 2000000) sorted[n++] = d.us;
    if (!n) return 0;
    std::nth_element(sorted.begin(), sorted.begin() + (n-1)/2, sorted.begin() + n);
    return uint32_t(sorted[(n-1)/2] + 1);
  }

private:
  static constexpr uint64_t MaxAgeUs = 100000;
  struct Submission { uint64_t id, at; };
  struct Delay { uint64_t at, us; };
  void accept(Submission& frame, uint64_t time, uint64_t delay) {
    delays[next] = {time, delay};
    next = (next + 1) % delays.size();
    frame.at = 0;
  }
  std::array<Submission, 64> pending{};
  std::array<Delay, 64> delays{};
  std::size_t next = 0;
};
#endif
