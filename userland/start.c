// SPDX-License-Identifier: GPL-2.0
/*
 * Where a program linked into the image starts. The kernel's loader
 * (kernel/nixamura/builtin.c) enters NXM_ENTRY with the stack a statically
 * linked program expects: argc, argv, envp, auxv. NXM_ENTRY is the only
 * name the program's module leaves visible.
 */
int main(int, char **, char **);
int __libc_start_main(int (*)(int, char **, char **), int, char **,
		      void (*)(void), void (*)(void), void (*)(void));

int atexit(void (*)(void));

/*
 * The module's constructors and destructors. `nixamura ir-program` turns
 * the module's llvm.global_ctors and llvm.global_dtors into these arrays;
 * left as they were, the lists would join the kernel's own constructors and
 * run once, at boot, for nobody.
 */
struct nxm_ctor {
	int priority;
	void (*fn)(void);
	void *data;
};
/* What the compiler's start files give each executable and shared object:
 * the handle C++ code passes to __cxa_atexit for its static destructors.
 * One program is one object here, so there is one. */
void *__dso_handle = &__dso_handle;

extern const struct nxm_ctor nxm_ctors[], nxm_dtors[];
extern const unsigned long nxm_ctors_count, nxm_dtors_count;

/* Lowest priority number first, in list order within one number. */
static void nxm_run(const struct nxm_ctor *list, unsigned long count)
{
	long done = -1;

	for (;;) {
		long next = -1;
		unsigned long i;

		for (i = 0; i < count; i++)
			if (list[i].priority > done &&
			    (next < 0 || list[i].priority < next))
				next = list[i].priority;
		if (next < 0)
			break;
		for (i = 0; i < count; i++)
			if (list[i].priority == next)
				list[i].fn();
		done = next;
	}
}

static void nxm_run_dtors(void)
{
	nxm_run(nxm_dtors, nxm_dtors_count);
}

static int nxm_main(int argc, char **argv, char **envp)
{
	if (nxm_dtors_count)
		atexit(nxm_run_dtors);
	nxm_run(nxm_ctors, nxm_ctors_count);
	return main(argc, argv, envp);
}

__attribute__((used)) void nxm_start_c(long *p)
{
	__libc_start_main(nxm_main, (int)p[0], (char **)(p + 1), 0, 0, 0);
}

__attribute__((naked)) void NXM_ENTRY(void)
{
	/* The callee is an operand, not text, so that renaming the module's
	 * symbols (nixamura ir-program) reaches it. */
	__asm__("xor %%ebp, %%ebp; mov %%rsp, %%rdi; and $-16, %%rsp; call %P0; ud2"
		: : "i"(nxm_start_c));
}
