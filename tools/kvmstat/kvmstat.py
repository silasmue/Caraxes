# SPDX-License-Identifier: MIT
"""kvmstat.py <kvmstat.txt> <from HH:MM:SS> <to>: KVM's exits per second, over all vCPUs and for the one with the most."""
import sys
R={}
for l in open(sys.argv[1]):
    a=l.split()
    if len(a)<3 or '=' not in a[-1]: continue
    R.setdefault(a[0],{})['all' if a[1]=='all' else 'top']=(a[1],dict((x.split('=')[0],int(x.split('=')[1])) for x in a[2:]))
c=['exits','irq_injections','halt_exits','irq_exits','mmio_exits','hypercalls','insn_emulation','irq_window_exits','tlb_flush','pf_taken','req_event','preemption_other']
print('%-10s'%'',*['%7s'%x[:7] for x in c],'poll_ok poll_no wait (ms)')
for t in R:
    if not sys.argv[2]<=t<=sys.argv[3]: continue
    for w in ('all','top'):
        n,d=R[t][w]; print('%-10s'%t if w=='all' else '   %-7s'%n,*['%7d'%d.get(x,0) for x in c],*['%5d'%(d.get(x,0)//1000000) for x in('halt_poll_success_ns','halt_poll_fail_ns','halt_wait_ns')])
