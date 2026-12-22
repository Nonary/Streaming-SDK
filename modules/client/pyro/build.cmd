@echo off
setlocal
call "%USERPROFILE%\sources\.tools\vs-buildtools\VC\Auxiliary\Build\vcvars64.bat" || exit /b 1
set "Q=%USERPROFILE%\sources\moonlight-qt"
set "B=%Q%\build\build-x64-release"
cd /d "%~dp0"
set "PYRO_CPU_ABI=/DM7_PYRO_CPU_UNORM16"
findstr /c:"PYROWAVE_CPU_BUFFER_FORMAT_YUV420P10" "%Q%\pyrowave\pyrowave\pyrowave.h" >nul && set "PYRO_CPU_ABI="
cl /nologo /LD /O2 /MD /EHsc /std:c++17 %PYRO_CPU_ABI% /I"%Q%\pyrowave\pyrowave" /I"%Q%\pyrowave\pyrowave\Granite\third_party\khronos\vulkan-headers\include" /I"%Q%\app\streaming\video\pyrowave" renderer.cpp calibration.cpp /link /DEF:renderer.def /IMPLIB:moonlight7-pyro.lib /OUT:moonlight7-pyro.dll "%B%\app\release\pyrowaveframing.obj" "%B%\app\release\pyrowavecompression.obj" "%B%\app\release\lz4.obj" "%B%\pyrowave\release\pyrowave.lib" user32.lib advapi32.lib shell32.lib ole32.lib dxgi.lib gdi32.lib || exit /b 1
cl /nologo /O2 /MD /EHsc /std:c++17 %PYRO_CPU_ABI% /I"%Q%\pyrowave\pyrowave" /I"%Q%\pyrowave\pyrowave\Granite\third_party\khronos\vulkan-headers\include" fixture.cpp /link /OUT:pyro-fixture.exe "%B%\pyrowave\release\pyrowave.lib" user32.lib advapi32.lib shell32.lib ole32.lib dxgi.lib gdi32.lib || exit /b 1
cl /nologo /O2 /MD /EHsc /std:c++17 renderer_test.cpp /link /OUT:renderer-test.exe moonlight7-pyro.lib || exit /b 1
