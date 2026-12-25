@echo off
setlocal
rem Use an x64 developer prompt or specify M7_VCVARS64 and M7_QMAKE.
rem The lab installation is a fallback when no tools are configured.
set "TOOLS=%USERPROFILE%\sources\.tools"
set "LAB_VCVARS=%TOOLS%\vs-buildtools\VC\Auxiliary\Build\vcvars64.bat"
if not defined M7_VCVARS64 if /i not "%VSCMD_ARG_TGT_ARCH%"=="x64" if exist "%LAB_VCVARS%" set "M7_VCVARS64=%LAB_VCVARS%"
if defined M7_VCVARS64 (
    call "%M7_VCVARS64%" || exit /b 1
)
where cl.exe >nul 2>&1 || goto :no_msvc
where nmake.exe >nul 2>&1 || goto :no_msvc
if defined VSCMD_ARG_TGT_ARCH if /i not "%VSCMD_ARG_TGT_ARCH%"=="x64" goto :no_msvc
if not defined M7_QMAKE if defined QTDIR if exist "%QTDIR%\bin\qmake.exe" set "M7_QMAKE=%QTDIR%\bin\qmake.exe"
if not defined M7_QMAKE for %%Q in (qmake.exe) do set "M7_QMAKE=%%~$PATH:Q"
if not defined M7_QMAKE set "M7_QMAKE=%TOOLS%\Qt\6.11.1\msvc2022_64\bin\qmake.exe"
if not exist "%M7_QMAKE%" (
    echo Set M7_QMAKE to the full path of Qt 6's MSVC qmake.exe. 1>&2
    exit /b 1
)

set "PROVIDER=%~dp0"
set "CODEC=%PROVIDER%..\..\..\runtime\vendor\pyro"
set "BUILD=%PROVIDER%..\..\target\pyro-msvc"
if not exist "%BUILD%" (
    mkdir "%BUILD%" || exit /b 1
)
pushd "%BUILD%" || exit /b 1
call :build
set "RESULT=%errorlevel%"
popd
exit /b %RESULT%

:no_msvc
echo Use an x64 MSVC developer prompt or set M7_VCVARS64 to the path of vcvars64.bat. 1>&2
exit /b 1

:build
"%M7_QMAKE%" -spec win32-msvc "%PROVIDER%windows-codec.pro" || exit /b 1
nmake /nologo || exit /b 1
rem The bundled codec supports native 10-bit planar buffers.
set "CXXFLAGS=/nologo /O2 /MD /EHsc /std:c++17"
set "LIBS=m7pyrocodec.lib user32.lib advapi32.lib shell32.lib ole32.lib dxgi.lib gdi32.lib"
set "PYRO=%CODEC%\pyrowave\pyrowave"
cl %CXXFLAGS% /LD /I"%PYRO%" /I"%PYRO%\Granite\third_party\khronos\vulkan-headers\include" /I"%CODEC%\app\streaming\video\pyrowave" ^
    "%PROVIDER%renderer.cpp" "%PROVIDER%calibration.cpp" /link /DEF:"%PROVIDER%renderer.def" ^
    /IMPLIB:"%PROVIDER%moonlight7-pyro.lib" /OUT:"%PROVIDER%moonlight7-pyro.dll" %LIBS% || exit /b 1
cl %CXXFLAGS% /I"%PYRO%" /I"%PYRO%\Granite\third_party\khronos\vulkan-headers\include" ^
    "%PROVIDER%fixture.cpp" /link /OUT:"%PROVIDER%pyro-fixture.exe" %LIBS% || exit /b 1
cl %CXXFLAGS% "%PROVIDER%renderer_test.cpp" /link /OUT:"%PROVIDER%renderer-test.exe" "%PROVIDER%moonlight7-pyro.lib" || exit /b 1
exit /b 0
