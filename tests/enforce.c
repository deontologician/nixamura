// SPDX-License-Identifier: GPL-2.0
/*
 * nixamura.enforce = [ "stores" ]: a program linked into the kernel image
 * and running in ring 0 writes its own memory as before, and is stopped
 * with an invalid instruction when it writes the kernel's.
 */
#include <pthread.h>
#include <signal.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/wait.h>
#include <unistd.h>

static long data[64] = { 1, 2, 3 };
static long zeroed[64];
static __thread long local[8];
static atomic_long counter;

/* An address in the kernel's half; volatile, so no store is folded away. */
static volatile unsigned long kernel_address = 0xffffffff81000000UL;

static void *thread(void *arg)
{
	local[3] = (long)arg;
	return (void *)(local[3] + 1);
}

static int ordinary(void)
{
	char on_stack[256];
	char *small = malloc(100), *large = malloc(4 << 20);
	char *mapped = mmap(NULL, 1 << 16, PROT_READ | PROT_WRITE,
			    MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
	pthread_t t;
	void *result;

	if (!small || !large || mapped == MAP_FAILED)
		return 0;
	memset(on_stack, 1, sizeof(on_stack));
	memset(small, 2, 100);
	memset(large, 3, 4 << 20);
	memcpy(mapped, large, 1 << 16);
	memmove(mapped + 1, mapped, 4096);
	data[5] = on_stack[255] + small[99] + large[(4 << 20) - 1] + mapped[4096];
	memcpy(zeroed, data, sizeof(data));
	local[1] = zeroed[5];
	atomic_fetch_add(&counter, local[1]);
	if (pthread_create(&t, NULL, thread, (void *)41L) || pthread_join(t, &result))
		return 0;
	return atomic_load(&counter) == 9 && (long)result == 42;
}

static void report(const char *what, void (*attempt)(void))
{
	int status = 0;
	pid_t child = fork();

	if (!child) {
		attempt();
		_exit(0);
	}
	waitpid(child, &status, 0);
	if (WIFSIGNALED(status))
		printf("enforce: %s: signal %d\n", what, WTERMSIG(status));
	else
		printf("enforce: %s: FAIL not stopped (status %d)\n", what, status);
}

static void store(void)
{
	*(volatile long *)kernel_address = 1;
}

static void fill(void)
{
	memset((void *)kernel_address, 0, 64);
}

static void copy(void)
{
	memcpy((void *)(kernel_address + 4096), data, sizeof(data));
}

static void update(void)
{
	atomic_fetch_add((atomic_long *)kernel_address, 1);
}

/* A write that starts in the program's memory and runs into the kernel's. */
static void wrap(void)
{
	memset(data, 0, -(unsigned long)data);
}

int main(void)
{
	setvbuf(stdout, NULL, _IONBF, 0);
	printf("enforce: ordinary writes %s\n", ordinary() ? "ok" : "FAIL");
	report("store to kernel memory", store);
	report("fill of kernel memory", fill);
	report("copy to kernel memory", copy);
	report("atomic update of kernel memory", update);
	report("fill running off the end of the address space", wrap);
	printf("enforce: done\n");
	return 0;
}
