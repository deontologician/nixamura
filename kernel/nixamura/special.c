// SPDX-License-Identifier: GPL-2.0
/*
 * What the system call entry's dispatch of call-site-specialized entries
 * (patch 0003) refers to, with no entries: the calls of programs linked
 * into the image are specialized in their own code (direct.c, sites.h),
 * and no program is rewritten to use numbered entries. The table is empty
 * and constant, so the link drops the dispatch.
 */
#include <linux/errno.h>
#include <linux/jump_label.h>
#include <linux/nixamura.h>
#include <linux/ptrace.h>

const unsigned int nxm_sc_count = 0;
const unsigned short nxm_sc_generic[] = {0};

long nxm_sc_call(const struct pt_regs *regs, unsigned int which)
{
	return -ENOSYS;
}

/* Never switched on. */
DEFINE_STATIC_KEY_FALSE(nxm_trace_key);

void nxm_trace(const struct pt_regs *regs, int nr, int special)
{
}
