[CmdletBinding()]
param([ValidateNotNullOrEmpty()][string]$ReleaseDir = 'dist')
$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot -Parent
if (-not [IO.Path]::IsPathRooted($ReleaseDir)) {
    $ReleaseDir = Join-Path $root $ReleaseDir
}
# A staged portable-* pattern must resolve to one build, never an arbitrary latest one.
if ($ReleaseDir.Contains('*')) {
    $candidates = @(Get-Item -Path $ReleaseDir | Where-Object { $_.PSIsContainer })
    if ($candidates.Count -ne 1) { throw "Specify exactly one release directory: $ReleaseDir" }
    $ReleaseDir = $candidates[0].FullName
}
$release = Get-Item -LiteralPath $ReleaseDir
if (-not $release.PSIsContainer) { throw "Not a release directory: $ReleaseDir" }
$folder = Join-Path $root 'target\packages'
New-Item -ItemType Directory -Path $folder -Force | Out-Null
$version = [regex]::Match((Get-Content -LiteralPath (Join-Path $root 'Cargo.toml') -Raw), '(?m)^version\s*=\s*"([0-9]+\.[0-9]+\.[0-9]+)"').Groups[1].Value
if (-not $version) { throw 'Package version is missing.' }
$exe = Join-Path $release.FullName 'FileFlow.exe'
$info = (Get-Item -LiteralPath $exe).VersionInfo
if ($info.ProductName -ne 'FileFlow' -or $info.ProductVersion -ne $version -or $info.FileVersion -ne $version) {
    throw "Expected FileFlow $version at $exe. Check the selected release directory."
}
$path = Join-Path $folder "FileFlow-$version-windows-x64-portable.zip"
$tmp = Join-Path $folder ('portable-' + [guid]::NewGuid().ToString() + '.zip')
Add-Type -AssemblyName System.IO.Compression.FileSystem
$map = [ordered]@{
    'FileFlow.exe' = $exe
    'tools/rclone/rclone.exe' = Join-Path $release.FullName 'tools\rclone\rclone.exe'
    'tools/rclone/LICENSE.txt' = Join-Path $release.FullName 'tools\rclone\LICENSE.txt'
}
foreach ($doc in @(
    'README.md', 'docs/baidu.md', 'docs/alipan.md', 'docs/115.md', 'docs/providers.md',
    'docs/bridge.md', 'docs/service.md', 'docs/snapshot.md', 'docs/virtual-drive.md',
    'docs/virtual-drive.png', 'docs/performance.png', 'docs/close.png', 'docs/advanced.png', 'docs/connections.png',
    'docs/release.md', 'docs/tasks.png', 'docs/wizard.png', 'docs/baidu-target.png'
)) {
    $map[$doc] = Join-Path $root $doc
}
# Never archive the user's data directory, command history or connection state.
$files = @($map.GetEnumerator() | ForEach-Object {
    $item = Get-Item -LiteralPath $_.Value
    [ordered]@{ path = $_.Key; bytes = $item.Length; sha256 = (Get-FileHash -LiteralPath $item.FullName -Algorithm SHA256).Hash }
})
$manifest = [ordered]@{
    product = 'FileFlow'
    version = $version
    platform = 'windows-x64'
    built_at = (Get-Date -Format 'o')
    signed = ((Get-AuthenticodeSignature -LiteralPath $exe).Status -eq 'Valid')
    cargo_lock_sha256 = (Get-FileHash -LiteralPath (Join-Path $root 'Cargo.lock') -Algorithm SHA256).Hash
    files = $files
} | ConvertTo-Json -Depth 6
$zip = [IO.Compression.ZipFile]::Open($tmp, [IO.Compression.ZipArchiveMode]::Create)
try {
    foreach($entry in $map.GetEnumerator()){
        [IO.Compression.ZipFileExtensions]::CreateEntryFromFile($zip, $entry.Value, $entry.Key, [IO.Compression.CompressionLevel]::Optimal) | Out-Null
    }
    $entry = $zip.CreateEntry('release-manifest.json', [IO.Compression.CompressionLevel]::Optimal)
    $writer = [IO.StreamWriter]::new($entry.Open(), [Text.UTF8Encoding]::new($false))
    try { $writer.Write($manifest) } finally { $writer.Dispose() }
} finally { $zip.Dispose() }
$verify = [IO.Compression.ZipFile]::OpenRead($tmp)
try {
    if($verify.Entries.Count -ne ($map.Count + 1)){ throw 'Incomplete ZIP' }
    if (-not $verify.GetEntry('release-manifest.json')) { throw 'Missing release manifest' }
    foreach($original in $files){
        $entry = $verify.GetEntry($original.path)
        if (-not $entry) { throw "Missing file: $($original.path)" }
        $stream = $entry.Open()
        try {
            $hash = (Get-FileHash -InputStream $stream -Algorithm SHA256).Hash
            if ($hash -ne $original.sha256) { throw "File verification failed: $($entry.FullName)" }
        } finally { $stream.Dispose() }
    }
} finally { $verify.Dispose() }
if ([IO.Path]::GetDirectoryName([IO.Path]::GetFullPath($tmp)) -ne $folder -or [IO.Path]::GetDirectoryName([IO.Path]::GetFullPath($path)) -ne $folder) {throw 'Invalid package directory'}
Move-Item -LiteralPath $tmp -Destination $path -Force
Get-FileHash -LiteralPath $path

