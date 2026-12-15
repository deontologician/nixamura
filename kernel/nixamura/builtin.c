// SPDX-License-Identifier: GPL-2.0
/*
 * Programs linked into this image.
 *
 * A program of the closure that was built to LLVM bitcode is not a file to
 * load: the image build links it with the kernel, and what is left at its
 * path is a stub naming it. Executing the stub starts the linked code.
 *
 * The program's code and constants are part of the kernel image. Its
 * writable data is copied for each address space that runs it (pdata.c).
 * Its stack, heap and mappings are ordinary: they belong to the process's
 * address space. It makes system calls as function calls (direct.c).
 */
#include <linux/binfmts.h>
#include <linux/cred.h>
#include <linux/elf.h>
#include <linux/init.h>
#include <linux/mm.h>
#include <linux/personality.h>
#include <linux/ptrace.h>
#include <linux/random.h>
#include <linux/sched/mm.h>
#include <linux/sched/task_stack.h>
#include <linux/string.h>
#include <linux/uaccess.h>
#include <asm/elf.h>
#include <asm/processor.h>

#include "internal.h"

/*
 * The image's thread-local segment (vmlinux.lds.S). Its alignment is
 * what the linker gave it, the largest any variable in it asks for; the
 * linker script hands that over as the value of a symbol.
 */
extern char __nxm_tls_start[], __nxm_tls_end[], __nxm_tls_align[];

static const struct nxm_program *nxm_find_program(const char *buf)
{
	const char *name = buf + sizeof(NXM_STUB_MAGIC) - 1;
	unsigned int i;

	if (memcmp(buf, NXM_STUB_MAGIC, sizeof(NXM_STUB_MAGIC) - 1))
		return NULL;
	for (i = 0; i < nxm_program_count; i++) {
		size_t len = strlen(nxm_programs[i].name);

		if (!strncmp(name, nxm_programs[i].name, len) && name[len] == '\n')
			return &nxm_programs[i];
	}
	return NULL;
}

/*
 * The initial stack, as a statically linked program expects it: argc, the
 * argument pointers, the environment pointers, the auxiliary vector. The
 * strings themselves are already there.
 */
static int nxm_stack(struct linux_binprm *bprm, unsigned long *start)
{
	struct mm_struct *mm = current->mm;
	const struct cred *cred = current_cred();
	unsigned long aux[] = {
		AT_PAGESZ, PAGE_SIZE,
		AT_CLKTCK, CLOCKS_PER_SEC,
		AT_UID, from_kuid_munged(cred->user_ns, cred->uid),
		AT_EUID, from_kuid_munged(cred->user_ns, cred->euid),
		AT_GID, from_kgid_munged(cred->user_ns, cred->gid),
		AT_EGID, from_kgid_munged(cred->user_ns, cred->egid),
		AT_SECURE, bprm->secureexec,
		AT_RANDOM, 0,
		AT_PHDR, 0,
		AT_PHENT, sizeof(struct elf_phdr),
		AT_PHNUM, 0,
		AT_EXECFN, bprm->exec,
		AT_NULL, 0,
	};
	unsigned long p = bprm->p, strings = bprm->p;
	unsigned long __user *sp;
	u8 random[16];
	int words, i;

	get_random_bytes(random, sizeof(random));
	p -= sizeof(random);
	if (copy_to_user((void __user *)p, random, sizeof(random)))
		return -EFAULT;
	for (i = 0; i < ARRAY_SIZE(aux); i += 2)
		if (aux[i] == AT_RANDOM)
			aux[i + 1] = p;

	/*
	 * Thread-local variables. The image has one thread-local segment for
	 * all its programs (vmlinux.lds.S), and each program's C library sets
	 * up a thread's copy of it the way it does in any static program: it
	 * looks for the segment in its program headers. The program has none,
	 * so it is handed one.
	 */
	if (__nxm_tls_end > __nxm_tls_start) {
		struct elf_phdr tls = {
			.p_type = PT_TLS,
			.p_flags = PF_R,
			.p_vaddr = (unsigned long)__nxm_tls_start,
			.p_filesz = __nxm_tls_end - __nxm_tls_start,
			.p_memsz = __nxm_tls_end - __nxm_tls_start,
			.p_align = (unsigned long)__nxm_tls_align,
		};

		p = ALIGN_DOWN(p - sizeof(tls), 16);
		if (copy_to_user((void __user *)p, &tls, sizeof(tls)))
			return -EFAULT;
		for (i = 0; i < ARRAY_SIZE(aux); i += 2) {
			if (aux[i] == AT_PHDR)
				aux[i + 1] = p;
			if (aux[i] == AT_PHNUM)
				aux[i + 1] = 1;
		}
	}

	words = 1 + bprm->argc + 1 + bprm->envc + 1 + ARRAY_SIZE(aux);
	p = ALIGN_DOWN(p - words * sizeof(long), 16);
	sp = (unsigned long __user *)p;
	*start = p;

	if (put_user(bprm->argc, sp++))
		return -EFAULT;
	mm->arg_start = strings;
	for (i = 0; i < bprm->argc; i++) {
		size_t len = strnlen_user((const char __user *)strings, MAX_ARG_STRLEN);

		if (!len || len > MAX_ARG_STRLEN || put_user(strings, sp++))
			return -EFAULT;
		strings += len;
	}
	if (put_user(0, sp++))
		return -EFAULT;
	mm->arg_end = mm->env_start = strings;
	for (i = 0; i < bprm->envc; i++) {
		size_t len = strnlen_user((const char __user *)strings, MAX_ARG_STRLEN);

		if (!len || len > MAX_ARG_STRLEN || put_user(strings, sp++))
			return -EFAULT;
		strings += len;
	}
	if (put_user(0, sp++))
		return -EFAULT;
	mm->env_end = strings;
	if (copy_to_user(sp, aux, sizeof(aux)))
		return -EFAULT;
	return 0;
}

static int nxm_load_program(struct linux_binprm *bprm)
{
	const struct nxm_program *program = nxm_find_program(bprm->buf);
	unsigned long sp;
	int err;

	if (!program)
		return -ENOEXEC;
	/* Private data for the new address space, while nothing runs on it. */
	err = nxm_pdata_attach(bprm->mm);
	if (err)
		return err;

	err = begin_new_exec(bprm);
	if (err)
		return err;
	set_personality(PER_LINUX);
	set_personality_64bit();
	setup_new_exec(bprm);
	err = setup_arg_pages(bprm, STACK_TOP, EXSTACK_DISABLE_X);
	if (err)
		return err;

	/* No image to map: the heap starts at a fixed place. */
	current->mm->start_code = current->mm->end_code = 0;
	current->mm->start_data = current->mm->end_data = NXM_PROGRAM_BRK;
	current->mm->start_brk = current->mm->brk = NXM_PROGRAM_BRK;
	current->mm->start_stack = bprm->p;

	err = nxm_stack(bprm, &sp);
	if (err)
		return err;
	finalize_exec(bprm);
	start_thread(current_pt_regs(), (unsigned long)program->entry, sp);
	return 0;
}

static struct linux_binfmt nxm_format = {
	.load_binary = nxm_load_program,
};

static int __init nxm_builtin_init(void)
{
	register_binfmt(&nxm_format);
	return 0;
}
core_initcall(nxm_builtin_init);
