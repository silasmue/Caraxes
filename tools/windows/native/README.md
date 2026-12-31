<!-- SPDX-License-Identifier: MIT -->
# The native Windows run

Measures CUDA and Superposition on Windows without a VM, with the same programs the Windows guest
runs. Only this shows how much of a gap is the VM's and how much is Windows' own.
About 40 minutes. Nothing is installed and no setting is changed.

## On Linux: fill a stick

    tools/windows/native/pack.sh /run/media/<user>/<stick>

The stick needs 5 GB free, exFAT or NTFS. The script makes the folder `leandro-native` on it.

## On Windows

1. For the graphics part, install Superposition 1.1 (Basic, free):
   https://benchmark.unigine.com/superposition. Without it only the CUDA part runs.
2. Leave both screens on. Close Discord, browsers, Steam and games.
3. Right-click `leandro-native\start.cmd`, **Run as administrator**. A double-click works too, but
   then the trace of where PPO's CPU time goes is missing.
4. Do not use the computer until `DONE` appears, and minimise no window.

The last CUDA part starts programs that fail on purpose, to see what Windows tells them. The screens
may go dark for a second.

The script copies itself to `C:\leandro-native`, runs there and puts `result-<date>.txt` back on
the stick. That file is all that is needed.

One part alone, in a console: `start.cmd -Only cuda` (25 minutes) or `start.cmd -Only superposition`
(15 minutes).

The driver should be the guest's, 621.47. Another version works too; the result names it.

## Afterwards

Delete `C:\leandro-native`, `%TEMP%\cudawin` and `%TEMP%\native-pair`.
