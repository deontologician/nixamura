// SPDX-License-Identifier: GPL-2.0
/*
 * The snapshot boot (nixamura.snapshot=<seconds>).
 *
 * Level 2 specializes a system call to the kind of object its descriptor
 * names: a TCP socket, a pipe, an epoll instance. That is not in any binary;
 * it is known only once the system runs. So the build boots the level-1
 * image with this switched on, and the image writes down, for every system
 * call it serves, where the call came from and what its first argument named
 * if that was a descriptor. The build reads the result off the console.
 *
 * A call is identified by its specialized entry if it has one, and otherwise
 * by the file and offset of the instruction that made it. Kernel objects are
 * printed as offsets from _stext; the build has the image's System.map.
 *
 * Nothing here runs in an image booted without the parameter: the hook in
 * do_syscall_64() is behind a static key.
 */
#include <linux/file.h>
#include <linux/fs.h>
#include <linux/init.h>
#include <linux/jump_label.h>
#include <linux/kernel.h>
#include <linux/mm.h>
#include <linux/net.h>
#include <linux/nixamura.h>
#include <linux/ptrace.h>
#include <linux/slab.h>
#include <linux/spinlock.h>
#include <linux/workqueue.h>
#include <asm/sections.h>
#include <net/sock.h>

#include "internal.h"

DEFINE_STATIC_KEY_FALSE(nxm_trace_key);
DEFINE_STATIC_KEY_FALSE(nxm_inject_key);

#define NXM_TRACE_SLOTS 4096

struct nxm_seen {
	int special;			/* entry index + 1, or 0 */
	int nr;
	struct file *object;		/* the mapped file the call came from */
	unsigned long offset;		/* of the syscall instruction in it */
	const void *fop, *ops, *prot;	/* what the first argument named */
	unsigned long count;
};

static struct nxm_seen *nxm_seen;
static unsigned int nxm_seen_count, nxm_seen_lost;
static DEFINE_SPINLOCK(nxm_seen_lock);
static unsigned int nxm_snapshot_secs;
static struct delayed_work nxm_snapshot_work;

void nxm_trace(const struct pt_regs *regs, int nr, int special)
{
	struct nxm_seen key = { .nr = nr };
	unsigned long flags;
	unsigned int i;

	if (!nxm_seen)
		return;
	if (special >= 0)
		key.special = special + 1;
	{
		CLASS(fd_raw, f)((unsigned int)regs->di);

		if (regs->di <= INT_MAX && !fd_empty(f)) {
			struct socket *sock = sock_from_file(fd_file(f));

			key.fop = fd_file(f)->f_op;
			if (sock) {
				key.ops = READ_ONCE(sock->ops);
				if (sock->sk)
					key.prot = READ_ONCE(sock->sk->sk_prot);
			}
		}
	}
	if (!key.special && current->mm) {
		unsigned long ip = regs->ip - 2;
		struct vm_area_struct *vma;

		mmap_read_lock(current->mm);
		vma = vma_lookup(current->mm, ip);
		if (vma && vma->vm_file) {
			key.object = vma->vm_file;
			key.offset = (vma->vm_pgoff << PAGE_SHIFT) + ip - vma->vm_start;
		}
		mmap_read_unlock(current->mm);
	}

	spin_lock_irqsave(&nxm_seen_lock, flags);
	for (i = 0; i < nxm_seen_count; i++) {
		struct nxm_seen *s = &nxm_seen[i];

		if (s->special == key.special && s->nr == key.nr &&
		    (key.object ? s->object && file_inode(s->object) == file_inode(key.object) : !s->object) &&
		    s->offset == key.offset &&
		    s->fop == key.fop && s->ops == key.ops && s->prot == key.prot) {
			s->count++;
			goto out;
		}
	}
	if (nxm_seen_count == NXM_TRACE_SLOTS) {
		nxm_seen_lost++;
		goto out;
	}
	if (key.object)
		get_file(key.object);	/* kept for the life of the snapshot boot */
	key.count = 1;
	nxm_seen[nxm_seen_count++] = key;
out:
	spin_unlock_irqrestore(&nxm_seen_lock, flags);
}

static long nxm_rel(const void *p)
{
	return p ? (long)((unsigned long)p - (unsigned long)_stext) : 0;
}

static void nxm_snapshot(struct work_struct *work)
{
	static unsigned int round;
	char *buf = kmalloc(PATH_MAX, GFP_KERNEL);
	unsigned int i, count;

	if (!buf)
		return;
	count = READ_ONCE(nxm_seen_count);
	pr_info("nixamura-snapshot: begin %u\n", ++round);
	for (i = 0; i < count; i++) {
		struct nxm_seen s;
		unsigned long flags;
		const char *path = "-";

		spin_lock_irqsave(&nxm_seen_lock, flags);
		s = nxm_seen[i];
		spin_unlock_irqrestore(&nxm_seen_lock, flags);
		if (s.object) {
			path = file_path(s.object, buf, PATH_MAX);
			if (IS_ERR(path))
				path = "?";
		}
		pr_info("nixamura-snapshot: %d %d %s %lx %lx %lx %lx %lu\n",
			s.special - 1, s.nr, path, s.offset,
			nxm_rel(s.fop), nxm_rel(s.ops), nxm_rel(s.prot), s.count);
	}
	pr_info("nixamura-snapshot: end %u (%u records, %u lost)\n", round, count, nxm_seen_lost);
	kfree(buf);
	schedule_delayed_work(&nxm_snapshot_work, nxm_snapshot_secs * HZ);
}

static int __init nxm_snapshot_param(char *arg)
{
	return kstrtouint(arg, 0, &nxm_snapshot_secs) == 0;
}
__setup("nixamura.snapshot=", nxm_snapshot_param);

static bool nxm_inject_wanted;

static int __init nxm_inject_param(char *arg)
{
	return kstrtobool(arg, &nxm_inject_wanted) == 0;
}
__setup("nixamura.inject=", nxm_inject_param);

static int __init nxm_trace_init(void)
{
	if (nxm_inject_wanted) {
		static_branch_enable(&nxm_inject_key);
		pr_info("nixamura: guard injection on: every specialization guard reports a miss\n");
	}
	if (!nxm_snapshot_secs)
		return 0;
	nxm_seen = kvcalloc(NXM_TRACE_SLOTS, sizeof(*nxm_seen), GFP_KERNEL);
	if (!nxm_seen)
		return -ENOMEM;
	INIT_DELAYED_WORK(&nxm_snapshot_work, nxm_snapshot);
	schedule_delayed_work(&nxm_snapshot_work, nxm_snapshot_secs * HZ);
	static_branch_enable(&nxm_trace_key);
	pr_info("nixamura: snapshot boot: recording system calls, written out every %u s\n",
		nxm_snapshot_secs);
	return 0;
}
late_initcall(nxm_trace_init);
