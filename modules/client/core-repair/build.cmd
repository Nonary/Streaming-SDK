@echo off
setlocal
set "MSYSROOT=%USERPROFILE%\sources\.tools\msys2-ucrt64\msys64"
set "PATH=%MSYSROOT%\ucrt64\bin;%PATH%;%MSYSROOT%\usr\bin"
cmake -S "%~dp0." -B backend-target\core-repair -G Ninja -DCMAKE_BUILD_TYPE=Release || exit /b 1
cmake --build backend-target\core-repair || exit /b 1
ctest --test-dir backend-target\core-repair --output-on-failure || exit /b 1
cmake --install backend-target\core-repair --prefix backend-target\release || exit /b 1
