/* Holding SIGCHLD from a fork to the wait for that child.
 *
 * A program that forks, reads what the child writes and then waits for
 * it usually has its SIGCHLD handler run in between, and the handler
 * collects the child first. That is one legal order; the child's end
 * being noticed only at the wait is another, and it is the one the
 * specializer assumed. While a hold is on, SIGCHLD stays blocked in the
 * kernel and every change the program makes to its signal mask goes
 * through mix.hold.sigprocmask, which keeps it blocked and shows the
 * program the mask it would otherwise have.
 *
 * mix --hold-sigchld links this in (as src/hold.ll, built from this file)
 * and sends every rt_sigprocmask of the module through it.
 */
#define CHLD (1UL << 16)

static int held;          /* the process the hold is on, 0 for none */
static unsigned char view; /* whether the program has SIGCHLD blocked */

static inline long sc(long n, long a, long b, long c, long d)
{
	register long r10 __asm__("r10") = d;
	long r;
	__asm__ volatile("syscall" : "=a"(r) : "a"(n), "D"(a), "S"(b), "d"(c), "r"(r10) : "rcx", "r11", "memory");
	return r;
}

/* (--vfork, below: a child that shares this memory notes what it is
 * about to change, and its parent puts it back.) */
static int vmode;
static unsigned long vmask; /* the mask such a child would have */
void vlog(void *at, unsigned long len) __asm__("mix.v.log");
#define NOTE(x) do { if (vmode) vlog(&(x), sizeof(x)); } while (0)

static int on(void)
{
	if (held && held != (int)sc(39, 0, 0, 0, 0)) {
		NOTE(held);
		held = 0; /* a child of the process that held it */
	}
	return held;
}

void hold_begin(void) __asm__("mix.hold.begin");
void hold_end(void) __asm__("mix.hold.end");
long hold_sigprocmask(long how, unsigned long *set, unsigned long *old, long size) __asm__("mix.hold.sigprocmask");

void hold_begin(void)
{
	unsigned long set = CHLD, old = 0;
	if (on())
		return;
	if (sc(14, 0, (long)&set, (long)&old, 8))
		return;
	NOTE(view);
	NOTE(held);
	view = (old & CHLD) != 0;
	held = (int)sc(39, 0, 0, 0, 0);
}

void hold_end(void)
{
	unsigned long set = CHLD;
	if (!on())
		return;
	NOTE(held);
	held = 0;
	if (!view)
		sc(14, 1, (long)&set, 0, 8);
}

long hold_sigprocmask(long how, unsigned long *set, unsigned long *old, long size)
{
	unsigned long to;
	unsigned char before;
	long r;
	if (vmode && size == 8 && (how == 0 || how == 1 || how == 2)) {
		/* A child in its parent's memory has every signal blocked
		 * until it starts its program (below): this is the mask it
		 * will have then. */
		to = vmask;
		if (set)
			vmask = how == 0 ? (vmask | *set) : how == 1 ? (vmask & ~*set) : *set;
		if (old) {
			vlog(old, sizeof *old);
			*old = to;
		}
		return 0;
	}
	if (!on() || size != 8 || (how != 0 && how != 1 && how != 2))
		return sc(14, how, (long)set, (long)old, size);
	if (!set) {
		r = sc(14, how, 0, (long)old, size);
	} else {
		to = *set;
		if (how == 1)
			to &= ~CHLD;
		else if (how == 2)
			to |= CHLD;
		r = sc(14, how, (long)&to, (long)old, size);
	}
	if (r)
		return r;
	before = view;
	NOTE(view);
	if (set) {
		if (how == 0 && (*set & CHLD))
			view = 1;
		else if (how == 1 && (*set & CHLD))
			view = 0;
		else if (how == 2)
			view = (*set & CHLD) != 0;
	}
	if (old)
		*old = before ? (*old | CHLD) : (*old & ~CHLD);
	return 0;
}

/* --vfork: a fork whose child shares its parent's memory.
 *
 * Where the specializer saw a child do nothing but start a program, and
 * its parent do nothing before it waits for that child, the fork is made
 * with vfork: the child is a process of its own (its own id, descriptors,
 * signal actions, directory) in the parent's memory, and the parent stays
 * in the call until the child has ended or become another program. No
 * address space is copied. What the child's side of the program writes
 * into that memory before it starts the program is noted first
 * (mix.v.log, which src/vfork.rs puts before each store there), and the
 * parent puts it back when it goes on.
 *
 * The child's side may only do what is its own and can be done twice:
 * where it comes to anything else (mix.v.escape, put there by vfork.rs)
 * it ends, the parent puts its memory back, collects it, and forks as
 * written; the new child then does all of it again in memory of its
 * own. That fork site is not tried again.
 *
 * A handler of the parent's run in the child would write into the
 * shared memory unnoted. So the child has every signal blocked from its
 * first instruction, and keeps the mask the program gives it aside
 * (mix.hold.sigprocmask); right before it starts its program
 * (mix.v.unmask) every caught signal goes back to its default action,
 * which starting a program does in any case, and then that mask is
 * set. A signal sent to the child before that point acts on the program
 * it starts, as one sent a moment later does. An execve that comes back
 * is a way that ends (mix.v.escape after it).
 *
 * A specialized program entered as a call (--exec-call) runs in the
 * shared memory too. It has its own data, which the parent puts back
 * from a copy (mix.v.commit names the function that does), and what it
 * maps is unmapped by the parent (mix.v.sys, which every system call of
 * such a part goes through).
 */
#define LOG_FIRST 16384
struct chunk {
	struct chunk *next;
	unsigned long size, used;
};
static struct {
	struct chunk head;
	unsigned char bytes[LOG_FIRST];
} first;
static struct chunk *log_at;
static unsigned char armed, redo;
static void (*reset)(void);
/* What was mapped on the child's side, for the parent to unmap: tables
 * of MAPS entries, each later one mapped itself. */
#define MAPS 255
struct maps {
	struct maps *next;
	unsigned long used;
	unsigned long at[MAPS][2];
};
static struct maps maps0, *maps_at;
static unsigned long brk_before, brk_moved;
static unsigned char *room;
static unsigned long room_left;
static long dumpable = -1, thp = -1, ksm = -1;

static inline long sc6(long n, long a, long b, long c, long d, long e, long f)
{
	register long r10 __asm__("r10") = d;
	register long r8 __asm__("r8") = e;
	register long r9 __asm__("r9") = f;
	long r;
	__asm__ volatile("syscall" : "=a"(r) : "a"(n), "D"(a), "S"(b), "d"(c), "r"(r10), "r"(r8), "r"(r9) : "rcx", "r11", "memory");
	return r;
}

static void die(const char *why, unsigned long len)
{
	sc(1, 2, (long)why, len, 0);
	sc(62, sc(39, 0, 0, 0, 0), 9, 0, 0);
	for (;;)
		sc(231, 127, 0, 0, 0);
}
#define DIE(text) die(text, sizeof(text) - 1)

/* A record is the bytes as they were, padded to eight, then where they
 * were and how many: the parent reads the log from its end. */
void vlog(void *at, unsigned long len)
{
	unsigned long need, pad;
	struct chunk *c;
	unsigned char *to, *from = at;
	if (!vmode || !len || !at)
		return;
	pad = (len + 7) & ~7UL;
	need = pad + 16;
	c = log_at;
	if (c->used + need > c->size) {
		unsigned long size = need + sizeof(struct chunk) > 65536 ? ((need + sizeof(struct chunk) + 4095) & ~4095UL) : 65536;
		long m = sc6(9, 0, size, 3, 0x22, -1, 0);
		if ((unsigned long)m >= -4095UL)
			DIE("mix: no memory to note what a child that shares its parent's memory changes\n");
		c = (struct chunk *)m;
		c->next = log_at;
		c->size = size - sizeof(struct chunk);
		c->used = 0;
		log_at = c;
	}
	to = (unsigned char *)(c + 1) + c->used;
	for (unsigned long k = 0; k < len; k++)
		to[k] = from[k];
	*(unsigned long *)(to + pad) = (unsigned long)at;
	*(unsigned long *)(to + pad + 8) = len;
	c->used += need;
}

static void map_note(unsigned long at, unsigned long len)
{
	struct maps *t = maps_at;
	if (t->used == MAPS) {
		long m = sc6(9, 0, sizeof(struct maps), 3, 0x22, -1, 0);
		if ((unsigned long)m >= -4095UL)
			DIE("mix: no memory to note what a child that shares its parent's memory maps\n");
		t = (struct maps *)m;
		t->next = maps_at;
		t->used = 0;
		maps_at = t;
	}
	t->at[t->used][0] = at;
	t->at[t->used][1] = len;
	t->used++;
}

/* malloc() and calloc() on the child's side: the allocator's own
 * records are not noted, so what the child asks for comes from pages
 * of its own, which the parent unmaps. */
static void *room_for(unsigned long n)
{
	unsigned char *p;
	n = (n + 15) & ~15UL;
	if (n > room_left) {
		unsigned long size = n > 65536 ? ((n + 4095) & ~4095UL) : 65536;
		long m = sc6(9, 0, size, 3, 0x22, -1, 0);
		if ((unsigned long)m >= -4095UL)
			return 0;
		map_note((unsigned long)m, size);
		if (size - n < room_left)
			return (void *)m;
		room = (unsigned char *)m;
		room_left = size;
	}
	p = room;
	room += n;
	room_left -= n;
	return p;
}
void *vmalloc_(void *(*f)(unsigned long), unsigned long n) __asm__("mix.v.malloc");
void *vmalloc_(void *(*f)(unsigned long), unsigned long n)
{
	return vmode ? room_for(n ? n : 1) : f(n);
}
void *vcalloc_(void *(*f)(unsigned long, unsigned long), unsigned long a, unsigned long b) __asm__("mix.v.calloc");
void *vcalloc_(void *(*f)(unsigned long, unsigned long), unsigned long a, unsigned long b)
{
	if (!vmode)
		return f(a, b);
	if (b && a > -1UL / b)
		return 0;
	return room_for(a * b ? a * b : 1);
}

/* free() on the child's side: what it would give back is the parent's
 * still, and the allocator's own records are not noted. */
void vfree(void (*f)(void *), void *p) __asm__("mix.v.free");
void vfree(void (*f)(void *), void *p)
{
	if (!vmode)
		f(p);
}

/* Before anything the child's side may not do in shared memory. */
void vescape(void) __asm__("mix.v.escape");
void vescape(void)
{
	if (!vmode)
		return;
	redo = 1;
	for (;;)
		sc(231, 0, 0, 0, 0);
}

/* Right before the child starts its program. */
void vunmask(void) __asm__("mix.v.unmask");
void vunmask(void)
{
	if (!vmode)
		return;
	for (long sig = 1; sig <= 64; sig++) {
		unsigned long act[4] = { 0, 0, 0, 0 };
		if (sig == 9 || sig == 19)
			continue;
		if (sc(13, sig, 0, (long)act, 8) || act[0] <= 1)
			continue;
		act[0] = act[1] = act[2] = act[3] = 0;
		sc(13, sig, (long)act, 0, 8);
	}
	sc(14, 2, (long)&vmask, 0, 8);
}

/* Before a specialized program is entered as a call: `again` puts its
 * data back as it was built (null: it cannot be entered in shared
 * memory). */
void vcommit(void (*again)(void)) __asm__("mix.v.commit");
void vcommit(void (*again)(void))
{
	if (!vmode)
		return;
	if (!again)
		vescape();
	reset = again;
	vunmask();
}

/* Every system call of a part goes through here. In shared memory: what
 * it maps is noted; what it sets for the whole address space is put
 * back by the parent where that can be done, and ends it where not. */
long vsys(long n, long a, long b, long c, long d, long e, long f) __asm__("mix.v.sys");
long vsys(long n, long a, long b, long c, long d, long e, long f)
{
	long r;
	if (!vmode)
		return sc6(n, a, b, c, d, e, f);
	switch (n) {
	case 30:  /* shmat */
	case 151: /* mlockall */
	case 152: /* munlockall */
	case 154: /* modify_ldt */
	case 206: /* io_setup */
	case 323: /* userfaultfd */
	case 324: /* membarrier */
		if (n != 324 || a != 0)
			DIE("mix: a program entered in its parent's memory asked for what holds for the whole address space\n");
		break;
	case 157: /* prctl */
		/* PR_SET_MM: where the kernel finds the arguments it shows for
		 * the process is one place for the address space. The parent's
		 * stays; the call fails as it does without the privilege. */
		if (a == 35)
			return -1;
		if (a == 65)
			DIE("mix: a program entered in its parent's memory asked for what holds for the whole address space\n");
		if (a == 4 && dumpable < 0)
			dumpable = sc(157, 3, 0, 0, 0);
		if (a == 41 && thp < 0)
			thp = sc(157, 42, 0, 0, 0);
		if (a == 67 && ksm < 0)
			ksm = sc(157, 68, 0, 0, 0);
		break;
	case 12: /* brk */
		if (a)
			brk_moved = 1;
		break;
	}
	r = sc6(n, a, b, c, d, e, f);
	if ((n == 9 || n == 25) && (unsigned long)r < -4095UL)
		map_note((unsigned long)r, n == 9 ? (unsigned long)b : (unsigned long)c);
	return r;
}

/* The mask a child of the process that holds SIGCHLD starts with is the
 * one its parent had before the hold. */
static void child_mask(void)
{
	unsigned long set = CHLD;
	if (held && !view)
		sc(14, 1, (long)&set, 0, 8);
}

/* Which call to make: vfork where this site may, fork where not. */
long vpre(unsigned char *site) __asm__("mix.v.pre");
static long vchild(unsigned char *site);
static long vafter(unsigned char *site, long r);
long vpre(unsigned char *site)
{
	if (vmode || armed || *site)
		return 57;
	first.head.next = 0;
	first.head.size = LOG_FIRST;
	first.head.used = 0;
	log_at = &first.head;
	redo = 0;
	reset = 0;
	maps0.next = 0;
	maps0.used = 0;
	maps_at = &maps0;
	room_left = 0;
	brk_moved = 0;
	dumpable = thp = ksm = -1;
	brk_before = (unsigned long)sc(12, 0, 0, 0, 0);
	/* The child's end is to be noticed at the wait, not when the
	 * parent comes back from this call. */
	hold_begin();
	armed = 1;
	return 58;
}

static long vchild(unsigned char *site)
{
	(void)site;
	if (armed) {
		unsigned long all = -1UL, now = 0;
		sc(14, 2, (long)&all, (long)&now, 8);
		/* (The mask a child of the process that holds SIGCHLD starts
		 * with is the one its parent had before the hold.) */
		if (held && !view)
			now &= ~CHLD;
		/* (Not noted: the parent sets these when it goes on.) */
		vmask = now;
		vmode = 1;
	}
	return 0;
}

static long vafter(unsigned char *site, long r)
{
	if (!armed)
		return r;
	armed = 0;
	vmode = 0;
	for (struct chunk *c = log_at; c;) {
		struct chunk *next = c->next;
		unsigned char *base = (unsigned char *)(c + 1);
		unsigned long used = c->used;
		while (used) {
			unsigned long len = *(unsigned long *)(base + used - 8);
			unsigned char *at = (unsigned char *)*(unsigned long *)(base + used - 16);
			unsigned long pad = (len + 7) & ~7UL;
			unsigned char *was = base + used - 16 - pad;
			for (unsigned long k = 0; k < len; k++)
				at[k] = was[k];
			used -= pad + 16;
		}
		if (c != &first.head)
			sc(11, (long)c, c->size + sizeof(struct chunk), 0, 0);
		c = next;
	}
	log_at = &first.head;
	if (reset)
		reset();
	reset = 0;
	for (struct maps *t = maps_at; t;) {
		struct maps *next = t->next;
		for (unsigned long k = 0; k < t->used; k++)
			sc(11, t->at[k][0], t->at[k][1], 0, 0);
		if (t != &maps0)
			sc(11, (long)t, sizeof(struct maps), 0, 0);
		t = next;
	}
	maps_at = &maps0;
	maps0.used = 0;
	if (brk_moved)
		sc(12, brk_before, 0, 0, 0);
	if (dumpable >= 0)
		sc(157, 4, dumpable, 0, 0);
	if (thp >= 0)
		sc(157, 41, thp, 0, 0);
	if (ksm >= 0)
		sc(157, 67, ksm, 0, 0);
	if (r < 0)
		return r;
	if (redo) {
		redo = 0;
		*site = 1;
		sc(61, r, 0, 0, 0);
		r = sc(57, 0, 0, 0, 0);
		if (r == 0)
			child_mask();
	}
	return r;
}

/* After the call, on either side. (An ordinary function: the call was
 * made in the caller's own frame, which the child does not leave.) */
long vdone(unsigned char *site, long r) __asm__("mix.v.done");
long vdone(unsigned char *site, long r)
{
	return r == 0 ? vchild(site) : vafter(site, r);
}
