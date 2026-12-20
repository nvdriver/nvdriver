//! GM200 (HAL chips 0x1a..0x1c) bodies of the PMU Falcon functions whose selection differs
//! from GV100 (PMU HAL setters `_nv006032rm`, `_nv006033rm`, `_nv006035rm`). Everything else
//! the light-secure PMU start, the DMEM queue route (`pmu_init`, `pmu_sequence`, `pmu_queue`
//! with `GM200_QUEUES`) and the ACR requests (`pmu_fbq::region_request`,
//! `pmu_fbq::bootstrap_request`) use is the same selection on both chips.
//!
//! | slot | GM200 | GV100 | here |
//! |------|-------|-------|------|
//! | 006032+68 | `_nv052222rm` PMC 0x200 bit 13 | `_nv052223rm` 0x10a3c0 | [`engine_enabled`] |
//! | 006032+70 | `_nv052193rm` PMC 0x200 bit 13 | `_nv052194rm` | [`set_engine`] |
//! | 006032+78 | `_nv052249rm` asserts, NOT_SUPPORTED | `_nv052252rm` (`pmu_reset`) | not called |
//! | 006032+80 | returns 1 | `_nv052248rm` | - |
//! | 006032+e0 | `_nv052238rm` 0x10a110 only | `_nv052239rm` + 0x10a128 | [`set_dma_base`] |
//! | 006032+f0 | NOT_SUPPORTED | `_nv052229rm` | - |
//! | 006033+60 | `_nv052282rm` 0x10a200/0x10a20c | `_nv052284rm` | [`bind_wait`] |
//! | 006033+78 | returns 0 | `_nv052298rm` | - |
//! | 006035+3b8 | `_nv052160rm` heads 0x10a4a0 | `_nv052162rm` 0x10a800 | `pmu_queue::GM200_QUEUES` |
//!
//! `_nv052196rm`/`_nv052197rm`, `_nv052187rm`/`_nv052188rm` and `_nv052198rm`/`_nv052199rm`
//! are the same instructions under two names.
use super::registers::RegisterIo;
use nv_rs_abi::NvStatus;

pub use super::pmu_queue::GM200_QUEUES as QUEUES;

pub const PMC_ENABLE: u32 = 0x200;
/// PMC_ENABLE bit of the PMU on GM20x.
pub const PMC_PMU: u32 = 1 << 13;
pub const DMA_BASE: u32 = 0x10a110;
pub const BIND_REQUEST: u32 = 0x10a200;
pub const BIND_REQUEST_VALUE: u32 = 0x30e;
pub const BIND_STATUS: u32 = 0x10a20c;
pub const BIND_ACK: u32 = 0x10a058;
/// `_nv059505rm` timeout status.
pub const TIMEOUT: NvStatus = NvStatus(0x65);

/// PMU registers the stock ACR app programs before it loads a client (its
/// register-prepare routine, runtime 0x1533, PMU self path; see
/// `analysis/closed-driver-580/pmu-ls-bootstrap-contract.md`). Absolute BAR0
/// addresses, as elsewhere in this module.
pub const PMU_CPUCTL: u32 = 0x10a100;
pub const PMU_HWCFG: u32 = 0x10a108;
pub const PMU_UNK174: u32 = 0x10a174;
pub const PMU_SCTL: u32 = 0x10a240;
pub const PMU_UNK260: u32 = 0x10a260;
pub const PMU_FBIF_XFER: u32 = 0x10ae6c;
pub const PMU_FBIF_E70: u32 = 0x10ae70;

/// `_nv052222rm`: the PMU engine is enabled in PMC.
pub fn engine_enabled(io: &mut impl RegisterIo) -> Result<bool, NvStatus> {
    Ok(io.read32(PMC_ENABLE)? & PMC_PMU != 0)
}

/// The register part of `_nv052193rm`. The original first calls the object function at
/// +7c0 with 1, which stays the caller's. Enabling sets PMC bit 13; disabling clears it
/// unless the Falcon is light-secure managed (Falcon+3a7), which leaves PMC alone. Every
/// branch ends with a read of PMC_ENABLE. Returns 0 as the original does.
pub fn set_engine(
    io: &mut impl RegisterIo,
    enable: bool,
    ls_managed: bool,
) -> Result<(), NvStatus> {
    if enable {
        let value = io.read32(PMC_ENABLE)?;
        io.write32(PMC_ENABLE, value | PMC_PMU)?;
    } else if !ls_managed {
        let value = io.read32(PMC_ENABLE)?;
        io.write32(PMC_ENABLE, value & !PMC_PMU)?;
    }
    io.read32(PMC_ENABLE)?;
    Ok(())
}

/// `_nv052238rm`: the DMA transfer base, bits 39:8 of `address`.
pub fn set_dma_base(io: &mut impl RegisterIo, address: u64) -> Result<(), NvStatus> {
    io.write32(DMA_BASE, (address >> 8) as u32)
}

/// `_nv052282rm`: request 0x30e at 0x10a200 and poll 0x10a20c until bit 1. Status field
/// 14:12 = 2 is answered with 1 at 0x10a058, 5 with 2. `expired` is the original's timeout
/// check (`_nv059505rm`, line 0x18b), asked once per pass after the status is handled; `pause`
/// is `_nv049819rm`. Returns the last timeout-check status (OK) or [`TIMEOUT`].
pub fn bind_wait(
    io: &mut impl RegisterIo,
    mut expired: impl FnMut() -> bool,
    mut pause: impl FnMut(),
) -> Result<NvStatus, NvStatus> {
    loop {
        io.write32(BIND_REQUEST, BIND_REQUEST_VALUE)?;
        let status = io.read32(BIND_STATUS)?;
        match (status >> 12) & 7 {
            2 => io.write32(BIND_ACK, 1)?,
            5 => io.write32(BIND_ACK, 2)?,
            _ => {}
        }
        if expired() {
            return Ok(TIMEOUT);
        }
        pause();
        if status & 2 != 0 {
            return Ok(NvStatus::OK);
        }
    }
}

/// The PMU register prepare the stock ACR app runs for the PMU client before
/// its code/data transfers (runtime 0x1533, falcon 0 self path, plus the
/// caller's rewrites of the 0x280/0x284 values from the context at runtime
/// 0x638). Every write is a direct falcon-IO write (kind 2 in the app's
/// register helpers). Returns `NvStatus(8)` when SCTL bit 14 does not read
/// back set after the 0x7021 write, as the original returns 8 there; a 0x174
/// readback mismatch only rewrites 0x284 with 0x77 and continues.
pub fn acr_prepare(io: &mut impl RegisterIo) -> Result<(), NvStatus> {
    // Eight 4-bit xfer-config fields of the FBIF register, each set to 1.
    for field in 0..8u32 {
        let shift = field * 4;
        let value = io.read32(PMU_FBIF_XFER)?;
        io.write32(PMU_FBIF_XFER, (value & !(0xf << shift)) | (1 << shift))?;
    }
    for (register, value) in [
        (0x10a298, 0x47),
        (PMU_SCTL, 0x4000),
        (PMU_CPUCTL, 0),
        (0x10a280, 0x47),
        (0x10a284, 0x47),
        (0x10a288, 0x47),
        (0x10a28c, 0x47),
        (0x10a290, 0x77),
        (0x10a294, 0x77),
        (PMU_FBIF_E70, 0x47),
        (PMU_SCTL, 0x7021),
    ] {
        io.write32(register, value)?;
    }
    if io.read32(PMU_SCTL)? & 0x4000 == 0 {
        return Err(NvStatus(8));
    }
    // DMEM page mask at 0x174: HWCFG bits 9..17 (DMEM 256-byte pages) minus
    // one, duplicated into both 16-bit halves, with a readback check.
    let pages = (io.read32(PMU_HWCFG)? >> 9) & 0x1ff;
    let last = pages.wrapping_sub(1);
    let mask = last | (last << 16);
    io.write32(PMU_UNK174, mask)?;
    if io.read32(PMU_UNK174)? != mask {
        io.write32(0x10a284, 0x77)?;
    }
    io.write32(PMU_CPUCTL, 0x40)?;
    io.write32(PMU_UNK260, 0x1ff)?;
    // The caller's rewrites from the context words (both 0x47 for the PMU).
    io.write32(0x10a280, 0x47)?;
    io.write32(0x10a284, 0x47)?;
    Ok(())
}

#[cfg(test)]
#[path = "pmu_gm200_tests.rs"]
mod tests;
