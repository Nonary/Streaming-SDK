#pragma once
#include "draw_inputs.h"
#include <SDL3/SDL.h>

// On the thread owning SDL's OpenGL renderer. The stage and its plugins must
// be released before SDL destroys that context. No swap or readback here.
void *m7_gl_open(SDL_Renderer *renderer);
void *m7_gl_device(void *stage);
int m7_gl_draw(void *stage, DrawInputs *inputs, const M7FrameMeta *frame,
               uint64_t id, uint64_t now_us, uint64_t target_us);
void m7_gl_reset(void *stage);
void m7_gl_close(void *stage);
