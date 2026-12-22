#include "src/platform/windows/display_helper_v2/operations.h"

namespace {
  using namespace display_helper::v2;
  using Callback = int (*)(void *);

  // The Linux broker owns the transaction that creates and removes this
  // connector. Its lease baseline is disconnected. This adapter may only
  // apply or verify the mode of that one connector while the lease is held.
  class OwnedOutput final : public IDisplaySettings {
  public:
    OwnedOutput(void *context, Callback apply, Callback verify)
      : context_(context), apply_(apply), verify_(verify) {}

    ApplyStatus apply(const SingleDisplayConfiguration &) override {
      return apply_(context_) == 0 ? ApplyStatus::Ok : ApplyStatus::Fatal;
    }

    bool configuration_matches(const SingleDisplayConfiguration &) override {
      return verify_(context_) == 0;
    }

    ApplyStatus apply_topology(const ActiveTopology &) override { return ApplyStatus::InvalidRequest; }
    EnumeratedDeviceList enumerate(display_device::DeviceEnumerationDetail) override { return {}; }
    ActiveTopology capture_topology() override { return {}; }
    Snapshot capture_snapshot() override { return {}; }
    bool validate_topology(const ActiveTopology &) override { return false; }
    bool apply_snapshot(const Snapshot &) override { return false; }
    bool snapshot_matches_current(const Snapshot &) override { return false; }
    bool set_display_origin(const std::string &, const display_device::Point &) override { return false; }
    bool is_topology_same(const ActiveTopology &left, const ActiveTopology &right) override { return left == right; }

  private:
    void *context_;
    Callback apply_, verify_;
  };
}

// Rust owns the callbacks and their context until this blocking invocation
// returns. The engine borrows them synchronously on the calling thread.
extern "C" int vibeshine_display_engine_v2_prepare(
  void *context, Callback apply_mode, Callback verify_mode,
  std::uint32_t connector, std::uint32_t width, std::uint32_t height,
  std::uint32_t refresh_millihz, std::uint32_t timeout_ms) noexcept {
  using namespace display_helper::v2;
  try {
    OwnedOutput display(context, apply_mode, verify_mode);
    SystemClock clock;
    CancellationSource cancellation;
    ApplyRequest request;
    request.deadline = clock.now() + std::chrono::milliseconds(timeout_ms);
    request.configuration = SingleDisplayConfiguration {
      .m_device_id = "Virtual-" + std::to_string(connector),
      .m_device_prep = SingleDisplayConfiguration::DevicePreparation::EnsureActive,
      .m_resolution = display_device::Resolution {width, height},
      .m_refresh_rate = display_device::Rational {refresh_millihz, 1000},
      .m_hdr_state = display_device::HdrState::Disabled,
    };
    ApplyOperation apply(display, clock);
    const auto applied = apply.run(request, cancellation.token());
    if (applied.status != ApplyStatus::Ok) {
      return 1;
    }
    VerificationOperation verify(display, clock);
    return verify.run(request, {}, applied.resolved_target, cancellation.token()) ? 0 : 2;
  } catch (...) {
    return 3;
  }
}
