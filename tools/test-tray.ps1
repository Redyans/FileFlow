#requires -Version 7.4
[CmdletBinding()]
param(
    [string]$Exe=(Join-Path $PSScriptRoot '..\dist\FileFlow.exe'),
    [ValidateRange(1,60)][int]$SampleSeconds=5,
    [ValidateRange(1,20)][int]$Cycles=1,
    [switch]$CloseChoices
)
$ErrorActionPreference='Stop'
if(Get-Process -Name FileFlow -ErrorAction SilentlyContinue){throw '已有 FileFlow 实例，保留原窗口。'}
if(-not ('FileFlowTrayProbe' -as [type])){
    Add-Type -TypeDefinition @"
using System;
using System.Runtime.InteropServices;
using System.Text;
public static class FileFlowTrayProbe {
    private delegate bool Visit(IntPtr hwnd,IntPtr arg);
    [DllImport("user32.dll")] private static extern bool EnumWindows(Visit cb,IntPtr param);
    [DllImport("user32.dll")] private static extern uint GetWindowThreadProcessId(IntPtr hwnd,out uint pid);
    [DllImport("user32.dll",CharSet=CharSet.Unicode)] private static extern int GetWindowText(IntPtr hwnd,StringBuilder s,int n);
    [DllImport("user32.dll",CharSet=CharSet.Unicode)] private static extern int GetClassName(IntPtr hwnd,StringBuilder s,int n);
    [DllImport("user32.dll")] private static extern bool PostMessageW(IntPtr hwnd,uint msg,IntPtr w,IntPtr l);
    [DllImport("user32.dll")] private static extern uint MapVirtualKeyW(uint key,uint type);
    [DllImport("user32.dll")] private static extern bool IsIconic(IntPtr hwnd);
    public static IntPtr Find(uint pid,bool tray) {
        IntPtr found=IntPtr.Zero;
        EnumWindows((hwnd,arg)=>{
            uint id;
            GetWindowThreadProcessId(hwnd,out id);
            if(id!=pid)return true;
            var text=new StringBuilder(160);
            if(tray){
                GetClassName(hwnd,text,text.Capacity);
                if(text.ToString()!="WinTool.FileFlow.Tray.v1")return true;
            }else{
                GetWindowText(hwnd,text,text.Capacity);
                if(!text.ToString().Contains("文件同步与备份"))return true;
            }
            found=hwnd;
            return false;
        },IntPtr.Zero);
        return found;
    }
    public static bool Close(uint pid,bool tray) {
        var hwnd=Find(pid,tray);
        return hwnd!=IntPtr.Zero && PostMessageW(hwnd,0x10,IntPtr.Zero,IntPtr.Zero);
    }
    // Only address the isolated test PID. Never send input to the foreground application.
    public static bool Key(uint pid,uint key) {
        var hwnd=Find(pid,false);
        uint code=(MapVirtualKeyW(key,0)<<16)|1;
        return hwnd!=IntPtr.Zero
            && PostMessageW(hwnd,0x100,(IntPtr)key,(IntPtr)code)
            && PostMessageW(hwnd,0x101,(IntPtr)key,(IntPtr)unchecked((int)(code|0xC0000000u)));
    }
    public static bool Minimized(uint pid) {
        var hwnd=Find(pid,false);
        return hwnd!=IntPtr.Zero && IsIconic(hwnd);
    }
    public static bool Restore(uint pid) {
        var hwnd=Find(pid,false);
        return hwnd!=IntPtr.Zero && PostMessageW(hwnd,0x112,(IntPtr)0xF120,IntPtr.Zero);
    }
}
"@
}
$root=Join-Path (Split-Path -Parent $PSScriptRoot) ('target\托盘 验证 '+[guid]::NewGuid().ToString('N'))
$data=Join-Path $root 'data'
New-Item -ItemType Directory -Path $data -Force | Out-Null
$copy=Join-Path $root 'FileFlow.exe'
Copy-Item -LiteralPath $Exe -Destination $copy
if((Get-FileHash -LiteralPath $copy).Hash -ne (Get-FileHash -LiteralPath $Exe).Hash){throw '副本校验失败'}
$settings=Join-Path $data 'settings.json'
# Exercise the legacy close_to_tray migration before checking the new default.
$config=@{schema_version=4;runtime=@{quiet_login=$true;close_to_tray=$true};jobs=@(@{name='未启用的手动任务';trigger='Manual'})}
$config | ConvertTo-Json -Depth 6 | Set-Content -LiteralPath $settings -Encoding utf8NoBOM
$start=@{FilePath=$copy;WorkingDirectory=$root;WindowStyle='Hidden';PassThru=$true;Environment=@{LOCALAPPDATA=$root}}
function Wait-FileFlowProbeWindow([bool]$Tray) {
    $wait=[Diagnostics.Stopwatch]::StartNew()
    while([FileFlowTrayProbe]::Find($proc.Id,$Tray) -eq [IntPtr]::Zero){
        if($proc.HasExited -or $wait.Elapsed.TotalSeconds -gt 20){throw "等待窗口超时。PID $($proc.Id)"}
        Start-Sleep -Milliseconds 25
    }
}
$report=[ordered]@{Version=(Get-Item $copy).VersionInfo.ProductVersion;SampleSeconds=$SampleSeconds}
foreach($pass in 1,2) {
    $timer=[Diagnostics.Stopwatch]::StartNew()
    $proc=Start-Process @start -ArgumentList '--autostart'
    try {
        Wait-FileFlowProbeWindow $true
        $report["TrayMs$pass"]=$timer.ElapsedMilliseconds
        if([FileFlowTrayProbe]::Find($proc.Id,$false) -ne [IntPtr]::Zero){throw '出现意外主窗口'}
        if($pass -eq 1) {
            Start-Sleep -Seconds 1
            $proc.Refresh()
            $before=$proc.TotalProcessorTime
            Start-Sleep -Seconds $SampleSeconds
            $proc.Refresh()
            $report.CpuMs=($proc.TotalProcessorTime-$before).TotalMilliseconds
            $report.WorkingSetMiB=[Math]::Round($proc.WorkingSet64/1MB,2)
            $report.PrivateMiB=[Math]::Round($proc.PrivateMemorySize64/1MB,2)
            $report.PeakMiB=[Math]::Round($proc.PeakWorkingSet64/1MB,2)
            $report.Cycles=@(foreach($i in 1..$Cycles){
                $dup=Start-Process @start
                if (!$dup.WaitForExit(8000) -or $dup.ExitCode -ne 0){throw '重复启动异常'}
                Wait-FileFlowProbeWindow $false
                Start-Sleep -Seconds 2
                $proc.Refresh()
                $gui=[Math]::Round($proc.WorkingSet64/1MB,2)
                $privateGui=[Math]::Round($proc.PrivateMemorySize64/1MB,2)
                if(-not [FileFlowTrayProbe]::Close($proc.Id,$false)){throw '未能关闭副本窗口'}
                Wait-FileFlowProbeWindow $true
                Start-Sleep -Seconds 2
                $proc.Refresh()
                [pscustomobject]@{
                    GuiMiB=$gui; GuiPrivateMiB=$privateGui
                    AfterRestoreMiB=[Math]::Round($proc.WorkingSet64/1MB,2)
                    AfterPrivateMiB=[Math]::Round($proc.PrivateMemorySize64/1MB,2)
                    Handles=$proc.HandleCount
                }
            })
        }
    } finally {
        if(!$proc.HasExited -and ![FileFlowTrayProbe]::Close($proc.Id,$true)){
            [void][FileFlowTrayProbe]::Close($proc.Id,$false)
            if(!$proc.WaitForExit(2000)){[void][FileFlowTrayProbe]::Close($proc.Id,$true)}
        }
        if(!$proc.WaitForExit(10000) -or $proc.ExitCode -ne 0){throw "副本未安全退出。PID $($proc.Id)"}
    }
}
if($CloseChoices){
    function Send-FileFlowProbeKey([char]$Key){
        if($proc.HasExited -or ![FileFlowTrayProbe]::Key($proc.Id,[uint32]$Key)){
            throw "关闭选择按键未送达副本窗口。PID $($proc.Id)"
        }
        Start-Sleep -Milliseconds 250
    }
    function Request-FileFlowProbeClose {
        if($proc.HasExited -or ![FileFlowTrayProbe]::Close($proc.Id,$false)){throw '关闭请求失败'}
        Start-Sleep -Milliseconds 350
    }
    function Wait-FileFlowProbeMinimized([bool]$Expected) {
        $wait=[Diagnostics.Stopwatch]::StartNew()
        while([FileFlowTrayProbe]::Minimized($proc.Id) -ne $Expected){
            if($proc.HasExited -or $wait.Elapsed.TotalSeconds -gt 5){throw "任务栏最小化状态异常，预期 $Expected"}
            Start-Sleep -Milliseconds 25
        }
        Wait-FileFlowProbeWindow $false
    }
    function Assert-FileFlowProbeChoice([string]$Choice){
        $saved=Get-Content -LiteralPath $settings -Raw -Encoding utf8 | ConvertFrom-Json
        $actual=$saved.runtime.close_action ?? 'Ask'
        if($actual -cne $Choice -or $saved.runtime.close_to_tray -and $Choice -ne 'Tray'){
            throw "关闭偏好异常，预期 $Choice，实际 $actual"
        }
    }
    $config.Remove('runtime')
    foreach($case in 'CancelAndRestore','RememberTray','RestartTray','RememberExit','RestartExit'){
        if(!$case.StartsWith('Restart')){
            $config | ConvertTo-Json -Depth 6 | Set-Content -LiteralPath $settings -Encoding utf8NoBOM
        }
        $proc=Start-Process @start -ArgumentList '--autostart'
        try {
            Wait-FileFlowProbeWindow $false
            Start-Sleep -Milliseconds 800
            Request-FileFlowProbeClose
            if($case -eq 'CancelAndRestore'){
                Send-FileFlowProbeKey R
                Send-FileFlowProbeKey ([char]27)
                Send-FileFlowProbeKey X
                Wait-FileFlowProbeMinimized $false
                Assert-FileFlowProbeChoice Ask
                Request-FileFlowProbeClose
                Send-FileFlowProbeKey M
                Wait-FileFlowProbeMinimized $true
                if(![FileFlowTrayProbe]::Restore($proc.Id)){throw '任务栏恢复失败'}
                Wait-FileFlowProbeMinimized $false
                Start-Sleep -Milliseconds 350
                Request-FileFlowProbeClose
                Send-FileFlowProbeKey X
            } elseif($case.StartsWith('Remember')){
                Send-FileFlowProbeKey R
                if($case.EndsWith('Tray')){ Send-FileFlowProbeKey T } else { Send-FileFlowProbeKey X }
            }
            if($case.EndsWith('Tray')){
                Wait-FileFlowProbeWindow $true
                if([FileFlowTrayProbe]::Find($proc.Id,$false) -ne [IntPtr]::Zero){throw '托盘模式仍保留主窗口'}
                if(![FileFlowTrayProbe]::Close($proc.Id,$true)){throw '未能退出托盘'}
            }
            if(!$proc.WaitForExit(10000) -or $proc.ExitCode -ne 0){throw "副本未正常退出，场景 $case"}
            $choice=if($case.EndsWith('Tray')){'Tray'}elseif($case.EndsWith('Exit')){'Exit'}else{'Ask'}
            Assert-FileFlowProbeChoice $choice
            $report[$case]=$true
        } finally {
            if(!$proc.HasExited -and ![FileFlowTrayProbe]::Close($proc.Id,$true)){
                if([FileFlowTrayProbe]::Minimized($proc.Id)){[void][FileFlowTrayProbe]::Restore($proc.Id)}
                Start-Sleep -Milliseconds 300
                [void][FileFlowTrayProbe]::Close($proc.Id,$false)
                Start-Sleep -Milliseconds 400
                if(!$proc.HasExited -and ![FileFlowTrayProbe]::Close($proc.Id,$true)){
                    [void][FileFlowTrayProbe]::Key($proc.Id,0x58)
                }
            }
            if(!$proc.WaitForExit(5000)){Write-Warning "保留未退出的测试副本 PID $($proc.Id) $root"}
            $proc.Dispose()
        }
    }
}
[pscustomobject]$report
