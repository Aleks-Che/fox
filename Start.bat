@echo off
setlocal EnableExtensions DisableDelayedExpansion
chcp 65001 >nul

:: Переходим в папку, где лежит сам этот батник (и Play-VIctory.cmd)
cd /d "%~dp0"

:: Проверяем, на месте ли Play-VIctory.cmd
if exist "Play-VIctory.cmd" goto :have_play
echo ОШИБКА: Файл Play-VIctory.cmd не найден!
echo Положите этот батник в ту же папку, где лежит Play-VIctory.cmd.
pause
exit /b 1

:have_play
:: Определяем бинарник так же, как Play-VIctory.cmd
set "runner=%~dp0victory-3d-rtx-pareto-residency.exe"
if not exist "%runner%" set "runner=%~dp0target\release\victory.exe"
if exist "%runner%" goto :have_runner
echo ОШИБКА: victory.exe не найден!
echo Соберите проект: cargo build --release --locked -p victory
pause
exit /b 1

:have_runner
for %%I in ("%runner%") do (
    set "runner_dir=%%~dpI"
    set "runner_sig=%%~tzI"
)
if exist "%runner_dir%D3D12\D3D12Core.dll" goto :have_agility
echo ПРЕДУПРЕЖДЕНИЕ: Не найден "%runner_dir%D3D12\D3D12Core.dll".
echo На Windows 10 выполните один раз: cargo xtask agility
echo.

:have_agility
if defined VICTORY_GAME_DIR goto :have_dir
echo Выберите папку с игрой...

:: Запуск диалогового окна выбора папки
for /f "delims=" %%i in ('powershell -NoProfile -Command "Add-Type -AssemblyName System.Windows.Forms; $f = New-Object System.Windows.Forms.FolderBrowserDialog; $f.Description = 'Выберите папку с игрой'; if ($f.ShowDialog() -eq 'OK') { $f.SelectedPath }"') do set "VICTORY_GAME_DIR=%%i"

if not "%VICTORY_GAME_DIR%"=="" goto :have_dir
echo Папка не выбрана. Выход.
pause
exit /b 0

:have_dir
:: Единый каталог кеша для прогрева и Play-VIctory.cmd
if not defined VICTORY_CACHE_DIR set "VICTORY_CACHE_DIR=%LOCALAPPDATA%\VIctory\cache-pareto"
:: Переключатели трансляции шейдеров должны стоять ДО прогрева кеша!
if not defined VICTORY_EARLY_DEPTH set "VICTORY_EARLY_DEPTH=1"

echo.
echo Папка с игрой: %VICTORY_GAME_DIR%
echo Кеш шейдеров : %VICTORY_CACHE_DIR%
echo.

:: Проверяем, прогрет ли кеш шейдеров для текущей сборки и папки игры
set "stamp_file=%VICTORY_CACHE_DIR%\.shaders-warmed.txt"
set "want_stamp=%runner_sig% :: %VICTORY_GAME_DIR% :: ed=%VICTORY_EARLY_DEPTH%"
if defined VICTORY_WAVE_WIDE_ONLY (
    set "stamp_file=%VICTORY_CACHE_DIR%\.shaders-warmed-wide.txt"
    set "want_stamp=%runner_sig% :: %VICTORY_GAME_DIR% :: ed=%VICTORY_EARLY_DEPTH% :: %VICTORY_WAVE_WIDE_ONLY%"
)
set "have_stamp="
if exist "%stamp_file%" (
    for /f "usebackq delims=" %%A in ("%stamp_file%") do set "have_stamp=%%~A"
)

if /i "%have_stamp%"=="%want_stamp%" goto :shaders_ok

echo Кеш шейдеров не прогрет (или обновлена сборка). Запуск прогрева...
echo.
"%runner%" shaders "%VICTORY_GAME_DIR%"
set "rc=%errorlevel%"
if "%rc%"=="0" goto :save_stamp
echo.
echo ОШИБКА при прогреве шейдеров (код %rc%).
pause
exit /b %rc%

:save_stamp
if not exist "%VICTORY_CACHE_DIR%" mkdir "%VICTORY_CACHE_DIR%" >nul 2>&1
>"%stamp_file%" echo %want_stamp%
echo.
echo Прогрев шейдеров завершён.
goto :check_pipelines

:shaders_ok
echo Кеш шейдеров уже прогрет.

:check_pipelines
:: Пока библиотека пайплайнов драйвера (host-pipelines.bin) не прогрета под мир (< 70 МБ на NVIDIA),
:: снимаем бесконечное ожидание compute-шейдеров, чтобы не сработал 30-сек. watchdog игры.
set "warm_pipelines="
for %%P in ("%VICTORY_CACHE_DIR%\pipelines\host-pipelines.bin" "%VICTORY_CACHE_DIR%\pipelines\host-pipelines.next") do (
    if exist "%%~P" (
        if not "%%~zP"=="" call :check_size %%~zP
    )
)
if defined warm_pipelines goto :pipelines_ok

echo Библиотека пайплайнов драйвера ещё не прогрета — включаю защиту от 30-сек. watchdog на первый запуск.
echo (На этом первом запуске часть эффектов/текстур может отсутствовать; после перезапуска они появятся.)
if not defined VICTORY_PIPELINE_COMPUTE_WAIT set "VICTORY_PIPELINE_COMPUTE_WAIT=0"
if not defined VICTORY_SCREEN_WAIT_MS set "VICTORY_SCREEN_WAIT_MS=2000"
goto :launch

:pipelines_ok
echo Библиотека пайплайнов драйвера прогрета — обычный режим (все compute/screen проходы включены).

:launch
echo.
echo Бинарник     : %runner% ^(%runner_sig%^)
if defined VICTORY_BVH_BUILDER echo Режим света  : VICTORY_BVH_BUILDER=%VICTORY_BVH_BUILDER%
if defined VICTORY_AMBIENT echo Ambient      : VICTORY_AMBIENT=%VICTORY_AMBIENT%
if defined VICTORY_AMBIENT_AIR echo Ambient Air  : VICTORY_AMBIENT_AIR=%VICTORY_AMBIENT_AIR%
if defined VICTORY_HAIR echo Волосы       : VICTORY_HAIR=%VICTORY_HAIR%
if defined VICTORY_TEXTURE_GUARD echo TextureGuard : VICTORY_TEXTURE_GUARD=%VICTORY_TEXTURE_GUARD%
if defined VICTORY_WAVE_WIDE_ONLY echo ExactWave32  : %VICTORY_WAVE_WIDE_ONLY%
if defined VICTORY_RELAY echo Relay        : VICTORY_RELAY=%VICTORY_RELAY%
if defined VICTORY_SKIP_PIPELINES echo SkipPasses   : %VICTORY_SKIP_PIPELINES%
if not defined VICTORY_LOG_FILE set "VICTORY_LOG_FILE=last-run.log"
echo Запуск Play-VIctory.cmd ^(лог пишется в %VICTORY_LOG_FILE%^)...
echo.
powershell -NoProfile -Command "$ErrorActionPreference='Continue'; $OutputEncoding=[Text.UTF8Encoding]::new($false); [Console]::OutputEncoding=$OutputEncoding; $log=$env:VICTORY_LOG_FILE; & { Write-Output ('launcher       ' + $env:runner + ' (' + $env:runner_sig + ')'); & cmd.exe /c Play-VIctory.cmd pareto-residency 2>&1 } | ForEach-Object { $_.ToString() } | Tee-Object -FilePath $log; exit $LASTEXITCODE"
set "rc=%errorlevel%"
echo.
echo Игра завершилась с кодом %rc%. Лог сохранён в "%~dp0%VICTORY_LOG_FILE%".
pause
exit /b %rc%

:check_size
set "sz=%~1"
:: 10+ цифр (>= 1 ГБ) считаем прогретым без риска переполнения 32-бит целого
if not "%sz:~9,1%"=="" set "warm_pipelines=1" & exit /b 0
if %sz% geq 70000000 set "warm_pipelines=1"
exit /b 0
