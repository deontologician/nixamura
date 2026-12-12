// SPDX-License-Identifier: GPL-2.0
/*
 * System calls as function calls, for programs linked into this image.
 *
 * A program built to bitcode and linked with the kernel (see builtin.c)
 * reaches the kernel through nxm_sys(). It is always inlined into the
 * program, where the call number is nearly always a constant, so what is
 * left at the call site is: move to the task's kernel stack, mark this CPU
 * as running kernel code, call that one handler, clear the mark, move back,
 * look for work that must happen before the program goes on. Where the
 * number is not a constant the handler comes out of a table.
 *
 * The kernel stack is needed because kernel code that sleeps leaves entries
 * on its stack that other tasks and interrupt handlers follow, and a
 * program's stack is mapped in its own address space only.
 *
 * Nothing here saves the program's registers. Whatever needs them goes the
 * long way, through the `syscall` instruction, which builds a real frame:
 *   - calls whose handler reads or replaces the caller's registers
 *     (nxm_needs_frame);
 *   - calls made while entry work is pending (seccomp, tracing);
 *   - the work before the program runs again (signals, rescheduling, a
 *     restart). nxm_work() brings the call's number, arguments and result
 *     to do_syscall_64() as NXM_SYS_WORK, which presents them to the
 *     ordinary exit path as the call that just finished.
 */
#include <linux/entry-common.h>
#include <linux/errno.h>
#include <linux/nixamura.h>
#include <linux/percpu.h>
#include <linux/ptrace.h>
#include <linux/sched.h>
#include <linux/syscalls.h>
#include <linux/thread_info.h>
#include <asm/processor.h>
#include <asm/unistd.h>

DECLARE_PER_CPU(u8, nxm_kmode);

#define __SYSCALL_NORETURN __SYSCALL
#define __SYSCALL(nr, sym) extern long __x64_##sym(const struct pt_regs *);
#include <asm/syscalls_64.h>
#undef __SYSCALL

/*
 * The handler of each call, inlined where this is used: into the entries
 * of call sites that pass constants (sites.h), which hand it a frame with
 * those constants in place for the compiler to follow into the handler.
 */
#define __SYSCALL(nr, sym)							\
	static __always_inline long nxm_h_##nr(const struct pt_regs *r)	\
	{									\
		[[clang::always_inline]] return __x64_##sym(r);			\
	}
#include <asm/syscalls_64.h>
#undef __SYSCALL

/* One entry per system call, taking its arguments as a C function does. */
#define __SYSCALL(nr, sym)							\
	static long nxm_e_##nr(long a1, long a2, long a3, long a4, long a5,	\
			       long a6)						\
	{									\
		struct pt_regs r = {						\
			.di = a1, .si = a2, .dx = a3, .r10 = a4, .r8 = a5,	\
			.r9 = a6, .orig_ax = nr, .ax = -ENOSYS,			\
		};								\
		return __x64_##sym(&r);						\
	}
#include <asm/syscalls_64.h>
#undef __SYSCALL

typedef long (*nxm_entry_t)(long, long, long, long, long, long);

/* Calls whose handler reads or replaces the caller's saved registers. */
static __always_inline bool nxm_needs_frame(long n)
{
	switch (n) {
	case __NR_clone:
	case __NR_clone3:
	case __NR_fork:
	case __NR_vfork:
	case __NR_execve:
	case __NR_execveat:
	case __NR_exit:
	case __NR_exit_group:
	case __NR_rt_sigreturn:
	case __NR_sigaltstack:
	case __NR_arch_prctl:
	case __NR_iopl:
	case __NR_ptrace:
	case __NR_restart_syscall:
		return true;
	}
	return false;
}

static __always_inline long nxm_trap(long n, long a1, long a2, long a3, long a4,
				     long a5, long a6)
{
	register long r10 asm("r10") = a4;
	register long r8 asm("r8") = a5;
	register long r9 asm("r9") = a6;
	long ret;

	asm volatile("syscall"
		     : "=a" (ret)
		     : "a" (n), "D" (a1), "S" (a2), "d" (a3), "r" (r10), "r" (r8), "r" (r9)
		     : "rcx", "r11", "memory");
	return ret;
}

/*
 * A direct call returned and something must happen before the program goes
 * on: a signal, a reschedule, a restart of the call.
 */
noinline long nxm_work(long n, long a1, long a2, long a3, long a4, long a5,
		       long a6, long ret)
{
	register long r10 asm("r10") = a4;
	register long r8 asm("r8") = a5;
	register long r9 asm("r9") = a6;
	register long r12 asm("r12") = n;
	register long r13 asm("r13") = ret;
	long out;

	asm volatile("syscall"
		     : "=a" (out)
		     : "a" ((long)NXM_SYS_WORK), "D" (a1), "S" (a2), "d" (a3),
		       "r" (r10), "r" (r8), "r" (r9), "r" (r12), "r" (r13)
		     : "rcx", "r11", "memory");
	return out;
}

static __always_inline bool nxm_is_restart(long ret)
{
	return ret == -ERESTARTSYS || ret == -ERESTARTNOINTR ||
	       ret == -ERESTARTNOHAND || ret == -ERESTART_RESTARTBLOCK;
}

/* Call `entry`, the kernel's side of call `n`, on the kernel stack. */
static __always_inline long nxm_direct(long n, nxm_entry_t entry, long a1,
				       long a2, long a3, long a4, long a5,
				       long a6)
{
	unsigned long top;
	long ret;

	if (unlikely(READ_ONCE(current_thread_info()->syscall_work)))
		return nxm_trap(n, a1, a2, a3, a4, a5, a6);
	top = current_top_of_stack();
	{
		long d1 = a1, d2 = a2, d3 = a3, d4 = a4;
		register long d5 asm("r8") = a5;
		register long d6 asm("r9") = a6;

		/*
		 * The CPU is marked as in the kernel only while the stack
		 * pointer is on the kernel stack. A fault taken with the mark
		 * set has its frame moved back onto the interrupted stack;
		 * the program's stack may be unmapped below the stack pointer
		 * or still shared after a fork, and must not be that stack.
		 * In the two instructions around the mark where the kernel
		 * stack is in use but the mark is clear, nothing is on that
		 * stack, so an interrupt building its frame at its top, as
		 * for any interrupt of a program, overwrites nothing.
		 */
		asm volatile("movq %%rsp, %%rbx\n\t"
			     "movq %[top], %%rsp\n\t"
			     "movb $1, " __percpu_arg([kmode]) "\n\t"
			     "call *%[entry]\n\t"
			     "movb $0, " __percpu_arg([kmode]) "\n\t"
			     "movq %%rbx, %%rsp"
			     : "=a" (ret), "+D" (d1), "+S" (d2), "+d" (d3),
			       "+c" (d4), "+r" (d5), "+r" (d6)
			     : [top] "r" (top), [entry] "r" (entry),
			       [kmode] "m" (__my_cpu_var(nxm_kmode))
			     : "rbx", "r10", "r11", "memory", "cc");
	}
	/*
	 * Work that came due during the call. Anything that comes due from
	 * here on arrives by an interrupt of program code, whose own way out
	 * handles it.
	 */
	if (unlikely((read_thread_flags() & (EXIT_TO_USER_MODE_WORK | _TIF_NEED_FPU_LOAD)) ||
		     nxm_is_restart(ret)))
		return nxm_work(n, a1, a2, a3, a4, a5, a6, ret);
	return ret;
}

__visible __attribute__((always_inline))
long nxm_sys(long n, long a1, long a2, long a3, long a4, long a5, long a6)
{
	nxm_entry_t entry;

	/*
	 * No __builtin_constant_p(n) here: this file is compiled before the
	 * link inlines it into a caller, and the answer would be fixed at
	 * "no". A switch folds whenever the caller's number turns out to be
	 * constant, and is a table lookup where it does not.
	 */
	if (nxm_needs_frame(n))
		return nxm_trap(n, a1, a2, a3, a4, a5, a6);

	switch (n) {
#define __SYSCALL(nr, sym) case nr: entry = nxm_e_##nr; break;
#include <asm/syscalls_64.h>
#undef __SYSCALL
	default:
		return -ENOSYS;
	}
	return nxm_direct(n, entry, a1, a2, a3, a4, a5, a6);
}

/*
 * A call site that passes constants has an entry of its own (sites.h, from
 * `nixamura programs`), which comes here with the function that runs the
 * handler with those constants.
 */
static __always_inline long nxm_site(long n, nxm_entry_t entry, long a1,
				     long a2, long a3, long a4, long a5,
				     long a6)
{
	if (nxm_needs_frame(n))
		return nxm_trap(n, a1, a2, a3, a4, a5, a6);
	return nxm_direct(n, entry, a1, a2, a3, a4, a5, a6);
}

#include "sites.h"
