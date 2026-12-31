#!/usr/bin/env bash
# SPDX-License-Identifier: MIT
# SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
# suite.sh guest|native [group,...]: the CUDA suite, the same programs in the guest and on the host.
# Groups: c (driver API), torch (probes), suites (breadth), work (workloads), llama (llama.cpp), oom (fills the VRAM: guest only, the host's desktop needs its share).
S=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd); W=$1; G=",${2:-c,torch,work,llama,suites,oom},"
T=${TORCH_DIR:-/opt/torch}; PY=$(ls "$S"/python/cpython-3.13.*/bin/python3.13 | head -1)
[ "$W" = native ] && G=${G/,oom/} && G=${G/,uvm-oversub/}  # both fill the VRAM
O=${OUT_DIR:-/tmp/suite}; mkdir -p "$O"; export HOME=$O PYTHONDONTWRITEBYTECODE=1 PYTHONUNBUFFERED=1 PYTHONPATH=$T:$S/cupy:$S/par CUPY_CACHE_DIR=$O/cupy NVPROBE_PTX=$S/probe/kernels/kernels.ptx BENCH_CU_PTX=$S/probe/kernels/kernels.ptx
export CUDA_CACHE_PATH=$O/cudacache; B=$S/probe/bin P=$S/probe/python U=$S/probe/suites K=$S/work
bench=$(command -v bench-cu || echo "$S/bench-cu")
in_group() { [[ $G == *,$1,* ]]; }
# meet: with PAR suites at a time (natively or in several guests) each program starts when all have come to it; the files are in one folder of the host.
KA=$(cat /proc/cmdline); if [ "$W" = guest ]; then PAR=$(sed -n 's/.*\bpar=\([0-9]*\).*/\1/p' <<< "$KA"); ID=$(sed -n 's/.*\bid=\([a-z0-9]*\).*/\1/p' <<< "$KA"); [ "${PAR:-1}" -gt 1 ] && { SYNC=/tmp/sync; mkdir -p $SYNC; mount -t virtiofs sync $SYNC; }; fi; [ "${PAR:-1}" -gt 1 ] && export MEET=$SYNC ID
meet() { [ "${PAR:-1}" -gt 1 ] || return 0; met=$((${met:-0}+1)); : > "$SYNC/$met.$ID"; local i f; for ((i=0; i<6000; i++)); do f=("$SYNC/$met".*); [ ${#f[@]} -ge "$PAR" ] && return 0; sleep 0.01; done; echo "MEET $met alone"; }
# mark=1: the start of every measured section is noted in the host's folder, with the guest's own CPU time beside it (group cpu)
[ "$W" = guest ] && [[ $KA == *mark=1* ]] && { MARK=/tmp/sync; mkdir -p $MARK; mount -t virtiofs sync $MARK; }; [ -n "${MARK:-}" ] && export MARK
hung_after() { # with HUNG_STACKS=1 in the guest: where every python and nvidia-uvm thread stands after $1 s
  [ "$W" = guest ] && [[ $G == *,uvm* ]] || return 0; sleep "$1"; local t
  for t in /proc/[0-9]*/task/[0-9]*; do case $(cat "$t/comm" 2>/dev/null) in python*|UVM*|cuda*|bench-cu|managed*|nvidia-m*) echo "HUNG $2 $(cat "$t/comm") $(awk '{print $3}' "$t/stat") $(tr '\n' ' ' < "$t/stack" | sed 's/\[<0>\] //g' | cut -c1-420)";; esac; done; dmesg | grep -E 'NVRM|vidia-uvm|uvm' | tail -4 | sed 's/^/HUNGLOG /' | cut -c1-300; }
r() { # r <name> <limit s> <pattern of the lines to show> <command...>
  local n=$1 l=$2 pat=$3 a rc; shift 3; meet; export MEETKEY=$n; a=$(date +%s%N); hung_after "${HUNG:-25}" "$n" & w=$!; timeout -k 5 "$l" "$@" > "$O/$n.txt" 2>&1; rc=$?; kill $w 2>/dev/null; wait $w 2>/dev/null
  echo "SUITE $n rc=$rc ms=$(( ($(date +%s%N) - a) / 1000000 ))"
  if [ $rc = 0 ]; then grep -aE "$pat" "$O/$n.txt" | tail -n ${SHOW:-8}; else tail -n 8 "$O/$n.txt"; fi | cut -c1-230 | sed 's/^/    /'; }
# hold: keep the card open, as a desktop or nvidia-persistenced does; else every program starts the adapter anew.
in_group hold && exec 9< /dev/nvidia0
# opens: start and stop the adapter over and over (for the seconds in opens= on the kernel command line): the driver's interrupt self test runs in every start
if [ "$W" = guest ] && in_group opens; then t=$(sed -n 's/.*\bopens=\([0-9]*\).*/\1/p' /proc/cmdline);
  [ -n "${H:-}" ] && kill $H; for p in $(pidof sleep nvidia-persistenced); do ls -l /proc/$p/fd 2>/dev/null | grep -q nvidia && kill $p; done; sleep 1; rmmod nvidia-uvm; rmmod nvidia || echo "nvidia still in use"
  insmod /usr/lib/modules/$(uname -r)/extra/nvidia.ko NVreg_GpuInitOnProbe=0 NVreg_RegistryDwords="RmDisableGlobalCeUtils=1;RmRcWatchdog=0"; [ -e /dev/nvidia0 ] || mknod /dev/nvidia0 c 195 0; n=0 bad=0 e=$((SECONDS+${t:-20})); while [ $SECONDS -lt $e ]; do ( : < /dev/nvidia0 ) 2>/dev/null || bad=$((bad+1)); n=$((n+1)); done
  echo "SUITE opens rc=0 n=$n bad=$bad"; dmesg | grep -a "RmInitAdapter" | tail -n 4 | cut -c1-160; fi
# check: tools/cuda-check, the tests that judge themselves; with the faults in a guest only
in_group check && { CUDA_CACHE_PATH=$O/cucheck $S/check/cucheck $([ "$W" = guest ] && echo --faults) > $O/check.txt 2>&1; rc=$?; grep -avE '^CASE .* ok ' $O/check.txt | cut -c1-230 | sed 's/^/    /'; echo "SUITE check rc=$rc $(grep -a ^CUCHECK $O/check.txt)"; }
in_group start && for i in 1 2 3 4; do r start.$i 60 'us=|ms=' "$bench" init; done
# bench: cucheck --bench; two at a time agree on the time first: a file's time in the shared folder is the host's
if in_group bench; then m=; [ "${PAR:-1}" -gt 1 ] && { m=--meet; [ "$W" = guest ] && { : > "$SYNC/clock.$ID"; date -s "@$(stat -c %.9Y "$SYNC/clock.$ID")" > /dev/null; }; }
  SHOW=40 r bench 130 'BENCH|wrong|note' bash -c '"$0" --bench $1 || true' "$S/check/cucheck" $m; fi
# cpu: what the CPU does per unit of work, one program at a time, 12 s each; read by tools/cuda-suite/cpu/cost.py on the host
if in_group cpu; then
  : > $MARK/clock.$(cut -d' ' -f1 /proc/uptime); while :; do read -r up _ < /proc/uptime; read -r l < /proc/stat; echo "$up $l"; sleep 0.25; done > $O/gstat & GS=$!
  : > $MARK/mark.idle.1; sleep 13; r context 30 'context' "$PY" $K/idlectx.py 13; export SECS=12
  for i in 1 2 3 4 5 6 7 8; do : > $MARK/mark.start.$i; r start.$i 60 'INIT' "$bench" init; done; : > $MARK/mark.start.9
  r launch 60 'LAUNCH' "$S/bench-cu-par" launch 20000000; BENCH_CU_SCHED=blocking r launch-blocking 60 'LAUNCH' "$S/bench-cu-par" launch 20000000
  for m in "64 1" "8 64"; do r ml${m#* } 60 'MEMLAT' "$S/memlat-par" $m 200000; done
  SECS=6 SHOW=30 r copy 60 'BW' "$S/bench-cu-par" copy 8
  r transformer 60 'timed' "$PY" $K/transformer.py --seconds 12; r resnet18-amp 60 'timed' "$PY" $K/convnet.py --seconds 12 --amp --channels-last
  r ppo 60 'steps/s: ' "$PY" $K/pporl.py --seconds 12; NVRL_EPISODES=9000 NVRL_PIN=1 r rl 60 'transfers' "$PY" $P/rlprobe.py; unset SECS
  LL=$LD_LIBRARY_PATH; export LD_LIBRARY_PATH=$S/llama:$T/nvidia/cu13/lib${LL:+:$LL}
  r llama-text 90 '^\|.*tg' env LD_PRELOAD=$S/libmeetllama.so "$S/llama/llama-bench" -m "${MODEL_DIR:-/opt/models}/tiny.gguf" -ngl 99 -p 0 -n 256 -r 9; export LD_LIBRARY_PATH=$LL
  kill $GS; cp $O/gstat $MARK/gstat
fi
if in_group c; then
  for s in 0 1 2 3 4; do r nvprobe$s 60 "^stage $s|MSPER" "$B/nvprobe" $s; done
  NVPROBE_SCHED=blocking r nvprobe4-blocking 40 'MSPER' "$B/nvprobe" 4
  r hostreg 60 'correct|bad=' "$B/hostregprobe"
  NVMG_STAGE=2 r managed 60 'stage[12] ok' "$B/managedprobe"
  for s in 0 1 2; do r fork$s 60 'ok|stage' "$B/forkprobe" $s; done
  r cu-init 60 'us=|ms=' "$bench" init
  # The short ones vary from run to run: three times, in turn, for a median and a range.
  for i in 1 2 3; do
    r cu-launch.$i 60 'p50|p90' "$bench" launch 2000
    BENCH_CU_SCHED=blocking r cu-launch-blocking.$i 20 'p50|p90' "$bench" launch 2000
    r cu-copy.$i 90 '.' "$bench" copy 3
    r cu-churn.$i 90 '.' "$bench" churn 3
  done
fi
for n in 5 10 30 60 130; do in_group mem$n && r churn$n 120 '.' "$bench" churn $n; in_group lat$n && r lat$n 120 '.' "$bench" launch ${n}00; done
for x in 1x64x20 1x64x220 8x64x4 8x64x29 64x1x5 64x1x25; do in_group m$x && r m$x 100 '.' "$S/memlat" ${x//x/ }; done
in_group ml64only && r ml64 60 "." "$S/memlat" 8 64 40
in_group memlat && for i in 1 2 3; do r ml1.$i 60 '.' "$S/memlat" 64 1 10; r ml16.$i 60 '.' "$S/memlat" 16 16 10; r ml64.$i 60 '.' "$S/memlat" 8 64 20; done
# Does the GPU read old bytes of host memory? Several at once: their pages wander between the processes.
in_group stale-control && for i in {1..20}; do VK_DRIVER_FILES=/usr/share/vulkan/icd.d/nvidia_icd.json r stale-control$i 30 STALE "$S/bin/vk-stale-read" 0 $i; done
in_group stale && for i in 1 2 3; do
  for j in 1 2 3; do VK_DRIVER_FILES=/usr/share/vulkan/icd.d/nvidia_icd.json "$S/bin/vk-stale-read" "${STALE_S:-15}" $((i * 10 + j)) > "$O/stale.$j" 2>&1 & done
  VK_DRIVER_FILES=/usr/share/vulkan/icd.d/nvidia_icd.json r stale$i 60 STALE "$S/bin/vk-stale-read" "${STALE_S:-15}" $((i * 10)); sleep 1.5; cat "$O"/stale.[123] | sed 's/^/    /' | cut -c1-230; done
if in_group torch; then
  NVTORCH_CONV=1 r torch5 120 'stage' "$PY" $P/torchprobe.py 5
  for i in 1 2 3; do NVRL_PIN=1 r rl.$i 120 'mean10|transfers' "$PY" $P/rlprobe.py; done
  r convburn 120 'acc=|it/s|ms' "$PY" $P/convburn.py
  r streams 120 'ok|correct|ms|x' "$PY" $P/streamprobe.py
  r threads 120 'ok|thread|ms' "$PY" $P/mtprobe.py
  NVMM_SIZES=1024,2048,4096 r mmsweep 120 'GFLOP|N=|[0-9]+ ' "$PY" $P/mmsweep.py
  r framecopy 120 'GB/s|ms' "$PY" $P/framecopy.py
  for m in matmul conv attention; do r cov-$m 60 '^COV' "$PY" $K/covtorch.py $m 5; done
fi
if in_group rtc; then  # CuPy looks for libnvrtc where the toolkit is; the guest has it only in PyTorch's folder
  for t in nvrtc uvm_migration; do LD_LIBRARY_PATH=$T/nvidia/cu13/lib:$LD_LIBRARY_PATH r $t 60 '.' "$PY" $U/test_$t.py; done
fi
if in_group uvm; then  # managed memory
  for i in 1 2; do NVMG_STAGE=$i r managed$i 40 'stage' "$B/managedprobe"; done
  LD_LIBRARY_PATH=$T/nvidia/cu13/lib:$LD_LIBRARY_PATH r uvm_migration 60 '.' "$PY" $U/test_uvm_migration.py
fi
for t in pingpong sparse threads speed where illegal after after2 after3 copy; do in_group uvm-$t && LD_LIBRARY_PATH=$T/nvidia/cu13/lib:$LD_LIBRARY_PATH r uvm-$t 60 '.' "$PY" $U/test_uvm_faults.py ${t%[23]}; done
if in_group uvm-loop; then  # many processes, one after the other: what one leaves must not hinder the next
  for i in 1 2 3 4; do for t in illegal threads copy; do LD_LIBRARY_PATH=$T/nvidia/cu13/lib:$LD_LIBRARY_PATH r uvm-$t.$i 40 'ok' "$PY" $U/test_uvm_faults.py $t; done; NVMG_STAGE=2 r managed.$i 40 'stage2' "$B/managedprobe"; done
fi
in_group uvm-over && [ "$W" = guest ] && LD_LIBRARY_PATH=$T/nvidia/cu13/lib:$LD_LIBRARY_PATH r uvm-over 200 '.' "$PY" $U/test_uvm_faults.py over
if in_group uvm-par; then  # programs that overlap, one of them killed in the middle of its work
  export LD_LIBRARY_PATH=$T/nvidia/cu13/lib:$LD_LIBRARY_PATH
  for i in {1..14}; do
    "$PY" $U/test_uvm_faults.py threads > $O/bg1.$i 2>&1 & a=$!
    "$PY" $U/test_uvm_faults.py $([ $((i%3)) = 0 ] && echo illegal || echo threads) > $O/bg2.$i 2>&1 & b=$!
    sleep 1.$((RANDOM%10)); sleep 0.$((RANDOM%10)); kill -9 $a
    HUNG=15 r par-threads.$i 25 'ok' "$PY" $U/test_uvm_faults.py threads
    n=0; while kill -0 $b 2>/dev/null && [ $n -lt 100 ]; do sleep 0.1; n=$((n+1)); done; echo "PAR $i second: $(tail -c 100 $O/bg2.$i | tr '\n' ' ')"
  done
fi
in_group uvm-speed && LD_LIBRARY_PATH=$T/nvidia/cu13/lib:$LD_LIBRARY_PATH r uvm-speed 60 'speed' "$PY" $U/test_uvm_faults.py speed
in_group uvm-turns && for i in 1 2; do LD_LIBRARY_PATH=$T/nvidia/cu13/lib:$LD_LIBRARY_PATH r uvm-turns 60 'turns' "$PY" $U/test_uvm_faults.py turns; done
in_group uvm-changed &&  LD_LIBRARY_PATH=$T/nvidia/cu13/lib:$LD_LIBRARY_PATH r uvm-changed 60 'turns' "$PY" $U/test_uvm_faults.py changed
in_group uvm-many && for i in {1..45}; do HUNG=12 LD_LIBRARY_PATH=$T/nvidia/cu13/lib:$LD_LIBRARY_PATH r uvm-threads.$i 22 'ok' "$PY" $U/test_uvm_faults.py threads; done
in_group uvm-hang && for i in 1 2 3 4 5 6 7 8; do HUNG=12 LD_LIBRARY_PATH=$T/nvidia/cu13/lib:$LD_LIBRARY_PATH r uvm-threads.$i 22 'ok' "$PY" $U/test_uvm_faults.py threads; done
in_group uvm-hmm && LD_LIBRARY_PATH=$T/nvidia/cu13/lib:$LD_LIBRARY_PATH r uvm-hmm 60 "." "$PY" $U/test_hmm.py
if [ "$W" = guest ] && in_group uvm-fc; then  # the same for changes by the GPU only
  F=/sys/kernel/tracing; mount -t tracefs nodev $F 2>/dev/null; echo 60000 > $F/buffer_size_kb; export LD_LIBRARY_PATH=$T/nvidia/cu13/lib:$LD_LIBRARY_PATH
  insmod $S/ktimes.ko comm='"UVM GPU1 BH"' fns=$(tr '\n' ',' < $S/ktimes-changed.txt | sed 's/,$//'); echo 1 > $F/tracing_on
  r uvm-changed 60 'turns' "$PY" $U/test_uvm_faults.py changed; echo 0 > $F/tracing_on
  grep -a "BH-" $F/trace | sed -E 's/^.*BH-[0-9]+ +\[([0-9]+)\] \S+ +([0-9.]+): \S+: /KT \2 \1 /' | grep '^KT [0-9]' > $O/kt.txt; wc -l < $O/kt.txt
  "$PY" $S/ktsum.py $O/kt.txt ${TW:-900 901.5 0.001}
  "$PY" $S/ktrounds.py $O/kt.txt
fi
if [ "$W" = guest ] && in_group uvm-ft; then  # where the guest's fault handler spends its time
  F=/sys/kernel/tracing; mount -t tracefs nodev $F 2>/dev/null; echo 60000 > $F/buffer_size_kb; export LD_LIBRARY_PATH=$T/nvidia/cu13/lib:$LD_LIBRARY_PATH; echo 0 > $F/tracing_on
  r uvm-speed.0 60 'speed' "$PY" $U/test_uvm_faults.py speed
  insmod $S/ktimes.ko comm='"UVM GPU1 BH"' fns=$(tr '\n' ',' < $S/ktimes-fault.txt | sed 's/,$//'); echo 1 > $F/tracing_on
  r uvm-speed.1 60 'speed' "$PY" $U/test_uvm_faults.py speed; echo 0 > $F/tracing_on
  grep -a "BH-" $F/trace | sed -E 's/^.*BH-[0-9]+ +\[([0-9]+)\] \S+ +([0-9.]+): \S+: /KT \2 \1 /' | grep '^KT [0-9]' > $O/kt.txt; wc -l < $O/kt.txt
  "$PY" $S/ktsum.py $O/kt.txt ${TW:-900 912 0.01}
  "$PY" $S/ktrounds.py $O/kt.txt; grep -aE "fetch_fault|push_replay|service_fault_batch_dispatch|uvm_parent_gpu_service|bottom_half" $O/kt.txt | sed -n "20000,20060p"
fi
if in_group uvm-oversub; then  # half a GiB more than the card has; the rest must fit the machine's memory
  NVMG_OVERSUB_MIB=$(( $(nvidia-smi --query-gpu=memory.total --format=csv,noheader,nounits) + 512 )) r managed-oversub 80 'stage' "$B/managedprobe"
fi
if in_group suites; then
  for t in async_streams cuda_graphs high_freq_event_polling multi_process_cuda nvrtc uvm_migration; do LD_LIBRARY_PATH=$T/nvidia/cu13/lib:$LD_LIBRARY_PATH r $t 120 '.' "$PY" $U/test_$t.py; done
fi
if in_group work; then
  r transformer 90 'step|loss|tok|/s' "$PY" $K/transformer.py --seconds 20
  r transformer-amp 90 'step|loss|tok|/s' "$PY" $K/transformer.py --seconds 20 --amp
  r resnet18 90 'step|loss|img|/s' "$PY" $K/convnet.py --seconds 20
  r resnet18-amp 90 'step|loss|img|/s' "$PY" $K/convnet.py --seconds 20 --amp --channels-last
  r ppo 90 '/s|reward|update' "$PY" $K/pporl.py --seconds 30
fi
in_group ppo && r ppo 60 "steps/s" "$PY" $K/pporl.py --seconds 15
in_group ppolong && SHOW=400 r ppolong 130 "^U |steps/s: " "$PY" $K/pporl.py --seconds ${PPOLONG:-74} --stamp
in_group ppostamp && SHOW=4000 r ppostamp 130 "^S " "$PY" $K/ppostamp.py 74
in_group ppoparts && SHOW=20 r ppoparts 90 'PART' "$PY" $K/ppoparts.py
in_group rl && for i in 1 2 3; do NVRL_PIN=1 r rl.$i 60 'mean10|transfers' "$PY" $P/rlprobe.py; done
if in_group llama; then
  export LD_LIBRARY_PATH=$S/llama:$T/nvidia/cu13/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}
  for m in tiny medium; do r llama-$m 150 '^\|' "$S/llama/llama-bench" -m "${MODEL_DIR:-/opt/models}/$m.gguf" -p 512 -n 128 -r 3 -ngl 99; done
fi
if [ "$W" = guest ] && in_group uvm-mo; then  # more managed memory than the guest's RAM and the card hold together: how does it end?
  ( for k in $(seq 1 2000); do dmesg | grep -q 'Xid (' && { hung_after 0 xid.now; dmesg | grep 'Xid (' | cut -c1-220; sleep 5; hung_after 0 xid.5s; exit; }; sleep 0.2; done ) &
  for i in ${MO:-1 2 3}; do HUNG=30 r mo.$i 45 'stage' "$B/managedprobe"; echo "MO $i $(free -m | awk 'NR==2{print "used",$3,"avail",$7}') oom=$(dmesg | grep -c 'Out of memory: Killed') uvmfail=$(dmesg | grep -ciE 'nvidia-uvm.*(fail|error|fatal)|page allocation failure')"; done
fi
if in_group oom; then
  r managed-oversub 90 'stage' "$B/managedprobe"
  r oom 90 'ok|OOM|out of' "$B/oomprobe"
  r vrampress 90 '.' "$B/vrampress" --max --seconds 10
  r vramcap 120 '.' "$PY" $P/vramcap.py
  r convoom 120 'OOM|recover|batch' "$PY" $P/convoom.py
  r vram_churn 120 '.' "$PY" $U/test_vram_churn.py
fi
echo "SUITE end"
if [ "$W" = guest ] && in_group memtrace; then # where the guest's driver spends an allocation and a free: probes on its functions (ktimes.ko)
  F=/sys/kernel/tracing; mount -t tracefs nodev $F 2>/dev/null; echo 20000 > $F/buffer_size_kb
  insmod $S/ktimes.ko fns=$(tr '\n' ',' < $S/ktimes.txt | sed 's/,$//'); dmesg | grep ktimes: | cut -c1-120
  r memtrace 60 '.' "$S/memlat" 8 ${MEMTRACE_MIB:-64} 3; echo 0 > $F/tracing_on
  grep -a memlat $F/trace | sed -E 's/^ *(memlat-[0-9]+) +\[([0-9]+)\] \S+ +([0-9.]+): \S+: /KT \3 \2 /' > $O/kt.txt; wc -l < $O/kt.txt
  l=$(grep -n '> scrubSubmitPages' $O/kt.txt | sed -n "${MEMTRACE_AT:-19}p" | cut -d: -f1); tail -n +$((l-20)) $O/kt.txt | head -n 420
fi
in_group startl && for i in {1..24}; do r startl.$i 60 'us=|ms=' "$bench" init; done
if [ "$W" = guest ] && in_group starttrace; then # the same for the start and the end of a CUDA program
  F=/sys/kernel/tracing; mount -t tracefs nodev $F 2>/dev/null; echo 40000 > $F/buffer_size_kb; exec 9< /dev/nvidia0
  r before 60 'us=|ms=' "$bench" init
  insmod $S/ktimes.ko comm=bench-cu fns=$(cat $S/ktimes-start.txt $S/ktimes-uvm.txt | sort -u | tr '\n' ',' | sed 's/,$//')
  r starttrace 60 'us=|ms=' "$bench" init; echo 0 > $F/tracing_on
  grep -a bench-cu $F/trace | sed -E 's/^ *(bench-cu-[0-9]+) +\[([0-9]+)\] \S+ +([0-9.]+): \S+: /KT \3 \2 /' > $O/kt.txt; wc -l < $O/kt.txt
  "$PY" $S/ktsum.py $O/kt.txt ${TW:-0 400 0.8}
fi
if in_group par; then  # native and guest, one and two at a time: the programs wait for each other before every measured section (par/) and measure for a fixed time
  for i in 1 2 3 4 5 6 7 8; do r start.$i 60 'INIT|MEET' "$bench" init; done
  export SECS=3; for m in "64 1" "16 16" "8 64"; do r ml${m#* } 60 'MEMLAT|MEET' "$S/memlat" $m 20000; done
  r launch 60 'LAUNCH|MEET' "$S/bench-cu" launch 2000000; BENCH_CU_SCHED=blocking r launch-blocking 60 'LAUNCH|MEET' "$S/bench-cu" launch 2000000
  SECS=2 SHOW=30 r copy 60 'BW|MEET' "$S/bench-cu" copy 8
  r transformer 60 'timed|MEET' "$PY" $K/transformer.py --seconds 8
  r transformer-amp 60 'timed|MEET' "$PY" $K/transformer.py --seconds 8 --amp
  r resnet18-amp 60 'timed|MEET' "$PY" $K/convnet.py --seconds 8 --amp --channels-last
  r ppo 60 'steps/s: |MEET' "$PY" $K/pporl.py --seconds 10
  SECS=8 NVRL_EPISODES=2000 NVRL_PIN=1 r rl 60 'transfers|MEET' "$PY" $P/rlprobe.py
  LL=$LD_LIBRARY_PATH; export LD_LIBRARY_PATH=$S/llama:$T/nvidia/cu13/lib${LL:+:$LL}
  LB=(env LD_PRELOAD=$S/libmeetllama.so "$S/llama/llama-bench" -m "${MODEL_DIR:-/opt/models}/tiny.gguf" -ngl 99)
  r llama-prompt 90 '^\|.*(pp512|tg)|MEET' "${LB[@]}" -p 512 -n 0 -r 60; r llama-text 90 '^\|.*(pp512|tg)|MEET' "${LB[@]}" -p 0 -n 256 -r 8
  export LD_LIBRARY_PATH=$T/nvidia/cu13/lib:$LL; unset SECS
  r uvm-turns 60 'turns|MEET' "$PY" $U/test_uvm_faults.py turns; SHOW=20 r uvm-speed 60 'speed|MEET' "$PY" $U/test_uvm_faults.py speed
fi
