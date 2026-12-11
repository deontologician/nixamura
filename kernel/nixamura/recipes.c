// SPDX-License-Identifier: GPL-2.0
/*
 * Level 2 recipes: a system call specialized to the kind of object its
 * descriptor names.
 *
 * The ordinary path finds out what a descriptor is one indirection at a
 * time: the file's operations, then the socket's, then the protocol's. A
 * recipe is the same path written for one answer to all three, so every
 * call in it is direct and the compiler can inline across what used to be
 * table lookups. The snapshot boot (trace.c) says which call sites saw
 * which kind; the planner attaches a recipe to a site only for a kind seen
 * there.
 *
 * The snapshot is evidence, not proof, so each recipe begins with a guard:
 * it looks at the descriptor it was actually given and compares the three
 * pointers. If they are not the ones the recipe was written for it returns
 * false and has done nothing; the caller then takes the ordinary handler.
 * A hit must be indistinguishable from the ordinary handler, so the body
 * of each recipe follows the function it replaces line for line, named in
 * the comment above it; when that function changes in a new kernel release
 * the recipe has to be changed with it.
 *
 * Anything unusual that a recipe notices before it has done anything (a
 * zero length, a bad pointer, a file opened one way only) is also answered
 * with false, so the ordinary handler produces the result.
 *
 * Each recipe has the same shape: bool recipe(regs, &ret).
 */
#include <linux/file.h>
#include <linux/fs.h>
#include <linux/net.h>
#include <linux/ptrace.h>
#include <linux/fsnotify.h>
#include <linux/sched/xacct.h>
#include <linux/security.h>
#include <linux/slab.h>
#include <linux/socket.h>
#include <linux/uio.h>
#include <net/inet_common.h>
#include <net/rps.h>
#include <net/sock.h>
#include <net/tcp.h>
#include <trace/events/sock.h>

#include "internal.h"
#include "recipes.h"

/* The guard for "a TCP socket over IPv4". */
static __always_inline struct sock *nxm_tcp4(struct file *file, struct socket **sockp)
{
	struct socket *sock = sock_from_file(file);
	struct sock *sk;

	if (!sock || READ_ONCE(sock->ops) != &inet_stream_ops)
		return NULL;
	sk = sock->sk;
	if (!sk || READ_ONCE(sk->sk_prot) != &tcp_prot)
		return NULL;
	*sockp = sock;
	return sk;
}

/*
 * sendto: __sys_sendto() -> __sock_sendmsg() -> sock_sendmsg_nosec()
 *         -> inet_sendmsg() -> tcp_sendmsg()
 */
bool nxm_r_sendto_tcp4(const struct pt_regs *regs, long *ret)
{
	int fd = regs->di;
	void __user *buff = (void __user *)regs->si;
	size_t len = regs->dx;
	unsigned int flags = regs->r10;
	struct sockaddr __user *addr = (struct sockaddr __user *)regs->r8;
	int addr_len = regs->r9;
	struct sockaddr_storage address;
	struct socket *sock;
	struct msghdr msg;
	struct sock *sk;
	int err;

	if (nxm_injecting())
		return false;
	CLASS(fd, f)(fd);
	if (fd_empty(f))
		return false;
	sk = nxm_tcp4(fd_file(f), &sock);
	if (!sk)
		return false;

	*ret = import_ubuf(ITER_SOURCE, buff, len, &msg.msg_iter);
	if (unlikely(*ret))
		return true;
	msg.msg_name = NULL;
	msg.msg_control = NULL;
	msg.msg_controllen = 0;
	msg.msg_namelen = 0;
	msg.msg_ubuf = NULL;
	if (addr) {
		*ret = move_addr_to_kernel(addr, addr_len, &address);
		if (*ret < 0)
			return true;
		msg.msg_name = (struct sockaddr *)&address;
		msg.msg_namelen = addr_len;
	}
	flags &= ~MSG_INTERNAL_SENDMSG_FLAGS;
	if (sock->file->f_flags & O_NONBLOCK)
		flags |= MSG_DONTWAIT;
	msg.msg_flags = flags;

	err = security_socket_sendmsg(sock, &msg, msg_data_left(&msg));
	if (!err) {
		if (unlikely(inet_send_prepare(sk)))
			err = -EAGAIN;
		else
			err = tcp_sendmsg(sk, &msg, msg_data_left(&msg));
		trace_sock_send_length(sk, err, 0);
	}
	*ret = err;
	return true;
}

/*
 * recvfrom: __sys_recvfrom() -> sock_recvmsg() -> sock_recvmsg_nosec()
 *           -> inet_recvmsg() -> tcp_recvmsg()
 */
bool nxm_r_recvfrom_tcp4(const struct pt_regs *regs, long *ret)
{
	int fd = regs->di;
	void __user *ubuf = (void __user *)regs->si;
	size_t size = regs->dx;
	unsigned int flags = regs->r10;
	struct sockaddr __user *addr = (struct sockaddr __user *)regs->r8;
	struct msghdr msg = { .msg_name = NULL };
	struct socket *sock;
	struct sock *sk;
	int err;

	/* A TCP receive that asks for the peer's address: not worth a recipe. */
	if (nxm_injecting() || addr)
		return false;
	CLASS(fd, f)(fd);
	if (fd_empty(f))
		return false;
	sk = nxm_tcp4(fd_file(f), &sock);
	if (!sk)
		return false;

	*ret = import_ubuf(ITER_DEST, ubuf, size, &msg.msg_iter);
	if (unlikely(*ret))
		return true;
	if (sock->file->f_flags & O_NONBLOCK)
		flags |= MSG_DONTWAIT;

	err = security_socket_recvmsg(sock, &msg, msg_data_left(&msg), flags);
	if (!err) {
		int got = 0;

		if (likely(!(flags & MSG_ERRQUEUE)))
			sock_rps_record_flow(sk);
		err = tcp_recvmsg(sk, &msg, msg_data_left(&msg), flags, &got);
		if (err >= 0)
			msg.msg_namelen = got;
		trace_sock_recv_length(sk, err, flags);
	}
	*ret = err;
	return true;
}

/*
 * The four recipes below are read, write, readv and writev on the same
 * kind of socket. They share the two ends of the path:
 *
 *   receive: sock_read_iter() -> sock_recvmsg() -> sock_recvmsg_nosec()
 *            -> inet_recvmsg() -> tcp_recvmsg()
 *   send:    sock_write_iter() -> __sock_sendmsg() -> sock_sendmsg_nosec()
 *            -> inet_sendmsg() -> tcp_sendmsg()
 *
 * The caller has set msg->msg_iter. A socket file is a stream, so there is
 * no position: ki_pos is 0 and sock_*_iter()'s -ESPIPE cannot happen.
 */
static __always_inline ssize_t nxm_tcp4_read_iter(struct file *file, struct socket *sock, struct sock *sk,
						  struct kiocb *iocb, struct msghdr *msg)
{
	int flags = 0;
	int err;

	msg->msg_iocb = iocb;
	if (file->f_flags & O_NONBLOCK || (iocb->ki_flags & IOCB_NOWAIT))
		flags = MSG_DONTWAIT;
	msg->msg_flags = flags;

	err = security_socket_recvmsg(sock, msg, msg_data_left(msg), flags);
	if (!err) {
		int got = 0;

		if (likely(!(flags & MSG_ERRQUEUE)))
			sock_rps_record_flow(sk);
		err = tcp_recvmsg(sk, msg, msg_data_left(msg), flags, &got);
		if (err >= 0)
			msg->msg_namelen = got;
		trace_sock_recv_length(sk, err, flags);
	}
	return err;
}

static __always_inline ssize_t nxm_tcp4_write_iter(struct file *file, struct socket *sock, struct sock *sk,
						   struct kiocb *iocb, struct msghdr *msg)
{
	int err;

	msg->msg_iocb = iocb;
	if (file->f_flags & O_NONBLOCK || (iocb->ki_flags & IOCB_NOWAIT))
		msg->msg_flags = MSG_DONTWAIT;
	/* A TCP socket is SOCK_STREAM, so no MSG_EOR. */
	if (iocb->ki_flags & IOCB_NOSIGNAL)
		msg->msg_flags |= MSG_NOSIGNAL;

	err = security_socket_sendmsg(sock, msg, msg_data_left(msg));
	if (!err) {
		if (unlikely(inet_send_prepare(sk)))
			err = -EAGAIN;
		else
			err = tcp_sendmsg(sk, msg, msg_data_left(msg));
		trace_sock_send_length(sk, err, 0);
	}
	return err;
}

/* What every one of the four asks of the file before it starts. */
static __always_inline bool nxm_stream_file(struct file *file, fmode_t want)
{
	return (file->f_mode & (want | FMODE_STREAM | FMODE_ATOMIC_POS)) == (want | FMODE_STREAM);
}

/* read: ksys_read() -> vfs_read() -> new_sync_read() -> receive */
bool nxm_r_read_tcp4(const struct pt_regs *regs, long *ret)
{
	int fd = regs->di;
	char __user *buf = (char __user *)regs->si;
	size_t count = regs->dx;
	struct msghdr msg = { .msg_name = NULL };
	struct socket *sock;
	struct kiocb kiocb;
	struct file *file;
	struct sock *sk;
	ssize_t res;

	if (nxm_injecting() || !count || (ssize_t)count < 0)
		return false;
	CLASS(fd, f)(fd);
	if (fd_empty(f))
		return false;
	file = fd_file(f);
	sk = nxm_tcp4(file, &sock);
	if (!sk || !nxm_stream_file(file, FMODE_READ | FMODE_CAN_READ) || unlikely(!access_ok(buf, count)))
		return false;

	res = rw_verify_area(READ, file, NULL, count);
	if (res) {
		*ret = res;
		return true;
	}
	if (count > MAX_RW_COUNT)
		count = MAX_RW_COUNT;
	init_sync_kiocb(&kiocb, file);
	kiocb.ki_pos = 0;
	iov_iter_ubuf(&msg.msg_iter, ITER_DEST, buf, count);
	res = nxm_tcp4_read_iter(file, sock, sk, &kiocb, &msg);
	if (res > 0) {
		fsnotify_access(file);
		add_rchar(current, res);
	}
	inc_syscr(current);
	*ret = res;
	return true;
}

/*
 * write: ksys_write() -> vfs_write() -> new_sync_write() -> send
 * file_start_write() and file_end_write() do nothing for a file that is
 * not a regular file.
 */
bool nxm_r_write_tcp4(const struct pt_regs *regs, long *ret)
{
	int fd = regs->di;
	const char __user *buf = (const char __user *)regs->si;
	size_t count = regs->dx;
	struct msghdr msg = { .msg_name = NULL };
	struct socket *sock;
	struct kiocb kiocb;
	struct file *file;
	struct sock *sk;
	ssize_t res;

	if (nxm_injecting() || (ssize_t)count < 0)
		return false;
	CLASS(fd, f)(fd);
	if (fd_empty(f))
		return false;
	file = fd_file(f);
	sk = nxm_tcp4(file, &sock);
	if (!sk || !nxm_stream_file(file, FMODE_WRITE | FMODE_CAN_WRITE) || unlikely(!access_ok(buf, count)))
		return false;

	res = rw_verify_area(WRITE, file, NULL, count);
	if (res) {
		*ret = res;
		return true;
	}
	if (count > MAX_RW_COUNT)
		count = MAX_RW_COUNT;
	init_sync_kiocb(&kiocb, file);
	kiocb.ki_pos = 0;
	iov_iter_ubuf(&msg.msg_iter, ITER_SOURCE, (void __user *)buf, count);
	res = nxm_tcp4_write_iter(file, sock, sk, &kiocb, &msg);
	if (res > 0) {
		fsnotify_modify(file);
		add_wchar(current, res);
	}
	inc_syscw(current);
	*ret = res;
	return true;
}

/*
 * readv: do_readv() -> vfs_readv() -> do_iter_readv_writev() -> receive
 * readv(2) passes no flags, so kiocb_set_rw_flags() has nothing to do.
 */
bool nxm_r_readv_tcp4(const struct pt_regs *regs, long *ret)
{
	int fd = regs->di;
	const struct iovec __user *vec = (const struct iovec __user *)regs->si;
	unsigned long vlen = regs->dx;
	struct iovec iovstack[UIO_FASTIOV];
	struct iovec *iov = iovstack;
	struct msghdr msg = { .msg_name = NULL };
	struct socket *sock;
	struct kiocb kiocb;
	struct file *file;
	struct sock *sk;
	size_t tot_len;
	ssize_t res;

	if (nxm_injecting())
		return false;
	CLASS(fd, f)(fd);
	if (fd_empty(f))
		return false;
	file = fd_file(f);
	sk = nxm_tcp4(file, &sock);
	if (!sk || !nxm_stream_file(file, FMODE_READ | FMODE_CAN_READ))
		return false;

	res = import_iovec(ITER_DEST, vec, vlen, ARRAY_SIZE(iovstack), &iov, &msg.msg_iter);
	if (res < 0)
		return false;
	tot_len = iov_iter_count(&msg.msg_iter);
	if (!tot_len) {
		kfree(iov);
		return false;
	}
	res = rw_verify_area(READ, file, NULL, tot_len);
	if (res >= 0) {
		init_sync_kiocb(&kiocb, file);
		kiocb.ki_pos = 0;
		res = nxm_tcp4_read_iter(file, sock, sk, &kiocb, &msg);
	}
	if (res >= 0)
		fsnotify_access(file);
	kfree(iov);
	if (res > 0)
		add_rchar(current, res);
	inc_syscr(current);
	*ret = res;
	return true;
}

/* writev: do_writev() -> vfs_writev() -> do_iter_readv_writev() -> send */
bool nxm_r_writev_tcp4(const struct pt_regs *regs, long *ret)
{
	int fd = regs->di;
	const struct iovec __user *vec = (const struct iovec __user *)regs->si;
	unsigned long vlen = regs->dx;
	struct iovec iovstack[UIO_FASTIOV];
	struct iovec *iov = iovstack;
	struct msghdr msg = { .msg_name = NULL };
	struct socket *sock;
	struct kiocb kiocb;
	struct file *file;
	struct sock *sk;
	size_t tot_len;
	ssize_t res;

	if (nxm_injecting())
		return false;
	CLASS(fd, f)(fd);
	if (fd_empty(f))
		return false;
	file = fd_file(f);
	sk = nxm_tcp4(file, &sock);
	if (!sk || !nxm_stream_file(file, FMODE_WRITE | FMODE_CAN_WRITE))
		return false;

	res = import_iovec(ITER_SOURCE, vec, vlen, ARRAY_SIZE(iovstack), &iov, &msg.msg_iter);
	if (res < 0)
		return false;
	tot_len = iov_iter_count(&msg.msg_iter);
	if (!tot_len) {
		kfree(iov);
		return false;
	}
	res = rw_verify_area(WRITE, file, NULL, tot_len);
	if (res >= 0) {
		init_sync_kiocb(&kiocb, file);
		kiocb.ki_pos = 0;
		res = nxm_tcp4_write_iter(file, sock, sk, &kiocb, &msg);
		if (res > 0)
			fsnotify_modify(file);
	}
	kfree(iov);
	if (res > 0)
		add_wchar(current, res);
	inc_syscw(current);
	*ret = res;
	return true;
}
