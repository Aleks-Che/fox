@echo off
setlocal EnableExtensions DisableDelayedExpansion
chcp 65001 >nul

:: Переходим в корень репозитория (папку с этим батником)
cd /d "%~dp0"

if exist "Cargo.toml" goto :have_cargo_toml
echo ОШИБКА: Cargo.toml не найден в "%~dp0".
pause
exit /b 1

:have_cargo_toml
where cargo >nul 2>&1
if not errorlevel 1 goto :have_cargo
echo ОШИБКА: cargo не найден в PATH.
echo Установите Rust toolchain (https://rustup.rs/) и повторите попытку.
pause
exit /b 1

:have_cargo
echo ============================================================
echo [1/3] Проверка и установка DirectX 12 Agility SDK...
echo ============================================================
cargo xtask agility --profile release
set "rc=%errorlevel%"
if not "%rc%"=="0" goto :failed

echo.
echo ============================================================
echo [2/3] Сборка релиза victory.exe...
echo ============================================================
cargo build --release --locked -p victory
set "rc=%errorlevel%"
if not "%rc%"=="0" goto :failed

echo.
echo ============================================================
echo [3/3] Проверка собранного бинарника и экспортов...
echo ============================================================
if not exist "target\release\victory.exe" (
    echo ОШИБКА: target\release\victory.exe не найден после сборки.
    set "rc=1"
    goto :failed
)
if not exist "target\release\D3D12\D3D12Core.dll" (
    echo ОШИБКА: target\release\D3D12\D3D12Core.dll не найден.
    set "rc=1"
    goto :failed
)

for %%I in ("target\release\victory.exe") do (
    echo Файл   : %%~fI
    echo Размер : %%~zI байт
    echo Дата   : %%~tI
)
echo Экспорты Agility SDK:
"target\release\victory.exe" inspect --exports "target\release\victory.exe" | findstr /i "D3D12SDK"

echo.
echo Сборка релиза успешно завершена!
pause
exit /b 0

:failed
echo.
echo ОШИБКА: сборка завершилась с кодом %rc%.
pause
exit /b %rc%
