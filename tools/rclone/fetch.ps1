# Rebuild the FileFlow connector package from the fixed upstream release.
[CmdletBinding()]
param([string]$Archive)
$ErrorActionPreference = 'Stop'
$version = 'v1.76.1'
$baseName = "rclone-$version-windows-amd64"
$zipHash = 'dd427474e0cdb8bf1461c742340c893f153ec7bede92e5c1c80659248ec1dfa8'
$exeHash = 'a85e45ea173c71fba29698c784a2af6173a3baafc522e67b409c3de6c4ad80c7'
$licenseHash = '8cd2e9e750b90a04b7d82dbbca3930c696ae0309d7c10464f90a44f45754cd04'
$stage = Join-Path $PSScriptRoot ([guid]::NewGuid().ToString())
$zipFile = Join-Path $stage 'package.zip'
$license = Join-Path $stage 'LICENSE.txt'
$exe = Join-Path $stage 'rclone.exe'
New-Item -ItemType Directory -Path $stage | Out-Null
try {
    if ($Archive) {
        $zipFile = (Resolve-Path -LiteralPath $Archive).Path
    } else {
        Invoke-WebRequest -UseBasicParsing -Uri "https://github.com/rclone/rclone/releases/download/$version/$baseName.zip" -OutFile $zipFile
    }
    # Official checksum manifest at https://downloads.rclone.org/v1.76.1/SHA256SUMS
    if ((Get-FileHash -LiteralPath $zipFile -Algorithm SHA256).Hash -ne $zipHash) { throw 'Unexpected rclone ZIP hash.' }
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    $zip = [IO.Compression.ZipFile]::OpenRead($zipFile)
    try {
        [IO.Compression.ZipFileExtensions]::ExtractToFile($zip.GetEntry("$baseName/rclone.exe"), $exe)
    } finally { $zip.Dispose() }
    Invoke-WebRequest -UseBasicParsing -Uri "https://raw.githubusercontent.com/rclone/rclone/$version/COPYING" -OutFile $license
    if ((Get-FileHash -LiteralPath $exe -Algorithm SHA256).Hash -ne $exeHash) { throw 'Unexpected rclone EXE hash.' }
    if ((Get-FileHash -LiteralPath $license -Algorithm SHA256).Hash -ne $licenseHash) { throw 'Unexpected license hash.' }
    Copy-Item -LiteralPath $exe,$license -Destination $PSScriptRoot -Force
} finally {
    $expectedRoot = [IO.Path]::GetFullPath($PSScriptRoot)
    if ([IO.Path]::GetDirectoryName([IO.Path]::GetFullPath($stage)) -eq $expectedRoot) {
        Remove-Item -LiteralPath $stage -Force -Recurse
    }
}

