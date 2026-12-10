/* SPDX-License-Identifier: GPL-2.0 */
/*
 * nixamura: primitives for init code generated from a NixOS closure.
 *
 * The generator emits straight-line C (closure.c) that calls these helpers
 * with constant arguments. Everything here is static inline so that, once the
 * kernel is linked with LTO, each service's start-up sequence folds into a
 * short residual function: there is no unit file to parse and no init
 * process to interpret it.
 */
#ifndef _NIXAMURA_H
#define _NIXAMURA_H

#include <linux/binfmts.h>
#include <linux/capability.h>
#include <linux/cred.h>
#include <linux/delay.h>
#include <linux/fs_struct.h>
#include <linux/init.h>
#include <linux/stat.h>
#include <linux/init_syscalls.h>
#include <linux/initrd.h>
#include <linux/kernel.h>
#include <linux/printk.h>
#include <linux/sched.h>
#include <linux/sched/signal.h>
#include <linux/sched/task.h>
#include <linux/sched/user.h>
#include <linux/syscalls.h>
#include <linux/uidgid.h>
#include <uapi/linux/mount.h>
#include <uapi/linux/wait.h>

#define NXM_CAP(c) (1ULL << (c))

/* Entry point called by kernel_init() in place of exec'ing /init. */
int nixamura_main(void);

/* Mount a filesystem during boot; a failure here is a build-time bug. */
static inline void __init nxm_mount(const char *source, const char *target,
				    const char *fstype, unsigned long flags)
{
	int err = init_mount(source, target, fstype, flags, NULL);

	if (err)
		panic("nixamura: mount %s on %s failed (%d)", fstype, target,
		      err);
}

/*
 * Become the service's user. Called in the service's own thread before exec,
 * so the credentials apply to the new program only.
 *
 * @ambient is the unit's AmbientCapabilities; @bounding its
 * CapabilityBoundingSet. A non-root service keeps exactly its ambient set
 * across exec, as it would under systemd.
 */
static inline int nxm_become(uid_t uid, gid_t gid, u64 ambient, u64 bounding)
{
	struct group_info *groups;
	struct cred *new;
	kuid_t kuid = make_kuid(&init_user_ns, uid);
	kgid_t kgid = make_kgid(&init_user_ns, gid);
	kernel_cap_t amb = { .val = ambient & bounding };
	struct user_struct *user;

	new = prepare_creds();
	if (!new)
		return -ENOMEM;

	groups = groups_alloc(1);
	if (!groups)
		goto nomem;
	groups->gid[0] = kgid;
	set_groups(new, groups);
	put_group_info(groups);

	/* Account the service's processes to its own user, as setuid() does. */
	user = alloc_uid(kuid);
	if (!user)
		goto nomem;
	free_uid(new->user);
	new->user = user;

	new->gid = new->egid = new->sgid = new->fsgid = kgid;
	new->uid = new->euid = new->suid = new->fsuid = kuid;
	new->cap_bset.val = bounding;
	if (uid != 0) {
		new->cap_inheritable = amb;
		new->cap_permitted = amb;
		new->cap_effective = amb;
		new->cap_ambient = amb;
	} else {
		new->cap_permitted.val &= bounding;
		new->cap_effective.val &= bounding;
		new->cap_inheritable = amb;
		new->cap_ambient = amb;
	}
	if (set_cred_ucounts(new))
		goto nomem;
	return commit_creds(new);

nomem:
	abort_creds(new);
	return -ENOMEM;
}

/* Each service leads its own session and process group, as under systemd. */
static inline void nxm_setsid(void)
{
	ksys_setsid();
}

static inline void nxm_umask(umode_t mask)
{
	current->fs->umask = mask & 0777;
}

static inline void nxm_no_new_privs(void)
{
	task_set_no_new_privs(current);
}

/* RestartSec: the new instance sleeps in its own thread before exec. */
static inline void nxm_delay(unsigned int ms)
{
	if (ms)
		schedule_timeout_killable(msecs_to_jiffies(ms));
}

/*
 * Replace this thread's image with the service program. Returns 0 on
 * success; the thread function must then return so the thread drops into
 * user mode at the program's entry point.
 */
static inline int nxm_exec(const char *name, const char *const *argv,
			   const char *const *envp)
{
	int err = kernel_execve(argv[0], argv, envp);

	if (!err)
		return 0;
	pr_err("nixamura: %s: exec %s failed (%d)\n", name, argv[0], err);
	do_exit(127 << 8);
}

struct nxm_cmd {
	const char *name;
	const char *const *argv;
	const char *const *envp;
};

static inline int nxm_cmd_thread(void *arg)
{
	const struct nxm_cmd *cmd = arg;

	return nxm_exec(cmd->name, cmd->argv, cmd->envp);
}

/*
 * ExecStartPre: run a command to completion in the service's context.
 * Returns 0 if it exited successfully.
 */
static inline int nxm_run(const struct nxm_cmd *cmd)
{
	int status = 0;
	pid_t pid;

	pid = user_mode_thread(nxm_cmd_thread, (void *)cmd, SIGCHLD);
	if (pid < 0)
		return pid;
	if (kernel_wait(pid, &status) < 0)
		return -ECHILD;
	if (status)
		pr_err("nixamura: %s: %s exited with status 0x%x\n", cmd->name,
		       cmd->argv[0], status);
	return status ? -EIO : 0;
}

/* Start a service thread; @delay_ms is passed through to the thread. */
static inline pid_t nxm_spawn(const char *name, int (*fn)(void *),
			      unsigned long delay_ms)
{
	pid_t pid = user_mode_thread(fn, (void *)delay_ms, SIGCHLD);

	if (pid < 0)
		pr_err("nixamura: %s: cannot start (%d)\n", name, pid);
	return pid;
}

/* Block until any child exits and return its pid. */
static inline pid_t nxm_reap(void)
{
	for (;;) {
		long pid = kernel_wait4(-1, NULL, __WALL, NULL);

		if (pid > 0)
			return pid;
		if (pid == -ECHILD) {
			/* Nothing left to supervise. */
			pr_emerg("nixamura: no services left running\n");
			schedule_timeout_uninterruptible(MAX_SCHEDULE_TIMEOUT);
		} else {
			flush_signals(current);
		}
	}
}

#endif /* _NIXAMURA_H */
