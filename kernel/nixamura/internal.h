/* SPDX-License-Identifier: GPL-2.0 */
#ifndef _NIXAMURA_INTERNAL_H
#define _NIXAMURA_INTERNAL_H

#include <linux/jump_label.h>
#include <linux/path.h>

struct mnt_namespace;

/* The image's own view of the filesystem, as PID 1 had it when it sealed. */
extern struct path nxm_root;
extern struct mnt_namespace *nxm_mnt_ns;
extern bool nxm_sealed;

/*
 * Guard injection (nixamura.inject=1): every guard that selects specialized
 * code reports a miss, so the whole image runs on its fallback paths. A test
 * boots the image this way and expects the same answers.
 */
DECLARE_STATIC_KEY_FALSE(nxm_inject_key);
#define nxm_injecting() static_branch_unlikely(&nxm_inject_key)

/* Per-entry cost accounting (nixamura.measure=1); see measure.c. */
DECLARE_STATIC_KEY_FALSE(nxm_measure_key);
#define nxm_measuring() static_branch_unlikely(&nxm_measure_key)
u64 nxm_measure_now(void);

#endif
