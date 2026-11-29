@echo off
setlocal EnableExtensions DisableDelayedExpansion
chcp 65001 >nul
cd /d "%~dp0"

echo [VIctory Full RT] Полный Ray Tracing + волосы, 0 пропусков шейдеров.
echo.
set "VICTORY_BVH_BUILDER=1"
set "VICTORY_AMBIENT=constant:0.55"
set "VICTORY_AMBIENT_AIR=0.4"
set "VICTORY_HAIR=1"
set "VICTORY_TEXTURE_GUARD=0"
set "VICTORY_LOG=warn"

call "%~dp0Start.bat"
exit /b %errorlevel%
