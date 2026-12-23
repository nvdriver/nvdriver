/* SPDX-License-Identifier: MIT */
#ifndef NV_RS_PCI_DRIVER_H
#define NV_RS_PCI_DRIVER_H
int nv_rs_pci_driver_register(void);
void nv_rs_pci_driver_unregister(void);
void nv_rs_pci_notify_boot_ended(void);

/* System suspend/resume coordination behind /proc/driver/nvidia/{suspend,suspend_depth}
 * (stock nv.c nv_set_system_power_state / nv_suspend_devices / nv_resume_devices). */
#define NV_RS_SYSTEM_PM_ACTION_HIBERNATE 0u
#define NV_RS_SYSTEM_PM_ACTION_STANDBY   1u
#define NV_RS_SYSTEM_PM_DEPTH_DEFAULT    0u
#define NV_RS_SYSTEM_PM_DEPTH_MODESET    1u
#define NV_RS_SYSTEM_PM_DEPTH_UVM        2u
int nv_rs_system_pm_suspend(u32 action, u32 depth);
int nv_rs_system_pm_resume(void);
#endif
