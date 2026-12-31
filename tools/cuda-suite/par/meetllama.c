// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
/* LD_PRELOAD for llama-bench: it clears the context's memory right before every measured round, so meet there. */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <stdbool.h>
#include "meet.h"
void llama_memory_clear(void *m, bool data) { static void (*f)(void *, bool); if (!f) f = (void (*)(void *, bool))dlsym(RTLD_NEXT, "llama_memory_clear"); f(m, data); meet(); }
