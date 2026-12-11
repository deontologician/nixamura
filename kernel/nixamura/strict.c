// SPDX-License-Identifier: GPL-2.0
/*
 * Where a system call lands when the closure's programs were shown not to
 * make it. The image's system call table points every such number here
 * (`nixamura syscall-table --prune`), so the handler itself, and whatever only it
 * reached, is gone from the kernel.
 *
 * Getting here means the call-site analysis was wrong about this closure.
 * That must not pass quietly: say which program and which call, and stop
 * the program.
 */
#include <linux/kernel.h>
#include <linux/ptrace.h>
#include <linux/sched.h>
#include <linux/sched/signal.h>
#include <linux/signal.h>
#include <linux/syscalls.h>

long __x64_sys_nixamura_removed(const struct pt_regs *regs);

long __x64_sys_nixamura_removed(const struct pt_regs *regs)
{
	pr_err("nixamura: unlisted system call %lu by %s[%d]; it was removed from this image\n",
	       regs->orig_ax, current->comm, task_pid_nr(current));
	force_sig(SIGSYS);
	return -ENOSYS;
}
