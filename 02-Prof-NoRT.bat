@echo off
setlocal EnableExtensions DisableDelayedExpansion
chcp 65001 >nul
cd /d "%~dp0"

echo [Профиль 2/2: БЕЗ RT + INFO] Запусти ту же сцену на ~30-45 сек для сравнения CPU/GPU с RT и закрывай (Alt+F4).
echo Лог сохранится в last-run-prof-nort.log.
echo.
set "VICTORY_BVH_BUILDER=0"
set "VICTORY_AMBIENT=constant:0.8"
set "VICTORY_AMBIENT_AIR=0"
set "VICTORY_HAIR=1"
set "VICTORY_TEXTURE_GUARD=0"
set "VICTORY_CARD_ACCOUNTING=1"
set "VICTORY_LOG=info"
set "VICTORY_LOG_FILE=last-run-prof-nort.log"

call "%~dp0Start.bat"
exit /b %errorlevel%
