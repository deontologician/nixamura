/* SPDX-License-Identifier: GPL-2.0 */
/*
 * What glibc's static start code expects the link of a program to define,
 * for an image in which that link is the kernel's. Assembled twice, into
 * the first object of the C library's machine code (NXM_FIRST) and the
 * last (NXM_LAST): the constructors of the library's own members
 * (source/unit.sh renames their .init_array to .rodata.nxm_init) lie
 * between the two, and glibc runs them itself when a program starts.
 */
#ifdef NXM_FIRST
	.text
	.globl	_init, _fini, _dl_relocate_static_pie, _start
	.type	_init, @function
	.type	_fini, @function
	.type	_dl_relocate_static_pie, @function
	/* No start files, and nothing to relocate: the kernel's link bound
	 * every address. */
	/* _start is named for its address only (the bounds of the program's
	 * text, for profiling); each program's entry is its own. */
_start:
_init:
_fini:
_dl_relocate_static_pie:
	ret
	.size	_init, . - _init
	.size	_fini, . - _fini
	.size	_dl_relocate_static_pie, . - _dl_relocate_static_pie

	/*
	 * glibc as a shared library exports this for a program that must not
	 * ask the name service cache daemon (systemd's own name lookups call
	 * it). The static library, which is what an image links, never asks
	 * that daemon and has no such function: there is nothing to disable.
	 */
	.globl	__nss_disable_nscd
	.type	__nss_disable_nscd, @function
__nss_disable_nscd:
	ret
	.size	__nss_disable_nscd, . - __nss_disable_nscd

	.section .rodata.nxm_init, "a", @progbits
	.balign	8
	.globl	__init_array_start
__init_array_start:

	.section .rodata.nxm_empty, "a", @progbits
	.balign	8
	.globl	__preinit_array_start, __preinit_array_end
	.globl	__fini_array_start, __fini_array_end, __ehdr_start
__preinit_array_start:
__preinit_array_end:
__fini_array_start:
__fini_array_end:
	/* Read only when the kernel passed no AT_PHDR, which it does. */
__ehdr_start:
	.zero	64
#endif
#ifdef NXM_LAST
	.section .rodata.nxm_init, "a", @progbits
	.globl	__init_array_end
__init_array_end:
#endif
