@echo off
setlocal EnableExtensions DisableDelayedExpansion
chcp 65001 >nul
cd /d "%~dp0"

echo [Профиль 3: RT GPU Timestamps (VICTORY_RT_STAMPS=1, diag)]
echo Запусти игру, дойди до открытого мира, подержи ~30-45 сек и закрывай (Alt+F4).
echo Лог с точными GPU-миллисекундами RT-шейдеров сохранится в last-run-rt-stamps.log.
echo.

set "runner=%~dp0target\diag\victory.exe"
if not exist "%runner%" (
    echo ОШИБКА: "%runner%" не найден!
    echo Соберите: cargo build --profile diag --features diagnostics --locked -p victory
    pause
    exit /b 1
)

if not defined VICTORY_GAME_DIR (
    if exist "I:\GTA.6.Recomp-InsaneRamZes\Game\game_scarlett_master.exe" (
        set "VICTORY_GAME_DIR=I:\GTA.6.Recomp-InsaneRamZes\Game"
    )
)
if not defined VICTORY_GAME_DIR (
    for /f "delims=" %%i in ('powershell -NoProfile -Command "Add-Type -AssemblyName System.Windows.Forms; $f = New-Object System.Windows.Forms.FolderBrowserDialog; $f.Description = 'Выберите папку с игрой'; if ($f.ShowDialog() -eq 'OK') { $f.SelectedPath }"') do set "VICTORY_GAME_DIR=%%i"
)
if "%VICTORY_GAME_DIR%"=="" (
    echo Папка не выбрана. Выход.
    pause
    exit /b 0
)

set "VICTORY_CACHE_DIR=%LOCALAPPDATA%\VIctory\cache-diag"
set "VICTORY_EARLY_DEPTH=1"
if not defined VICTORY_HOST_WAVE set "VICTORY_HOST_WAVE=32"
for %%I in ("%runner%") do set "runner_sig=%%~tzI"

set "stamp_file=%VICTORY_CACHE_DIR%\.shaders-warmed-diag.txt"
set "want_stamp=%runner_sig% :: %VICTORY_GAME_DIR% :: ed=%VICTORY_EARLY_DEPTH% :: w=%VICTORY_HOST_WAVE%"
set "have_stamp="
if exist "%stamp_file%" (
    for /f "usebackq delims=" %%A in ("%stamp_file%") do set "have_stamp=%%~A"
)
if /i "%have_stamp%"=="%want_stamp%" goto :shaders_ok

echo Прогрев кеша шейдеров (diag)...
"%runner%" shaders "%VICTORY_GAME_DIR%"
set "rc=%errorlevel%"
if not "%rc%"=="0" (
    echo ОШИБКА при прогреве шейдеров ^(код %rc%^).
    pause
    exit /b %rc%
)
if not exist "%VICTORY_CACHE_DIR%" mkdir "%VICTORY_CACHE_DIR%" >nul 2>&1
>"%stamp_file%" echo %want_stamp%

:shaders_ok
set "warm_pipelines="
for %%P in ("%VICTORY_CACHE_DIR%\pipelines\host-pipelines.bin" "%VICTORY_CACHE_DIR%\pipelines\host-pipelines.next") do (
    if exist "%%~P" if not "%%~zP"=="" call :check_size %%~zP
)
if not defined warm_pipelines (
    if not defined VICTORY_PIPELINE_COMPUTE_WAIT set "VICTORY_PIPELINE_COMPUTE_WAIT=0"
    if not defined VICTORY_SCREEN_WAIT_MS set "VICTORY_SCREEN_WAIT_MS=2000"
)

set "VICTORY_BVH_BUILDER=1"
set "VICTORY_AMBIENT=constant:0.55"
set "VICTORY_AMBIENT_AIR=0.4"
set "VICTORY_HAIR=1"
if not defined VICTORY_TEXTURE_GUARD set "VICTORY_TEXTURE_GUARD=1"
set "VICTORY_CARD_ACCOUNTING=1"
set "VICTORY_RT_STAMPS=1"
set "VICTORY_LOG=info"
set "VICTORY_LOG_FILE=last-run-rt-stamps.log"

set "VICTORY_TEXTURE_NO_WAIT=1"
set "VICTORY_RELAY=2"
set "VICTORY_WIDE_BACK=1"
set "VICTORY_CARD_REHASH_RUNS=1"
set "VICTORY_JOIN_COPIES=1"
set "VICTORY_INDIRECT_WINDOW=1"
set "VICTORY_RELAY_COPY=1"
set "VICTORY_CARD_STEPS=2"
set "VICTORY_INDIRECT_BATCH=2"
set "VICTORY_MAP_THREADS=1"
set "VICTORY_CARD_AWAKE=0"
set "VICTORY_SHOW_AFTER=1"
set "VICTORY_FRAME_INTERVAL_MS=16.667"
set "VICTORY_ASYNC_SUBMIT=1"
set "VICTORY_PORT_GUARD=1"
set "VICTORY_PORT_JOURNAL=1"
set "VICTORY_PORT_RT=1"
set "VICTORY_ASK_SPREAD=1"
set "VICTORY_WIDE_SPIN=200"
set "VICTORY_LAND_SKIP=1"
set "VICTORY_D3D12_BACKGROUND=0"
set "VICTORY_THIN=1"
set "VICTORY_JOIN_PARTS=16"
set "VICTORY_JOIN_LISTS=64"
set "VICTORY_SUBMIT_PRIORITY=2"
set "VICTORY_PORT_CONSTANTS=0"
set "VICTORY_PORT_CBV=0"
set "VICTORY_LIBRARY_STORE_LATER=1"
set "VICTORY_PIPELINE_WAIT_MS=0"
set "VICTORY_UPLOAD_AHEAD=1"
set "VICTORY_WC_NO_BACK=1"
set "VICTORY_WC_NO_BACK_MIN_KB=1024"
set "VICTORY_CARD_WINDOWS_MB=1024"
set "VICTORY_STORE_BESIDE=1"
set "VICTORY_GUARD_HOT=0"
set "VICTORY_HELPER_PRIORITY=1"
set "VICTORY_PASSES_HOT=400"
set "VICTORY_PLACED_READS=1"
set "VICTORY_CARD_STEPS_JOIN=4096"
set "VICTORY_LEVELS_ON_DEMAND=0"
set "VICTORY_RIPE_BLOCKS=0"
set "VICTORY_TEXTURE_CATCHUP=0"
set "VICTORY_TEXTURE_STAGE_MS=16"
set "VICTORY_CARD_BUFFERS_MIN_KB=64"
set "VICTORY_LAND_THREADS=8"
set "VICTORY_UNDER_THREADS=8"
set "VICTORY_AMBIENT_MARCH=1.5"
rem Package G proven zero-stutter defaults (experimental switches stay opt-in)
if not defined VICTORY_CARD_BATCH set "VICTORY_CARD_BATCH=1"
if not defined VICTORY_FRESH_OPEN set "VICTORY_FRESH_OPEN=1"
if not defined VICTORY_PRELUDE_POOL set "VICTORY_PRELUDE_POOL=1"
if not defined VICTORY_HEAP_SYNC_FIRST set "VICTORY_HEAP_SYNC_FIRST=1"
if not defined VICTORY_UPLOAD_QUEUE set "VICTORY_UPLOAD_QUEUE=0"
rem Package H CPU & texture-pass optimizations
if not defined VICTORY_FRONT_SIFT set "VICTORY_FRONT_SIFT=1"
if not defined VICTORY_FLUSH_SIFT set "VICTORY_FLUSH_SIFT=1"
if not defined VICTORY_SYNC_IN_PLACE set "VICTORY_SYNC_IN_PLACE=1"
if not defined VICTORY_SYNC_FINE set "VICTORY_SYNC_FINE=1"
if not defined VICTORY_QUEUE_MARKS set "VICTORY_QUEUE_MARKS=1"
if not defined VICTORY_QUEUE_HOST_TEXTURES set "VICTORY_QUEUE_HOST_TEXTURES=0"
if not defined VICTORY_TABLED_REREAD set "VICTORY_TABLED_REREAD=1"
if not defined VICTORY_TEXSPK_PASS_MS set "VICTORY_TEXSPK_PASS_MS=8"
if not defined VICTORY_SKIP_PIPELINES set "VICTORY_SKIP_PIPELINES=02384a60fda6f2d0,731a39171b568298"
rem Package I (Waves I1 + I2)
if not defined VICTORY_SAMPLER_ORDER set "VICTORY_SAMPLER_ORDER=1"
if not defined VICTORY_SOFT_VIEWS set "VICTORY_SOFT_VIEWS=copies"
if not defined VICTORY_POOL_SMALL set "VICTORY_POOL_SMALL=0"
if not defined VICTORY_PRELUDE_UPLOADS set "VICTORY_PRELUDE_UPLOADS=1"
if not defined VICTORY_SHOW_NEW_LATER set "VICTORY_SHOW_NEW_LATER=1"
if not defined VICTORY_AMBIENT_SPECULAR set "VICTORY_AMBIENT_SPECULAR=1"
if not defined VICTORY_DSP_CONVOLVE set "VICTORY_DSP_CONVOLVE=1"
rem Package J (deep CPU optimizations)
if not defined VICTORY_QUEUE_BATCH set "VICTORY_QUEUE_BATCH=1"
if not defined VICTORY_DSTORAGE_PRIORITY set "VICTORY_DSTORAGE_PRIORITY=-1"
rem Package K (recording & submit CPU walls)
if not defined VICTORY_PLACED_NORMAL set "VICTORY_PLACED_NORMAL=1"
if not defined VICTORY_LIST_VIEWS_KEEP set "VICTORY_LIST_VIEWS_KEEP=1"
if not defined VICTORY_TABLE_SAME set "VICTORY_TABLE_SAME=1"
if not defined VICTORY_THIN_COALESCE set "VICTORY_THIN_COALESCE=1"
if not defined VICTORY_SEND_BESIDE set "VICTORY_SEND_BESIDE=1"
if not defined VICTORY_SNAP_BESIDE set "VICTORY_SNAP_BESIDE=1"
set "VICTORY_POKE=b99f876b74d4a77f@71b6330:1"

echo Запуск %runner% ^(VICTORY_RT_STAMPS=1, лог: %VICTORY_LOG_FILE%^)...
echo.
powershell -NoProfile -Command "$ErrorActionPreference='Continue'; $OutputEncoding=[Text.UTF8Encoding]::new($false); [Console]::OutputEncoding=$OutputEncoding; $log=$env:VICTORY_LOG_FILE; & { Write-Output ('launcher       ' + $env:runner + ' (' + $env:runner_sig + ')'); & $env:runner run (Join-Path $env:VICTORY_GAME_DIR 'game_scarlett_master.exe') --console series-x --execute 2>&1 } | ForEach-Object { $_.ToString() } | Tee-Object -FilePath $log; exit $LASTEXITCODE"
set "rc=%errorlevel%"
echo.
echo Игра завершилась с кодом %rc%. Лог сохранён в "%~dp0%VICTORY_LOG_FILE%".
pause
exit /b %rc%

:check_size
set "sz=%~1"
if not "%sz:~9,1%"=="" set "warm_pipelines=1" & exit /b 0
if %sz% geq 70000000 set "warm_pipelines=1"
exit /b 0
