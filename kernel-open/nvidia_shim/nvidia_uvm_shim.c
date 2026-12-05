// SPDX-License-Identifier: MIT
// Presence marker only. nvidia-modprobe -u (run by libcuda) tests
// /sys/module/nvidia_uvm/initstate before libcuda opens the UVM node, and the
// Rust driver serves UVM from nvidia_rs. libcuda needs /dev/nvidia-uvm to exist
// (or nvidia-uvm in /proc/devices); this module does not add it to /proc/devices,
// so the udev rule provides the node. It owns no hardware and exports nothing.
#include <linux/init.h>
#include <linux/module.h>

static int __init nvidia_uvm_shim_init(void)
{
	return 0;
}

static void __exit nvidia_uvm_shim_exit(void)
{
}

module_init(nvidia_uvm_shim_init);
module_exit(nvidia_uvm_shim_exit);
MODULE_LICENSE("Dual MIT/GPL");
MODULE_DESCRIPTION("sysfs presence marker for nvidia_rs UVM; no hardware access");
