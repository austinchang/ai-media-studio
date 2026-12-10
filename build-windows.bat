@echo off
REM ============================================================
REM  AI Media Studio - Windows 原生建置腳本
REM  需求：Rust (https://rustup.rs) + Visual Studio Build Tools（C++ 桌面開發）
REM  產出：dist\AiMediaStudio.exe
REM ============================================================
setlocal
chcp 65001 >nul
cd /d "%~dp0"

where cargo >nul 2>nul
if errorlevel 1 (
  echo [錯誤] 找不到 cargo。請先安裝 Rust：https://rustup.rs
  echo        安裝時選擇預設 x86_64-pc-windows-msvc，並安裝 Visual Studio Build Tools。
  exit /b 1
)

echo [1/3] 執行單元測試...
cargo test --release
if errorlevel 1 (
  echo [錯誤] 單元測試失敗，停止建置。
  exit /b 1
)

echo [2/3] 建置 Release...
cargo build --release
if errorlevel 1 (
  echo [錯誤] 建置失敗。
  exit /b 1
)

echo [3/3] 複製到 dist\ ...
if not exist dist mkdir dist
copy /y target\release\AiMediaStudio.exe dist\AiMediaStudio.exe >nul
copy /y scripts\get-ffmpeg.ps1 dist\get-ffmpeg.ps1 >nul
copy /y README.md dist\README.md >nul

echo.
echo 完成：dist\AiMediaStudio.exe
echo 下一步：powershell -ExecutionPolicy Bypass -File dist\get-ffmpeg.ps1   （安裝影片功能所需的 ffmpeg）
echo 驗證：  dist\AiMediaStudio.exe --selftest
endlocal
