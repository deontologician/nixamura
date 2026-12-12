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

__attribute__((used)) void nxm_start_c(long *p)
{
	__libc_start_main(main, (int)p[0], (char **)(p + 1), 0, 0, 0);
}

__attribute__((naked)) void NXM_ENTRY(void)
{
	/* The callee is an operand, not text, so that renaming the module's
	 * symbols (nixamura ir-prefix) reaches it. */
	__asm__("xor %%ebp, %%ebp; mov %%rsp, %%rdi; and $-16, %%rsp; call %P0; ud2"
		: : "i"(nxm_start_c));
}
