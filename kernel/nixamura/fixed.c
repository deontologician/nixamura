// SPDX-License-Identifier: GPL-2.0
/*
 * Opening a path that was resolved when the image was built (see fixed.h).
 *
 * The first use of each path resolves it once, the ordinary way, and checks
 * what the build claimed: it is a regular file, it is sealed, and, if its
 * bytes are carried in the kernel, they are the file's bytes. From then on
 * an open is a string comparison, three pointer comparisons and
 * dentry_open(); no directory is walked. A read of a file whose bytes are
 * carried copies from them, not from the page cache.
 *
 * What an open here does not do that path_openat() would: check search
 * permission on the directories and read permission on the file. The build
 * refuses to fix a path unless every directory on it is searchable and the
 * file readable by everyone, and the seal keeps the modes from changing.
 */
#include <linux/cred.h>
#include <linux/dcache.h>
#include <linux/fcntl.h>
#include <linux/file.h>
#include <linux/fs.h>
#include <linux/fs_struct.h>
#include <linux/kernel.h>
#include <linux/mutex.h>
#include <linux/namei.h>
#include <linux/nsproxy.h>
#include <linux/sched.h>
#include <linux/seqlock.h>
#include <linux/slab.h>
#include <linux/uaccess.h>
#include <linux/uio.h>

#include "../../fs/mount.h"
#include "fixed.h"
#include "internal.h"

enum { NXM_NEW, NXM_LIVE, NXM_DEAD };

#define NXM_PATH_MAX 256

static DEFINE_MUTEX(nxm_fixed_mutex);

/* For the report: approximate counts, not synchronized. */
unsigned long nxm_fixed_opens, nxm_fixed_reads;

static ssize_t nxm_fixed_read_iter(struct kiocb *iocb, struct iov_iter *to)
{
	struct nxm_fixed *f = container_of(iocb->ki_filp->f_op, struct nxm_fixed, fops);
	size_t want = iov_iter_count(to), done;
	loff_t pos = iocb->ki_pos;

	if (pos < 0)
		return -EINVAL;
	if (pos >= f->size || !want)
		return 0;
	want = min_t(loff_t, want, f->size - pos);
	done = copy_to_iter(f->data + pos, want, to);
	if (!done)
		return -EFAULT;
	iocb->ki_pos = pos + done;
	nxm_fixed_reads++;
	file_accessed(iocb->ki_filp);
	return done;
}

/* Are the bytes carried in the kernel the bytes of the file? */
static bool nxm_fixed_same(struct nxm_fixed *f, struct file *file)
{
	unsigned char *buf = kmalloc(PAGE_SIZE, GFP_KERNEL);
	loff_t pos = 0;
	bool same = buf != NULL;

	while (same && pos < f->size) {
		loff_t at = pos;
		ssize_t n = kernel_read(file, buf, PAGE_SIZE, &pos);

		same = n > 0 && at + n <= f->size && !memcmp(buf, f->data + at, n);
	}
	kfree(buf);
	return same;
}

/* Resolve the path the ordinary way and compare with what the build said. */
static void nxm_fixed_resolve(struct nxm_fixed *f)
{
	unsigned int seq = read_seqbegin(&mount_lock);
	struct path found;
	int err = kern_path(f->given, LOOKUP_FOLLOW, &found);

	if (f->err) {
		if (!err)
			path_put(&found);
		if (err != f->err)
			goto dead;
		f->seq = seq;
		f->state = NXM_LIVE;
		return;
	}
	if (err)
		goto dead;
	if (f->state == NXM_LIVE) {
		/* Mounts changed since; is the answer still the same file? */
		bool same = path_equal(&found, &f->where);

		path_put(&found);
		if (!same)
			goto dead;
		f->seq = seq;
		return;
	}
	if (!d_is_reg(found.dentry) || !IS_IMMUTABLE(d_inode(found.dentry)) ||
	    (f->data && i_size_read(d_inode(found.dentry)) != f->size))
		goto put_dead;
	if (f->data) {
		struct file *file = dentry_open(&found, O_RDONLY | O_LARGEFILE, current_cred());
		bool same;

		if (IS_ERR(file))
			goto put_dead;
		same = nxm_fixed_same(f, file);
		if (same) {
			f->fops = *file->f_op;
			f->fops.read_iter = nxm_fixed_read_iter;
			f->fops.read = NULL;
		}
		fput(file);
		if (!same)
			goto put_dead;
	}
	f->where = found;	/* keeps the reference */
	f->seq = seq;
	f->state = NXM_LIVE;
	return;
put_dead:
	path_put(&found);
dead:
	pr_warn("nixamura: %s is not what the image was built to expect; using the ordinary path\n",
		f->given);
	WRITE_ONCE(f->state, NXM_DEAD);
}

bool nxm_open_fixed(struct nxm_fixed *f, const char __user *upath, int flags, long *ret)
{
	char given[NXM_PATH_MAX];
	struct fs_struct *fs = current->fs;
	struct file *file;
	int fd;

	if (nxm_injecting() || !nxm_sealed || READ_ONCE(f->state) == NXM_DEAD || f->given_len >= NXM_PATH_MAX)
		return false;
	/* The caller sees the image's root, in the image's mount namespace. */
	if (READ_ONCE(fs->root.dentry) != nxm_root.dentry || READ_ONCE(fs->root.mnt) != nxm_root.mnt ||
	    current->nsproxy->mnt_ns != nxm_mnt_ns)
		return false;
	if (strncpy_from_user(given, upath, f->given_len + 1) != f->given_len ||
	    memcmp(given, f->given, f->given_len))
		return false;
	if (READ_ONCE(f->state) != NXM_LIVE || read_seqbegin(&mount_lock) != READ_ONCE(f->seq)) {
		mutex_lock(&nxm_fixed_mutex);
		if (f->state != NXM_DEAD &&
		    (f->state != NXM_LIVE || read_seqbegin(&mount_lock) != f->seq))
			nxm_fixed_resolve(f);
		mutex_unlock(&nxm_fixed_mutex);
		if (READ_ONCE(f->state) != NXM_LIVE)
			return false;
	}
	nxm_fixed_opens++;
	if (f->err) {
		*ret = f->err;
		return true;
	}
	fd = get_unused_fd_flags(flags);
	if (fd < 0) {
		*ret = fd;
		return true;
	}
	file = dentry_open(&f->where, (flags & ~O_CLOEXEC) | O_LARGEFILE, current_cred());
	if (IS_ERR(file)) {
		put_unused_fd(fd);
		*ret = PTR_ERR(file);
		return true;
	}
	if (f->data)
		file->f_op = &f->fops;
	fd_install(fd, file);
	*ret = fd;
	return true;
}
