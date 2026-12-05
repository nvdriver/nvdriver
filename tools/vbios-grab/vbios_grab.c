// SPDX-License-Identifier: GPL-2.0
/*
 * Read-only grab of the live GPU VBIOS image (BAR0 NV_PROM_DATA), the nine
 * GV100 fuse words, and the stock PMU super-surface window (PCI resource 3).
 * No config-space write, no register write, no reset.
 */
#include <linux/module.h>
#include <linux/pci.h>
#include <linux/io.h>
#include <linux/vmalloc.h>
#include <linux/debugfs.h>
#include <linux/kernel.h>

#define PROM_OFF 0x300000UL
#define PROM_LEN 0x80000UL
#define SURF_BAR 3
#define SURF_OFF 0x8000UL
#define SURF_LEN 0x207a00UL
#define FINGERPRINT_BYTES (9 * 4)

static char *pci_target = "0000:03:00.0";
module_param(pci_target, charp, 0444);
MODULE_PARM_DESC(pci_target, "PCI BDF to read (default 0000:03:00.0)");

static const u32 fp_regs[9] = {
	0x021650, 0x021654, 0x021658, 0x02165c, 0x021660,
	0x021664, 0x021668, 0x02162c, 0x02164c,
};

static struct pci_dev *g_pdev;
static void __iomem *g_bar0;
static void __iomem *g_surf;
static u8 *g_buf;
static u8 *g_fbuf;
static u8 *g_sbuf;
static struct debugfs_blob_wrapper g_blob;
static struct debugfs_blob_wrapper g_fblob;
static struct debugfs_blob_wrapper g_sblob;
static struct dentry *g_dent;
static struct dentry *g_fdent;
static struct dentry *g_sdent;

static int __init vbios_grab_init(void)
{
	unsigned int domain, bus, dev, fn, i;

	if (sscanf(pci_target, "%x:%x:%x.%x", &domain, &bus, &dev, &fn) != 4)
		return -EINVAL;
	g_pdev = pci_get_domain_bus_and_slot(domain, bus, PCI_DEVFN(dev, fn));
	if (!g_pdev)
		return -ENODEV;

	if (pci_resource_len(g_pdev, 0) < PROM_OFF + PROM_LEN)
		goto fail_pdev;
	g_bar0 = pci_iomap(g_pdev, 0, 0);
	if (!g_bar0)
		goto fail_pdev;

	g_buf = vmalloc(PROM_LEN);
	g_fbuf = vmalloc(FINGERPRINT_BYTES);
	if (!g_buf || !g_fbuf)
		goto fail_bar0;
	for (i = 0; i < PROM_LEN; i += 4) {
		u32 v = readl(g_bar0 + PROM_OFF + i);

		memcpy(g_buf + i, &v, 4);
	}
	g_blob.data = g_buf;
	g_blob.size = PROM_LEN;
	g_dent = debugfs_create_blob("vbios_prom", 0400, NULL, &g_blob);

	for (i = 0; i < 9; i++) {
		u32 v = readl(g_bar0 + fp_regs[i]);

		memcpy(g_fbuf + i * 4, &v, 4);
	}
	g_fblob.data = g_fbuf;
	g_fblob.size = FINGERPRINT_BYTES;
	g_fdent = debugfs_create_blob("fingerprint", 0400, NULL, &g_fblob);

	/* Resource 3 is the PMU super-surface aperture; the stock groups and
	 * the class-5 V/F status sit at +0x8000, the seed offsets are relative
	 * to that base. */
	if (pci_resource_len(g_pdev, SURF_BAR) >= SURF_OFF + SURF_LEN) {
		g_surf = pci_iomap_range(g_pdev, SURF_BAR, SURF_OFF, SURF_LEN);
		if (g_surf) {
			g_sbuf = vmalloc(SURF_LEN);
			if (g_sbuf) {
				for (i = 0; i < SURF_LEN; i += 4) {
					u32 v = readl(g_surf + i);

					memcpy(g_sbuf + i, &v, 4);
				}
				g_sblob.data = g_sbuf;
				g_sblob.size = SURF_LEN;
				g_sdent = debugfs_create_blob("bar2_surface", 0400,
							      NULL, &g_sblob);
			}
		}
	}

	pr_info("vbios_grab: %s prom=%u fingerprint=%u surf=%u (debugfs %s/%s/%s)\n",
		pci_target, PROM_LEN, FINGERPRINT_BYTES, SURF_LEN,
		g_dent ? "vbios_prom" : "no", g_fdent ? "fingerprint" : "no",
		g_sdent ? "bar2_surface" : "no");
	return 0;

fail_bar0:
	vfree(g_fbuf);
	vfree(g_buf);
	pci_iounmap(g_pdev, g_bar0);
	g_bar0 = NULL;
fail_pdev:
	pci_dev_put(g_pdev);
	g_pdev = NULL;
	return -ENOMEM;
}

static void __exit vbios_grab_exit(void)
{
	debugfs_remove(g_sdent);
	debugfs_remove(g_fdent);
	debugfs_remove(g_dent);
	vfree(g_sbuf);
	vfree(g_fbuf);
	vfree(g_buf);
	if (g_surf)
		pci_iounmap(g_pdev, g_surf);
	if (g_bar0)
		pci_iounmap(g_pdev, g_bar0);
	if (g_pdev)
		pci_dev_put(g_pdev);
}

module_init(vbios_grab_init);
module_exit(vbios_grab_exit);
MODULE_LICENSE("GPL");
MODULE_DESCRIPTION("Read-only GV100 VBIOS/fuse/super-surface grab");
