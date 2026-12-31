# SPDX-License-Identifier: MIT
# SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
# ktrounds.py <kt.txt>: one pass of the guest's fault handler cut into its steps (medians in us)
import sys
L=[l.split() for l in open(sys.argv[1])]
ev=[]
for l in L:
    if len(l)<5: continue
    t=float(l[1])*1e6
    if l[3]=='<': v=int(l[5])/10; ev.append((t-v,t,l[4]))
ev.sort()
S=[e for e in ev if e[2]=='uvm_parent_gpu_service_replayable_faults']
def q(n,v):
    v=sorted(v); k=len(v)
    if k: print(f"R {n:44} n={k:5} p10={v[k//10]:7.0f} p50={v[k//2]:7.0f} p90={v[k*9//10]:7.0f} sum={sum(v)/1000:7.0f} ms")
import bisect
st=[e[0] for e in ev]
A={k:[] for k in('start to service','service','service end to replay pushed','replay pushed to end','end to next start','batches per pass','fetches per pass','last replay to end','between batches')}
for i,s in enumerate(S):
    I=ev[bisect.bisect_left(st,s[0]):bisect.bisect_right(st,s[1])]
    d=[e for e in I if e[2].startswith('service_fault_batch_dispatch')]; p=[e for e in I if e[2].startswith('push_replay')]; f=[e for e in I if e[2].startswith('fetch_fault')]
    A['batches per pass'].append(len(p)); A['fetches per pass'].append(len(f))
    if i+1<len(S): A['end to next start'].append(S[i+1][0]-s[1])
    if d and len(p)==1:
        A['start to service'].append(d[0][0]-s[0]); A['service'].append(d[-1][1]-d[0][0]); A['service end to replay pushed'].append(p[0][1]-d[-1][1]); A['replay pushed to end'].append(s[1]-p[0][1])
    elif d and p:
        A['last replay to end'].append(s[1]-p[-1][1])
        for a,b in zip(p,p[1:]):
            n=[e for e in f if e[0]>=a[1]]
            if n: A['between batches'].append(n[0][0]-a[1])
for k,v in A.items(): q(k,v)
