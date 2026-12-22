// Private ABI to video/composition.rs. All calls run on the render thread.
#pragma once
#include <d3d11.h>
#include <stdint.h>
typedef struct Composition Composition;
HRESULT ml_comp_open(ID3D11Device *, HWND, DXGI_FORMAT, UINT, UINT, Composition **);
void ml_comp_close(Composition *);
void ml_comp_wait_stats(Composition *);
void ml_comp_cancel(Composition *);
HRESULT ml_comp_resize(Composition *, UINT, UINT);
HRESULT ml_comp_color(Composition *, DXGI_COLOR_SPACE_TYPE);
HRESULT ml_comp_acquire(Composition *, ID3D11Texture2D **, ID3D11RenderTargetView **);
typedef struct M7PresentHandoff M7PresentHandoff;
uint64_t ml_dxgi_wait_for_present(M7PresentHandoff *);
HRESULT ml_comp_present(Composition *, uint64_t target_us, uint64_t *os_id, M7PresentHandoff *, uint64_t *enqueue);
int ml_comp_stat(Composition *, uint64_t *os_id, uint64_t *display_us, LUID *, UINT *source);
