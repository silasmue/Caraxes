# SPDX-License-Identifier: MIT
# The native yardstick for one and two Windows VMs: Unigine Superposition 1080p Medium on
# DirectX 11 in a window, as superposition.ps1 runs it in the guest. Order: one, two at once,
# two at once, one (about 15 minutes). Needs no administrator rights and changes no setting.
#   powershell -ExecutionPolicy Bypass -File native-pair.ps1 [-Order one,two,two,one]
#   ... -Collect3DMark    add the scores of the 3DMark runs of the last two days, run nothing
# Superposition 1.1 (Basic, free: benchmark.unigine.com/superposition) must be installed.
# Everything goes into one text file beside this script. Do not use the computer meanwhile, and
# minimise no window: a minimised one stands still.
param([string[]]$Order = @("one", "two", "two", "one"), [switch]$Collect3DMark, [string]$Out = "")
$ErrorActionPreference = "Continue"
$Order = @($Order | ForEach-Object { $_ -split "," } | Where-Object { $_ })
if (-not $Out) { $Out = Join-Path $PSScriptRoot "native-pair-$(Get-Date -Format yyyy-MM-dd-HHmm).txt" }
function Say($s) { $s | Tee-Object -FilePath $Out -Append }
$smi = "$env:SystemRoot\System32\nvidia-smi.exe"

if ($Collect3DMark) {
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    $docs = [Environment]::GetFolderPath("MyDocuments")
    $files = @(Get-ChildItem $docs -Recurse -Depth 3 -Filter *.3dmark-result -ErrorAction SilentlyContinue |
        Where-Object { $_.LastWriteTime -gt (Get-Date).AddDays(-2) } | Sort-Object LastWriteTime)
    if (-not $files) { Say "no 3DMark result file of the last two days under $docs"; exit 1 }
    foreach ($f in $files) {
        Say "3DMark $($f.LastWriteTime.ToString('yyyy-MM-dd HH:mm')) $($f.BaseName)"
        $zip = [IO.Compression.ZipFile]::OpenRead($f.FullName)
        foreach ($e in $zip.Entries | Where-Object { $_.Name -like "*.xml" }) {
            $r = New-Object IO.StreamReader($e.Open()); $t = $r.ReadToEnd(); $r.Close()
            # Only elements named like a score or a frame rate, with a plain number in them.
            [regex]::Matches($t, '<(\w*(?:score|fps)\w*)[^>]*>\s*([\d.]+)\s*<', 'IgnoreCase') |
                ForEach-Object { "  $($_.Groups[1].Value) = $($_.Groups[2].Value)" } | Select-Object -Unique | ForEach-Object { Say $_ }
        }
        $zip.Dispose()
    }
    "written: $Out"; exit 0
}

$bin = @("$env:ProgramFiles\Unigine\Superposition Benchmark\bin", "${env:ProgramFiles(x86)}\Unigine\Superposition Benchmark\bin") |
    Where-Object { Test-Path "$_\Superposition.exe" } | Select-Object -First 1
if (-not $bin) { "Superposition is not installed. Installer: https://benchmark.unigine.com/superposition (Basic, free)"; exit 1 }

$os = Get-CimInstance Win32_OperatingSystem
Say "native-pair $(Get-Date -Format 'yyyy-MM-dd HH:mm') Windows build $($os.BuildNumber), $((Get-CimInstance Win32_Processor).Name.Trim()), $([int]($os.TotalVisibleMemorySize / 1MB)) GB"
if (Test-Path $smi) { Say "card: $(& $smi --query-gpu=name,driver_version,power.limit,memory.used --format=csv,noheader)" }
Add-Type -AssemblyName System.Windows.Forms
Say "screens: $(([System.Windows.Forms.Screen]::AllScreens | ForEach-Object { "$($_.Bounds.Width)x$($_.Bounds.Height)" }) -join ', ') at $((Get-CimInstance Win32_VideoController | Where-Object CurrentRefreshRate | Select-Object -First 1).CurrentRefreshRate) Hz"
Say "power plan: $((powercfg /getactivescheme) -replace '^.*\(|\).*$', '')"

# Superposition writes its result to %USERPROFILE%\Superposition\automation, if that folder is there,
# under a name that changes once per minute. So each program gets a user folder of its own in %TEMP%.
function Get-Home($name) { Join-Path $env:TEMP "native-pair\$name" }
function Start-One($name) {
    $dir = Join-Path (Get-Home $name) "Superposition\automation"
    Remove-Item -Recurse -Force $dir -ErrorAction SilentlyContinue
    New-Item -ItemType Directory -Force $dir | Out-Null
    $a = @("-sound_app", "openal", "-system_script", "superposition/system_script.cpp",
           "-data_path", "../", "-engine_config", "../data/superposition/unigine.cfg",
           "-video_mode", "-1", "-project_name", "Superposition", "-video_resizable", "1",
           "-console_command", '"config_readonly 1 && world_load superposition/superposition"',
           "-mode", "2", "-preset", "0", "-video_width", "1920", "-video_height", "1080",
           "-video_fullscreen", "0", "-video_app", "direct3d11",
           "-shaders_quality", "1", "-textures_quality", "1")
    $user = $env:USERPROFILE
    $env:USERPROFILE = Get-Home $name
    try { Start-Process -FilePath "$bin\Superposition.exe" -ArgumentList $a -WorkingDirectory $bin -PassThru }
    finally { $env:USERPROFILE = $user }
}
# The engine waits while its thread has no window with the keyboard focus, and of two programs only
# the one in front has one. Each thread keeps a focus of its own, though: set it for the other too.
Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
public static class NativePairFocus {
    [StructLayout(LayoutKind.Sequential)] struct Info { public int size, flags; public IntPtr active, focus, capture, menu, move, caret; public int l, t, r, b; }
    [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr h, out uint pid);
    [DllImport("user32.dll")] static extern bool GetGUIThreadInfo(uint thread, ref Info i);
    [DllImport("user32.dll")] static extern bool AttachThreadInput(uint me, uint other, bool on);
    [DllImport("user32.dll")] static extern IntPtr SetFocus(IntPtr h);
    [DllImport("user32.dll")] static extern IntPtr GetFocus();
    [DllImport("kernel32.dll")] static extern uint GetCurrentThreadId();
    // True when the window's thread had no focus and has one now.
    public static bool Give(IntPtr h) {
        uint pid, other = GetWindowThreadProcessId(h, out pid);
        var i = new Info(); i.size = Marshal.SizeOf(typeof(Info));
        if (other == 0 || !GetGUIThreadInfo(other, ref i) || i.focus != IntPtr.Zero) return false;
        GetFocus(); // gives this thread a message queue
        uint me = GetCurrentThreadId();
        if (!AttachThreadInput(me, other, true)) return false;
        SetFocus(h);
        AttachThreadInput(me, other, false);
        i.focus = IntPtr.Zero;
        return GetGUIThreadInfo(other, ref i) && i.focus != IntPtr.Zero;
    }
}
'@
function Set-Focus($ps) {
    foreach ($p in $ps) {
        if ($p.HasExited) { continue }
        $p.Refresh()
        if ($p.MainWindowHandle -ne [IntPtr]::Zero -and [NativePairFocus]::Give($p.MainWindowHandle)) { $script:given++ }
    }
}
function Get-Result($name) {
    $log = Get-ChildItem (Join-Path (Get-Home $name) "Superposition\automation") -Filter "*.txt" -ErrorAction SilentlyContinue |
        Sort-Object LastWriteTime | Select-Object -Last 1
    if (-not $log) { return "no log" }
    (Get-Content $log.FullName | Select-String -Pattern "^\s*(Score|FPS|Min FPS|Max FPS)\s*:" | ForEach-Object { $_.Line.Trim() }) -join ", "
}

$n = 0
foreach ($kind in $Order) {
    $n++
    $names = @(if ($kind -eq "two") { "A", "B" } else { "A" })
    "run $n of $($Order.Count) ($kind): about 4 minutes, please do not use the computer"
    $csv = Join-Path $env:TEMP "native-pair-smi.csv"; Remove-Item $csv -ErrorAction SilentlyContinue
    $watch = if (Test-Path $smi) { Start-Process $smi -ArgumentList "--query-gpu=utilization.gpu,clocks.gr,power.draw,temperature.gpu", "--format=csv,noheader,nounits", "-l", "1", "-f", "`"$csv`"" -WindowStyle Hidden -PassThru }
    $t0 = Get-Date
    $ps = @($names | ForEach-Object { Start-One $_ })
    $ends = @{}
    $script:given = 0
    while ($ends.Count -lt $ps.Count -and ((Get-Date) - $t0).TotalSeconds -lt 900) {
        Start-Sleep -Milliseconds 200
        Set-Focus $ps
        foreach ($p in $ps) { if ($p.HasExited -and -not $ends.ContainsKey($p.Id)) { $ends[$p.Id] = [int]((Get-Date) - $t0).TotalSeconds } }
    }
    foreach ($p in $ps) { if (-not $p.HasExited) { $p.Kill(); $ends[$p.Id] = "stopped after 900" } }
    if ($watch) { $watch.Kill(); Start-Sleep 1 }
    Say "run $n $kind started $($t0.ToString('HH:mm:ss')), focus given $($script:given) time(s)"
    for ($i = 0; $i -lt $ps.Count; $i++) { Say "  $($names[$i]): $(Get-Result $names[$i]) ($($ends[$ps[$i].Id]) s)" }
    $times = @($ends.Values | Where-Object { $_ -is [int] } | Sort-Object)
    if ($ps.Count -gt 1 -and ($times.Count -lt 2 -or $times[-1] - $times[0] -gt 20)) { Say "  WARNING: the two did not run at the same time, this run does not count" }
    $busy = @(Get-Content $csv -ErrorAction SilentlyContinue | ForEach-Object { , ($_ -split ",\s*") } | Where-Object { [double]$_[0] -gt 30 })
    if ($busy) {
        $m = 0..3 | ForEach-Object { $c = $_; ($busy | ForEach-Object { $v = 0.0; if ([double]::TryParse($_[$c], "Float", [cultureinfo]::InvariantCulture, [ref]$v)) { $v } } | Measure-Object -Average).Average }
        Say ("  card while busy: {0:0} %, {1:0} MHz, {2:0} W, {3:0} C ({4} samples)" -f $m[0], $m[1], $m[2], $m[3], $busy.Count)
    }
    Start-Sleep 10
}
"written: $Out"
