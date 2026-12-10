#!/usr/bin/env bash
# 在 Linux 上交叉編譯 Windows x64 EXE（x86_64-pc-windows-gnu，MinGW-w64 連結器）。
#
# 需求（Ubuntu/Debian）：
#   sudo apt-get install -y mingw-w64
#   rustup target add x86_64-pc-windows-gnu
#
# 若無法使用 rustup 下載 Windows 標準函式庫（例如公司網路封鎖 static.rust-lang.org），
# 可設定 BUILD_STD=1：改由本機 rust-src 自行編譯標準函式庫（需先準備 rust-src）。
set -euo pipefail
cd "$(dirname "$0")/.."

TARGET=x86_64-pc-windows-gnu
LINKER_CFG="target.${TARGET}.linker=\"x86_64-w64-mingw32-gcc\""

if ! command -v x86_64-w64-mingw32-gcc >/dev/null; then
  echo "找不到 x86_64-w64-mingw32-gcc，請先安裝 mingw-w64" >&2
  exit 1
fi

if [[ "${BUILD_STD:-0}" == "1" ]]; then
  RUSTC_BOOTSTRAP=1 cargo build --release --target "$TARGET" \
    -Zbuild-std=std,panic_abort,panic_unwind --config "$LINKER_CFG"
else
  cargo build --release --target "$TARGET" --config "$LINKER_CFG"
fi

mkdir -p dist
cp "target/${TARGET}/release/AiMediaStudio.exe" dist/
cp scripts/get-ffmpeg.ps1 README.md dist/
echo "完成：dist/AiMediaStudio.exe"
x86_64-w64-mingw32-objdump -p dist/AiMediaStudio.exe | grep "DLL Name" | sort -u
