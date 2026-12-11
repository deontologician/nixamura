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
#include <linux/namei.h>
#include <linux/resource.h>
#include <linux/printk.h>
#include <linux/sched.h>
#include <linux/sched/signal.h>
#include <linux/sched/task.h>
#include <linux/sched/user.h>
#include <linux/syscalls.h>
#include <linux/uidgid.h>
#include <uapi/linux/mount.h>
#include <uapi/linux/wait.h>

#include "../exit.h"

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

static inline void __init nxm_mkdir(const char *path, umode_t mode)
{
	int err = init_mkdir(path, mode);

	if (err)
		panic("nixamura: mkdir %s failed (%d)", path, err);
	init_chmod(path, mode);
}

/* Limit<NAME>=: inherited by everything the service execs or forks. */
static inline void nxm_rlimit(unsigned int resource, unsigned long soft,
			      unsigned long hard)
{
	task_lock(current->group_leader);
	current->signal->rlim[resource].rlim_cur = soft;
	current->signal->rlim[resource].rlim_max = hard;
	task_unlock(current->group_leader);
}

/* WorkingDirectory= */
static inline int nxm_chdir(const char *dir)
{
	struct path path;
	int err = kern_path(dir, LOOKUP_FOLLOW | LOOKUP_DIRECTORY, &path);

	if (err)
		return err;
	set_fs_pwd(current->fs, &path);
	path_put(&path);
	return 0;
}

/*
 * Become the service's user. Called in the service's own thread before exec,
 * so the credentials apply to the new program only.
 *
 * @extra holds the user's supplementary groups. @ambient is the unit's AmbientCapabilities; @bounding its
 * CapabilityBoundingSet. A non-root service keeps exactly its ambient set
 * across exec, as it would under systemd.
 */
static inline int nxm_become(uid_t uid, gid_t gid, const gid_t *extra,
			     unsigned int nextra, u64 ambient, u64 bounding)
{
	unsigned int i;
	struct group_info *groups;
	struct cred *new;
	kuid_t kuid = make_kuid(&init_user_ns, uid);
	kgid_t kgid = make_kgid(&init_user_ns, gid);
	kernel_cap_t amb = { .val = ambient & bounding };
	struct user_struct *user;

	new = prepare_creds();
	if (!new)
		return -ENOMEM;

	groups = groups_alloc(1 + nextra);
	if (!groups)
		goto nomem;
	groups->gid[0] = kgid;
	for (i = 0; i < nextra; i++)
		groups->gid[1 + i] = make_kgid(&init_user_ns, extra[i]);
	groups_sort(groups);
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

/*
 * Block until any child exits; return its pid and wait status. PID 1 is not
 * a kernel thread proper, so this is do_wait() spelled out with the default
 * wake function.
 */
static inline pid_t nxm_reap(int *status)
{
	for (;;) {
		struct wait_opts wo = {
			.wo_type = PIDTYPE_MAX,
			.wo_flags = WEXITED | __WALL,
		};
		long pid;

		init_waitqueue_entry(&wo.child_wait, current);
		add_wait_queue(&current->signal->wait_chldexit, &wo.child_wait);
		for (;;) {
			set_current_state(TASK_INTERRUPTIBLE);
			pid = __do_wait(&wo);
			if (pid != -ERESTARTSYS)
				break;
			if (signal_pending(current))
				flush_signals(current);
			schedule();
		}
		__set_current_state(TASK_RUNNING);
		remove_wait_queue(&current->signal->wait_chldexit, &wo.child_wait);

		if (pid > 0) {
			*status = wo.wo_stat;
			return pid;
		}
		if (pid == -ECHILD) {
			/* Nothing left to supervise. */
			pr_emerg("nixamura: no services left running\n");
			schedule_timeout_uninterruptible(MAX_SCHEDULE_TIMEOUT);
		}
	}
}

/* Wait-status tests for the restart policy. */
static inline bool nxm_exited(int status, int code)
{
	return (status & 0x7f) == 0 && ((status >> 8) & 0xff) == code;
}

static inline bool nxm_signaled(int status, int sig)
{
	return (status & 0x7f) == sig;
}

/* Killed by a signal systemd counts as a clean stop. */
static inline bool nxm_clean_signal(int status)
{
	int sig = status & 0x7f;

	return sig == SIGHUP || sig == SIGINT || sig == SIGTERM || sig == SIGPIPE;
}

#endif /* _NIXAMURA_H */
