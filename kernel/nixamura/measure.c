// SPDX-License-Identifier: GPL-2.0
/*
 * nixamura.measure=1 on the kernel command line: account, per specialized
 * entry, the CPU time the calling task spends between entering the entry
 * and leaving it. Time the task is blocked does not count, so a call that
 * waits (accept, epoll_wait) is charged for its work only.
 *
 * Under an emulator that advances its clock by one nanosecond per
 * instruction (QEMU with -icount shift=0), the figure is the number of
 * instructions the call executed. Booting once normally and once with
 * nixamura.inject=1, which makes every guard miss, gives the cost of each
 * kind of call with and without its specialization, through the same entry.
 *
 * The clock read itself costs a fixed amount inside the window on both
 * sides of the comparison. nixamura.report= prints the totals.
 */
#include <linux/init.h>
#include <linux/kstrtox.h>
#include <linux/nixamura.h>
#include <linux/sched.h>
#include <linux/sched/cputime.h>

#include "internal.h"

DEFINE_STATIC_KEY_FALSE(nxm_measure_key);

static bool measure_requested;

static int __init nxm_measure_param(char *arg)
{
	return kstrtobool(arg, &measure_requested) == 0;
}
__setup("nixamura.measure=", nxm_measure_param);

u64 nxm_measure_now(void)
{
	return task_sched_runtime(current);
}

static int __init nxm_measure_init(void)
{
	if (measure_requested)
		static_branch_enable(&nxm_measure_key);
	return 0;
}
late_initcall(nxm_measure_init);
