@echo off
setlocal
if exist "%~dp0LauncherNative.exe" (
  "%~dp0LauncherNative.exe" %*
  exit /b
)
if /i "%~1"=="--library" (
  echo Build and install LauncherNative.exe to open the Wii Recomp library.
  exit /b 1
)
powershell.exe -NoProfile -Sta -WindowStyle Hidden -ExecutionPolicy Bypass -File "%~dp0launcher-windows.ps1"
exit /b %errorlevel%
