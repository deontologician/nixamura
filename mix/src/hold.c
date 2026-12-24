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

static int on(void)
{
	if (held && held != (int)sc(39, 0, 0, 0, 0))
		held = 0; /* a child of the process that held it */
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
	view = (old & CHLD) != 0;
	held = (int)sc(39, 0, 0, 0, 0);
}

void hold_end(void)
{
	unsigned long set = CHLD;
	if (!on())
		return;
	held = 0;
	if (!view)
		sc(14, 1, (long)&set, 0, 8);
}

long hold_sigprocmask(long how, unsigned long *set, unsigned long *old, long size)
{
	unsigned long to;
	unsigned char before;
	long r;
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
