#pragma once
#include "draw_provider.h"

enum { M7_MAX_DRAWS = 16, M7_MAX_SOURCES = 8, M7_MAX_SOURCE_EDGE = 8192 };

// Private Rust bridge. Everything after flags or raise is an output. gpu_us is
// zero unless a measurement came in.
typedef struct {
  void *context;
  const char *id;
  M7EffectFn run; // NULL if nobody claimed it
  uint32_t flags;
  int32_t result;
  uint64_t cpu_us, gpu_us;
} EffectInput;
typedef struct {
  void *context;
  const char *id;
  M7LayerFn run;
  uint32_t flags, raise; // the user clicked it
  int32_t result;
  uint32_t shown, order; // M7_LAYER_*, and the position from the bottom
  float area[4];
  uint64_t cpu_us, gpu_us;
} LayerInput;
typedef struct {
  void *context;
  M7SourceFn read;
  const char *name;
  int32_t result;
} SourceInput;
typedef struct {
  EffectInput effect;
  M7ViewportV1 view, shown; // wanted, and where the picture really went
  LayerInput *layer;
  SourceInput *source;
  uint32_t moves, layers, sources; // moves: view is not the whole picture in the whole window
  uint32_t ran; // if not, no output means anything
} DrawInputs;
#ifdef __cplusplus
static_assert(
#else
_Static_assert(
#endif
    sizeof(void *) != 8 || (sizeof(EffectInput) == 48 && sizeof(LayerInput) == 80 &&
               sizeof(SourceInput) == 32 && sizeof(DrawInputs) == 144), "video/drawing.rs has the same structs");
