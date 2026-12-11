// SPDX-License-Identifier: GPL-2.0
/*
 * nixamura.report=<seconds> on the kernel command line: every that many
 * seconds, print how often the specialized system call entries were used
 * and how often one found its constants wrong and took the ordinary path.
 *
 * A miss is the guard on a call-site assumption firing. Misses cost speed,
 * not correctness, but any miss means the analysis said something about a
 * call site that did not hold, so they are named one by one.
 *
 * The counters are plain words updated without locking: totals can be a
 * little short under contention. They are for measurement, not accounting.
 */
#include <linux/init.h>
#include <linux/kernel.h>
#include <linux/kstrtox.h>
#include <linux/nixamura.h>
#include <linux/ptrace.h>
#include <linux/workqueue.h>

extern unsigned long nxm_fixed_opens, nxm_fixed_reads;
extern unsigned long nxm_sc_hits[];
extern unsigned long nxm_sc_misses[];
extern const char *const nxm_sc_names[];

static unsigned int report_seconds;

static int __init nxm_report_setup(char *arg)
{
	return kstrtouint(arg, 0, &report_seconds) == 0;
}
__setup("nixamura.report=", nxm_report_setup);

static void nxm_report(struct work_struct *work);
static DECLARE_DELAYED_WORK(nxm_report_work, nxm_report);

static void nxm_report(struct work_struct *work)
{
	unsigned long hits = 0, misses = 0;
	unsigned int used = 0;

	for (unsigned int i = 0; i < nxm_sc_count; i++) {
		unsigned long h = READ_ONCE(nxm_sc_hits[i]), m = READ_ONCE(nxm_sc_misses[i]);

		hits += h;
		misses += m;
		used += h != 0;
		if (m)
			pr_warn("nixamura: specialized call %s missed %lu times (%lu hits)\n",
				nxm_sc_names[i], m, h);
	}
	pr_info("nixamura: specialized calls: %lu hits, %lu misses, %u of %u entries used\n",
		hits, misses, used, nxm_sc_count);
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

/*
 * The snapshot boot's call-site tracing (see include/linux/nixamura.h).
 * Nothing switches it on yet.
 */
DEFINE_STATIC_KEY_FALSE(nxm_trace_key);

void nxm_trace(const struct pt_regs *regs, int nr, int special)
{
}
