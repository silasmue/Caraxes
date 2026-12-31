# SPDX-License-Identifier: MIT
# start.ps1 [-Only all|cuda|superposition]: the native yardstick for a Windows VM (README.md).
# From a stick it copies itself to C:\leandro-native, runs there and copies the result back.
param([ValidateSet("all", "cuda", "superposition")][string]$Only = "all")
$ErrorActionPreference = "Continue"
$here = $PSScriptRoot.TrimEnd("\"); $local = "$env:SystemDrive\leandro-native"

if (-not $here.StartsWith($env:SystemDrive, "OrdinalIgnoreCase")) {
    $free = (Get-PSDrive $env:SystemDrive.TrimEnd(":")).Free
    if ($free -lt 6GB) { "Not enough room on $env:SystemDrive for the 4.4 GB of programs."; exit 1 }
    "Copying the programs to $local (4.4 GB) ..."
    robocopy "$here\." $local /E /XF "result-*.txt" /NJH /NJS /NDL /NFL /NP | Out-Null
    if ($LASTEXITCODE -ge 8) { "The copy failed (robocopy $LASTEXITCODE)."; exit 1 }
    $began = Get-Date
    & powershell -NoProfile -ExecutionPolicy Bypass -File "$local\start.ps1" -Only $Only
    foreach ($f in Get-ChildItem "$local\result-*.txt" | Where-Object LastWriteTime -ge $began) {
        try { Copy-Item $f.FullName $here -ErrorAction Stop; "Copied to $here\$($f.Name)" }
        catch { "Could not copy it to ${here}: please take $($f.FullName)" }
    }
    exit 0
}

$out = "$here\result-$(Get-Date -Format yyyy-MM-dd-HHmm).txt"
function Say($s) { $s | Tee-Object -FilePath $out -Append }
$admin = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
$smi = "$env:SystemRoot\System32\nvidia-smi.exe"
if (Test-Path $smi) { & $smi -L | Out-Null }
if (-not (Test-Path $smi) -or $LASTEXITCODE) { "No NVIDIA card with a driver found."; exit 1 }

# Neither the computer nor the screens go to sleep while this runs; no setting is changed.
Add-Type -Namespace Win -Name Power -MemberDefinition '[DllImport("kernel32.dll")] public static extern uint SetThreadExecutionState(uint f);'
[void][Win.Power]::SetThreadExecutionState(2147483651)

$os = Get-CimInstance Win32_OperatingSystem; $cpu = Get-CimInstance Win32_Processor | Select-Object -First 1
$plan = (Get-ItemProperty "HKLM:\SYSTEM\CurrentControlSet\Control\GraphicsDrivers" -Name HwSchMode -ErrorAction SilentlyContinue).HwSchMode
Say "native $(Get-Date -Format 'yyyy-MM-dd HH:mm'), Windows $($os.Version), $($cpu.Name.Trim()), $([int]($os.TotalVisibleMemorySize / 1MB)) GB, administrator: $admin"
Say "card: $(& $smi --query-gpu=name,driver_version,driver_model.current,memory.used,power.limit --format=csv,noheader)"
Say "hardware scheduling (HwSchMode): $plan; power plan: $((powercfg /getactivescheme) -replace '^.*\(|\).*$', '')"
$guard = Get-ItemProperty "HKLM:\SYSTEM\CurrentControlSet\Control\DeviceGuard\Scenarios\HypervisorEnforcedCodeIntegrity" -Name Enabled -ErrorAction SilentlyContinue
Say "Windows runs under Hyper-V: $((Get-CimInstance Win32_ComputerSystem).HypervisorPresent); memory integrity: $($guard.Enabled)"
$busy = Get-Process -ErrorAction SilentlyContinue | Where-Object Name -Match "^(discord|steam|chrome|firefox|msedge|brave|obs64|spotify|epicgames)" | Select-Object -ExpandProperty Name -Unique
if ($busy) { Say "still open: $($busy -join ', ')"; "Better close these. Going on in 15 s (Ctrl+C ends) ..."; Start-Sleep 15 }

if ($Only -ne "superposition") {
    # The table, a second time what scatters, then where the CPU's time goes (the trace needs an administrator).
    $parts = @("", "bench,ppo,rl", "prof-resnet,prof-ppo,cpuops,etw-lat"); if ($admin) { $parts += "etw-ppo,etw-launch,etw-alloc" }
    $parts += "check,faults" # last: these programs fail on purpose
    foreach ($p in $parts) {
        "--- CUDA, part $([array]::IndexOf($parts, $p) + 1) of $($parts.Count), 2 to 6 minutes"
        & powershell -NoProfile -ExecutionPolicy Bypass -File "$here\cudawin\run.ps1" $p 2>&1 | ForEach-Object { Say "$_" }
    }
}
if ($Only -ne "cuda") {
    "--- Superposition, about 15 minutes. Do not touch the computer and minimise no window."
    & powershell -NoProfile -ExecutionPolicy Bypass -File "$here\native-pair.ps1" 2>&1 | ForEach-Object { Say "$_" }
}
Say "end $(Get-Date -Format 'HH:mm')"
"DONE. The result: $out"
