// SPDX-License-Identifier: GPL-2.0
// What one system call costs, boundary included: time loops of cheap calls
// with the timestamp counter. Under QEMU's -icount shift=0 a tick is one
// executed instruction, so the figures are instructions per call.
#include <fcntl.h>
#include <stdio.h>
#include <unistd.h>
#include <x86intrin.h>

enum { N = 200000 };

static unsigned long long per_call(unsigned long long t0, unsigned long long t1, unsigned long long empty)
{
	return (t1 - t0 - empty) / N;
}

int main(void)
{
	char byte = 0;
	int zero = open("/dev/zero", O_RDONLY);
	int null = open("/dev/null", O_WRONLY);
	volatile int sink = 0;
	unsigned long long t0, empty;

	if (zero < 0 || null < 0) {
		perror("bench: open");
		return 1;
	}
	t0 = __rdtsc();
	for (int i = 0; i < N; i++)
		sink += i;
	empty = __rdtsc() - t0;

	t0 = __rdtsc();
	for (int i = 0; i < N; i++)
		sink += getppid();
	printf("bench: getppid %llu\n", per_call(t0, __rdtsc(), empty));

	t0 = __rdtsc();
	for (int i = 0; i < N; i++)
		sink += read(zero, &byte, 1);
	printf("bench: read %llu\n", per_call(t0, __rdtsc(), empty));

	t0 = __rdtsc();
	for (int i = 0; i < N; i++)
		sink += write(null, &byte, 1);
	printf("bench: write %llu\n", per_call(t0, __rdtsc(), empty));

	printf("bench: done\n");
	fflush(stdout);
	pause();
	return 0;
}
