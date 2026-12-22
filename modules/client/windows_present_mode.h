#pragma once

// Backend-private ml_dxgi_open argument; matches video::Ullm in Rust.
enum { M7_ULLM_OFF, M7_ULLM_SCHEDULED, M7_COMPOSITION_CONTROL = 3 };

typedef enum {
  M7_DXGI_FIXED,
  M7_DXGI_VRR_GUARDED,
  M7_DXGI_VRR_TEARING,
  M7_COMPOSITION_VRR,
  M7_COMPOSITION_FIXED,
} M7PresentMode;

static inline int m7_mode_uses_vrr(M7PresentMode mode) {
  return mode == M7_DXGI_VRR_GUARDED || mode == M7_DXGI_VRR_TEARING || mode == M7_COMPOSITION_VRR;
}

// Report a rate limit only if the same output would select scheduled VRR
// below refresh. A failed Composition open is a separate fallback.
static inline int m7_ullm_rate_limit_hz(int vrr, int ultra_low_latency, int vsync, int fps,
    int refresh, int tearing, int matched, int composition) {
  return vrr && ultra_low_latency == M7_ULLM_SCHEDULED && vsync && tearing && matched &&
      composition && refresh > 1 && fps >= refresh ? refresh : 0;
}

// Prefer the requested VRR path, but qualify fixed-refresh ULLM independently.
// Neither path overrides an unmatched output or a stream faster than the display.
static inline M7PresentMode m7_present_mode(int vrr, int ultra_low_latency, int vsync, int fps,
    int refresh, int tearing, int matched, int guarded, int composition) {
  if (!matched || fps <= 0 || fps > refresh) return M7_DXGI_FIXED;
  if (!vsync) return vrr && tearing ? M7_DXGI_VRR_TEARING : M7_DXGI_FIXED;
  if (vrr && tearing) {
    if (composition && fps < refresh) return M7_COMPOSITION_VRR;
    if (guarded) return M7_DXGI_VRR_GUARDED;
  }
  return (ultra_low_latency == M7_ULLM_SCHEDULED || ultra_low_latency == M7_COMPOSITION_CONTROL)
      && composition ? M7_COMPOSITION_FIXED : M7_DXGI_FIXED;
}
