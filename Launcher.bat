@echo off
setlocal
powershell.exe -NoProfile -Sta -WindowStyle Hidden -ExecutionPolicy Bypass -File "%~dp0launcher-windows.ps1"
exit /b %errorlevel%
