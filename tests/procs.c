// SPDX-License-Identifier: GPL-2.0
/*
 * Linked into the kernel image by tests/procs.nix. Checks that a linked-in
 * program has data of its own in each address space: a forked child's
 * writes do not reach the parent, and a restarted process starts from the
 * initial values again. It exits so that the supervisor restarts it.
 */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>

static int counter = 1;		/* initialized data */
static char scratch[9000];	/* zero-initialized data, more than one page */

int main(void)
{
	int status = -1;
	pid_t child;

	printf("procs: start pid=%d counter=%d scratch=%d\n", (int)getpid(), counter,
	       scratch[0] + scratch[8999]);
	counter = 2;
	memset(scratch, 1, sizeof(scratch));
	fflush(stdout);

	child = fork();
	if (child < 0) {
		perror("procs: fork");
		return 1;
	}
	if (child == 0) {
		counter = 3;
		scratch[8999] = 5;
		printf("procs: child counter=%d scratch=%d\n", counter, scratch[0] + scratch[8999]);
		fflush(stdout);
		_exit(7);
	}
	if (waitpid(child, &status, 0) != child) {
		perror("procs: waitpid");
		return 1;
	}
	printf("procs: parent counter=%d scratch=%d child-exit=%d\n", counter,
	       scratch[0] + scratch[8999], WIFEXITED(status) ? WEXITSTATUS(status) : -1);
	fflush(stdout);
	sleep(1);
	return 0;
}
