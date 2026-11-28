@echo off
rem Run the OnseiMan recognition server (Rust edition) on this Windows PC.
rem Keep this file ASCII-only.
cd /d "%~dp0"
if exist "onseiman-server.exe" (
    "onseiman-server.exe" setup --root "%~dp0"
    "onseiman-server.exe" --host 0.0.0.0 --port 8765 --root "%~dp0"
    exit /b %errorlevel%
)
echo [ERROR] onseiman-server.exe not found.
echo.
echo You probably downloaded "Code -> Download ZIP" or "Source code (zip)",
echo which contains source code only (no .exe files).
echo.
echo Please download OnseiMan-windows-x64.zip from Releases:
echo   https://github.com/ogikosan/OnseiMan/releases/latest
echo Direct download:
echo   https://github.com/ogikosan/OnseiMan/releases/latest/download/OnseiMan-windows-x64.zip
pause
exit /b 1
