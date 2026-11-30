# Builds dist\VideoClipper.exe (single file, FFmpeg + translations bundled).
# Requires: Python 3.10+, internet access on first run (downloads FFmpeg).
$ErrorActionPreference = "Stop"
Set-Location $PSScriptRoot

python -m pip install --upgrade pyinstaller

if (-not (Test-Path ffmpeg.exe)) {
    Write-Host "Downloading FFmpeg (GPL static build from BtbN/FFmpeg-Builds)..."
    $ProgressPreference = "SilentlyContinue"
    New-Item -ItemType Directory -Force ffmpeg_dl | Out-Null
    Invoke-WebRequest "https://github.com/BtbN/FFmpeg-Builds/releases/download/latest/ffmpeg-master-latest-win64-gpl.zip" -OutFile ffmpeg_dl\ffmpeg.zip
    Expand-Archive ffmpeg_dl\ffmpeg.zip -DestinationPath ffmpeg_dl -Force
    Copy-Item (Get-ChildItem ffmpeg_dl -Recurse -Filter ffmpeg.exe | Select-Object -First 1).FullName ffmpeg.exe
}

python -m PyInstaller --noconfirm --onefile --windowed --name VideoClipper `
    --add-binary "ffmpeg.exe;." --add-data "lang;lang" video_clipper.py

Write-Host "Done: dist\VideoClipper.exe"
