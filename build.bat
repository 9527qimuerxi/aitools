@echo off
setlocal
set RUSTUP_HOME=D:\install\rust\rustup
set CARGO_HOME=D:\install\rust\cargo
set PATH=D:\install\rust\msys64\mingw64\bin;D:\install\rust\cargo\bin;%PATH%
cd /d "%~dp0"
call cargo build --release
if errorlevel 1 exit /b 1
if not exist dist mkdir dist
copy /y target\release\TrafficMonitor.exe dist\TrafficMonitor.exe >nul
if exist dist\TrafficMonitor-rust-win64.zip del dist\TrafficMonitor-rust-win64.zip
powershell -NoProfile -Command "Compress-Archive -Path 'dist\TrafficMonitor.exe' -DestinationPath 'dist\TrafficMonitor-rust-win64.zip' -Force"
echo Build OK: dist\TrafficMonitor.exe