# SPDX-License-Identifier: MIT
# run.ps1 [name,...]: the CUDA suite's groups bench and parw on Windows, with the output of suite.sh. Needs NVIDIA's driver only; nothing is installed.
param([string]$Only = "")
$d = $PSScriptRoot; $o = Join-Path $env:TEMP "cudawin"; New-Item -ItemType Directory -Force $o | Out-Null
$env:PYTHONDONTWRITEBYTECODE = "1"; $env:PYTHONUNBUFFERED = "1"; $env:CUDA_CACHE_PATH = "$o\cache"; $env:PYTHONIOENCODING = "utf-8"
function Measure-Case($n, $limit, $pat, $exe, $a) {
  if ($Only -and ($Only -split ",") -notcontains $n) { return }
  $t = [Diagnostics.Stopwatch]::StartNew()
  $p = Start-Process -FilePath $exe -ArgumentList $a -NoNewWindow -PassThru -RedirectStandardOutput "$o\$n.txt" -RedirectStandardError "$o\$n.err" -WorkingDirectory $d
  $null = $p.Handle
  if ($p.WaitForExit($limit * 1000)) { $rc = $p.ExitCode } else { $p.Kill(); $rc = 124 }
  "SUITE $n rc=$rc ms=$($t.ElapsedMilliseconds)"
  if ($rc -eq 0) { Get-Content "$o\$n.txt" | Select-String $pat | Select-Object -Last 90 | ForEach-Object { "    " + $_.Line } }
  else { Get-Content "$o\$n.txt", "$o\$n.err" -ErrorAction SilentlyContinue | Select-Object -Last 8 | ForEach-Object { "    " + $_ } }
}
$py = "$d\py\python.exe"; $w = "$d\work"
$g = Get-CimInstance Win32_VideoController | Where-Object Name -like "*NVIDIA*" | Select-Object -First 1
"SYSTEM $((Get-CimInstance Win32_OperatingSystem).Version), $($g.Name), driver $($g.DriverVersion)"
Measure-Case "bench" 130 "BENCH|wrong|note" "$d\cucheck.exe" "--bench"
Measure-Case "transformer" 200 "timed" $py "`"$w\transformer.py`" --seconds 8"
Measure-Case "transformer-amp" 200 "timed" $py "`"$w\transformer.py`" --seconds 8 --amp"
Measure-Case "resnet18-amp" 200 "timed" $py "`"$w\convnet.py`" --seconds 8 --amp --channels-last"
Measure-Case "resnet18-nchw" 200 "timed" $py "`"$w\convnet.py`" --seconds 8 --amp"
Measure-Case "ppo" 200 "steps/s: " $py "`"$w\pporl.py`" --seconds 10"
$env:SECS = "8"; $env:NVRL_EPISODES = "2000"; $env:NVRL_PIN = "1"
Measure-Case "rl" 200 "transfers" $py "`"$w\rlprobe.py`""
Remove-Item Env:SECS
Measure-Case "llama-prompt" 90 "^\|.*(pp512|tg)" "$d\llama\llama-bench.exe" "-m `"$d\model\tiny.gguf`" -ngl 99 -p 512 -n 0 -r 60"
Measure-Case "llama-text" 90 "^\|.*(pp512|tg)" "$d\llama\llama-bench.exe" "-m `"$d\model\tiny.gguf`" -ngl 99 -p 0 -n 256 -r 8"
foreach ($n in ($Only -split "," | Where-Object { $_ -like "part-*" })) { Measure-Case $n 60 "BENCH|wrong|note" "$d\cucheck.exe" "--bench $($n.Substring(5))" } # one part of bench alone
if ($Only -like "*cpuops*") { Measure-Case "cpuops" 120 "CPUOP" $py "`"$w\cpuops.py`"" } # not part of the table: the CPU's side of small steps
if ($Only -like "*prof*") { # not part of the table
  Measure-Case "prof-resnet" 240 "PROF|timed" $py "`"$w\prof.py`" `"$w\convnet.py`" --seconds 3 --amp --channels-last"
  Measure-Case "prof-ppo" 200 "PROF|steps/s: " $py "`"$w\prof.py`" `"$w\pporl.py`" --seconds 4"
  $env:SECS = "4"; $env:NVRL_EPISODES = "2000"; $env:NVRL_PIN = "1"
  Measure-Case "prof-rl" 200 "PROF|transfers" $py "`"$w\prof.py`" `"$w\rlprobe.py`""
}
if ($Only -like "*etw*") { # not part of the table: where the guest's CPU time and waits go (tools/windows/etwprof)
  $x = "$d\etwprof.exe"; $go = "$o\go"
  Measure-Case "etw-ppo" 200 "ETW|steps/s: " $x "--wait `"$go`" --after 1 --for 4 `"$py`" `"$w\gofile.py`" `"$go`" `"$w\pporl.py`" --seconds 7"
  Measure-Case "etw-lat" 60 "LAT" "$d\guestlat.exe" "x"
  Measure-Case "etw-test" 60 "ETW|sum" $x "--after 0.5 --for 2 `"$py`" `"$w\busy.py`""
  Measure-Case "etw-alloc" 90 "ETW|BENCH" $x "--after 1.2 --for 1 `"$d\cucheck.exe`" --bench allocations"
  foreach ($n in ($Only -split "," | Where-Object { $_ -like "etw-launch*" })) { Measure-Case $n 90 "ETW|BENCH" $x "--after 1 --for 3 `"$d\cucheck.exe`" --bench launches" }
}
# Not part of the table: every case of tools/cuda-check, then what a program is told of its own fault. "endless" is left
# out: Windows resets the card for it.
foreach ($c in @(@("check", 240, ""), @("faults", 120, "--faults bad-read null-write freed-read read-only misaligned trap assert too-deep bad-call"))) {
  if (($Only -split ",") -notcontains $c[0]) { continue }
  Start-Process -FilePath "$d\cucheck.exe" -ArgumentList "$($c[2]) " -NoNewWindow -PassThru -RedirectStandardOutput "$o\$($c[0]).txt" -RedirectStandardError "$o\$($c[0]).err" | ForEach-Object { if (-not $_.WaitForExit($c[1] * 1000)) { $_.Kill() } }
  "SUITE $($c[0])"
  Get-Content "$o\$($c[0]).txt" | Select-String "CASE|CUCHECK|wrong|note" | ForEach-Object { "    " + $_.Line }
}
"SUITE-END"
