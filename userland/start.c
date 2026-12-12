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

/*
 * The module's constructors. `nixamura ir-program` turns the module's
 * llvm.global_ctors into this array; left as it was, the list would join
 * the kernel's own constructors and run once, at boot, for nobody.
 */
struct nxm_ctor {
	int priority;
	void (*fn)(void);
	void *data;
};
extern const struct nxm_ctor nxm_ctors[];
extern const unsigned long nxm_ctor_count;

static int nxm_main(int argc, char **argv, char **envp)
{
	long done = -1;

	/* Lowest priority number first, in list order within one number. */
	for (;;) {
		long next = -1;
		unsigned long i;

		for (i = 0; i < nxm_ctor_count; i++)
			if (nxm_ctors[i].priority > done &&
			    (next < 0 || nxm_ctors[i].priority < next))
				next = nxm_ctors[i].priority;
		if (next < 0)
			break;
		for (i = 0; i < nxm_ctor_count; i++)
			if (nxm_ctors[i].priority == next)
				nxm_ctors[i].fn();
		done = next;
	}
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
