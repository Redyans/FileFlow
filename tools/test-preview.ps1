#requires -Version 7.4
# Build with cargo build --locked --features validation --bin FileFlow.
[CmdletBinding()]
param(
    [string]$Exe = (Join-Path $PSScriptRoot '..\target\debug\FileFlow.exe'),
    [switch]$CloseChoices
)
$ErrorActionPreference = 'Stop'
if (-not $IsWindows) { throw '需要 Windows 桌面会话。' }

$buildRoot = Join-Path (Split-Path -Parent $PSScriptRoot) 'target'
$work = Join-Path $buildRoot ('预览 截图 ' + [guid]::NewGuid().ToString('N'))
$data = Join-Path $work 'data'
$source = Join-Path $work '源 文件夹'
$target = Join-Path $work '目标 文件夹'
$fallback = Join-Path $work '隔离 用户目录'
$settings = Join-Path $data 'settings.json'
$app = Join-Path $work 'FileFlow.exe'
$null = New-Item -ItemType Directory -Path $work
$null = New-Item -ItemType Directory -Path $data,$source,$target,$fallback
Write-Host "截图目录 $work"
Copy-Item -LiteralPath $Exe -Destination $app
if ((Get-FileHash -LiteralPath $app).Hash -ne (Get-FileHash -LiteralPath $Exe).Hash) {
    throw '复制程序校验失败。'
}

# Refuse a production binary or an older validation build sharing the user's singleton.
$mutexName = 'Local\FileFlow.Validation.Singleton.v1'
$reader = [IO.StreamReader]::new($app, [Text.Encoding]::Latin1, $false)
try {
    $buffer = [char[]]::new(65536)
    $tail = ''
    $preview = $isolated = $false
    $close = !$CloseChoices
    while (($length = $reader.Read($buffer, 0, $buffer.Length)) -gt 0) {
        $chunk = $tail + [string]::new($buffer, 0, $length)
        $preview = $preview -or $chunk.Contains('--show-preview')
        $isolated = $isolated -or $chunk.Contains($mutexName)
        $close = $close -or $chunk.Contains('--show-close')
        if ($preview -and $isolated -and $close) { break }
        $tail = $chunk.Substring([Math]::Max(0, $chunk.Length - $mutexName.Length))
    }
    if (-not ($preview -and $isolated)) { throw '请先使用 --features validation 构建带独立实例标识的预览验证程序。' }
    if (!$close) { throw '验证程序缺少关闭选择截图入口，请先重新构建。' }
} finally { $reader.Dispose() }

$notes = Join-Path $source '项目 文档'
$null = New-Item -ItemType Directory -Path $notes
[IO.File]::WriteAllText((Join-Path $notes '会议记录.md'), '# 新增会议记录')
[IO.File]::WriteAllText((Join-Path $source '进度表.csv'), "项目,状态`n素材整理,已完成")
[IO.File]::WriteAllText((Join-Path $target '进度表.csv'), '旧版')
[IO.File]::WriteAllText((Join-Path $source '编辑缓存.tmp'), '此文件应被排除')
[IO.File]::WriteAllText((Join-Path $target '历史归档.txt'), '仅在目标目录保留')
$same = Join-Path $source '使用说明.txt'
$copy = Join-Path $target '使用说明.txt'
[IO.File]::WriteAllText($same, '两端内容相同')
[IO.File]::Copy($same, $copy)
[IO.File]::SetLastWriteTimeUtc($copy, [IO.File]::GetLastWriteTimeUtc($same))

function Get-FileFlowPreviewState {
    $entries = Get-ChildItem -LiteralPath $source,$target -Recurse -Force | Sort-Object FullName
    foreach ($item in $entries) {
        if ($item.PSIsContainer) { $item.FullName; continue }
        "$($item.FullName) $($item.LastWriteTimeUtc.Ticks) $((Get-FileHash -LiteralPath $item.FullName).Hash)"
    }
}
$baseline = @(Get-FileFlowPreviewState)
$start = @{
    FilePath = $app; WorkingDirectory = $work; WindowStyle = 'Hidden'; PassThru = $true
    Environment = @{ LOCALAPPDATA = $fallback }
}
$cases = @(
    @{ File = 'preview-dark.png';       Width = 1150; Height = 760; Scale = '1' }
    @{ File = 'preview-min.png';        Width = 800;  Height = 550; Scale = '1' }
    @{ File = 'preview-light-125.png';  Width = 1150; Height = 760; Scale = '1.25'; Light = $true }
    @{ File = 'preview-system-150.png'; Width = 1200; Height = 825; Scale = '1.5'; System = $true }
)
if ($CloseChoices) {
    $cases = @(foreach ($item in $cases) {
        foreach ($mode in 'close','performance') {
            $case = $item.Clone()
            $case.File = $case.File.Replace('preview-', "$mode-")
            $case.Mode = "--show-$mode"
            $case
        }
    })
}
foreach ($case in $cases) {
    @{
        schema_version = 4; chosen = 0; light = [bool]$case.Light; follow_system = [bool]$case.System
        jobs = @(@{
            name = '项目文档增量备份'; trigger = 'Manual'; mode = 'backup'; exclude = '*.tmp'
            source = @{ kind = 'Local'; path = $source }
            target = @{ kind = 'Local'; path = $target }
        })
    } | ConvertTo-Json -Depth 6 | Set-Content -LiteralPath $settings -Encoding utf8NoBOM
    $configHash = (Get-FileHash -LiteralPath $settings).Hash
    $mutex = $null
    if ([Threading.Mutex]::TryOpenExisting($mutexName, [ref]$mutex)) {
        $mutex.Dispose()
        throw '另一个验证实例正在运行，请等它退出后再试。'
    }
    $arguments = @('--capture', $case.File, $case.Width, $case.Height, $case.Scale, ($case.Mode ?? '--show-preview'))
    $process = Start-Process @start -ArgumentList $arguments
    try {
        if (-not $process.WaitForExit(30000)) {
            [void]$process.CloseMainWindow()
            if (-not $process.WaitForExit(5000)) { throw "验证进程 $($process.Id) 未退出，已保留现场。" }
            throw "等待截图超时 $($case.File)"
        }
        if ($process.ExitCode -ne 0) { throw "截图进程退出码 $($process.ExitCode)" }
    } finally { $process.Dispose() }
    if ((Compare-Object $baseline @(Get-FileFlowPreviewState) -CaseSensitive) -or
        (Get-FileHash -LiteralPath $settings).Hash -ne $configHash) {
        throw '预览期间样本或设置发生变化。'
    }
    $path = Join-Path $work $case.File
    $image = [IO.File]::ReadAllBytes($path)
    if ($image.Length -lt 33 -or [BitConverter]::ToString($image, 0, 8) -ne '89-50-4E-47-0D-0A-1A-0A') {
        throw "截图文件无效 $path"
    }
    [pscustomobject]@{
        File = $case.File; Scale = $case.Scale
        Width = [Net.IPAddress]::NetworkToHostOrder([BitConverter]::ToInt32($image, 16))
        Height = [Net.IPAddress]::NetworkToHostOrder([BitConverter]::ToInt32($image, 20))
        Bytes = $image.Length
    }
}
