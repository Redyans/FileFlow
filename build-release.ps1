[CmdletBinding()]
param([switch]$Offline)
$ErrorActionPreference = 'Stop'
Push-Location -LiteralPath $PSScriptRoot
try {
    $flags = @('--release','--locked')
    if ($Offline) { $flags += '--offline' }
    $expected = 'A85E45EA173C71FBA29698C784A2AF6173A3BAAFC522E67B409C3DE6C4AD80C7'
    if ((Get-FileHash -LiteralPath 'tools\rclone\rclone.exe').Hash -ne $expected) {
        throw 'Rebuild the rclone component with tools\rclone\fetch.ps1 first.'
    }
    if ((Get-FileHash -LiteralPath 'tools\rclone\LICENSE.txt').Hash -ne '8cd2e9e750b90a04b7d82dbbca3930c696ae0309d7c10464f90a44f45754cd04') { throw 'Unexpected license file.' }
    cargo fmt --all -- --check
    if ($LASTEXITCODE -ne 0) { throw 'Formatting failed.' }
    cargo test @flags
    if ($LASTEXITCODE -ne 0) { throw 'Tests failed.' }
    cargo build @flags
    if ($LASTEXITCODE -ne 0) { throw 'Build failed.' }

    $dest = Join-Path $PSScriptRoot 'dist'
    $exe = Join-Path $dest 'FileFlow.exe'
    if ((Get-Process -Name FileFlow -ErrorAction SilentlyContinue | Where-Object { $_.Path -eq $exe }) -or
        (Get-Process -Name rclone -ErrorAction SilentlyContinue | Where-Object { $_.Path -eq (Join-Path $dest 'tools\rclone\rclone.exe') })) {
        $dest = Join-Path $PSScriptRoot ('target\portable-' + (Get-Date -Format 'yyyyMMdd-HHmmss'))
        Write-Warning 'The current release is running. Staging in a separate directory.'
    }
    $bin = Join-Path $dest 'tools\rclone'
    New-Item -ItemType Directory -Path $bin -Force | Out-Null
    Copy-Item -LiteralPath 'tools\rclone\rclone.exe','tools\rclone\LICENSE.txt' -Destination $bin -Force
    Copy-Item -LiteralPath 'target\release\FileFlow.exe' -Destination $dest -Force
    $published = Join-Path $dest 'FileFlow.exe'
    if ((Get-FileHash -LiteralPath $published).Hash -ne (Get-FileHash -LiteralPath 'target\release\FileFlow.exe').Hash) { throw 'Copy verification failed' }
    Get-Item -LiteralPath $published | Select-Object FullName,Length,@{Name='Version';Expression={$_.VersionInfo.FileVersion}}
    Get-FileHash -LiteralPath $published,(Join-Path $bin 'rclone.exe'),'Cargo.lock'
    Get-AuthenticodeSignature -LiteralPath $published | Select-Object Status
} finally {
    Pop-Location
}
