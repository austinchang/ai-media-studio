<#
.SYNOPSIS
  下載 ffmpeg（BtbN Windows 64-bit GPL 建置）並把 ffmpeg.exe / ffprobe.exe / ffplay.exe
  放到指定資料夾（預設：本腳本的上一層，也就是 AiMediaStudio.exe 所在資料夾）。

.EXAMPLE
  powershell -ExecutionPolicy Bypass -File .\get-ffmpeg.ps1
  powershell -ExecutionPolicy Bypass -File .\get-ffmpeg.ps1 -Dest "D:\Tools\AiMediaStudio"
#>
param(
    [string]$Dest = "",
    [string]$Url = "https://github.com/BtbN/FFmpeg-Builds/releases/download/latest/ffmpeg-master-latest-win64-gpl.zip"
)
$ErrorActionPreference = "Stop"
[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12

if ([string]::IsNullOrWhiteSpace($Dest)) {
    # 腳本放在 EXE 同層或 scripts\ 子資料夾都可以
    $here = Split-Path -Parent $MyInvocation.MyCommand.Path
    if (Test-Path (Join-Path $here "AiMediaStudio.exe")) { $Dest = $here } else { $Dest = Split-Path -Parent $here }
}
New-Item -ItemType Directory -Force -Path $Dest | Out-Null

$tmp = Join-Path $env:TEMP ("ffmpeg_dl_" + [guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Force -Path $tmp | Out-Null
$zip = Join-Path $tmp "ffmpeg.zip"
try {
    Write-Host "下載中：$Url"
    Invoke-WebRequest -Uri $Url -OutFile $zip -UseBasicParsing
    Write-Host "解壓縮中…"
    Expand-Archive -Path $zip -DestinationPath $tmp -Force
    $bin = Get-ChildItem -Path $tmp -Recurse -Filter "ffmpeg.exe" | Select-Object -First 1
    if (-not $bin) { throw "壓縮檔中找不到 ffmpeg.exe" }
    foreach ($n in @("ffmpeg.exe", "ffprobe.exe", "ffplay.exe")) {
        $src = Join-Path $bin.DirectoryName $n
        if (Test-Path $src) {
            Copy-Item $src -Destination (Join-Path $Dest $n) -Force
            Write-Host "已安裝 $n -> $Dest"
        }
    }
    & (Join-Path $Dest "ffmpeg.exe") -hide_banner -version | Select-Object -First 1
    Write-Host "完成。ffmpeg 為 GPL 授權，屬獨立程式，不與 AiMediaStudio 連結。"
}
finally {
    Remove-Item -Recurse -Force $tmp -ErrorAction SilentlyContinue
}
