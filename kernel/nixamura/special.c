// SPDX-License-Identifier: GPL-2.0
/*
 * Call-site-specialized system call entries. This file is the empty table
 * the shared kernel tree is built with; `nixamura specialize` generates the
 * real one for each closure and the image build puts it here.
 */
#include <linux/errno.h>
#include <linux/nixamura.h>
#include <linux/ptrace.h>

const unsigned int nxm_sc_count = 0;
const unsigned short nxm_sc_generic[] = {0};
unsigned long nxm_sc_hits[1];
unsigned long nxm_sc_misses[1];
unsigned long nxm_kind_hits[1];
unsigned long nxm_kind_misses[1];
unsigned long nxm_sc_cost[1];
unsigned long nxm_sc_timed[1];
const char *const nxm_sc_names[] = {
	""
};

long nxm_sc_call(const struct pt_regs *regs, unsigned int which)
{
	return -ENOSYS;
}
