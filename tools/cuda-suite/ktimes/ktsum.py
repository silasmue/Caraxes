# SPDX-License-Identifier: MIT
# SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
# ktsum.py <kt.txt> [from_ms to_ms min_ms]: percentiles per function, then the nested timeline of a window
import sys,collections
L=[l.split() for l in open(sys.argv[1])]
a,b,m=(float(x) for x in (sys.argv[2:5] or (0,0,1)))
t0=float(L[0][1]); d=collections.defaultdict(list); st=[]; out=[]
for l in L:
    if len(l)<5: continue
    t=(float(l[1])-t0)*1000
    if l[3]=='<':
        v=int(l[5])/1e4; d[l[4]].append(v); out.append((t-v,v,l[4],l[2]))
for f,v in sorted(d.items(),key=lambda x:-sum(x[1])):
    v.sort(); n=len(v); print(f"P {f:34} n={n:4} sum={sum(v):7.1f} p10={v[n//10]:.3f} p50={v[n//2]:.3f} p90={v[n*9//10]:.3f} max={v[-1]:.2f} ms")
print(f"P last at {t:.1f} ms")
out.sort(); ends=[]
for s,v,f,c in out:
    if a<=s<=b and v>=m:
        while ends and ends[-1]<s: ends.pop()
        print(f"T {s:7.1f} {'  '*len(ends)}{f} {v:.2f}"); ends.append(s+v)
