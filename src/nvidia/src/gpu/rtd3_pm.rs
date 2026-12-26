//! Runtime D3 (`RTD3`) & S3/S4 Suspend-Resume VRAM Preservation (`RMForceRtd3D3Hot`).
//!
//! Tracks active GPU power states (`D0`, `D3Hot`, `D3Cold`, `S3Suspended`), manages
//! VRAM self-refresh vs sysmem evacuation budgets, and records saved allocation extents
//! so active CUDA/display buffers survive system sleep and resume cleanly.

use nv_rs_abi::NvStatus;

/// PCIe & NVIDIA power state of a GPU.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GpuPowerState {
    D0Active,
    D3Hot,
    D3Cold,
    S3Suspended,
}

/// Strategy used to preserve VRAM across sleep/RTD3.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VramPreservationMode {
    None,
    SelfRefresh,
    EvacuateToSysmem,
}

/// One saved VRAM extent queued for S3/RTD3 evacuation and restore.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SavedVramExtent {
    pub vram_offset: u64,
    pub sysmem_token: u64,
    pub size_bytes: u64,
}

/// `NVreg_DynamicPowerManagement` values (`nv-reg.h`: NEVER/COARSE/FINE/DEFAULT).
pub const DPM_REGKEY_NEVER: u32 = 0;
pub const DPM_REGKEY_COARSE: u32 = 1;
pub const DPM_REGKEY_FINE: u32 = 2;
pub const DPM_REGKEY_DEFAULT: u32 = 3;
/// `nvp->dynamic_power.regkey` before `rm_init_dynamic_power_management` runs (`-1`).
pub const DPM_REGKEY_UNSET: u32 = u32::MAX;

/// `nvp->dynamic_power.mode` (`OBJ + 0x1f0`): `NV_DYNAMIC_PM_NEVER/COARSE/FINE`.
#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rtd3Mode {
    Never = 0,
    Coarse = 1,
    Fine = 2,
}

impl Rtd3Mode {
    pub const fn from_u32(raw: u32) -> Self {
        match raw {
            1 => Self::Coarse,
            2 => Self::Fine,
            _ => Self::Never,
        }
    }
}

/// Platform facts `rm_init_dynamic_power_management` (580.178.04 `0x107070`) reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rtd3Platform {
    /// `NV_PMC_BOOT_42`; bits `[29:20]` are compared against `0x171` (GA102+).
    pub boot42: u32,
    /// `nv_is_chassis_notebook` (SMBIOS chassis type 9 or 10).
    pub notebook: bool,
    /// `nv_acpi_is_battery_present`.
    pub battery: bool,
    /// `nv_acpi_power_resource_method_present` on the upstream bridge (bare metal) or
    /// on the GPU itself (under a hypervisor).
    pub pr3: bool,
    /// `nv_dynamic_power_available` (the PCI sysfs config file could be opened).
    pub available: bool,
}

/// Result of the stock RTD3 init decision.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rtd3Config {
    pub regkey: u32,
    pub mode: Rtd3Mode,
    /// `nv_allow_runtime_suspend` is called (fine-grained chosen by the default regkey).
    pub allow_runtime_suspend: bool,
}

/// Mirrors `rm_init_dynamic_power_management` for a non-Tegra dGPU: the default regkey
/// picks fine-grained only on GA102+ notebooks/battery systems; any mode needs the PCI
/// config file and `_PR3`; unknown regkey values fall back to NEVER.
pub const fn rtd3_init_policy(regkey: u32, platform: Rtd3Platform) -> Rtd3Config {
    let mut requested = regkey;
    if regkey == DPM_REGKEY_DEFAULT {
        let chip = (platform.boot42 >> 20) & 0x3ff;
        requested = if chip > 0x171 && (platform.notebook || platform.battery) {
            DPM_REGKEY_FINE
        } else {
            DPM_REGKEY_NEVER
        };
    }
    if !platform.available || !platform.pr3 {
        requested = DPM_REGKEY_NEVER;
    }
    let mode = match requested {
        DPM_REGKEY_COARSE => Rtd3Mode::Coarse,
        DPM_REGKEY_FINE => Rtd3Mode::Fine,
        _ => Rtd3Mode::Never,
    };
    Rtd3Config {
        regkey,
        mode,
        allow_runtime_suspend: matches!(mode, Rtd3Mode::Fine) && regkey == DPM_REGKEY_DEFAULT,
    }
}

/// What probe arms for one GPU (stock divergence SD-83). `rtd3_enable` arms and allows runtime PM on every chip.
/// Without it only an explicit mode 1 or 2 arms it, as stock, and the default mode does not. An armed GPU is always
/// coarse-grained: it does not suspend while a client has it open. `NVreg_DynamicPowerManagement=0` wins over all.
pub const fn rtd3_arm_policy(regkey: u32, rtd3_enable: bool, platform: Rtd3Platform) -> Rtd3Config {
    let explicit = matches!(regkey, DPM_REGKEY_COARSE | DPM_REGKEY_FINE);
    let armed = if rtd3_enable {
        platform.available && (explicit || regkey == DPM_REGKEY_DEFAULT)
    } else {
        explicit && !matches!(rtd3_init_policy(regkey, platform).mode, Rtd3Mode::Never)
    };
    Rtd3Config {
        regkey,
        mode: if armed {
            Rtd3Mode::Coarse
        } else {
            Rtd3Mode::Never
        },
        allow_runtime_suspend: armed && rtd3_enable,
    }
}

/// `NVreg_DynamicPowerManagementVideoMemoryThreshold` (MiB) to bytes; values above
/// 1024 clamp to 1024 MiB as in `rm_init_dynamic_power_management`.
pub const fn vram_threshold_bytes(threshold_mb: u32) -> u64 {
    let mb = if threshold_mb > 1024 {
        1024
    } else {
        threshold_mb
    };
    (mb as u64) << 20
}

/// `Runtime D3 status` string chosen by `rm_get_power_info` (`0x108a90`).
pub const fn rtd3_status_str(mode: Rtd3Mode, regkey: u32) -> &'static [u8] {
    match mode {
        Rtd3Mode::Fine => b"Enabled (fine-grained)\0",
        Rtd3Mode::Coarse => b"Enabled (coarse-grained)\0",
        Rtd3Mode::Never => match regkey {
            DPM_REGKEY_NEVER => b"Disabled\0",
            DPM_REGKEY_DEFAULT => b"Disabled by default\0",
            _ => b"Not supported\0",
        },
    }
}

/// `Video Memory` string of `rm_get_power_info`: `Off` while the GPU is powered down.
pub const fn vidmem_status_str(powered_off: bool) -> &'static [u8] {
    if powered_off {
        b"Off\0"
    } else {
        b"Active\0"
    }
}

/// Per-GPU RTD3 & S3/S4 power management controller.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rtd3PmController {
    pub state: GpuPowerState,
    pub force_d3hot: bool,
    pub vram_threshold_bytes: u64,
    pub preservation_mode: VramPreservationMode,
    pub saved_extents: [Option<SavedVramExtent>; 32],
    pub suspend_count: u32,
}

impl Default for Rtd3PmController {
    fn default() -> Self {
        Self::new()
    }
}

impl Rtd3PmController {
    pub const fn new() -> Self {
        Self::with_threshold(200 * 1024 * 1024) // 200 MiB stock RTD3 threshold
    }

    pub const fn with_threshold(vram_threshold_bytes: u64) -> Self {
        Self {
            state: GpuPowerState::D0Active,
            force_d3hot: false,
            vram_threshold_bytes,
            preservation_mode: VramPreservationMode::None,
            saved_extents: [None; 32],
            suspend_count: 0,
        }
    }

    /// Chooses whether RTD3 can enter D3Cold/D3Hot given `used_vram_bytes` and `active_clients`.
    pub fn evaluate_rtd3_entry(
        &mut self,
        used_vram_bytes: u64,
        active_clients: u32,
    ) -> Result<GpuPowerState, NvStatus> {
        if self.state != GpuPowerState::D0Active || active_clients > 0 {
            return Err(NvStatus(0x63)); // NV_ERR_STATE_IN_USE
        }
        if used_vram_bytes > self.vram_threshold_bytes {
            self.preservation_mode = VramPreservationMode::SelfRefresh;
            self.state = GpuPowerState::D3Hot;
        } else {
            self.preservation_mode = VramPreservationMode::EvacuateToSysmem;
            self.state = if self.force_d3hot {
                GpuPowerState::D3Hot
            } else {
                GpuPowerState::D3Cold
            };
        }
        self.suspend_count = self.suspend_count.saturating_add(1);
        Ok(self.state)
    }

    /// Registers a VRAM extent to be evacuated to sysmem before S3/D3Cold.
    pub fn record_saved_extent(
        &mut self,
        vram_offset: u64,
        sysmem_token: u64,
        size_bytes: u64,
    ) -> NvStatus {
        if size_bytes == 0 || sysmem_token == 0 {
            return NvStatus(0x1f);
        }
        for slot in self.saved_extents.iter_mut() {
            if slot.is_none() {
                *slot = Some(SavedVramExtent {
                    vram_offset,
                    sysmem_token,
                    size_bytes,
                });
                return NvStatus::OK;
            }
        }
        NvStatus(0x1a)
    }

    /// Transitions GPU into S3 system suspend.
    pub fn enter_s3(&mut self) -> NvStatus {
        if self.state == GpuPowerState::S3Suspended {
            return NvStatus(0x40);
        }
        self.preservation_mode = VramPreservationMode::EvacuateToSysmem;
        self.state = GpuPowerState::S3Suspended;
        self.suspend_count = self.suspend_count.saturating_add(1);
        NvStatus::OK
    }

    /// Restores GPU to `D0Active` and returns how many saved VRAM extents must be restored.
    pub fn resume_to_d0(&mut self) -> usize {
        self.state = GpuPowerState::D0Active;
        self.preservation_mode = VramPreservationMode::None;
        let mut count = 0usize;
        for slot in self.saved_extents.iter_mut() {
            if slot.is_some() {
                *slot = None;
                count += 1;
            }
        }
        count
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rtd3_and_s3_vram_preservation_transitions_work() {
        let mut pm = Rtd3PmController::new();
        assert_eq!(pm.evaluate_rtd3_entry(0, 1), Err(NvStatus(0x63)));
        assert_eq!(
            pm.evaluate_rtd3_entry(16 * 1024 * 1024, 0).unwrap(),
            GpuPowerState::D3Cold
        );
        assert_eq!(pm.resume_to_d0(), 0);

        pm.force_d3hot = true;
        assert_eq!(
            pm.evaluate_rtd3_entry(16 * 1024 * 1024, 0).unwrap(),
            GpuPowerState::D3Hot
        );
        assert_eq!(pm.resume_to_d0(), 0);

        assert_eq!(
            pm.record_saved_extent(0x1000_0000, 0xabcd, 4096),
            NvStatus::OK
        );
        assert_eq!(pm.enter_s3(), NvStatus::OK);
        assert_eq!(pm.resume_to_d0(), 1);
        assert_eq!(pm.state, GpuPowerState::D0Active);
    }

    const GA102: u32 = 0x172 << 20;
    const GV100: u32 = 0x140 << 20;
    const GA100: u32 = 0x170 << 20;
    fn plat(boot42: u32, notebook: bool, battery: bool, pr3: bool) -> Rtd3Platform {
        Rtd3Platform {
            boot42,
            notebook,
            battery,
            pr3,
            available: true,
        }
    }

    #[test]
    fn default_regkey_matches_stock_auto_rules() {
        // Server GV100 / GA100, or any desktop chassis: disabled by default.
        for b in [GV100, GA100, GA102] {
            let c = rtd3_init_policy(DPM_REGKEY_DEFAULT, plat(b, false, false, true));
            assert_eq!(c.mode, Rtd3Mode::Never);
            assert!(!c.allow_runtime_suspend);
            assert_eq!(rtd3_status_str(c.mode, c.regkey), b"Disabled by default\0");
        }
        assert_eq!(
            rtd3_init_policy(DPM_REGKEY_DEFAULT, plat(GV100, true, true, true)).mode,
            Rtd3Mode::Never
        );
        // GA102+ notebook or battery with _PR3: fine-grained and runtime suspend allowed.
        for (nb, bat) in [(true, false), (false, true)] {
            let c = rtd3_init_policy(DPM_REGKEY_DEFAULT, plat(GA102, nb, bat, true));
            assert_eq!(c.mode, Rtd3Mode::Fine);
            assert!(c.allow_runtime_suspend);
        }
        // No _PR3 (VFIO guest without ACPI power resources) or no sysfs config: never.
        assert_eq!(
            rtd3_init_policy(DPM_REGKEY_DEFAULT, plat(GA102, true, true, false)).mode,
            Rtd3Mode::Never
        );
        let mut p = plat(GA102, true, true, true);
        p.available = false;
        assert_eq!(
            rtd3_init_policy(DPM_REGKEY_DEFAULT, p).mode,
            Rtd3Mode::Never
        );
    }

    #[test]
    fn explicit_regkeys_need_pr3_and_never_auto_allow() {
        let c = rtd3_init_policy(DPM_REGKEY_COARSE, plat(GV100, false, false, true));
        assert_eq!((c.mode, c.allow_runtime_suspend), (Rtd3Mode::Coarse, false));
        assert_eq!(
            rtd3_status_str(c.mode, c.regkey),
            b"Enabled (coarse-grained)\0"
        );
        let c = rtd3_init_policy(DPM_REGKEY_FINE, plat(GV100, false, false, true));
        assert_eq!((c.mode, c.allow_runtime_suspend), (Rtd3Mode::Fine, false));
        assert_eq!(
            rtd3_status_str(c.mode, c.regkey),
            b"Enabled (fine-grained)\0"
        );
        let c = rtd3_init_policy(DPM_REGKEY_FINE, plat(GA102, true, true, false));
        assert_eq!(c.mode, Rtd3Mode::Never);
        assert_eq!(rtd3_status_str(c.mode, c.regkey), b"Not supported\0");
        let c = rtd3_init_policy(DPM_REGKEY_NEVER, plat(GA102, true, true, true));
        assert_eq!(rtd3_status_str(c.mode, c.regkey), b"Disabled\0");
        let c = rtd3_init_policy(7, plat(GA102, true, true, true));
        assert_eq!(rtd3_status_str(c.mode, c.regkey), b"Not supported\0");
        assert_eq!(
            rtd3_status_str(Rtd3Mode::Never, DPM_REGKEY_UNSET),
            b"Not supported\0"
        );
    }

    #[test]
    fn arm_policy_table() {
        const ARMED: (Rtd3Mode, bool) = (Rtd3Mode::Coarse, false);
        const ALLOWED: (Rtd3Mode, bool) = (Rtd3Mode::Coarse, true);
        const OFF: (Rtd3Mode, bool) = (Rtd3Mode::Never, false);
        // regkey, without rtd3_enable, with it. The platform is the one stock enables by default on.
        for (regkey, plain, enabled) in [
            (0, OFF, OFF),
            (1, ARMED, ALLOWED),
            (2, ARMED, ALLOWED),
            (3, OFF, ALLOWED),
            (7, OFF, OFF),
        ] {
            for (rtd3_enable, want) in [(false, plain), (true, enabled)] {
                let mut platform = plat(GA102, true, true, true);
                let c = rtd3_arm_policy(regkey, rtd3_enable, platform);
                assert_eq!(
                    (c.mode, c.allow_runtime_suspend),
                    want,
                    "{regkey} {rtd3_enable}"
                );
                // A diagnostic-only GPU, or no usable runtime PM.
                platform.available = false;
                let c = rtd3_arm_policy(regkey, rtd3_enable, platform);
                assert_eq!(
                    (c.mode, c.allow_runtime_suspend),
                    OFF,
                    "{regkey} {rtd3_enable}"
                );
            }
        }
        // rtd3_enable needs neither a chip nor `_PR3`; an explicit mode needs `_PR3`.
        let bare = plat(GV100, false, false, false);
        assert_eq!(rtd3_arm_policy(3, true, bare).mode, Rtd3Mode::Coarse);
        assert_eq!(rtd3_arm_policy(1, false, bare).mode, Rtd3Mode::Never);
        let c = rtd3_arm_policy(2, false, plat(GV100, false, false, true));
        assert_eq!(
            rtd3_status_str(c.mode, c.regkey),
            b"Enabled (coarse-grained)\0"
        );
    }

    #[test]
    fn vram_threshold_and_vidmem_strings() {
        assert_eq!(vram_threshold_bytes(200), 200 << 20);
        assert_eq!(vram_threshold_bytes(1024), 1 << 30);
        assert_eq!(vram_threshold_bytes(5000), 1 << 30);
        assert_eq!(vram_threshold_bytes(0), 0);
        assert_eq!(vidmem_status_str(false), b"Active\0");
        assert_eq!(vidmem_status_str(true), b"Off\0");
        let mut pm = Rtd3PmController::with_threshold(vram_threshold_bytes(200));
        assert_eq!(
            pm.evaluate_rtd3_entry((200 << 20) + 1, 0),
            Ok(GpuPowerState::D3Hot)
        );
        assert_eq!(pm.preservation_mode, VramPreservationMode::SelfRefresh);
        pm.resume_to_d0();
        assert_eq!(
            pm.evaluate_rtd3_entry(200 << 20, 0),
            Ok(GpuPowerState::D3Cold)
        );
        assert_eq!(pm.preservation_mode, VramPreservationMode::EvacuateToSysmem);
    }
}
