# SPDX-License-Identifier: MIT
# First logon, as SYSTEM: add the network and NVIDIA drivers, allow Remote Desktop, switch the guest off.
# There is no card yet. Windows installs the staged driver when it sees one.
$user = (Get-CimInstance Win32_ComputerSystem).UserName
if (-not $user) { exit }
Start-Sleep 5
$com = New-Object System.IO.Ports.SerialPort COM1,115200; $com.NewLine = "`r`n"; $com.Open()
function say($s) { foreach ($l in ($s | Out-String -Width 220).TrimEnd() -split "`r?`n") { $com.WriteLine($l) } }
$failed = 0
foreach ($inf in 'NetKVM\w11\amd64\netkvm.inf', 'nv\nv_dispi.inf') {
  $file = Get-PSDrive -PSProvider FileSystem | ForEach-Object { $_.Root + $inf } | Where-Object { Test-Path $_ } | Select-Object -First 1
  say (pnputil /add-driver "$file" /install | Select-Object -Last 4)
  if ($LASTEXITCODE -notin 0, 259, 3010) { $failed++; say "LEANDRO $inf rc=$LASTEXITCODE" } }
powercfg /h off; powercfg /change standby-timeout-ac 0; powercfg /change monitor-timeout-ac 0
Set-ItemProperty 'HKLM:\SYSTEM\CurrentControlSet\Control\Terminal Server' fDenyTSConnections 0
Enable-NetFirewallRule -Group '@FirewallAPI.dll,-28752'
$a = New-ScheduledTaskAction -Execute powershell.exe -Argument '-NoProfile -ExecutionPolicy Bypass -File C:\leandro\gpu.ps1'
$p = New-ScheduledTaskPrincipal -UserId SYSTEM -RunLevel Highest
$s = New-ScheduledTaskSettingsSet -ExecutionTimeLimit (New-TimeSpan -Minutes 10)
Register-ScheduledTask -Force -TaskName leandro-gpu -Action $a -Principal $p -Trigger (New-ScheduledTaskTrigger -AtStartup) -Settings $s | Out-Null
Unregister-ScheduledTask -TaskName leandro-setup -Confirm:$false
say "LEANDRO setup end, failed $failed"; $com.Close()
Stop-Computer -Force
