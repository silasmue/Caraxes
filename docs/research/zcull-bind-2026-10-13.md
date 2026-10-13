<!-- SPDX-License-Identifier: MIT -->
<!-- SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de> -->
# ZCULL context-switch binding on the host context (2026-10-13)

Scope: the guest's `NV2080_CTRL_CMD_GR_CTXSW_ZCULL_BIND` applied to the mirrored host GR context. Code: `crates/vfio-user-nvgpu/src/zcull.rs`, the lease hooks in `shadow.rs`, the glue in `mirror.rs`. `O` = `/mnt/vmstore/caraxes/ogkm-615.71.09`. Earlier evidence: `windows-3dmark-2026-10-04.md` C147 to C155.

## Facts

- The control: 0x20801208 {hClient, hChannel, vMemPtr u64 @8, zcullMode @16}, 24 bytes; modes GLOBAL 0, NO_CTXSW 1 (tables reset at a context switch), SEPARATE_BUFFER 2 (tables and buffer saved and restored) [O: src/common/sdk/nvidia/inc/ctrl/ctrl2080/ctrl2080gr.h:575-620].
- NON_PRIVILEGED, ROUTE_TO_PHYSICAL, DUAL_CLIENT_LOCK on `hClient` (flags 0x90348) [O: src/nvidia/generated/g_subdevice_nvoc.c:9437-9450; src/nvidia/src/kernel/rmapi/rmapi_specific.c:133-161]. `hClient` must be the calling client for a non-kernel caller.
- The handler runs in GSP-RM; the open tree has no body for it. It takes a VA and a mode, no length. Nothing in the ABI lets RM check that the range is mapped.
- **Owner.** The binding is the GR context's: `kgrctxFromKernelChannel` gives a channel's own context or its TSG's [O: src/nvidia/src/kernel/gpu/gr/kernel_graphics_context.c:52-87]. The context keeps one ZCULL VA per VA space (`zcullCtxswBuffer.vAddrList`), dropped when the last channel of the TSG on that VA space goes; a client-mapped buffer is only forgotten, never unmapped by RM [same file :2294-2340, :2434-2479].
- **Size.** What FECS saves is the engine-context property of `GRAPHICS_ZCULL` (engine id 8) of `NV0080_CTRL_CMD_FIFO_GET_ENGINE_CONTEXT_PROPERTIES`: 0x78600 bytes, alignment 0x1000 on the TU106 [caraxes/reference/rtx2070/kmd-controls-2026-09-26.tsv:141]. The guest gets the same answer and sizes its buffer by it (native: 0x78600 asked, 0x80000 allocated, kind 0x6, mapped, then BIND mode 2 [matrix/traces/610.57.04/egl-xlib.tsv:1258-1278]).
- **Fault.** A save into a VA that is not mapped is a GR MMU fault of that context: host Xid 31 naming the device's pid, RC of the guest's channel. This is the risk of the change.
- Both guests bind on a channel that already runs, and unbind with {mode 1, VA 0} before they free it [C151, C155]. RM handles the running context itself; the device idles nothing.

## Design

- **Record** (server thread, registry): the last BIND per guest GR context owner (the guest TSG, or a bare channel), resolved from the embedded hClient/hChannel; dropped with that object. The guest is answered NV_OK as before.
- **Apply** (shadow worker, `zcull::Leases` in each `ShadowVas`): one lease per host TSG, as ordered jobs of the shadow root.
  - Bound only while every byte of `[va, va + size)` is a mirrored guest leaf of the shadow VA space (set A: VM-owned memory; never set B, the fence, a host-private page). Size and alignment are the host's engine-8 answer.
  - Host call: the same control, mode 2, the guest's VA, with the device's own client and host channel; confirmed by `GR_GET_CTXSW_MODES`.
  - A range not mapped yet (lazy plans, a bind before the map) waits; every applied plan looks again.
  - **Before any unmap** that touches the range (a changed leaf, a refused split's whole run, a region freed whole, the teardown) the shadow takes the binding back: BIND {NO_CTXSW, VA 0}.
  - A refused host BIND, or one the GET does not confirm, is taken back and not retried for that request: NO_CTXSW as before, one WARN line.
- **Never onto a stale image.** In mode 2 a restore loads what the last save wrote. A context that ran in NO_CTXSW since that save, or another host context, must not load it. So one guest request is applied to one host context, once: a binding taken back before an unmap is not bound again, and a host context built anew (after its TSG's last host channel went, or a deferred eviction) is not bound to the same request. Only a changed guest BIND (another VA, or unbind then bind) is a new request; the buffer is then the guest's to have prepared, as on a real card.
- **Lifetime** (mirror):
  - host context not built yet: the record waits and the first build commit applies it;
  - guest rebind: the new VA replaces the lease (the old range is taken back first);
  - guest unbind (mode 0 or 1): taken back before the control is answered (the worker is waited for): the guest frees the buffer next and may reuse its memory. The same for a rebind's old buffer. GLOBAL is never sent to the host;
  - several channels in one TSG: one lease; it names any live host channel of the TSG and moves to another member before its channel is freed;
  - host channel free: taken back before the TSG's last host channel is freed, the worker waited for;
  - ring migration (`FIFO_UPDATE_CHANNEL_INFO`): the host channel and its context stay, so does the lease.
- **Log**: one line per applied, refused or taken-back binding; the `preemption:` lines read the host's modes and show `zcull 0x2` once bound; an exit summary line.

## Not covered

- `GR_CTXSW_ZCULL_MODE` (0x20801205, RM-owned buffer) stays recorded only; no guest trace has it.
- A ZCULL BIND inside a deferred API (class 5080) is not decoded; both guests send the control directly.
- A host context built anew for a guest context that keeps its binding stays in NO_CTXSW (the rule above); a real card keeps the context and its binding across the guest's evict and promote.
