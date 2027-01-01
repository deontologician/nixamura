// SPDX-License-Identifier: GPL-2.0
/*
 * dlopen for a program linked into the image.
 *
 * Nothing is loaded at run time. When the image was built, the loader's
 * work was done for every shared object of the closure this program could
 * open (nixamura source-bind): each is in the image, with the libraries
 * only it names, its names bound as they would be on opening it. What is
 * left for run time is in a table the program's start code hands over
 * (userland/start.c): dlopen looks the path up and runs constructors the
 * first time, dlsym reads the object's exported names.
 *
 * This file is one of the image's shared files, like the C library: one
 * copy of the code, and the variables below once per process.
 *
 * The handle for the program itself (dlopen(NULL), RTLD_DEFAULT) finds the
 * names the program's own file exports, then what opened objects export.
 * It does not find the names of the libraries the program was linked
 * against. A handle finds the object's own names, not its libraries'.
 */
#include <limits.h>
#include <stdlib.h>
#include <string.h>

struct nxm_ctor {
	int priority;
	void (*fn)(void);
	void *data;
};

/* A file of the closure: generated into its module (nixamura ir-program). */
struct nxm_unit {
	const struct nxm_ctor *ctors, *dtors;
	const unsigned long *ctor_count, *dtor_count;
	int *state;
};

struct nxm_dl_sym {
	const char *name;
	void *addr;
};

/* What a shared object exports: generated into its module as well. */
struct nxm_dl {
	const char *path;
	const struct nxm_dl_sym *syms;
	unsigned long sym_count;
};

/* An object this program can open: the libraries only it names, in the
 * order to start them, and itself last. */
struct nxm_dl_lib {
	const struct nxm_dl *dl;
	const struct nxm_unit *const *units;
	unsigned long unit_count;
};

/* File names without a directory that the program's code asks for, each
 * with the object the loader's search would have found for it. */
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

static const struct nxm_dl_table *nxm_dl_table;
static const char *nxm_dl_error;
static char nxm_dl_self;

__attribute__((visibility("hidden")))
void nxm_dl_set(const struct nxm_dl_table *table)
{
	nxm_dl_table = table;
}

/* Lowest priority number first, in list order within one number. */
static void nxm_dl_run(const struct nxm_ctor *list, unsigned long count)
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

static int nxm_dl_opened(const struct nxm_dl_lib *lib)
{
	return *lib->units[lib->unit_count - 1]->state;
}

/* Both C libraries export it; glibc's atexit is not in the library. */
int __cxa_atexit(void (*)(void *), void *, void *);

static void nxm_dl_exit(void *unused)
{
	const struct nxm_dl_table *t = nxm_dl_table;
	unsigned long i, j;

	for (i = t->lib_count; i-- > 0;)
		for (j = t->libs[i].unit_count; j-- > 0;) {
			const struct nxm_unit *unit = t->libs[i].units[j];

			if (*unit->state == 2) {
				*unit->state = 3;
				nxm_dl_run(unit->dtors, *unit->dtor_count);
			}
		}
}

static const struct nxm_dl_lib *nxm_dl_find(const char *path)
{
	const struct nxm_dl_table *t = nxm_dl_table;
	unsigned long i;

	if (!t)
		return 0;
	for (i = 0; i < t->lib_count; i++)
		if (!strcmp(t->libs[i].dl->path, path))
			return &t->libs[i];
	if (!strchr(path, '/'))
		for (i = 0; i < t->name_count; i++)
			if (!strcmp(t->names[i].name, path))
				return &t->libs[t->names[i].lib];
	return 0;
}

void *dlopen(const char *file, int mode)
{
	static int registered;
	const struct nxm_dl_lib *lib;
	char resolved[PATH_MAX];
	unsigned long i;

	(void)mode;
	if (!file)
		return &nxm_dl_self;
	lib = nxm_dl_find(file);
	if (!lib && strchr(file, '/') && realpath(file, resolved))
		lib = nxm_dl_find(resolved);
	if (!lib) {
		nxm_dl_error = "the image was not built with this shared object";
		return 0;
	}
	if (!registered) {
		registered = 1;
		__cxa_atexit(nxm_dl_exit, 0, 0);
	}
	for (i = 0; i < lib->unit_count; i++) {
		const struct nxm_unit *unit = lib->units[i];

		if (!*unit->state) {
			*unit->state = 1;
			nxm_dl_run(unit->ctors, *unit->ctor_count);
			*unit->state = 2;
		}
	}
	return (void *)lib;
}

static void *nxm_dl_lookup(const struct nxm_dl *dl, const char *name)
{
	unsigned long i;

	for (i = 0; i < dl->sym_count; i++)
		if (!strcmp(dl->syms[i].name, name))
			return dl->syms[i].addr;
	return 0;
}

void *dlsym(void *restrict handle, const char *restrict name)
{
	const struct nxm_dl_table *t = nxm_dl_table;
	void *addr = 0;
	unsigned long i;

	/* RTLD_DEFAULT is 0, RTLD_NEXT is -1. */
	if (!handle || handle == (void *)-1 || handle == &nxm_dl_self) {
		if (t)
			addr = nxm_dl_lookup(t->self, name);
		for (i = 0; t && i < t->lib_count && !addr; i++)
			if (nxm_dl_opened(&t->libs[i]))
				addr = nxm_dl_lookup(t->libs[i].dl, name);
	} else {
		addr = nxm_dl_lookup(((const struct nxm_dl_lib *)handle)->dl, name);
	}
	if (!addr)
		nxm_dl_error = "symbol not found";
	return addr;
}

/* As <dlfcn.h> of both C libraries has it. */
struct nxm_dl_info {
	const char *fname;
	void *fbase;
	const char *sname;
	void *saddr;
};

static int nxm_dl_addr(const struct nxm_dl *dl, const void *addr,
		       struct nxm_dl_info *info)
{
	unsigned long i;

	for (i = 0; i < dl->sym_count; i++)
		if (dl->syms[i].addr == addr) {
			info->fname = dl->path;
			info->fbase = (void *)dl;
			info->sname = dl->syms[i].name;
			info->saddr = dl->syms[i].addr;
			return 1;
		}
	return 0;
}

/*
 * Which file an address is in. A file's question about a name of its own
 * was answered when the image was built (nixamura ir-program); what comes
 * here is answered for the addresses dlsym could have given out, and no
 * other: the image keeps no map of where each file's code went.
 */
int dladdr(const void *addr, void *info)
{
	const struct nxm_dl_table *t = nxm_dl_table;
	unsigned long i;

	if (!t)
		return 0;
	if (nxm_dl_addr(t->self, addr, info))
		return 1;
	for (i = 0; i < t->lib_count; i++)
		if (nxm_dl_opened(&t->libs[i]) &&
		    nxm_dl_addr(t->libs[i].dl, addr, info))
			return 1;
	return 0;
}

int dlclose(void *handle)
{
	(void)handle;
	return 0;
}

char *dlerror(void)
{
	const char *error = nxm_dl_error;

	nxm_dl_error = 0;
	return (char *)error;
}
