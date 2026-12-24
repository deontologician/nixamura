/*
 * A specialized program entered in the process that would have started
 * it with execve (../mix --exec-call, scripts.sh).
 *
 * mix_exec_enter(entry, argv, envp) does what the kernel does to a
 * process at execve, as far as a program can tell, and enters the
 * specialized program's start with the stack a new program finds:
 *
 *   - descriptors marked close-on-exec are closed;
 *   - signals that are caught go back to their default action (ignored
 *     ones stay ignored, the mask and what is pending stay);
 *   - an alternate signal stack is given up;
 *   - the stack holds argc, argv, envp and the auxiliary vector, and
 *     the argument and environment strings themselves, copied: a
 *     program may write into them, and the caller's are not its own.
 *
 * What stays different from a real execve: the memory of the program
 * that called is still mapped (the specialized program has its own
 * C library and its own data, and uses none of it), and the process
 * keeps its name. The specialized program checks its arguments and
 * environment at its start as it does when it is started as a file.
 *
 * It returns, having changed nothing, where it cannot give the new
 * program its auxiliary vector; the caller then starts the file.
 *
 * Freestanding: it runs between two C libraries and belongs to neither.
 */

static long sc(long n, long a, long b, long c, long d)
{
	long r;
	register long r10 __asm__("r10") = d;
	/* The fifth argument is always zero (prctl refuses anything else). */
	register long r8 __asm__("r8") = 0;
	__asm__ volatile("syscall" : "=a"(r) : "a"(n), "D"(a), "S"(b), "d"(c), "r"(r10), "r"(r8) : "rcx", "r11", "memory");
	return r;
}

#define SYS_close 3
#define SYS_rt_sigaction 13
#define SYS_fcntl 72
#define SYS_sigaltstack 131
#define SYS_prctl 157
#define SYS_prlimit64 302
#define PR_GET_AUXV 0x41555856

struct ksigaction {
	unsigned long handler, flags, restorer, mask;
};

void mix_exec_enter(void (*entry)(long *), char **argv, char **envp)
{
	/* (No statics and no initialized aggregates: the function is taken
	 * out of its module alone, scripts.sh.) */
	long auxv[128];
	long got = sc(SYS_prctl, PR_GET_AUXV, (long)auxv, sizeof auxv, 0);
	if (got < 16 || got > (long)sizeof auxv || auxv[got / 8 - 2] != 0)
		return;

	unsigned long limit[2];
	limit[0] = 1024;
	limit[1] = 1024;
	sc(SYS_prlimit64, 0, 7, 0, (long)limit);
	if (limit[0] > 65536)
		limit[0] = 65536;
	for (long fd = 0; fd < (long)limit[0]; fd++) {
		long flags = sc(SYS_fcntl, fd, 1, 0, 0);
		if (flags >= 0 && (flags & 1))
			sc(SYS_close, fd, 0, 0, 0);
	}

	for (long sig = 1; sig <= 64; sig++) {
		struct ksigaction act;
		if (sc(SYS_rt_sigaction, sig, 0, (long)&act, 8) == 0 && act.handler > 1) {
			struct ksigaction dfl;
			dfl.handler = 0;
			dfl.flags = 0;
			dfl.restorer = 0;
			dfl.mask = 0;
			sc(SYS_rt_sigaction, sig, (long)&dfl, 0, 8);
		}
	}
	long off[3]; /* ss_sp, ss_flags = SS_DISABLE, ss_size */
	off[0] = 0;
	off[1] = 2;
	off[2] = 0;
	sc(SYS_sigaltstack, (long)off, 0, 0, 0);

	long argc = 0, envc = 0, auxc = got / 8;
	while (argv[argc])
		argc++;
	while (envp[envc])
		envc++;
	long bytes = 0;
	for (long j = 0; j < argc; j++) {
		const char *t = argv[j];
		while (*t++)
			bytes++;
		bytes++;
	}
	for (long j = 0; j < envc; j++) {
		const char *t = envp[j];
		while (*t++)
			bytes++;
		bytes++;
	}
	char text[bytes + 1];
	char *to = text;
	long words = 1 + argc + 1 + envc + 1 + auxc;
	long stack[words + 1];
	long *p = stack;
	/* A new program finds its stack on a 16-byte boundary. */
	if ((unsigned long)p & 8)
		p++;
	long k = 0;
	p[k++] = argc;
	for (long j = 0; j < argc; j++) {
		const char *t = argv[j];
		p[k++] = (long)to;
		while ((*to++ = *t++))
			;
	}
	p[k++] = 0;
	for (long j = 0; j < envc; j++) {
		const char *t = envp[j];
		p[k++] = (long)to;
		while ((*to++ = *t++))
			;
	}
	p[k++] = 0;
	for (long j = 0; j < auxc; j++)
		p[k++] = auxv[j];
	entry(p);
	__builtin_trap();
}
