/* SPDX-License-Identifier: GPL-2.0 */
#ifndef _NIXAMURA_INTERNAL_H
#define _NIXAMURA_INTERNAL_H

#include <linux/path.h>

struct mnt_namespace;

/* The image's own view of the filesystem, as PID 1 had it when it sealed. */
extern struct path nxm_root;
extern struct mnt_namespace *nxm_mnt_ns;
extern bool nxm_sealed;

#endif
