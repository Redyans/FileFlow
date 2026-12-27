# FileFlow 的可选 Windows 服务

适用于 Windows 10/11 x64。需要在用户未登录时运行已确认的计划任务，才需要部署服务。只在登录后运行时可直接使用桌面程序。默认不安装服务，普通启动也不会请求管理员权限。

## 先准备任务和账户

1. 选择有密码、可“作为服务登录”的普通本机或域账户。部署服务的管理员只负责注册，实际运行账户避免使用管理员或 LocalSystem。按任务授予源目录读取、目标目录修改权限。双向同步还要有源目录修改权限。先用该账户登录一次、完成桌面端配置与预览，批准确实需要自动运行的任务。
2. 将完整发布目录放到固定本机路径，例如 `C:\Program Files\FileFlow`。只允许受信管理员修改 EXE、连接组件及其上层目录。检查 NTFS 权限，预建同级 `data` 目录，只向指定运行账户授予修改权限。其他普通账户也不应有修改配置、日志、缓存或任务路径的权限。可写配置能够改变备份来源和去向。
3. 文件配置优先读取程序旁的 `data\settings.json`，写入失败时可能改用运行账户的 `%LOCALAPPDATA%\FileFlow`。确认该账户在桌面模式下使用的是预期配置目录。云盘连接凭据受当前 Windows 用户的 DPAPI 保护。换机器或账户时请在新账户下重新授权。服务运行时不能弹出登录窗口，凭据过期需停服后重新授权。
4. 使用绝对路径。NAS 使用 `\\server\share\folder` 并确认运行账户具备共享及 NTFS 权限。盘符映射按登录会话隔离，桌面上的映射盘在服务会话中可能不可见。首次试用请选一小组独立样本，先确认网络、设备、重启后的目录可用性和自动覆盖规则。
5. 退出桌面程序并关掉它的登录自启动。服务与桌面程序避免并行使用同一配置或操作同一目录。修改配置、升级程序或重新授权时先停服，完成后退出桌面程序再启动服务。

## 手动注册与验证

以下步骤只在明确选择部署时，由管理员在 PowerShell 中执行。先确认服务名 `FileFlow` 未被其他程序占用，并按实际路径修改命令中的 EXE 位置。凭据使用 Windows 交互提示输入，不要把密码写入命令行或配置文件。

```powershell
$account = Get-Credential -Message '输入已经配置好 FileFlow 任务的普通 Windows 账户'
if ($null -eq $account) { throw '已取消' }
New-Service -Name 'FileFlow' -DisplayName 'FileFlow 文件同步与备份' -StartupType Manual -Credential $account -BinaryPathName '"C:\Program Files\FileFlow\FileFlow.exe" --service'
Remove-Variable account
Start-Service -Name 'FileFlow'
Get-Service -Name 'FileFlow'
```

`--service` 只能由 Windows 服务控制管理器调用。启动时可立即触发已批准的“软件启动”任务。检查任务输出与配置目录中 `logs\runs.jsonl` 的结果，再决定是否改为系统启动时运行。若登录失败或拒绝访问，检查服务属性中的登录账户、密码、“作为服务登录”权限和组策略。服务报告运行状态只表示调度器已启动，具体任务的结果以日志和目标文件为准。

```powershell
Set-Service -Name 'FileFlow' -StartupType Automatic
```

服务使用与桌面端相同的并发队列，上限为三个任务。写入目录与另一任务的源或目标重叠时会等待。选用 VSS 的任务要求服务账号具备创建快照的权限。

服务接收“停止”和系统关机通知后会请求取消并等待工作线程退出。设备断开、网络超时和大文件写入可能延长停止时间，强制关机可能留下未完成的临时文件。恢复后请重新预览并核对结果。服务不接受桌面交互或服务级暂停命令。

## 停止及卸载

以管理员身份执行以下命令。先核对服务的可执行文件路径，确认只删除自己的 FileFlow 注册项。若已停止，可跳过第一行。

```powershell
Stop-Service -Name 'FileFlow' -ErrorAction Stop
Get-Service -Name 'FileFlow'
sc.exe delete FileFlow
```

确认状态为 `Stopped` 后才执行最后一行。卸载服务不会删除发布目录、配置、日志、版本隔离区或备份数据。若“服务”管理界面仍开着，注册项可能等窗口关闭后才消失。

## 验证范围

内部测试模拟停止、关机、状态更新与调度器异常。未在当前机器注册、启动或卸载真实服务。跨会话账户权限、未登录时的云端授权刷新、映射盘和网络断开恢复均未验证。

参考微软文档 [ServiceMain](https://learn.microsoft.com/en-us/windows/win32/services/service-servicemain-function)、[服务与网络驱动器](https://learn.microsoft.com/en-us/windows/win32/services/services-and-redirected-drives) 和 [New-Service](https://learn.microsoft.com/en-us/powershell/module/microsoft.powershell.management/new-service)。
