@echo off
setlocal
set "MSYSROOT=%USERPROFILE%\sources\.tools\msys2-ucrt64\msys64"
set "PATH=%MSYSROOT%\ucrt64\bin;%PATH%;%MSYSROOT%\usr\bin"
cmake -S "%~dp0." -B backend-target\core-vrr -G Ninja -DCMAKE_BUILD_TYPE=Release || exit /b 1
cmake --build backend-target\core-vrr || exit /b 1
cmake --install backend-target\core-vrr --prefix backend-target\release || exit /b 1
