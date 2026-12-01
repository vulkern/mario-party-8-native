@echo off
setlocal
powershell.exe -NoProfile -ExecutionPolicy Bypass -File "%~dp0setup-windows.ps1" -Disc "%~1" -DataRoot "%RECOMPLAUNCHER_DATA%"
exit /b %errorlevel%
