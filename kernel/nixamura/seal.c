// SPDX-License-Identifier: GPL-2.0
/*
 * Seal the store. The image's manifest says the closure's files are read
 * only; this makes it so. Every inode under /nix, and /nix itself, is marked
 * immutable before the first service starts: the VFS then refuses to create,
 * remove, rename or write anything there, for every credential, and tmpfs
 * offers no way to clear the mark.
 */
#include <linux/cred.h>
#include <linux/dcache.h>
#include <linux/file.h>
#include <linux/fs.h>
#include <linux/fs_struct.h>
#include <linux/kernel.h>
#include <linux/namei.h>
#include <linux/nsproxy.h>
#include <linux/sched.h>
#include <linux/slab.h>
#include <linux/string.h>

#include "fixed.h"
#include "internal.h"

struct path nxm_root;
struct mnt_namespace *nxm_mnt_ns;
bool nxm_sealed;

struct nxm_names {
	struct dir_context ctx;
	char *buf;
	size_t len, cap;
	int err;
};

static bool nxm_name(struct dir_context *ctx, const char *name, int len,
		     loff_t off, u64 ino, unsigned int type)
{
	struct nxm_names *n = container_of(ctx, struct nxm_names, ctx);

	if (len <= 2 && name[0] == '.' && (len == 1 || name[1] == '.'))
		return true;
	if (n->len + len + 1 > n->cap) {
		size_t cap = max(n->cap * 2, n->len + len + 1 + 4096);
		char *buf = krealloc(n->buf, cap, GFP_KERNEL);

		if (!buf) {
			n->err = -ENOMEM;
			return false;
		}
		n->buf = buf;
		n->cap = cap;
	}
	memcpy(n->buf + n->len, name, len);
	n->buf[n->len + len] = 0;
	n->len += len + 1;
	return true;
}

static void nxm_seal_inode(struct inode *inode)
{
	spin_lock(&inode->i_lock);
	inode->i_flags |= S_IMMUTABLE;
	spin_unlock(&inode->i_lock);
}

static int nxm_seal_tree(const struct path *dir, unsigned long *count, int depth)
{
	struct nxm_names names = { .ctx.actor = nxm_name };
	struct file *file;
	int err;

	if (depth > 64)
		return -ELOOP;
	file = dentry_open(dir, O_RDONLY | O_DIRECTORY, current_cred());
	if (IS_ERR(file))
		return PTR_ERR(file);
	err = iterate_dir(file, &names.ctx);
	fput(file);
	if (!err)
		err = names.err;
	for (char *name = names.buf; !err && name < names.buf + names.len; name += strlen(name) + 1) {
		struct path child;

		err = vfs_path_lookup(dir->dentry, dir->mnt, name, 0, &child);
		if (err)
			break;
		nxm_seal_inode(d_inode(child.dentry));
		(*count)++;
		if (d_is_dir(child.dentry))
			err = nxm_seal_tree(&child, count, depth + 1);
		path_put(&child);
	}
	kfree(names.buf);
	return err;
}

void nxm_seal(void)
{
	unsigned long count = 1;
	struct path nix;
	int err;

	get_fs_root(current->fs, &nxm_root);
	nxm_mnt_ns = current->nsproxy->mnt_ns;
	err = kern_path("/nix", 0, &nix);
	if (err == -ENOENT)
		return;		/* an image without a store has nothing fixed */
	if (!err) {
		err = nxm_seal_tree(&nix, &count, 0);
		/* The directory last: until its children are done, nothing is claimed. */
		if (!err)
			nxm_seal_inode(d_inode(nix.dentry));
		path_put(&nix);
	}
	if (err) {
		pr_err("nixamura: could not seal the store (%d); no path is treated as fixed\n", err);
		return;
	}
	nxm_sealed = true;
	pr_info("nixamura: store sealed, %lu inodes immutable\n", count);
}
