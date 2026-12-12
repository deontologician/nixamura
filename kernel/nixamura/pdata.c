// SPDX-License-Identifier: GPL-2.0
/*
 * A private copy of linked-in programs' data for each address space.
 *
 * A program linked into the image has its code and constants in the kernel
 * image, shared by everything. Its writable data cannot be shared: two
 * processes of one program, or a process and its restarted successor, each
 * need their own. The linker gathers that data between __nxm_pdata_start
 * and __nxm_pdata_end. What the image holds there is the initial contents
 * and is never written. An address space that runs such a program gets
 * private pages mapped at those same addresses, so the program's code,
 * which names its data by absolute address, needs no change.
 *
 * The range lies in the kernel half, whose page tables every address space
 * shares from the top level down. To map something different there for one
 * address space, each table on the way to the range is replaced in that
 * address space by a private copy: the copies still point at the kernel's
 * own lower tables for everything else. The kernel's mapping of the range
 * is made non-global once at boot, so that a translation cached under one
 * address space is not used under another.
 *
 * fork copies the pages eagerly. They are not in any VMA, so they are
 * invisible to get_user_pages(): the program can pass pointers into its
 * data to ordinary system calls, which copy through the address, but not to
 * the few that pin user pages.
 */
#include <linux/errno.h>
#include <linux/gfp.h>
#include <linux/init.h>
#include <linux/mm.h>
#include <linux/slab.h>
#include <linux/string.h>
#include <asm/mmu_context.h>
#include <asm/pgtable.h>
#include <asm/sections.h>
#include <asm/set_memory.h>

#include "internal.h"

extern char __nxm_pdata_start[], __nxm_pdata_end[];

struct nxm_pdata {
	void *p4d;		/* copies of the kernel's tables above the range */
	void *pud;
	void *pmd;
	void **pte;		/* one table per PMD entry of the range */
	void **page;		/* the data pages */
};

static unsigned long nxm_pdata_pages(void)
{
	return (__nxm_pdata_end - __nxm_pdata_start) >> PAGE_SHIFT;
}

static void nxm_pdata_release(struct nxm_pdata *d)
{
	unsigned long n = nxm_pdata_pages(), i;

	if (!d)
		return;
	for (i = 0; d->page && i < n; i++)
		free_page((unsigned long)d->page[i]);
	for (i = 0; d->pte && i < n / PTRS_PER_PTE; i++)
		free_page((unsigned long)d->pte[i]);
	free_page((unsigned long)d->p4d);
	free_page((unsigned long)d->pud);
	free_page((unsigned long)d->pmd);
	kvfree(d->page);
	kvfree(d->pte);
	kfree(d);
}

/* Private pages holding a copy of `from`, or of the image's initial data. */
static struct nxm_pdata *nxm_pdata_copy(const struct nxm_pdata *from)
{
	unsigned long n = nxm_pdata_pages(), i;
	const char *initial = __va(__pa_symbol(__nxm_pdata_start));
	pgprot_t prot = __pgprot(__PAGE_KERNEL & ~_PAGE_GLOBAL);
	struct nxm_pdata *d;

	d = kzalloc(sizeof(*d), GFP_KERNEL);
	if (!d)
		return NULL;
	d->page = kvcalloc(n, sizeof(void *), GFP_KERNEL);
	d->pte = kvcalloc(n / PTRS_PER_PTE, sizeof(void *), GFP_KERNEL);
	d->p4d = (void *)get_zeroed_page(GFP_KERNEL_ACCOUNT);
	d->pud = (void *)get_zeroed_page(GFP_KERNEL_ACCOUNT);
	d->pmd = (void *)get_zeroed_page(GFP_KERNEL_ACCOUNT);
	if (!d->page || !d->pte || !d->p4d || !d->pud || !d->pmd)
		goto fail;
	for (i = 0; i < n; i++) {
		d->page[i] = (void *)__get_free_page(GFP_KERNEL_ACCOUNT);
		if (!d->page[i])
			goto fail;
		memcpy(d->page[i], from ? from->page[i] : initial + i * PAGE_SIZE,
		       PAGE_SIZE);
	}
	for (i = 0; i < n / PTRS_PER_PTE; i++) {
		pte_t *table = (pte_t *)get_zeroed_page(GFP_KERNEL_ACCOUNT);
		unsigned long j;

		if (!table)
			goto fail;
		d->pte[i] = table;
		for (j = 0; j < PTRS_PER_PTE; j++)
			set_pte(table + j,
				pfn_pte(__pa(d->page[i * PTRS_PER_PTE + j]) >> PAGE_SHIFT, prot));
	}
	return d;
fail:
	nxm_pdata_release(d);
	return NULL;
}

/*
 * Point `mm` at the private pages. `mm` is not loaded on any CPU: it is a
 * new address space, during exec or fork.
 */
static void nxm_pdata_install(struct mm_struct *mm, struct nxm_pdata *d)
{
	unsigned long addr = (unsigned long)__nxm_pdata_start;
	unsigned long n = nxm_pdata_pages(), i;
	pgd_t *pgd = pgd_offset(mm, addr);
	p4d_t *p4d;
	pud_t *pud;
	pmd_t *pmd;

	if (pgtable_l5_enabled()) {
		memcpy(d->p4d, (void *)pgd_page_vaddr(*pgd), PAGE_SIZE);
		set_pgd(pgd, __pgd(pgd_flags(*pgd) | __pa(d->p4d)));
	}
	p4d = p4d_offset(pgd, addr);
	memcpy(d->pud, p4d_pgtable(*p4d), PAGE_SIZE);
	set_p4d(p4d, __p4d(p4d_flags(*p4d) | __pa(d->pud)));
	pud = pud_offset(p4d, addr);
	memcpy(d->pmd, pud_pgtable(*pud), PAGE_SIZE);
	set_pud(pud, __pud(pud_flags(*pud) | __pa(d->pmd)));
	pmd = pmd_offset(pud, addr);
	for (i = 0; i < n / PTRS_PER_PTE; i++)
		set_pmd(pmd + i, __pmd(_KERNPG_TABLE | __pa(d->pte[i])));
	mm->context.nxm_pdata = d;
}

/* exec of a linked-in program: fresh data in the new address space. */
int nxm_pdata_attach(struct mm_struct *mm)
{
	struct nxm_pdata *d;

	if (!nxm_pdata_pages() || mm->context.nxm_pdata)
		return 0;
	d = nxm_pdata_copy(NULL);
	if (!d)
		return -ENOMEM;
	nxm_pdata_install(mm, d);
	return 0;
}

/* fork: the child starts with a copy of the parent's data. */
int nxm_pdata_dup(struct mm_struct *oldmm, struct mm_struct *mm)
{
	struct nxm_pdata *d;

	if (!oldmm->context.nxm_pdata)
		return 0;
	d = nxm_pdata_copy(oldmm->context.nxm_pdata);
	if (!d)
		return -ENOMEM;
	nxm_pdata_install(mm, d);
	return 0;
}

/* The address space is gone and no CPU still runs on its tables. */
void nxm_pdata_free(struct mm_struct *mm)
{
	nxm_pdata_release(mm->context.nxm_pdata);
	mm->context.nxm_pdata = NULL;
}

static int __init nxm_pdata_init(void)
{
	unsigned long start = (unsigned long)__nxm_pdata_start;
	unsigned long end = (unsigned long)__nxm_pdata_end;

	if (start == end)
		return 0;
	/* nxm_pdata_install() replaces one PMD table. */
	if ((start >> PUD_SHIFT) != ((end - 1) >> PUD_SHIFT))
		panic("nixamura: linked-in program data crosses a 1 GiB boundary");
	if (set_memory_nonglobal(start, (end - start) >> PAGE_SHIFT))
		panic("nixamura: cannot make the program data mapping non-global");
	pr_info("nixamura: %lu KiB of program data, copied per address space\n",
		(end - start) >> 10);
	return 0;
}
core_initcall(nxm_pdata_init);
