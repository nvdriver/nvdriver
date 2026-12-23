//! PCIe Gen1–Gen5 Link Speed Switching & ASPM Controller (`OBJBIF`).
//!
//! Implements GV100–Blackwell XVE/XP PCIe link status inspection, dynamic Gen1–Gen5
//! target link speed programming, and ASPM L0s/L1 control (`RMEnableASPMAtLoad`,
//! `RMDisableGpuASPMFlags`, `RMBifAggressiveAspm`, `RMAspmL1War3729821`).

use crate::gpu::registers::RegisterIo;
use nv_rs_abi::NvStatus;

/// `NV_XVE_DEVICE_CAPABILITY` (`0x7c`: Extended Tag Field Supported bit 5 `0x20`).
pub const NV_XVE_DEVICE_CAPABILITY: u32 = 0x0008_807c;
/// `NV_XVE_DEVICE_CONTROL_STATUS` (`0x80`: Extended Tag Field Enable bit 8 `0x100`).
pub const NV_XVE_DEVICE_CONTROL_STATUS: u32 = 0x0008_8080;
/// `NV_XVE_LINK_CONTROL_STATUS` (PCIe capability Link Control/Status mirrored in BAR0).
pub const NV_XVE_LINK_CONTROL_STATUS: u32 = 0x0008_8088;
/// `NV_XVE_LINK_CONTROL_STATUS_2` (Target Link Speed in bits `[3:0]`).
pub const NV_XVE_LINK_CONTROL_STATUS_2: u32 = 0x0008_80a8;
/// `NV_XVE_PRIV_XV_0` (ASPM CYAs / L0s & L1 hardware disables).
pub const NV_XVE_PRIV_XV_0: u32 = 0x0008_8150;
/// `NV_XVE_PRIV_MISC_1` (Gen2/Gen3 ASPM/clock gating bits).
pub const NV_XVE_PRIV_MISC_1: u32 = 0x0008_841c;
/// `NV_XVE_PRIV_MISC_2` / LTR/CYA (`_nv017287rm`: `0x11b`).
pub const NV_XVE_PRIV_MISC_2: u32 = 0x0008_8484;
/// `NV_XVE_PRIV_XV_BLKCG2` (Gen2 bit 0 and Gen3 bit 12 hardware fuse/strap enables).
pub const NV_XVE_PRIV_XV_BLKCG2_PCIE: u32 = 0x0008_8610;
/// `NV_XVE_BAR_...` (`_nv017590rm`: sets bit 0).
pub const NV_XVE_PRIV_XV_708: u32 = 0x0008_8708;
/// `NV_XP_DL_MGR_0` (`SAFE_MODE` / ASPM gate bit 2 during link speed transitions).
pub const NV_XP_DL_MGR_0: u32 = 0x0008_b8c0;
/// `NV_XP_..._8B940` (`_nv017587rm`: bits `[4:0] = 2`).
pub const NV_XP_CYA_8B940: u32 = 0x0008_b940;
/// `NV_XP_..._8B980` (`_nv017074rm` via `_nv017297rm`: clears bits `[23:16]`).
pub const NV_XP_CYA_8B980: u32 = 0x0008_b980;
/// `NV_XP_PL_LINK_CONFIG_0` (Maxwell/Pascal/Volta target rate, lane width, and retrain trigger).
pub const NV_XP_PL_LINK_CONFIG_0: u32 = 0x0008_c040;
/// `NV_XP_PL_CYA_0` (max link speed strap bits `[23:20]` and target bits `[19:16]`).
pub const NV_XP_PL_CYA_0: u32 = 0x0008_c1c0;
/// `NV_XP_PL_CYA_1` (Gen3 equalization/CYA bits).
pub const NV_XP_PL_CYA_1: u32 = 0x0008_c2c0;
/// `NV_XP_CYA_8C384` (`_nv017590rm`: sets bits `0xc000_0004`).
pub const NV_XP_CYA_8C384: u32 = 0x0008_c384;
/// `NV_THERM` PCIe link power/clock gating enable (`_nv017283rm`: bit `0x81`).
pub const NV_THERM_PCIE_GEN_CTRL: u32 = 0x0002_241c;
/// `NV_PXP_...` (`_nv017783rm`: clears bit 31 and writes target Gen `[19:0]` ahead of Gen2/Gen3 link change).
pub const NV_XP_PEX_PLL_CTL: u32 = 0x0013_7450;

pub const LINK_CTRL_RETRAIN_BIT: u32 = 1 << 5;
pub const LINK_STATUS_TRAINING_BIT: u32 = 1 << 27;
pub const LINK_CTRL_ASPM_MASK: u32 = 0x3;

/// Standard PCIe link generations (encoded 1..=5 in `LINK_STATUS[19:16]`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum PcieSpeed {
    Gen1 = 1,
    Gen2 = 2,
    Gen3 = 3,
    Gen4 = 4,
    Gen5 = 5,
}

impl PcieSpeed {
    pub const fn from_raw(raw: u8) -> Option<Self> {
        match raw {
            1 => Some(Self::Gen1),
            2 => Some(Self::Gen2),
            3 => Some(Self::Gen3),
            4 => Some(Self::Gen4),
            5 => Some(Self::Gen5),
            _ => None,
        }
    }

    pub const fn from_u32(raw: u32) -> Option<Self> {
        if raw > u8::MAX as u32 {
            return None;
        }
        Self::from_raw(raw as u8)
    }

    /// Raw transfer rate per lane in MT/s.
    pub const fn mega_transfers_per_second(self) -> u32 {
        match self {
            Self::Gen1 => 2_500,
            Self::Gen2 => 5_000,
            Self::Gen3 => 8_000,
            Self::Gen4 => 16_000,
            Self::Gen5 => 32_000,
        }
    }

    /// Whole GT/s per lane, rounded down. Use `mega_transfers_per_second` for Gen1's 2.5 GT/s.
    pub const fn gts(self) -> u8 {
        (self.mega_transfers_per_second() / 1_000) as u8
    }
}

/// Resolves the upstream root port / bridge maximum supported PCIe generation (`PCI_EXP_LNKCAP_SLS`),
/// falling back to `fallback` when no upstream PCIe bridge is present (e.g. a virtualized root bus).
#[inline]
pub const fn resolve_upstream_max_speed(upstream_raw: u32, fallback: PcieSpeed) -> PcieSpeed {
    if upstream_raw >= 1 && upstream_raw <= 5 {
        match PcieSpeed::from_raw(upstream_raw as u8) {
            Some(s) => s,
            None => fallback,
        }
    } else {
        fallback
    }
}

/// Effective PCIe link-speed action for a BDF combining `force_pcie_gen` and `force_pcie_gen_map`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LegacyPcieGenAction {
    /// Global default `force_pcie_gen=0` with no per-BDF override: run automatic BIF training.
    AutoLegacyBif,
    /// Effective target generation (`>= 2`): run the opt-in `force_pcie_gen` override path.
    OptInOverride(u32),
    /// Explicit `1` or explicit per-BDF `=0` opt-out: leave the device untouched.
    Untouched,
}

/// Resolves the effective `force_pcie_gen` setting for `(domain, bus, dev, func)`:
/// returns a matching entry from `force_pcie_gen_map` (including explicit `0` to disable on
/// a specific GPU/riser), otherwise falls back to the global `force_pcie_gen` parameter (#168).
#[inline]
pub fn effective_pcie_gen_for_bdf(
    global_gen: u32,
    map_spec: &[u8],
    domain: u16,
    bus: u8,
    dev: u8,
    func: u8,
) -> u32 {
    if !map_spec.is_empty() {
        if let Some(val) =
            crate::gpu::hbm_clock::parse_bdf_clock_override_bytes(map_spec, domain, bus, dev, func)
        {
            return val;
        }
    }
    global_gen
}

/// Resolves the legacy PCIe link-speed action for `(domain, bus, dev, func)`, distinguishing
/// an explicit per-BDF `=0` opt-out (`Untouched`) from the unset global `force_pcie_gen=0`
/// default (`AutoLegacyBif`).
#[inline]
pub fn resolve_pcie_gen_action_for_bdf(
    global_gen: u32,
    map_spec: &[u8],
    domain: u16,
    bus: u8,
    dev: u8,
    func: u8,
) -> LegacyPcieGenAction {
    if !map_spec.is_empty() {
        if let Some(val) =
            crate::gpu::hbm_clock::parse_bdf_clock_override_bytes(map_spec, domain, bus, dev, func)
        {
            return if val >= 2 {
                LegacyPcieGenAction::OptInOverride(val)
            } else {
                LegacyPcieGenAction::Untouched
            };
        }
    }
    if global_gen == 0 {
        LegacyPcieGenAction::AutoLegacyBif
    } else if global_gen >= 2 {
        LegacyPcieGenAction::OptInOverride(global_gen)
    } else {
        LegacyPcieGenAction::Untouched
    }
}

/// Applies an opt-in PCIe link-speed override with upstream bridge coordination:
/// - Validates `req_gen` in `u32` before narrowing (rejecting out-of-range values like `258`).
/// - Clamps to `min(device_max, upstream_max)`.
/// - Saves the upstream bridge's original `PCI_EXP_LNKCTL2_TLS` before raising it, and
///   restores the saved upstream target if link retraining fails.
pub fn apply_pcie_gen_override_with_upstream<R: RegisterIo>(
    req_gen: u32,
    device_max: PcieSpeed,
    upstream_raw: u32,
    get_upstream_tls: impl FnOnce() -> u32,
    mut set_upstream_tls: impl FnMut(u32) -> i32,
    io: &mut R,
    delay_us: impl FnMut(u32),
) -> Option<(PcieSpeed, PcieSpeed, PcieSpeed)> {
    let requested = PcieSpeed::from_u32(req_gen)?;
    if requested < PcieSpeed::Gen2 {
        return None;
    }
    let upstream_max = resolve_upstream_max_speed(upstream_raw, device_max);
    let effective = requested.min(device_max).min(upstream_max);
    if effective < PcieSpeed::Gen2 {
        return None;
    }
    let bif = PcieBifState::new(device_max);
    let before = bif.read_link_status(io).ok()?.speed;
    if before >= effective {
        return Some((before, effective, before));
    }
    let prev_upstream = get_upstream_tls();
    let set_rc = set_upstream_tls(effective as u32);
    match bif.force_link_speed_with_retrain(io, requested, upstream_max, delay_us) {
        Ok((before, after)) => Some((before, effective, after)),
        Err(_) => {
            if set_rc == 0 && (1..=5).contains(&prev_upstream) && prev_upstream != effective as u32
            {
                let _ = set_upstream_tls(prev_upstream);
            }
            None
        }
    }
}

fn update_reg_saved<R: RegisterIo>(
    io: &mut R,
    offset: u32,
    clear: u32,
    set: u32,
    saved: &mut Option<u32>,
) -> Result<u32, NvStatus> {
    let old = io.read32(offset)?;
    let new = (old & !clear) | set;
    if new != old {
        if saved.is_none() {
            *saved = Some(old);
        }
        io.write32(offset, new)?;
    }
    Ok(new)
}

#[inline(never)]
fn restore_if_modified<R: RegisterIo>(io: &mut R, reg: u32, orig: Option<u32>) {
    if let Some(v) = orig {
        let _ = io.write32(reg, v);
    }
}

fn update_cleanup_err(first_err: &mut Option<NvStatus>, status: NvStatus) {
    if first_err.is_none() {
        *first_err = Some(status);
    }
}

/// Applies one-shot rate bits `[19:18]` and clears `LTSSM_DIRECTIVE` `[3:0]` on failure/timeout.
fn restore_xp_cfg0_rate_idle<R: RegisterIo>(io: &mut R, rate: PcieSpeed) -> Result<(), NvStatus> {
    let cur = io.read32(NV_XP_PL_LINK_CONFIG_0)?;
    if cur == u32::MAX || (cur >> 20) == 0xbad {
        return Err(NvStatus(0x56));
    }
    let desired = (cur & !(0x000c_0000 | 0xf)) | pascal_link_rate_bits(rate);
    if desired != cur {
        io.write32(NV_XP_PL_LINK_CONFIG_0, desired)?;
    }
    Ok(())
}

/// Pascal `NV_XP_PL_LINK_CONFIG_0_MAX_LINK_RATE` (`[19:18]`): `0 = 8.0 GT/s (Gen3)`,
/// `1 = 5.0 GT/s (Gen2)`, `2 = 2.5 GT/s (Gen1)` (observed directly on GP104 pre/post DEVINIT
/// and matching `_nv017105rm` `gv100_link.rs`).
#[inline]
const fn pascal_link_rate_bits(speed: PcieSpeed) -> u32 {
    match speed {
        PcieSpeed::Gen3 | PcieSpeed::Gen4 | PcieSpeed::Gen5 => 0x0000_0000,
        PcieSpeed::Gen2 => 0x0004_0000,
        PcieSpeed::Gen1 => 0x0008_0000,
    }
}

/// Pascal `NV_XP_PL_LINK_CONFIG_0_TARGET_TX_WIDTH` (`[22:20]`, `_nv017102rm`).
#[inline]
const fn pascal_lane_width_bits(lanes: u8) -> u32 {
    match lanes {
        1 => 0x0070_0000,
        2 => 0x0060_0000,
        4 => 0x0050_0000,
        8 => 0x0040_0000,
        _ => 0,
    }
}

/// Resolves the maximum supported PCIe generation for pre-GSP Maxwell/Pascal
/// from `_nv017283rm` hardware straps (`0x88610`, `0x8c1c0[23:20]`)
/// clamped by the upstream root port / bridge `PCI_EXP_LNKCAP`.
pub fn resolve_legacy_bif_max_speed<R: RegisterIo>(
    io: &mut R,
    upstream_raw: u32,
) -> Result<PcieSpeed, NvStatus> {
    let r88610 = io.read32(NV_XVE_PRIV_XV_BLKCG2_PCIE)?;
    let mut gen2_ok = (r88610 & 0x1) != 0;
    let mut gen3_ok = ((r88610 >> 12) & 0x1) != 0;

    let cap_8c1c0 = (io.read32(NV_XP_PL_CYA_0)? >> 20) & 0xf;
    if cap_8c1c0 == 2 {
        gen3_ok = false;
    } else if cap_8c1c0 == 1 {
        gen2_ok = false;
        gen3_ok = false;
    }

    let hw_max = if gen3_ok {
        PcieSpeed::Gen3
    } else if gen2_ok {
        PcieSpeed::Gen2
    } else {
        PcieSpeed::Gen1
    };
    Ok(hw_max.min(resolve_upstream_max_speed(upstream_raw, hw_max)))
}

fn poll_xp_link_config_idle<R: RegisterIo>(
    io: &mut R,
    delay_us: &mut impl FnMut(u32),
) -> Result<u32, NvStatus> {
    for _ in 0..200 {
        let val = io.read32(NV_XP_PL_LINK_CONFIG_0)?;
        if val != u32::MAX && (val & 0x1f) == 0 {
            return Ok(val);
        }
        delay_us(250);
    }
    Err(NvStatus(0x65))
}

fn trigger_pascal_xp_link_change<R: RegisterIo>(
    io: &mut R,
    target: PcieSpeed,
    delay_us: &mut impl FnMut(u32),
) -> Result<(PcieSpeed, PcieSpeed), NvStatus> {
    // Snapshot all control baselines before modifying ASPM or `0x8b8c0` so any read
    // error exits cleanly without leaving temporary overrides behind.
    let lcs = io.read32(NV_XVE_LINK_CONTROL_STATUS)?;
    if lcs == u32::MAX || (lcs >> 20) == 0xbad {
        return Err(NvStatus(0x56));
    }
    let orig_8b8c0 = io.read32(NV_XP_DL_MGR_0)?;
    let orig_137450 = io.read32(NV_XP_PEX_PLL_CTL)?;

    let before = PcieSpeed::from_raw(((lcs >> 16) & 0xf) as u8).unwrap_or(PcieSpeed::Gen1);
    let lanes = ((lcs >> 20) & 0x3f) as u8;
    let orig_aspm = lcs & LINK_CTRL_ASPM_MASK;
    let mut wrote_aspm = false;
    if orig_aspm != 0 {
        io.write32(NV_XVE_LINK_CONTROL_STATUS, lcs & !LINK_CTRL_ASPM_MASK)?;
        wrote_aspm = true;
    }

    let mut wrote_8b8c0 = false;
    let mut wrote_137450 = false;
    let mut programmed_cfg0 = false;
    let mut observed = before;

    let res = (|| -> Result<(PcieSpeed, PcieSpeed), NvStatus> {
        if (orig_8b8c0 & 0x4) == 0 {
            io.write32(NV_XP_DL_MGR_0, orig_8b8c0 | 0x4)?;
            wrote_8b8c0 = true;
        }
        // `_nv017783rm` (called from `_nv017102rm` when `bif+0x980` is enabled for
        // Maxwell/Pascal): clears bit 31 (`0x8000_0000`) and updates bits `[19:0]` of
        // `0x137450` to the requested link speed (`target as u32`) before `0x8c040` trigger.
        let new_137450 = (orig_137450 & !0x800f_ffff) | (target as u32);
        if new_137450 != orig_137450 {
            io.write32(NV_XP_PEX_PLL_CTL, new_137450)?;
            wrote_137450 = true;
        }
        let cfg0_base = poll_xp_link_config_idle(io, delay_us)?;
        let cfg0_target = (cfg0_base & !0x007c_0000)
            | pascal_link_rate_bits(target)
            | pascal_lane_width_bits(lanes);
        programmed_cfg0 = true;
        let mut latched = false;
        for _ in 0..20 {
            io.write32(NV_XP_PL_LINK_CONFIG_0, cfg0_target)?;
            if io.read32(NV_XP_PL_LINK_CONFIG_0)? == cfg0_target {
                latched = true;
                break;
            }
            delay_us(50);
        }
        if !latched {
            return Err(NvStatus(0x65));
        }

        let trigger = (cfg0_target & !0xf) | 0x1;
        for _ in 0..11 {
            io.write32(NV_XP_PL_LINK_CONFIG_0, trigger)?;
            poll_xp_link_config_idle(io, delay_us)?;
            let st = io.read32(NV_XVE_LINK_CONTROL_STATUS)?;
            if st != u32::MAX && (st >> 20) != 0xbad {
                observed = PcieSpeed::from_raw(((st >> 16) & 0xf) as u8).unwrap_or(before);
                if observed == target {
                    return Ok((before, observed));
                }
            }
            delay_us(1_000);
        }
        Err(NvStatus(0xffff))
    })();

    let mut cleanup_err: Option<NvStatus> = None;
    if res.is_err() {
        let restore_rate = match io.read32(NV_XVE_LINK_CONTROL_STATUS) {
            Ok(st) if st != u32::MAX && (st >> 20) != 0xbad => {
                PcieSpeed::from_raw(((st >> 16) & 0xf) as u8).unwrap_or(observed)
            }
            _ => observed,
        };
        if programmed_cfg0 {
            if let Err(err) = restore_xp_cfg0_rate_idle(io, restore_rate) {
                update_cleanup_err(&mut cleanup_err, err);
            }
        }
        if wrote_137450 {
            if let Err(err) = io.write32(NV_XP_PEX_PLL_CTL, orig_137450) {
                update_cleanup_err(&mut cleanup_err, err);
            }
        }
    }
    if wrote_8b8c0 {
        if let Err(err) = io.write32(NV_XP_DL_MGR_0, orig_8b8c0) {
            update_cleanup_err(&mut cleanup_err, err);
        }
    }
    if wrote_aspm {
        match io.read32(NV_XVE_LINK_CONTROL_STATUS) {
            Ok(cur_lcs) => {
                if let Err(err) = io.write32(
                    NV_XVE_LINK_CONTROL_STATUS,
                    (cur_lcs & !LINK_CTRL_ASPM_MASK) | orig_aspm,
                ) {
                    update_cleanup_err(&mut cleanup_err, err);
                }
            }
            Err(err) => update_cleanup_err(&mut cleanup_err, err),
        }
    }

    match (res, cleanup_err) {
        (Err(err), _) => Err(err),
        (Ok(_), Some(err)) => Err(err),
        (Ok(pair), None) => Ok(pair),
    }
}

/// Applies stock 580.178.04 Maxwell/Pascal BIF link-speed initialization
/// (`_nv017283rm` power/CYA setup followed by `_nv017102rm` `NV_XP_PL_LINK_CONFIG_0`
/// link training up to `min(hw_cap, upstream_max)`).
///
/// Returns `Ok(None)` if `target < Gen2`, `Ok(Some((before, target, after)))` when setup
/// and any required training/restoration succeeded, or `Err(status)` if any prerequisite write,
/// training attempt, or temporary-control restoration failed.
pub fn apply_legacy_bif_link_speed_with_upstream<R: RegisterIo>(
    upstream_raw: u32,
    get_upstream_tls: impl FnOnce() -> u32,
    mut set_upstream_tls: impl FnMut(u32) -> i32,
    io: &mut R,
    mut delay_us: impl FnMut(u32),
) -> Result<Option<(PcieSpeed, PcieSpeed, PcieSpeed)>, NvStatus> {
    let target = resolve_legacy_bif_max_speed(io, upstream_raw)?;
    if target < PcieSpeed::Gen2 {
        return Ok(None);
    }
    let bif = PcieBifState::new(target);
    let lcs0 = io.read32(NV_XVE_LINK_CONTROL_STATUS)?;
    let before = if (lcs0 & LINK_STATUS_TRAINING_BIT) != 0 {
        // Never accept a mid-training speed as the baseline: wait for the earlier
        // retrain to settle, then read the settled pre-change speed.
        PcieBifState::wait_for_link_training_clear(io, &mut delay_us)?;
        bif.read_link_status(io)?.speed
    } else {
        PcieSpeed::from_raw(((lcs0 >> 16) & 0xf) as u8).unwrap_or(PcieSpeed::Gen1)
    };

    let (mut s_2241c, mut s_8841c, mut s_lcs2, mut s_cya0, mut s_cya1) =
        (None, None, None, None, None);
    let (mut s_cfg0, mut s_8b940, mut s_8c384, mut s_88708, mut s_88484) =
        (None, None, None, None, None);
    let (mut s_88080, mut s_8b980, mut s_88150) = (None, None, None);

    let prereq_res = (|| -> Result<(), NvStatus> {
        update_reg_saved(io, NV_THERM_PCIE_GEN_CTRL, 0, 0x81, &mut s_2241c)?;
        if target >= PcieSpeed::Gen3 {
            update_reg_saved(io, NV_XVE_PRIV_MISC_1, 0x4000_2000, 0, &mut s_8841c)?;
        } else {
            update_reg_saved(io, NV_XVE_PRIV_MISC_1, 0x2000, 0xc000_0000, &mut s_8841c)?;
        }
        update_reg_saved(
            io,
            NV_XVE_LINK_CONTROL_STATUS_2,
            0xf,
            target as u32,
            &mut s_lcs2,
        )?;
        let cya0_target = ((target as u32) & 0xf) << 16;
        update_reg_saved(io, NV_XP_PL_CYA_0, 0x000f_0000, cya0_target, &mut s_cya0)?;
        // `_nv017283rm`: Gen2/Gen3 (`!bif+0x956`) clear `0x0080_0005` and set bit 13 (`0x2000`);
        // Gen4 (`bif+0x956`, `10d27d`) clears `0x0080_2005`. `_nv017787rm` then clears `[22:19]`.
        if target >= PcieSpeed::Gen4 {
            update_reg_saved(io, NV_XP_PL_CYA_1, 0x0080_2005, 0, &mut s_cya1)?;
        } else {
            update_reg_saved(io, NV_XP_PL_CYA_1, 0x0080_0005, 0x2000, &mut s_cya1)?;
        }
        // `_nv017787rm` (bound to OBJBIF+0x2f8 for Maxwell/Pascal) clears bits [22:19] (`0x0078_0000`)
        // in `NV_XP_PL_CYA_1` after the Gen2/Gen3 CYA setup so Gen3 link training is unmasked.
        update_reg_saved(io, NV_XP_PL_CYA_1, 0x0078_0000, 0, &mut s_cya1)?;
        update_reg_saved(
            io,
            NV_XP_PL_LINK_CONFIG_0,
            0x000c_0000,
            pascal_link_rate_bits(before),
            &mut s_cfg0,
        )?;
        // Remainder of stock `_nv017632rm` (`bifStateLoad`) prerequisite sequence ahead of
        // `_nv017756rm` -> `_nv017102rm`:
        //   * `_nv017590rm` (`0x4f0`): `0x8b940[4:0]=2`, `0x8c384 |= 0xc000_0004`, `0x88708 |= 1`
        //   * `_nv017287rm` (`0x330`): `0x88484 = 0x11b`
        //   * `0x8807c & 0x20`: `0x88080 |= 0x100` (Extended Tag Field Enable)
        //   * `_nv017290rm`/`_nv017297rm` (`0x4a0`/`0x4a8`): `0x8b980[23:16]=0`, `0x88150 |= 0x180`
        update_reg_saved(io, NV_XP_CYA_8B940, 0x1f, 0x2, &mut s_8b940)?;
        update_reg_saved(io, NV_XP_CYA_8C384, 0, 0xc000_0004, &mut s_8c384)?;
        update_reg_saved(io, NV_XVE_PRIV_XV_708, 0, 0x1, &mut s_88708)?;
        update_reg_saved(io, NV_XVE_PRIV_MISC_2, u32::MAX, 0x11b, &mut s_88484)?;
        let devcap = io.read32(NV_XVE_DEVICE_CAPABILITY)?;
        if (devcap & 0x20) != 0 {
            update_reg_saved(io, NV_XVE_DEVICE_CONTROL_STATUS, 0, 0x100, &mut s_88080)?;
        }
        update_reg_saved(io, NV_XP_CYA_8B980, 0x00ff_0000, 0, &mut s_8b980)?;
        update_reg_saved(io, NV_XVE_PRIV_XV_0, 0, 0x180, &mut s_88150)?;
        Ok(())
    })();
    macro_rules! rollback_prereqs {
        ($io:expr) => {{
            restore_if_modified($io, NV_XVE_PRIV_XV_0, s_88150);
            restore_if_modified($io, NV_XP_CYA_8B980, s_8b980);
            restore_if_modified($io, NV_XVE_DEVICE_CONTROL_STATUS, s_88080);
            restore_if_modified($io, NV_XVE_PRIV_MISC_2, s_88484);
            restore_if_modified($io, NV_XVE_PRIV_XV_708, s_88708);
            restore_if_modified($io, NV_XP_CYA_8C384, s_8c384);
            restore_if_modified($io, NV_XP_CYA_8B940, s_8b940);
            restore_if_modified($io, NV_XP_PL_LINK_CONFIG_0, s_cfg0);
            restore_if_modified($io, NV_XP_PL_CYA_1, s_cya1);
            restore_if_modified($io, NV_XP_PL_CYA_0, s_cya0);
            restore_if_modified($io, NV_XVE_LINK_CONTROL_STATUS_2, s_lcs2);
            restore_if_modified($io, NV_XVE_PRIV_MISC_1, s_8841c);
            restore_if_modified($io, NV_THERM_PCIE_GEN_CTRL, s_2241c);
        }};
    }
    if let Err(err) = prereq_res {
        rollback_prereqs!(io);
        return Err(err);
    }

    if before >= target {
        return Ok(Some((before, target, before)));
    }

    let prev_upstream = get_upstream_tls();
    let raised_upstream = (1..=5).contains(&prev_upstream) && prev_upstream < target as u32;
    let set_rc = if raised_upstream {
        set_upstream_tls(target as u32)
    } else {
        -1
    };

    match trigger_pascal_xp_link_change(io, target, &mut delay_us) {
        Ok((b, after)) => Ok(Some((b, target, after))),
        Err(err) => {
            let link_reached_target = bif
                .read_link_status(io)
                .ok()
                .is_some_and(|st| st.speed >= target);
            if !link_reached_target {
                if raised_upstream && set_rc == 0 {
                    let _ = set_upstream_tls(prev_upstream);
                }
                rollback_prereqs!(io);
            }
            Err(err)
        }
    }
}

/// PCIe Active State Power Management (ASPM) mode (`LINK_CONTROL[1:0]`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum AspmMode {
    Disabled = 0,
    L0s = 1,
    L1 = 2,
    L0sL1 = 3,
}

/// Live PCIe link telemetry (`0x208018*` `NV2080_CTRL_CMD_BUS_GET_PCI_INFO`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PcieLinkStatus {
    pub speed: PcieSpeed,
    pub width: u8,
    pub aspm: AspmMode,
}

/// Per-GPU `OBJBIF` PCIe link & ASPM state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PcieBifState {
    pub max_speed: PcieSpeed,
    pub aspm_l1_war_3729821: bool,
    pub disable_aspm_flags: u32,
}

impl Default for PcieBifState {
    fn default() -> Self {
        Self::new(PcieSpeed::Gen3)
    }
}

impl PcieBifState {
    pub const fn new(max_speed: PcieSpeed) -> Self {
        Self {
            max_speed,
            aspm_l1_war_3729821: false,
            disable_aspm_flags: 0,
        }
    }

    /// Reads current PCIe link speed, negotiated lane width, and ASPM mode from `NV_XVE_LINK_CONTROL_STATUS`.
    pub fn read_link_status(&self, io: &mut impl RegisterIo) -> Result<PcieLinkStatus, NvStatus> {
        let reg = io.read32(NV_XVE_LINK_CONTROL_STATUS)?;
        let raw_speed = ((reg >> 16) & 0xf) as u8;
        let width = ((reg >> 20) & 0x3f) as u8;
        let aspm = match (reg & LINK_CTRL_ASPM_MASK) as u8 {
            1 => AspmMode::L0s,
            2 => AspmMode::L1,
            3 => AspmMode::L0sL1,
            _ => AspmMode::Disabled,
        };
        let speed = PcieSpeed::from_raw(raw_speed).unwrap_or(PcieSpeed::Gen1);
        Ok(PcieLinkStatus { speed, width, aspm })
    }

    /// Programs target PCIe generation in `NV_XVE_LINK_CONTROL_STATUS_2` and triggers link retrain.
    pub fn set_target_speed(
        &self,
        io: &mut impl RegisterIo,
        target: PcieSpeed,
    ) -> Result<(), NvStatus> {
        if target > self.max_speed {
            return Err(NvStatus(0x1f)); // NV_ERR_INVALID_ARGUMENT
        }
        let cur2 = io.read32(NV_XVE_LINK_CONTROL_STATUS_2)?;
        let next2 = (cur2 & !0xf) | (target as u32);
        io.write32(NV_XVE_LINK_CONTROL_STATUS_2, next2)?;
        let cur1 = io.read32(NV_XVE_LINK_CONTROL_STATUS)?;
        io.write32(NV_XVE_LINK_CONTROL_STATUS, cur1 | LINK_CTRL_RETRAIN_BIT)
    }

    fn wait_for_link_training_clear(
        io: &mut impl RegisterIo,
        delay_us: &mut impl FnMut(u32),
    ) -> Result<(), NvStatus> {
        for _ in 0..200 {
            let st = io.read32(NV_XVE_LINK_CONTROL_STATUS)?;
            if (st & LINK_STATUS_TRAINING_BIT) == 0 {
                return Ok(());
            }
            delay_us(500);
        }
        Err(NvStatus(0x65)) // NV_ERR_TIMEOUT
    }

    fn retrain_to_effective_speed(
        &self,
        io: &mut impl RegisterIo,
        before: PcieSpeed,
        effective: PcieSpeed,
        mut delay_us: impl FnMut(u32),
    ) -> Result<(PcieSpeed, PcieSpeed), NvStatus> {
        let orig_lcs2 = io.read32(NV_XVE_LINK_CONTROL_STATUS_2)?;
        io.write32(
            NV_XVE_LINK_CONTROL_STATUS_2,
            (orig_lcs2 & !0xf) | (effective as u32),
        )?;
        let mut retrain_triggered = false;
        let result = (|| {
            let cur1 = io.read32(NV_XVE_LINK_CONTROL_STATUS)?;
            io.write32(NV_XVE_LINK_CONTROL_STATUS, cur1 | LINK_CTRL_RETRAIN_BIT)?;
            retrain_triggered = true;
            Self::wait_for_link_training_clear(io, &mut delay_us)?;
            let after = self.read_link_status(io)?.speed;
            Ok((before, after))
        })();
        if result.is_err() {
            // Once the target write succeeds, restore the original target on
            // any subsequent error; issue a rollback retrain strobe only if
            // restoring `orig_lcs2` succeeded and a retrain was already kicked off.
            if io.write32(NV_XVE_LINK_CONTROL_STATUS_2, orig_lcs2).is_ok() && retrain_triggered {
                if let Ok(cur1) = io.read32(NV_XVE_LINK_CONTROL_STATUS) {
                    let _ = io.write32(NV_XVE_LINK_CONTROL_STATUS, cur1 | LINK_CTRL_RETRAIN_BIT);
                }
            }
        }
        result
    }

    /// Forces a target PCIe generation (`#168`: mining card Gen1->Gen2 / legacy host Gen3),
    /// clamping to `min(self.max_speed, upstream_max)`, polling `LINK_STATUS_TRAINING_BIT` to
    /// completion, and attempting to restore the original target on subsequent failure.
    pub fn force_link_speed_with_retrain(
        &self,
        io: &mut impl RegisterIo,
        requested: PcieSpeed,
        upstream_max: PcieSpeed,
        delay_us: impl FnMut(u32),
    ) -> Result<(PcieSpeed, PcieSpeed), NvStatus> {
        let before = self.read_link_status(io)?.speed;
        let effective = requested.min(self.max_speed).min(upstream_max);
        if before >= effective {
            return Ok((before, before));
        }
        self.retrain_to_effective_speed(io, before, effective, delay_us)
    }

    /// Transitions the PCIe link in EITHER direction (`Gen3 -> Gen1` on P8 idle or
    /// `Gen1 -> Gen3` on wake, `#397`), clamping to `min(self.max_speed, upstream_max)`.
    /// Also returns the single baseline speed read on entry (`Some(before)`) when a
    /// subsequent step fails so callers never lose the restoration baseline.
    pub fn transition_link_speed_with_retrain_tracked(
        &self,
        io: &mut impl RegisterIo,
        requested: PcieSpeed,
        upstream_max: PcieSpeed,
        mut delay_us: impl FnMut(u32),
    ) -> Result<(PcieSpeed, PcieSpeed), (NvStatus, Option<PcieSpeed>)> {
        let lcs0 = io
            .read32(NV_XVE_LINK_CONTROL_STATUS)
            .map_err(|st| (st, None))?;
        let entry_speed =
            PcieSpeed::from_raw(((lcs0 >> 16) & 0xf) as u8).unwrap_or(PcieSpeed::Gen1);
        let effective = requested.min(self.max_speed).min(upstream_max);
        let before = if (lcs0 & LINK_STATUS_TRAINING_BIT) != 0 {
            // Never report a no-op match or mid-training baseline while an earlier
            // (e.g. rollback) retrain is still in flight: wait for training to settle
            // and use the settled pre-change speed as `before`.
            Self::wait_for_link_training_clear(io, &mut delay_us)
                .map_err(|st| (st, Some(entry_speed)))?;
            self.read_link_status(io)
                .map_err(|st| (st, Some(entry_speed)))?
                .speed
        } else {
            entry_speed
        };
        if before == effective {
            return Ok((before, before));
        }
        self.retrain_to_effective_speed(io, before, effective, delay_us)
            .map(|(_, after)| (before, after))
            .map_err(|st| (st, Some(before)))
    }

    /// Transitions the PCIe link in EITHER direction (`Gen3 -> Gen1` on P8 idle or
    /// `Gen1 -> Gen3` on wake, `#397`), clamping to `min(self.max_speed, upstream_max)`.
    pub fn transition_link_speed_with_retrain(
        &self,
        io: &mut impl RegisterIo,
        requested: PcieSpeed,
        upstream_max: PcieSpeed,
        delay_us: impl FnMut(u32),
    ) -> Result<(PcieSpeed, PcieSpeed), NvStatus> {
        self.transition_link_speed_with_retrain_tracked(io, requested, upstream_max, delay_us)
            .map_err(|(st, _)| st)
    }

    /// Configures PCIe ASPM mode while respecting `RMDisableGpuASPMFlags` and `RMAspmL1War3729821`.
    pub fn configure_aspm(
        &self,
        io: &mut impl RegisterIo,
        requested: AspmMode,
    ) -> Result<AspmMode, NvStatus> {
        let mut bits = requested as u32;
        if self.aspm_l1_war_3729821 || (self.disable_aspm_flags & 0x2) != 0 {
            bits &= !0x2; // mask L1
        }
        if (self.disable_aspm_flags & 0x1) != 0 {
            bits &= !0x1; // mask L0s
        }
        let cur = io.read32(NV_XVE_LINK_CONTROL_STATUS)?;
        io.write32(
            NV_XVE_LINK_CONTROL_STATUS,
            (cur & !LINK_CTRL_ASPM_MASK) | bits,
        )?;
        Ok(match bits {
            1 => AspmMode::L0s,
            2 => AspmMode::L1,
            3 => AspmMode::L0sL1,
            _ => AspmMode::Disabled,
        })
    }
}

/// The PCIe link words the GP100 bus-info answers come from, read from PCI config space
/// (`PCI_EXP_LNKCAP` and the `PCI_EXP_LNKCTL` dword, which carries Link Status in its high
/// half) of the GPU and of the root port above it. A root-port word is 0 when the port or the
/// read is missing, as in RM's `kbifControlGetPCIEInfo`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PcieLinkWords {
    pub gpu_link_cap: u32,
    pub gpu_link_ctrl_status: u32,
    pub root_link_cap: u32,
    pub root_link_ctrl_status: u32,
}

/// `NV2080_CTRL_BUS_INFO_INDEX_*` (open-gpu-kernel-modules `ctrl2080bus.h`).
pub mod bus_info_index {
    pub const PCIE_GPU_LINK_CAPS: u32 = 0x03;
    pub const PCIE_ROOT_LINK_CAPS: u32 = 0x04;
    pub const PCIE_UPSTREAM_LINK_CAPS: u32 = 0x05;
    pub const PCIE_DOWNSTREAM_LINK_CAPS: u32 = 0x06;
    pub const PCIE_GPU_LINK_CTRL_STATUS: u32 = 0x07;
    pub const PCIE_ROOT_LINK_CTRL_STATUS: u32 = 0x08;
    pub const PCIE_UPSTREAM_LINK_CTRL_STATUS: u32 = 0x09;
    pub const PCIE_DOWNSTREAM_LINK_CTRL_STATUS: u32 = 0x0a;
    pub const PCIE_BOARD_LINK_CAPS: u32 = 0x16;
    pub const PCIE_BOARD_LINK_CTRL_STATUS: u32 = 0x17;
    pub const PCIE_GEN_INFO: u32 = 0x2d;
    pub const PCIE_UPSTREAM_GEN_INFO: u32 = 0x2f;
    pub const PCIE_BOARD_GEN_INFO: u32 = 0x30;
}

impl PcieLinkWords {
    /// Max link speed of the GPU (`LNKCAP[3:0]`), if it is a known generation.
    pub const fn gpu_max_speed(&self) -> Option<PcieSpeed> {
        PcieSpeed::from_u32(self.gpu_link_cap & 0xf)
    }

    /// Current link speed (`LNKSTA[3:0]`, bits 19:16 of the dword), if it is a known generation.
    pub const fn current_speed(&self) -> Option<PcieSpeed> {
        PcieSpeed::from_u32((self.gpu_link_ctrl_status >> 16) & 0xf)
    }

    /// Negotiated link width (`LNKSTA[9:4]`, bits 25:20 of the dword).
    pub const fn current_width(&self) -> u32 {
        (self.gpu_link_ctrl_status >> 20) & 0x3f
    }

    /// `NV2080_CTRL_BUS_INFO_INDEX_PCIE_GEN_INFO`: `_GEN` (15:12) and `_GPU_GEN` (23:20) from the
    /// GPU's max link speed, `_CURR_LEVEL` (19:16) from the current link speed, each encoded as
    /// generation - 1 (`NV2080_CTRL_BUS_INFO_PCIE_LINK_CAP_GEN_GEN1` = 0). None if either
    /// speed field holds no known generation.
    pub const fn gen_info(&self) -> Option<u32> {
        let (Some(max), Some(cur)) = (self.gpu_max_speed(), self.current_speed()) else {
            return None;
        };
        let max = max as u32 - 1;
        let cur = cur as u32 - 1;
        Some((max << 12) | (cur << 16) | (max << 20))
    }

    /// The answer of one `NV2080_CTRL_BUS_INFO` index from these words, as RM's
    /// `kbifControlGetPCIEInfo` builds it for a single-GPU board with no bridge chip: the GPU
    /// words for GPU/UPSTREAM/BOARD, the root port's for ROOT/DOWNSTREAM, 0 for the
    /// UPSTREAM/BOARD gen info (RM fills those only behind a board switch or under GSP).
    /// None for every other index, and for GEN_INFO when the speed fields are not known.
    pub const fn bus_info(&self, index: u32) -> Option<u32> {
        use bus_info_index as i;
        match index {
            i::PCIE_GPU_LINK_CAPS | i::PCIE_UPSTREAM_LINK_CAPS | i::PCIE_BOARD_LINK_CAPS => {
                Some(self.gpu_link_cap)
            }
            i::PCIE_ROOT_LINK_CAPS | i::PCIE_DOWNSTREAM_LINK_CAPS => Some(self.root_link_cap),
            i::PCIE_GPU_LINK_CTRL_STATUS
            | i::PCIE_UPSTREAM_LINK_CTRL_STATUS
            | i::PCIE_BOARD_LINK_CTRL_STATUS => Some(self.gpu_link_ctrl_status),
            i::PCIE_ROOT_LINK_CTRL_STATUS | i::PCIE_DOWNSTREAM_LINK_CTRL_STATUS => {
                Some(self.root_link_ctrl_status)
            }
            i::PCIE_GEN_INFO => self.gen_info(),
            i::PCIE_UPSTREAM_GEN_INFO | i::PCIE_BOARD_GEN_INFO => Some(0),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transfer_rates_preserve_gen1_precision_and_whole_gts() {
        for (speed, mt_s, gt_s) in [
            (PcieSpeed::Gen1, 2_500, 2),
            (PcieSpeed::Gen2, 5_000, 5),
            (PcieSpeed::Gen3, 8_000, 8),
            (PcieSpeed::Gen4, 16_000, 16),
            (PcieSpeed::Gen5, 32_000, 32),
        ] {
            assert_eq!(speed.mega_transfers_per_second(), mt_s);
            assert_eq!(speed.gts(), gt_s);
        }
    }

    struct MockBifRegs {
        lcs: u32,
        lcs2: u32,
    }

    impl RegisterIo for MockBifRegs {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            match offset {
                NV_XVE_LINK_CONTROL_STATUS => Ok(self.lcs),
                NV_XVE_LINK_CONTROL_STATUS_2 => Ok(self.lcs2),
                _ => Ok(0),
            }
        }
        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            match offset {
                NV_XVE_LINK_CONTROL_STATUS => self.lcs = value,
                NV_XVE_LINK_CONTROL_STATUS_2 => self.lcs2 = value,
                _ => {}
            }
            Ok(())
        }
    }

    struct FaultBifRegs {
        inner: MockBifRegs,
        fail_at: usize,
        calls: usize,
        rollback_writes: usize,
        fail_rollback: bool,
    }

    impl FaultBifRegs {
        fn new(fail_at: usize) -> Self {
            Self {
                inner: MockBifRegs {
                    lcs: (16 << 20) | (1 << 16),
                    lcs2: 0xa1,
                },
                fail_at,
                calls: 0,
                rollback_writes: 0,
                fail_rollback: false,
            }
        }
        fn check(&mut self) -> Result<(), NvStatus> {
            self.calls += 1;
            if self.calls == self.fail_at {
                Err(NvStatus(0x56))
            } else {
                Ok(())
            }
        }
    }

    impl RegisterIo for FaultBifRegs {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            self.check()?;
            self.inner.read32(offset)
        }
        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            self.check()?;
            if offset == NV_XVE_LINK_CONTROL_STATUS_2 && value == 0xa1 {
                self.rollback_writes += 1;
                if self.fail_rollback {
                    return Err(NvStatus(0x1f));
                }
            }
            self.inner.write32(offset, value)
        }
    }

    #[test]
    fn retrain_restores_endpoint_target_after_register_errors() {
        let bif = PcieBifState::new(PcieSpeed::Gen3);
        // LCS read, retrain write, first poll read, final status read.
        for fail_at in 4..=7 {
            let mut regs = FaultBifRegs::new(fail_at);
            assert_eq!(
                bif.force_link_speed_with_retrain(
                    &mut regs,
                    PcieSpeed::Gen3,
                    PcieSpeed::Gen3,
                    |_| {},
                ),
                Err(NvStatus(0x56)),
            );
            assert_eq!(regs.inner.lcs2, 0xa1, "failure at operation {fail_at}");
            assert_eq!(regs.rollback_writes, 1);
        }
    }

    #[test]
    fn retrain_preserves_original_error_if_rollback_also_fails() {
        let bif = PcieBifState::new(PcieSpeed::Gen3);
        let mut regs = FaultBifRegs::new(6);
        regs.fail_rollback = true;
        assert_eq!(
            bif.force_link_speed_with_retrain(&mut regs, PcieSpeed::Gen3, PcieSpeed::Gen3, |_| {},),
            Err(NvStatus(0x56)),
        );
        assert_eq!(regs.rollback_writes, 1);
    }

    #[test]
    fn retrain_does_not_rollback_before_target_write_succeeds() {
        let bif = PcieBifState::new(PcieSpeed::Gen3);
        for fail_at in 1..=3 {
            let mut regs = FaultBifRegs::new(fail_at);
            assert_eq!(
                bif.force_link_speed_with_retrain(
                    &mut regs,
                    PcieSpeed::Gen3,
                    PcieSpeed::Gen3,
                    |_| {},
                ),
                Err(NvStatus(0x56)),
            );
            assert_eq!(regs.inner.lcs2, 0xa1);
            assert_eq!(regs.rollback_writes, 0);
        }
    }

    #[test]
    fn retrain_register_failure_restores_endpoint_and_bridge_targets() {
        let mut regs = FaultBifRegs::new(7);
        let mut bridge_tls = 1u32;
        let res = apply_pcie_gen_override_with_upstream(
            3,
            PcieSpeed::Gen3,
            3,
            || 1,
            |v| {
                bridge_tls = v;
                0
            },
            &mut regs,
            |_| {},
        );
        assert_eq!(res, None);
        assert_eq!(bridge_tls, 1);
        assert_eq!(regs.inner.lcs2, 0xa1);
        assert_eq!(regs.rollback_writes, 1);
    }

    #[test]
    fn bif_reads_gen3_x16_switches_speed_and_applies_aspm_war() {
        let mut regs = MockBifRegs {
            lcs: (16 << 20) | (3 << 16), // Gen3 x16
            lcs2: 3,
        };
        let mut bif = PcieBifState::new(PcieSpeed::Gen3);
        let st = bif.read_link_status(&mut regs).unwrap();
        assert_eq!(st.speed, PcieSpeed::Gen3);
        assert_eq!(st.width, 16);

        assert_eq!(
            bif.set_target_speed(&mut regs, PcieSpeed::Gen4),
            Err(NvStatus(0x1f))
        );
        bif.set_target_speed(&mut regs, PcieSpeed::Gen1).unwrap();
        assert_eq!(regs.lcs2 & 0xf, 1);
        assert_ne!(regs.lcs & LINK_CTRL_RETRAIN_BIT, 0);

        bif.aspm_l1_war_3729821 = true;
        let eff = bif.configure_aspm(&mut regs, AspmMode::L0sL1).unwrap();
        assert_eq!(eff, AspmMode::L0s); // L1 masked by WAR 3729821
    }

    #[test]
    fn force_link_speed_upgrades_gen1_to_gen2_and_rolls_back_on_timeout() {
        let mut regs = MockBifRegs {
            lcs: (16 << 20) | (1 << 16), // Gen1 x16
            lcs2: 1,
        };
        let bif = PcieBifState::new(PcieSpeed::Gen3);
        let (before, _after) = bif
            .force_link_speed_with_retrain(&mut regs, PcieSpeed::Gen2, PcieSpeed::Gen2, |_| {})
            .unwrap();
        assert_eq!(before, PcieSpeed::Gen1);
        assert_eq!(regs.lcs2 & 0xf, 2);

        // Stuck LINK_STATUS_TRAINING_BIT must time out and roll back lcs2.
        let mut stuck = MockBifRegs {
            lcs: LINK_STATUS_TRAINING_BIT | (1 << 16),
            lcs2: 1,
        };
        assert_eq!(
            bif.force_link_speed_with_retrain(&mut stuck, PcieSpeed::Gen3, PcieSpeed::Gen3, |_| {}),
            Err(NvStatus(0x65))
        );
        assert_eq!(stuck.lcs2 & 0xf, 1);
    }

    #[test]
    fn upstream_cap_clamps_target_and_per_bdf_map_overrides_global() {
        // Upstream root port advertising Gen2 clamps a Gen4 request safely to Gen2 (#168).
        let upstream = resolve_upstream_max_speed(2, PcieSpeed::Gen4);
        assert_eq!(upstream, PcieSpeed::Gen2);
        assert_eq!(
            resolve_upstream_max_speed(0, PcieSpeed::Gen3),
            PcieSpeed::Gen3
        );
        assert_eq!(
            resolve_upstream_max_speed(99, PcieSpeed::Gen3),
            PcieSpeed::Gen3
        );

        let mut regs = MockBifRegs {
            lcs: (4 << 20) | (1 << 16), // Gen1 x4 mining card
            lcs2: 1,
        };
        let bif = PcieBifState::new(PcieSpeed::Gen4);
        let (before, _) = bif
            .force_link_speed_with_retrain(&mut regs, PcieSpeed::Gen4, upstream, |_| {})
            .unwrap();
        assert_eq!(before, PcieSpeed::Gen1);
        assert_eq!(regs.lcs2 & 0xf, 2);

        // Per-BDF force_pcie_gen_map overrides global setting, including explicit '=0' opt-out.
        let map = b"0000:01:00.0=2, 02:00.0=0, 0001:81:00.0=3";
        assert_eq!(effective_pcie_gen_for_bdf(3, map, 0, 0x01, 0, 0), 2);
        assert_eq!(effective_pcie_gen_for_bdf(3, map, 0, 0x02, 0, 0), 0);
        assert_eq!(effective_pcie_gen_for_bdf(0, map, 1, 0x81, 0, 0), 3);
        assert_eq!(effective_pcie_gen_for_bdf(2, map, 0, 0x03, 0, 0), 2);
    }

    #[test]
    fn override_rejects_u32_overflow_and_restores_upstream_tls_on_retrain_timeout() {
        // Out-of-range u32 (258 -> 2 if truncated to u8) must be rejected without touching regs.
        let mut regs = MockBifRegs {
            lcs: (16 << 20) | (1 << 16),
            lcs2: 1,
        };
        let mut upstream_tls = 1u32;
        let mut writes = 0u32;
        let init_tls = upstream_tls;
        let res = apply_pcie_gen_override_with_upstream(
            258,
            PcieSpeed::Gen3,
            3,
            || init_tls,
            |v| {
                upstream_tls = v;
                writes += 1;
                0
            },
            &mut regs,
            |_| {},
        );
        assert_eq!(res, None);
        assert_eq!(writes, 0);
        assert_eq!(upstream_tls, 1);
        assert_eq!(regs.lcs2, 1);

        // Link already running faster than effective target (e.g. Gen5 with Gen4 device_max)
        // must not lower the upstream bridge target speed.
        let mut gen5_regs = MockBifRegs {
            lcs: (16 << 20) | (5 << 16), // Gen5 x16
            lcs2: 5,
        };
        let mut gen5_upstream_tls = 5u32;
        let mut gen5_writes = 0u32;
        let gen5_res = apply_pcie_gen_override_with_upstream(
            5,
            PcieSpeed::Gen4,
            5,
            || 5,
            |v| {
                gen5_upstream_tls = v;
                gen5_writes += 1;
                0
            },
            &mut gen5_regs,
            |_| {},
        );
        assert_eq!(
            gen5_res,
            Some((PcieSpeed::Gen5, PcieSpeed::Gen4, PcieSpeed::Gen5))
        );
        assert_eq!(gen5_writes, 0);
        assert_eq!(gen5_upstream_tls, 5);
        assert_eq!(gen5_regs.lcs2, 5);

        // Timed-out retrain must roll back both GPU lcs2 and upstream bridge TLS to Gen1.
        let mut stuck = MockBifRegs {
            lcs: LINK_STATUS_TRAINING_BIT | (1 << 16),
            lcs2: 1,
        };
        let mut bridge_tls = 1u32;
        let init_bridge = bridge_tls;
        let res = apply_pcie_gen_override_with_upstream(
            3,
            PcieSpeed::Gen3,
            3,
            || init_bridge,
            |v| {
                bridge_tls = v;
                0
            },
            &mut stuck,
            |_| {},
        );
        assert_eq!(res, None);
        assert_eq!(stuck.lcs2 & 0xf, 1);
        assert_eq!(bridge_tls, 1);

        // Successful retrain retains the new upstream bridge TLS.
        let mut ok_regs = MockBifRegs {
            lcs: (16 << 20) | (1 << 16),
            lcs2: 1,
        };
        let mut ok_bridge_tls = 1u32;
        let init_ok_bridge = ok_bridge_tls;
        let res = apply_pcie_gen_override_with_upstream(
            3,
            PcieSpeed::Gen3,
            3,
            || init_ok_bridge,
            |v| {
                ok_bridge_tls = v;
                0
            },
            &mut ok_regs,
            |_| {},
        );
        assert!(res.is_some());
        assert_eq!(ok_bridge_tls, 3);
        assert_eq!(ok_regs.lcs2 & 0xf, 3);
    }

    #[test]
    fn transition_checks_training_bit_and_skips_rollback_strobe_on_restore_error() {
        let bif = PcieBifState::new(PcieSpeed::Gen3);
        // 1. Even when speed transiently reports Gen3, active training must fail closed
        //    on timeout and preserve `Some(Gen3)` as the recorded baseline.
        let mut training_stuck = MockBifRegs {
            lcs: LINK_STATUS_TRAINING_BIT | (3 << 16),
            lcs2: 3,
        };
        let res = bif.transition_link_speed_with_retrain_tracked(
            &mut training_stuck,
            PcieSpeed::Gen3,
            PcieSpeed::Gen3,
            |_| {},
        );
        assert_eq!(res, Err((NvStatus(0x65), Some(PcieSpeed::Gen3))));

        // 2. If LCS2 restore write fails during rollback, do NOT issue a second retrain strobe.
        struct RestoreFailRegs {
            lcs: u32,
            lcs2: u32,
            lcs2_writes: u32,
            retrain_strobes: u32,
            post_strobe_lcs_reads: u32,
        }
        impl RegisterIo for RestoreFailRegs {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                match offset {
                    NV_XVE_LINK_CONTROL_STATUS => {
                        if self.retrain_strobes > 0 {
                            self.post_strobe_lcs_reads += 1;
                            if self.post_strobe_lcs_reads == 1 {
                                return Err(NvStatus(0x20));
                            }
                        }
                        Ok(self.lcs)
                    }
                    NV_XVE_LINK_CONTROL_STATUS_2 => Ok(self.lcs2),
                    _ => Ok(0),
                }
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                match offset {
                    NV_XVE_LINK_CONTROL_STATUS_2 => {
                        self.lcs2_writes += 1;
                        if self.lcs2_writes >= 2 {
                            return Err(NvStatus(0x20));
                        }
                        self.lcs2 = value;
                        Ok(())
                    }
                    NV_XVE_LINK_CONTROL_STATUS => {
                        if (value & LINK_CTRL_RETRAIN_BIT) != 0 {
                            self.retrain_strobes += 1;
                        }
                        Ok(())
                    }
                    _ => Ok(()),
                }
            }
        }
        let mut rf = RestoreFailRegs {
            lcs: 3 << 16,
            lcs2: 3,
            lcs2_writes: 0,
            retrain_strobes: 0,
            post_strobe_lcs_reads: 0,
        };
        let err = bif.transition_link_speed_with_retrain_tracked(
            &mut rf,
            PcieSpeed::Gen1,
            PcieSpeed::Gen3,
            |_| {},
        );
        assert_eq!(err, Err((NvStatus(0x20), Some(PcieSpeed::Gen3))));
        assert_eq!(rf.lcs2_writes, 2);
        assert_eq!(rf.retrain_strobes, 1);
    }

    /// Card 0a's case: a Gen3 x16 GPU trained at Gen3 x4 in a slot wired x4, under a Gen3 x4
    /// root port. The words are the standard PCIe layout, not values of one card.
    fn x4_words() -> PcieLinkWords {
        PcieLinkWords {
            gpu_link_cap: (3 << 10) | (16 << 4) | 3,
            gpu_link_ctrl_status: (0x1043 << 16) | 0x0040,
            root_link_cap: 0x0100_0000 | (4 << 4) | 3,
            root_link_ctrl_status: (0x3043 << 16) | 0x0040,
        }
    }

    #[test]
    fn gp100_link_words_decode_width_speed_and_gen_info() {
        let w = x4_words();
        assert_eq!(w.gpu_max_speed(), Some(PcieSpeed::Gen3));
        assert_eq!(w.current_speed(), Some(PcieSpeed::Gen3));
        assert_eq!(w.current_width(), 4);
        // Same encoding as the Gen3/Gen3/Gen3 constant other chips answer.
        assert_eq!(w.gen_info(), Some(0x0022_2000));
        let gen1 = PcieLinkWords {
            gpu_link_ctrl_status: (0x1041 << 16) | 0x0040,
            ..w
        };
        assert_eq!(gen1.gen_info(), Some(0x0020_2000));
        let unknown = PcieLinkWords {
            gpu_link_ctrl_status: 0,
            ..w
        };
        assert_eq!(unknown.gen_info(), None);
    }

    #[test]
    fn gp100_link_words_answer_bus_info_indices() {
        use bus_info_index as i;
        let w = x4_words();
        for idx in [
            i::PCIE_GPU_LINK_CAPS,
            i::PCIE_UPSTREAM_LINK_CAPS,
            i::PCIE_BOARD_LINK_CAPS,
        ] {
            assert_eq!(w.bus_info(idx), Some(w.gpu_link_cap), "{idx:#x}");
        }
        for idx in [i::PCIE_ROOT_LINK_CAPS, i::PCIE_DOWNSTREAM_LINK_CAPS] {
            assert_eq!(w.bus_info(idx), Some(w.root_link_cap), "{idx:#x}");
        }
        for idx in [
            i::PCIE_GPU_LINK_CTRL_STATUS,
            i::PCIE_UPSTREAM_LINK_CTRL_STATUS,
            i::PCIE_BOARD_LINK_CTRL_STATUS,
        ] {
            assert_eq!(w.bus_info(idx), Some(w.gpu_link_ctrl_status), "{idx:#x}");
        }
        for idx in [
            i::PCIE_ROOT_LINK_CTRL_STATUS,
            i::PCIE_DOWNSTREAM_LINK_CTRL_STATUS,
        ] {
            assert_eq!(w.bus_info(idx), Some(w.root_link_ctrl_status), "{idx:#x}");
        }
        assert_eq!(w.bus_info(i::PCIE_GEN_INFO), Some(0x0022_2000));
        assert_eq!(w.bus_info(i::PCIE_UPSTREAM_GEN_INFO), Some(0));
        assert_eq!(w.bus_info(i::PCIE_BOARD_GEN_INFO), Some(0));
        // RM's decode of the answers: width 25:20 of CTRL_STATUS, max speed 3:0 of LINK_CAP.
        assert_eq!(
            (w.bus_info(i::PCIE_GPU_LINK_CTRL_STATUS).unwrap() >> 20) & 0x3f,
            4
        );
        assert_eq!((w.bus_info(i::PCIE_GPU_LINK_CAPS).unwrap() >> 4) & 0x3f, 16);
        assert_eq!(w.bus_info(i::PCIE_ROOT_LINK_CAPS).unwrap() & 0xf, 3);
        assert_eq!(w.bus_info(0x00), None);
        assert_eq!(w.bus_info(0x0f), None);
    }

    #[test]
    fn legacy_bif_max_speed_and_transition_match_pascal_rea() {
        struct LegacyBifMock {
            r2241c: u32,
            r8807c: u32,
            r88080: u32,
            lcs: u32,
            lcs2: u32,
            r88150: u32,
            r8841c: u32,
            r88484: u32,
            r88610: u32,
            r88708: u32,
            r8b8c0: u32,
            r8b940: u32,
            r8b980: u32,
            cfg0: u32,
            cya0: u32,
            cya1: u32,
            r8c384: u32,
            r137450: u32,
            promote_on_trigger: Option<u32>,
            keep_cfg0_busy: bool,
            fail_read_offset: Option<u32>,
            fail_write_offset: Option<(u32, u32)>, // (offset, succeed_count_before_fail)
            write_counts: [u32; 2],                // [0x8b8c0, 0x88088]
            triggers: u32,
            saw_dl_mgr_safe_mode: bool,
        }
        impl LegacyBifMock {
            fn pascal_p4_gen1() -> Self {
                Self {
                    r2241c: 0,
                    r8807c: 0x012c_8de1, // PCI_EXP_DEVCAP with ExtTagSupported (bit 5)
                    r88080: 0x0010_2000,
                    lcs: (16 << 20) | (1 << 16) | 0x3, // Gen1 x16, ASPM L0s+L1
                    lcs2: 1,
                    r88150: 0,
                    r8841c: 0x4000_2000,
                    r88484: 0,
                    r88610: 0x0000_1001, // Gen2 + Gen3 HW fuses
                    r88708: 0,
                    r8b8c0: 0x10,
                    r8b940: 0,
                    r8b980: 0x00ff_0000,
                    cfg0: 0x0008_5800,
                    cya0: 0x0003_0036,
                    cya1: 0x00f8_0005,
                    r8c384: 0,
                    r137450: 0x8000_032a,
                    promote_on_trigger: Some(3),
                    keep_cfg0_busy: false,
                    fail_read_offset: None,
                    fail_write_offset: None,
                    write_counts: [0; 2],
                    triggers: 0,
                    saw_dl_mgr_safe_mode: false,
                }
            }
        }
        impl RegisterIo for LegacyBifMock {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                if self.fail_read_offset == Some(offset) {
                    return Err(NvStatus(0x56));
                }
                Ok(match offset {
                    NV_THERM_PCIE_GEN_CTRL => self.r2241c,
                    NV_XVE_DEVICE_CAPABILITY => self.r8807c,
                    NV_XVE_DEVICE_CONTROL_STATUS => self.r88080,
                    NV_XVE_LINK_CONTROL_STATUS => self.lcs,
                    NV_XVE_LINK_CONTROL_STATUS_2 => self.lcs2,
                    NV_XVE_PRIV_XV_0 => self.r88150,
                    NV_XVE_PRIV_MISC_1 => self.r8841c,
                    NV_XVE_PRIV_MISC_2 => self.r88484,
                    NV_XVE_PRIV_XV_BLKCG2_PCIE => self.r88610,
                    NV_XVE_PRIV_XV_708 => self.r88708,
                    NV_XP_DL_MGR_0 => self.r8b8c0,
                    NV_XP_CYA_8B940 => self.r8b940,
                    NV_XP_CYA_8B980 => self.r8b980,
                    NV_XP_PL_LINK_CONFIG_0 => self.cfg0,
                    NV_XP_PL_CYA_0 => self.cya0,
                    NV_XP_PL_CYA_1 => self.cya1,
                    NV_XP_CYA_8C384 => self.r8c384,
                    NV_XP_PEX_PLL_CTL => self.r137450,
                    _ => 0,
                })
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                if let Some((fail_off, allow)) = self.fail_write_offset {
                    if fail_off == offset {
                        let idx = match offset {
                            NV_XP_DL_MGR_0 => Some(0),
                            NV_XVE_LINK_CONTROL_STATUS => Some(1),
                            _ => None,
                        };
                        if let Some(i) = idx {
                            if self.write_counts[i] >= allow {
                                return Err(NvStatus(0x56));
                            }
                            self.write_counts[i] += 1;
                        } else if allow == 0 {
                            return Err(NvStatus(0x56));
                        }
                    }
                }
                match offset {
                    NV_THERM_PCIE_GEN_CTRL => self.r2241c = value,
                    NV_XVE_DEVICE_CONTROL_STATUS => self.r88080 = value,
                    NV_XVE_LINK_CONTROL_STATUS => self.lcs = value,
                    NV_XVE_LINK_CONTROL_STATUS_2 => self.lcs2 = value,
                    NV_XVE_PRIV_XV_0 => self.r88150 = value,
                    NV_XVE_PRIV_MISC_1 => self.r8841c = value,
                    NV_XVE_PRIV_MISC_2 => self.r88484 = value,
                    NV_XVE_PRIV_XV_708 => self.r88708 = value,
                    NV_XP_DL_MGR_0 => {
                        if value == 0x14 {
                            self.saw_dl_mgr_safe_mode = true;
                        }
                        self.r8b8c0 = value;
                    }
                    NV_XP_CYA_8B940 => self.r8b940 = value,
                    NV_XP_CYA_8B980 => self.r8b980 = value,
                    NV_XP_PL_LINK_CONFIG_0 => {
                        if (value & 1) != 0 {
                            self.triggers += 1;
                            if self.keep_cfg0_busy {
                                self.cfg0 = value;
                            } else {
                                self.cfg0 = value & !0x1f;
                                if let Some(sp) = self.promote_on_trigger {
                                    self.lcs = (self.lcs & !(0xf << 16)) | ((sp & 0xf) << 16);
                                }
                            }
                        } else {
                            self.cfg0 = value;
                        }
                    }
                    NV_XP_PL_CYA_0 => self.cya0 = value,
                    NV_XP_PL_CYA_1 => self.cya1 = value,
                    NV_XP_CYA_8C384 => self.r8c384 = value,
                    NV_XP_PEX_PLL_CTL => self.r137450 = value,
                    _ => {}
                }
                Ok(())
            }
        }

        // 1. Cap resolution: P4 on Gen4 root port -> Gen3; Gen2 slot -> Gen2; mining card -> Gen1.
        let mut p4 = LegacyBifMock::pascal_p4_gen1();
        assert_eq!(
            resolve_legacy_bif_max_speed(&mut p4, 4),
            Ok(PcieSpeed::Gen3)
        );
        assert_eq!(
            resolve_legacy_bif_max_speed(&mut p4, 2),
            Ok(PcieSpeed::Gen2)
        );
        p4.cya0 = 0x0021_0000;
        assert_eq!(
            resolve_legacy_bif_max_speed(&mut p4, 4),
            Ok(PcieSpeed::Gen2)
        );
        p4.cya0 = 0x0031_0000;
        p4.r88610 = 0; // Gen1-only mining card fuse
        assert_eq!(
            resolve_legacy_bif_max_speed(&mut p4, 4),
            Ok(PcieSpeed::Gen1)
        );
        assert_eq!(
            apply_legacy_bif_link_speed_with_upstream(4, || 4, |_| 0, &mut p4, |_| {}),
            Ok(None)
        );

        // Explicit per-BDF 0 opt-out keeps the device untouched even when global force_pcie_gen >= 2.
        assert_eq!(
            resolve_pcie_gen_action_for_bdf(0, b"", 0, 1, 0, 0),
            LegacyPcieGenAction::AutoLegacyBif
        );
        assert_eq!(
            resolve_pcie_gen_action_for_bdf(3, b"0000:01:00.0=0", 0, 1, 0, 0),
            LegacyPcieGenAction::Untouched
        );
        assert_eq!(
            resolve_pcie_gen_action_for_bdf(0, b"0000:01:00.0=0", 0, 1, 0, 0),
            LegacyPcieGenAction::Untouched
        );
        assert_eq!(
            resolve_pcie_gen_action_for_bdf(3, b"0000:02:00.0=0", 0, 1, 0, 0),
            LegacyPcieGenAction::OptInOverride(3)
        );
        assert_eq!(
            resolve_pcie_gen_action_for_bdf(1, b"", 0, 1, 0, 0),
            LegacyPcieGenAction::Untouched
        );

        // 2. Full Pascal Gen1 -> Gen3 transition matches _nv017283rm + _nv017102rm bitfields,
        //    leaves upstream Gen4 TLS untouched, triggers 0x8c040, and restores ASPM & 0x8b8c0.
        let mut p4 = LegacyBifMock::pascal_p4_gen1();
        let mut upstream_tls = 4u32;
        let init_upstream = upstream_tls;
        let mut upstream_writes = 0u32;
        let res = apply_legacy_bif_link_speed_with_upstream(
            4,
            || init_upstream,
            |v| {
                upstream_tls = v;
                upstream_writes += 1;
                0
            },
            &mut p4,
            |_| {},
        );
        assert_eq!(
            res,
            Ok(Some((PcieSpeed::Gen1, PcieSpeed::Gen3, PcieSpeed::Gen3)))
        );
        assert_eq!(upstream_writes, 0);
        assert_eq!(p4.triggers, 1);
        assert_eq!(p4.r2241c & 0x81, 0x81);
        assert_eq!(p4.r8841c & 0x4000_2000, 0);
        assert_eq!(p4.lcs2 & 0xf, 3);
        assert_eq!(p4.cya0 & 0x000f_0000, 0x0003_0000);
        assert_eq!(p4.cya1 & 0x00f8_2005, 0x2000);
        assert_eq!(p4.r8b940 & 0x1f, 0x2);
        assert_eq!(p4.r8c384 & 0xc000_0004, 0xc000_0004);
        assert_eq!(p4.r88708 & 0x1, 0x1);
        assert_eq!(p4.r88484, 0x11b);
        assert_eq!(p4.r88080 & 0x100, 0x100);
        assert_eq!(p4.r8b980 & 0x00ff_0000, 0);
        assert_eq!(p4.r88150 & 0x180, 0x180);
        assert_eq!(p4.r137450 & 0x800f_ffff, 3);
        assert_eq!((p4.cfg0 >> 18) & 0x3, 0); // Pascal Gen3 rate encoding = 0x00000
        assert_eq!((p4.cfg0 >> 20) & 0x7, 0); // x16 width = 0
        assert_eq!(p4.r8b8c0, 0x10);
        // 2b. A link still training must time out instead of accepting a transient Gen3 baseline.
        let mut training = LegacyBifMock::pascal_p4_gen1();
        training.lcs = LINK_STATUS_TRAINING_BIT | (3 << 16);
        assert_eq!(
            apply_legacy_bif_link_speed_with_upstream(4, || 4, |_| 0, &mut training, |_| {}),
            Err(NvStatus(0x65))
        );
        assert_eq!(p4.lcs & LINK_CTRL_ASPM_MASK, 0x3);
        assert!(p4.saw_dl_mgr_safe_mode);

        // 3. Gen2 slot with x8 lanes + Gen1 upstream TLS raises bridge to Gen2 and trains 0x880a8=2,
        //    0x8c040 rate=1 (0x40000) & width=x8 (0x400000).
        let mut gen2_x8 = LegacyBifMock {
            lcs: (8 << 20) | (1 << 16),
            ..LegacyBifMock::pascal_p4_gen1()
        };
        gen2_x8.promote_on_trigger = Some(2);
        let mut gen2_tls = 1u32;
        let init_gen2_tls = gen2_tls;
        let res2 = apply_legacy_bif_link_speed_with_upstream(
            2,
            || init_gen2_tls,
            |v| {
                gen2_tls = v;
                0
            },
            &mut gen2_x8,
            |_| {},
        );
        assert_eq!(
            res2,
            Ok(Some((PcieSpeed::Gen1, PcieSpeed::Gen2, PcieSpeed::Gen2)))
        );
        assert_eq!(gen2_tls, 2);
        assert_eq!(gen2_x8.r8841c & 0xc000_2000, 0xc000_0000);
        assert_eq!(gen2_x8.cya1 & 0x00f8_2005, 0x2000);
        assert_eq!(gen2_x8.cfg0, 0x0044_5800);

        // 4. Failed link change restores prerequisites, PLL, LCS2, upstream bridge TLS, ASPM, and 0x8b8c0.
        let mut fail = LegacyBifMock::pascal_p4_gen1();
        fail.promote_on_trigger = None;
        let mut fail_tls = 1u32;
        let init_fail_tls = fail_tls;
        let res_fail = apply_legacy_bif_link_speed_with_upstream(
            3,
            || init_fail_tls,
            |v| {
                fail_tls = v;
                0
            },
            &mut fail,
            |_| {},
        );
        assert_eq!(res_fail, Err(NvStatus(0xffff)));
        assert_eq!(fail.triggers, 11);
        assert_eq!(fail_tls, 1);
        assert_eq!(fail.lcs2 & 0xf, 1);
        assert_eq!((fail.cfg0 >> 18) & 0x3, 2); // reverted to Gen1 (0x80000)
        assert_eq!(fail.r137450, 0x8000_032a);
        assert_eq!(fail.r2241c, 0);
        assert_eq!(fail.r88484, 0);
        assert_eq!(fail.r8b8c0, 0x10);
        assert_eq!(fail.lcs & LINK_CTRL_ASPM_MASK, 0x3);

        // 5. Polling timeout (keep_cfg0_busy) still restores XP rate, PLL, prerequisites, and ASPM.
        let mut busy = LegacyBifMock::pascal_p4_gen1();
        busy.keep_cfg0_busy = true;
        let mut busy_tls = 1u32;
        let init_busy_tls = busy_tls;
        let res_busy = apply_legacy_bif_link_speed_with_upstream(
            3,
            || init_busy_tls,
            |v| {
                busy_tls = v;
                0
            },
            &mut busy,
            |_| {},
        );
        assert_eq!(res_busy, Err(NvStatus(0x65)));
        assert_eq!(busy.triggers, 1);
        assert_eq!(busy_tls, 1);
        assert_eq!((busy.cfg0 >> 18) & 0x3, 2);
        assert_eq!(busy.cfg0 & 0xf, 0);
        assert_eq!(busy.r137450, 0x8000_032a);
        assert_eq!(busy.r8b8c0, 0x10);
        assert_eq!(busy.lcs & LINK_CTRL_ASPM_MASK, 0x3);

        // 6. Prerequisite write failure aborts even when before == target and rolls back prior writes.
        let mut prereq_fail = LegacyBifMock::pascal_p4_gen1();
        prereq_fail.lcs = (16 << 20) | (3 << 16) | 0x3;
        prereq_fail.lcs2 = 3;
        prereq_fail.fail_write_offset = Some((NV_XVE_PRIV_MISC_2, 0));
        let res_prereq =
            apply_legacy_bif_link_speed_with_upstream(4, || 4, |_| 0, &mut prereq_fail, |_| {});
        assert_eq!(res_prereq, Err(NvStatus(0x56)));
        assert_eq!(prereq_fail.r2241c, 0);
        assert_eq!(prereq_fail.r8841c, 0x4000_2000);
        assert_eq!(prereq_fail.r88484, 0);
        assert_eq!(prereq_fail.r8b940, 0);

        // 7. Read failure on 0x8b8c0 happens before ASPM is disabled, leaving ASPM intact.
        let mut dl_read_fail = LegacyBifMock::pascal_p4_gen1();
        dl_read_fail.fail_read_offset = Some(NV_XP_DL_MGR_0);
        let res_dl =
            apply_legacy_bif_link_speed_with_upstream(4, || 4, |_| 0, &mut dl_read_fail, |_| {});
        assert_eq!(res_dl, Err(NvStatus(0x56)));
        assert_eq!(dl_read_fail.lcs & LINK_CTRL_ASPM_MASK, 0x3);
        assert_eq!(dl_read_fail.write_counts[1], 0);

        // 8. Cleanup failure restoring ASPM after successful link promotion propagates error.
        let mut aspm_restore_fail = LegacyBifMock::pascal_p4_gen1();
        aspm_restore_fail.fail_write_offset = Some((NV_XVE_LINK_CONTROL_STATUS, 1));
        let mut tls_after_ok = 1u32;
        let init_tls_after_ok = tls_after_ok;
        let res_aspm = apply_legacy_bif_link_speed_with_upstream(
            4,
            || init_tls_after_ok,
            |v| {
                tls_after_ok = v;
                0
            },
            &mut aspm_restore_fail,
            |_| {},
        );
        assert_eq!(res_aspm, Err(NvStatus(0x56)));
        assert_eq!(tls_after_ok, 3);
        assert_eq!(aspm_restore_fail.r8b8c0, 0x10);
    }
}
