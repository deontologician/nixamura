// SPDX-License-Identifier: GPL-2.0
/*
 * Thread-local variables in a program linked into the kernel image: each
 * thread, and each process after a fork, has its own copy, and a new
 * thread's copy starts from the initial values.
 */
#include <pthread.h>
#include <stdio.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>

static __thread int counter = 5;
static __thread char name[32] = "initial";
static __thread long zeroed[8];
__thread _Alignas(64) long aligned = 7;
/* More than a cache line: the segment's alignment follows its variables. */
__thread _Alignas(256) long wide = 9;

static void *thread(void *arg)
{
	long ok = counter == 5 && !strcmp(name, "initial") && zeroed[3] == 0 &&
		  aligned == 7 && ((unsigned long)&aligned & 63) == 0 &&
		  wide == 9 && ((unsigned long)&wide & 255) == 0;

	counter += (long)arg;
	strcpy(name, "thread");
	zeroed[3] = 1;
	return (void *)(ok ? (long)counter : -1L);
}

int main(void)
{
	pthread_t threads[4];
	void *result;
	long sum = 0;
	int status = 0;
	pid_t child;

	setvbuf(stdout, NULL, _IONBF, 0);
	if (counter != 5 || strcmp(name, "initial") || aligned != 7 || wide != 9 ||
	    ((unsigned long)&wide & 255) != 0) {
		printf("tls: FAIL initial values\n");
		return 1;
	}
	counter = 100;
	strcpy(name, "main");
	printf("tls: initial values\n");
	for (long i = 0; i < 4; i++)
		if (pthread_create(&threads[i], NULL, thread, (void *)(i + 1))) {
			printf("tls: FAIL pthread_create\n");
			return 1;
		}
	printf("tls: created\n");
	for (int i = 0; i < 4; i++) {
		pthread_join(threads[i], &result);
		sum += (long)result;
	}
	/* 6 + 7 + 8 + 9 */
	printf("tls: threads %ld\n", sum);
	child = fork();
	if (child == 0) {
		counter++;
		_exit(counter == 101 ? 0 : 1);
	}
	waitpid(child, &status, 0);
	printf("tls: main %d %s %ld fork %d\n", counter, name, zeroed[3], WEXITSTATUS(status));
	printf("tls: done\n");
	return 0;
}
