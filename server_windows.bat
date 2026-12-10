@echo off
rem Run the OnseiMan recognition server (Rust edition) on this Windows PC.
rem Keep this file ASCII-only.
rem Optional passphrase: run "onseiman-server.exe set-passphrase" in this folder, type it, press Enter, then start this file again.
cd /d "%~dp0"
echo To add a passphrase: close this window, run onseiman-server.exe set-passphrase in this folder, then start this file again.
if exist "onseiman-server.exe" (
    "onseiman-server.exe" setup --root "%~dp0"
    if errorlevel 1 (
        echo.
        echo [ERROR] Could not prepare the speech parts. See the messages above.
        echo Check your internet connection and free disk space, then run this file again.
        pause
        exit /b 1
    )
    "onseiman-server.exe" --host 0.0.0.0 --port 8765 --root "%~dp0"
    if errorlevel 1 (
        echo.
        echo [ERROR] The server stopped because of an error. See the messages above.
        echo If another OnseiMan server is already running, close it first.
        pause
        exit /b 1
    )
    exit /b 0
)
echo [ERROR] onseiman-server.exe not found.
echo.
echo You probably downloaded "Code -> Download ZIP" or "Source code (zip)",
echo which contains source code only (no .exe files).
echo.
echo Please download OnseiMan-VERSION-Windows.zip from the Assets of the latest release:
echo   https://github.com/ogikosan/OnseiMan/releases/latest
echo Direct download (server only):
echo   https://github.com/ogikosan/OnseiMan/releases/latest/download/onseiman-server-windows-x64.exe
pause
exit /b 1
