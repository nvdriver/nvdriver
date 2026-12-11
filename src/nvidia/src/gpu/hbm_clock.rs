//! Live GV100 (Tesla V100) HBM2 memory-clock unlocker.
//!
//! Raises GV100 HBM2 memory clock from NVIDIA's driver-locked 877.5 MHz (`NDIV = 65`)
//! to 1053.0 MHz (`NDIV = 78`, +20% bandwidth, default) or 1080.0 MHz (`NDIV = 80`, +23%)
//! via a single write to the write-only multicast HBM PLL coefficient register `0x98BC98`,
//! with full `PMC_BOOT_0` canary, PRI-ring read-guard, lock polling on every FBPA partition
//! the FBIO floorsweep fuse leaves enabled (16 on a Tesla V100, 12 on a three-stack
//! CMP 100-210), readback verification, and automatic rollback on failure.
//!
//! Hardware register map & safety invariants derived from `FBR-RAM-Downloader` (`v100-unlock`, MIT).
use crate::gpu::registers::RegisterIo;

/// `NV_PMC_BOOT_0` chip-ID canary register (`0x000000`).
pub const PMC_BOOT_0: u32 = 0x0000_0000;
/// Expected `NV_PMC_BOOT_0` value on GV100 (`Tesla V100`).
pub const BOOT0_GV100: u32 = 0x1400_00a1;

/// Write-only multicast HBM PLL coefficient register (`0x98BC98`): one write updates all
/// 16 FBPA memory partitions simultaneously. NEVER read `0x988000..0x98C000` (hangs PRI ring).
pub const HBMPLL_COEFF_MC: u32 = 0x0098_bc98;
pub const NO_READ_START: u32 = 0x0098_8000;
pub const NO_READ_END: u32 = 0x0098_c000;

/// 16 FBPA memory partitions across 4 HBM2 stacks on GV100.
pub const FBPA_COUNT: usize = 16;

/// `NV_PTOP_SCAL_NUM_FBPAS` (`0x2243c`): FBPA partition count of the chip. The first read of
/// 580.178.04 `_nv030402rm` \[D\]; reads `0x10` on a Tesla V100 under the stock driver \[O\]
/// and on the #399 CMP 100-210 (reporter's read) \[O\].
pub const PTOP_SCAL_NUM_FBPAS: u32 = 0x0002_243c;
/// FBIO floorsweep fuse word: bit `i` set = FBPA partition `i` is fused off. 580.178.04 reads
/// it as OBJFUSE query `0xff000033` (`_nv029006rm`), which GV100 OBJFUSE+0x110 `_nv028950rm`
/// resolves to fuse word `0xc14`, shift 0, mask `0xffff` \[D\]; the fuse block is at `0x21000`.
/// Reads `0` on a Tesla V100 under the stock driver and `0xf` on the #399 CMP 100-210 \[O\].
pub const FUSE_OPT_FBIO: u32 = 0x0002_1c14;
/// Field mask `_nv028950rm` returns for the FBIO fuse word.
pub const FUSE_OPT_FBIO_MASK: u32 = 0xffff;
pub const FBPA_CFG_BASE: u32 = 0x0090_3c90;
pub const FBPA_COEFF_BASE: u32 = 0x0090_3c98;
pub const FBPA_STRIDE: u32 = 0x4000;
/// `PLL_LOCK` bit in `FBPA_CFG` (`bit 5`).
pub const CFG_PLL_LOCK: u32 = 1 << 5;

/// 8 HBM PLLs (each driving 2 partitions), each with a 36-bit free-running DRAM cycle counter.
pub const HBM_PLL_COUNT: usize = 8;
pub const DRAM_COUNTER_BASE: u32 = 0x0013_0000;
pub const DRAM_COUNTER_STRIDE: u32 = 0x100;

/// Stock GV100 HBM PLL dividers (`MHz = 27.0 * NDIV / MDIV / PLDIV = 13.5 * NDIV`).
pub const STOCK_MDIV: u8 = 2;
pub const STOCK_PLDIV: u8 = 1;
/// Lowest stock NDIV (V100-FHHL: 810.0 MHz).
pub const MIN_STOCK_NDIV: u8 = 60;
/// Default daily target NDIV (`78` = 1053.0 MHz, +20% bandwidth over 877.5 MHz).
pub const DEFAULT_TARGET_NDIV: u8 = 78;
/// Sprint target NDIV (`80` = 1080.0 MHz, +23% bandwidth).
pub const SPRINT_TARGET_NDIV: u8 = 80;
/// Hard safety ceiling (`82` = 1107.0 MHz, V100S factory spec).
pub const MAX_SAFE_NDIV: u8 = 82;

const LOCK_POLL_US: u32 = 20;
const LOCK_TIMEOUT_POLLS: u32 = 25_000; // 500 ms

#[inline]
pub const fn fbpa_cfg(i: usize) -> u32 {
    FBPA_CFG_BASE + (i as u32) * FBPA_STRIDE
}

#[inline]
pub const fn fbpa_coeff(i: usize) -> u32 {
    FBPA_COEFF_BASE + (i as u32) * FBPA_STRIDE
}

#[inline]
pub const fn dram_counter_lo(j: usize) -> u32 {
    DRAM_COUNTER_BASE + (j as u32) * DRAM_COUNTER_STRIDE + 0x34
}

#[inline]
pub const fn dram_counter_hi(j: usize) -> u32 {
    DRAM_COUNTER_BASE + (j as u32) * DRAM_COUNTER_STRIDE + 0x38
}

pub use super::bar0_poll::is_pri_fault_word as is_bus_error;

#[inline]
pub const fn is_forbidden_read(off: u32) -> bool {
    off >= NO_READ_START && off < NO_READ_END
}

/// GV100 HBM PLL coefficient: `PLDIV` in `[21:16]`, `NDIV` in `[15:8]`, `MDIV` in `[7:0]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HbmCoeff(pub u32);

impl HbmCoeff {
    #[inline]
    pub const fn mdiv(self) -> u8 {
        self.0 as u8
    }

    #[inline]
    pub const fn ndiv(self) -> u8 {
        (self.0 >> 8) as u8
    }

    #[inline]
    pub const fn pldiv(self) -> u8 {
        ((self.0 >> 16) & 0x3f) as u8
    }

    #[inline]
    pub const fn with_ndiv(self, ndiv: u8) -> Self {
        Self((self.0 & !0xff00) | ((ndiv as u32) << 8))
    }

    /// Frequency in kHz (`27_000 * NDIV / (MDIV * PLDIV)`).
    #[inline]
    pub const fn khz(self) -> u32 {
        let m = if self.mdiv() == 0 {
            1
        } else {
            self.mdiv() as u32
        };
        let p = if self.pldiv() == 0 {
            1
        } else {
            self.pldiv() as u32
        };
        (27_000u32 * (self.ndiv() as u32)) / (m * p)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HbmUnlockStatus {
    /// Disabled (`target_ndiv == 0`) or non-GV100 silicon.
    Skipped,
    /// Card is already at or above `target_ndiv` (e.g. V100S at 1107 MHz).
    AlreadyAtOrAbove { current: HbmCoeff },
    /// Successfully raised HBM2 clock and verified lock + readback on every enabled partition.
    Unlocked {
        from: HbmCoeff,
        to: HbmCoeff,
        lock_us: u32,
    },
    /// Survey/lock/readback failed; card was left untouched or verified rolled back to `from`.
    FailedRolledBack,
    /// Lock/readback failed and rollback to `from` could not be verified.
    /// Callers must treat the live clock as unknown and retain `from` for teardown restore.
    FailedUnverified { from: HbmCoeff },
}

/// Which check of the GV100 HBM2 baseline survey refused the card (#399).
///
/// Discriminants are shared with `nv_rs_hbm_clock_outcome_log` in `gpu_owner.c`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum HbmSurveyFaultKind {
    /// `PMC_BOOT_0` was unreadable or is not the GV100 chip ID.
    CanaryMismatch = 1,
    /// An FBPA PLL config register read failed or returned a PRI bus-error word.
    CfgUnreadable = 2,
    /// An FBPA PLL coefficient register read failed or returned a PRI bus-error word.
    CoeffUnreadable = 3,
    /// An FBPA PLL config register reads back without `PLL_LOCK`.
    PllUnlocked = 4,
    /// An FBPA PLL coefficient differs from the first enabled partition's.
    CoeffMismatch = 5,
    /// `NV_PTOP_SCAL_NUM_FBPAS` was unreadable, `0`, or above the [`FBPA_COUNT`] partitions
    /// this module has registers for; `value` is the raw word.
    FbpaCountUnusable = 6,
    /// The FBIO floorsweep fuse word was unreadable or leaves no partition enabled; `value`
    /// is the raw word.
    FbioFuseUnusable = 7,
}

/// First check that made [`survey_gv100_hbm_checked`] refuse the card, with the partition
/// index and the raw BAR0 word that failed it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HbmSurveyFault {
    pub kind: HbmSurveyFaultKind,
    /// FBPA partition index `0..FBPA_COUNT`; [`HbmSurveyFault::NO_FBPA`] for the canary and
    /// the enabled-partition mask.
    pub fbpa: u8,
    /// Raw word read from the register; `u32::MAX` when the read itself failed.
    pub value: u32,
}

impl HbmSurveyFault {
    pub const NO_FBPA: u8 = FBPA_COUNT as u8;
}

/// Guarded BAR0 read. `Err` carries the refused raw word (a PRI bus-error pattern), or
/// `u32::MAX` when the offset is in the no-read window or the read itself failed.
fn read_or_raw(io: &mut impl RegisterIo, off: u32) -> Result<u32, u32> {
    if is_forbidden_read(off) {
        return Err(u32::MAX);
    }
    match io.read32(off) {
        Ok(v) if is_bus_error(v) => Err(v),
        Ok(v) => Ok(v),
        Err(_) => Err(u32::MAX),
    }
}

fn safe_read(io: &mut impl RegisterIo, off: u32) -> Option<u32> {
    read_or_raw(io, off).ok()
}

fn check_canary(io: &mut impl RegisterIo) -> bool {
    safe_read(io, PMC_BOOT_0) == Some(BOOT0_GV100)
}

fn canary_fault(io: &mut impl RegisterIo) -> Result<(), HbmSurveyFault> {
    let value = match read_or_raw(io, PMC_BOOT_0) {
        Ok(BOOT0_GV100) => return Ok(()),
        Ok(v) | Err(v) => v,
    };
    Err(HbmSurveyFault {
        kind: HbmSurveyFaultKind::CanaryMismatch,
        fbpa: HbmSurveyFault::NO_FBPA,
        value,
    })
}

/// Enabled-FBPA mask arithmetic of 580.178.04 `_nv030402rm` (GV100 GPU HAL slot +0x3a0) \[D\]:
/// the 32-bit complement of the FBIO fuse field, zero-extended to 64 bits, cut to the low
/// `num_fbpas` bits when `num_fbpas <= 64`, and `0` when the chip reports no FBPA.
pub const fn fbio_enabled_mask(num_fbpas: u32, fbio_fuse: u32) -> u64 {
    if num_fbpas == 0 {
        return 0;
    }
    let enabled = !(fbio_fuse & FUSE_OPT_FBIO_MASK) as u64;
    if num_fbpas <= 64 {
        enabled & (u64::MAX >> (64 - num_fbpas))
    } else {
        enabled
    }
}

/// Reads the mask of FBPA partitions the FBIO floorsweep fuse leaves enabled, the way
/// `_nv030402rm` does: `NV_PTOP_SCAL_NUM_FBPAS`, then the FBIO fuse word (#399).
///
/// `None` when either read fails, when no partition is enabled, or when the chip reports
/// more partitions than the [`FBPA_COUNT`] this module has registers for.
pub fn gv100_enabled_fbpa_mask(io: &mut impl RegisterIo) -> Option<u16> {
    gv100_enabled_fbpa_mask_checked(io).ok()
}

/// [`gv100_enabled_fbpa_mask`] with the reason for a refusal, as an [`HbmSurveyFault`].
fn gv100_enabled_fbpa_mask_checked(io: &mut impl RegisterIo) -> Result<u16, HbmSurveyFault> {
    let fault = |kind, value| HbmSurveyFault {
        kind,
        fbpa: HbmSurveyFault::NO_FBPA,
        value,
    };
    // Both words are read, in stock order, before either is judged.
    let num_fbpas = read_or_raw(io, PTOP_SCAL_NUM_FBPAS);
    let fbio_fuse = read_or_raw(io, FUSE_OPT_FBIO);
    let num_fbpas = match num_fbpas {
        Ok(n) if n != 0 && n as usize <= FBPA_COUNT => n,
        Ok(raw) | Err(raw) => return Err(fault(HbmSurveyFaultKind::FbpaCountUnusable, raw)),
    };
    let fbio_fuse = fbio_fuse.map_err(|raw| fault(HbmSurveyFaultKind::FbioFuseUnusable, raw))?;
    match fbio_enabled_mask(num_fbpas, fbio_fuse) {
        0 => Err(fault(HbmSurveyFaultKind::FbioFuseUnusable, fbio_fuse)),
        // num_fbpas <= FBPA_COUNT, so the mask fits in FBPA_COUNT bits.
        mask => Ok(mask as u16),
    }
}

#[inline]
const fn fbpa_enabled(mask: u16, i: usize) -> bool {
    (mask >> i) & 1 != 0
}

/// Surveys the GV100 FBPA partitions the FBIO floorsweep fuse leaves enabled; returns
/// `Some(coeff)` iff every one of them is locked, they agree on the same coefficient, and
/// `PMC_BOOT_0` passes the canary before and after. Fused-off partitions answer with a PRI
/// bus error and are not read.
pub fn survey_gv100_hbm(io: &mut impl RegisterIo) -> Option<HbmCoeff> {
    survey_gv100_hbm_checked(io).ok()
}

/// [`survey_gv100_hbm`] with the reason for a refusal: the same reads in the same order,
/// reporting the first check that failed instead of collapsing every failure to `None`.
pub fn survey_gv100_hbm_checked(io: &mut impl RegisterIo) -> Result<HbmCoeff, HbmSurveyFault> {
    survey_gv100_hbm_checked_with_mask(io).map(|(coeff, _)| coeff)
}

fn survey_gv100_hbm_checked_with_mask(
    io: &mut impl RegisterIo,
) -> Result<(HbmCoeff, u16), HbmSurveyFault> {
    canary_fault(io)?;
    let enabled = gv100_enabled_fbpa_mask_checked(io)?;
    let coeff = survey_gv100_hbm_for_mask(io, enabled)?;
    Ok((coeff, enabled))
}

/// Surveys the FBPA partitions named by a non-zero `enabled` mask after `canary_fault` has
/// already passed, finishing with the post-survey `PMC_BOOT_0` canary check.
fn survey_gv100_hbm_for_mask(
    io: &mut impl RegisterIo,
    enabled: u16,
) -> Result<HbmCoeff, HbmSurveyFault> {
    // The mask is non-zero; its lowest enabled partition is the reference coefficient.
    let reference = enabled.trailing_zeros() as usize;
    let mut first = 0u32;
    for i in 0..FBPA_COUNT {
        if !fbpa_enabled(enabled, i) {
            continue;
        }
        let fault = |kind, value| HbmSurveyFault {
            kind,
            fbpa: i as u8,
            value,
        };
        let cfg = read_or_raw(io, fbpa_cfg(i))
            .map_err(|raw| fault(HbmSurveyFaultKind::CfgUnreadable, raw))?;
        let coeff = read_or_raw(io, fbpa_coeff(i))
            .map_err(|raw| fault(HbmSurveyFaultKind::CoeffUnreadable, raw))?;
        if (cfg & CFG_PLL_LOCK) == 0 {
            return Err(fault(HbmSurveyFaultKind::PllUnlocked, cfg));
        }
        if i == reference {
            first = coeff;
        } else if coeff != first {
            return Err(fault(HbmSurveyFaultKind::CoeffMismatch, coeff));
        }
    }
    canary_fault(io)?;
    Ok(HbmCoeff(first))
}

fn survey_gv100_hbm_with_fallback(
    io: &mut impl RegisterIo,
    fallback_mask: Option<u16>,
) -> Result<HbmCoeff, HbmSurveyFault> {
    survey_gv100_hbm_checked_with_mask_fallback(io, fallback_mask).map(|(coeff, _)| coeff)
}

fn survey_gv100_hbm_checked_with_mask_fallback(
    io: &mut impl RegisterIo,
    fallback_mask: Option<u16>,
) -> Result<(HbmCoeff, u16), HbmSurveyFault> {
    canary_fault(io)?;
    let enabled = match gv100_enabled_fbpa_mask_checked(io) {
        Ok(mask) => mask,
        Err(fault) => match fallback_mask.filter(|&m| m != 0) {
            Some(cached) => cached,
            None => return Err(fault),
        },
    };
    let coeff = survey_gv100_hbm_for_mask(io, enabled)?;
    Ok((coeff, enabled))
}

/// Writes `coeff` and waits for every enabled partition to lock and read it back.
/// `Err(Some(fault))` means the `PMC_BOOT_0` canary or the enabled-partition mask refused the
/// card before the write, so `coeff` was never written; `Err(None)` means it failed at or
/// after the write.
fn program_coeff(
    io: &mut impl RegisterIo,
    coeff: HbmCoeff,
    delay_us: impl FnMut(u32),
) -> Result<u32, Option<HbmSurveyFault>> {
    program_coeff_with_fallback(io, coeff, None, delay_us)
}

/// Like [`program_coeff`], but when `fallback_mask` is `Some(non_zero)` (rollback / teardown
/// restore of a previously surveyed card), a transient read failure on the static floorsweep
/// fuses falls back to the cached silicon mask rather than blocking the baseline restore.
/// The `PMC_BOOT_0` canary is still strictly enforced before any write.
fn program_coeff_with_fallback(
    io: &mut impl RegisterIo,
    coeff: HbmCoeff,
    fallback_mask: Option<u16>,
    mut delay_us: impl FnMut(u32),
) -> Result<u32, Option<HbmSurveyFault>> {
    canary_fault(io).map_err(Some)?;
    // Resolved before the write: a card whose enabled partitions cannot be told is not written,
    // unless a rollback/restore already holds the silicon's verified floorsweep mask.
    let enabled = match gv100_enabled_fbpa_mask_checked(io) {
        Ok(mask) => mask,
        Err(fault) => match fallback_mask.filter(|&m| m != 0) {
            Some(cached) => cached,
            None => return Err(Some(fault)),
        },
    };
    io.write32(HBMPLL_COEFF_MC, coeff.0).map_err(|_| None)?;
    // Post-write PRI probe on the first enabled partition; partition 0 may be fused off (#399).
    safe_read(io, fbpa_coeff(enabled.trailing_zeros() as usize)).ok_or(None)?;
    if !check_canary(io) {
        return Err(None);
    }
    let mut elapsed_us = 0u32;
    super::bar0_poll::poll_until_checked(
        LOCK_TIMEOUT_POLLS,
        LOCK_POLL_US,
        || {
            for i in 0..FBPA_COUNT {
                if !fbpa_enabled(enabled, i) {
                    continue;
                }
                match safe_read(io, fbpa_cfg(i)) {
                    Some(cfg) if (cfg & CFG_PLL_LOCK) != 0 => {}
                    _ => return Ok(0),
                }
            }
            Ok(1)
        },
        |locked| locked != 0,
        |us| {
            delay_us(us);
            elapsed_us = elapsed_us.saturating_add(us);
        },
    )
    .map_err(|_| None)?;
    match survey_gv100_hbm_with_fallback(io, fallback_mask) {
        Ok(confirmed) if confirmed == coeff => Ok(elapsed_us),
        _ => Err(None),
    }
}

/// Attempts to raise a GV100 card's HBM2 clock to `target_ndiv` (default `78` = 1053 MHz).
///
/// - Returns `Skipped` if `target_ndiv == 0` or the card is not a GV100.
/// - Clamps `target_ndiv` to `MAX_SAFE_NDIV` (`82` = 1107 MHz).
/// - Never lowers a card already at or above `target_ndiv`.
/// - Automatically rolls back to `from` if lock or readback fails.
pub fn unlock_gv100_hbm(
    io: &mut impl RegisterIo,
    target_ndiv: u8,
    delay_us: impl FnMut(u32),
) -> HbmUnlockStatus {
    unlock_gv100_hbm_noted(io, target_ndiv, delay_us).0
}

/// [`unlock_gv100_hbm`] plus the read that stopped it before the target write, when one did:
/// with `Skipped` the failed `PMC_BOOT_0` canary, with `FailedRolledBack` the refused survey
/// or the `PMC_BOOT_0` canary just before the target write (the rollback then ran and was
/// verified). `None` beside `FailedRolledBack` means the target was written and the rollback
/// verified.
/// Same register accesses in the same order as before; the fault is taken from them.
fn unlock_gv100_hbm_noted(
    io: &mut impl RegisterIo,
    target_ndiv: u8,
    mut delay_us: impl FnMut(u32),
) -> (HbmUnlockStatus, Option<HbmSurveyFault>) {
    if target_ndiv == 0 {
        return (HbmUnlockStatus::Skipped, None);
    }
    if let Err(fault) = canary_fault(io) {
        return (HbmUnlockStatus::Skipped, Some(fault));
    }
    let target = target_ndiv.min(MAX_SAFE_NDIV);
    let (from, enabled) = match survey_gv100_hbm_checked_with_mask(io) {
        Ok(surveyed) => surveyed,
        Err(fault) => return (HbmUnlockStatus::FailedRolledBack, Some(fault)),
    };
    if from.mdiv() != STOCK_MDIV
        || from.pldiv() != STOCK_PLDIV
        || from.ndiv() < MIN_STOCK_NDIV
        || from.ndiv() > MAX_SAFE_NDIV
    {
        return (HbmUnlockStatus::Skipped, None);
    }
    if from.ndiv() >= target {
        return (HbmUnlockStatus::AlreadyAtOrAbove { current: from }, None);
    }
    let to = from.with_ndiv(target);
    match program_coeff(io, to, &mut delay_us) {
        Ok(lock_us) => (HbmUnlockStatus::Unlocked { from, to, lock_us }, None),
        // Fresh-mask refusal before the target write: nothing was written to HBMPLL_COEFF_MC,
        // so skip rollback instead of issuing an unnecessary write that could fail.
        Err(Some(refused))
            if matches!(
                refused.kind,
                HbmSurveyFaultKind::FbpaCountUnusable | HbmSurveyFaultKind::FbioFuseUnusable
            ) =>
        {
            (HbmUnlockStatus::FailedRolledBack, Some(refused))
        }
        // The rollback runs otherwise; a canary refusal before the target write is kept so
        // a verified rollback of a target that was never written is not logged as one.
        Err(refused) => match program_coeff_with_fallback(io, from, Some(enabled), &mut delay_us) {
            Ok(_) => (HbmUnlockStatus::FailedRolledBack, refused),
            Err(_) => (HbmUnlockStatus::FailedUnverified { from }, refused),
        },
    }
}

/// Restores a GV100 card's HBM2 clock back to `original` on driver teardown.
pub fn restore_gv100_hbm(
    io: &mut impl RegisterIo,
    original: HbmCoeff,
    delay_us: impl FnMut(u32),
) -> bool {
    program_coeff(io, original, delay_us).is_ok()
}

/// Programs GV100 HBM2 PLL to `target_ndiv` in `[MIN_STOCK_NDIV, MAX_SAFE_NDIV]`
/// (supporting both upward unlock and downward stability backoff / live sysfs step-down).
pub fn set_gv100_hbm_ndiv(
    io: &mut impl RegisterIo,
    target_ndiv: u8,
    delay_us: impl FnMut(u32),
) -> HbmUnlockStatus {
    set_gv100_hbm_ndiv_noted(io, target_ndiv, delay_us).0
}

/// [`set_gv100_hbm_ndiv`] plus the survey or `PMC_BOOT_0` canary fault that stopped it
/// before the target write; `None` beside `FailedRolledBack` means the target was written and
/// the rollback verified.
fn set_gv100_hbm_ndiv_noted(
    io: &mut impl RegisterIo,
    target_ndiv: u8,
    delay_us: impl FnMut(u32),
) -> (HbmUnlockStatus, Option<HbmSurveyFault>) {
    set_gv100_hbm_ndiv_noted_with_fallback(io, target_ndiv, None, delay_us)
}

/// Like [`set_gv100_hbm_ndiv_noted`], but when `fallback_mask` is `Some(non_zero)` (used for
/// downward safety steps — live ECC backoff or sysfs return to baseline — on an already
/// surveyed card), a transient read failure on the static floorsweep fuses falls back to the
/// cached silicon mask so the card is never stranded at an elevated clock.
fn set_gv100_hbm_ndiv_noted_with_fallback(
    io: &mut impl RegisterIo,
    target_ndiv: u8,
    fallback_mask: Option<u16>,
    mut delay_us: impl FnMut(u32),
) -> (HbmUnlockStatus, Option<HbmSurveyFault>) {
    if target_ndiv == 0 {
        return (HbmUnlockStatus::Skipped, None);
    }
    let target = target_ndiv.clamp(MIN_STOCK_NDIV, MAX_SAFE_NDIV);
    let (from, enabled) = match survey_gv100_hbm_checked_with_mask_fallback(io, fallback_mask) {
        Ok(surveyed) => surveyed,
        Err(fault) => return (HbmUnlockStatus::FailedRolledBack, Some(fault)),
    };
    if from.mdiv() != STOCK_MDIV
        || from.pldiv() != STOCK_PLDIV
        || from.ndiv() < MIN_STOCK_NDIV
        || from.ndiv() > MAX_SAFE_NDIV
    {
        return (HbmUnlockStatus::Skipped, None);
    }
    if from.ndiv() == target {
        return (HbmUnlockStatus::AlreadyAtOrAbove { current: from }, None);
    }
    let to = from.with_ndiv(target);
    let write_fallback = fallback_mask.map(|_| enabled);
    match program_coeff_with_fallback(io, to, write_fallback, &mut delay_us) {
        Ok(lock_us) => (HbmUnlockStatus::Unlocked { from, to, lock_us }, None),
        // Fresh-mask refusal before the target write: nothing was written to HBMPLL_COEFF_MC,
        // so skip rollback instead of issuing an unnecessary write that could fail.
        Err(Some(refused))
            if matches!(
                refused.kind,
                HbmSurveyFaultKind::FbpaCountUnusable | HbmSurveyFaultKind::FbioFuseUnusable
            ) =>
        {
            (HbmUnlockStatus::FailedRolledBack, Some(refused))
        }
        // The rollback runs otherwise; a canary refusal before the target write is kept so
        // a verified rollback of a target that was never written is not logged as one.
        Err(refused) => match program_coeff_with_fallback(io, from, Some(enabled), &mut delay_us) {
            Ok(_) => (HbmUnlockStatus::FailedRolledBack, refused),
            Err(_) => (HbmUnlockStatus::FailedUnverified { from }, refused),
        },
    }
}

/// Stock GV100 Tesla V100 HBM2 NDIV (`65` = 877.5 MHz at 27 MHz XTAL / 2).
pub const STOCK_V100_NDIV: u8 = 65;

/// Deterministic GV100 HBM2 stability backoff ladder (NDIV -> MHz at 27 MHz XTAL / 2):
/// `82` (1107.0 MHz) -> `78` (1053.0 MHz) -> `74` (999.0 MHz) -> `70` (945.0 MHz)
/// -> `67` (904.5 MHz) -> `65` (877.5 MHz stock).
pub const HBM_BACKOFF_LADDER: [u8; 6] = [82, 78, 74, 70, 67, STOCK_V100_NDIV];

/// Returns the next lower stability rung strictly below `current_ndiv` down to `floor_ndiv`
/// (e.g. `65` = 877.5 MHz on Tesla V100, `63` = 850.5 MHz on Quadro GV100 / TITAN V), or
/// `None` if already at or below `floor_ndiv`.
#[inline]
pub const fn next_lower_hbm_ndiv_to_floor(current_ndiv: u8, floor_ndiv: u8) -> Option<u8> {
    if current_ndiv <= floor_ndiv {
        return None;
    }
    let mut i = 0usize;
    while i < HBM_BACKOFF_LADDER.len() {
        let rung = HBM_BACKOFF_LADDER[i];
        if rung < current_ndiv {
            return Some(if rung > floor_ndiv { rung } else { floor_ndiv });
        }
        i += 1;
    }
    Some(floor_ndiv)
}

/// Returns the next lower stability rung strictly below `current_ndiv`, or `None` if already
/// at or below stock (`65` = 877.5 MHz).
#[inline]
pub const fn next_lower_hbm_ndiv(current_ndiv: u8) -> Option<u8> {
    next_lower_hbm_ndiv_to_floor(current_ndiv, STOCK_V100_NDIV)
}

/// Memory-subsystem trigger reason for adaptive HBM2 stability backoff (#260).
///
/// Bitmask values are shared with `nv_rs_hbm_clock_backoff_log` in `gpu_owner.c` so each
/// de-rate logs the exact hardware signal(s) that caused it at `pr_warn`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum HbmBackoffReason {
    /// New FBPA DRAM single-bit ECC error (SEC counter incremented).
    EccSbe = 1 << 0,
    /// New FBPA DRAM double-bit ECC error (DED counter incremented).
    EccDbe = 1 << 1,
    /// Hardware CE VRAM scrub timed out waiting for completion semaphore.
    CeTimeout = 1 << 2,
    /// Live RC recovery for a DRAM/ECC Xid (48, 63, 64, 94, 95).
    EccPoisonXid = 1 << 3,
}

impl HbmBackoffReason {
    #[inline]
    pub const fn bit(self) -> u32 {
        self as u32
    }
}

/// Returns `true` only for NVIDIA Xid codes indicating genuine DRAM/ECC memory errors
/// (Xid 48 DBE, Xid 63/64 ECC page retirement, Xid 94/95 contained/uncontained ECC poison).
/// Non-ECC software/MMU/channel faults (e.g., Xid 31 MMU fault, Xid 13 GR exception) must
/// not trigger HBM2 clock de-rating (#260).
#[inline]
pub const fn is_hbm_ecc_xid(xid_code: u32) -> bool {
    matches!(xid_code, 48 | 63 | 64 | 94 | 95)
}

/// Adaptive HBM2 stability backoff controller: starts at the requested NDIV and
/// automatically steps down on genuine memory-subsystem instability (FBPA ECC SBE/DBE,
/// ECC poison Xids, or CE scrub timeout) until stable or back at `baseline_ndiv`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HbmAutoBackoff {
    pub baseline_ndiv: u8,
    pub user_ndiv: u8,
    pub active_ndiv: u8,
    pub ceiling_ndiv: u8,
    pub backoff_count: u32,
}

impl HbmAutoBackoff {
    pub const fn new(initial_ndiv: u8) -> Self {
        Self::with_baseline(initial_ndiv, STOCK_V100_NDIV)
    }

    pub const fn with_baseline(initial_ndiv: u8, baseline_ndiv: u8) -> Self {
        Self {
            baseline_ndiv,
            user_ndiv: initial_ndiv,
            active_ndiv: initial_ndiv,
            ceiling_ndiv: MAX_SAFE_NDIV,
            backoff_count: 0,
        }
    }

    /// Called when a memory-subsystem instability signal (CE scrub timeout, FBPA ECC
    /// SBE/DBE, or ECC poison Xid) occurs.
    /// Returns `Some(new_ndiv)` when HBM2 should be stepped down to the next lower rung.
    pub fn on_instability(&mut self) -> Option<u8> {
        let floor = self.baseline_ndiv.min(STOCK_V100_NDIV);
        let next = next_lower_hbm_ndiv_to_floor(self.active_ndiv, floor)?;
        self.active_ndiv = next;
        self.ceiling_ndiv = next;
        self.backoff_count = self.backoff_count.saturating_add(1);
        Some(next)
    }

    /// Polls `v100_hbm_ndiv` when no explicit sysfs write event was observed.
    /// Returns `Some(target)` only when the value differs from the last applied `user_ndiv`
    /// so automatic backoffs are preserved across polling ticks.
    pub fn on_user_request(&mut self, requested_ndiv: u8) -> Option<u8> {
        if requested_ndiv == self.user_ndiv {
            return None;
        }
        self.on_user_write(requested_ndiv)
    }

    /// Called on an explicit sysfs write to `v100_hbm_ndiv` / `v100_hbm_ndiv_map` (#260).
    /// Unlike value-polling [`Self::on_user_request`], re-writing the *same* `requested_ndiv`
    /// after an adaptive backoff re-applies `target` and restores `ceiling_ndiv` whenever
    /// `target != active_ndiv`.
    pub fn on_user_write(&mut self, requested_ndiv: u8) -> Option<u8> {
        self.user_ndiv = requested_ndiv;
        let target = if requested_ndiv == 0 {
            self.baseline_ndiv
        } else {
            requested_ndiv.clamp(MIN_STOCK_NDIV, MAX_SAFE_NDIV)
        };
        self.ceiling_ndiv = target;
        if target != self.active_ndiv {
            self.active_ndiv = target;
            Some(target)
        } else {
            None
        }
    }
}

/// `NV_PFB_FBPA_ECC_CONTROL` broadcast BAR0 offset (`0x9a050c`): bit 0 = DRAM ECC enabled.
pub const FBPA_ECC_CONTROL_REG: u32 = 0x009a_050c;

/// Decodes `NV_PFB_FBPA_ECC_CONTROL` (`0x9a050c`) bit 0; returns `None` on bus/PRI error words.
#[inline]
pub const fn fbpa_ecc_enabled_from_control(word: u32) -> Option<bool> {
    if is_bus_error(word) {
        None
    } else {
        Some((word & 1) != 0)
    }
}

/// GV100 FBPA ECC register offsets (16 partitions at `0x0090_0000 + i * 0x4000`,
/// 2 subpartitions per partition at `+4 * s`, matching 580.178.04 `dev_fbpa.h` and
/// physical Tesla V100 BAR0 readback):
/// - `+0x0478 + 4*s`: `NV_PFB_FBPA_ECC_STATUS`
/// - `+0x0480 + 4*s`: `NV_PFB_FBPA_ECC_SEC_COUNT`
/// - `+0x0488 + 4*s`: `NV_PFB_FBPA_ECC_DED_COUNT`
pub const FBPA_ECC_BASE: u32 = 0x0090_0000;
pub const FBPA_ECC_STRIDE: u32 = 0x0000_4000;
pub const FBPA_ECC_SUBPARTITIONS: u32 = 2;
pub const FBPA_ECC_SUBP_STRIDE: u32 = 4;
pub const FBPA_ECC_STATUS_OFF: u32 = 0x0478;
pub const FBPA_ECC_SEC_COUNT_OFF: u32 = 0x0480;
pub const FBPA_ECC_DED_COUNT_OFF: u32 = 0x0488;

/// Total GV100 FBPA subpartition ECC counter slots (`16` FBPAs × `2` subpartitions).
pub const FBPA_ECC_COUNTER_SLOTS: usize = FBPA_COUNT * (FBPA_ECC_SUBPARTITIONS as usize);
const _: () = assert!(FBPA_ECC_COUNTER_SLOTS <= 32);

/// Expands a 16-bit enabled-FBPA partition mask into a 32-bit subpartition mask
/// (partition bit `i` -> subpartition bits `2*i` and `2*i + 1`).
#[inline]
pub const fn fbpa_mask_to_subp_mask(enabled_mask: u16) -> u32 {
    let mut out = 0u32;
    let mut i = 0usize;
    while i < FBPA_COUNT {
        if (enabled_mask & (1u16 << i)) != 0 {
            out |= 0b11u32 << (i * 2);
        }
        i += 1;
    }
    out
}

/// Live snapshot of GV100 BAR0 FBPA DRAM ECC counters across all 16 partitions (32 subpartitions).
/// GV100 FBPA hardware ECC counters are 16-bit saturating (`& 0xffff`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FbpaEccSnapshot {
    pub total_sbe: u64,
    pub total_dbe: u64,
    /// Per-subpartition raw SEC counters (`slot = fbpa * 2 + subp`), valid iff bit `slot` is
    /// set in [`Self::valid_subp_sbe_mask`].
    pub subp_sbe: [u16; FBPA_ECC_COUNTER_SLOTS],
    /// Per-subpartition raw DED counters (`slot = fbpa * 2 + subp`), valid iff bit `slot` is
    /// set in [`Self::valid_subp_dbe_mask`].
    pub subp_dbe: [u16; FBPA_ECC_COUNTER_SLOTS],
    pub valid_partitions: u32,
    /// Bit `fbpa * 2 + subp` is set iff that subpartition's SEC counter read cleanly.
    pub valid_subp_sbe_mask: u32,
    /// Bit `fbpa * 2 + subp` is set iff that subpartition's DED counter read cleanly.
    pub valid_subp_dbe_mask: u32,
    /// Enabled FBPA partition mask targeted by this poll (bit `i` = FBPA `i`), or `0` for a
    /// private unknown-mask observation.
    pub enabled_mask: u16,
    /// Bit `i` is set iff both subpartitions of FBPA `i` had SEC read cleanly.
    pub valid_sbe_mask: u16,
    /// Bit `i` is set iff both subpartitions of FBPA `i` had DED read cleanly.
    pub valid_dbe_mask: u16,
}

impl FbpaEccSnapshot {
    pub const fn zero() -> Self {
        Self {
            total_sbe: 0,
            total_dbe: 0,
            subp_sbe: [0; FBPA_ECC_COUNTER_SLOTS],
            subp_dbe: [0; FBPA_ECC_COUNTER_SLOTS],
            valid_partitions: 0,
            valid_subp_sbe_mask: 0,
            valid_subp_dbe_mask: 0,
            enabled_mask: 0,
            valid_sbe_mask: 0,
            valid_dbe_mask: 0,
        }
    }

    /// Resets all fields in place without emitting `memset`.
    pub fn clear(&mut self) {
        self.total_sbe = 0;
        self.total_dbe = 0;
        let mut i = 0usize;
        while i < FBPA_ECC_COUNTER_SLOTS {
            self.subp_sbe[i] = core::hint::black_box(0);
            self.subp_dbe[i] = core::hint::black_box(0);
            i += 1;
        }
        self.valid_partitions = 0;
        self.valid_subp_sbe_mask = 0;
        self.valid_subp_dbe_mask = 0;
        self.enabled_mask = 0;
        self.valid_sbe_mask = 0;
        self.valid_dbe_mask = 0;
    }

    /// Sums both subpartitions' SEC counts for FBPA `part` as `u32` (never saturating at
    /// `u16::MAX`) when both read cleanly, else `0`.
    #[inline]
    pub fn per_fbpa_sbe(&self, part: usize) -> u32 {
        if part >= FBPA_COUNT || (self.valid_sbe_mask & (1u16 << part)) == 0 {
            return 0;
        }
        u32::from(self.subp_sbe[part * 2]) + u32::from(self.subp_sbe[part * 2 + 1])
    }

    /// Sums both subpartitions' DED counts for FBPA `part` as `u32` (never saturating at
    /// `u16::MAX`) when both read cleanly, else `0`.
    #[inline]
    pub fn per_fbpa_dbe(&self, part: usize) -> u32 {
        if part >= FBPA_COUNT || (self.valid_dbe_mask & (1u16 << part)) == 0 {
            return 0;
        }
        u32::from(self.subp_dbe[part * 2]) + u32::from(self.subp_dbe[part * 2 + 1])
    }

    /// Bit `i` is set iff both subpartitions of FBPA `i` had both SEC and DED read cleanly.
    #[inline]
    pub const fn complete_fbpa_mask(&self) -> u16 {
        self.valid_sbe_mask & self.valid_dbe_mask
    }
}

/// Polls enabled GV100 FBPA ECC partitions across both subpartitions into `out`, invoking
/// `on_subp` with independent SEC and DED read results `(fbpa, subp, sec, ded)` whenever at
/// least one counter read succeeds. Every readable subpartition value is stored individually
/// in `out.subp_sbe` / `out.subp_dbe` with its bit set in `out.valid_subp_sbe_mask` /
/// `out.valid_subp_dbe_mask`; partition-level `valid_sbe_mask` / `valid_dbe_mask` are set
/// only when both subpartitions of that partition read cleanly.
fn poll_gv100_fbpa_ecc_into(
    io: &mut impl RegisterIo,
    enabled_mask: u16,
    out: &mut FbpaEccSnapshot,
    mut on_subp: impl FnMut(usize, usize, Option<u16>, Option<u16>),
) {
    out.clear();
    out.enabled_mask = enabled_mask;
    for i in 0..FBPA_COUNT {
        if (enabled_mask & (1u16 << i)) == 0 {
            continue;
        }
        let base = FBPA_ECC_BASE + (i as u32) * FBPA_ECC_STRIDE;
        let mut sbe_ok_subps = 0u32;
        let mut dbe_ok_subps = 0u32;
        let mut part_sbe = 0u32;
        let mut part_dbe = 0u32;
        for s in 0..FBPA_ECC_SUBPARTITIONS {
            let subp = s * FBPA_ECC_SUBP_STRIDE;
            let Ok(status) = io.read32(base + FBPA_ECC_STATUS_OFF + subp) else {
                continue;
            };
            if is_bus_error(status) {
                continue;
            }
            // Lower 16 bits hold the saturated subpartition error counter on GV100 FBPA.
            let subp_sbe = io
                .read32(base + FBPA_ECC_SEC_COUNT_OFF + subp)
                .ok()
                .filter(|&w| !is_bus_error(w))
                .map(|w| (w & 0xffff) as u16);
            let subp_dbe = io
                .read32(base + FBPA_ECC_DED_COUNT_OFF + subp)
                .ok()
                .filter(|&w| !is_bus_error(w))
                .map(|w| (w & 0xffff) as u16);
            let slot = i * (FBPA_ECC_SUBPARTITIONS as usize) + (s as usize);
            let slot_bit = 1u32 << slot;
            if subp_sbe.is_some() || subp_dbe.is_some() {
                on_subp(i, s as usize, subp_sbe, subp_dbe);
            }
            if let Some(sbe) = subp_sbe {
                out.subp_sbe[slot] = core::hint::black_box(sbe);
                out.valid_subp_sbe_mask |= slot_bit;
                sbe_ok_subps += 1;
                part_sbe = part_sbe.saturating_add(u32::from(sbe));
            }
            if let Some(dbe) = subp_dbe {
                out.subp_dbe[slot] = core::hint::black_box(dbe);
                out.valid_subp_dbe_mask |= slot_bit;
                dbe_ok_subps += 1;
                part_dbe = part_dbe.saturating_add(u32::from(dbe));
            }
        }
        let sbe_valid = sbe_ok_subps == FBPA_ECC_SUBPARTITIONS;
        let dbe_valid = dbe_ok_subps == FBPA_ECC_SUBPARTITIONS;
        if sbe_valid {
            out.valid_sbe_mask |= 1u16 << i;
            out.total_sbe = out.total_sbe.saturating_add(u64::from(part_sbe));
        }
        if dbe_valid {
            out.valid_dbe_mask |= 1u16 << i;
            out.total_dbe = out.total_dbe.saturating_add(u64::from(part_dbe));
        }
        if sbe_valid && dbe_valid {
            out.valid_partitions += 1;
        }
    }
}

/// Polls enabled GV100 FBPA ECC partitions across both subpartitions
/// (`0x900000 + i*0x4000 + {0x478, 0x480, 0x488} + 4*s`).
/// Partitions with bit `i` clear in `enabled_mask` (e.g. TITAN V / CMP 100-210's 4 floorswept
/// FBPAs) are never touched; any remaining `0xbadf` partitions are skipped safely.
pub fn poll_gv100_fbpa_ecc_masked(io: &mut impl RegisterIo, enabled_mask: u16) -> FbpaEccSnapshot {
    let mut snap = FbpaEccSnapshot::zero();
    poll_gv100_fbpa_ecc_into(io, enabled_mask, &mut snap, |_, _, _, _| {});
    snap
}

/// Per-counter GV100 FBPA DRAM ECC delta tracker across polls.
///
/// Tracks validity (`sbe_baselined_mask`, `dbe_baselined_mask`, bit `fbpa * 2 + subp`) and
/// previous counts independently for each of the 32 hardware SEC and 32 hardware DED counters:
/// - during the startup baseline poll (`signal_on_delta == false`), each readable counter
///   records its baseline silently;
/// - during runtime (`signal_on_delta == true`), any counter without a startup baseline
///   absorbs a zero reading silently and conservatively surfaces any nonzero reading as an
///   ECC error (preserving backoff across total startup failure, staggered counter recovery,
///   or partial startup polls where the driver cannot distinguish a post-startup error from
///   a historical sticky count);
/// - once a counter is baselined, a transient read failure preserves only that counter's
///   baseline while any readable baselined counter (including the sibling SEC/DED register
///   in the same subpartition) still signals on `cur > prev` (`EccDbe` over `EccSbe`);
/// - an external counter drop (`cur < prev`) re-baselines without signaling so later increments
///   are caught.
#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub struct FbpaEccDeltaTracker {
    sbe_baselined_mask: u32,
    dbe_baselined_mask: u32,
    prev_sbe: [u16; FBPA_ECC_COUNTER_SLOTS],
    prev_dbe: [u16; FBPA_ECC_COUNTER_SLOTS],
}

impl Default for FbpaEccDeltaTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl FbpaEccDeltaTracker {
    pub const fn new() -> Self {
        Self {
            sbe_baselined_mask: 0,
            dbe_baselined_mask: 0,
            prev_sbe: [0; FBPA_ECC_COUNTER_SLOTS],
            prev_dbe: [0; FBPA_ECC_COUNTER_SLOTS],
        }
    }

    /// Clears all per-counter baselines.
    #[inline]
    pub fn reset(&mut self) {
        self.sbe_baselined_mask = 0;
        self.dbe_baselined_mask = 0;
    }

    #[inline]
    fn observe_counter(
        mask: &mut u32,
        prev: &mut [u16; FBPA_ECC_COUNTER_SLOTS],
        slot: usize,
        val: u16,
        signal_on_delta: bool,
    ) -> bool {
        let bit = 1u32 << slot;
        let triggered = if (*mask & bit) != 0 {
            signal_on_delta && val > prev[slot]
        } else {
            *mask |= bit;
            // Counter was not baselined at startup: absorb a zero first runtime sample
            // silently and conservatively trigger backoff on any nonzero reading.
            signal_on_delta && val > 0
        };
        prev[slot] = val;
        triggered
    }

    /// Polls enabled GV100 FBPA partitions into `out`, updating per-counter baselines and
    /// returning any genuine backoff trigger (`EccDbe` takes precedence over `EccSbe`).
    pub fn poll_masked_into(
        &mut self,
        io: &mut impl RegisterIo,
        enabled_mask: u16,
        signal_on_delta: bool,
        out: &mut FbpaEccSnapshot,
    ) -> Option<HbmBackoffReason> {
        let mut saw_sbe = false;
        let mut saw_dbe = false;
        poll_gv100_fbpa_ecc_into(io, enabled_mask, out, |i, s, sbe, dbe| {
            let slot = i * (FBPA_ECC_SUBPARTITIONS as usize) + s;
            if let Some(v) = sbe
                && Self::observe_counter(
                    &mut self.sbe_baselined_mask,
                    &mut self.prev_sbe,
                    slot,
                    v,
                    signal_on_delta,
                )
            {
                saw_sbe = true;
            }
            if let Some(v) = dbe
                && Self::observe_counter(
                    &mut self.dbe_baselined_mask,
                    &mut self.prev_dbe,
                    slot,
                    v,
                    signal_on_delta,
                )
            {
                saw_dbe = true;
            }
        });
        if saw_dbe {
            Some(HbmBackoffReason::EccDbe)
        } else if saw_sbe {
            Some(HbmBackoffReason::EccSbe)
        } else {
            None
        }
    }

    /// Polls enabled GV100 FBPA partitions, updating per-counter baselines and returning the
    /// raw snapshot along with any genuine backoff trigger (`EccDbe` takes precedence over
    /// `EccSbe`).
    pub fn poll_masked(
        &mut self,
        io: &mut impl RegisterIo,
        enabled_mask: u16,
        signal_on_delta: bool,
    ) -> (FbpaEccSnapshot, Option<HbmBackoffReason>) {
        let mut snap = FbpaEccSnapshot::zero();
        let reason = self.poll_masked_into(io, enabled_mask, signal_on_delta, &mut snap);
        (snap, reason)
    }

    /// Polls ECC counters for both HBM backoff and RM telemetry into caller-owned `out`,
    /// returning `(has_snapshot, backoff_reason)`.
    ///
    /// When `known_mask` is `Some(mask)` (`mask != 0`), polls only enabled partitions and
    /// returns `has_snapshot = true`. When `known_mask` is `None` (or `Some(0)`, because the
    /// enabled-FBPA fuse read failed), still polls all 16 slots (`u16::MAX`, skipping `0xbadf`
    /// floorswept partitions) so counter-driven HBM backoff stays active, and returns a
    /// private snapshot marked `enabled_mask == 0` (`valid_partitions == 0`, `total_sbe == 0`,
    /// `total_dbe == 0`, `valid_sbe_mask == 0`, `valid_dbe_mask == 0`) whenever at least one
    /// subpartition counter was readable so RM can privately retain startup baselines and
    /// observe runtime counter zeroes/drops per subpartition while keeping public DRAM
    /// telemetry unavailable until the enabled partition mask is confirmed.
    pub fn poll_for_telemetry_into(
        &mut self,
        io: &mut impl RegisterIo,
        known_mask: Option<u16>,
        signal_on_delta: bool,
        out: &mut FbpaEccSnapshot,
    ) -> (bool, Option<HbmBackoffReason>) {
        match known_mask.filter(|&m| m != 0) {
            Some(mask) => {
                let reason = self.poll_masked_into(io, mask, signal_on_delta, out);
                (true, reason)
            }
            None => {
                let reason = self.poll_masked_into(io, u16::MAX, signal_on_delta, out);
                if (out.valid_subp_sbe_mask | out.valid_subp_dbe_mask) != 0 {
                    out.enabled_mask = 0;
                    out.valid_partitions = 0;
                    out.valid_sbe_mask = 0;
                    out.valid_dbe_mask = 0;
                    out.total_sbe = 0;
                    out.total_dbe = 0;
                    (true, reason)
                } else {
                    (false, reason)
                }
            }
        }
    }

    /// Convenience value-returning wrapper over [`Self::poll_for_telemetry_into`].
    pub fn poll_for_telemetry(
        &mut self,
        io: &mut impl RegisterIo,
        known_mask: Option<u16>,
        signal_on_delta: bool,
    ) -> (Option<FbpaEccSnapshot>, Option<HbmBackoffReason>) {
        let mut snap = FbpaEccSnapshot::zero();
        let (has_snap, reason) =
            self.poll_for_telemetry_into(io, known_mask, signal_on_delta, &mut snap);
        (has_snap.then_some(snap), reason)
    }
}

/// Polls all 16 GV100 FBPA ECC partitions across both subpartitions
/// (`0x900000 + i*0x4000 + {0x478, 0x480, 0x488} + 4*s`).
/// Floorswept or `0xbadf` partitions are skipped safely.
pub fn poll_gv100_fbpa_ecc(io: &mut impl RegisterIo) -> FbpaEccSnapshot {
    poll_gv100_fbpa_ecc_masked(io, u16::MAX)
}

/// Lifecycle state of an [`HbmSession`]. Any state other than [`HbmSessionState::Ready`]
/// inhibits further HBMPLL register writes to protect the card from blind stepping.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HbmSessionState {
    Ready,
    SurveyFailed,
    RolledBack,
    ClockUnknown,
}

/// Safe HBM2 clock management session combining verified baseline survey/restore
/// (`SurveyFailed`/`RolledBack`/`ClockUnknown` write-inhibit) with [`HbmAutoBackoff`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HbmSession {
    pub state: HbmSessionState,
    pub baseline: Option<HbmCoeff>,
    pub current_khz: u32,
    pub backoff: HbmAutoBackoff,
    /// The read that refused the card in the latest start or step, when one did: the
    /// baseline survey, the step's own survey or canary, or the survey after a rollback.
    pub survey_fault: Option<HbmSurveyFault>,
    /// The NDIV the latest start or step acted on: the `v100_hbm_ndiv` request at start,
    /// or the effective target of a step (for `v100_hbm_ndiv = 0` with a baseline, the
    /// baseline NDIV being restored). Zero only when no target was requested.
    pub target_ndiv: u8,
    /// Enabled FBPA partition mask cached from the baseline survey so a transient fuse-read
    /// glitch at teardown cannot block restoring the card to `baseline`.
    pub enabled_fbpa_mask: Option<u16>,
}

/// What an [`HbmSession`] step did to the HBM2 clock, for the kernel log (#399).
///
/// [`HbmUnlockStatus`] alone cannot be logged: `FailedRolledBack` covers both "the survey
/// refused the card, nothing was written" and "the PLL did not take the new NDIV and was
/// rolled back", and `Skipped` covers both "no target requested" and "PLL is not at a stock
/// coefficient". Discriminants are shared with `nv_rs_hbm_clock_outcome_log` in `gpu_owner.c`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum HbmOutcome {
    /// No target requested (`v100_hbm_ndiv = 0`); baseline surveyed, clock untouched.
    Disabled = 0,
    /// Target requested but the surveyed PLL is not a stock coefficient; clock untouched.
    NonStockPll = 1,
    /// Clock already at (or, for the initial unlock, above) the target; clock untouched.
    AlreadyAtTarget = 2,
    /// New NDIV programmed, locked and read back on every partition.
    Unlocked = 3,
    /// A survey refused the card before the target write (the baseline survey, the one a
    /// start or step runs first, or the `PMC_BOOT_0` canary just before the target write);
    /// the target coefficient was never written and writes stay inhibited. A rollback may
    /// still have rewritten the unchanged baseline, so this is not "no PLL write at all".
    SurveyFailed = 4,
    /// PLL did not lock or read back at the target; verified back at the previous clock.
    RolledBack = 5,
    /// Lock/readback failed and the rollback could not be verified; live clock unknown.
    ClockUnknown = 6,
    /// Request ignored because an earlier failure left the session write-inhibited.
    WriteInhibited = 7,
    /// PLL did not lock or read back at the target and the rollback was verified, but the
    /// survey after it failed; live clock unknown.
    RolledBackSurveyLost = 8,
    /// Target requested but `PMC_BOOT_0` did not read as GV100 just before the attempt;
    /// clock untouched. Says nothing about the PLL coefficient.
    CanaryFailed = 9,
}

impl HbmSession {
    /// Surveys the card's HBM2 PLL baseline and, when `target_ndiv > 0`, attempts the
    /// initial flagship unlock. If survey fails, enters `SurveyFailed` (`current_khz = 0`).
    pub fn begin(
        io: &mut impl RegisterIo,
        target_ndiv: u8,
        mut delay_us: impl FnMut(u32),
    ) -> (Self, HbmUnlockStatus) {
        let (base, enabled_mask) = match survey_gv100_hbm_checked_with_mask(io) {
            Ok(surveyed) => surveyed,
            Err(fault) => {
                let mut backoff = HbmAutoBackoff::new(STOCK_V100_NDIV);
                backoff.user_ndiv = target_ndiv;
                return (
                    Self {
                        state: HbmSessionState::SurveyFailed,
                        baseline: None,
                        current_khz: 0,
                        backoff,
                        survey_fault: Some(fault),
                        target_ndiv,
                        enabled_fbpa_mask: None,
                    },
                    HbmUnlockStatus::FailedRolledBack,
                );
            }
        };
        let mut backoff = HbmAutoBackoff::with_baseline(base.ndiv(), base.ndiv());
        backoff.user_ndiv = target_ndiv;
        let (st, fault) = unlock_gv100_hbm_noted(io, target_ndiv, &mut delay_us);
        match st {
            HbmUnlockStatus::Unlocked { from, to, .. } => {
                backoff.baseline_ndiv = from.ndiv();
                backoff.active_ndiv = to.ndiv();
                (
                    Self {
                        state: HbmSessionState::Ready,
                        baseline: Some(from),
                        current_khz: to.khz(),
                        backoff,
                        survey_fault: None,
                        target_ndiv,
                        enabled_fbpa_mask: Some(enabled_mask),
                    },
                    st,
                )
            }
            HbmUnlockStatus::AlreadyAtOrAbove { current } => {
                backoff.active_ndiv = current.ndiv();
                (
                    Self {
                        state: HbmSessionState::Ready,
                        baseline: Some(base),
                        current_khz: current.khz(),
                        backoff,
                        survey_fault: None,
                        target_ndiv,
                        enabled_fbpa_mask: Some(enabled_mask),
                    },
                    st,
                )
            }
            HbmUnlockStatus::Skipped => (
                Self {
                    state: HbmSessionState::Ready,
                    baseline: Some(base),
                    current_khz: base.khz(),
                    backoff,
                    survey_fault: fault,
                    target_ndiv,
                    enabled_fbpa_mask: Some(enabled_mask),
                },
                st,
            ),
            HbmUnlockStatus::FailedRolledBack => {
                let after = survey_gv100_hbm_checked(io);
                let (state, khz, survey_fault) = match (fault, after) {
                    // Refused before the target write: not a rollback, whatever the survey after says.
                    (Some(refused), Ok(cur)) => {
                        (HbmSessionState::SurveyFailed, cur.khz(), Some(refused))
                    }
                    (Some(refused), Err(_)) => (HbmSessionState::SurveyFailed, 0, Some(refused)),
                    (None, Ok(cur)) => (HbmSessionState::RolledBack, cur.khz(), None),
                    // Rollback verified by the unlock, then lost sight of the clock.
                    (None, Err(lost)) => (HbmSessionState::ClockUnknown, 0, Some(lost)),
                };
                (
                    Self {
                        state,
                        baseline: Some(base),
                        current_khz: khz,
                        backoff,
                        survey_fault,
                        target_ndiv,
                        enabled_fbpa_mask: Some(enabled_mask),
                    },
                    st,
                )
            }
            HbmUnlockStatus::FailedUnverified { from } => (
                Self {
                    state: HbmSessionState::ClockUnknown,
                    baseline: Some(from),
                    current_khz: 0,
                    backoff,
                    survey_fault: fault,
                    target_ndiv,
                    enabled_fbpa_mask: Some(enabled_mask),
                },
                st,
            ),
        }
    }

    #[inline]
    pub const fn write_inhibited(&self) -> bool {
        !matches!(self.state, HbmSessionState::Ready)
    }

    /// Classifies `status` — as just returned by [`HbmSession::begin`], [`HbmSession::step_to`]
    /// or one of the `on_*` steps of this session — for the kernel log. `Disabled` is
    /// reserved for a start or step whose effective target was zero: a refused baseline
    /// restoration (`v100_hbm_ndiv = 0`) is classified by its actual skip reason.
    pub const fn outcome(&self, status: HbmUnlockStatus) -> HbmOutcome {
        match status {
            HbmUnlockStatus::Unlocked { .. } => HbmOutcome::Unlocked,
            HbmUnlockStatus::AlreadyAtOrAbove { .. } => HbmOutcome::AlreadyAtTarget,
            HbmUnlockStatus::FailedUnverified { .. } => HbmOutcome::ClockUnknown,
            HbmUnlockStatus::FailedRolledBack => match self.state {
                HbmSessionState::SurveyFailed => HbmOutcome::SurveyFailed,
                // `FailedRolledBack` means the rollback itself was verified (an unverified
                // one is `FailedUnverified`); the clock was lost by the survey after it.
                HbmSessionState::ClockUnknown => HbmOutcome::RolledBackSurveyLost,
                HbmSessionState::Ready | HbmSessionState::RolledBack => HbmOutcome::RolledBack,
            },
            HbmUnlockStatus::Skipped => {
                if self.write_inhibited() {
                    HbmOutcome::WriteInhibited
                } else if self.target_ndiv == 0 {
                    HbmOutcome::Disabled
                } else if self.survey_fault.is_some() {
                    HbmOutcome::CanaryFailed
                } else {
                    HbmOutcome::NonStockPll
                }
            }
        }
    }

    /// Programs a new NDIV target if not write-inhibited. On lock failure, rolls back
    /// and inhibits further writes (`RolledBack` or `ClockUnknown`).
    pub fn step_to(
        &mut self,
        io: &mut impl RegisterIo,
        target_ndiv: u8,
        mut delay_us: impl FnMut(u32),
    ) -> HbmUnlockStatus {
        if self.write_inhibited() {
            return HbmUnlockStatus::Skipped;
        }
        self.target_ndiv = target_ndiv;
        // Downward safety steps (live ECC backoff or sysfs return to baseline) fall back to
        // the cached static silicon floorsweep mask on a transient fuse-read glitch so an
        // elevated clock can always be lowered while the GPU stays in service. Upward steps
        // still require a fresh fuse read.
        let downward_fallback = self.baseline.and_then(|base| {
            let clamped = target_ndiv.clamp(MIN_STOCK_NDIV, MAX_SAFE_NDIV);
            if target_ndiv != 0 && base.with_ndiv(clamped).khz() <= self.current_khz {
                self.enabled_fbpa_mask
            } else {
                None
            }
        });
        let (st, fault) = set_gv100_hbm_ndiv_noted_with_fallback(
            io,
            target_ndiv,
            downward_fallback,
            &mut delay_us,
        );
        self.survey_fault = fault;
        match st {
            HbmUnlockStatus::Unlocked { to, .. } => {
                self.backoff.active_ndiv = to.ndiv();
                self.current_khz = to.khz();
            }
            HbmUnlockStatus::AlreadyAtOrAbove { current } => {
                self.backoff.active_ndiv = current.ndiv();
                self.current_khz = current.khz();
            }
            HbmUnlockStatus::FailedRolledBack => {
                let after = survey_gv100_hbm_with_fallback(io, downward_fallback);
                // Refused before the target write: a survey failure, not a rollback.
                self.state = match (fault, &after) {
                    (Some(_), _) => HbmSessionState::SurveyFailed,
                    (None, Ok(_)) => HbmSessionState::RolledBack,
                    (None, Err(_)) => HbmSessionState::ClockUnknown,
                };
                match after {
                    Ok(cur) => {
                        self.backoff.active_ndiv = cur.ndiv();
                        self.current_khz = cur.khz();
                    }
                    Err(lost) => {
                        self.current_khz = 0;
                        if fault.is_none() {
                            self.survey_fault = Some(lost);
                        }
                    }
                }
            }
            HbmUnlockStatus::FailedUnverified { from } => {
                if self.baseline.is_none() {
                    self.baseline = Some(from);
                }
                self.state = HbmSessionState::ClockUnknown;
                self.current_khz = 0;
            }
            HbmUnlockStatus::Skipped => {}
        }
        st
    }

    #[inline]
    fn sync_baseline(&mut self) {
        if let Some(base) = self.baseline {
            self.backoff.baseline_ndiv = base.ndiv();
        }
    }

    /// Steps down one rung on instability (CE timeout / ECC error / RC fault).
    pub fn on_instability(
        &mut self,
        io: &mut impl RegisterIo,
        delay_us: impl FnMut(u32),
    ) -> Option<HbmUnlockStatus> {
        if self.write_inhibited() {
            return None;
        }
        self.sync_baseline();
        let next = self.backoff.on_instability()?;
        Some(self.step_to(io, next, delay_us))
    }

    /// Polls `v100_hbm_ndiv` when no explicit sysfs write generation change occurred.
    /// Writing `0` actively restores the surveyed hardware baseline NDIV.
    pub fn on_user_request(
        &mut self,
        io: &mut impl RegisterIo,
        requested_ndiv: u8,
        delay_us: impl FnMut(u32),
    ) -> Option<HbmUnlockStatus> {
        if self.write_inhibited() {
            return None;
        }
        self.sync_baseline();
        let target = self.backoff.on_user_request(requested_ndiv)?;
        Some(self.step_to(io, target, delay_us))
    }

    /// Applies an explicit sysfs write to `v100_hbm_ndiv` / `v100_hbm_ndiv_map` (#260),
    /// allowing the user to re-apply the *same* NDIV value after an adaptive backoff.
    pub fn on_user_write(
        &mut self,
        io: &mut impl RegisterIo,
        requested_ndiv: u8,
        delay_us: impl FnMut(u32),
    ) -> Option<HbmUnlockStatus> {
        if self.write_inhibited() {
            return None;
        }
        self.sync_baseline();
        let target = self.backoff.on_user_write(requested_ndiv)?;
        Some(self.step_to(io, target, delay_us))
    }

    /// Restores the verified baseline HBM2 PLL coefficient on teardown and verifies readback.
    pub fn restore(&mut self, io: &mut impl RegisterIo, mut delay_us: impl FnMut(u32)) -> bool {
        let Some(base) = self.baseline else {
            return false;
        };
        if let Err(fault) =
            program_coeff_with_fallback(io, base, self.enabled_fbpa_mask, &mut delay_us)
        {
            self.state = HbmSessionState::ClockUnknown;
            self.current_khz = 0;
            self.survey_fault = fault;
            return false;
        }
        match survey_gv100_hbm_with_fallback(io, self.enabled_fbpa_mask) {
            Ok(cur) if cur.ndiv() == base.ndiv() => {
                self.current_khz = cur.khz();
                self.backoff.active_ndiv = cur.ndiv();
                self.survey_fault = None;
                true
            }
            Ok(_) => {
                self.state = HbmSessionState::ClockUnknown;
                self.current_khz = 0;
                self.survey_fault = None;
                false
            }
            Err(fault) => {
                self.state = HbmSessionState::ClockUnknown;
                self.current_khz = 0;
                self.survey_fault = Some(fault);
                false
            }
        }
    }
}

fn parse_dec_u32(s: &[u8]) -> Option<u32> {
    if s.is_empty() {
        return None;
    }
    let mut acc = 0u32;
    for &b in s {
        if !b.is_ascii_digit() {
            return None;
        }
        acc = acc.checked_mul(10)?.checked_add(u32::from(b - b'0'))?;
    }
    Some(acc)
}

fn parse_hex_u16(s: &[u8]) -> Option<u16> {
    if s.is_empty() {
        return None;
    }
    let mut acc = 0u16;
    for &b in s {
        let d = match b {
            b'0'..=b'9' => b - b'0',
            b'a'..=b'f' => b - b'a' + 10,
            b'A'..=b'F' => b - b'A' + 10,
            _ => return None,
        };
        acc = acc.checked_mul(16)?.checked_add(u16::from(d))?;
    }
    Some(acc)
}

fn find_byte(s: &[u8], needle: u8) -> Option<usize> {
    let mut i = 0;
    while i < s.len() {
        if s[i] == needle {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn rfind_byte(s: &[u8], needle: u8) -> Option<usize> {
    let mut i = s.len();
    while i > 0 {
        i -= 1;
        if s[i] == needle {
            return Some(i);
        }
    }
    None
}

fn parse_bdf_entry_bytes(entry_raw: &[u8]) -> Option<(Option<u16>, u8, u8, u8, u32)> {
    let entry = entry_raw.trim_ascii();
    if entry.is_empty() {
        return None;
    }
    let eq_pos = find_byte(entry, b'=')?;
    let bdf = entry[..eq_pos].trim_ascii();
    let val = parse_dec_u32(entry[eq_pos + 1..].trim_ascii())?;
    let dot_pos = rfind_byte(bdf, b'.')?;
    let func = parse_hex_u16(&bdf[dot_pos + 1..]).and_then(|v| u8::try_from(v).ok())?;
    let dev_part = &bdf[..dot_pos];
    let c1 = find_byte(dev_part, b':')?;
    let after_c1 = &dev_part[c1 + 1..];
    let (dom_opt, b_bytes, d_bytes) = match find_byte(after_c1, b':') {
        Some(c2) => {
            let d_tail = &after_c1[c2 + 1..];
            if find_byte(d_tail, b':').is_some() {
                return None;
            }
            let dom = parse_hex_u16(&dev_part[..c1])?;
            (Some(dom), &after_c1[..c2], d_tail)
        }
        None => (None, &dev_part[..c1], after_c1),
    };
    let bus = parse_hex_u16(b_bytes).and_then(|v| u8::try_from(v).ok())?;
    let dev = parse_hex_u16(d_bytes).and_then(|v| u8::try_from(v).ok())?;
    Some((dom_opt, bus, dev, func, val))
}

/// Pure byte-slice parser for comma-separated per-PCI-BDF clock overrides such as
/// `b"0000:81:00.0=67,82:00.0=82"` (avoids pulling prebuilt `libcore` `from_utf8`/`memchr`
/// into `#![no_std]` kernel objects under `-Z function-return=thunk-extern`).
pub fn parse_bdf_clock_override_bytes(
    spec: &[u8],
    domain: u16,
    bus: u8,
    dev: u8,
    func: u8,
) -> Option<u32> {
    let mut matched = None;
    let mut rest = spec;
    while !rest.is_empty() {
        let (entry_raw, next) = match find_byte(rest, b',') {
            Some(pos) => (&rest[..pos], &rest[pos + 1..]),
            None => (rest, &[][..]),
        };
        rest = next;
        let Some((dom_opt, b, d, f, val)) = parse_bdf_entry_bytes(entry_raw) else {
            continue;
        };
        if dom_opt.is_none_or(|dom| dom == domain) && b == bus && d == dev && f == func {
            matched = Some(val);
        }
    }
    matched
}

/// Parses a comma-separated per-PCI-BDF clock override specification such as
/// `"0000:81:00.0=67,82:00.0=82"` (case-insensitive hex BDF, decimal NDIV value)
/// and returns the override for `(domain, bus, dev, func)` if present.
/// Supports both full `dddd:bb:dd.f=val` and short `bb:dd.f=val` (matches any domain).
pub fn parse_bdf_clock_override(
    spec: &str,
    domain: u16,
    bus: u8,
    dev: u8,
    func: u8,
) -> Option<u32> {
    parse_bdf_clock_override_bytes(spec.as_bytes(), domain, bus, dev, func)
}

// ============================================================================
// Multi-generation HBM2 / HBM2e support: GP100 (P100/CMP 100-100),
// GV100 (V100/CMP 100-210), and GA100 (A100/CMP 170HX) — Issues #1 & #170.
// ============================================================================

/// GP100 HBMPLL unicast CFG base (`0x901248`, stride `0x4000`, 580.178.04 `_nv020152rm`).
pub const GP100_HBMPLL_CFG_BASE: u32 = 0x0090_1248;
/// GP100 HBMPLL unicast COEFF base (`0x901250`, stride `0x4000`, 580.178.04 `_nv020152rm`).
pub const GP100_HBMPLL_COEFF_BASE: u32 = 0x0090_1250;
/// GP100 HBMPLL broadcast COEFF write register (`0x9A1250`, 580.178.04 `_nv020152rm`).
pub const GP100_HBMPLL_COEFF_BC: u32 = 0x009a_1250;
/// GP100 active HBMPLL FBPA sites (4 stacks: sites 2, 6, 10, 14).
pub const GP100_HBMPLL_SITES: [u8; 4] = [2, 6, 10, 14];
/// GP100 stock HBM2 NDIV (`53` -> 715.5 MHz at `MDIV=2, PLDIV=1`).
pub const GP100_STOCK_NDIV: u8 = 53;
/// GP100 conservative safety bounds (`45` = 607.5 MHz .. `66` = 891.0 MHz).
pub const GP100_MIN_NDIV: u8 = 45;
pub const GP100_MAX_SAFE_NDIV: u8 = 66;
pub const GP100_BACKOFF_LADDER: [u8; 5] = [66, 62, 58, 55, GP100_STOCK_NDIV];

/// GV100 active HBMPLL FBPA sites (`0..16`).
pub const GV100_HBMPLL_SITES: [u8; 16] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];

/// GA100 FBPA0 HBMPLL priv-level mask (`0x903C7C`); bit 4 (`0x10`) = host level-0 write enable.
pub const GA100_HBMPLL_PLM: u32 = 0x0090_3c7c;
/// `WRITE_PROTECTION_LEVEL0_ENABLE` bit in `GA100_HBMPLL_PLM`.
pub const GA100_PLM_WRITE_L0: u32 = 1 << 4;
/// GA100 active HBMPLL FBPA sites (`0..12`, 6 HBM2e stacks x 2 FBPAs).
pub const GA100_HBMPLL_SITES: [u8; 12] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11];
/// GA100 stock HBM2e NDIV (`64` -> 1728.0 MHz at `MDIV=1, PLDIV=1`).
pub const GA100_STOCK_NDIV: u8 = 64;
/// GA100 conservative safety bounds (`30` = 810 MHz .. `80` = 2160 MHz; serving ref `70` = 1890 MHz).
pub const GA100_MIN_NDIV: u8 = 30;
pub const GA100_MAX_SAFE_NDIV: u8 = 80;
pub const GA100_BACKOFF_LADDER: [u8; 6] = [80, 76, 72, 70, 67, GA100_STOCK_NDIV];

/// GA100 full-sequence HBM2e clock/refresh auxiliary registers (`170tune` / `cmpunlocker`).
pub const GA100_PRI_FENCE: u32 = 0x0012_11fc;
pub const GA100_FBIO_BCAST: u32 = 0x009a_0590;
pub const GA100_HBM_SREF: u32 = 0x009a_031c;
pub const GA100_DDLL_CAL: u32 = 0x009a_11dc;
pub const GA100_DDLL_ST0: u32 = 0x009a_0674;
pub const GA100_DDLL_ST1: u32 = 0x009a_0678;

/// Supported HBM2 / HBM2e GPU generations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HbmArch {
    Gp100,
    Gv100,
    Ga100,
}

impl HbmArch {
    #[inline]
    pub const fn log_id(self) -> u32 {
        match self {
            Self::Gp100 => 1,
            Self::Gv100 => 2,
            Self::Ga100 => 3,
        }
    }
}

/// Result of checking an optional HBMPLL priv-level mask before writing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HbmPlmStatus {
    /// No PLM gate or level-0 host writes are enabled.
    Writable,
    /// Host level-0 write protection is closed (e.g. stock GA100 `0xFFFF_FFCF`).
    Closed { raw_plm: u32 },
    /// Register read returned a bus/PRI error.
    BusError,
}

/// Architecture-parameterized HBM2 / HBM2e PLL profile.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HbmArchProfile {
    pub arch: HbmArch,
    /// Expected `BootId::boot0_arch` (`0x130` GP100, `0x140` GV100, `0x170` GA100).
    pub boot0_arch: u32,
    /// Expected `BootId::boot0_impl` (`0x0` for GP100, GV100, GA100).
    pub boot0_impl: u32,
    pub fbpa_cfg_base: u32,
    pub fbpa_coeff_base: u32,
    pub fbpa_stride: u32,
    pub coeff_write_reg: u32,
    pub plm_reg: Option<u32>,
    pub plm_write_l0_mask: u32,
    pub sites: &'static [u8],
    pub expected_mdiv: u8,
    /// Optional alternate valid stock MDIV (e.g. GP100 boards reporting `0x00013501` with
    /// `MDIV=1, NDIV=53, PLDIV=1` feeding the fixed `/2` HBM2 divider alongside `MDIV=2`).
    pub alt_expected_mdiv: Option<u8>,
    pub expected_pldiv: u8,
    pub min_ndiv: u8,
    pub stock_ndiv: u8,
    pub max_safe_ndiv: u8,
    pub backoff_ladder: &'static [u8],
}

impl HbmArchProfile {
    #[inline]
    pub const fn accepts_mdiv(&self, mdiv: u8) -> bool {
        if mdiv == self.expected_mdiv {
            return true;
        }
        match self.alt_expected_mdiv {
            Some(alt) => mdiv == alt,
            None => false,
        }
    }

    /// Computes effective HBM clock frequency in kHz for `coeff` under `self`.
    /// On GP100 boards reporting `MDIV=1` (`0x00013501`, 1431 MHz VCO feeding a fixed `/2`
    /// HBM2 clock divider), returns `13_500 * NDIV / PLDIV` (= `715_500 kHz` at `NDIV=53`).
    #[inline]
    pub const fn coeff_khz(&self, coeff: HbmCoeff) -> u32 {
        match self.arch {
            HbmArch::Gp100 if coeff.mdiv() == 1 => {
                let p = if coeff.pldiv() == 0 {
                    1
                } else {
                    coeff.pldiv() as u32
                };
                (13_500u32 * (coeff.ndiv() as u32)) / p
            }
            _ => coeff.khz(),
        }
    }
    #[inline]
    pub const fn site_cfg(&self, site: u8) -> u32 {
        self.fbpa_cfg_base + (site as u32) * self.fbpa_stride
    }

    #[inline]
    pub const fn site_coeff(&self, site: u8) -> u32 {
        self.fbpa_coeff_base + (site as u32) * self.fbpa_stride
    }

    #[inline]
    pub const fn matches_boot0(&self, boot0: u32) -> bool {
        if is_bus_error(boot0) || boot0 == 0 {
            return false;
        }
        let id = crate::gpu::chip_arch::BootId::decode(boot0, 0);
        id.boot0_arch == self.boot0_arch && id.boot0_impl == self.boot0_impl
    }

    /// Returns the next lower stability rung strictly below `current_ndiv`.
    pub const fn next_lower_ndiv(&self, current_ndiv: u8) -> Option<u8> {
        let mut i = 0usize;
        while i < self.backoff_ladder.len() {
            let rung = self.backoff_ladder[i];
            if rung < current_ndiv {
                return Some(rung);
            }
            i += 1;
        }
        None
    }
}

/// GP100 (`Tesla P100` / `CMP 100-100`) HBM2 profile (`_nv020152rm`).
/// Accepts both `MDIV=2` (`0x00013502`) and `MDIV=1` (`0x00013501`, 1431 MHz VCO with fixed `/2`
/// HBM2 clock divider), preserving the board's existing `MDIV`/`PLDIV` bits on NDIV updates.
pub const PROFILE_GP100: HbmArchProfile = HbmArchProfile {
    arch: HbmArch::Gp100,
    boot0_arch: 0x130,
    boot0_impl: 0x0,
    fbpa_cfg_base: GP100_HBMPLL_CFG_BASE,
    fbpa_coeff_base: GP100_HBMPLL_COEFF_BASE,
    fbpa_stride: FBPA_STRIDE,
    coeff_write_reg: GP100_HBMPLL_COEFF_BC,
    plm_reg: None,
    plm_write_l0_mask: 0,
    sites: &GP100_HBMPLL_SITES,
    expected_mdiv: STOCK_MDIV,
    alt_expected_mdiv: Some(1),
    expected_pldiv: STOCK_PLDIV,
    min_ndiv: GP100_MIN_NDIV,
    stock_ndiv: GP100_STOCK_NDIV,
    max_safe_ndiv: GP100_MAX_SAFE_NDIV,
    backoff_ladder: &GP100_BACKOFF_LADDER,
};

/// GV100 (`Tesla V100` / `CMP 100-210`) HBM2 profile (`_nv020153rm`).
pub const PROFILE_GV100: HbmArchProfile = HbmArchProfile {
    arch: HbmArch::Gv100,
    boot0_arch: 0x140,
    boot0_impl: 0x0,
    fbpa_cfg_base: FBPA_CFG_BASE,
    fbpa_coeff_base: FBPA_COEFF_BASE,
    fbpa_stride: FBPA_STRIDE,
    coeff_write_reg: HBMPLL_COEFF_MC,
    plm_reg: None,
    plm_write_l0_mask: 0,
    sites: &GV100_HBMPLL_SITES,
    expected_mdiv: STOCK_MDIV,
    alt_expected_mdiv: None,
    expected_pldiv: STOCK_PLDIV,
    min_ndiv: MIN_STOCK_NDIV,
    stock_ndiv: STOCK_V100_NDIV,
    max_safe_ndiv: MAX_SAFE_NDIV,
    backoff_ladder: &HBM_BACKOFF_LADDER,
};

/// GA100 (`A100` / `CMP 170HX`) HBM2e profile (`170tune` / `cmpunlocker`).
pub const PROFILE_GA100: HbmArchProfile = HbmArchProfile {
    arch: HbmArch::Ga100,
    boot0_arch: 0x170,
    boot0_impl: 0x0,
    fbpa_cfg_base: FBPA_CFG_BASE,
    fbpa_coeff_base: FBPA_COEFF_BASE,
    fbpa_stride: FBPA_STRIDE,
    coeff_write_reg: HBMPLL_COEFF_MC,
    plm_reg: Some(GA100_HBMPLL_PLM),
    plm_write_l0_mask: GA100_PLM_WRITE_L0,
    sites: &GA100_HBMPLL_SITES,
    expected_mdiv: 1,
    alt_expected_mdiv: None,
    expected_pldiv: 1,
    min_ndiv: GA100_MIN_NDIV,
    stock_ndiv: GA100_STOCK_NDIV,
    max_safe_ndiv: GA100_MAX_SAFE_NDIV,
    backoff_ladder: &GA100_BACKOFF_LADDER,
};

/// Live HBM2 memory clock of a GP100 (Tesla P100) in kHz, from the PLL coefficient word read at
/// FBPA site 2 (`0x909250`). Uses the same frequency rule as the unlock path
/// ([`HbmArchProfile::coeff_khz`]), so a card holding `0x0001_3501` reports 715 500 kHz and not the
/// 1 431 000 kHz VCO frequency. `None` for an unreadable word or a result outside 400 to 1 500 MHz.
#[inline]
pub const fn gp100_live_mclk_khz(raw_coeff: u32) -> Option<u32> {
    if (raw_coeff >> 20) == 0xbad || raw_coeff == u32::MAX || raw_coeff == 0 {
        return None;
    }
    let khz = PROFILE_GP100.coeff_khz(HbmCoeff(raw_coeff));
    if khz >= 400_000 && khz <= 1_500_000 {
        Some(khz)
    } else {
        None
    }
}

/// Resolves the static [`HbmArchProfile`] matching `PMC_BOOT_0`, if any.
#[inline]
pub const fn profile_for_boot0(boot0: u32) -> Option<&'static HbmArchProfile> {
    if PROFILE_GP100.matches_boot0(boot0) {
        Some(&PROFILE_GP100)
    } else if PROFILE_GV100.matches_boot0(boot0) {
        Some(&PROFILE_GV100)
    } else if PROFILE_GA100.matches_boot0(boot0) {
        Some(&PROFILE_GA100)
    } else {
        None
    }
}

fn check_profile_canary(io: &mut impl RegisterIo, profile: &HbmArchProfile) -> bool {
    match safe_read(io, PMC_BOOT_0) {
        Some(boot0) => profile.matches_boot0(boot0),
        None => false,
    }
}

/// Checks whether host level-0 writes to the HBMPLL COEFF register are permitted.
pub fn check_plm_writable(io: &mut impl RegisterIo, profile: &HbmArchProfile) -> HbmPlmStatus {
    let Some(plm_reg) = profile.plm_reg else {
        return HbmPlmStatus::Writable;
    };
    let Some(raw_plm) = safe_read(io, plm_reg) else {
        return HbmPlmStatus::BusError;
    };
    if (raw_plm & profile.plm_write_l0_mask) != 0 {
        HbmPlmStatus::Writable
    } else {
        HbmPlmStatus::Closed { raw_plm }
    }
}

/// Surveys all active HBMPLL sites for `profile`; returns `Some(coeff)` iff every site is
/// locked (without all-ones / PRI bus errors), agrees on the same coefficient, and passes
/// `PMC_BOOT_0` canary before and after.
pub fn survey_hbm_for_profile(
    io: &mut impl RegisterIo,
    profile: &HbmArchProfile,
) -> Option<HbmCoeff> {
    if profile.sites.is_empty() || !check_profile_canary(io, profile) {
        return None;
    }
    let mut first = 0u32;
    let mut idx = 0usize;
    while idx < profile.sites.len() {
        let site = profile.sites[idx];
        let cfg = safe_read(io, profile.site_cfg(site))?;
        let coeff = safe_read(io, profile.site_coeff(site))?;
        if (cfg & CFG_PLL_LOCK) == 0 {
            return None;
        }
        if idx == 0 {
            first = coeff;
        } else if coeff != first {
            return None;
        }
        idx += 1;
    }
    if !check_profile_canary(io, profile) {
        return None;
    }
    Some(HbmCoeff(first))
}

fn program_coeff_for_profile(
    io: &mut impl RegisterIo,
    profile: &HbmArchProfile,
    coeff: HbmCoeff,
    mut delay_us: impl FnMut(u32),
) -> Option<u32> {
    if profile.sites.is_empty() || !check_profile_canary(io, profile) {
        return None;
    }
    if check_plm_writable(io, profile) != HbmPlmStatus::Writable {
        return None;
    }
    io.write32(profile.coeff_write_reg, coeff.0).ok()?;
    let _ = safe_read(io, profile.site_coeff(profile.sites[0]))?;
    if !check_profile_canary(io, profile) {
        return None;
    }
    let mut elapsed_us = 0u32;
    super::bar0_poll::poll_until_checked(
        LOCK_TIMEOUT_POLLS,
        LOCK_POLL_US,
        || {
            for &site in profile.sites {
                match safe_read(io, profile.site_cfg(site)) {
                    Some(cfg) if (cfg & CFG_PLL_LOCK) != 0 => {}
                    _ => return Ok(0),
                }
            }
            Ok(1)
        },
        |locked| locked != 0,
        |us| {
            delay_us(us);
            elapsed_us = elapsed_us.saturating_add(us);
        },
    )
    .ok()?;
    let confirmed = survey_hbm_for_profile(io, profile)?;
    (confirmed == coeff).then_some(elapsed_us)
}

/// Programs a GP100 / GV100 / GA100 HBM PLL to an exact `target_ndiv` (clamped to the
/// profile's safe range), verifying PLM (on GA100), all-site PLL lock, and readback, with
/// automatic rollback to `from` on failure.
///
/// Unlike [`unlock_gv100_hbm`], which is strictly raise-only, this exact-target setter
/// writes in either direction (raising or lowering) whenever `from.ndiv() != target` and
/// returns [`HbmUnlockStatus::Unlocked`] on verified lock; it returns
/// [`HbmUnlockStatus::AlreadyAtOrAbove`] only when `from.ndiv() == target` (no-op).
/// Returns [`HbmUnlockStatus::Skipped`] when `target_ndiv == 0`, silicon does not match
/// `profile`, or GA100 PLM is closed (`WRITE_L0 == 0`).
pub fn set_hbm_ndiv_for_profile(
    io: &mut impl RegisterIo,
    profile: &HbmArchProfile,
    target_ndiv: u8,
    mut delay_us: impl FnMut(u32),
) -> HbmUnlockStatus {
    if target_ndiv == 0 || !check_profile_canary(io, profile) {
        return HbmUnlockStatus::Skipped;
    }
    if check_plm_writable(io, profile) != HbmPlmStatus::Writable {
        return HbmUnlockStatus::Skipped;
    }
    let target = target_ndiv.clamp(profile.min_ndiv, profile.max_safe_ndiv);
    let Some(from) = survey_hbm_for_profile(io, profile) else {
        return HbmUnlockStatus::FailedRolledBack;
    };
    if !profile.accepts_mdiv(from.mdiv())
        || from.pldiv() != profile.expected_pldiv
        || from.ndiv() < profile.min_ndiv
        || from.ndiv() > profile.max_safe_ndiv
    {
        return HbmUnlockStatus::Skipped;
    }
    if from.ndiv() == target {
        return HbmUnlockStatus::AlreadyAtOrAbove { current: from };
    }
    let to = from.with_ndiv(target);
    match program_coeff_for_profile(io, profile, to, &mut delay_us) {
        Some(lock_us) => HbmUnlockStatus::Unlocked { from, to, lock_us },
        None => {
            if program_coeff_for_profile(io, profile, from, &mut delay_us).is_some() {
                HbmUnlockStatus::FailedRolledBack
            } else {
                HbmUnlockStatus::FailedUnverified { from }
            }
        }
    }
}

/// Restores a GP100 / GV100 / GA100 HBM PLL back to `original` on teardown.
pub fn restore_hbm_for_profile(
    io: &mut impl RegisterIo,
    profile: &HbmArchProfile,
    original: HbmCoeff,
    delay_us: impl FnMut(u32),
) -> bool {
    program_coeff_for_profile(io, profile, original, delay_us).is_some()
}

/// Resolves the effective NDIV override for a PCI BDF (`map` overrides `global`, with an
/// explicit `0` entry forcing stock even if `global > 0`).
pub fn effective_hbm_ndiv_for_bdf(
    global_ndiv: u32,
    map_spec: &[u8],
    domain: u16,
    bus: u8,
    dev: u8,
    func: u8,
) -> u8 {
    let raw = if !map_spec.is_empty() {
        parse_bdf_clock_override_bytes(map_spec, domain, bus, dev, func).unwrap_or(global_ndiv)
    } else {
        global_ndiv
    };
    if raw > u32::from(u8::MAX) {
        u8::MAX
    } else {
        raw as u8
    }
}

/// Multi-generation HBM2/HBM2e runtime clock session with baseline restore & backoff.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MultiGenHbmSession {
    pub profile: &'static HbmArchProfile,
    pub state: HbmSessionState,
    pub baseline: Option<HbmCoeff>,
    pub active_ndiv: u8,
    pub current_khz: u32,
    pub backoff_enabled: bool,
    pub needs_restore: bool,
}

impl MultiGenHbmSession {
    /// Surveys baseline HBMPLL state for `profile` and, if `target_ndiv > 0`, applies it.
    pub fn begin(
        io: &mut impl RegisterIo,
        profile: &'static HbmArchProfile,
        target_ndiv: u8,
        mut delay_us: impl FnMut(u32),
    ) -> (Self, HbmUnlockStatus) {
        let Some(base) = survey_hbm_for_profile(io, profile) else {
            return (
                Self {
                    profile,
                    state: HbmSessionState::SurveyFailed,
                    baseline: None,
                    active_ndiv: profile.stock_ndiv,
                    current_khz: 0,
                    backoff_enabled: false,
                    needs_restore: false,
                },
                HbmUnlockStatus::FailedRolledBack,
            );
        };
        let st = set_hbm_ndiv_for_profile(io, profile, target_ndiv, &mut delay_us);
        match st {
            HbmUnlockStatus::Unlocked { from, to, .. } => (
                Self {
                    profile,
                    state: HbmSessionState::Ready,
                    baseline: Some(from),
                    active_ndiv: to.ndiv(),
                    current_khz: profile.coeff_khz(to),
                    backoff_enabled: true,
                    needs_restore: true,
                },
                st,
            ),
            HbmUnlockStatus::AlreadyAtOrAbove { current } => (
                Self {
                    profile,
                    state: HbmSessionState::Ready,
                    baseline: None,
                    active_ndiv: current.ndiv(),
                    current_khz: profile.coeff_khz(current),
                    backoff_enabled: target_ndiv != 0,
                    needs_restore: false,
                },
                st,
            ),
            HbmUnlockStatus::Skipped => (
                Self {
                    profile,
                    state: HbmSessionState::Ready,
                    baseline: None,
                    active_ndiv: base.ndiv(),
                    current_khz: profile.coeff_khz(base),
                    backoff_enabled: false,
                    needs_restore: false,
                },
                st,
            ),
            HbmUnlockStatus::FailedRolledBack => {
                // `FailedRolledBack` means either the setter's pre-write survey failed (no write
                // attempted) or rollback to the pre-write coefficient verified. In neither case
                // did `begin()` leave a pending restore obligation.
                let (state, active, khz) = match survey_hbm_for_profile(io, profile) {
                    Some(cur) => (
                        HbmSessionState::RolledBack,
                        cur.ndiv(),
                        profile.coeff_khz(cur),
                    ),
                    None => (HbmSessionState::ClockUnknown, base.ndiv(), 0),
                };
                (
                    Self {
                        profile,
                        state,
                        baseline: None,
                        active_ndiv: active,
                        current_khz: khz,
                        backoff_enabled: false,
                        needs_restore: false,
                    },
                    st,
                )
            }
            HbmUnlockStatus::FailedUnverified { from } => (
                Self {
                    profile,
                    state: HbmSessionState::ClockUnknown,
                    baseline: Some(from),
                    active_ndiv: from.ndiv(),
                    current_khz: 0,
                    backoff_enabled: false,
                    needs_restore: true,
                },
                st,
            ),
        }
    }

    /// Steps down one stability ladder rung if live ECC or compute instability is observed.
    pub fn step_down_on_instability(
        &mut self,
        io: &mut impl RegisterIo,
        mut delay_us: impl FnMut(u32),
    ) -> Option<HbmUnlockStatus> {
        if !self.backoff_enabled || self.state != HbmSessionState::Ready {
            return None;
        }
        let live = survey_hbm_for_profile(io, self.profile)?;
        let Some(next) = self.profile.next_lower_ndiv(live.ndiv()) else {
            self.active_ndiv = live.ndiv();
            self.current_khz = self.profile.coeff_khz(live);
            return None;
        };
        let st = set_hbm_ndiv_for_profile(io, self.profile, next, &mut delay_us);
        match st {
            HbmUnlockStatus::Unlocked { from, to, .. } => {
                if self.baseline.is_none() {
                    self.baseline = Some(from);
                }
                self.needs_restore = true;
                self.active_ndiv = to.ndiv();
                self.current_khz = self.profile.coeff_khz(to);
            }
            HbmUnlockStatus::AlreadyAtOrAbove { current } => {
                self.active_ndiv = current.ndiv();
                self.current_khz = self.profile.coeff_khz(current);
            }
            HbmUnlockStatus::FailedRolledBack => match survey_hbm_for_profile(io, self.profile) {
                Some(cur) if cur.ndiv() == live.ndiv() => {
                    self.state = HbmSessionState::RolledBack;
                    self.active_ndiv = cur.ndiv();
                    self.current_khz = self.profile.coeff_khz(cur);
                }
                Some(cur) => {
                    // Do not create a new restore obligation when no unrolled-back write occurred,
                    // while preserving any obligation from an earlier tune.
                    self.state = HbmSessionState::ClockUnknown;
                    self.active_ndiv = cur.ndiv();
                    self.current_khz = 0;
                }
                None => {
                    self.state = HbmSessionState::ClockUnknown;
                    self.current_khz = 0;
                }
            },
            HbmUnlockStatus::FailedUnverified { from } => {
                if self.baseline.is_none() {
                    self.baseline = Some(from);
                }
                self.state = HbmSessionState::ClockUnknown;
                self.current_khz = 0;
                self.needs_restore = true;
            }
            HbmUnlockStatus::Skipped => {
                self.state = HbmSessionState::ClockUnknown;
                self.current_khz = 0;
            }
        }
        Some(st)
    }

    /// Restores the factory baseline HBMPLL coefficient on teardown.
    pub fn restore(&mut self, io: &mut impl RegisterIo, mut delay_us: impl FnMut(u32)) -> bool {
        if !self.needs_restore {
            return false;
        }
        let Some(base) = self.baseline else {
            return false;
        };
        if !restore_hbm_for_profile(io, self.profile, base, &mut delay_us) {
            self.state = HbmSessionState::ClockUnknown;
            self.current_khz = 0;
            return false;
        }
        self.active_ndiv = base.ndiv();
        self.current_khz = self.profile.coeff_khz(base);
        self.baseline = None;
        self.needs_restore = false;
        true
    }
}

/// Canonical order- and format-independent 64-bit hash of a `v100_hbm_ndiv_map`
/// byte buffer, treating short `bb:dd.f=val` entries as having `default_domain`
/// so equivalent parsed rewrites (e.g. `81:00.0=81` vs `0000:81:00.0=81` or
/// whitespace/order changes) hash identically while edits to another GPU's value
/// produce a distinct hash.
pub fn hash_bdf_clock_map_bytes_for_domain(spec: &[u8], default_domain: u16) -> u64 {
    let mut acc = 0u64;
    let mut count = 0u64;
    let mut rest = spec;
    while !rest.is_empty() {
        let (entry_raw, next) = match find_byte(rest, b',') {
            Some(pos) => (&rest[..pos], &rest[pos + 1..]),
            None => (rest, &[][..]),
        };
        rest = next;
        let entry = entry_raw.trim_ascii();
        if entry.is_empty() {
            continue;
        }
        let mut h = 0xcbf2_9ce4_8422_2325u64;
        if let Some((dom_opt, b, d, f, val)) = parse_bdf_entry_bytes(entry) {
            let dom = dom_opt.unwrap_or(default_domain);
            // Hash the NDIV value that the consumer applies (clamped to u8::MAX).
            let val = val.min(255);
            let canonical = [
                1u8,
                (dom & 0xff) as u8,
                (dom >> 8) as u8,
                b,
                d,
                f,
                (val & 0xff) as u8,
                ((val >> 8) & 0xff) as u8,
                ((val >> 16) & 0xff) as u8,
                ((val >> 24) & 0xff) as u8,
            ];
            let mut i = 0;
            while i < canonical.len() {
                h ^= u64::from(canonical[i]);
                h = h.wrapping_mul(0x0100_0000_01b3);
                i += 1;
            }
        } else {
            // Preserve unparseable tokens in the hash so edits to malformed entries stay distinct.
            h ^= 0xff;
            h = h.wrapping_mul(0x0100_0000_01b3);
            let mut i = 0;
            while i < entry.len() {
                h ^= u64::from(entry[i]);
                h = h.wrapping_mul(0x0100_0000_01b3);
                i += 1;
            }
        }
        // Finalize per-entry avalanche before commutative accumulation.
        h ^= h >> 33;
        h = h.wrapping_mul(0xff51_afd7_ed55_8ccd);
        h ^= h >> 33;
        acc = acc.wrapping_add(h);
        count += 1;
    }
    acc ^ count.wrapping_mul(0x9e37_79b9_7f4a_7c15)
}

/// Canonical 64-bit hash of a `v100_hbm_ndiv_map` byte buffer assuming PCI domain 0
/// for short `bb:dd.f=val` entries.
pub fn hash_bdf_clock_map_bytes(spec: &[u8]) -> u64 {
    hash_bdf_clock_map_bytes_for_domain(spec, 0)
}

/// Snapshot of the HBM NDIV sysfs parameters as seen by one GPU.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HbmNdivSnapshot {
    pub ndiv: u8,
    pub map_entry: Option<u8>,
    pub map_hash: u64,
    pub global_gen: u32,
    pub map_gen: u32,
}

/// Per-GPU tracker determining whether a new sysfs write to `v100_hbm_ndiv` or
/// `v100_hbm_ndiv_map` explicitly targeted this GPU (and should therefore clear
/// an active backoff and re-apply even when the requested NDIV equals the
/// previous request).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HbmWriteTracker {
    prev_map_entry: Option<u8>,
    prev_map_hash: u64,
    seen_global_gen: u32,
    seen_map_gen: u32,
}

impl HbmWriteTracker {
    pub const fn new(initial: HbmNdivSnapshot) -> Self {
        Self {
            prev_map_entry: initial.map_entry,
            prev_map_hash: initial.map_hash,
            seen_global_gen: initial.global_gen,
            seen_map_gen: initial.map_gen,
        }
    }

    /// Observe the latest sysfs snapshot and return `true` iff an explicit write
    /// targeted this GPU:
    /// - When governed by a per-BDF map entry (`cur.map_entry.is_some()`), returns
    ///   `true` on a new `map_gen` only if this GPU's entry changed OR the user
    ///   re-wrote the identical map string. Editing another GPU's entry in the
    ///   shared map leaves this GPU's backed-off clock intact.
    /// - When governed by global `v100_hbm_ndiv` (`cur.map_entry.is_none()`),
    ///   returns `true` on a new `global_gen`.
    pub fn observe(&mut self, cur: HbmNdivSnapshot) -> bool {
        let global_wrote = cur.global_gen != self.seen_global_gen;
        let map_wrote = cur.map_gen != self.seen_map_gen;
        let targets_this_gpu = if cur.map_entry.is_some() {
            map_wrote
                && (cur.map_entry != self.prev_map_entry || cur.map_hash == self.prev_map_hash)
        } else {
            global_wrote
        };
        self.prev_map_entry = cur.map_entry;
        self.prev_map_hash = cur.map_hash;
        self.seen_global_gen = cur.global_gen;
        self.seen_map_gen = cur.map_gen;
        targets_this_gpu
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nv_rs_abi::NvStatus;

    struct MockGv100 {
        boot0: u32,
        coeff: [u32; FBPA_COUNT],
        cfg: [u32; FBPA_COUNT],
        num_fbpas: u32,
        fbio_fuse: u32,
        writes: usize,
        read_forbidden: bool,
    }

    impl MockGv100 {
        fn new(ndiv: u8) -> Self {
            let c = HbmCoeff(0x0001_0002 | ((ndiv as u32) << 8)).0;
            Self {
                boot0: BOOT0_GV100,
                coeff: [c; FBPA_COUNT],
                cfg: [CFG_PLL_LOCK; FBPA_COUNT],
                // Tesla V100 under the stock driver: 0x2243c = 0x10, 0x21c14 = 0.
                num_fbpas: 0x10,
                fbio_fuse: 0,
                writes: 0,
                read_forbidden: false,
            }
        }
    }

    impl RegisterIo for MockGv100 {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            if is_forbidden_read(offset) {
                self.read_forbidden = true;
                return Err(NvStatus::INVALID_ARGUMENT);
            }
            if offset == PMC_BOOT_0 {
                return Ok(self.boot0);
            }
            if offset == PTOP_SCAL_NUM_FBPAS {
                return Ok(self.num_fbpas);
            }
            if offset == FUSE_OPT_FBIO {
                return Ok(self.fbio_fuse);
            }
            for i in 0..FBPA_COUNT {
                if offset == fbpa_cfg(i) {
                    return Ok(self.cfg[i]);
                }
                if offset == fbpa_coeff(i) {
                    return Ok(self.coeff[i]);
                }
            }
            Ok(0)
        }

        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            self.writes += 1;
            if offset == HBMPLL_COEFF_MC {
                // The multicast write reaches the partitions that exist; a fused-off one
                // keeps answering with its bus-error word.
                for c in self.coeff.iter_mut().filter(|c| !is_bus_error(**c)) {
                    *c = value;
                }
            }
            Ok(())
        }
    }

    #[test]
    fn gv100_hbm_unlock_877_to_1053_and_restore() {
        let mut gpu = MockGv100::new(65);
        assert_eq!(HbmCoeff(gpu.coeff[0]).khz(), 877_500);
        let st = unlock_gv100_hbm(&mut gpu, DEFAULT_TARGET_NDIV, |_| {});
        assert_eq!(
            st,
            HbmUnlockStatus::Unlocked {
                from: HbmCoeff(0x0001_4102),
                to: HbmCoeff(0x0001_4e02),
                lock_us: 0,
            }
        );
        assert!(!gpu.read_forbidden);
        assert_eq!(HbmCoeff(gpu.coeff[0]).khz(), 1_053_000);
        assert!(restore_gv100_hbm(&mut gpu, HbmCoeff(0x0001_4102), |_| {}));
        assert_eq!(HbmCoeff(gpu.coeff[0]).khz(), 877_500);
    }

    #[test]
    fn gv100_hbm_leaves_v100s_untouched_and_skips_non_gv100() {
        let mut v100s = MockGv100::new(82);
        assert_eq!(
            unlock_gv100_hbm(&mut v100s, DEFAULT_TARGET_NDIV, |_| {}),
            HbmUnlockStatus::AlreadyAtOrAbove {
                current: HbmCoeff(0x0001_5202),
            }
        );
        assert_eq!(v100s.writes, 0);

        let mut other = MockGv100::new(65);
        other.boot0 = 0x1620_00a1; // TU102
        assert_eq!(
            unlock_gv100_hbm(&mut other, DEFAULT_TARGET_NDIV, |_| {}),
            HbmUnlockStatus::Skipped
        );
        assert_eq!(other.writes, 0);
    }

    #[test]
    fn adaptive_hbm_backoff_ladder_and_bidirectional_step_down() {
        let mut backoff = HbmAutoBackoff::new(82);
        assert_eq!(backoff.on_instability(), Some(78));
        assert_eq!(backoff.on_instability(), Some(74));
        assert_eq!(backoff.on_instability(), Some(70));
        assert_eq!(backoff.on_instability(), Some(67));
        assert_eq!(backoff.on_instability(), Some(65));
        assert_eq!(backoff.on_instability(), None);
        assert_eq!(backoff.backoff_count, 5);

        // User can explicitly override via sysfs (both up and down to stock 0 -> 65).
        assert_eq!(backoff.on_user_request(78), Some(78));
        assert_eq!(backoff.on_user_request(0), Some(65));

        // Issue #260: after backing off from 81 -> 78, polling 81 must preserve backoff,
        // while an explicit sysfs re-write of the *same* 81 must climb back to 81.
        let mut b2 = HbmAutoBackoff::new(81);
        assert_eq!(b2.on_instability(), Some(78));
        assert_eq!(b2.on_user_request(81), None);
        assert_eq!(b2.active_ndiv, 78);
        assert_eq!(b2.on_user_write(81), Some(81));
        assert_eq!(b2.active_ndiv, 81);
        assert_eq!(b2.ceiling_ndiv, 81);
        // Re-writing 81 when already running at 81 is a no-op.
        assert_eq!(b2.on_user_write(81), None);

        // Issue #260: only DRAM/ECC Xids qualify for HBM backoff, not generic MMU/GR Xids.
        for ecc_xid in [48, 63, 64, 94, 95] {
            assert!(is_hbm_ecc_xid(ecc_xid), "expected ECC Xid {ecc_xid}");
        }
        for non_ecc_xid in [0, 8, 13, 31, 32, 43, 45, 79] {
            assert!(
                !is_hbm_ecc_xid(non_ecc_xid),
                "unexpected ECC Xid {non_ecc_xid}"
            );
        }

        // Bidirectional hardware PLL programming: 65 -> 82 -> 67 -> 65.
        let mut gpu = MockGv100::new(65);
        assert!(matches!(
            set_gv100_hbm_ndiv(&mut gpu, 82, |_| {}),
            HbmUnlockStatus::Unlocked { to, .. } if to.ndiv() == 82
        ));
        assert!(matches!(
            set_gv100_hbm_ndiv(&mut gpu, 67, |_| {}),
            HbmUnlockStatus::Unlocked { from, to, .. } if from.ndiv() == 82 && to.ndiv() == 67
        ));
        assert!(matches!(
            set_gv100_hbm_ndiv(&mut gpu, 65, |_| {}),
            HbmUnlockStatus::Unlocked { from, to, .. } if from.ndiv() == 67 && to.ndiv() == 65
        ));
    }

    /// GV100 whose multicast PLL write can be made to misbehave, for the outcome tests.
    struct MockStubbornGv100 {
        gpu: MockGv100,
        /// Writes of this NDIV are dropped: the partitions keep the previous coefficient.
        refuse_ndiv: Option<u8>,
        /// Every write drops `PLL_LOCK` on all partitions for good.
        writes_kill_lock: bool,
    }

    impl MockStubbornGv100 {
        fn new(ndiv: u8) -> Self {
            Self {
                gpu: MockGv100::new(ndiv),
                refuse_ndiv: None,
                writes_kill_lock: false,
            }
        }
    }

    impl RegisterIo for MockStubbornGv100 {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            self.gpu.read32(offset)
        }

        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            if offset == HBMPLL_COEFF_MC {
                if self.writes_kill_lock {
                    self.gpu.cfg = [0; FBPA_COUNT];
                }
                if self.refuse_ndiv == Some(HbmCoeff(value).ndiv()) {
                    self.gpu.writes += 1;
                    return Ok(());
                }
            }
            self.gpu.write32(offset, value)
        }
    }

    /// Issue #399: the BAR0 words a CMP 100-210 (10de:1df4, 12 GB, three HBM2 stacks) reports.
    /// `0x2243c = 0x10`, FBIO fuse `0x21c14 = 0xf`; partitions 0..=3 answer with a PRI bus
    /// error, 4..=15 are locked (cfg `0x29`) at NDIV 65 (coeff `0x14102`).
    fn cmp_100_210_three_stack() -> MockGv100 {
        let mut gpu = MockGv100::new(65);
        assert_eq!(gpu.coeff[4], 0x0001_4102);
        gpu.fbio_fuse = 0xf;
        gpu.cfg = [0x0000_0029; FBPA_COUNT];
        gpu.cfg[..4].fill(0xbadf_2010);
        gpu.coeff[..4].fill(0xbadf_2010);
        gpu
    }

    #[test]
    fn fbio_enabled_mask_matches_nv030402rm_arithmetic() {
        // Tesla V100 under the stock driver [O]: 0x2243c = 0x10, 0x21c14 = 0.
        assert_eq!(fbio_enabled_mask(0x10, 0), 0xffff);
        // Issue #399 CMP 100-210 [O]: 0x2243c = 0x10, 0x21c14 = 0xf.
        assert_eq!(fbio_enabled_mask(0x10, 0xf), 0xfff0);
        // Only the 16-bit field _nv028950rm returns takes part.
        assert_eq!(fbio_enabled_mask(0x10, 0xffff_000f), 0xfff0);
        assert_eq!(fbio_enabled_mask(0x10, 0xffff), 0);
        // No FBPA reported: stock caches 0 whatever the fuse says.
        assert_eq!(fbio_enabled_mask(0, 0), 0);
        assert_eq!(fbio_enabled_mask(4, 0x1), 0xe);
        // The complement is taken in 32 bits and zero-extended, so counts above 32 keep
        // bits 16..=31 set and never reach bit 32; above 64 nothing is cut.
        assert_eq!(fbio_enabled_mask(32, 0), 0xffff_ffff);
        assert_eq!(fbio_enabled_mask(64, 0), 0xffff_ffff);
        assert_eq!(fbio_enabled_mask(65, 0xf), 0xffff_fff0);
        assert_eq!((PTOP_SCAL_NUM_FBPAS, FUSE_OPT_FBIO), (0x2243c, 0x21c14));
    }

    #[test]
    fn gv100_hbm_survey_and_unlock_skip_fused_off_fbpas() {
        // Issue #399: three-stack CMP 100-210. The survey used to demand all 16 partitions.
        let mut gpu = cmp_100_210_three_stack();
        assert_eq!(
            survey_gv100_hbm_checked(&mut gpu),
            Ok(HbmCoeff(0x0001_4102))
        );
        assert_eq!(gv100_enabled_fbpa_mask(&mut gpu), Some(0xfff0));

        // Unlock, live step and restore run on the 12 enabled partitions: the post-write
        // probe reads FBPA 4, not fused-off FBPA 0, and the lock wait skips FBPA 0..=3.
        let (mut sess, st) = HbmSession::begin(&mut gpu, 82, |_| {});
        assert_eq!(
            st,
            HbmUnlockStatus::Unlocked {
                from: HbmCoeff(0x0001_4102),
                to: HbmCoeff(0x0001_5202),
                lock_us: 0,
            }
        );
        assert_eq!(sess.outcome(st), HbmOutcome::Unlocked);
        assert_eq!(sess.current_khz, 1_107_000);
        assert_eq!(gpu.coeff[4..], [0x0001_5202; 12]);
        assert!(matches!(
            sess.on_instability(&mut gpu, |_| {}),
            Some(HbmUnlockStatus::Unlocked { to, .. }) if to.ndiv() == 78
        ));
        assert!(sess.restore(&mut gpu, |_| {}));
        assert_eq!(sess.current_khz, 877_500);
        assert_eq!(gpu.coeff[..4], [0xbadf_2010; 4]);
        assert_eq!(gpu.coeff[4..], [0x0001_4102; 12]);
        assert!(!gpu.read_forbidden);

        // An enabled partition must still be readable, locked and in agreement; the
        // reference coefficient is the first enabled partition's.
        let mut unlocked = cmp_100_210_three_stack();
        unlocked.cfg[4] = 0x0000_0009;
        assert_eq!(
            survey_gv100_hbm_checked(&mut unlocked),
            Err(HbmSurveyFault {
                kind: HbmSurveyFaultKind::PllUnlocked,
                fbpa: 4,
                value: 0x0000_0009,
            })
        );
        let mut split = cmp_100_210_three_stack();
        split.coeff[15] = 0x0001_5202;
        assert_eq!(
            survey_gv100_hbm_checked(&mut split),
            Err(HbmSurveyFault {
                kind: HbmSurveyFaultKind::CoeffMismatch,
                fbpa: 15,
                value: 0x0001_5202,
            })
        );
        let mut dead = cmp_100_210_three_stack();
        dead.cfg[9] = 0xbadf_1100;
        assert_eq!(survey_gv100_hbm(&mut dead), None);

        // Unreadable or out-of-range floorsweep inputs refuse the card before any write.
        for (num_fbpas, fbio_fuse, kind, value) in [
            (0u32, 0u32, HbmSurveyFaultKind::FbpaCountUnusable, 0),
            (17, 0, HbmSurveyFaultKind::FbpaCountUnusable, 17),
            (u32::MAX, 0, HbmSurveyFaultKind::FbpaCountUnusable, u32::MAX),
            (
                0xbadf_1100,
                0,
                HbmSurveyFaultKind::FbpaCountUnusable,
                0xbadf_1100,
            ),
            (
                0x10,
                0xbadf_1100,
                HbmSurveyFaultKind::FbioFuseUnusable,
                0xbadf_1100,
            ),
            (0x10, 0xffff, HbmSurveyFaultKind::FbioFuseUnusable, 0xffff),
        ] {
            let mut gpu = MockGv100::new(65);
            gpu.num_fbpas = num_fbpas;
            gpu.fbio_fuse = fbio_fuse;
            let fault = HbmSurveyFault {
                kind,
                fbpa: HbmSurveyFault::NO_FBPA,
                value,
            };
            assert_eq!(gv100_enabled_fbpa_mask(&mut gpu), None);
            assert_eq!(survey_gv100_hbm_checked(&mut gpu), Err(fault));
            let (sess, st) = HbmSession::begin(&mut gpu, 82, |_| {});
            assert_eq!(sess.outcome(st), HbmOutcome::SurveyFailed);
            assert_eq!(sess.survey_fault, Some(fault));
            assert!(!restore_gv100_hbm(&mut gpu, HbmCoeff(0x0001_4102), |_| {}));
            assert_eq!(gpu.writes, 0);
        }

        // A chip reporting fewer partitions is surveyed on those only.
        let mut eight = MockGv100::new(65);
        eight.num_fbpas = 8;
        eight.cfg[8..].fill(0xbadf_2010);
        eight.coeff[8..].fill(0xbadf_2010);
        assert_eq!(gv100_enabled_fbpa_mask(&mut eight), Some(0x00ff));
        assert_eq!(survey_gv100_hbm(&mut eight), Some(HbmCoeff(0x0001_4102)));
    }

    #[test]
    fn gv100_hbm_mask_lost_before_the_target_write_is_not_a_rollback() {
        // FBIO fuse reads: 1 start survey, 2 unlock survey, 3 program_coeff before the target
        // write (fails here: nothing is written and no rollback write is issued), 4 the survey
        // after.
        let mut gpu = MockGlitchGv100::new(FUSE_OPT_FBIO, 3, 4, 0xbadf_1100);
        gpu.gpu.gpu.fbio_fuse = 0xf;
        gpu.gpu.gpu.cfg = [0x0000_0029; FBPA_COUNT];
        gpu.gpu.gpu.cfg[..4].fill(0xbadf_2010);
        gpu.gpu.gpu.coeff[..4].fill(0xbadf_2010);
        let (sess, st) = HbmSession::begin(&mut gpu, 82, |_| {});
        assert_eq!(st, HbmUnlockStatus::FailedRolledBack);
        assert_eq!(sess.outcome(st), HbmOutcome::SurveyFailed);
        assert_eq!(
            sess.survey_fault,
            Some(HbmSurveyFault {
                kind: HbmSurveyFaultKind::FbioFuseUnusable,
                fbpa: HbmSurveyFault::NO_FBPA,
                value: 0xbadf_1100,
            })
        );
        // Neither target nor rollback wrote: the PLL stays completely untouched.
        assert_eq!(gpu.gpu.gpu.writes, 0);
        assert_eq!(gpu.gpu.gpu.coeff[4..], [0x0001_4102; 12]);
        assert_eq!(sess.current_khz, 877_500);
    }

    #[test]
    fn gv100_hbm_restore_uses_cached_mask_when_fuse_read_glitches_but_honors_canary() {
        let mut gpu = cmp_100_210_three_stack();
        let (mut sess, st) = HbmSession::begin(&mut gpu, 82, |_| {});
        assert!(matches!(st, HbmUnlockStatus::Unlocked { .. }));
        assert_eq!(sess.enabled_fbpa_mask, Some(0xfff0));
        assert_eq!(gpu.coeff[4..], [0x0001_5202; 12]);

        // Even if FUSE_OPT_FBIO or PTOP_SCAL_NUM_FBPAS reads back a PRI error while tuned,
        // live ECC backoff (on_instability) and sysfs return to baseline (on_user_write(0))
        // fall back to the cached floorsweep mask instead of stranding the elevated clock.
        gpu.fbio_fuse = 0xbadf_1100;
        gpu.num_fbpas = 0xbadf_2010;
        let stepped = sess.on_instability(&mut gpu, |_| {});
        assert!(matches!(
            stepped,
            Some(HbmUnlockStatus::Unlocked { to, .. }) if to.ndiv() == 78
        ));
        assert_eq!(sess.state, HbmSessionState::Ready);
        assert_eq!(sess.current_khz, 1_053_000);
        assert_eq!(gpu.coeff[4..], [0x0001_4e02; 12]);

        let returned = sess.on_user_write(&mut gpu, 0, |_| {});
        assert!(matches!(
            returned,
            Some(HbmUnlockStatus::Unlocked { to, .. }) if to.ndiv() == 65
        ));
        assert_eq!(sess.state, HbmSessionState::Ready);
        assert_eq!(sess.current_khz, 877_500);
        assert_eq!(gpu.coeff[4..], [0x0001_4102; 12]);

        // Re-raise with healthy fuses, then verify teardown restore() under a fuse glitch.
        gpu.fbio_fuse = 0xf;
        gpu.num_fbpas = FBPA_COUNT as u32;
        assert!(matches!(
            sess.on_user_write(&mut gpu, 82, |_| {}),
            Some(HbmUnlockStatus::Unlocked { to, .. }) if to.ndiv() == 82
        ));
        gpu.fbio_fuse = 0xbadf_1100;
        gpu.num_fbpas = 0xbadf_2010;
        assert!(sess.restore(&mut gpu, |_| {}));
        assert_eq!(gpu.coeff[4..], [0x0001_4102; 12]);
        assert_eq!(sess.current_khz, 877_500);
        assert_eq!(sess.survey_fault, None);

        // If PMC_BOOT_0 fails the canary, restore() still refuses without writing.
        gpu.boot0 = 0xffff_ffff;
        let writes_before = gpu.writes;
        assert!(!sess.restore(&mut gpu, |_| {}));
        assert_eq!(gpu.writes, writes_before);
        assert_eq!(sess.state, HbmSessionState::ClockUnknown);
        assert_eq!(
            sess.survey_fault,
            Some(HbmSurveyFault {
                kind: HbmSurveyFaultKind::CanaryMismatch,
                fbpa: HbmSurveyFault::NO_FBPA,
                value: 0xffff_ffff,
            })
        );
    }

    #[test]
    fn hbm_survey_reports_the_first_failed_check() {
        let mut ok = MockGv100::new(65);
        assert_eq!(survey_gv100_hbm_checked(&mut ok), Ok(HbmCoeff(0x0001_4102)));

        // FBPA 0..=3 do not answer but the fuse leaves them enabled: refused at FBPA 0.
        let mut swept = cmp_100_210_three_stack();
        swept.fbio_fuse = 0;
        assert_eq!(
            survey_gv100_hbm_checked(&mut swept),
            Err(HbmSurveyFault {
                kind: HbmSurveyFaultKind::CfgUnreadable,
                fbpa: 0,
                value: 0xbadf_2010,
            })
        );
        assert_eq!(survey_gv100_hbm(&mut swept), None);

        let mut coeff_bad = MockGv100::new(65);
        coeff_bad.coeff[9] = 0xbadf_1100;
        assert_eq!(
            survey_gv100_hbm_checked(&mut coeff_bad),
            Err(HbmSurveyFault {
                kind: HbmSurveyFaultKind::CoeffUnreadable,
                fbpa: 9,
                value: 0xbadf_1100,
            })
        );

        let mut unlocked = MockGv100::new(65);
        unlocked.cfg[7] = 0x0000_0009;
        assert_eq!(
            survey_gv100_hbm_checked(&mut unlocked),
            Err(HbmSurveyFault {
                kind: HbmSurveyFaultKind::PllUnlocked,
                fbpa: 7,
                value: 0x0000_0009,
            })
        );

        let mut split = MockGv100::new(65);
        split.coeff[15] = 0x0001_5202;
        assert_eq!(
            survey_gv100_hbm_checked(&mut split),
            Err(HbmSurveyFault {
                kind: HbmSurveyFaultKind::CoeffMismatch,
                fbpa: 15,
                value: 0x0001_5202,
            })
        );

        let mut other = MockGv100::new(65);
        other.boot0 = 0x1620_00a1; // TU102
        assert_eq!(
            survey_gv100_hbm_checked(&mut other),
            Err(HbmSurveyFault {
                kind: HbmSurveyFaultKind::CanaryMismatch,
                fbpa: HbmSurveyFault::NO_FBPA,
                value: 0x1620_00a1,
            })
        );
        let mut no_count = MockGv100::new(65);
        no_count.num_fbpas = 0;
        assert_eq!(
            survey_gv100_hbm_checked(&mut no_count),
            Err(HbmSurveyFault {
                kind: HbmSurveyFaultKind::FbpaCountUnusable,
                fbpa: HbmSurveyFault::NO_FBPA,
                value: 0,
            })
        );

        let mut all_fused = MockGv100::new(65);
        all_fused.fbio_fuse = 0xffff;
        assert_eq!(
            survey_gv100_hbm_checked(&mut all_fused),
            Err(HbmSurveyFault {
                kind: HbmSurveyFaultKind::FbioFuseUnusable,
                fbpa: HbmSurveyFault::NO_FBPA,
                value: 0xffff,
            })
        );
        for gpu in [
            &ok, &swept, &coeff_bad, &unlocked, &split, &other, &no_count, &all_fused,
        ] {
            assert_eq!(gpu.writes, 0);
            assert!(!gpu.read_forbidden);
        }
    }

    #[test]
    fn hbm_session_outcome_names_every_start_and_step_result() {
        // Values are shared with nv_rs_hbm_clock_outcome_log in kernel-open/nvidia/gpu_owner.c.
        assert_eq!(HbmOutcome::Disabled as u32, 0);
        assert_eq!(HbmOutcome::NonStockPll as u32, 1);
        assert_eq!(HbmOutcome::AlreadyAtTarget as u32, 2);
        assert_eq!(HbmOutcome::Unlocked as u32, 3);
        assert_eq!(HbmOutcome::SurveyFailed as u32, 4);
        assert_eq!(HbmOutcome::RolledBack as u32, 5);
        assert_eq!(HbmOutcome::ClockUnknown as u32, 6);
        assert_eq!(HbmOutcome::WriteInhibited as u32, 7);
        assert_eq!(HbmSurveyFaultKind::CanaryMismatch as u32, 1);
        assert_eq!(HbmSurveyFaultKind::CfgUnreadable as u32, 2);
        assert_eq!(HbmSurveyFaultKind::CoeffUnreadable as u32, 3);
        assert_eq!(HbmSurveyFaultKind::PllUnlocked as u32, 4);
        assert_eq!(HbmSurveyFaultKind::CoeffMismatch as u32, 5);
        assert_eq!(HbmSurveyFaultKind::FbpaCountUnusable as u32, 6);
        assert_eq!(HbmSurveyFaultKind::FbioFuseUnusable as u32, 7);

        // Issue #399: with FBPA 0..=3 unreadable while the fuse leaves them enabled, the start
        // fails in the survey, for a requested target and for the default 0 alike, and the
        // session carries the reason. Before, this start and a PLL that would not lock were
        // the same silent `FailedRolledBack`.
        for target in [82u8, 0u8] {
            let mut swept = cmp_100_210_three_stack();
            swept.fbio_fuse = 0;
            let (sess, st) = HbmSession::begin(&mut swept, target, |_| {});
            assert_eq!(st, HbmUnlockStatus::FailedRolledBack);
            assert_eq!(sess.outcome(st), HbmOutcome::SurveyFailed);
            assert_eq!(
                sess.survey_fault,
                Some(HbmSurveyFault {
                    kind: HbmSurveyFaultKind::CfgUnreadable,
                    fbpa: 0,
                    value: 0xbadf_2010,
                })
            );
            assert_eq!(sess.current_khz, 0);
            assert!(sess.write_inhibited());
            assert_eq!(swept.writes, 0);
        }

        // No target: baseline surveyed, nothing written.
        let mut gpu = MockGv100::new(65);
        let (sess, st) = HbmSession::begin(&mut gpu, 0, |_| {});
        assert_eq!(sess.outcome(st), HbmOutcome::Disabled);
        assert_eq!(
            (sess.current_khz, sess.survey_fault, gpu.writes),
            (877_500, None, 0)
        );

        // Verified unlock.
        let mut gpu = MockGv100::new(65);
        let (sess, st) = HbmSession::begin(&mut gpu, 82, |_| {});
        assert_eq!(sess.outcome(st), HbmOutcome::Unlocked);

        // V100S already at 1107 MHz.
        let mut gpu = MockGv100::new(82);
        let (sess, st) = HbmSession::begin(&mut gpu, 78, |_| {});
        assert_eq!(sess.outcome(st), HbmOutcome::AlreadyAtTarget);
        assert_eq!((sess.current_khz, gpu.writes), (1_107_000, 0));

        // Target requested but the PLL is not at a stock M divider.
        let mut gpu = MockGv100::new(65);
        gpu.coeff = [0x0001_4103; FBPA_COUNT];
        let (sess, st) = HbmSession::begin(&mut gpu, 82, |_| {});
        assert_eq!(st, HbmUnlockStatus::Skipped);
        assert_eq!(sess.outcome(st), HbmOutcome::NonStockPll);
        assert_eq!(gpu.writes, 0);

        // The PLL does not take NDIV 82 and is verified back at 877.5 MHz.
        let mut gpu = MockStubbornGv100::new(65);
        gpu.refuse_ndiv = Some(82);
        let (mut sess, st) = HbmSession::begin(&mut gpu, 82, |_| {});
        assert_eq!(st, HbmUnlockStatus::FailedRolledBack);
        assert_eq!(sess.state, HbmSessionState::RolledBack);
        assert_eq!(sess.outcome(st), HbmOutcome::RolledBack);
        assert_eq!((sess.current_khz, sess.survey_fault), (877_500, None));
        // A later request is dropped by the write-inhibit; step_to reports it as such.
        assert!(sess.on_user_write(&mut gpu, 78, |_| {}).is_none());
        let st = sess.step_to(&mut gpu, 78, |_| {});
        assert_eq!(st, HbmUnlockStatus::Skipped);
        assert_eq!(sess.outcome(st), HbmOutcome::WriteInhibited);

        // The write loses PLL lock and the rollback cannot be verified.
        let mut gpu = MockStubbornGv100::new(65);
        gpu.writes_kill_lock = true;
        let (sess, st) = HbmSession::begin(&mut gpu, 82, |_| {});
        assert!(matches!(st, HbmUnlockStatus::FailedUnverified { .. }));
        assert_eq!(sess.outcome(st), HbmOutcome::ClockUnknown);
        assert_eq!(sess.current_khz, 0);

        // A live step from a healthy session that rolls back is named the same way.
        let mut gpu = MockStubbornGv100::new(65);
        let (mut sess, _) = HbmSession::begin(&mut gpu, 0, |_| {});
        gpu.refuse_ndiv = Some(80);
        let st = sess
            .on_user_write(&mut gpu, 80, |_| {})
            .expect("step attempted");
        assert_eq!(sess.outcome(st), HbmOutcome::RolledBack);
        assert_eq!(sess.current_khz, 877_500);
    }

    /// [`MockStubbornGv100`] that answers `bad_value` for reads number `bad_from..bad_until`
    /// (counted from 1) of one watched register, to fail a chosen read of a session step.
    struct MockGlitchGv100 {
        gpu: MockStubbornGv100,
        watch: u32,
        watch_reads: usize,
        bad_from: usize,
        bad_until: usize,
        bad_value: u32,
    }

    impl MockGlitchGv100 {
        fn new(watch: u32, bad_from: usize, bad_until: usize, bad_value: u32) -> Self {
            Self {
                gpu: MockStubbornGv100::new(65),
                watch,
                watch_reads: 0,
                bad_from,
                bad_until,
                bad_value,
            }
        }
    }

    impl RegisterIo for MockGlitchGv100 {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            if offset == self.watch {
                self.watch_reads += 1;
                if (self.bad_from..self.bad_until).contains(&self.watch_reads) {
                    return Ok(self.bad_value);
                }
            }
            self.gpu.read32(offset)
        }

        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            self.gpu.write32(offset, value)
        }
    }

    fn pll_unlocked(fbpa: u8) -> HbmSurveyFault {
        HbmSurveyFault {
            kind: HbmSurveyFaultKind::PllUnlocked,
            fbpa,
            value: 0x0000_0009,
        }
    }

    #[test]
    fn hbm_verified_rollback_survives_a_later_survey_failure() {
        assert_eq!(HbmOutcome::RolledBackSurveyLost as u32, 8);

        // A verified rollback stays a verified rollback when the survey after it fails.
        // FBPA 5 cfg reads: 1 start survey, 2 unlock survey, 3 lock wait + 4 readback at
        // NDIV 82 (refused), 5 lock wait + 6 readback of the rollback, 7 the survey after.
        let mut gpu = MockGlitchGv100::new(fbpa_cfg(5), 7, usize::MAX, 0x0000_0009);
        gpu.gpu.refuse_ndiv = Some(82);
        let (sess, st) = HbmSession::begin(&mut gpu, 82, |_| {});
        assert_eq!(st, HbmUnlockStatus::FailedRolledBack);
        assert_eq!(gpu.gpu.gpu.writes, 2);
        assert_eq!(HbmCoeff(gpu.gpu.gpu.coeff[0]).ndiv(), 65);
        assert_ne!(sess.outcome(st), HbmOutcome::ClockUnknown);
        assert_eq!(sess.outcome(st), HbmOutcome::RolledBackSurveyLost);
        assert_eq!(sess.survey_fault, Some(pll_unlocked(5)));
        // The live clock is unknown after that later failure, and writes stay inhibited.
        assert_eq!(
            (sess.state, sess.current_khz),
            (HbmSessionState::ClockUnknown, 0)
        );

        // A live step whose rollback is verified but whose survey after it fails.
        // FBPA 5 cfg reads: 1 start, 2 step survey, 3-4 NDIV 80 refused, 5-6 rollback, 7 after.
        let mut gpu = MockGlitchGv100::new(fbpa_cfg(5), 7, usize::MAX, 0x0000_0009);
        let (mut sess, _) = HbmSession::begin(&mut gpu, 0, |_| {});
        gpu.gpu.refuse_ndiv = Some(80);
        let st = sess
            .on_user_write(&mut gpu, 80, |_| {})
            .expect("step attempted");
        assert_eq!(gpu.gpu.gpu.writes, 2);
        assert_ne!(sess.outcome(st), HbmOutcome::ClockUnknown);
        assert_eq!(sess.outcome(st), HbmOutcome::RolledBackSurveyLost);
        assert_eq!(sess.survey_fault, Some(pll_unlocked(5)));
        assert_eq!(
            (sess.state, sess.current_khz),
            (HbmSessionState::ClockUnknown, 0)
        );
    }

    #[test]
    fn hbm_survey_refusal_before_a_write_is_not_a_rollback() {
        // The survey inside the unlock refuses the card before any write. That is a survey
        // failure, not a rollback, whether the survey after it passes (read 3 good) ...
        let mut gpu = MockGlitchGv100::new(fbpa_cfg(5), 2, 3, 0x0000_0009);
        let (sess, st) = HbmSession::begin(&mut gpu, 82, |_| {});
        assert_eq!(st, HbmUnlockStatus::FailedRolledBack);
        assert_eq!(gpu.gpu.gpu.writes, 0);
        assert_eq!(sess.outcome(st), HbmOutcome::SurveyFailed);
        assert_eq!(sess.survey_fault, Some(pll_unlocked(5)));
        assert_eq!(
            (sess.state, sess.current_khz),
            (HbmSessionState::SurveyFailed, 877_500)
        );
        assert_eq!(sess.baseline, Some(HbmCoeff(0x0001_4102)));
        assert!(sess.write_inhibited());
        // ... or fails too.
        let mut gpu = MockGlitchGv100::new(fbpa_cfg(5), 2, usize::MAX, 0x0000_0009);
        let (sess, st) = HbmSession::begin(&mut gpu, 82, |_| {});
        assert_eq!(gpu.gpu.gpu.writes, 0);
        assert_eq!(sess.outcome(st), HbmOutcome::SurveyFailed);
        assert_eq!(sess.survey_fault, Some(pll_unlocked(5)));
        assert_eq!(
            (sess.state, sess.current_khz),
            (HbmSessionState::SurveyFailed, 0)
        );

        // Same for a live step: start (read 1) is fine, the step's survey (read 2) is not.
        let mut gpu = MockGlitchGv100::new(fbpa_cfg(5), 2, 3, 0x0000_0009);
        let (mut sess, st) = HbmSession::begin(&mut gpu, 0, |_| {});
        assert_eq!(sess.outcome(st), HbmOutcome::Disabled);
        let st = sess
            .on_user_write(&mut gpu, 80, |_| {})
            .expect("step attempted");
        assert_eq!(st, HbmUnlockStatus::FailedRolledBack);
        assert_eq!(gpu.gpu.gpu.writes, 0);
        assert_eq!(sess.outcome(st), HbmOutcome::SurveyFailed);
        assert_eq!(sess.survey_fault, Some(pll_unlocked(5)));
        assert_eq!(
            (sess.state, sess.current_khz),
            (HbmSessionState::SurveyFailed, 877_500)
        );
    }

    #[test]
    fn hbm_canary_refusal_before_the_target_write_is_not_a_rollback() {
        let canary = Some(HbmSurveyFault {
            kind: HbmSurveyFaultKind::CanaryMismatch,
            fbpa: HbmSurveyFault::NO_FBPA,
            value: u32::MAX,
        });
        // PMC_BOOT_0 reads: 1-2 start survey, 3 unlock canary, 4-5 unlock survey, 6 the
        // canary just before the NDIV 82 write (fails once), 7-10 the rollback to NDIV 65
        // (canary, canary after the write, readback survey), 11-12 the survey after.
        // NDIV 82 was never written, so the verified rollback must not be logged as one.
        let mut gpu = MockGlitchGv100::new(PMC_BOOT_0, 6, 7, u32::MAX);
        let (sess, st) = HbmSession::begin(&mut gpu, 82, |_| {});
        assert_eq!(st, HbmUnlockStatus::FailedRolledBack);
        assert_eq!((gpu.watch_reads, gpu.gpu.gpu.writes), (12, 1));
        assert_eq!(HbmCoeff(gpu.gpu.gpu.coeff[0]).ndiv(), 65);
        assert_ne!(sess.outcome(st), HbmOutcome::RolledBack);
        assert_eq!(sess.outcome(st), HbmOutcome::SurveyFailed);
        assert_eq!(sess.survey_fault, canary);
        assert_eq!(
            (sess.state, sess.current_khz),
            (HbmSessionState::SurveyFailed, 877_500)
        );

        // Same for a live step: reads 1-2 start survey, 3-4 step survey, 5 the canary just
        // before the NDIV 80 write (fails once), then a verified rollback and a good survey.
        let mut gpu = MockGlitchGv100::new(PMC_BOOT_0, 5, 6, u32::MAX);
        let (mut sess, _) = HbmSession::begin(&mut gpu, 0, |_| {});
        let st = sess
            .on_user_write(&mut gpu, 80, |_| {})
            .expect("step attempted");
        assert_eq!(st, HbmUnlockStatus::FailedRolledBack);
        assert_eq!(gpu.gpu.gpu.writes, 1);
        assert_ne!(sess.outcome(st), HbmOutcome::RolledBack);
        assert_eq!(sess.outcome(st), HbmOutcome::SurveyFailed);
        assert_eq!(sess.survey_fault, canary);
        assert_eq!(
            (sess.state, sess.current_khz),
            (HbmSessionState::SurveyFailed, 877_500)
        );
    }

    #[test]
    fn hbm_skip_on_a_failed_canary_is_not_a_non_stock_pll() {
        assert_eq!(HbmOutcome::CanaryFailed as u32, 9);
        // The start survey reads a stock coefficient (canary reads 1 and 2), then the
        // unlock's own canary read (3) fails. The PLL is stock; the skip is a canary failure.
        let mut gpu = MockGlitchGv100::new(PMC_BOOT_0, 3, 4, u32::MAX);
        let (sess, st) = HbmSession::begin(&mut gpu, 82, |_| {});
        assert_eq!(st, HbmUnlockStatus::Skipped);
        assert_eq!((gpu.watch_reads, gpu.gpu.gpu.writes), (3, 0));
        assert_ne!(sess.outcome(st), HbmOutcome::NonStockPll);
        assert_eq!(sess.outcome(st), HbmOutcome::CanaryFailed);
        assert_eq!(
            sess.survey_fault,
            Some(HbmSurveyFault {
                kind: HbmSurveyFaultKind::CanaryMismatch,
                fbpa: HbmSurveyFault::NO_FBPA,
                value: u32::MAX,
            })
        );
        assert_eq!(
            (sess.state, sess.current_khz),
            (HbmSessionState::Ready, 877_500)
        );

        // A coefficient the unlock rejects is still NonStockPll, with no fault recorded, and
        // a fault from an earlier step does not leak into the next one.
        let mut gpu = MockGlitchGv100::new(PMC_BOOT_0, 3, 4, u32::MAX);
        let (mut sess, _) = HbmSession::begin(&mut gpu, 82, |_| {});
        assert!(sess.survey_fault.is_some());
        gpu.gpu.gpu.coeff = [0x0001_4103; FBPA_COUNT];
        let st = sess.step_to(&mut gpu, 80, |_| {});
        assert_eq!(st, HbmUnlockStatus::Skipped);
        assert_eq!(sess.outcome(st), HbmOutcome::NonStockPll);
        assert_eq!(sess.survey_fault, None);

        // A refused baseline restoration (`v100_hbm_ndiv = 0` after a rejected request) is
        // reported as the refusal, not as Disabled: start at MDIV 3 / NDIV 65, request 80
        // (rejected, but it moves the active NDIV), then 0 (restore to 65, also rejected).
        let mut gpu = MockGv100::new(65);
        gpu.coeff = [0x0001_4103; FBPA_COUNT];
        let (mut sess, st) = HbmSession::begin(&mut gpu, 0, |_| {});
        assert_eq!(sess.outcome(st), HbmOutcome::Disabled);
        let st = sess
            .on_user_write(&mut gpu, 80, |_| {})
            .expect("step attempted");
        assert_eq!(st, HbmUnlockStatus::Skipped);
        assert_eq!(sess.outcome(st), HbmOutcome::NonStockPll);
        let st = sess
            .on_user_write(&mut gpu, 0, |_| {})
            .expect("baseline restoration attempted");
        assert_eq!(st, HbmUnlockStatus::Skipped);
        assert_eq!(sess.target_ndiv, 65);
        assert_eq!(sess.outcome(st), HbmOutcome::NonStockPll);
        assert_eq!(gpu.writes, 0);
    }

    #[test]
    fn hbm_session_survey_backoff_inhibit_and_fbpa_ecc_poll() {
        // 1. Normal session: survey 65 -> unlock 82 -> instability step-down 78 -> verified restore 65.
        let mut gpu = MockGv100::new(65);
        let (mut sess, st) = HbmSession::begin(&mut gpu, 82, |_| {});
        assert_eq!(sess.state, HbmSessionState::Ready);
        assert_eq!(sess.current_khz, 1_107_000);
        assert!(matches!(st, HbmUnlockStatus::Unlocked { to, .. } if to.ndiv() == 82));
        let st2 = sess.on_instability(&mut gpu, |_| {});
        assert!(matches!(st2, Some(HbmUnlockStatus::Unlocked { to, .. }) if to.ndiv() == 78));
        assert_eq!(sess.current_khz, 1_053_000);
        // Polling the same requested NDIV preserves backoff; explicit sysfs re-write climbs back.
        assert!(sess.on_user_request(&mut gpu, 82, |_| {}).is_none());
        let st_reapply = sess.on_user_write(&mut gpu, 82, |_| {});
        assert!(matches!(
            st_reapply,
            Some(HbmUnlockStatus::Unlocked { from, to, .. }) if from.ndiv() == 78 && to.ndiv() == 82
        ));
        assert_eq!(sess.current_khz, 1_107_000);
        // Re-writing 82 while already at 82 is a no-op.
        assert!(sess.on_user_write(&mut gpu, 82, |_| {}).is_none());
        assert!(sess.restore(&mut gpu, |_| {}));
        assert_eq!(sess.current_khz, 877_500);

        // 1b. Non-65 surveyed hardware baseline is restored verbatim when user writes 0.
        let mut custom_gpu = MockGv100::new(66);
        let (mut custom_sess, _) = HbmSession::begin(&mut custom_gpu, 80, |_| {});
        assert_eq!(custom_sess.current_khz, 1_080_000);
        let st_zero = custom_sess.on_user_request(&mut custom_gpu, 0, |_| {});
        assert!(matches!(
            st_zero,
            Some(HbmUnlockStatus::Unlocked { to, .. }) if to.ndiv() == 66
        ));
        assert_eq!(custom_sess.current_khz, 891_000);

        // 2. Survey failure enters SurveyFailed with write-inhibit and current_khz == 0.
        let mut bad = MockGv100::new(65);
        bad.cfg[0] = 0; // unlocked PLL -> survey_gv100_hbm returns None
        let (mut bad_sess, _) = HbmSession::begin(&mut bad, 82, |_| {});
        assert_eq!(bad_sess.state, HbmSessionState::SurveyFailed);
        assert!(bad_sess.write_inhibited());
        assert_eq!(bad_sess.current_khz, 0);
        let writes_before = bad.writes;
        assert!(bad_sess.on_user_request(&mut bad, 78, |_| {}).is_none());
        assert!(bad_sess.on_instability(&mut bad, |_| {}).is_none());
        assert_eq!(bad.writes, writes_before);

        // 3. FBPA ECC register polling skips 0xbadf partitions and sums both subpartitions
        //    at exact GV100 offsets: +0x478/+0x47c status, +0x480/+0x484 SEC, +0x488/+0x48c DED.
        assert_eq!(FBPA_ECC_STATUS_OFF, 0x0478);
        assert_eq!(FBPA_ECC_SEC_COUNT_OFF, 0x0480);
        assert_eq!(FBPA_ECC_DED_COUNT_OFF, 0x0488);
        let mut mock_ecc = crate::gpu::test_mmio::MockBar0::new();
        for part in 0..FBPA_COUNT {
            let st = if part == 15 { 0xbadf_5040 } else { 0x0000_0002 };
            mock_ecc
                .set(ecc_reg(part, FBPA_ECC_STATUS_OFF, 0), st)
                .set(ecc_reg(part, FBPA_ECC_STATUS_OFF, 1), st);
        }
        mock_ecc
            .set(ecc_reg(0, FBPA_ECC_SEC_COUNT_OFF, 0), 3)
            .set(ecc_reg(6, FBPA_ECC_SEC_COUNT_OFF, 0), 137)
            .set(ecc_reg(6, FBPA_ECC_SEC_COUNT_OFF, 1), 2)
            .set(ecc_reg(7, FBPA_ECC_SEC_COUNT_OFF, 0), 5)
            .set(ecc_reg(7, FBPA_ECC_DED_COUNT_OFF, 1), 1)
            .set(ecc_reg(15, FBPA_ECC_SEC_COUNT_OFF, 0), 99); // floorswept -> ignored
        let snap = poll_gv100_fbpa_ecc(&mut mock_ecc);
        assert_eq!(snap.valid_partitions, 15);
        assert_eq!(snap.total_sbe, 147);
        assert_eq!(snap.total_dbe, 1);
        assert_eq!(snap.per_fbpa_sbe(0), 3);
        assert_eq!(snap.per_fbpa_sbe(6), 139);
        assert_eq!(snap.per_fbpa_sbe(7), 5);
        assert_eq!(snap.per_fbpa_dbe(7), 1);
        assert_eq!(snap.per_fbpa_sbe(15), 0);
    }

    fn ecc_reg(part: usize, off: u32, subp: usize) -> u32 {
        FBPA_ECC_BASE + (part as u32) * FBPA_ECC_STRIDE + off + (subp as u32) * FBPA_ECC_SUBP_STRIDE
    }

    fn set_ecc_status_unreadable(bar0: &mut crate::gpu::test_mmio::MockBar0, mask: u32) {
        for part in 0..FBPA_COUNT {
            for subp in 0..2 {
                let bad = (mask & (1u32 << (part * 2 + subp))) != 0;
                bar0.set(
                    ecc_reg(part, FBPA_ECC_STATUS_OFF, subp),
                    if bad { 0xbadf_5040 } else { 0 },
                );
            }
        }
    }

    #[test]
    fn baseline_aware_hbm_backoff_and_masked_fbpa_ecc_polling() {
        // Quadro GV100 / TITAN V stock NDIV = 63 (850.5 MHz): backoff must step all the way
        // down to 63 rather than stranding the card overclocked at 65 (877.5 MHz).
        let mut backoff = HbmAutoBackoff::with_baseline(82, 63);
        assert_eq!(backoff.on_instability(), Some(78));
        assert_eq!(backoff.on_instability(), Some(74));
        assert_eq!(backoff.on_instability(), Some(70));
        assert_eq!(backoff.on_instability(), Some(67));
        assert_eq!(backoff.on_instability(), Some(65));
        assert_eq!(backoff.on_instability(), Some(63));
        assert_eq!(backoff.on_instability(), None);
        assert_eq!(backoff.backoff_count, 6);
        assert_eq!(backoff.on_user_write(70), Some(70));
        assert_eq!(backoff.on_user_write(0), Some(63));
        assert_eq!(backoff.on_user_write(0), None);

        // Elevated startup baseline (e.g. V100S NDIV = 82): preserve automatic downward
        // backoff to STOCK_V100_NDIV (65) on instability while restoring 82 on user write 0.
        let mut v100s = HbmAutoBackoff::with_baseline(82, 82);
        assert_eq!(v100s.on_instability(), Some(78));
        assert_eq!(v100s.on_instability(), Some(74));
        assert_eq!(v100s.on_instability(), Some(70));
        assert_eq!(v100s.on_instability(), Some(67));
        assert_eq!(v100s.on_instability(), Some(65));
        assert_eq!(v100s.on_instability(), None);
        assert_eq!(v100s.active_ndiv, 65);
        assert_eq!(v100s.on_user_write(0), Some(82));
        assert_eq!(v100s.active_ndiv, 82);

        // HbmSession on a 12-FBPA card starting at NDIV=63 steps back to 63 on instability
        // and on writing 0 from 65.
        let mut gpu = MockGv100::new(63);
        gpu.fbio_fuse = 0x000f;
        let (mut sess, st) = HbmSession::begin(&mut gpu, 70, |_| {});
        assert!(matches!(st, HbmUnlockStatus::Unlocked { to, .. } if to.ndiv() == 70));
        assert_eq!(sess.backoff.baseline_ndiv, 63);
        assert!(matches!(
            sess.on_instability(&mut gpu, |_| {}),
            Some(HbmUnlockStatus::Unlocked { to, .. }) if to.ndiv() == 67
        ));
        assert!(matches!(
            sess.on_instability(&mut gpu, |_| {}),
            Some(HbmUnlockStatus::Unlocked { to, .. }) if to.ndiv() == 65
        ));
        assert!(matches!(
            sess.on_user_request(&mut gpu, 0, |_| {}),
            Some(HbmUnlockStatus::Unlocked { to, .. }) if to.ndiv() == 63
        ));
        assert_eq!(sess.on_instability(&mut gpu, |_| {}), None);

        // Masked ECC poll must never issue BAR0 reads to floorswept/disabled partitions (0..4).
        let mut strict = crate::gpu::test_mmio::MockBar0::new();
        strict.set(ecc_reg(4, FBPA_ECC_SEC_COUNT_OFF, 0), 7);
        let snap = poll_gv100_fbpa_ecc_masked(&mut strict, 0xfff0);
        assert_eq!(snap.valid_partitions, 12);
        assert_eq!(snap.total_sbe, 7);
        assert_eq!(snap.per_fbpa_sbe(4), 7);
        assert_eq!(strict.reads.len(), 12 * 2 * 3);
        assert!(strict.reads.iter().all(|&off| {
            let part = ((off - FBPA_ECC_BASE) / FBPA_ECC_STRIDE) as usize;
            (0xfff0u16 & (1u16 << part)) != 0
        }));

        // `NV_PFB_FBPA_ECC_CONTROL` (`0x9a050c`) decoder.
        assert_eq!(fbpa_ecc_enabled_from_control(0x0000_0000), Some(false));
        assert_eq!(fbpa_ecc_enabled_from_control(0x0000_0001), Some(true));
        assert_eq!(fbpa_ecc_enabled_from_control(0xbadf_0001), None);
        assert_eq!(fbpa_ecc_enabled_from_control(u32::MAX), None);
    }

    #[test]
    fn fbpa_ecc_delta_tracker_handles_partial_reads_and_baselines() {
        use crate::gpu::test_mmio::MockBar0;

        // 1. Partial startup poll: FBPA 0 subp 0 is baselined silently at startup (even with
        //    sticky dbe=5), while FBPA 0 subp 1 and FBPA 1 are unreadable.
        //    - When an unbaselined slot recovers at runtime with 0 (FBPA 1 subp 1), it
        //      establishes baseline 0 silently.
        //    - When an unbaselined slot recovers at runtime with a nonzero count (FBPA 1 subp 0
        //      dbe=1, FBPA 0 subp 1 sbe=3/dbe=1), it conservatively signals EccDbe once and
        //      baselines the slot so an unchanged subsequent poll does not re-trigger.
        let mut io = MockBar0::new();
        set_ecc_status_unreadable(&mut io, (1u32 << 1) | (1u32 << 2) | (1u32 << 3));
        io.set(ecc_reg(0, FBPA_ECC_DED_COUNT_OFF, 0), 5)
            .set(ecc_reg(0, FBPA_ECC_SEC_COUNT_OFF, 1), 3)
            .set(ecc_reg(0, FBPA_ECC_DED_COUNT_OFF, 1), 1)
            .set(ecc_reg(1, FBPA_ECC_DED_COUNT_OFF, 0), 1);

        let mut tracker = FbpaEccDeltaTracker::new();
        let (snap0, r0) = tracker.poll_masked(&mut io, 0x0003, false);
        assert_eq!(r0, None);
        // FBPA 0 subp 1 failed, so neither partition had all counters read cleanly.
        assert_eq!(snap0.valid_partitions, 0);
        assert_eq!(snap0.valid_sbe_mask, 0);
        assert_eq!(snap0.valid_dbe_mask, 0);
        assert_eq!(snap0.total_dbe, 0);

        // Recover only FBPA 1 subpartition 1 at zero: silent baseline.
        set_ecc_status_unreadable(&mut io, (1u32 << 1) | (1u32 << 2));
        let (_, r0b) = tracker.poll_masked(&mut io, 0x0003, true);
        assert_eq!(r0b, None);

        // Recover FBPA 1 subpartition 0 (dbe=1) and FBPA 0 subpartition 1 (sbe=3, dbe=1):
        // conservatively triggers EccDbe once, then stays quiet when unchanged.
        set_ecc_status_unreadable(&mut io, 0);
        let (snap1, r1) = tracker.poll_masked(&mut io, 0x0003, true);
        assert_eq!(r1, Some(HbmBackoffReason::EccDbe));
        assert_eq!(snap1.valid_partitions, 2);
        assert_eq!(snap1.valid_sbe_mask, 0x0003);
        assert_eq!(snap1.valid_dbe_mask, 0x0003);
        assert_eq!(snap1.total_dbe, 7);
        let (_, r1_steady) = tracker.poll_masked(&mut io, 0x0003, true);
        assert_eq!(r1_steady, None);

        // 2. Subsequent genuine DBE increase on FBPA 1 signals EccDbe, even while previously
        //    baselined FBPA 0 subpartition 0 (dbe=5) fails transiently (which previously masked
        //    the aggregate total from 7 down to 2).
        set_ecc_status_unreadable(&mut io, 1u32 << 0);
        io.set(ecc_reg(1, FBPA_ECC_DED_COUNT_OFF, 0), 2);
        let (_, r2) = tracker.poll_masked(&mut io, 0x0003, true);
        assert_eq!(r2, Some(HbmBackoffReason::EccDbe));

        // 3. FBPA 0 subpartition 0 recovers at its unchanged historical dbe=5: its preserved
        //    baseline prevents a spurious trigger.
        set_ecc_status_unreadable(&mut io, 0);
        let (_, r3) = tracker.poll_masked(&mut io, 0x0003, true);
        assert_eq!(r3, None);

        // 4. Separate SEC/DED read validity within the SAME subpartition:
        //    a) SEC rises 3 -> 4 on FBPA 0 subpartition 1 while its DED read fails -> still
        //       signals EccSbe, propagates SEC valid (`valid_sbe_mask` bit 0 set) while
        //       marking DED invalid (`valid_dbe_mask` bit 0 clear, `complete_fbpa_mask` bit 0
        //       clear, `valid_partitions == 1`).
        io.set(ecc_reg(0, FBPA_ECC_DED_COUNT_OFF, 1), 0xbadf_5040)
            .set(ecc_reg(0, FBPA_ECC_SEC_COUNT_OFF, 1), 4);
        let (snap4, r4) = tracker.poll_masked(&mut io, 0x0003, true);
        assert_eq!(r4, Some(HbmBackoffReason::EccSbe));
        assert_eq!(snap4.valid_sbe_mask, 0x0003);
        assert_eq!(snap4.valid_dbe_mask, 0x0002);
        assert_eq!(snap4.complete_fbpa_mask(), 0x0002);
        assert_eq!(snap4.valid_partitions, 1);
        assert_eq!(snap4.per_fbpa_sbe(0), 4);
        assert_eq!(snap4.per_fbpa_dbe(0), 0);
        //    b) DED rises 1 -> 2 on FBPA 0 subpartition 1 while its SEC read fails -> still
        //       signals EccDbe and preserves SEC baseline (=4).
        io.set(ecc_reg(0, FBPA_ECC_DED_COUNT_OFF, 1), 2)
            .set(ecc_reg(0, FBPA_ECC_SEC_COUNT_OFF, 1), 0xbadf_5040);
        let (snap4b, r4b) = tracker.poll_masked(&mut io, 0x0003, true);
        assert_eq!(r4b, Some(HbmBackoffReason::EccDbe));
        assert_eq!(snap4b.valid_sbe_mask, 0x0002);
        assert_eq!(snap4b.valid_dbe_mask, 0x0003);
        assert_eq!(snap4b.complete_fbpa_mask(), 0x0002);
        assert_eq!(snap4b.valid_partitions, 1);
        //    c) SEC recovers unchanged at 4 -> preserved baseline does not re-signal.
        io.set(ecc_reg(0, FBPA_ECC_SEC_COUNT_OFF, 1), 4);
        let (_, r4c) = tracker.poll_masked(&mut io, 0x0003, true);
        assert_eq!(r4c, None);

        // 5. Simultaneous SBE + DBE increase prefers EccDbe and updates both baselines so the
        //    next unchanged poll does not re-trigger SBE.
        io.set(ecc_reg(0, FBPA_ECC_SEC_COUNT_OFF, 1), 5)
            .set(ecc_reg(0, FBPA_ECC_DED_COUNT_OFF, 0), 6);
        let (_, r5) = tracker.poll_masked(&mut io, 0x0003, true);
        assert_eq!(r5, Some(HbmBackoffReason::EccDbe));
        let (_, r6) = tracker.poll_masked(&mut io, 0x0003, true);
        assert_eq!(r6, None);

        // 6. All-fail poll preserves baselines; external counter reset drops baseline cleanly so
        //    the next increment signals.
        set_ecc_status_unreadable(&mut io, 0x000f);
        let (snap_fail, r7) = tracker.poll_masked(&mut io, 0x0003, true);
        assert_eq!(snap_fail.valid_partitions, 0);
        assert_eq!(r7, None);
        set_ecc_status_unreadable(&mut io, 0);
        io.set(ecc_reg(0, FBPA_ECC_SEC_COUNT_OFF, 1), 0);
        let (_, r8) = tracker.poll_masked(&mut io, 0x0003, true);
        assert_eq!(r8, None);
        io.set(ecc_reg(0, FBPA_ECC_SEC_COUNT_OFF, 1), 1);
        let (_, r9) = tracker.poll_masked(&mut io, 0x0003, true);
        assert_eq!(r9, Some(HbmBackoffReason::EccSbe));
        assert!(io.reads.iter().all(|&off| {
            let part = ((off - FBPA_ECC_BASE) / FBPA_ECC_STRIDE) as usize;
            (0x0003u16 & (1u16 << part)) != 0
        }));

        // 7. Total startup ECC poll failure (`valid_partitions == 0`) with staggered counter
        //    recovery across separate runtime polls:
        //    - Poll 1 recovers FBPA 0 at zero (silent);
        //    - Poll 2 recovers FBPA 1 at DBE=1 (must STILL signal EccDbe, not get swallowed
        //      by poll 1's zero reading on FBPA 0);
        //    - Poll 3 unchanged stays silent.
        let mut total_fail_io = MockBar0::new();
        set_ecc_status_unreadable(&mut total_fail_io, 0x000f);
        let mut t_stagger = FbpaEccDeltaTracker::new();
        let (s_init, r_init) = t_stagger.poll_masked(&mut total_fail_io, 0x0003, false);
        assert_eq!(s_init.valid_partitions, 0);
        assert_eq!(r_init, None);
        // Poll 1: only FBPA 0 becomes readable at zero.
        set_ecc_status_unreadable(&mut total_fail_io, (1u32 << 2) | (1u32 << 3));
        let (_, r_st1) = t_stagger.poll_masked(&mut total_fail_io, 0x0003, true);
        assert_eq!(r_st1, None);
        // Poll 2: FBPA 1 becomes readable with DBE=1.
        set_ecc_status_unreadable(&mut total_fail_io, 0);
        total_fail_io.set(ecc_reg(1, FBPA_ECC_DED_COUNT_OFF, 0), 1);
        let (_, r_st2) = t_stagger.poll_masked(&mut total_fail_io, 0x0003, true);
        assert_eq!(r_st2, Some(HbmBackoffReason::EccDbe));
        // Poll 3: unchanged does not re-trigger.
        let (_, r_st3) = t_stagger.poll_masked(&mut total_fail_io, 0x0003, true);
        assert_eq!(r_st3, None);

        // 8. Total startup failure followed by simultaneous recovery with FBPA 0 = (0, 0) and
        //    FBPA 1 = (0, 1) signals EccDbe, while an all-zero recovery absorbs silently and
        //    still catches later increments.
        let mut t_fail = FbpaEccDeltaTracker::new();
        set_ecc_status_unreadable(&mut total_fail_io, 0x000f);
        let (_, r_f0) = t_fail.poll_masked(&mut total_fail_io, 0x0003, false);
        assert_eq!(r_f0, None);
        set_ecc_status_unreadable(&mut total_fail_io, 0);
        let (_, r_f1) = t_fail.poll_masked(&mut total_fail_io, 0x0003, true);
        assert_eq!(r_f1, Some(HbmBackoffReason::EccDbe));
        let (_, r_f2) = t_fail.poll_masked(&mut total_fail_io, 0x0003, true);
        assert_eq!(r_f2, None);

        let mut t_zero = FbpaEccDeltaTracker::new();
        set_ecc_status_unreadable(&mut total_fail_io, 0x000f);
        total_fail_io.set(ecc_reg(1, FBPA_ECC_DED_COUNT_OFF, 0), 0);
        let (_, r_z0) = t_zero.poll_masked(&mut total_fail_io, 0x0003, false);
        assert_eq!(r_z0, None);
        set_ecc_status_unreadable(&mut total_fail_io, 0);
        let (_, r_z1) = t_zero.poll_masked(&mut total_fail_io, 0x0003, true);
        assert_eq!(r_z1, None);
        total_fail_io.set(ecc_reg(0, FBPA_ECC_SEC_COUNT_OFF, 0), 1);
        let (_, r_z2) = t_zero.poll_masked(&mut total_fail_io, 0x0003, true);
        assert_eq!(r_z2, Some(HbmBackoffReason::EccSbe));

        // 9. Unknown partition mask (`known_mask == None`): `poll_for_telemetry` still polls
        //    all 16 slots (skipping `0xbadf` floorswept partitions) so counter increases still
        //    trigger HBM backoff; readable startup and runtime polls both return a private
        //    snapshot (`enabled_mask == 0`, `valid_partitions == 0`) so RM retains startup
        //    baselines and observes runtime counter resets/zeroes while keeping public
        //    telemetry unavailable until the enabled mask recovers.
        let mut unknown_mask_io = MockBar0::new();
        set_ecc_status_unreadable(&mut unknown_mask_io, 0x0000_00ff); // FBPAs 0..3 floorswept
        let mut t_unk = FbpaEccDeltaTracker::new();
        let (tele0, r_u0) = t_unk.poll_for_telemetry(&mut unknown_mask_io, None, false);
        let base0 = tele0.expect("startup poll retains readable per-partition baselines");
        assert_eq!(base0.enabled_mask, 0);
        assert_eq!(base0.valid_partitions, 0);
        assert_eq!(base0.valid_sbe_mask, 0);
        assert_eq!(base0.valid_dbe_mask, 0);
        assert_eq!(base0.valid_subp_sbe_mask, fbpa_mask_to_subp_mask(0xfff0));
        assert_eq!(base0.valid_subp_dbe_mask, fbpa_mask_to_subp_mask(0xfff0));
        assert_eq!(r_u0, None);
        unknown_mask_io.set(ecc_reg(4, FBPA_ECC_DED_COUNT_OFF, 0), 1);
        let (tele1, r_u1) = t_unk.poll_for_telemetry(&mut unknown_mask_io, None, true);
        let rt1 = tele1.expect("runtime unknown-mask poll carries private counter observations");
        assert_eq!(rt1.enabled_mask, 0);
        assert_eq!(rt1.valid_partitions, 0);
        assert_eq!(rt1.subp_dbe[4 * 2], 1);
        assert_eq!(r_u1, Some(HbmBackoffReason::EccDbe));
        // A counter reset while the mask is still unknown is also carried privately.
        unknown_mask_io.set(ecc_reg(4, FBPA_ECC_DED_COUNT_OFF, 0), 0);
        let (tele_rst, r_rst) = t_unk.poll_for_telemetry(&mut unknown_mask_io, None, true);
        let rt_rst = tele_rst.expect("runtime unknown-mask reset snapshot present");
        assert_eq!(rt_rst.enabled_mask, 0);
        assert_eq!(rt_rst.subp_dbe[4 * 2], 0);
        assert_eq!(r_rst, None);
        // Once the enabled partition mask (0xfff0) becomes known, telemetry resumes cleanly.
        let (tele2, r_u2) = t_unk.poll_for_telemetry(&mut unknown_mask_io, Some(0xfff0), true);
        let snap_u2 = tele2.expect("telemetry snapshot present once mask is known");
        assert_eq!(r_u2, None);
        assert_eq!(snap_u2.enabled_mask, 0xfff0);
        assert_eq!(snap_u2.complete_fbpa_mask(), 0xfff0);
        assert_eq!(snap_u2.valid_partitions, 12);
    }

    #[test]
    fn per_bdf_clock_override_parses_full_and_short_bdfs() {
        let spec = "0000:81:00.0=67, 82:00.0=82, 0001:b3:00.0=0, bogus, 81:00.1=74";
        assert_eq!(parse_bdf_clock_override(spec, 0, 0x81, 0, 0), Some(67));
        assert_eq!(parse_bdf_clock_override(spec, 0, 0x82, 0, 0), Some(82));
        assert_eq!(parse_bdf_clock_override(spec, 1, 0xb3, 0, 0), Some(0));
        assert_eq!(parse_bdf_clock_override(spec, 0, 0xb3, 0, 0), None);
        assert_eq!(parse_bdf_clock_override(spec, 0, 0x81, 0, 1), Some(74));
        assert_eq!(parse_bdf_clock_override(spec, 0, 0xc1, 0, 0), None);
        assert_eq!(parse_bdf_clock_override("", 0, 0x81, 0, 0), None);
    }

    struct MockMultiGenHbm {
        boot0: u32,
        profile: &'static HbmArchProfile,
        plm: u32,
        coeff: [u32; 16],
        cfg: [u32; 16],
        writes: usize,
        last_write_reg: u32,
        inject_all_ones_cfg_after_write: bool,
        inject_all_ones_cfg_on_write: Option<usize>,
    }

    impl MockMultiGenHbm {
        fn new(boot0: u32, profile: &'static HbmArchProfile, ndiv: u8, plm: u32) -> Self {
            let c = ((profile.expected_pldiv as u32) << 16)
                | ((ndiv as u32) << 8)
                | (profile.expected_mdiv as u32);
            Self {
                boot0,
                profile,
                plm,
                coeff: [c; 16],
                cfg: [CFG_PLL_LOCK; 16],
                writes: 0,
                last_write_reg: 0,
                inject_all_ones_cfg_after_write: false,
                inject_all_ones_cfg_on_write: None,
            }
        }
    }

    impl RegisterIo for MockMultiGenHbm {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            if is_forbidden_read(offset) {
                panic!("forbidden multicast PRI read at 0x{offset:x}");
            }
            if offset == PMC_BOOT_0 {
                return Ok(self.boot0);
            }
            if self.profile.plm_reg == Some(offset) {
                return Ok(self.plm);
            }
            for &site in self.profile.sites {
                if offset == self.profile.site_cfg(site) {
                    if (self.inject_all_ones_cfg_after_write && self.writes > 0)
                        || self.inject_all_ones_cfg_on_write == Some(self.writes)
                    {
                        return Ok(u32::MAX);
                    }
                    return Ok(self.cfg[site as usize]);
                }
                if offset == self.profile.site_coeff(site) {
                    return Ok(self.coeff[site as usize]);
                }
            }
            Ok(0)
        }

        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            self.writes += 1;
            self.last_write_reg = offset;
            if offset == self.profile.coeff_write_reg {
                for &site in self.profile.sites {
                    self.coeff[site as usize] = value;
                }
            }
            Ok(())
        }
    }

    #[test]
    fn profile_selection_matches_gp100_gv100_ga100_and_rejects_others() {
        assert_eq!(
            profile_for_boot0(0x1300_00a1).map(|p| p.arch),
            Some(HbmArch::Gp100)
        );
        assert_eq!(
            profile_for_boot0(0x1400_00a1).map(|p| p.arch),
            Some(HbmArch::Gv100)
        );
        assert_eq!(
            profile_for_boot0(0x1700_00a1).map(|p| p.arch),
            Some(HbmArch::Ga100)
        );
        assert_eq!(profile_for_boot0(0x1320_00a1), None); // GP102 GDDR5X
        assert_eq!(profile_for_boot0(0x1720_00a1), None); // GA102 GDDR6X
        assert_eq!(profile_for_boot0(u32::MAX), None);
    }

    #[test]
    fn gp100_p100_unlock_backoff_and_restore_use_4_sites_and_broadcast_reg() {
        let mut mock = MockMultiGenHbm::new(0x1300_00a1, &PROFILE_GP100, GP100_STOCK_NDIV, 0);
        let base = survey_hbm_for_profile(&mut mock, &PROFILE_GP100).unwrap();
        assert_eq!(base.ndiv(), 53);
        assert_eq!(base.khz(), 715_500); // 715.5 MHz

        let (mut sess, st) = MultiGenHbmSession::begin(&mut mock, &PROFILE_GP100, 62, |_| {});
        assert!(matches!(st, HbmUnlockStatus::Unlocked { to, .. } if to.ndiv() == 62));
        assert_eq!(mock.last_write_reg, GP100_HBMPLL_COEFF_BC);
        assert_eq!(sess.active_ndiv, 62);
        assert_eq!(sess.current_khz, 837_000); // 837.0 MHz

        // Backoff steps down ladder 62 -> 58.
        let step = sess.step_down_on_instability(&mut mock, |_| {}).unwrap();
        assert!(matches!(step, HbmUnlockStatus::Unlocked { to, .. } if to.ndiv() == 58));
        assert_eq!(sess.active_ndiv, 58);

        // Teardown restores exact stock 715.5 MHz (NDIV 53).
        assert!(sess.restore(&mut mock, |_| {}));
        assert_eq!(sess.active_ndiv, 53);
        assert_eq!(sess.current_khz, 715_500);
    }

    #[test]
    fn ga100_rejects_closed_plm_and_unlocks_when_plm_write_l0_open() {
        // Stock GA100 with closed PLM (0xFFFF_FFCF -> bit 4 = 0): zero writes!
        let mut closed =
            MockMultiGenHbm::new(0x1700_00a1, &PROFILE_GA100, GA100_STOCK_NDIV, 0xffff_ffcf);
        assert_eq!(
            check_plm_writable(&mut closed, &PROFILE_GA100),
            HbmPlmStatus::Closed {
                raw_plm: 0xffff_ffcf
            }
        );
        let st = set_hbm_ndiv_for_profile(&mut closed, &PROFILE_GA100, 70, |_| {});
        assert_eq!(st, HbmUnlockStatus::Skipped);
        assert_eq!(closed.writes, 0);

        // Unlocked GA100 (CMP 170HX PLM 0xFFFF_FFDF -> bit 4 = 1): 1728 -> 1890 MHz!
        let mut open =
            MockMultiGenHbm::new(0x1700_00a1, &PROFILE_GA100, GA100_STOCK_NDIV, 0xffff_ffdf);
        let base = survey_hbm_for_profile(&mut open, &PROFILE_GA100).unwrap();
        assert_eq!(base.ndiv(), 64);
        assert_eq!(base.khz(), 1_728_000);

        let (mut sess, st2) = MultiGenHbmSession::begin(&mut open, &PROFILE_GA100, 70, |_| {});
        assert!(matches!(st2, HbmUnlockStatus::Unlocked { to, .. } if to.ndiv() == 70));
        assert_eq!(open.last_write_reg, HBMPLL_COEFF_MC);
        assert_eq!(sess.current_khz, 1_890_000);

        assert!(sess.restore(&mut open, |_| {}));
        assert_eq!(sess.active_ndiv, 64);
        assert_eq!(sess.current_khz, 1_728_000);
    }

    #[test]
    fn ga100_all_ones_false_lock_distinguishes_verified_and_unverified_rollback() {
        // 1. Transient all-ones on write 1 only -> rollback write 2 verifies -> FailedRolledBack.
        let mut verified =
            MockMultiGenHbm::new(0x1700_00a1, &PROFILE_GA100, GA100_STOCK_NDIV, 0xffff_ffdf);
        verified.inject_all_ones_cfg_on_write = Some(1);
        let st_ok = set_hbm_ndiv_for_profile(&mut verified, &PROFILE_GA100, 72, |_| {});
        assert_eq!(st_ok, HbmUnlockStatus::FailedRolledBack);
        assert_eq!(HbmCoeff(verified.coeff[0]).ndiv(), GA100_STOCK_NDIV);

        // 2. Persistent all-ones across rollback -> FailedUnverified { from }.
        let mut unverified =
            MockMultiGenHbm::new(0x1700_00a1, &PROFILE_GA100, GA100_STOCK_NDIV, 0xffff_ffdf);
        let stock_coeff = HbmCoeff(unverified.coeff[0]);
        unverified.inject_all_ones_cfg_after_write = true;
        let st_unv = set_hbm_ndiv_for_profile(&mut unverified, &PROFILE_GA100, 72, |_| {});
        assert_eq!(
            st_unv,
            HbmUnlockStatus::FailedUnverified { from: stock_coeff }
        );
        // Rollback still attempted writing the stock NDIV back after the failed lock attempt.
        assert_eq!(HbmCoeff(unverified.coeff[0]).ndiv(), GA100_STOCK_NDIV);
    }

    #[test]
    fn multigen_session_disabled_or_skipped_never_writes_pll() {
        // Disabled (`target_ndiv == 0`) on a V100S already above stock NDIV (82 > 65):
        // must survey without enabling backoff or restore writes.
        let mut v100s = MockMultiGenHbm::new(0x1400_00a1, &PROFILE_GV100, 82, 0);
        let (mut sess, st) = MultiGenHbmSession::begin(&mut v100s, &PROFILE_GV100, 0, |_| {});
        assert_eq!(st, HbmUnlockStatus::Skipped);
        assert!(!sess.backoff_enabled);
        assert!(!sess.needs_restore);
        assert_eq!(sess.baseline, None);
        assert!(sess.step_down_on_instability(&mut v100s, |_| {}).is_none());
        assert!(!sess.restore(&mut v100s, |_| {}));
        assert_eq!(v100s.writes, 0);

        // Closed GA100 PLM (`Skipped`) likewise performs zero writes on backoff/restore.
        let mut closed = MockMultiGenHbm::new(0x1700_00a1, &PROFILE_GA100, 70, 0xffff_ffcf);
        let (mut ga_sess, ga_st) =
            MultiGenHbmSession::begin(&mut closed, &PROFILE_GA100, 76, |_| {});
        assert_eq!(ga_st, HbmUnlockStatus::Skipped);
        assert!(!ga_sess.backoff_enabled);
        assert!(ga_sess
            .step_down_on_instability(&mut closed, |_| {})
            .is_none());
        assert!(!ga_sess.restore(&mut closed, |_| {}));
        assert_eq!(closed.writes, 0);
    }

    #[test]
    fn multigen_session_uncertain_backoff_invalidates_state_but_keeps_baseline() {
        let mut mock = MockMultiGenHbm::new(0x1300_00a1, &PROFILE_GP100, GP100_STOCK_NDIV, 0);
        let stock = HbmCoeff(mock.coeff[0]);
        let (mut sess, st) = MultiGenHbmSession::begin(&mut mock, &PROFILE_GP100, 62, |_| {});
        assert!(matches!(st, HbmUnlockStatus::Unlocked { to, .. } if to.ndiv() == 62));
        assert_eq!(sess.baseline, Some(stock));

        // Inject persistent bus error once the step-down write occurs so neither
        // the step-down nor its rollback can verify.
        mock.writes = 0;
        mock.inject_all_ones_cfg_after_write = true;
        let step = sess.step_down_on_instability(&mut mock, |_| {}).unwrap();
        assert!(matches!(step, HbmUnlockStatus::FailedUnverified { .. }));
        assert_eq!(sess.state, HbmSessionState::ClockUnknown);
        assert_eq!(sess.current_khz, 0);
        assert_eq!(sess.baseline, Some(stock));
        assert!(sess.needs_restore);

        // Further automatic backoff is inhibited while ClockUnknown.
        let writes_before = mock.writes;
        assert!(sess.step_down_on_instability(&mut mock, |_| {}).is_none());
        assert_eq!(mock.writes, writes_before);

        // Once hardware recovers, teardown restore still recovers the saved factory baseline.
        mock.inject_all_ones_cfg_after_write = false;
        assert!(sess.restore(&mut mock, |_| {}));
        assert_eq!(sess.active_ndiv, GP100_STOCK_NDIV);
        assert_eq!(sess.current_khz, stock.khz());
        assert!(!sess.needs_restore);
    }

    #[test]
    fn hbm_write_tracker_preserves_backoff_when_other_gpu_map_entry_changes() {
        let snap = |map: &str, global: u8, global_gen: u32, map_gen: u32, bus: u8| {
            let entry = parse_bdf_clock_override(map, 0, bus, 0, 0).map(|v| v.min(255) as u8);
            HbmNdivSnapshot {
                ndiv: entry.unwrap_or(global),
                map_entry: entry,
                map_hash: hash_bdf_clock_map_bytes(map.as_bytes()),
                global_gen,
                map_gen,
            }
        };

        // Initial map: GPU A (0x81) = 81, GPU B (0x82) = 82.
        let mut tracker_a = HbmWriteTracker::new(snap("81:00.0=81,82:00.0=82", 0, 0, 1, 0x81));
        let mut tracker_b = HbmWriteTracker::new(snap("81:00.0=81,82:00.0=82", 0, 0, 1, 0x82));

        // Unchanged poll -> neither GPU sees a write.
        assert!(!tracker_a.observe(snap("81:00.0=81,82:00.0=82", 0, 0, 1, 0x81)));
        assert!(!tracker_b.observe(snap("81:00.0=81,82:00.0=82", 0, 0, 1, 0x82)));

        // User edits ONLY GPU B (82 -> 80). GPU A's backed-off clock must NOT reset!
        assert!(!tracker_a.observe(snap("81:00.0=81,82:00.0=80", 0, 0, 2, 0x81)));
        assert!(tracker_b.observe(snap("81:00.0=81,82:00.0=80", 0, 0, 2, 0x82)));

        // User explicitly re-writes the exact same map string (with trailing newline)
        // to re-apply GPU A after backoff -> targets GPU A!
        assert!(tracker_a.observe(snap("81:00.0=81,82:00.0=80\n", 0, 0, 3, 0x81)));
        assert!(tracker_b.observe(snap("81:00.0=81,82:00.0=80\n", 0, 0, 3, 0x82)));

        // Unrelated global v100_hbm_ndiv write does NOT disturb map-governed GPU A.
        assert!(!tracker_a.observe(snap("81:00.0=81,82:00.0=80", 78, 1, 3, 0x81)));

        // Equivalent parsed map rewrites (short vs full domain BDF, whitespace, entry order)
        // MUST be recognized as an explicit re-apply for GPU A.
        assert!(tracker_a.observe(snap("0000:82:00.0=80, 0000:81:00.0=81", 78, 1, 4, 0x81)));
        // Editing another GPU's value still does NOT trigger GPU A.
        assert!(!tracker_a.observe(snap("0000:82:00.0=78, 0000:81:00.0=81", 78, 1, 5, 0x81)));
        // Values above 255 clamp to 255 in the consumer, so 256 and 255 must hash identically
        // and be treated as an explicit re-apply rather than another GPU's edit.
        let mut tracker_hi = HbmWriteTracker::new(snap("81:00.0=256,82:00.0=80", 0, 0, 1, 0x81));
        assert!(tracker_hi.observe(snap("81:00.0=255,82:00.0=80", 0, 0, 2, 0x81)));

        // GPU C (0x83, not in map) IS governed by global v100_hbm_ndiv, and is NOT
        // disturbed by map edits for A/B.
        let mut tracker_c = HbmWriteTracker::new(snap("81:00.0=81,82:00.0=80", 78, 1, 3, 0x83));
        assert!(!tracker_c.observe(snap("81:00.0=82,82:00.0=80", 78, 1, 4, 0x83)));
        assert!(tracker_c.observe(snap("81:00.0=82,82:00.0=80", 78, 2, 4, 0x83)));
    }

    #[test]
    fn multigen_session_already_at_target_saves_first_backoff_baseline() {
        let mut mock = MockMultiGenHbm::new(0x1300_00a1, &PROFILE_GP100, 62, 0);
        let coeff_62 = HbmCoeff(mock.coeff[0]);
        let (mut sess, st) = MultiGenHbmSession::begin(&mut mock, &PROFILE_GP100, 62, |_| {});
        assert_eq!(st, HbmUnlockStatus::AlreadyAtOrAbove { current: coeff_62 });
        assert_eq!(sess.baseline, None);
        assert!(!sess.needs_restore);
        assert_eq!(mock.writes, 0);

        // First backoff replaces 62 -> 58 and saves 62 as the restore baseline.
        let step = sess.step_down_on_instability(&mut mock, |_| {}).unwrap();
        assert!(
            matches!(step, HbmUnlockStatus::Unlocked { from, to, .. } if from == coeff_62 && to.ndiv() == 58)
        );
        assert_eq!(sess.baseline, Some(coeff_62));
        assert!(sess.needs_restore);

        // Teardown restores 62.
        assert!(sess.restore(&mut mock, |_| {}));
        assert_eq!(sess.active_ndiv, 62);
        assert_eq!(HbmCoeff(mock.coeff[0]).ndiv(), 62);
    }

    #[test]
    fn multigen_session_survey_failure_without_write_never_schedules_restore() {
        // Custom RegisterIo that succeeds on the first survey in begin() (4 sites),
        // then fails every subsequent CFG read before any write is attempted.
        struct FailAfterFirstSurvey {
            inner: MockMultiGenHbm,
            cfg_reads: usize,
            fail_after: usize,
        }
        impl RegisterIo for FailAfterFirstSurvey {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                if self
                    .inner
                    .profile
                    .sites
                    .iter()
                    .any(|&s| self.inner.profile.site_cfg(s) == offset)
                {
                    self.cfg_reads += 1;
                    if self.cfg_reads > self.fail_after {
                        return Ok(u32::MAX);
                    }
                }
                self.inner.read32(offset)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                self.inner.write32(offset, value)
            }
        }

        let mut io = FailAfterFirstSurvey {
            inner: MockMultiGenHbm::new(0x1300_00a1, &PROFILE_GP100, GP100_STOCK_NDIV, 0),
            cfg_reads: 0,
            fail_after: 4, // exactly 1 full GP100 survey (4 sites)
        };
        let (mut sess, st) = MultiGenHbmSession::begin(&mut io, &PROFILE_GP100, 62, |_| {});
        assert_eq!(st, HbmUnlockStatus::FailedRolledBack);
        assert_eq!(io.inner.writes, 0);
        assert!(!sess.needs_restore);
        assert_eq!(sess.baseline, None);

        // Even once reads recover, restore() must not write the PLL.
        io.fail_after = usize::MAX;
        assert!(!sess.restore(&mut io, |_| {}));
        assert_eq!(io.inner.writes, 0);
    }

    #[test]
    fn multigen_session_step_down_reads_live_ndiv_and_never_raises_clock() {
        let mut mock = MockMultiGenHbm::new(0x1300_00a1, &PROFILE_GP100, GP100_STOCK_NDIV, 0);
        let (mut sess, st) = MultiGenHbmSession::begin(&mut mock, &PROFILE_GP100, 62, |_| {});
        assert!(matches!(st, HbmUnlockStatus::Unlocked { to, .. } if to.ndiv() == 62));
        assert_eq!(sess.active_ndiv, 62);

        // Simulate hardware externally dropping to NDIV 55 while cached active_ndiv is still 62.
        let lowered = HbmCoeff(mock.coeff[0]).with_ndiv(55).0;
        mock.coeff.fill(lowered);
        // Step down must read live 55 and target 53 (NOT raise to 58 from cached 62).
        let step = sess.step_down_on_instability(&mut mock, |_| {}).unwrap();
        assert!(
            matches!(step, HbmUnlockStatus::Unlocked { from, to, .. } if from.ndiv() == 55 && to.ndiv() == 53)
        );
        assert_eq!(sess.active_ndiv, 53);
    }

    #[test]
    fn gp100_live_mclk_reads_the_memory_clock_not_the_vco() {
        // Word held by two Tesla P100-PCIE-16GB (10de:15f8): PLDIV=1, NDIV=53, MDIV=1.
        // Plain `HbmCoeff::khz` gives the 1431 MHz VCO; the memory clock is half of it.
        assert_eq!(HbmCoeff(0x0001_3501).khz(), 1_431_000);
        assert_eq!(gp100_live_mclk_khz(0x0001_3501), Some(715_500));
        // The MDIV=2 form of the same clock.
        assert_eq!(gp100_live_mclk_khz(0x0001_3502), Some(715_500));
        // One overclock step is 13.5 MHz: NDIV 62 is 837 MHz.
        assert_eq!(gp100_live_mclk_khz(0x0001_3e01), Some(837_000));
        // Unreadable words and out-of-range results are not published.
        assert_eq!(gp100_live_mclk_khz(0), None);
        assert_eq!(gp100_live_mclk_khz(u32::MAX), None);
        assert_eq!(gp100_live_mclk_khz(0xbadf_1100), None);
        assert_eq!(gp100_live_mclk_khz(0x0001_0a01), None);
    }

    #[test]
    fn gp100_accepts_independently_captured_mdiv1_coeff_0x00013501_and_rejects_mdiv3() {
        // Independently captured GP100 stock register value: PLDIV=1, NDIV=53 (0x35), MDIV=1.
        let mut mock = MockMultiGenHbm::new(0x1300_00a1, &PROFILE_GP100, GP100_STOCK_NDIV, 0);
        mock.coeff.fill(0x0001_3501);

        let (mut sess, st) = MultiGenHbmSession::begin(&mut mock, &PROFILE_GP100, 62, |_| {});
        assert!(
            matches!(st, HbmUnlockStatus::Unlocked { from, to, .. } if from.0 == 0x0001_3501 && to.0 == 0x0001_3e01)
        );
        assert_eq!(PROFILE_GP100.coeff_khz(HbmCoeff(0x0001_3501)), 715_500);
        assert_eq!(sess.current_khz, 837_000);
        assert!(sess.restore(&mut mock, |_| {}));
        assert_eq!(mock.coeff[0], 0x0001_3501);
        assert_eq!(sess.current_khz, 715_500);

        // Unsupported MDIV=3 (0x0001_3503) is still safely skipped with zero writes.
        let mut bad = MockMultiGenHbm::new(0x1300_00a1, &PROFILE_GP100, GP100_STOCK_NDIV, 0);
        bad.coeff.fill(0x0001_3503);
        let st_bad = set_hbm_ndiv_for_profile(&mut bad, &PROFILE_GP100, 62, |_| {});
        assert_eq!(st_bad, HbmUnlockStatus::Skipped);
        assert_eq!(bad.writes, 0);
    }

    #[test]
    fn multigen_session_refreshes_clock_at_lowest_rung_and_clears_baseline_on_restore() {
        // 1. Live drop to lowest rung (53) refreshes active_ndiv/current_khz without writing PLL.
        let mut mock = MockMultiGenHbm::new(0x1300_00a1, &PROFILE_GP100, GP100_STOCK_NDIV, 0);
        let (mut sess, _) = MultiGenHbmSession::begin(&mut mock, &PROFILE_GP100, 62, |_| {});
        assert_eq!(sess.active_ndiv, 62);
        let writes_before = mock.writes;
        let at_floor = HbmCoeff(mock.coeff[0]).with_ndiv(53).0;
        mock.coeff.fill(at_floor);
        assert!(sess.step_down_on_instability(&mut mock, |_| {}).is_none());
        assert_eq!(mock.writes, writes_before);
        assert_eq!(sess.active_ndiv, 53);
        assert_eq!(sess.current_khz, 715_500);

        // 2. Successful restore clears baseline so a later backoff captures the new live clock (66).
        let mut mock2 = MockMultiGenHbm::new(0x1300_00a1, &PROFILE_GP100, 62, 0);
        let (mut sess2, _) = MultiGenHbmSession::begin(&mut mock2, &PROFILE_GP100, 62, |_| {});
        assert_eq!(sess2.baseline, None);
        assert!(sess2.step_down_on_instability(&mut mock2, |_| {}).is_some());
        assert_eq!(sess2.active_ndiv, 58);
        assert_eq!(sess2.baseline.map(|c| c.ndiv()), Some(62));
        assert!(sess2.restore(&mut mock2, |_| {}));
        assert_eq!(sess2.baseline, None);
        assert!(!sess2.needs_restore);
        // External shift to NDIV 66 -> next backoff records 66 as baseline, not stale 62.
        let shifted = HbmCoeff(mock2.coeff[0]).with_ndiv(66).0;
        mock2.coeff.fill(shifted);
        assert!(sess2.step_down_on_instability(&mut mock2, |_| {}).is_some());
        assert_eq!(sess2.active_ndiv, 62);
        assert_eq!(sess2.baseline.map(|c| c.ndiv()), Some(66));
        assert!(sess2.restore(&mut mock2, |_| {}));
        assert_eq!(HbmCoeff(mock2.coeff[0]).ndiv(), 66);
    }

    #[test]
    fn subpartition_ded_reset_is_retained_privately_when_sibling_unreadable() {
        // Known FBPA mask (FBPA 0): DED readings (5, 0) -> (0, unreadable) -> (6, 0).
        // The middle poll must keep partition 0's public DED invalid while carrying the
        // private reset bit so RM resets its baseline and reports delta 6 (not 1) on poll 3.
        let mut io = crate::gpu::test_mmio::MockBar0::new();
        for part in 1..FBPA_COUNT {
            io.set(ecc_reg(part, FBPA_ECC_STATUS_OFF, 0), 0xbadf_5040)
                .set(ecc_reg(part, FBPA_ECC_STATUS_OFF, 1), 0xbadf_5040);
        }
        io.set(ecc_reg(0, FBPA_ECC_DED_COUNT_OFF, 0), 5);
        let mut tracker = FbpaEccDeltaTracker::new();

        let (snap1, r1) = tracker.poll_for_telemetry(&mut io, Some(0x1), false);
        let snap1 = snap1.expect("startup poll readable");
        assert_eq!(r1, None);
        assert_eq!(snap1.valid_dbe_mask, 0x1);
        assert_eq!(snap1.valid_subp_dbe_mask, 0b11);
        assert_eq!(snap1.subp_dbe[0], 5);
        assert_eq!(snap1.subp_dbe[1], 0);
        assert_eq!(snap1.per_fbpa_dbe(0), 5);

        // Middle poll: subp 0 drops 5 -> 0 while subp 1 DED returns PRI fault.
        // Public partition DED is unavailable, while subp 0's reading (`0`) is retained.
        io.set(ecc_reg(0, FBPA_ECC_DED_COUNT_OFF, 0), 0)
            .set(ecc_reg(0, FBPA_ECC_DED_COUNT_OFF, 1), 0xbadf_5040);
        let (snap2, r2) = tracker.poll_for_telemetry(&mut io, Some(0x1), true);
        let snap2 = snap2.expect("known-mask poll returns snapshot");
        assert_eq!(r2, None);
        assert_eq!(snap2.valid_dbe_mask, 0);
        assert_eq!(snap2.valid_subp_dbe_mask, 0b01);
        assert_eq!(snap2.subp_dbe[0], 0);

        // Poll 3: both subpartitions readable again with (6, 0).
        io.set(ecc_reg(0, FBPA_ECC_DED_COUNT_OFF, 0), 6)
            .set(ecc_reg(0, FBPA_ECC_DED_COUNT_OFF, 1), 0);
        let (snap3, r3) = tracker.poll_for_telemetry(&mut io, Some(0x1), true);
        let snap3 = snap3.expect("recovered poll readable");
        assert_eq!(r3, Some(HbmBackoffReason::EccDbe));
        assert_eq!(snap3.valid_dbe_mask, 0x1);
        assert_eq!(snap3.valid_subp_dbe_mask, 0b11);
        assert_eq!(snap3.per_fbpa_dbe(0), 6);

        // Same middle partial drop while the FBPA partition mask itself is unknown (`None`)
        // still returns a private `enabled_mask == 0` snapshot carrying subp 0's reading.
        io.set(ecc_reg(0, FBPA_ECC_SEC_COUNT_OFF, 0), 0xbadf_5040)
            .set(ecc_reg(0, FBPA_ECC_SEC_COUNT_OFF, 1), 0xbadf_5040)
            .set(ecc_reg(0, FBPA_ECC_DED_COUNT_OFF, 0), 0)
            .set(ecc_reg(0, FBPA_ECC_DED_COUNT_OFF, 1), 0xbadf_5040);
        let (snap_unk, r_unk) = tracker.poll_for_telemetry(&mut io, None, true);
        let snap_unk = snap_unk.expect("unknown-mask poll retains private subp reading");
        assert_eq!(r_unk, None);
        assert_eq!(snap_unk.enabled_mask, 0);
        assert_eq!(snap_unk.valid_partitions, 0);
        assert_eq!(snap_unk.valid_dbe_mask, 0);
        assert_eq!(snap_unk.valid_subp_dbe_mask, 0b01);
        assert_eq!(snap_unk.subp_dbe[0], 0);
    }
}
