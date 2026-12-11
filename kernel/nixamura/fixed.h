/* SPDX-License-Identifier: GPL-2.0 */
/*
 * Paths whose resolution is known when the image is built.
 *
 * Everything under /nix/store is sealed at boot (seal.c): no entry can be
 * added, removed, renamed or written. A path that stays inside the store
 * therefore resolves to the same file, or fails the same way, for as long
 * as the system runs, provided the caller sees the image's own root and
 * nothing has been mounted over the path. Those two conditions are checked
 * on every use.
 */
#ifndef _NIXAMURA_FIXED_H
#define _NIXAMURA_FIXED_H

#include <linux/fs.h>
#include <linux/path.h>
#include <linux/types.h>

struct nxm_fixed {
	/* Build time. */
	const char *given;		/* the path as the program passes it */
	unsigned int given_len;
	int err;			/* nonzero: opening it fails with this */
	const unsigned char *data;	/* the file's bytes, if carried here */
	unsigned long size;

	/* Run time. */
	int state;
	unsigned int seq;		/* mount generation `where` is good for */
	struct path where;
	struct file_operations fops;	/* the file's own, with read replaced */
};

/* Mark the store immutable and remember the image's root. Called by PID 1. */
void nxm_seal(void);

/*
 * openat(2) for a fixed path. Returns false if the call cannot be answered
 * from what was fixed at build time (the caller then takes the ordinary
 * path); otherwise *ret is the system call's result.
 */
bool nxm_open_fixed(struct nxm_fixed *f, const char __user *upath, int flags, long *ret);

#endif
