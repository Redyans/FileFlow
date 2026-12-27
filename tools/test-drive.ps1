#requires -Version 7.4
# Run in an ordinary Windows desktop session. Only FileFlow mounts/unmounts the drive.
[CmdletBinding()]
param(
    [string]$Exe = (Join-Path $PSScriptRoot '..\dist\FileFlow.exe'),
    [ValidateRange(1, 60)][int]$SampleSeconds = 5
)
$ErrorActionPreference = 'Stop'
if (-not $IsWindows) { throw '需要 Windows 桌面会话。' }
if (Get-Process -Name FileFlow -ErrorAction SilentlyContinue) {
    throw 'FileFlow 正在运行，已保留原窗口并跳过测试。'
}
if (-not ('FileFlowDriveProbe' -as [type])) {
    Add-Type -TypeDefinition @'
using System;
using System.ComponentModel;
using System.Runtime.InteropServices;
using System.Text;
public static class FileFlowDriveProbe {
    [DllImport("kernel32.dll", SetLastError=true)]
    private static extern uint GetLogicalDrives();
    [DllImport("kernel32.dll", CharSet=CharSet.Unicode, SetLastError=true)]
    private static extern uint QueryDosDevice(string name, [Out] char[] target, int size);
    [DllImport("shell32.dll", CharSet=CharSet.Unicode)]
    public static extern uint ExtractIconEx(string path, int index, IntPtr large, IntPtr small, uint count);
    public static bool Visible(char letter) {
        uint mask = GetLogicalDrives();
        if (mask == 0) throw new Win32Exception();
        return (mask & (1u << (letter - 'A'))) != 0;
    }
    public static string Target(char letter) {
        char[] buf = new char[65536];
        if (QueryDosDevice(letter + ":", buf, buf.Length) != 0)
            return new string(buf, 0, Array.IndexOf(buf, '\0'));
        int error = Marshal.GetLastWin32Error();
        if (error == 2) return null;
        throw new Win32Exception(error);
    }
    // MainWindowHandle can ignore hidden top-level windows.
    private delegate bool Visit(IntPtr hwnd, IntPtr arg);
    [DllImport("user32.dll")] private static extern bool EnumWindows(Visit visit, IntPtr arg);
    [DllImport("user32.dll")] private static extern uint GetWindowThreadProcessId(IntPtr hwnd, out uint pid);
    [DllImport("user32.dll", CharSet=CharSet.Unicode)] private static extern int GetWindowText(IntPtr hwnd, StringBuilder text, int count);
    [DllImport("user32.dll")] private static extern bool PostMessageW(IntPtr hwnd, uint msg, IntPtr w, IntPtr l);
    public static IntPtr Window(uint id) {
        IntPtr found = IntPtr.Zero;
        EnumWindows((hwnd, arg) => {
            uint pid;
            GetWindowThreadProcessId(hwnd, out pid);
            if (pid != id) return true;
            var title = new StringBuilder(128);
            GetWindowText(hwnd, title, title.Capacity);
            if (!title.ToString().StartsWith("FileFlow") || !title.ToString().Contains("文件同步")) return true;
            found = hwnd;
            return false;
        }, IntPtr.Zero);
        return found;
    }
    public static bool Close(uint id) {
        IntPtr hwnd = Window(id);
        return hwnd != IntPtr.Zero && PostMessageW(hwnd, 0x0010, IntPtr.Zero, IntPtr.Zero);
    }
}
'@
}

function Get-FileFlowShellStatus([string]$DriveRoot) {
    try {
        $shell = New-Object -ComObject Shell.Application
        $computer = $shell.NameSpace(17)
        if ($null -eq $computer) { return '未验证，无法获取此电脑' }
        for ($i = 0; $i -lt 12; $i++) {
            foreach ($entry in $computer.Items()) {
                if ($entry.Path -eq $DriveRoot) { return '此电脑已列出盘符' }
            }
            Start-Sleep -Milliseconds 250
        }
        Write-Warning 'Shell 可用，但此电脑未列出盘符。'
        return '未通过，此电脑未列出盘符'
    } catch {
        return "未验证，Shell 不可用。$($_.Exception.Message)"
    } finally {
        foreach ($obj in @($computer, $shell)) {
            if ($null -ne $obj) { [void][Runtime.InteropServices.Marshal]::ReleaseComObject($obj) }
        }
    }
}

function Close-FileFlowProbe([Diagnostics.Process]$Process) {
    if ($null -eq $Process -or $Process.HasExited) { return }
    $Process.Refresh()
    [void][FileFlowDriveProbe]::Close($Process.Id)
    if (-not $Process.WaitForExit(3000)) {
        $Process.Refresh()
        [void]$Process.CloseMainWindow()
    }
    if (-not $Process.WaitForExit(12000)) {
        throw "测试进程 $($Process.Id) 未正常关闭。已保留现场，不强制结束进程或移除盘符。"
    }
}

$letter = $null
foreach ($code in 90..68) {
    $candidate = [char]$code
    if ("$($candidate):" -ne $env:SystemDrive -and
        -not [FileFlowDriveProbe]::Visible($candidate) -and
        -not [FileFlowDriveProbe]::Target($candidate) -and
        -not (Get-PSDrive -Name "$candidate" -ErrorAction SilentlyContinue)) {
        $letter = $candidate
        break
    }
}
if (-not $letter) { throw '没有空闲的测试盘符。' }
$driveRoot = "$($letter):\"
$id = [guid]::NewGuid().ToString('N')
$buildRoot = Join-Path (Split-Path -Parent $PSScriptRoot) 'target'
$work = Join-Path $buildRoot "盘符 便携验证 $id"
$data = Join-Path $work 'data'
$source = Join-Path $work '源 文件夹'
$target = Join-Path $work '目标 文件夹'
$fallback = Join-Path $work '隔离 用户目录'
$app = Join-Path $work 'FileFlow.exe'
$settings = Join-Path $data 'settings.json'
$probe = "标识 $id.txt"
$null = New-Item -ItemType Directory -Path $work
$null = New-Item -ItemType Directory -Path $data,$source,$target,$fallback
Copy-Item -LiteralPath $Exe -Destination $app
$hash = (Get-FileHash -LiteralPath $app).Hash
if ($hash -ne (Get-FileHash -LiteralPath $Exe).Hash) { throw '复制程序校验失败。' }
$version = (Get-Item -LiteralPath $app).VersionInfo
if ($version.ProductName -ne 'FileFlow' -or $version.OriginalFilename -ne 'FileFlow.exe' -or
    -not $version.FileVersion -or $version.FileVersion -ne $version.ProductVersion) {
    throw 'EXE 版本资源无效。'
}
$icons = [FileFlowDriveProbe]::ExtractIconEx($app, -1, [IntPtr]::Zero, [IntPtr]::Zero, 0)
if ($icons -eq 0 -or $icons -eq [uint32]::MaxValue) { throw '无法提取 EXE 图标。' }
[IO.File]::WriteAllText((Join-Path $source $probe), $id)
@{
    schema_version = 4
    runtime = @{ close_action = 'Exit' }
    jobs = @(@{
        name = '盘符验证'; trigger = 'Manual'; mode = 'backup'
        source = @{ kind = 'Local'; path = $source }
        target = @{ kind = 'Local'; path = $target }
        virtual_drive = @{ enabled = $true; letter = "$letter"; source = $true }
    })
} | ConvertTo-Json -Depth 6 | Set-Content -LiteralPath $settings -Encoding utf8NoBOM

# Keep even a read-only fallback inside the isolated test directory.
$start = @{
    FilePath = $app; WorkingDirectory = $work; WindowStyle = 'Hidden'; PassThru = $true
    Environment = @{ LOCALAPPDATA = $fallback }
}
$report = [ordered]@{
    Folder = $work; Version = $version.FileVersion; SHA256 = $hash; IconGroups = $icons
    Elevated = [Security.Principal.WindowsPrincipal]::new([Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
    Drive = $driveRoot
}
foreach ($pass in 1,2) {
    if ([FileFlowDriveProbe]::Visible($letter) -or [FileFlowDriveProbe]::Target($letter)) {
        throw '盘符已被占用，已停止验证。'
    }
    $process = $duplicate = $null
    try {
        $timer = [Diagnostics.Stopwatch]::StartNew()
        $process = Start-Process @start
        do {
            if ($process.HasExited) { throw "FileFlow 提前退出，退出码 $($process.ExitCode)。" }
            if ($timer.Elapsed.TotalSeconds -gt 20) { throw '等待 FileFlow 窗口和盘符超时。' }
            Start-Sleep -Milliseconds 40
        } until ([FileFlowDriveProbe]::Visible($letter) -and [FileFlowDriveProbe]::Window($process.Id) -ne [IntPtr]::Zero)
        $report["WindowAndDriveMs$pass"] = $timer.ElapsedMilliseconds
        if ([FileFlowDriveProbe]::Target($letter) -ne "\??\$source" -or
            [IO.File]::ReadAllText($driveRoot + $probe) -cne $id) {
            throw '盘符未指向本次隔离目录，拒绝写入。'
        }
        if ($pass -eq 1) {
            $report.Shell = Get-FileFlowShellStatus $driveRoot
            $duplicate = Start-Process @start
            if (-not $duplicate.WaitForExit(5000) -or $duplicate.ExitCode -ne 0 -or $process.HasExited) {
                throw '单实例验证失败。'
            }
            $folder = "中文 测试 $id"
            $aliasDir = $driveRoot + $folder
            $realDir = Join-Path $source $folder
            if ([FileFlowDriveProbe]::Target($letter) -ne "\??\$source") { throw '测试盘符已变化。' }
            [void][IO.Directory]::CreateDirectory($aliasDir)
            $original = [IO.Path]::Combine($aliasDir, '新建 文件.txt')
            $renamed = [IO.Path]::Combine($aliasDir, '已改名.txt')
            [IO.File]::Copy((Join-Path $source $probe), $original)
            if ([IO.File]::ReadAllText((Join-Path $realDir '新建 文件.txt')) -cne $id) { throw '复制失败。' }
            [IO.File]::WriteAllText($original, '验证修改')
            [IO.File]::Move($original, $renamed)
            if ([IO.File]::Exists((Join-Path $realDir '新建 文件.txt')) -or
                [IO.File]::ReadAllText((Join-Path $realDir '已改名.txt')) -cne '验证修改') {
                throw '修改或改名失败。'
            }
            [IO.File]::Delete($renamed)
            [IO.Directory]::Delete($aliasDir, $false)
            if ([IO.Directory]::Exists($realDir)) { throw '删除验证失败。' }
            Start-Sleep -Seconds 1
            $process.Refresh()
            $cpu = $process.TotalProcessorTime
            Start-Sleep -Seconds $SampleSeconds
            $process.Refresh()
            $report.IdleSeconds = $SampleSeconds
            $report.IdleCpuMs = ($process.TotalProcessorTime - $cpu).TotalMilliseconds
            $report.WorkingSetMiB = [math]::Round($process.WorkingSet64 / 1MB, 2)
            $report.PeakWorkingSetMiB = [math]::Round($process.PeakWorkingSet64 / 1MB, 2)
            $report.PrivateMiB = [math]::Round($process.PrivateMemorySize64 / 1MB, 2)
        }
    } finally {
        try { Close-FileFlowProbe $duplicate } finally { Close-FileFlowProbe $process }
    }
    if ($process.ExitCode -ne 0 -or [FileFlowDriveProbe]::Visible($letter) -or [FileFlowDriveProbe]::Target($letter)) {
        throw '退出码异常或盘符未释放。'
    }
    $saved = Get-Content -LiteralPath $settings -Raw -Encoding utf8 | ConvertFrom-Json
    $job = $saved.jobs[0]
    if ($saved.schema_version -ne 4 -or -not $job.virtual_drive.enabled -or
        -not $job.virtual_drive.source -or $job.virtual_drive.letter -ne "$letter" -or
        $job.trigger -ne 'Manual' -or $job.source.path -ne $source -or
        (Get-ChildItem -LiteralPath $target -Force) -or (Test-Path -LiteralPath (Join-Path $fallback 'FileFlow\settings.json'))) {
        throw '任务配置未保留或手动任务意外执行。'
    }
}
$report.Passed = '双次启动和释放、单实例、配置恢复、盘符复制修改改名删除。手动任务未执行同步。'
[pscustomobject]$report
