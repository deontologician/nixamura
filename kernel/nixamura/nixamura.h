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
#include <linux/reboot.h>
#include <linux/termios.h>
#include <linux/fs.h>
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

#include <linux/un.h>
#include <linux/net.h>
#include <linux/file.h>
#include <linux/completion.h>
#include <linux/oom.h>
#include <net/sock.h>
#include <linux/in.h>
#include <linux/in6.h>
#include <linux/inet.h>
#include <net/net_namespace.h>
#ifdef CONFIG_NF_CONNTRACK
#include <linux/icmp.h>
#include <linux/ip.h>
#include <linux/ipv6.h>
#include <linux/netfilter.h>
#include <linux/netfilter_ipv4.h>
#include <linux/netfilter_ipv6.h>
#include <net/ip.h>
#include <net/ipv6.h>
#include <net/ndisc.h>
#include <net/netfilter/nf_conntrack.h>
#endif
#include "../exit.h"
#include "../../fs/internal.h"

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

static inline void __init nxm_symlink(const char *target, const char *path)
{
	int err = init_symlink(target, path);

	if (err)
		panic("nixamura: link %s failed (%d)", path, err);
}

/*
 * Mount a disk on a directory of the image. The filesystem's root takes the
 * owner and mode of the directory it covers, so a disk formatted by anyone
 * serves the service the directory was made for.
 */
static inline void __init nxm_volume(const char *device, const char *target,
				     const char *fstype, unsigned long flags)
{
	struct kstat covered;
	int err = init_stat(target, &covered, 0);

	if (err)
		panic("nixamura: %s is not in the image (%d)", target, err);
	err = init_mount(device, target, fstype, flags, NULL);
	if (err)
		panic("nixamura: mount %s (%s) on %s failed (%d)", device,
		      fstype, target, err);
	if (flags & MS_RDONLY)
		return;
	init_chown(target, from_kuid(&init_user_ns, covered.uid),
		   from_kgid(&init_user_ns, covered.gid), 0);
	init_chmod(target, covered.mode & 07777);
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
/*
 * RootDirectory= and bind mounts. The calling thread gets a mount namespace
 * of its own, in which nothing it mounts is seen by anyone else; the unit's
 * paths are bound under the new root; then the thread's root moves there.
 * Everything the thread execs and forks inherits both.
 */
static inline int nxm_private_mounts(void)
{
	struct path root;
	int err = ksys_unshare(CLONE_NEWNS);

	if (err)
		return err;
	err = kern_path("/", LOOKUP_FOLLOW, &root);
	if (err)
		return err;
	err = path_mount(NULL, &root, NULL, MS_REC | MS_PRIVATE, NULL);
	path_put(&root);
	return err;
}

static inline int nxm_bind(const char *source, const char *target, bool read_only)
{
	struct path path;
	int err = kern_path(target, LOOKUP_FOLLOW, &path);

	if (err)
		return err;
	err = path_mount(source, &path, NULL, MS_BIND | MS_REC, NULL);
	path_put(&path);
	if (err || !read_only)
		return err;
	/* The same name now leads to the new mount. */
	err = kern_path(target, LOOKUP_FOLLOW, &path);
	if (err)
		return err;
	err = path_mount(NULL, &path, NULL, MS_BIND | MS_REMOUNT | MS_RDONLY, NULL);
	path_put(&path);
	return err;
}

static inline int nxm_chroot(const char *dir)
{
	struct path path;
	int err = kern_path(dir, LOOKUP_FOLLOW | LOOKUP_DIRECTORY, &path);

	if (err)
		return err;
	set_fs_root(current->fs, &path);
	set_fs_pwd(current->fs, &path);
	path_put(&path);
	return 0;
}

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

/* Services read end-of-file on stdin, as under systemd. */
static inline void nxm_stdin_null(void)
{
	struct file *f = filp_open("/dev/null", O_RDONLY, 0);

	if (IS_ERR(f))
		return;
	replace_fd(0, f, 0);
	fput(f);
}

/* Condition*= checks, evaluated when the unit is about to start. */
static inline bool nxm_path_exists(const char *name)
{
	struct path path;

	if (kern_path(name, LOOKUP_FOLLOW, &path))
		return false;
	path_put(&path);
	return true;
}

static inline bool nxm_path_is_directory(const char *name)
{
	struct path path;

	if (kern_path(name, LOOKUP_FOLLOW | LOOKUP_DIRECTORY, &path))
		return false;
	path_put(&path);
	return true;
}

static inline bool nxm_file_not_empty(const char *name)
{
	struct path path;
	bool ok;

	if (kern_path(name, LOOKUP_FOLLOW, &path))
		return false;
	ok = d_is_reg(path.dentry) && i_size_read(d_inode(path.dentry)) > 0;
	path_put(&path);
	return ok;
}

/* Nice= and OOMScoreAdjust= */
static inline void nxm_nice(int nice)
{
	set_user_nice(current, nice);
}

static inline void nxm_oom_score_adj(int adj)
{
	current->signal->oom_score_adj = adj;
	current->signal->oom_score_adj_min = adj;
}

/*
 * Run-time state of one unit. Lives in kernel memory, so the service's
 * start thread and PID 1 share it directly.
 */
struct nxm_unit {
	const char *name;
	struct completion started;	/* start commands done, about to exec */
	bool failed;
	pid_t pid;
	struct socket *notify;		/* Type=notify readiness socket */
};

static inline void nxm_started(struct nxm_unit *unit, bool failed)
{
	if (failed)
		unit->failed = true;
	complete_all(&unit->started);
}

/*
 * Replace this thread's image with the service program. Returns 0 on
 * success; the thread function must then return so the thread drops into
 * user mode at the program's entry point.
 */
static inline int nxm_exec(const char *name, const char *path,
			   const char *const *argv, const char *const *envp)
{
	int err = kernel_execve(path, argv, envp);

	if (!err)
		return 0;
	pr_err("nixamura: %s: exec %s failed (%d)\n", name, path, err);
	do_exit(127 << 8);
}

/*
 * A socket unit's sockets. PID 1 opens each once, before any unit starts,
 * and keeps it for the life of the machine: connections made while the
 * service is down wait in the backlog. The service's main process gets
 * them as descriptors 3 and up, with LISTEN_FDS and LISTEN_PID set, as
 * sd_listen_fds(3) expects.
 */
#define NXM_LISTEN_ANY	0	/* a bare port: IPv6 and IPv4 where IPv6 is there */

static struct task_struct *nxm_init_task;

static inline void nxm_listen_data_ready(struct sock *sk)
{
	if (nxm_init_task)
		wake_up_process(nxm_init_task);
}

static inline void nxm_listen_open(struct file **slot, const char *unit,
				   int family, int type, const char *host,
				   unsigned int port, bool accept)
{
	struct sockaddr_storage ss = { };
	struct socket *sock = NULL;
	struct file *file;
	int len, err;

	if (family == NXM_LISTEN_ANY) {
		family = AF_INET6;
		err = sock_create(AF_INET6, type, 0, &sock);
		if (err) {
			family = AF_INET;
			err = sock_create(AF_INET, type, 0, &sock);
		}
	} else {
		err = sock_create(family, type, 0, &sock);
	}
	if (err)
		goto fail;
	if (family == AF_UNIX) {
		struct sockaddr_un *un = (struct sockaddr_un *)&ss;

		un->sun_family = AF_UNIX;
		strscpy(un->sun_path, host, sizeof(un->sun_path));
		len = sizeof(*un);
	} else if (family == AF_INET6) {
		struct sockaddr_in6 *in6 = (struct sockaddr_in6 *)&ss;

		in6->sin6_family = AF_INET6;
		in6->sin6_port = htons(port);
		if (host && !in6_pton(host, -1, (u8 *)&in6->sin6_addr, -1, NULL)) {
			err = -EINVAL;
			goto release;
		}
		len = sizeof(*in6);
	} else {
		struct sockaddr_in *in = (struct sockaddr_in *)&ss;

		in->sin_family = AF_INET;
		in->sin_port = htons(port);
		if (host && !in4_pton(host, -1, (u8 *)&in->sin_addr, -1, NULL)) {
			err = -EINVAL;
			goto release;
		}
		len = sizeof(*in);
	}
	if (family != AF_UNIX)
		sock->sk->sk_reuse = SK_CAN_REUSE;
	err = kernel_bind(sock, (struct sockaddr *)&ss, len);
	if (!err && type == SOCK_STREAM)
		err = kernel_listen(sock, SOMAXCONN);
	if (err)
		goto release;
	/* (On failure sock_alloc_file releases the socket itself.) */
	file = sock_alloc_file(sock, 0, NULL);
	if (IS_ERR(file)) {
		err = PTR_ERR(file);
		goto fail;
	}
	/* Accept=true: a connection wakes PID 1, which accepts it. */
	if (accept)
		sock->sk->sk_data_ready = nxm_listen_data_ready;
	*slot = file;
	return;
release:
	sock_release(sock);
fail:
	pr_err("nixamura: %s: cannot listen on %s port %u (%d)\n", unit,
	       host ?: "any address", port, err);
}

/*
 * Accept=true. PID 1, whenever it wakes: every connection waiting on the
 * socket becomes a thread that runs the unit with the connection as its
 * standard input and output (nxm_conn_stdio). PID 1 reaps it like any
 * other child.
 */
static inline void nxm_accept_each(struct file *listening, const char *unit,
				   int (*fn)(void *))
{
	struct socket *conn;

	if (!listening)
		return;
	while (!kernel_accept(sock_from_file(listening), &conn, O_NONBLOCK)) {
		struct file *file = sock_alloc_file(conn, 0, NULL);
		pid_t pid;

		if (IS_ERR(file))
			continue;
		pid = user_mode_thread(fn, file, SIGCHLD);
		if (pid < 0) {
			pr_err("nixamura: %s: cannot start for a connection (%d)\n", unit, pid);
			fput(file);
		}
	}
}

static inline void nxm_conn_stdio(void *conn)
{
	replace_fd(0, conn, 0);
	replace_fd(1, conn, 0);
	fput(conn);
}

/* The calling thread, about to exec the unit's main program, takes them. */
static inline int nxm_listen_pass(struct file *const *files, unsigned int n,
				  char *listen_pid, size_t size)
{
	unsigned int i;

	for (i = 0; i < n; i++) {
		int err = files[i] ? replace_fd(3 + i, files[i], 0) : -EBADF;

		if (err < 0)
			return err;
	}
	snprintf(listen_pid, size, "LISTEN_PID=%d", task_tgid_vnr(current));
	return 0;
}

#define NXM_PRIVILEGED		1	/* "+" prefix: run as root */
#define NXM_IGNORE_FAILURE	2	/* "-" prefix */
#define NXM_ARGV0		4	/* "@" prefix: argv[0] is the program, argv[1] its argv[0] */

struct nxm_cmd {
	const char *name;
	const char *const *argv;
	const char *const *envp;
	/* Applies the unit's execution context to the calling thread. */
	int (*enter)(bool privileged);
	unsigned int flags;
};

static inline int nxm_cmd_thread(void *arg)
{
	const struct nxm_cmd *cmd = arg;

	int err = cmd->enter(cmd->flags & NXM_PRIVILEGED);

	if (err) {
		pr_err("nixamura: %s: could not set up the process for %s (%d)\n",
		       cmd->name, cmd->argv[0], err);
		do_exit(126 << 8);
	}
	return nxm_exec(cmd->name, cmd->argv[0],
			cmd->argv + !!(cmd->flags & NXM_ARGV0), cmd->envp);
}

/*
 * Run one start command to completion. Returns 0 if it succeeded or its
 * failure is to be ignored.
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
	if (!status)
		return 0;
	pr_err("nixamura: %s: %s exited with status 0x%x%s\n", cmd->name,
	       cmd->argv[0], status,
	       cmd->flags & NXM_IGNORE_FAILURE ? " (ignored)" : "");
	return cmd->flags & NXM_IGNORE_FAILURE ? 0 : -EIO;
}

/* Start a unit's thread; @delay_ms is passed through to the thread. */
static inline void nxm_spawn(struct nxm_unit *unit, int (*fn)(void *),
			     unsigned long delay_ms)
{
	unit->pid = user_mode_thread(fn, (void *)delay_ms, SIGCHLD);
	if (unit->pid < 0) {
		pr_err("nixamura: %s: cannot start (%d)\n", unit->name, unit->pid);
		nxm_started(unit, true);
	}
}

/* Wait until the unit's start commands have run; false if they failed. */
static inline bool nxm_wait_started(struct nxm_unit *unit)
{
	wait_for_completion(&unit->started);
	return !unit->failed;
}

/* Wait for a oneshot unit's thread to finish. */
static inline int nxm_wait_exit(struct nxm_unit *unit)
{
	int status = 0;

	if (unit->pid < 0)
		return -1;
	if (kernel_wait(unit->pid, &status) < 0)
		status = -1;
	unit->pid = -1;
	return status;
}

static inline void nxm_kill(struct nxm_unit *unit)
{
	if (unit->pid > 0)
		kill_pid(find_vpid(unit->pid), SIGTERM, 1);
}

/*
 * Type=notify. Each notify unit has its own datagram socket, named in its
 * NOTIFY_SOCKET, so a readiness message needs no sender check.
 */

static inline void nxm_notify_data_ready(struct sock *sk)
{
	if (nxm_init_task)
		wake_up_process(nxm_init_task);
}

static inline void nxm_notify_open(struct nxm_unit *unit, const char *path)
{
	struct sockaddr_un addr = { .sun_family = AF_UNIX };
	umode_t umask = current->fs->umask;
	int err;

	strscpy(addr.sun_path, path, sizeof(addr.sun_path));
	err = sock_create_kern(&init_net, AF_UNIX, SOCK_DGRAM, 0, &unit->notify);
	if (!err) {
		current->fs->umask = 0;
		err = kernel_bind(unit->notify, (struct sockaddr *)&addr,
				  sizeof(addr));
		current->fs->umask = umask;
	}
	if (err) {
		pr_err("nixamura: %s: cannot create %s (%d)\n", unit->name, path, err);
		unit->notify = NULL;
		return;
	}
	unit->notify->sk->sk_data_ready = nxm_notify_data_ready;
}

/* Read queued messages; true if one of them announced readiness. */
static inline bool nxm_notify_drain(struct nxm_unit *unit)
{
	static char buf[4096];
	bool ready = false;

	if (!unit->notify)
		return false;
	for (;;) {
		struct msghdr msg = { .msg_flags = MSG_DONTWAIT };
		struct kvec iov = { .iov_base = buf, .iov_len = sizeof(buf) - 1 };
		int n = kernel_recvmsg(unit->notify, &msg, &iov, 1,
				       sizeof(buf) - 1, MSG_DONTWAIT);

		if (n <= 0)
			return ready;
		buf[n] = 0;
		if (!strncmp(buf, "READY=1", 7) || strstr(buf, "\nREADY=1"))
			ready = true;
	}
}

/* Non-blocking: has this unit's main process exited? */
static inline bool nxm_exited_now(struct nxm_unit *unit, int *status)
{
	struct wait_opts wo = {
		.wo_type = PIDTYPE_PID,
		.wo_pid = find_get_pid(unit->pid),
		.wo_flags = WEXITED | WNOHANG,
	};
	long pid = __do_wait(&wo);

	put_pid(wo.wo_pid);
	if (pid <= 0)
		return false;
	*status = wo.wo_stat;
	return true;
}

/*
 * Wait for a notify unit to announce readiness. Returns false, with the
 * wait status, if its main process exits first.
 */
static inline bool nxm_wait_ready(struct nxm_unit *unit, int *status)
{
	for (;;) {
		if (nxm_notify_drain(unit)) {
			pr_info("nixamura: %s ready\n", unit->name);
			return true;
		}
		if (unit->pid < 0 || nxm_exited_now(unit, status))
			return false;
		schedule_timeout_uninterruptible(msecs_to_jiffies(10));
	}
}

/* fs/internal.h: unmount by path, outside boot-time code. */
int path_umount(const struct path *path, int flags);
int path_mount(const char *dev_name, const struct path *path,
	       const char *type_page, unsigned long flags, void *data_page);

/*
 * A request to stop. Ctrl-Alt-Del, which is what Firecracker sends through
 * its keyboard controller, reaches PID 1 as SIGINT once the kernel is told
 * not to reset the machine by itself. PID 1 here is a kernel thread, which
 * takes only the signals it allows.
 */
static inline void nxm_stop_requests(void)
{
	/* The kernel's own switch for this is the sysctl; /proc is mounted. */
	struct file *file = filp_open("/proc/sys/kernel/ctrl-alt-del", O_WRONLY, 0);
	loff_t pos = 0;

	if (IS_ERR(file)) {
		/* A platform without a keyboard: nothing can ask this way. */
		if (PTR_ERR(file) != -ENOENT)
			pr_err("nixamura: ctrl-alt-del: %ld\n", PTR_ERR(file));
		return;
	}
	if (kernel_write(file, "0\n", 2, &pos) != 2)
		pr_err("nixamura: ctrl-alt-del could not be handed to PID 1\n");
	fput(file);
	allow_signal(SIGINT);
}

/* Empties the pending signals; true if a stop was among them. */
static inline bool nxm_stop_asked(void)
{
	bool asked = false;

	while (signal_pending(current)) {
		if (kernel_dequeue_signal() == SIGINT)
			asked = true;
	}
	return asked;
}

/*
 * Block until any child exits; return its pid and wait status. PID 1 is not
 * a kernel thread proper, so this is do_wait() spelled out with the default
 * wake function. @idle runs each time PID 1 wakes, to empty notify sockets.
 */
static inline pid_t nxm_reap(int *status, void (*idle)(void))
{
	nxm_init_task = current;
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
			idle();
			pid = __do_wait(&wo);
			if (pid != -ERESTARTSYS && pid != -ECHILD)
				break;
			if (signal_pending(current) && nxm_stop_asked()) {
				pid = 0;
				break;
			}
			schedule();
		}
		__set_current_state(TASK_RUNNING);
		remove_wait_queue(&current->signal->wait_chldexit, &wo.child_wait);

		if (pid > 0) {
			*status = wo.wo_stat;
			return pid;
		}
		if (pid == 0)
			return 0;
	}
}

/*
 * Reap one child, or give up at @deadline (in jiffies; 0 waits for ever).
 * Returns its pid, 0 at the deadline, -ECHILD when PID 1 has no children.
 */
static inline pid_t nxm_reap_until(unsigned long deadline)
{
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
		if (deadline && time_after_eq(jiffies, deadline)) {
			pid = 0;
			break;
		}
		if (deadline)
			schedule_timeout(deadline - jiffies);
		else
			schedule();
	}
	__set_current_state(TASK_RUNNING);
	remove_wait_queue(&current->signal->wait_chldexit, &wo.child_wait);
	return pid;
}

/* Signal a unit's main process and everything descended from it. */
static inline void nxm_signal_unit(pid_t pid, int sig)
{
	struct task_struct *main, *p;

	rcu_read_lock();
	main = find_task_by_vpid(pid);
	if (main) {
		for_each_process(p) {
			struct task_struct *up = p;

			while (up != main && up->pid > 1)
				up = rcu_dereference(up->real_parent);
			/* A kernel thread standing in for a forking unit takes no signal. */
			if (up == main && p->mm)
				send_sig(sig, p, 1);
		}
	}
	rcu_read_unlock();
}

/* Wait for the serial port to send what services last wrote (tcdrain). */
static inline void nxm_console_drain(void)
{
	struct file *f = filp_open("/dev/console", O_WRONLY | O_NOCTTY, 0);

	if (IS_ERR(f))
		return;
	flush_signals(current);
	if (f->f_op->unlocked_ioctl)
		f->f_op->unlocked_ioctl(f, TCSBRK, 1);
	fput(f);
}

struct nxm_stop {
	struct nxm_unit *unit;
	int signal;
	unsigned int timeout_ms;	/* 0: wait for ever */
};

/*
 * Stop the image: each unit in the reverse of the order they were started
 * in gets its stop signal and its time to exit, then SIGKILL. What is left
 * after the last unit is killed, the disks are written out and unmounted,
 * and the machine is reset, which is how a virtual machine monitor that
 * asked for the stop (Ctrl-Alt-Del through the keyboard controller) learns
 * that the guest is done.
 */
static inline void __noreturn nxm_stop(const struct nxm_stop *stops, unsigned int n,
				       const char *const *volumes, unsigned int nvolumes)
{
	struct task_struct *p;
	unsigned int i, j;
	pid_t dead;

	pr_info("nixamura: stopping %u units\n", n);
	for (i = n; i-- > 0;) {
		struct nxm_unit *unit = stops[i].unit;
		unsigned long deadline = stops[i].timeout_ms ?
			jiffies + msecs_to_jiffies(stops[i].timeout_ms) : 0;
		bool killed = false;

		if (unit->pid <= 0)
			continue;
		nxm_signal_unit(unit->pid, stops[i].signal);
		while (unit->pid > 0) {
			dead = nxm_reap_until(deadline);
			if (dead == -ECHILD)
				break;
			if (dead == 0) {
				if (!killed)
					pr_warn("nixamura: %s: still running after %u ms, killing it\n",
						unit->name, stops[i].timeout_ms);
				killed = true;
				nxm_signal_unit(unit->pid, SIGKILL);
				deadline = jiffies + HZ;
				continue;
			}
			for (j = 0; j < n; j++)
				if (stops[j].unit->pid == dead)
					stops[j].unit->pid = -1;
		}
		pr_info("nixamura: %s: stopped\n", unit->name);
	}

	/* Whatever the units left behind. */
	read_lock(&tasklist_lock);
	for_each_process(p)
		if (p->mm && p != current)
			send_sig(SIGKILL, p, 1);
	read_unlock(&tasklist_lock);
	for (i = 0; i < 50; i++) {
		dead = nxm_reap_until(jiffies + HZ / 10);
		if (dead == -ECHILD)
			break;
	}

	ksys_sync();
	for (i = nvolumes; i-- > 0;) {
		struct path path;
		int err = kern_path(volumes[i], LOOKUP_FOLLOW, &path);

		/*
		 * Read-only first: that writes the journal out before it
		 * returns, where an unmount by a kernel thread is finished
		 * by deferred work the reset would not wait for.
		 * path_umount() drops the path's references itself.
		 */
		if (!err) {
			err = path_mount(NULL, &path, NULL, MS_REMOUNT | MS_RDONLY, NULL);
			if (err)
				pr_err("nixamura: making %s read-only failed: %d\n", volumes[i], err);
			err = path_umount(&path, 0);
		}
		if (err)
			pr_err("nixamura: unmounting %s failed: %d\n", volumes[i], err);
	}
	pr_info("nixamura: stopped\n");
	nxm_console_drain();
	kernel_restart(NULL);
	for (;;)
		schedule();
}

/*
 * Type=forking. The unit's thread stays behind as the parent of whatever
 * the launcher leaves running: marked a subreaper before the launcher
 * starts, it inherits the daemon when the launcher exits. systemd, given no
 * PIDFile, considers such a unit alive while its control group has
 * processes; here it is alive while the thread has children. The thread
 * then exits with the last child's wait status, so PID 1 applies the
 * restart policy as it does to any other main process.
 */
static inline void nxm_subreaper(void)
{
	current->signal->is_child_subreaper = 1;
}

static inline void nxm_kill_children(void)
{
	struct task_struct *p;

	read_lock(&tasklist_lock);
	list_for_each_entry(p, &current->children, sibling)
		send_sig(SIGKILL, p, 1);
	read_unlock(&tasklist_lock);
}

static inline int nxm_supervise_forked(void)
{
	int status = 0;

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
			if (signal_pending(current)) {
				/* The unit is being stopped: take the daemon along. */
				if (fatal_signal_pending(current))
					nxm_kill_children();
				flush_signals(current);
			}
			schedule();
		}
		__set_current_state(TASK_RUNNING);
		remove_wait_queue(&current->signal->wait_chldexit, &wo.child_wait);

		if (pid <= 0)
			return status;
		status = wo.wo_stat;
	}
}

#ifdef CONFIG_NF_CONNTRACK
/*
 * networking.firewall. The generated nixamura_firewall() is the rule set;
 * these are the tests it is made of. It runs where NixOS's input chain
 * does: on packets addressed to this host, after connection tracking.
 */
extern atomic_long_t nxm_fw_accepted, nxm_fw_dropped;

static inline unsigned int nxm_fw_accept(void)
{
	atomic_long_inc(&nxm_fw_accepted);
	return NF_ACCEPT;
}

static inline unsigned int nxm_fw_drop(void)
{
	atomic_long_inc(&nxm_fw_dropped);
	return NF_DROP;
}

/* -m conntrack --ctstate ESTABLISHED,RELATED */
static inline bool nxm_fw_established(const struct sk_buff *skb)
{
	enum ip_conntrack_info ctinfo;

	if (!nf_ct_get(skb, &ctinfo))
		return false;
	return ctinfo == IP_CT_ESTABLISHED || ctinfo == IP_CT_RELATED ||
	       ctinfo == IP_CT_ESTABLISHED_REPLY || ctinfo == IP_CT_RELATED_REPLY;
}

struct nxm_fw_pkt {
	u8 proto;
	u8 icmp;		/* ICMP or ICMPv6 type */
	u16 dport;		/* TCP or UDP */
	bool link_local;	/* IPv6 destination in fe80::/10 */
};

/* False if the packet is too short to say what it is. */
static inline bool nxm_fw_parse(const struct sk_buff *skb, u8 pf, struct nxm_fw_pkt *p)
{
	unsigned int off;
	__be16 _ports[2];
	const __be16 *ports;
	const u8 *type;
	u8 _type;

	memset(p, 0, sizeof(*p));
	if (pf == NFPROTO_IPV4) {
		p->proto = ip_hdr(skb)->protocol;
		off = ip_hdrlen(skb);
		/* Connection tracking has reassembled fragments by now. */
		if (ip_is_fragment(ip_hdr(skb)))
			return false;
	} else {
#if IS_ENABLED(CONFIG_IPV6)
		const struct in6_addr *to = &ipv6_hdr(skb)->daddr;
		int proto;

		off = 0;
		proto = ipv6_find_hdr(skb, &off, -1, NULL, NULL);
		if (proto < 0)
			return false;
		p->proto = proto;
		p->link_local = to->s6_addr[0] == 0xfe && (to->s6_addr[1] & 0xc0) == 0x80;
#else
		return false;
#endif
	}
	switch (p->proto) {
	case IPPROTO_TCP:
	case IPPROTO_UDP:
		ports = skb_header_pointer(skb, off, sizeof(_ports), _ports);
		if (!ports)
			return false;
		p->dport = ntohs(ports[1]);
		break;
	case IPPROTO_ICMP:
	case IPPROTO_ICMPV6:
		type = skb_header_pointer(skb, off, sizeof(_type), &_type);
		if (!type)
			return false;
		p->icmp = *type;
		break;
	}
	return true;
}

/* Install the rule set. Without it the image would be open, so no fallback. */
static inline void nxm_firewall(nf_hookfn *rules, bool ipv6)
{
	static struct nf_hook_ops ops[] = {
		{ .pf = NFPROTO_IPV4, .hooknum = NF_INET_LOCAL_IN, .priority = NF_IP_PRI_FILTER },
		{ .pf = NFPROTO_IPV6, .hooknum = NF_INET_LOCAL_IN, .priority = NF_IP6_PRI_FILTER },
	};
	int err;

	ops[0].hook = rules;
	ops[1].hook = rules;
	err = nf_ct_netns_get(&init_net, ipv6 ? NFPROTO_INET : NFPROTO_IPV4);
	if (!err)
		err = nf_register_net_hooks(&init_net, ops, ipv6 ? 2 : 1);
	if (err)
		panic("nixamura: cannot install the firewall (%d)", err);
	pr_info("nixamura: firewall installed\n");
}
#endif /* CONFIG_NF_CONNTRACK */

/* Wait-status tests for the restart policy. */
static inline bool nxm_exited(int status, int code)
{
	return (status & 0x7f) == 0 && ((status >> 8) & 0xff) == code;
}

static inline bool nxm_signaled(int status, int sig)
{
	return (status & 0x7f) == sig;
}

static inline bool nxm_killed(int status)
{
	return (status & 0x7f) != 0;
}

/* Killed by a signal systemd counts as a clean stop. */
static inline bool nxm_clean_signal(int status)
{
	int sig = status & 0x7f;

	return sig == SIGHUP || sig == SIGINT || sig == SIGTERM || sig == SIGPIPE;
}

#endif /* _NIXAMURA_H */
