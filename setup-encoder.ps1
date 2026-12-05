$ErrorActionPreference = 'Stop'
$toolsPath = Join-Path $PSScriptRoot 'tools'
New-Item -ItemType Directory -Path $toolsPath -Force | Out-Null
$archivePath = Join-Path $toolsPath 'ffmpeg.zip'
$downloadUrl = 'https://www.gyan.dev/ffmpeg/builds/ffmpeg-release-essentials.zip'
Invoke-WebRequest -Uri $downloadUrl -OutFile $archivePath
$checksumText = (Invoke-WebRequest -Uri "$downloadUrl.sha256").Content
$expectedHash = [regex]::Match([string]$checksumText, '(?i)[0-9a-f]{64}').Value
if (!$expectedHash -or (Get-FileHash -LiteralPath $archivePath -Algorithm SHA256).Hash -ne $expectedHash) {
    throw 'FFmpeg checksum mismatch'
}
Expand-Archive -LiteralPath $archivePath -DestinationPath $toolsPath -Force
$encoderPath = Get-ChildItem -LiteralPath $toolsPath -Filter ffmpeg.exe -Recurse | Select-Object -First 1
$probePath = Get-ChildItem -LiteralPath $toolsPath -Filter ffprobe.exe -Recurse | Select-Object -First 1
Copy-Item -LiteralPath $encoderPath.FullName -Destination (Join-Path $toolsPath 'ffmpeg.exe')
Copy-Item -LiteralPath $probePath.FullName -Destination (Join-Path $toolsPath 'ffprobe.exe')
Write-Output 'FFmpeg is ready in tools/'
