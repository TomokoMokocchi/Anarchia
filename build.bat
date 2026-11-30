@echo off
setlocal EnableExtensions
cd /d "%~dp0"

rem ============================================================
rem  Anarchia build / test / run helper
rem    build.bat            tests, release build, dist\ folder, launch
rem    build.bat test       tests only
rem    build.bat debug      debug build + run (fast compile)
rem    build.bat release    release build + dist\ folder (no run)
rem    build.bat clean      cargo clean
rem  Output: dist\anarchia.exe (+ ffmpeg.exe / yt-dlp.exe if found)
rem
rem  The C runtime is linked statically (.cargo\config.toml), so dist\ runs on a clean
rem  Windows PC: no Visual C++ Redistributable needed. Copy the whole dist\ folder.
rem ============================================================

set "MODE=%~1"
if "%MODE%"=="" set "MODE=all"

where cargo >nul 2>nul
if errorlevel 1 (
    echo [!] cargo not found. Install Rust from https://rustup.rs and re-run.
    echo     You also need "Build Tools for Visual Studio" with the "Desktop development with C++" workload
    echo     ^(it includes the Windows SDK, which embeds the app icon^).
    exit /b 1
)

rem arti (Tor) 0.48 needs rustc 1.92+. Update stable if older.
for /f "tokens=2 delims=." %%v in ('rustc --version') do set "RUSTMINOR=%%v"
if %RUSTMINOR% LSS 92 (
    echo [i] rustc 1.%RUSTMINOR% is too old, updating stable toolchain...
    where rustup >nul 2>nul || (echo [!] rustup not found, update Rust manually & exit /b 1)
    rustup update stable || exit /b 1
)

if /i "%MODE%"=="clean" (cargo clean & exit /b %errorlevel%)

echo.
echo === [1/4] Tests (core, media, engine, cloud, tor) ===
cargo test -p reaper-core -p reaper-media -p reaper-node -p reaper-cloud -p reaper-tor || (echo [!] Tests failed. & exit /b 1)
if /i "%MODE%"=="test" exit /b 0

if /i "%MODE%"=="debug" (
    echo.
    echo === [2/4] Debug build ===
    cargo build -p reaper-desktop || exit /b 1
    set "EXE=target\debug\anarchia.exe"
) else (
    echo.
    echo === [2/4] Release build ===
    cargo build --release -p reaper-desktop || exit /b 1
    set "EXE=target\release\anarchia.exe"
)

echo.
echo === [3/4] dist\ folder ===
if not exist dist mkdir dist
copy /y "%EXE%" dist\anarchia.exe >nul
rem Old name from before the rename.
if exist dist\reaper.exe del /q dist\reaper.exe
if exist dist\vc_redist.x64.exe del /q dist\vc_redist.x64.exe

rem Video playback and webcam need ffmpeg; YouTube-style links also need yt-dlp.
rem Both are optional: copied next to anarchia.exe if found on PATH.
call :bundle ffmpeg.exe "winget install Gyan.FFmpeg" "video, YouTube and webcam"
call :bundle yt-dlp.exe "winget install yt-dlp.yt-dlp" "YouTube-style links"
echo     dist\ is ready: copy the whole folder to another PC.

if /i "%MODE%"=="release" (echo. & echo Built dist\anarchia.exe & exit /b 0)

echo.
echo === [4/4] Launching ===
start "" "dist\anarchia.exe"
exit /b 0

:bundle
if exist "dist\%~1" (echo     %~1: already in dist\ & exit /b 0)
for /f "delims=" %%p in ('where %~1 2^>nul') do (
    copy /y "%%p" "dist\%~1" >nul
    echo     %~1: copied from %%p
    exit /b 0
)
echo [i] %~1 not found: %~3 won't play inline. Fix: %~2  ^(then run build.bat again^)
exit /b 0
