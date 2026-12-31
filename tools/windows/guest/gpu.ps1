# SPDX-License-Identifier: MIT
# At every start, as SYSTEM: the NVIDIA driver must run the card through its GSP firmware, which is what the device
# emulates. The switch is per card and can only be set once Windows has seen it; the first start then restarts once.
$class = 'HKLM:\SYSTEM\CurrentControlSet\Control\Class\{4d36e968-e325-11ce-bfc1-08002be10318}'
function card { Get-PnpDevice -PresentOnly -ErrorAction SilentlyContinue | Where-Object InstanceId -like 'PCI\VEN_10DE*' | Select-Object -First 1 }
for ($i = 0; $i -lt 90; $i++) { $c = card; if ($c -and $c.Class -eq 'Display') { break }; Start-Sleep 2 }
if (-not $c) { exit }
Start-Sleep 3
$changed = $false
foreach ($k in Get-ChildItem $class -ErrorAction SilentlyContinue) {
  $v = Get-ItemProperty $k.PSPath -ErrorAction SilentlyContinue
  if ($v.MatchingDeviceId -like 'pci\ven_10de*' -and $v.EnableGpuFirmware -ne 1) {
    foreach ($n in 'EnableGpuFirmware', 'RMEnableGpuFirmware') { Set-ItemProperty $k.PSPath $n 1 -Type DWord }
    $changed = $true } }
if ($changed) { Restart-Computer -Force; exit }
for ($i = 0; $i -lt 30 -and $c.Status -ne 'OK'; $i++) { Start-Sleep 2; $c = card }
$com = New-Object System.IO.Ports.SerialPort COM1,115200; $com.NewLine = "`r`n"
try { $com.Open(); $com.WriteLine("LEANDRO card '$($c.FriendlyName)' status $($c.Status) problem $($c.Problem)"); $com.Close() } catch { }
