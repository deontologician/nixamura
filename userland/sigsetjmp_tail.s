/* musl's sigsetjmp, which stays assembly, finishes in this routine. As C it
 * would sit inside each program's private module, out of reach of the
 * shared native object, so it is assembly too: save or restore the signal
 * mask kept after the jump buffer, and return `ret`. */
	.text
	.global __sigsetjmp_tail
	.hidden __sigsetjmp_tail
	.type __sigsetjmp_tail,@function
__sigsetjmp_tail:
	mov %esi, %eax			/* ret */
	push %rax
	lea 72(%rdi), %rcx		/* jb->__ss */
	xor %esi, %esi
	xor %edx, %edx
	test %eax, %eax
	jz 1f
	mov %rcx, %rsi			/* after longjmp: restore the mask */
	jmp 2f
1:	mov %rcx, %rdx			/* first return: save it */
2:	mov $2, %edi			/* SIG_SETMASK */
	mov $8, %r10d			/* _NSIG / 8 */
	mov $14, %eax			/* rt_sigprocmask */
	syscall
	pop %rax
	ret
	.size __sigsetjmp_tail, . - __sigsetjmp_tail
