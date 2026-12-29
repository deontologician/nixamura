// SPDX-License-Identifier: GPL-2.0
/*
 * nixamura.report=<seconds> on the kernel command line: every that many
 * seconds, print what the compiled firewall did with packets.
 *
 * The counters are for measurement, not accounting.
 */
#include <linux/atomic.h>
#include <linux/init.h>
#include <linux/kernel.h>
#include <linux/kstrtox.h>
#include <linux/nixamura.h>
#include <linux/workqueue.h>

#ifdef CONFIG_NF_CONNTRACK
/* What the compiled firewall (nixamura.h, closure.c) did with packets. */
atomic_long_t nxm_fw_accepted, nxm_fw_dropped;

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
	pr_info("nixamura: firewall: %ld packets accepted, %ld dropped\n",
		atomic_long_read(&nxm_fw_accepted), atomic_long_read(&nxm_fw_dropped));
	schedule_delayed_work(&nxm_report_work, report_seconds * HZ);
}

static int __init nxm_report_init(void)
{
	if (report_seconds)
		schedule_delayed_work(&nxm_report_work, report_seconds * HZ);
	return 0;
}
late_initcall(nxm_report_init);
#endif
