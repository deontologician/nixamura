// SPDX-License-Identifier: GPL-2.0
// What the allocator costs: instructions per operation, counted with the
// timestamp counter under QEMU's -icount shift=0 as tests/bench.c does.
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <x86intrin.h>

enum { N = 200000, LIVE = 4096 };

static void *live[LIVE];
/* Through a volatile, or the compiler removes a malloc it sees freed. */
static void *volatile hold;

int main(void)
{
	volatile unsigned long sink = 0;
	unsigned long long t0, empty;
	unsigned int seed = 12345;

	setvbuf(stdout, NULL, _IONBF, 0);
	t0 = __rdtsc();
	for (int i = 0; i < N; i++)
		sink += i;
	empty = __rdtsc() - t0;

	/* One small object, allocated and freed at once. */
	t0 = __rdtsc();
	for (int i = 0; i < N; i++) {
		hold = malloc(64);
		((char *)hold)[0] = (char)i;
		free(hold);
	}
	printf("alloc: pair %llu\n", (__rdtsc() - t0 - empty) / N);

	/* A working set of mixed sizes, one slot replaced each time. */
	for (int i = 0; i < LIVE; i++)
		live[i] = malloc(16 + i % 500);
	t0 = __rdtsc();
	for (int i = 0; i < N; i++) {
		unsigned int slot, size;

		seed = seed * 1103515245 + 12345;
		slot = (seed >> 16) % LIVE;
		size = 16 + (seed >> 8) % 2000;
		free(live[slot]);
		live[slot] = malloc(size);
		((char *)live[slot])[0] = (char)i;
	}
	printf("alloc: churn %llu\n", (__rdtsc() - t0 - empty) / N);

	t0 = __rdtsc();
	for (int i = 0; i < N; i++) {
		hold = calloc(1, 256);
		hold = realloc(hold, 1024);
		free(hold);
	}
	printf("alloc: calloc-realloc %llu\n", (__rdtsc() - t0 - empty) / N);

	printf("alloc: done\n");
	pause();
	return 0;
}
