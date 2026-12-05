// SPDX-License-Identifier: MIT
// Presence marker only. NVML and libcuda test /sys/module/nvidia/initstate
// before they open any device node, and the Rust driver is named nvidia_rs.
// This module owns no hardware, exports nothing and registers no devices.
#include <linux/init.h>
#include <linux/module.h>

static int __init nvidia_shim_init(void)
{
	return 0;
}

static void __exit nvidia_shim_exit(void)
{
}

module_init(nvidia_shim_init);
module_exit(nvidia_shim_exit);
MODULE_LICENSE("Dual MIT/GPL");
MODULE_DESCRIPTION("sysfs presence marker for nvidia_rs; no hardware access");
