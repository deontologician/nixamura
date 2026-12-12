// SPDX-License-Identifier: GPL-2.0
/*
 * dlopen for a program linked into the image.
 *
 * Nothing is loaded at run time. The projection (source/project.sh) found
 * the shared objects of the closure this program could load, merged each
 * into the program's module with its names kept to itself, and wrote a
 * table of them: path, exported symbols, constructors. dlopen looks the
 * path up and runs the constructors the first time; dlsym reads the table.
 *
 * The handle for the program itself (dlopen(NULL), RTLD_DEFAULT) finds what
 * loaded objects export, not the program's own symbols: there is no table
 * of those.
 */
#include <limits.h>
#include <stdlib.h>
#include <string.h>

struct nxm_ctor {
	int priority;
	void (*fn)(void);
	void *data;
};

struct nxm_dl_sym {
	const char *name;
	void *addr;
};

struct nxm_dl_lib {
	const char *path;
	const struct nxm_dl_sym *syms;
	unsigned long sym_count;
	const struct nxm_ctor *ctors, *dtors;
	const unsigned long *ctor_count, *dtor_count;
	int *state;
};

extern const struct nxm_dl_lib *const nxm_dl_libs[];
extern const unsigned long nxm_dl_count;

/*
 * File names without a directory that the program's code asks for, each
 * with the object the loader's search would have found for it.
 */
struct nxm_dl_name {
	const char *name;
	const struct nxm_dl_lib *lib;
};
extern const struct nxm_dl_name nxm_dl_names[];
extern const unsigned long nxm_dl_name_count;

static const char *nxm_dl_error;
static char nxm_dl_self;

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

static void nxm_dl_exit(void)
{
	unsigned long i;

	for (i = nxm_dl_count; i-- > 0;)
		if (*nxm_dl_libs[i]->state == 2)
			nxm_dl_run(nxm_dl_libs[i]->dtors, *nxm_dl_libs[i]->dtor_count);
}

static const struct nxm_dl_lib *nxm_dl_find(const char *path)
{
	unsigned long i;

	for (i = 0; i < nxm_dl_count; i++)
		if (!strcmp(nxm_dl_libs[i]->path, path))
			return nxm_dl_libs[i];
	if (!strchr(path, '/'))
		for (i = 0; i < nxm_dl_name_count; i++)
			if (!strcmp(nxm_dl_names[i].name, path))
				return nxm_dl_names[i].lib;
	return 0;
}

void *dlopen(const char *file, int mode)
{
	static int registered;
	const struct nxm_dl_lib *lib;
	char resolved[PATH_MAX];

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
	if (!*lib->state) {
		*lib->state = 1;
		if (!registered) {
			registered = 1;
			atexit(nxm_dl_exit);
		}
		nxm_dl_run(lib->ctors, *lib->ctor_count);
		*lib->state = 2;
	}
	return (void *)lib;
}

static void *nxm_dl_lookup(const struct nxm_dl_lib *lib, const char *name)
{
	unsigned long i;

	for (i = 0; i < lib->sym_count; i++)
		if (!strcmp(lib->syms[i].name, name))
			return lib->syms[i].addr;
	return 0;
}

void *dlsym(void *restrict handle, const char *restrict name)
{
	void *addr = 0;
	unsigned long i;

	/* RTLD_DEFAULT is 0, RTLD_NEXT is -1. */
	if (!handle || handle == (void *)-1 || handle == &nxm_dl_self) {
		for (i = 0; i < nxm_dl_count && !addr; i++)
			if (*nxm_dl_libs[i]->state)
				addr = nxm_dl_lookup(nxm_dl_libs[i], name);
	} else {
		addr = nxm_dl_lookup(handle, name);
	}
	if (!addr)
		nxm_dl_error = "symbol not found";
	return addr;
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
