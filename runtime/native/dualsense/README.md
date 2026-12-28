# DualSense output

`qt/` snapshots the Qt-free DualSense device and PCM renderers from the local
Moonlight Qt fork at `89a953e2cffc0fb989b2f8439cf202e723743a4a`. Preserve the GPL
and SAxense MPL notices and source in distributions. `SDL_compat.h` selects
M7's SDL 3 API. `feedback.cpp` binds the renderers to player one; gamepad handles
stay on the viewer thread except for the renderer's own bounded PCM worker.
M7 changes waveform receive to use nonblocking lock admission, like speaker PCM.
