// SPDX-License-Identifier: MIT
// etwprof [--wait FILE] [--after S] [--for S] COMMAND...: where the CPU time and the waits of a Windows guest go while COMMAND runs.
// The kernel logger's profile interrupt, context switches, DPCs and ISRs, summed by thread and module. Needs an administrator, or one who started etwprof --serve.
#ifndef UNICODE
#define UNICODE
#define _UNICODE
#endif
#include <windows.h>
#include <initguid.h>
#include <evntrace.h>
#include <evntcons.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

DEFINE_GUID(perfinfo, 0xce1dbfb4, 0x137e, 0x4da6, 0x87, 0xb0, 0x3f, 0x59, 0xaa, 0x10, 0x2c, 0xbc);
DEFINE_GUID(thread_, 0x3d6fa8d1, 0xfe05, 0x11d0, 0x9d, 0xda, 0x00, 0xc0, 0x4f, 0xd7, 0xba, 0x7c);
DEFINE_GUID(image_, 0x2cb15d1d, 0x5fc1, 0x11d2, 0xab, 0xe1, 0x00, 0xa0, 0xc9, 0x11, 0xf5, 0x18);

struct image { ULONG64 base, size; ULONG pid; char name[64]; };
struct sum { ULONG tid, pid; ULONG64 on, since, off_at, waits, wait; unsigned samples; unsigned reason[64]; };
struct spot { ULONG tid; int img; ULONG64 rva; unsigned n; };
struct work { int kind, img; ULONG64 rva, n, ticks, max; };
static struct image *img; static int nimg;
static struct sum *thr; static int nthr;
static struct spot *spot; static int nspot;
static struct work wk[512]; static int nwk;
#define CPUS 64
static struct cpu { ULONG tid; ULONG64 since, on[3], isr, dpc, nisr, ndpc; } cpu[CPUS]; // per processor: its thread now, the time of the command's three busiest threads, the interrupts
static ULONG64 freq, first, last, idle; static ULONG child; static unsigned samples;
#define ROOM(p, n) if (!((n) & 1023) && !((p) = realloc((p), ((n) + 1024) * sizeof *(p)))) exit(9)

static int image_of(ULONG64 at, ULONG pid) {
  for (int i = nimg; i-- > 0;) if (at - img[i].base < img[i].size && (at >> 47 || img[i].pid == pid)) return i;
  return -1;
}
static struct sum *thread_of(ULONG tid) {
  static int hit; if (hit < nthr && thr[hit].tid == tid) return thr + hit;
  for (hit = 0; hit < nthr; hit++) if (thr[hit].tid == tid) return thr + hit;
  ROOM(thr, nthr); memset(thr + nthr, 0, sizeof *thr); thr[nthr].tid = tid; return thr + nthr++;
}

DEFINE_GUID(stack_, 0xdef2fe46, 0x7bd6, 0x4b80, 0xbd, 0x94, 0xf5, 0x7f, 0xe2, 0x0d, 0x0c, 0xe3);
#define DEEP 12
struct chain { ULONG tid; unsigned n; ULONG64 at[DEEP]; }; // the callers at a sample, the first at 64 bytes
static struct chain *chain; static int nchain;
static void called(ULONG tid, const ULONG64 *at, ULONG n) {
  struct chain c = {tid, 1, {0}}; for (ULONG i = 0; i < n && i < DEEP; i++) c.at[i] = i ? at[i] : at[i] & ~63ull;
  for (int i = 0; i < nchain; i++) if (chain[i].tid == tid && !memcmp(chain[i].at, c.at, sizeof c.at)) { chain[i].n++; return; }
  if (nchain < 20000) { ROOM(chain, nchain); chain[nchain++] = c; }
}

struct raw { int kind, cpu; ULONG64 at, a, b; }; // kept until all images and threads are known
static struct raw *raw; static int nraw;
static int on; // the processor of the event at hand
static void keep(int kind, ULONG64 at, ULONG64 a, ULONG64 b) { ROOM(raw, nraw); raw[nraw++] = (struct raw){kind, on, at, a, b}; }

static void WINAPI on_event(EVENT_RECORD *e) {
  const BYTE *d = e->UserData; ULONG n = e->UserDataLength; UCHAR op = e->EventHeader.EventDescriptor.Opcode; ULONG64 t = e->EventHeader.TimeStamp.QuadPart; on = e->BufferContext.ProcessorNumber % CPUS;
#define U32(o) (*(const ULONG *)(d + (o)))
#define U64(o) (*(const ULONG64 *)(d + (o)))
  if (IsEqualGUID(&e->EventHeader.ProviderId, &perfinfo)) {
    if (op == 46 && n >= 12) keep(0, t, U64(0), U32(8));
    else if ((op == 50 || (op >= 66 && op <= 69)) && n >= 16) keep(op, t, U64(0), U64(8)); // 50: an MSI's service routine, 67: a line's
  } else if (IsEqualGUID(&e->EventHeader.ProviderId, &stack_)) {
    if (op == 32 && n >= 24) called(U32(12), (const ULONG64 *)(d + 16), (n - 16) / 8);
  } else if (IsEqualGUID(&e->EventHeader.ProviderId, &thread_)) {
    if (op == 36 && n >= 16) keep(1, t, U32(0) | (ULONG64)U32(4) << 32, d[12]);
    else if (op <= 4 && n >= 8) thread_of(U32(4))->pid = U32(0);
  } else if (IsEqualGUID(&e->EventHeader.ProviderId, &image_) && (op == 10 || op == 3 || op == 4) && n > 58) {
    int i = image_of(U64(0), U32(16)); if (i >= 0 && img[i].base == U64(0)) return;
    ROOM(img, nimg); struct image *m = img + nimg++; m->base = U64(0); m->size = U64(8); m->pid = U32(16);
    const WCHAR *w = (const WCHAR *)(d + 56), *s = w; for (const WCHAR *p = w; (const BYTE *)p < d + n && *p; p++) if (*p == '\\') s = p + 1;
    snprintf(m->name, sizeof m->name, "%ls", s);
  }
}

// The export below an address of a system module, for a hint at the function.
static const char *export_of(const char *name, ULONG64 rva, char *out, size_t room) {
  char p[MAX_PATH]; HMODULE h = NULL; const char *dirs[] = {"C:\\Windows\\System32\\", "C:\\Windows\\System32\\drivers\\"};
  for (int i = 0; i < 2 && !h; i++) { snprintf(p, sizeof p, "%s%s", dirs[i], name); h = LoadLibraryExA(p, NULL, DONT_RESOLVE_DLL_REFERENCES); }
  snprintf(out, room, "+%#llx", rva); if (!h) return out;
  const BYTE *b = (const BYTE *)h; const IMAGE_NT_HEADERS *nt = (const void *)(b + ((const IMAGE_DOS_HEADER *)b)->e_lfanew);
  ULONG at = nt->OptionalHeader.DataDirectory[0].VirtualAddress, best = 0; const char *bn = NULL; if (!at) return out;
  const IMAGE_EXPORT_DIRECTORY *x = (const void *)(b + at); const ULONG *f = (const void *)(b + x->AddressOfFunctions), *s = (const void *)(b + x->AddressOfNames); const USHORT *o = (const void *)(b + x->AddressOfNameOrdinals);
  for (ULONG i = 0; i < x->NumberOfNames; i++) if (f[o[i]] <= rva && f[o[i]] > best) best = f[o[i]], bn = (const char *)b + s[i];
  if (bn) snprintf(out, room, "+%#llx  %.40s+%#llx", rva, bn, rva - best);
  return out;
}

static int by_on(const void *a, const void *b) { const struct sum *x = a, *y = b; return (y->on > x->on) - (y->on < x->on); }
static int by_n(const void *a, const void *b) { return (int)((const struct spot *)b)->n - (int)((const struct spot *)a)->n; }
static int by_ticks(const void *a, const void *b) { const struct work *x = a, *y = b; return (y->ticks > x->ticks) - (y->ticks < x->ticks); }
static int by_calls(const void *a, const void *b) { return (int)((const struct chain *)b)->n - (int)((const struct chain *)a)->n; }
static double ms(ULONG64 t) { return 1e3 * (double)t / (double)freq; }
static const char *name_of(int i) { return i < 0 ? "?" : img[i].name; }

static void modules(const char *title, ULONG tid, ULONG pid, int hot) { // of one thread, or of one process (tid 0), or of all but the idle threads (pid 0)
  unsigned total = 0, *n = calloc((size_t)nimg + 1, sizeof *n);
  for (int i = 0; i < nspot; i++) { struct sum *t = thread_of(spot[i].tid); if (!spot[i].tid || (tid && spot[i].tid != tid) || (pid && t->pid != pid)) continue; total += spot[i].n; n[spot[i].img + 1] += spot[i].n; }
  printf("ETW %s: %u samples\n", title, total);
  for (int k = 0; k < 9; k++) { int b = 0; for (int i = 0; i <= nimg; i++) if (n[i] > n[b]) b = i; if (!n[b]) break;
    // The same file in several processes is one module here.
    unsigned s = 0; for (int i = 0; i <= nimg; i++) if (i == b || (i && b && !strcmp(img[i - 1].name, img[b - 1].name))) s += n[i], n[i] = i == b ? n[i] : 0;
    n[b] = 0; printf("ETW   %5.1f %% %s\n", 100.0 * s / total, name_of(b - 1)); }
  for (int i = 0, k = 0; i < nspot && k < hot; i++) { struct sum *t = thread_of(spot[i].tid); if (!spot[i].tid || (tid && spot[i].tid != tid) || (pid && t->pid != pid)) continue;
    char e[120]; k++; printf("ETW     spot %5.1f %% %s%s\n", 100.0 * spot[i].n / total, name_of(spot[i].img), spot[i].img < 0 ? "" : export_of(name_of(spot[i].img), spot[i].rva, e, sizeof e)); }
  free(n);
}

static EVENT_TRACE_PROPERTIES *props(const WCHAR *file) {
  static union { EVENT_TRACE_PROPERTIES p; BYTE room[4096]; } u; memset(&u, 0, sizeof u); u.p.Wnode.BufferSize = sizeof u; u.p.Wnode.Guid = SystemTraceControlGuid; u.p.Wnode.ClientContext = 1; u.p.Wnode.Flags = WNODE_FLAG_TRACED_GUID;
  u.p.BufferSize = 1024; u.p.MinimumBuffers = 64; u.p.MaximumBuffers = 256; u.p.LogFileMode = EVENT_TRACE_FILE_MODE_SEQUENTIAL;
  u.p.EnableFlags = EVENT_TRACE_FLAG_PROFILE | EVENT_TRACE_FLAG_CSWITCH | EVENT_TRACE_FLAG_IMAGE_LOAD | EVENT_TRACE_FLAG_THREAD | EVENT_TRACE_FLAG_PROCESS | EVENT_TRACE_FLAG_DPC | EVENT_TRACE_FLAG_INTERRUPT;
  u.p.LoggerNameOffset = sizeof u.p; u.p.LogFileNameOffset = 2048; wcscpy((WCHAR *)(u.room + 2048), file); return &u.p;
}

#define SERVED L"C:\\lab\\etw" // the files a client without the right to trace and --serve talk through
static BOOL there(const WCHAR *f) { return GetFileAttributesW(f) != INVALID_FILE_ATTRIBUTES; }
static void touch(const WCHAR *f) { CloseHandle(CreateFileW(f, GENERIC_WRITE, 7, NULL, CREATE_ALWAYS, 0, NULL)); }
static ULONG begin(TRACEHANDLE *h, const WCHAR *file) { ControlTraceW(0, KERNEL_LOGGER_NAMEW, props(file), EVENT_TRACE_CONTROL_STOP); ULONG rc = StartTraceW(h, KERNEL_LOGGER_NAMEW, props(file));
  CLASSIC_EVENT_ID sampled = {perfinfo, 46, {0}}; if (!rc) TraceSetInformation(*h, TraceStackTracingInfo, &sampled, sizeof sampled); return rc; }
static ULONG end(TRACEHANDLE h, const WCHAR *file) { EVENT_TRACE_PROPERTIES *p = props(file); ControlTraceW(h, KERNEL_LOGGER_NAMEW, p, EVENT_TRACE_CONTROL_STOP); return p->EventsLost; }
static int serve(void) {
  for (;;) { TRACEHANDLE h; while (!there(SERVED L".start")) Sleep(5);
    DeleteFileW(SERVED L".stop"); DeleteFileW(SERVED L".etl"); if (begin(&h, SERVED L".etl")) return 1;
    touch(SERVED L".on"); DeleteFileW(SERVED L".start"); while (!there(SERVED L".stop")) Sleep(5);
    end(h, SERVED L".etl"); DeleteFileW(SERVED L".on"); }
}

int wmain(int c, WCHAR **v) {
  const WCHAR *wait = NULL; double after = 0, len = 4; int i = 1; WCHAR line[8192] = L"", file[MAX_PATH];
  for (; i + 1 < c && !wcsncmp(v[i], L"--", 2); i += 2) if (!wcscmp(v[i], L"--wait")) wait = v[i + 1]; else if (!wcscmp(v[i], L"--after")) after = _wtof(v[i + 1]); else len = _wtof(v[i + 1]);
  BOOL server = c == 2 && !wcscmp(v[1], L"--serve"); if (i >= c && !server) return puts("etwprof [--wait FILE] [--after S] [--for S] COMMAND...  |  etwprof --serve"), 2;
  for (; i < c && !server; i++) { wcscat(line, L"\""); wcscat(line, v[i]); wcscat(line, L"\" "); }
  HANDLE tok; TOKEN_PRIVILEGES tp = {1, {{{0}, SE_PRIVILEGE_ENABLED}}};
  if (OpenProcessToken(GetCurrentProcess(), TOKEN_ADJUST_PRIVILEGES, &tok) && LookupPrivilegeValue(NULL, L"SeSystemProfilePrivilege", &tp.Privileges[0].Luid)) AdjustTokenPrivileges(tok, FALSE, &tp, 0, NULL, NULL);
  if (server) return serve();
  GetTempPathW(MAX_PATH, file); wcscat(file, L"etwprof.etl"); if (wait) DeleteFileW(wait);
  STARTUPINFOW si; memset(&si, 0, sizeof si); si.cb = sizeof si; si.dwFlags = STARTF_USESTDHANDLES; si.hStdInput = GetStdHandle(STD_INPUT_HANDLE); si.hStdOutput = GetStdHandle(STD_OUTPUT_HANDLE); si.hStdError = GetStdHandle(STD_ERROR_HANDLE);
  PROCESS_INFORMATION pi; if (!CreateProcessW(NULL, line, NULL, NULL, TRUE, 0, NULL, NULL, &si, &pi)) return printf("ETW cannot start: %lu\n", GetLastError()), 1;
  child = pi.dwProcessId; while (wait && GetFileAttributesW(wait) == INVALID_FILE_ATTRIBUTES && WaitForSingleObject(pi.hProcess, 5) == WAIT_TIMEOUT) {}
  Sleep((DWORD)(after * 1000)); TRACEHANDLE h;
  ULONG lost = 0; BOOL served = FALSE, mine = !begin(&h, file);
  if (!mine) { served = TRUE; wcscpy(file, SERVED L".etl"); touch(SERVED L".start"); for (int k = 0; k < 400 && !there(SERVED L".on"); k++) Sleep(10); if (!there(SERVED L".on")) return puts("ETW no right to trace, and no etwprof --serve"), 1; }
  WaitForSingleObject(pi.hProcess, (DWORD)(len * 1000));
  if (mine) lost = end(h, file); else { touch(SERVED L".stop"); while (there(SERVED L".on")) Sleep(10); }
  WaitForSingleObject(pi.hProcess, INFINITE); DWORD code; GetExitCodeProcess(pi.hProcess, &code);
  EVENT_TRACE_LOGFILEW lf = {0}; lf.LogFileName = file; lf.ProcessTraceMode = PROCESS_TRACE_MODE_EVENT_RECORD | PROCESS_TRACE_MODE_RAW_TIMESTAMP; lf.EventRecordCallback = on_event;
  TRACEHANDLE r = OpenTraceW(&lf); if (r == INVALID_PROCESSTRACE_HANDLE) return printf("ETW OpenTrace: %lu\n", GetLastError()), 1;
  LARGE_INTEGER q; QueryPerformanceFrequency(&q); freq = (ULONG64)q.QuadPart; ULONG rc = ProcessTrace(&r, 1, NULL, NULL); if (rc) printf("ETW ProcessTrace: %lu\n", rc); CloseTrace(r); if (!served) DeleteFileW(file);
  for (i = 0; i < nraw; i++) { struct raw *w = raw + i; if (!first) first = w->at; last = w->at;
    if (w->kind == 0) { struct sum *t = thread_of((ULONG)w->b); samples++; t->samples++; if (!w->b) { idle++; continue; } int m = image_of(w->a, t->pid); ULONG64 rva = m < 0 ? 0 : (w->a - img[m].base) & ~63ull; int k;
      for (k = 0; k < nspot; k++) if (spot[k].tid == w->b && spot[k].img == m && spot[k].rva == rva) break;
      if (k == nspot) { ROOM(spot, nspot); spot[nspot++] = (struct spot){(ULONG)w->b, m, rva, 0}; } spot[k].n++;
    } else if (w->kind == 1) { ULONG in = (ULONG)w->a, out = (ULONG)(w->a >> 32); struct sum *t = thread_of(out); if (t->since) t->on += w->at - t->since; t->since = 0; t->off_at = w->at; t->reason[w->b & 63]++;
      t = thread_of(in); t->since = w->at; if (t->off_at) t->wait += w->at - t->off_at, t->waits++;
    } else { int m = image_of(w->b, 0), k; for (k = 0; k < nwk; k++) if (wk[k].kind == w->kind && wk[k].img == m && wk[k].rva == (m < 0 ? 0 : w->b - img[m].base)) break;
      if (k == nwk) { if (nwk == 512) continue; wk[nwk++] = (struct work){w->kind, m, m < 0 ? 0 : w->b - img[m].base, 0, 0, 0}; } ULONG64 d = w->at - w->a; wk[k].n++; wk[k].ticks += d; if (d > wk[k].max) wk[k].max = d; } }
  double wall = ms(last - first); qsort(spot, (size_t)nspot, sizeof *spot, by_n); qsort(wk, (size_t)nwk, sizeof *wk, by_ticks);
  struct sum *s = malloc((size_t)nthr * sizeof *s); memcpy(s, thr, (size_t)nthr * sizeof *s); qsort(s, (size_t)nthr, sizeof *s, by_on);
  printf("ETW wall %.0f ms, %u samples (%.0f %% idle), %d events, %lu lost, command rc %lu\n", wall, samples, 100.0 * (double)idle / (samples ? samples : 1), nraw, lost, code);
  int shown = 0; for (i = 0; i < nthr && shown < 12; i++) { if (!s[i].tid) continue; shown++; unsigned top[3] = {0}; int why[3] = {0};
    for (int k = 0; k < 64; k++) for (int j = 0; j < 3; j++) if (s[i].reason[k] > top[j]) { for (int m = 2; m > j; m--) top[m] = top[m - 1], why[m] = why[m - 1]; top[j] = s[i].reason[k]; why[j] = k; break; }
    printf("ETW thread %lu of %lu%s: on %.0f ms (%.0f %%), %llu switches in, off %.1f us each; reasons %d:%u %d:%u %d:%u\n", s[i].tid, s[i].pid, s[i].pid == child ? " (command)" : "", ms(s[i].on), 100 * ms(s[i].on) / wall, s[i].waits, s[i].waits ? 1e3 * ms(s[i].wait) / (double)s[i].waits : 0, why[0], top[0], why[1], top[1], why[2], top[2]); }
  modules("command", 0, child, 24); int k = 0; for (i = 0; i < nthr && k < 2; i++) if (s[i].pid == child && s[i].samples > 100) { char t[40]; snprintf(t, sizeof t, "thread %lu", s[i].tid); modules(t, s[i].tid, 0, 6); k++; }
  modules("whole system", 0, 0, 16);
  qsort(chain, (size_t)nchain, sizeof *chain, by_calls); // who called the command's busiest places
  for (i = 0, k = 0; i < nchain && k < 6; i++) if (thread_of(chain[i].tid)->pid == child) { k++; printf("ETW chain %u:", chain[i].n);
    for (int j = 0; j < DEEP && chain[i].at[j]; j++) { int m = image_of(chain[i].at[j], child); printf(" %.12s+%#llx", name_of(m), m < 0 ? chain[i].at[j] : chain[i].at[j] - img[m].base); } puts(""); }
  // Which processor the interrupts take, and where the command's busiest threads run.
  ULONG busy[3] = {0}; for (i = 0, k = 0; i < nthr && k < 3; i++) if (s[i].pid == child && s[i].tid) busy[k++] = s[i].tid;
  for (i = 0; i < nraw; i++) { struct raw *w = raw + i; struct cpu *p = cpu + w->cpu;
    if (w->kind == 1) { for (k = 0; k < 3; k++) if (p->since && busy[k] && p->tid == busy[k]) p->on[k] += w->at - p->since; p->tid = (ULONG)w->a; p->since = w->at; }
    else if (w->kind == 50 || w->kind == 67) p->isr += w->at - w->a, p->nisr++; else if (w->kind) p->dpc += w->at - w->a, p->ndpc++; }
  for (i = 0; i < CPUS; i++) if (cpu[i].since || cpu[i].nisr || cpu[i].ndpc) printf("ETW cpu %d: threads %lu %lu %lu of the command on %.0f %.0f %.0f ms; %llu isr %.0f ms, %llu dpc %.0f ms\n", i, busy[0], busy[1], busy[2], ms(cpu[i].on[0]), ms(cpu[i].on[1]), ms(cpu[i].on[2]), cpu[i].nisr, ms(cpu[i].isr), cpu[i].ndpc, ms(cpu[i].dpc));
  for (i = 0; i < nwk && i < 14; i++) printf("ETW %s %s+%#llx: %llu, %.1f ms, mean %.1f us, longest %.0f us\n", wk[i].kind == 50 || wk[i].kind == 67 ? "isr" : "dpc", name_of(wk[i].img), wk[i].rva, wk[i].n, ms(wk[i].ticks), 1e3 * ms(wk[i].ticks) / (double)wk[i].n, 1e3 * ms(wk[i].max));
  return (int)code;
}
