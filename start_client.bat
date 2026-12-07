@echo off
rem Start OnseiMan (Rust edition). Keep this file ASCII-only.
cd /d "%~dp0"
if exist "onseiman.exe" (
    "%SystemRoot%\explorer.exe" "%~dp0onseiman.exe"
    exit /b 0
)
echo [ERROR] onseiman.exe not found.
echo.
echo You probably downloaded "Code -> Download ZIP" or "Source code (zip)",
echo which contains source code only (no .exe files).
echo.
echo Please download onseiman-windows-x64.exe or OnseiMan-windows-x64.zip from Releases:
echo   https://github.com/ogikosan/OnseiMan/releases/latest
echo Direct download (single exe):
echo   https://github.com/ogikosan/OnseiMan/releases/latest/download/onseiman-windows-x64.exe
echo Direct download (zip with server):
echo   https://github.com/ogikosan/OnseiMan/releases/latest/download/OnseiMan-windows-x64.zip
pause
exit /b 1
