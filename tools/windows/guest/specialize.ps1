# SPDX-License-Identifier: MIT
# Specialize pass of the Windows setup, as SYSTEM: copy the scripts and run setup.ps1 at the first logon.
New-Item -Force -ItemType Directory C:\leandro | Out-Null
Copy-Item "$PSScriptRoot\*.ps1" C:\leandro -Force
$a = New-ScheduledTaskAction -Execute powershell.exe -Argument '-NoProfile -ExecutionPolicy Bypass -File C:\leandro\setup.ps1'
$p = New-ScheduledTaskPrincipal -UserId SYSTEM -RunLevel Highest
$s = New-ScheduledTaskSettingsSet -ExecutionTimeLimit 0
Register-ScheduledTask -Force -TaskName leandro-setup -Action $a -Principal $p -Trigger (New-ScheduledTaskTrigger -AtLogOn) -Settings $s | Out-Null
