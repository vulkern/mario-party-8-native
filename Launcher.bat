@echo off
setlocal
if exist "%~dp0LauncherNative.exe" (
  "%~dp0LauncherNative.exe"
  exit /b
)
powershell.exe -NoProfile -Sta -WindowStyle Hidden -ExecutionPolicy Bypass -File "%~dp0launcher-windows.ps1"
exit /b %errorlevel%
