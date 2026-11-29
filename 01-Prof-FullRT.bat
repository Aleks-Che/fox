@echo off
setlocal EnableExtensions DisableDelayedExpansion
chcp 65001 >nul
cd /d "%~dp0"

echo [Профиль 1/2: Full RT + INFO] Запусти игру, дойди до тяжёлого места (1-15 FPS), подержи ~30-45 сек и закрывай (Alt+F4).
echo Лог сохранится в last-run-prof-rt.log.
echo.
set "VICTORY_BVH_BUILDER=1"
set "VICTORY_AMBIENT=constant:0.55"
set "VICTORY_AMBIENT_AIR=0.4"
set "VICTORY_HAIR=1"
set "VICTORY_TEXTURE_GUARD=0"
set "VICTORY_CARD_ACCOUNTING=1"
set "VICTORY_LOG=info"
set "VICTORY_LOG_FILE=last-run-prof-rt.log"

call "%~dp0Start.bat"
exit /b %errorlevel%
