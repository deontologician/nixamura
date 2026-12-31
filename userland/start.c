// SPDX-License-Identifier: GPL-2.0
/*
 * Where a program linked into the image starts. The kernel's loader
 * (kernel/nixamura/builtin.c) enters NXM_ENTRY with the stack a statically
 * linked program expects: argc, argv, envp, auxv.
 *
 * This is compiled once per program, with a header that says what the
 * dynamic loader would have worked out when the program started (nixamura
 * source-bind): the files it is linked against, in the order their
 * constructors run, where its main() and the C library's start are, and
 * the shared objects it can dlopen. The files themselves are shared with
 * every other program of the image that binds their names the same way.
 */
struct nxm_ctor {
	int priority;
	void (*fn)(void);
	void *data;
};

/* A file's constructors and destructors, and whether they have run in this
 * process. `nixamura ir-program` generates one into each file's module
 * from its llvm.global_ctors and llvm.global_dtors; left as they were, the
 * lists would join the kernel's own constructors and run once, at boot,
 * for nobody. */
struct nxm_unit {
	const struct nxm_ctor *ctors, *dtors;
	const unsigned long *ctor_count, *dtor_count;
	int *state;
};

int NXM_MAIN(int, char **, char **);
/* glibc's takes the stack's end as a seventh argument; musl's ignores it. */
int NXM_LIBC_START_MAIN(int (*)(int, char **, char **), int, char **,
			void (*)(void), void (*)(void), void (*)(void), void *);
/* __cxa_atexit: both C libraries export it. glibc's atexit is not in the
 * library but a few instructions linked into each file. */
int NXM_ATEXIT(void (*)(void *), void *, void *);
#ifdef NXM_UNWIND_ADD
/* The unwind tables of every program in the image (vmlinux.lds.S). */
extern const char __nxm_eh_frame[];
void NXM_UNWIND_ADD(unsigned long);

/*
 * Code that passes an exception on after its cleanup calls _Unwind_Resume.
 * The compiler writes that call when it generates code, long after every
 * other name was bound, so the image has one function of that name for all
 * its programs. It jumps to the unwinder of the program that is running,
 * through a pointer in the data each process has its own copy of; a jump,
 * because the unwinder resumes in whoever called it.
 */
void NXM_UNWIND_RESUME(void *);
#pragma clang section bss = ".nxm_pbss" data = ".nxm_pdata"
__attribute__((weak, used)) void (*nxm_unwind_resume)(void *);
#pragma clang section bss = "" data = ""
__attribute__((weak, naked, used)) void _Unwind_Resume(void *exception)
{
	__asm__("jmpq *nxm_unwind_resume(%rip)");
}
#endif

#define U(unit) extern const struct nxm_unit unit;
NXM_UNITS
#undef U
#define U(unit) &unit,
static const struct nxm_unit *const nxm_units[] = { NXM_UNITS };
#undef U
#define NXM_COUNT(array) (sizeof(array) / sizeof((array)[0]))

#ifdef NXM_DL_SET
struct nxm_dl;
struct nxm_dl_lib {
	const struct nxm_dl *dl;
	const struct nxm_unit *const *units;
	unsigned long unit_count;
};
struct nxm_dl_name {
	const char *name;
	unsigned long lib;
};
struct nxm_dl_table {
	const struct nxm_dl *self;
	const struct nxm_dl_lib *libs;
	unsigned long lib_count;
	const struct nxm_dl_name *names;
	unsigned long name_count;
};
void NXM_DL_SET(const struct nxm_dl_table *);
extern const struct nxm_dl NXM_DL_SELF;

#define U(unit) extern const struct nxm_unit unit;
NXM_DL_UNITS
#undef U
#define U(unit) &unit,
static const struct nxm_unit *const nxm_dl_units[] = { NXM_DL_UNITS 0 };
#undef U
#define L(lib, first, count) extern const struct nxm_dl lib;
NXM_DL_LIBS
#undef L
#define L(lib, first, count) { &lib, nxm_dl_units + first, count },
static const struct nxm_dl_lib nxm_dl_libs[] = { NXM_DL_LIBS { 0, 0, 0 } };
#undef L
#define N(name, lib) { name, lib },
static const struct nxm_dl_name nxm_dl_names[] = { NXM_DL_NAMES { 0, 0 } };
#undef N
static const struct nxm_dl_table nxm_dl_table = {
	&NXM_DL_SELF,
	nxm_dl_libs, NXM_COUNT(nxm_dl_libs) - 1,
	nxm_dl_names, NXM_COUNT(nxm_dl_names) - 1,
};
#endif

#ifdef NXM_LATE
/*
 * The names that bind differently from program to program (source-bind).
 * Every file calls such a function through a pointer in one file made for
 * the image, and uses such an object there; both are in the data each
 * process has its own copy of. This program's are set here, before any
 * other code of it runs: the pointers to the definitions its own files
 * would find first, the objects to what those definitions start as.
 */
extern void *NXM_LATE[];
#define C(slot, name) extern const char nxm_c##slot[] __asm__(name);
#define D(slot, to, from, size) \
	extern char nxm_to##slot[] __asm__(to); \
	extern const char nxm_from##slot[] __asm__(from);
NXM_LATE_CODE NXM_LATE_DATA
#undef C
#undef D

static void nxm_late(void)
{
#define C(slot, name) NXM_LATE[slot] = (void *)nxm_c##slot;
#define D(slot, to, from, size) __builtin_memcpy(nxm_to##slot, nxm_from##slot, size);
	NXM_LATE_CODE NXM_LATE_DATA
#undef C
#undef D
}
#endif

/* Lowest priority number first, in list order within one number. */
static void nxm_run(const struct nxm_ctor *list, unsigned long count)
{
	long done = -1;

	for (;;) {
		long next = -1;
		unsigned long i;

		for (i = 0; i < count; i++)
			if (list[i].priority > done &&
			    (next < 0 || list[i].priority < next))
				next = list[i].priority;
		if (next < 0)
			break;
		for (i = 0; i < count; i++)
			if (list[i].priority == next)
				list[i].fn();
		done = next;
	}
}

static void nxm_run_dtors(void *unused)
{
	unsigned long i;

	for (i = NXM_COUNT(nxm_units); i-- > 0;)
		if (*nxm_units[i]->state == 2) {
			*nxm_units[i]->state = 3;
			nxm_run(nxm_units[i]->dtors, *nxm_units[i]->dtor_count);
		}
}

static int nxm_main(int argc, char **argv, char **envp)
{
	unsigned long i;

#ifdef NXM_DL_SET
	NXM_DL_SET(&nxm_dl_table);
#endif
#ifdef NXM_UNWIND_ADD
	/* Before any constructor: one of them may throw and catch. */
	NXM_UNWIND_ADD((unsigned long)__nxm_eh_frame);
	nxm_unwind_resume = NXM_UNWIND_RESUME;
#endif
	NXM_ATEXIT(nxm_run_dtors, 0, 0);
	/* Each file after the ones it names, as the loader starts them. */
	for (i = 0; i < NXM_COUNT(nxm_units); i++) {
		*nxm_units[i]->state = 1;
		nxm_run(nxm_units[i]->ctors, *nxm_units[i]->ctor_count);
		*nxm_units[i]->state = 2;
	}
	return NXM_MAIN(argc, argv, envp);
}

__attribute__((used)) static void nxm_start_c(long *p)
{
#ifdef NXM_LATE
	nxm_late();
#endif
	NXM_LIBC_START_MAIN(nxm_main, (int)p[0], (char **)(p + 1), 0, 0, 0, p);
}

__attribute__((naked)) void NXM_ENTRY(void)
{
	/* The callee is an operand, not text, so that it stays a reference
	 * the compiler can see. */
	__asm__("xor %%ebp, %%ebp; mov %%rsp, %%rdi; and $-16, %%rsp; call %P0; ud2"
		: : "i"(nxm_start_c));
}
