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
 * A program linked into the image (builtin.c). What is left at its path in
 * the root filesystem is NXM_STUB_MAGIC, its name and a newline.
 */
struct mm_struct;

#define NXM_STUB_MAGIC	"\177NXM:"
/* Where such a program's heap starts; it has no image of its own to follow. */
#define NXM_PROGRAM_BRK	0x10000000UL

struct nxm_program {
	const char *name;
	void (*entry)(void);
};
extern const struct nxm_program nxm_programs[];
extern const unsigned int nxm_program_count;

/* pdata.c: a private copy of linked-in programs' data for `mm`. */
int nxm_pdata_attach(struct mm_struct *mm);

#endif
