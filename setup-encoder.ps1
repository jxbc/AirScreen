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

$nvencPath = Join-Path $toolsPath 'nvenc'
$nvencArchive = Join-Path $toolsPath 'NVEncC_9.43_x64.7z'
$nvencHash = '28e46b2d4fc8be124217195099a89652cbf19c3ffb5d1bca8d44f45b0a7c5929'
if (!(Test-Path -LiteralPath $nvencArchive) -or (Get-FileHash -LiteralPath $nvencArchive -Algorithm SHA256).Hash -ne $nvencHash) {
    Invoke-WebRequest -Uri 'https://github.com/rigaya/NVEnc/releases/download/9.43/NVEncC_9.43_x64.7z' -OutFile $nvencArchive
}
if ((Get-FileHash -LiteralPath $nvencArchive -Algorithm SHA256).Hash -ne $nvencHash) {
    throw 'NVEncC checksum mismatch'
}
New-Item -ItemType Directory -Path $nvencPath -Force | Out-Null
$nvencFiles = @(
    'NVEncC64.exe', 'avcodec-63.dll', 'avdevice-63.dll', 'avfilter-12.dll',
    'avformat-63.dll', 'avutil-61.dll', 'swresample-7.dll', 'libass-9.dll',
    'cudart64_110.dll', 'cudart64_12.dll', 'NVEncNVOFFRUC.dll', 'NvOFFRUC.dll',
    'msvcp140.dll', 'vcruntime140.dll', 'vcruntime140_1.dll'
)
& tar.exe -xf $nvencArchive -C $nvencPath @nvencFiles
if ($LASTEXITCODE -ne 0) { throw 'Could not unpack NVEncC' }
Invoke-WebRequest -Uri 'https://raw.githubusercontent.com/rigaya/NVEnc/9.43/NVEnc_license.txt' -OutFile (Join-Path $nvencPath 'LICENSE-NVEnc.txt')
Write-Output 'NVDEC, FRUC and NVENC are ready in tools/nvenc/'
