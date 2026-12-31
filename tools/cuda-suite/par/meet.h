// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
/* meet(): with PAR programs at a time, wait until the other one has come to the same place. MEET is a folder both see, MEETKEY the test, ID a or b. */
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>
static double meet_s(void) { struct timespec t; clock_gettime(CLOCK_MONOTONIC, &t); return t.tv_sec + t.tv_nsec / 1e9; }
static void meet(void) {
	static int k; const char *d = getenv("MEET"), *key = getenv("MEETKEY"), *id = getenv("ID"); char f[512]; int fd;
	if (!d || !*d || !key || !id) return;
	k++; snprintf(f, sizeof f, "%s/%s.%d.%s", d, key, k, id); if ((fd = open(f, O_CREAT | O_WRONLY, 0666)) >= 0) close(fd);
	snprintf(f, sizeof f, "%s/%s.%d.%s", d, key, k, *id == 'a' ? "b" : "a");
	for (double t = meet_s(); access(f, F_OK); usleep(300)) if (meet_s() - t > 20) { printf("MEET %s.%d alone\n", key, k); return; }
}
/* SECS: measure this long instead of a fixed count */
static double secs(void) { const char *e = getenv("SECS"); return e && *e ? atof(e) : 0; }
