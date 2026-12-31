/* SPDX-License-Identifier: MIT */
/* The CUDA driver API, loaded at run time (libcuda.so.1 or nvcuda.dll), and what the tests share. */
#pragma once
#include <cuda.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#define CU_FNS(X) \
  X(cuInit) X(cuDriverGetVersion) X(cuDeviceGet) X(cuDeviceGetName) X(cuDeviceGetAttribute) X(cuDeviceTotalMem) \
  X(cuDevicePrimaryCtxRetain) X(cuDevicePrimaryCtxRelease) X(cuCtxCreate) X(cuCtxDestroy) X(cuCtxSetCurrent) \
  X(cuCtxSynchronize) X(cuCtxSetLimit) X(cuGetErrorName) X(cuModuleLoadData) X(cuModuleLoadDataEx) X(cuModuleUnload) \
  X(cuModuleGetFunction) X(cuModuleGetGlobal) X(cuLinkCreate) X(cuLinkAddData) X(cuLinkComplete) X(cuLinkDestroy) \
  X(cuLaunchKernel) X(cuMemAlloc) X(cuMemAllocManaged) X(cuMemFree) X(cuMemAllocPitch) X(cuMemAllocHost) X(cuMemFreeHost) X(cuMemHostAlloc) \
  X(cuMemHostGetDevicePointer) X(cuMemHostRegister) X(cuMemHostUnregister) X(cuMemcpyHtoD) X(cuMemcpyDtoH) X(cuMemcpyDtoD) \
  X(cuMemcpyHtoDAsync) X(cuMemcpyDtoHAsync) X(cuMemcpy2D) X(cuMemcpy3D) X(cuMemsetD8) X(cuMemsetD16) X(cuMemsetD32) \
  X(cuMemsetD2D32) X(cuMemsetD32Async) X(cuStreamCreate) X(cuStreamCreateWithPriority) X(cuStreamGetPriority) \
  X(cuStreamDestroy) X(cuStreamSynchronize) X(cuStreamQuery) X(cuStreamWaitEvent) X(cuEventCreate) X(cuEventDestroy) \
  X(cuEventRecord) X(cuEventQuery) X(cuEventSynchronize) X(cuEventElapsedTime) X(cuLaunchHostFunc) X(cuArrayCreate) X(cuArray3DCreate) \
  X(cuArrayDestroy) X(cuTexObjectCreate) X(cuTexObjectDestroy) X(cuSurfObjectCreate) X(cuSurfObjectDestroy) \
  X(cuGraphCreate) X(cuGraphDestroy) X(cuGraphAddKernelNode) X(cuGraphAddMemsetNode) X(cuGraphAddMemcpyNode) \
  X(cuGraphInstantiate) X(cuGraphLaunch) X(cuGraphExecDestroy) X(cuMemAddressReserve) X(cuMemAddressFree) X(cuMemCreate) \
  X(cuMemRelease) X(cuMemMap) X(cuMemUnmap) X(cuMemSetAccess) X(cuMemGetAllocationGranularity) X(cuMemAllocAsync) \
  X(cuMemFreeAsync) X(cuIpcGetMemHandle) X(cuIpcOpenMemHandle) X(cuIpcCloseMemHandle) \
  X(cuIpcGetEventHandle) X(cuIpcOpenEventHandle) X(cuMemExportToShareableHandle) X(cuMemImportFromShareableHandle) \
  X(cuStreamWaitValue32) X(cuStreamWriteValue64) X(cuStreamBatchMemOp) X(cuLaunchCooperativeKernel) \
  X(cuOccupancyMaxActiveBlocksPerMultiprocessor) X(cuGraphConditionalHandleCreate) X(cuGraphAddNode) X(cuCtxGetLimit)

/* A name such as cuMemAlloc is a macro for cuMemAlloc_v2: the member and the symbol both get the real name. */
#define CU_MEMBER(f) __typeof__(&f) f;
struct cu_api { CU_FNS(CU_MEMBER) };
extern struct cu_api cu;

enum { OK = 0, FAILED = 1, SKIPPED = 2 };

int say(int rc, const char *fmt, ...); /* prints why, returns rc */
const char *cu_name(CUresult r);
#define CK(call) do { CUresult r_ = (call); if (r_ != CUDA_SUCCESS) return say(FAILED, "%s:%d %s: %s", __FILE__, __LINE__, #call, cu_name(r_)); } while (0)
#define NEED(f) do { if (!(f)) return say(SKIPPED, "%s is not in this driver", #f); } while (0)

extern CUdevice dev;
extern CUcontext ctx; /* the primary context, current when a test starts */
extern const char *self; /* argv[0] */

uint32_t noise(uint32_t i); /* the same pseudo-random word for i everywhere */
int load(CUmodule *m, const char *ptx); /* with the JIT's log on failure */
int spawn(char *const argv[], unsigned timeout_ms); /* exit code, -1: ended at the timeout, -2: crashed */
void nap(unsigned ms);
double now_ms(void);

struct pure { const char *name, *ptx; unsigned block, n, stack, heap; void (*expect)(unsigned *, const unsigned *, unsigned); };
extern const struct pure pures[];
extern const char api_ptx[], cond_ptx[];

enum { FAULT = 1 }; /* ends its context: only with --faults, and the next test must find a healthy card */
struct test { const char *name; int (*run)(void); int flags; unsigned timeout_s; };
extern const struct test api_tests[];
int ipc_child(const char *hex);
int fd_child(const char *fd);
int run_pure(const struct pure *p); /* a kernel against its twin on the CPU */
const struct pure *pure(const char *name);
int bench(const char *how); /* bench.c */
