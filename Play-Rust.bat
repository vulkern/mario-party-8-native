@echo off
setlocal
powershell.exe -NoProfile -ExecutionPolicy Bypass -File "%~dp0play-windows.ps1" -Rust
exit /b %errorlevel%
