//! **Superseded (2026-12-04).** The 580.178.04 VFIO trace (issue #136)
//! and the `_nv017931rm` class map show the real PMU units are `0x14`
//! THERM, `0x0d` CLK, `0x13` PERF and `0x0e` VOLT. The `0x0b/0x08/0x0c`
//! IDs below came from a speculative `rmpmucmdif.h` reading and do not
//! match the binary; do not build RPCs from them. Use `pmu_therm_clk`
//! and `pmu_volt` for the confirmed builders.
//!
//! Full GV100 PMU Task Stack scaffold (`VFE` -> `THERM` -> `VOLT` ->
//! `CLK` -> `PMGR` -> `PERF`).

use crate::gpu::pmu_pmgr::{FUNC_PMGR_LOAD, UNIT_PMGR};
use crate::gpu::pmu_volt::{
    clamp_safe_volt_uv, target_volt_uv_for_ndiv, BOOT_VOLT_UV, FUNC_VOLT_LOAD, MAX_VOLT_STEP_UV,
    UNIT_VOLT,
};
use nv_rs_abi::NvStatus;

/// Old scaffold IDs from a speculative `rmpmucmdif.h` reading. The trace
/// shows THERM `0x14` and CLK `0x0d`; these values are retained only for
/// the unported scaffold and must not reach an RPC.
pub const UNIT_CLK: u8 = 0x0c;
pub const UNIT_PERF: u8 = 0x13;
pub const UNIT_THERM: u8 = 0x08;
pub const UNIT_VFE: u8 = 0x0b;

/// Standard PMU RPC function IDs for task stack load.
pub const FUNC_BOARDOBJ_GRP_CMD: u8 = 0x00;
pub const FUNC_VFE_LOAD: u8 = 0x03;
pub const FUNC_THERM_LOAD: u8 = 0x02;
pub const FUNC_CLK_LOAD: u8 = 0x02;
pub const FUNC_PERF_LOAD: u8 = 0x04;

/// Tesla V100-PCIE-32GB (250 W TDP, 100 W..250 W cap range).
/// Voyager policy: 250 W is the committed cap for this host, not the SXM2 300 W value.
pub const V100_MIN_POWER_LIMIT_MW: u32 = 100_000; // 100 W
pub const V100_DEFAULT_POWER_LIMIT_MW: u32 = 250_000; // 250 W (V100 PCIe)
pub const V100_MAX_POWER_LIMIT_MW: u32 = 250_000; // 250 W (V100 PCIe)

/// Ordered PMU initialization stages matching `580.178.04`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum PmuTaskStage {
    Vfe = 0,
    Therm = 1,
    Volt = 2,
    Clk = 3,
    Pmgr = 4,
    Perf = 5,
}

impl PmuTaskStage {
    pub const ORDER: [PmuTaskStage; 6] = [
        PmuTaskStage::Vfe,
        PmuTaskStage::Therm,
        PmuTaskStage::Volt,
        PmuTaskStage::Clk,
        PmuTaskStage::Pmgr,
        PmuTaskStage::Perf,
    ];

    pub const fn unit_id(self) -> u8 {
        match self {
            Self::Vfe => UNIT_VFE,
            Self::Perf => UNIT_PERF,
            Self::Therm => UNIT_THERM,
            Self::Volt => UNIT_VOLT,
            Self::Clk => UNIT_CLK,
            Self::Pmgr => UNIT_PMGR,
        }
    }

    pub const fn load_func_id(self) -> u8 {
        match self {
            Self::Vfe => FUNC_VFE_LOAD,
            Self::Therm => FUNC_THERM_LOAD,
            Self::Volt => FUNC_VOLT_LOAD,
            Self::Clk => FUNC_CLK_LOAD,
            Self::Pmgr => FUNC_PMGR_LOAD,
            Self::Perf => FUNC_PERF_LOAD,
        }
    }

    pub const fn bit(self) -> u8 {
        1u8 << (self as u8)
    }
}

/// Compact 16-byte PMU RPC load command envelope.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PmuLoadRpc {
    pub unit_id: u8,
    pub func_id: u8,
    pub flags: u8,
    pub flcn_status: u8,
    pub payload_size: u16,
    pub arg0: u32,
}

impl PmuLoadRpc {
    pub const fn for_stage(stage: PmuTaskStage) -> Self {
        Self {
            unit_id: stage.unit_id(),
            func_id: stage.load_func_id(),
            flags: 0,
            flcn_status: 0,
            payload_size: 0x10,
            arg0: 1, // bLoad = NV_TRUE
        }
    }

    pub fn encode(&self, out: &mut [u8; 16]) {
        out[0] = self.unit_id;
        out[1] = self.func_id;
        out[2] = self.flags;
        out[3] = self.flcn_status;
        let sz = self.payload_size.to_le_bytes();
        out[4] = sz[0];
        out[5] = sz[1];
        out[6] = 0;
        out[7] = 0;
        let a0 = self.arg0.to_le_bytes();
        out[8..12].copy_from_slice(&a0);
        out[12..16].copy_from_slice(&[0u8; 4]);
    }
}

/// One step of a safe V/F transition plan.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VfStep {
    SetVoltageUv(u32),
    SetGpcNdiv(u16),
}

/// Tracks live PMU task stack readiness, active power limit, and current V/F operating point.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PmuTaskStack {
    pub loaded_mask: u8,
    pub current_volt_uv: u32,
    pub current_gpc_ndiv: u16,
    pub power_limit_mw: u32,
    pub thermal_slowdown_temp_c: u8,
}

impl Default for PmuTaskStack {
    fn default() -> Self {
        Self::new()
    }
}

impl PmuTaskStack {
    pub const fn new() -> Self {
        Self {
            loaded_mask: 0,
            current_volt_uv: BOOT_VOLT_UV,
            current_gpc_ndiv: 172, // 1290.0 MHz boot-voltage safe baseline
            power_limit_mw: V100_DEFAULT_POWER_LIMIT_MW,
            thermal_slowdown_temp_c: 83,
        }
    }

    /// Marks a PMU stage loaded, enforcing strict prerequisite order (`VFE -> THERM -> VOLT -> CLK -> PMGR -> PERF`).
    pub fn mark_stage_loaded(&mut self, stage: PmuTaskStage) -> NvStatus {
        let req_mask = stage.bit().wrapping_sub(1);
        if (self.loaded_mask & req_mask) != req_mask {
            return NvStatus(0x40); // NV_ERR_INVALID_STATE
        }
        self.loaded_mask |= stage.bit();
        NvStatus::OK
    }

    /// Returns true once all 6 PMU prerequisite stages are loaded.
    pub const fn is_full_stack_ready(&self) -> bool {
        self.loaded_mask == 0x3f
    }

    /// Sets hardware power limit (`nvidia-smi -pl`) with GV100 bounds validation.
    pub fn set_power_limit_mw(&mut self, limit_mw: u32) -> NvStatus {
        if !(V100_MIN_POWER_LIMIT_MW..=V100_MAX_POWER_LIMIT_MW).contains(&limit_mw) {
            return NvStatus(0x1f); // NV_ERR_INVALID_ARGUMENT
        }
        self.power_limit_mw = limit_mw;
        NvStatus::OK
    }

    /// Builds a strict voltage-before-frequency (when ramping up) or frequency-before-voltage
    /// (when ramping down) transition plan in `<= 25 mV` voltage increments.
    ///
    /// Returns the number of steps written into `out`.
    pub fn plan_vf_transition(&self, target_ndiv: u16, out: &mut [VfStep; 16]) -> usize {
        let clamped_ndiv = target_ndiv.clamp(100, 204);
        let target_uv = clamp_safe_volt_uv(target_volt_uv_for_ndiv(clamped_ndiv));
        let mut n = 0usize;

        if clamped_ndiv >= self.current_gpc_ndiv {
            // Ramping UP: raise voltage in <= 25 mV steps BEFORE raising GPC NDIV.
            let mut v = self.current_volt_uv;
            while v < target_uv && n + 1 < out.len() {
                let next = v.saturating_add(MAX_VOLT_STEP_UV).min(target_uv);
                out[n] = VfStep::SetVoltageUv(next);
                n += 1;
                v = next;
            }
            if n < out.len() {
                out[n] = VfStep::SetGpcNdiv(clamped_ndiv);
                n += 1;
            }
        } else {
            // Ramping DOWN: lower GPC NDIV BEFORE dropping voltage.
            if n < out.len() {
                out[n] = VfStep::SetGpcNdiv(clamped_ndiv);
                n += 1;
            }
            let mut v = self.current_volt_uv;
            while v > target_uv && n < out.len() {
                let next = v.saturating_sub(MAX_VOLT_STEP_UV).max(target_uv);
                out[n] = VfStep::SetVoltageUv(next);
                n += 1;
                v = next;
            }
        }
        n
    }

    /// Commits a completed V/F transition into live state.
    pub fn commit_vf(&mut self, ndiv: u16, volt_uv: u32) {
        self.current_gpc_ndiv = ndiv;
        self.current_volt_uv = clamp_safe_volt_uv(volt_uv);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enforces_prerequisite_order_and_safe_vf_ramp() {
        let mut stack = PmuTaskStack::new();
        // Out-of-order VOLT load before VFE/THERM must fail.
        assert_eq!(stack.mark_stage_loaded(PmuTaskStage::Volt), NvStatus(0x40));
        for stage in PmuTaskStage::ORDER {
            let mut buf = [0u8; 16];
            PmuLoadRpc::for_stage(stage).encode(&mut buf);
            assert_eq!(buf[0], stage.unit_id());
            assert_eq!(buf[1], stage.load_func_id());
            assert_eq!(stack.mark_stage_loaded(stage), NvStatus::OK);
        }
        assert!(stack.is_full_stack_ready());

        // Power limit enforcement.
        assert_eq!(stack.set_power_limit_mw(50_000), NvStatus(0x1f));
        assert_eq!(stack.set_power_limit_mw(250_000), NvStatus::OK);
        assert_eq!(stack.power_limit_mw, 250_000);

        // Ramp UP from 172 (1290 MHz, 718.75 mV) to 204 (1530 MHz, 850 mV):
        // voltage steps MUST precede SetGpcNdiv(204).
        let mut steps = [VfStep::SetGpcNdiv(0); 16];
        let count = stack.plan_vf_transition(204, &mut steps);
        assert!(count >= 2);
        assert_eq!(steps[count - 1], VfStep::SetGpcNdiv(204));
        for s in &steps[..count - 1] {
            assert!(matches!(s, VfStep::SetVoltageUv(_)));
        }

        // Commit 1530 MHz @ 850 mV, then ramp DOWN to 172:
        // SetGpcNdiv(172) MUST precede voltage drops.
        stack.commit_vf(204, 850_000);
        let down = stack.plan_vf_transition(172, &mut steps);
        assert!(down >= 2);
        assert_eq!(steps[0], VfStep::SetGpcNdiv(172));
        for s in &steps[1..down] {
            assert!(matches!(s, VfStep::SetVoltageUv(_)));
        }
    }

    #[test]
    fn stage_units_match_the_vf_init_sequence() {
        assert_eq!(PmuTaskStage::Vfe.unit_id(), 0x0b);
        assert_eq!(PmuTaskStage::Therm.unit_id(), 0x08);
        assert_eq!(PmuTaskStage::Volt.unit_id(), 0x0e);
        assert_eq!(PmuTaskStage::Clk.unit_id(), 0x0c);
        assert_eq!(PmuTaskStage::Pmgr.unit_id(), 0x18);
        assert_eq!(PmuTaskStage::Perf.unit_id(), 0x13);
    }
}
