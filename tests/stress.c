// SPDX-License-Identifier: GPL-2.0
/*
 * Work that goes wrong when CPUs race: threads sharing counters, a lock and
 * the allocator; mappings made and removed on one CPU while other CPUs run
 * in the same address space; pipes between threads; forks while threads
 * run; signals sent from one thread to another. Every phase has one right
 * answer, so the output is the same on every run that is correct.
 */
#define _GNU_SOURCE
#include <pthread.h>
#include <sched.h>
#include <signal.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/wait.h>
#include <unistd.h>

#define THREADS 8
#define ROUNDS 4000

static atomic_long shared;
static long locked;
static pthread_mutex_t lock = PTHREAD_MUTEX_INITIALIZER;
static pthread_barrier_t barrier;
static atomic_ulong cpus;
static __thread long mine;

static void saw_cpu(void)
{
	int cpu = sched_getcpu();

	if (cpu >= 0 && cpu < 64)
		atomic_fetch_or(&cpus, 1UL << cpu);
}

static void *count(void *arg)
{
	long id = (long)arg, bad = 0;

	pthread_barrier_wait(&barrier);
	for (int i = 0; i < ROUNDS; i++) {
		size_t size = 16 + (size_t)((i * 37 + id * 101) % 4000);
		unsigned char *p = malloc(size);

		if (!p)
			return (void *)-1L;
		memset(p, (int)id, size);
		atomic_fetch_add(&shared, 1);
		pthread_mutex_lock(&lock);
		locked++;
		pthread_mutex_unlock(&lock);
		mine += getpid() > 0;
		bad += p[0] != id || p[size - 1] != id;
		free(p);
		if (!(i & 255))
			saw_cpu();
	}
	return (void *)(bad ? -1L : mine);
}

/* Mappings come and go while the other threads run in the same space. */
static void *map(void *arg)
{
	long id = (long)arg, sum = 0;
	size_t len = 16 * 4096;

	pthread_barrier_wait(&barrier);
	for (int i = 0; i < 300; i++) {
		unsigned char *p = mmap(NULL, len, PROT_READ | PROT_WRITE,
					MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);

		if (p == MAP_FAILED)
			return (void *)-1L;
		for (size_t off = 0; off < len; off += 4096)
			p[off] = (unsigned char)(id + i);
		if (mprotect(p, len, PROT_READ))
			return (void *)-1L;
		for (size_t off = 0; off < len; off += 4096)
			sum += p[off] == (unsigned char)(id + i);
		if (munmap(p, len))
			return (void *)-1L;
	}
	return (void *)sum;
}

static int pipes[THREADS / 2][2];

static void *produce(void *arg)
{
	long id = (long)arg;

	for (long i = 1; i <= 2000; i++)
		if (write(pipes[id][1], &i, sizeof(i)) != sizeof(i))
			return (void *)-1L;
	close(pipes[id][1]);
	return NULL;
}

static void *consume(void *arg)
{
	long id = (long)arg, value, sum = 0;

	while (read(pipes[id][0], &value, sizeof(value)) == sizeof(value))
		sum += value;
	return (void *)sum;
}

static atomic_int spin = 1;
static atomic_long handled;

static void handler(int sig)
{
	(void)sig;
	atomic_fetch_add(&handled, 1);
}

static void *spinner(void *arg)
{
	long n = 0;

	(void)arg;
	while (atomic_load(&spin)) {
		n += getppid() >= 0;
		saw_cpu();
	}
	return (void *)(n > 0 ? 0L : -1L);
}

static int run(void *(*fn)(void *), long *results)
{
	pthread_t threads[THREADS];

	pthread_barrier_init(&barrier, NULL, THREADS);
	for (long i = 0; i < THREADS; i++)
		if (pthread_create(&threads[i], NULL, fn, (void *)i))
			return -1;
	for (int i = 0; i < THREADS; i++) {
		void *result;

		pthread_join(threads[i], &result);
		results[i] = (long)result;
	}
	pthread_barrier_destroy(&barrier);
	return 0;
}

int main(void)
{
	long results[THREADS], sum = 0;
	pthread_t threads[THREADS];
	void *result;
	int ok;

	setvbuf(stdout, NULL, _IONBF, 0);

	if (run(count, results)) {
		printf("stress: FAIL threads\n");
		return 1;
	}
	ok = 1;
	for (int i = 0; i < THREADS; i++)
		ok &= results[i] == ROUNDS;
	printf("stress: counters %ld %ld %s\n", atomic_load(&shared), locked,
	       ok ? "ok" : "FAIL");

	if (run(map, results)) {
		printf("stress: FAIL threads\n");
		return 1;
	}
	for (int i = 0; i < THREADS; i++)
		sum += results[i];
	printf("stress: mappings %ld\n", sum);

	for (long i = 0; i < THREADS / 2; i++) {
		if (pipe(pipes[i]))
			return 1;
		pthread_create(&threads[i], NULL, produce, (void *)i);
		pthread_create(&threads[THREADS / 2 + i], NULL, consume, (void *)i);
	}
	sum = 0;
	for (int i = 0; i < THREADS; i++) {
		pthread_join(threads[i], &result);
		sum += (long)result;
	}
	printf("stress: pipes %ld\n", sum);

	/* Forks, and signals between threads, while other threads run. */
	for (int i = 0; i < 4; i++)
		pthread_create(&threads[i], NULL, spinner, NULL);
	sum = 0;
	for (int round = 0; round < 8; round++) {
		pid_t children[8];

		for (int i = 0; i < 8; i++) {
			children[i] = fork();
			if (children[i] < 0) {
				printf("stress: FAIL fork\n");
				return 1;
			}
			if (!children[i]) {
				volatile long work = 0;

				for (int k = 0; k < 20000; k++)
					work += k;
				_exit(work == 199990000L ? 10 + i : 1);
			}
		}
		for (int i = 0; i < 8; i++) {
			int status = 0;

			if (waitpid(children[i], &status, 0) != children[i] ||
			    !WIFEXITED(status))
				sum -= 1000;
			else
				sum += WEXITSTATUS(status);
		}
	}
	printf("stress: forks %ld\n", sum);

	signal(SIGUSR1, handler);
	for (long sent = 0; sent < 400; sent++) {
		pthread_kill(threads[sent % 4], SIGUSR1);
		while (atomic_load(&handled) <= sent)
			sched_yield();
	}
	atomic_store(&spin, 0);
	sum = 0;
	for (int i = 0; i < 4; i++) {
		pthread_join(threads[i], &result);
		sum += (long)result;
	}
	printf("stress: signals %ld %s\n", atomic_load(&handled), sum ? "FAIL" : "ok");

	printf("stress: %s\n", __builtin_popcountl(atomic_load(&cpus)) > 1 ?
				       "ran on more than one cpu" :
				       "FAIL ran on one cpu");
	printf("stress: done\n");
	return 0;
}
