// SPDX-License-Identifier: GPL-2.0
/*
 * Read-only poller for the stock PMU super-surface (PCI resource 3).
 *
 * The group `surface` values are relative to the super-surface; the BAR2
 * address is `surface_cpu + surface`.  Wait for the class-0x25 header at a
 * page-aligned base, then take 48 snapshots at ~100 us so the filled entries
 * are caught before the driver clears the group.  The thread never returns
 * on its own: the module exit stops it with kthread_stop.
 */
#include <linux/module.h>
#include <linux/pci.h>
#include <linux/io.h>
#include <linux/vmalloc.h>
#include <linux/debugfs.h>
#include <linux/kthread.h>
#include <linux/delay.h>
#include <linux/ktime.h>

#define SURF_BAR	3
#define MAP_LEN		0x80000UL
#define PRIMARY_OFF	0x3c8c0U
#define COPY_OFF	0x41d20U
#define ADDRESS_OFF	0x10600U
#define PRIMARY_LEN	0x220U
#define COPY_LEN	0x410U
#define SNAP_LEN	(PRIMARY_LEN + COPY_LEN)
#define BASE_MIN	0x1000U
#define BASE_MAX	0x10000U
#define BASE_STEP	0x1000U
#define NSNAPS		48
#define POLL_NS		30000000000ULL

struct snap {
	u32 seq;
	u64 ktime;
	u8 data[SNAP_LEN];
} __attribute__((packed));

struct poll_out {
	u32 magic;
	u32 found;
	u32 base;
	u32 count;
	struct snap snaps[NSNAPS];
} __attribute__((packed));

#define POLL_MAGIC 0x42325031 /* "B2P1" */

static struct pci_dev *g_pdev;
static void __iomem *g_base;
static struct task_struct *g_task;
static struct poll_out *g_out;
static struct debugfs_blob_wrapper g_blob;
static struct dentry *g_dent;

static void snap_at(struct snap *s, u32 base, u32 seq)
{
	unsigned int i;
	u8 *p = s->data;

	for (i = 0; i < PRIMARY_LEN; i += 4) {
		u32 v = readl(g_base + base + PRIMARY_OFF + i);

		memcpy(p + i, &v, 4);
	}
	p += PRIMARY_LEN;
	for (i = 0; i < COPY_LEN; i += 4) {
		u32 v = readl(g_base + base + COPY_OFF + i);

		memcpy(p + i, &v, 4);
	}
	s->seq = seq;
	s->ktime = ktime_get_ns();
}

static int poll_thread(void *unused)
{
	u64 start = ktime_get_ns();
	bool captured = false;
	bool wait_zero;
	u64 zero_start = 0;
	u32 base = 0;

	while (!kthread_should_stop()) {
		if (!captured && READ_ONCE(g_pdev->dev.driver) &&
		    pci_is_enabled(g_pdev)) {
			u32 h, a;

			if (!base) {
				for (base = BASE_MIN; base <= BASE_MAX;
				     base += BASE_STEP) {
					h = readl(g_base + base + PRIMARY_OFF);
					if (h != 0xffffffffu &&
					    ((h >> 16) & 0xff) == 0x25)
						break;
				}
				if (base > BASE_MAX) {
					base = 0;
					goto idle;
				}
				g_out->base = base;
				/* A header already here is from the previous
				 * init: wait for the fresh INIT to zero it. */
				h = readl(g_base + base + PRIMARY_OFF);
				a = readl(g_base + base + ADDRESS_OFF);
				wait_zero = ((h >> 16) & 0xff) == 0x25 ||
					    (a != 0 && a != 0xffffffffu);
				if (wait_zero)
					zero_start = ktime_get_ns();
			}
			h = readl(g_base + base + PRIMARY_OFF);
			a = readl(g_base + base + ADDRESS_OFF);
			if (wait_zero) {
				if (h == 0 || a == 0)
					wait_zero = false;
				else if (ktime_get_ns() - zero_start > 5000000000ULL)
					wait_zero = false;
				else
					goto idle;
			}
			if (h != 0xffffffffu && ((h >> 16) & 0xff) == 0x25) {
				g_out->found = 1;
				for (g_out->count = 0; g_out->count < NSNAPS;
				     g_out->count++) {
					snap_at(&g_out->snaps[g_out->count], base,
						g_out->count + 1);
					if (g_out->count + 1 < NSNAPS) {
						usleep_range(100, 120);
						if (kthread_should_stop())
							break;
					}
				}
				pr_info("bar2_poll2: fresh class 0x25 base %#x hdr %08x, %u snaps\n",
					base, h, g_out->count);
				captured = true;
			}
		}
idle:
		if (!captured && ktime_get_ns() - start > POLL_NS)
			captured = true; /* stop scanning, keep the thread alive */
		msleep(1);
	}
	return 0;
}

static int __init bar2_poll_init(void)
{
	g_pdev = pci_get_domain_bus_and_slot(0, 0x02, 0);
	if (!g_pdev)
		return -ENODEV;
	if (pci_resource_len(g_pdev, SURF_BAR) < MAP_LEN)
		goto put;
	g_base = pci_iomap_range(g_pdev, SURF_BAR, 0, MAP_LEN);
	if (!g_base)
		goto put;
	g_out = vmalloc(sizeof(*g_out));
	if (!g_out)
		goto unmap;
	memset(g_out, 0, sizeof(*g_out));
	g_out->magic = POLL_MAGIC;
	g_blob.data = g_out;
	g_blob.size = sizeof(*g_out);
	g_dent = debugfs_create_blob("bar2_poll2", 0400, NULL, &g_blob);
	g_task = kthread_run(poll_thread, NULL, "bar2_poll2");
	if (IS_ERR(g_task)) {
		g_task = NULL;
		goto drop;
	}
	pr_info("bar2_poll2: scanning bases %#x..%#x\n", BASE_MIN, BASE_MAX);
	return 0;
drop:
	debugfs_remove(g_dent);
	g_dent = NULL;
	vfree(g_out);
	g_out = NULL;
unmap:
	pci_iounmap(g_pdev, g_base);
	g_base = NULL;
put:
	pci_dev_put(g_pdev);
	g_pdev = NULL;
	return -ENOMEM;
}

static void __exit bar2_poll_exit(void)
{
	u32 found = g_out ? g_out->found : 0;
	u32 base = g_out ? g_out->base : 0;
	u32 count = g_out ? g_out->count : 0;

	if (g_task)
		kthread_stop(g_task);
	debugfs_remove(g_dent);
	vfree(g_out);
	g_out = NULL;
	if (g_base)
		pci_iounmap(g_pdev, g_base);
	pci_dev_put(g_pdev);
	pr_info("bar2_poll2: unloaded (found=%u base=%#x snaps=%u)\n",
		found, base, count);
}

module_init(bar2_poll_init);
module_exit(bar2_poll_exit);

MODULE_LICENSE("GPL");
MODULE_DESCRIPTION("Read-only PMU super-surface poller");
