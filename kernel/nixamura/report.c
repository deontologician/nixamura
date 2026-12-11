// SPDX-License-Identifier: GPL-2.0
/*
 * nixamura.report=<seconds> on the kernel command line: every that many
 * seconds, print how often the specialized system call entries were used
 * and how often one found its constants wrong and took the ordinary path.
 *
 * A miss is the guard on a call-site assumption firing. Misses cost speed,
 * not correctness, but any miss means the analysis said something about a
 * call site that did not hold, so they are named one by one.
 * nixamura.report_used=1 also names every entry that was used.
 *
 * The counters are plain words updated without locking: totals can be a
 * little short under contention. They are for measurement, not accounting.
 */
#include <linux/atomic.h>
#include <linux/init.h>
#include <linux/kernel.h>
#include <linux/kstrtox.h>
#include <linux/nixamura.h>
#include <linux/workqueue.h>

#include "internal.h"

extern unsigned long nxm_fixed_opens, nxm_fixed_reads;
extern unsigned long nxm_kind_hits[], nxm_kind_misses[];
extern unsigned long nxm_sc_hits[];
extern unsigned long nxm_sc_cost[], nxm_sc_timed[];
extern unsigned long nxm_sc_misses[];
extern const char *const nxm_sc_names[];

#ifdef CONFIG_NF_CONNTRACK
/* What the compiled firewall (nixamura.h, closure.c) did with packets. */
atomic_long_t nxm_fw_accepted, nxm_fw_dropped;
#endif

static unsigned int report_seconds;

static int __init nxm_report_setup(char *arg)
{
	return kstrtouint(arg, 0, &report_seconds) == 0;
}
__setup("nixamura.report=", nxm_report_setup);

/* nixamura.report_used=1: also name every entry that has been used. */
static bool report_used;

static int __init nxm_report_used_setup(char *arg)
{
	return kstrtobool(arg, &report_used) == 0;
}
__setup("nixamura.report_used=", nxm_report_used_setup);

static void nxm_report(struct work_struct *work);
static DECLARE_DELAYED_WORK(nxm_report_work, nxm_report);

static void nxm_report(struct work_struct *work)
{
	unsigned long hits = 0, misses = 0;
	unsigned long kind_hits = 0, kind_misses = 0;
	unsigned int used = 0;

	for (unsigned int i = 0; i < nxm_sc_count; i++) {
		unsigned long h = READ_ONCE(nxm_sc_hits[i]), m = READ_ONCE(nxm_sc_misses[i]);

		hits += h;
		misses += m;
		used += h != 0;
		if (report_used && h)
			pr_info("nixamura: entry %s: %lu hits\n", nxm_sc_names[i], h);
		if (nxm_measuring() && READ_ONCE(nxm_sc_timed[i]))
			pr_info("nixamura: cost %u %s: %lu calls %lu ns\n", i, nxm_sc_names[i],
				READ_ONCE(nxm_sc_timed[i]), READ_ONCE(nxm_sc_cost[i]));
		if (m)
			pr_warn("nixamura: specialized call %s missed %lu times (%lu hits)\n",
				nxm_sc_names[i], m, h);
	}
#ifdef CONFIG_NF_CONNTRACK
	pr_info("nixamura: firewall: %ld packets accepted, %ld dropped\n",
		atomic_long_read(&nxm_fw_accepted), atomic_long_read(&nxm_fw_dropped));
#endif
	pr_info("nixamura: specialized calls: %lu hits, %lu misses, %u of %u entries used\n",
		hits, misses, used, nxm_sc_count);
	for (unsigned int i = 0; i < nxm_sc_count; i++) {
		kind_hits += READ_ONCE(nxm_kind_hits[i]);
		kind_misses += READ_ONCE(nxm_kind_misses[i]);
	}
	pr_info("nixamura: descriptor kinds: %lu calls took a recipe, %lu fell back\n",
		kind_hits, kind_misses);
	pr_info("nixamura: fixed paths: %lu opens without a path walk, %lu reads from kernel data\n",
		READ_ONCE(nxm_fixed_opens), READ_ONCE(nxm_fixed_reads));
	schedule_delayed_work(&nxm_report_work, report_seconds * HZ);
}

static int __init nxm_report_init(void)
{
	if (report_seconds)
		schedule_delayed_work(&nxm_report_work, report_seconds * HZ);
	return 0;
}
late_initcall(nxm_report_init);
