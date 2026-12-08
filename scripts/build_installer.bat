@echo off
setlocal
cd /d "%~dp0"

echo [Frem] Professional Installer yaratilmoqda...
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0build_installer.ps1"

echo.
pause
