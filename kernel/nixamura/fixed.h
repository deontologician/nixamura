/* SPDX-License-Identifier: GPL-2.0 */
/*
 * Everything under /nix/store is sealed at boot (seal.c): no entry can be
 * added, removed, renamed or written.
 */
#ifndef _NIXAMURA_FIXED_H
#define _NIXAMURA_FIXED_H

/* Mark the store immutable and remember the image's root. Called by PID 1. */
void nxm_seal(void);

#endif
