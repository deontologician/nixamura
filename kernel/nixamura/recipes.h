/* SPDX-License-Identifier: GPL-2.0 */
/*
 * Level 2 recipes (recipes.c). The planner's table of which system call and
 * which kind of descriptor each one serves is in tools/src/specialize.rs;
 * the two lists must agree.
 */
#ifndef _NIXAMURA_RECIPES_H
#define _NIXAMURA_RECIPES_H

#include <linux/types.h>

struct pt_regs;

bool nxm_r_sendto_tcp4(const struct pt_regs *regs, long *ret);
bool nxm_r_recvfrom_tcp4(const struct pt_regs *regs, long *ret);
bool nxm_r_read_tcp4(const struct pt_regs *regs, long *ret);
bool nxm_r_write_tcp4(const struct pt_regs *regs, long *ret);
bool nxm_r_readv_tcp4(const struct pt_regs *regs, long *ret);
bool nxm_r_writev_tcp4(const struct pt_regs *regs, long *ret);

#endif
