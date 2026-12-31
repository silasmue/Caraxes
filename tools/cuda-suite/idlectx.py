# SPDX-License-Identifier: MIT
"""idlectx.py <seconds>: an open CUDA context with a little memory and one finished launch's worth of work, then nothing."""
import ctypes as C, sys, time
sys.path.insert(0, sys.path[0] + "/../src/py")
from meet import meet
cu = C.CDLL("libcuda.so.1")
ctx, d = C.c_void_p(), C.c_uint64()
assert cu.cuInit(0) == 0 and cu.cuDevicePrimaryCtxRetain(C.byref(ctx), 0) == 0 and cu.cuCtxSetCurrent(ctx) == 0
assert cu.cuMemAlloc_v2(C.byref(d), C.c_size_t(1 << 22)) == 0 and cu.cuMemsetD32_v2(d, 7, C.c_size_t(1 << 20)) == 0 and cu.cuCtxSynchronize() == 0
time.sleep(0.5)
meet()
time.sleep(float(sys.argv[1]))
print("context idle")
