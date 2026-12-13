//! DisplayPort AUX Channel, Hybrid Pad, I2C-over-AUX, PMGR GPIO HPD & DPCD helpers (`OBJDPAUX`).
//!
//! Register layout, bitfields, hybrid pad 2-step switching, and transaction sequences
//! follow `[BIN-580]` R580 `nv-kernel.o_binary` (`_nv026155rm`, `_nv026194rm`,
//! `_nv026273rm`, `_nv026290rm`, `_nv029950rm`, `_nv030127rm`).

use crate::gpu::bar0_poll::is_pri_fault_word;
use crate::gpu::chip_arch::ArchFamily;
use crate::gpu::nvdisp_instmem::read32_checked;
use crate::gpu::registers::RegisterIo;
use nv_rs_abi::NvStatus;

/// `NV_ERR_GPU_IS_LOST` (`0x0f`).
const NV_ERR_GPU_IS_LOST: NvStatus = NvStatus(0x0f);
/// `NV_ERR_INVALID_DATA` (`0x25`).
const NV_ERR_INVALID_DATA: NvStatus = NvStatus(0x25);
/// `NV_ERR_INVALID_STATE` (`0x40`).
const NV_ERR_INVALID_STATE: NvStatus = NvStatus(0x40);
/// `NV_ERR_TIMEOUT` (`0x65`).
const NV_ERR_TIMEOUT: NvStatus = NvStatus(0x65);

/// GV100 (Volta) `NV_PMGR_DP_AUX` port 0 base (`0xE4C0`, `0xE510`, `0xE560`, `0xE5B0`).
pub const GV100_DP_AUX_BASE: u32 = 0x0000_e4c0;
/// TU104+ (Turing/Ampere/Ada) `NV_PMGR_DP_AUX` port 0 base (`0xD930 + p * 0x50`).
pub const TU104_DP_AUX_BASE: u32 = 0x0000_d930;
/// Default `NV_PMGR_DP_AUX` port 0 base (Volta GV100 `[BIN-580]` `_nv026155rm`).
pub const NV_PMGR_DP_AUX_BASE: u32 = GV100_DP_AUX_BASE;
/// Per-port stride for `NV_PMGR_DP_AUX` (`0x50`, `port = 0..4`).
pub const NV_PMGR_DP_AUX_STRIDE: u32 = 0x50;
/// Maximum hardware DP AUX ports on GV100/TU104 (`0..4`).
pub const DP_AUX_MAX_PORTS: u8 = 4;

/// Relative register offsets inside one `NV_PMGR_DP_AUX(p)` bank (`[BIN-580]`).
pub const DP_AUX_DATA_OUT_0: u32 = 0x00;
pub const DP_AUX_DATA_IN_0: u32 = 0x10;
pub const DP_AUX_ADDR: u32 = 0x20;
pub const DP_AUX_CTRL: u32 = 0x24;
pub const DP_AUX_STAT: u32 = 0x28;
pub const DP_HPD_CONFIG: u32 = 0x34;
pub const DP_HPD_IRQ_CONFIG: u32 = 0x38;
pub const DP_AUX_CONFIG: u32 = 0x3c;
pub const DP_HYBRID_PADCTL: u32 = 0x40;
pub const DP_HYBRID_SPARE: u32 = 0x4c;

/// `NV_PMGR_DP_AUXCTL` (`+0x24`) bitfields (`[BIN-580]` `_nv026155rm`).
pub const DP_AUX_CTRL_CMDLEN_MASK: u32 = 0x0000_00ff;
pub const DP_AUX_CTRL_ADDRESS_ONLY: u32 = 1 << 8;
pub const DP_AUX_CTRL_CMD_SHIFT: u32 = 12;
pub const DP_AUX_CTRL_CMD_MASK: u32 = 0xf << DP_AUX_CTRL_CMD_SHIFT;
pub const DP_AUX_CTRL_CMD_I2CWR: u32 = 0 << DP_AUX_CTRL_CMD_SHIFT;
pub const DP_AUX_CTRL_CMD_I2CRD: u32 = 1 << DP_AUX_CTRL_CMD_SHIFT;
pub const DP_AUX_CTRL_CMD_I2CREQWSTAT: u32 = 2 << DP_AUX_CTRL_CMD_SHIFT;
pub const DP_AUX_CTRL_CMD_MOTWR: u32 = 4 << DP_AUX_CTRL_CMD_SHIFT;
pub const DP_AUX_CTRL_CMD_MOTRD: u32 = 5 << DP_AUX_CTRL_CMD_SHIFT;
pub const DP_AUX_CTRL_CMD_MOTREQWSTAT: u32 = 6 << DP_AUX_CTRL_CMD_SHIFT;
pub const DP_AUX_CTRL_CMD_AUXWR: u32 = 8 << DP_AUX_CTRL_CMD_SHIFT;
pub const DP_AUX_CTRL_CMD_AUXRD: u32 = 9 << DP_AUX_CTRL_CMD_SHIFT;
pub const DP_AUX_CTRL_TRANSACTREQ: u32 = 1 << 16;
pub const DP_AUX_CTRL_SEMA_REQ_SHIFT: u32 = 20;
pub const DP_AUX_CTRL_SEMA_GRANT_SHIFT: u32 = 24;
pub const DP_AUX_CTRL_RESET: u32 = 1 << 31;

/// Preserves semaphore and non-command fields in `DP_AUXCTL` while clearing
/// `CMDLEN`, `ADDRESS_ONLY`, `CMD`, `TRANSACTREQ`, and `RESET`.
const DP_AUX_CTRL_PRESERVE_MASK: u32 = 0x7ffe_0e00;

/// `NV_PMGR_DP_AUXSTAT` (`+0x28`) bitfields (`[BIN-580]` `_nv026155rm`).
pub const DP_AUX_STAT_REPLY_M_MASK: u32 = 0x0000_00ff;
pub const DP_AUX_STAT_TIMEOUT: u32 = 1 << 8;
pub const DP_AUX_STAT_RX_ERROR: u32 = 1 << 9;
pub const DP_AUX_STAT_SINKSTAT_ERROR: u32 = 1 << 10;
pub const DP_AUX_STAT_NO_STOP_ERROR: u32 = 1 << 11;
pub const DP_AUX_STAT_ERR_MASK: u32 = DP_AUX_STAT_TIMEOUT
    | DP_AUX_STAT_RX_ERROR
    | DP_AUX_STAT_SINKSTAT_ERROR
    | DP_AUX_STAT_NO_STOP_ERROR;
pub const DP_AUX_STAT_REPLY_SHIFT: u32 = 16;
pub const DP_AUX_STAT_REPLY_MASK: u32 = 0xf << DP_AUX_STAT_REPLY_SHIFT;
pub const DP_AUX_STAT_REPLY_ACK: u32 = 0x0;
pub const DP_AUX_STAT_REPLY_NACK: u32 = 0x1;
pub const DP_AUX_STAT_REPLY_DEFER: u32 = 0x2;
pub const DP_AUX_STAT_REPLY_I2CNACK: u32 = 0x4;
pub const DP_AUX_STAT_REPLY_I2CDEFER: u32 = 0x8;
pub const DP_AUX_STAT_AUXCTL_STATE_SHIFT: u32 = 20;
pub const DP_AUX_STAT_AUXCTL_STATE_MASK: u32 = 0xf << DP_AUX_STAT_AUXCTL_STATE_SHIFT;
pub const DP_AUX_STAT_HPD_STATUS: u32 = 1 << 28;

/// Default `DP_HPD_IRQ_CONFIG` (`+0x38`) minimum HPD IRQ pulse width (`0xFA` = 250 us, `_nv026290rm`).
pub const DP_HPD_IRQ_CONFIG_MIN_US_DEFAULT: u32 = 0x0000_00fa;
/// Default `DP_AUX_CONFIG` (`+0x3C`) hardware timeout (`0x0C80` = 3200 us).
pub const DP_AUX_CONFIG_TIMEOUT_US_DEFAULT: u32 = 0x0000_0c80;

/// `NV_PMGR_HYBRID_PADCTL` (`+0x40`) bitfields (`[BIN-580]` `_nv026273rm`).
pub const HYBRID_PADCTL_MODE_I2C: u32 = 1 << 0;
pub const HYBRID_PADCTL_AUX_INPUT_RCV: u32 = 1 << 1;
pub const HYBRID_PADCTL_I2C_SCL_INPUT_RCV: u32 = 1 << 14;
pub const HYBRID_PADCTL_I2C_SDA_INPUT_RCV: u32 = 1 << 15;
pub const HYBRID_PADCTL_I2C_INPUT_RCV_MASK: u32 =
    HYBRID_PADCTL_I2C_SCL_INPUT_RCV | HYBRID_PADCTL_I2C_SDA_INPUT_RCV;

/// `NV_PMGR_HYBRID_SPARE` (`+0x4C`) bitfields (`[BIN-580]` `_nv026194rm`).
pub const HYBRID_SPARE_PAD_PWR_POWERDOWN: u32 = 1 << 0;

/// Standard 7-bit I2C DDC addresses used for EDID / E-DDC over AUX.
pub const DDC_EDID_I2C_ADDR: u8 = 0x50;
pub const DDC_SEGMENT_I2C_ADDR: u8 = 0x30;
/// Length of one EDID / E-DDC block in bytes.
pub const EDID_BLOCK_LEN: usize = 128;

/// GV100 PMGR GPIO registers (`[BIN-580]` `_nv029950rm`, `_nv029988rm`, `_nv030127rm`).
pub const NV_PMGR_GPIO_OUTPUT_CNTL_TRIGGER: u32 = 0x0000_d604;
pub const NV_PMGR_GPIO_OUTPUT_CNTL_BASE: u32 = 0x0000_d610;
pub const NV_PMGR_GPIO_OUTPUT_CNTL_IO_INPUT: u32 = 1 << 18;
pub const NV_PMGR_GPIO_INPUT_CNTL_BASE: u32 = 0x0000_d73c;
pub const NV_PMGR_GPIO_INPUT_CNTL_PINNUM_MASK: u32 = 0x1f;
pub const NV_PMGR_GPIO_INPUT_CNTL_INV: u32 = 1 << 8;
pub const NV_PMGR_GPIO_MAX_PINS: u8 = 32;
pub const NV_PMGR_GPIO_MAX_FUNCS: u8 = 25;

/// Number of `TRANSACTREQ` completion polls (`400 * 10 us = 4 ms` per `_nv026155rm`).
const DP_AUX_POLL_LIMIT: u32 = 400;
/// Maximum `DEFER` / `I2CDEFER` retries (8 retries = 9 total attempts, 400 us between retries).
pub const DP_AUX_MAX_DEFER_RETRIES: u32 = 8;
/// Delay in microseconds between `DEFER` / `I2CDEFER` retries (`_nv026155rm`).
pub const DP_AUX_DEFER_DELAY_US: u32 = 400;

/// Selects the PMGR DP AUX BAR0 register bank base address by GPU generation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DpAuxArch {
    /// Volta GV100 (`0x0000_E4C0 + port * 0x50`, `port = 0..4`).
    Volta,
    /// Turing TU104+ (`0x0000_D930 + port * 0x50`, `port = 0..4`).
    TuringPlus,
}

impl DpAuxArch {
    /// Returns the port 0 BAR0 base address for this architecture.
    pub const fn base(self) -> u32 {
        match self {
            Self::Volta => GV100_DP_AUX_BASE,
            Self::TuringPlus => TU104_DP_AUX_BASE,
        }
    }

    /// Returns the BAR0 base address of AUX `port` (`0..4`), or `None` if out of range.
    pub const fn port_base(self, port: u8) -> Option<u32> {
        if port < DP_AUX_MAX_PORTS {
            Some(self.base() + (port as u32) * NV_PMGR_DP_AUX_STRIDE)
        } else {
            None
        }
    }

    /// Maps a GPU [`ArchFamily`] to its PMGR DP AUX register bank generation.
    pub const fn from_family(family: ArchFamily) -> Self {
        match family {
            ArchFamily::Maxwell1
            | ArchFamily::Maxwell2
            | ArchFamily::Pascal
            | ArchFamily::Volta => Self::Volta,
            ArchFamily::Turing
            | ArchFamily::Ampere
            | ArchFamily::Hopper
            | ArchFamily::Ada
            | ArchFamily::Blackwell1
            | ArchFamily::Blackwell2
            | ArchFamily::Rubin => Self::TuringPlus,
        }
    }
}

/// Electrical operating mode for a PMGR DP/I2C hybrid pad (`NV_PMGR_HYBRID_PADCTL`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HybridPadMode {
    /// DisplayPort AUX differential signaling (`MODE = 0`, `AUX_INPUT_RCV = 1`).
    Aux,
    /// Legacy DDC I2C open-drain signaling (`MODE = 1`, `I2C_SCL/SDA_INPUT_RCV = 1`).
    I2c,
}

/// Extracts `DP_AUXSTAT.REPLYTYPE` (`[19:16]`).
#[inline]
pub const fn dp_aux_stat_reply_type(stat: u32) -> u32 {
    (stat & DP_AUX_STAT_REPLY_MASK) >> DP_AUX_STAT_REPLY_SHIFT
}

/// Extracts `DP_AUXSTAT.REPLY_M` (`[7:0]`, bytes transferred).
#[inline]
pub const fn dp_aux_stat_reply_m(stat: u32) -> usize {
    (stat & DP_AUX_STAT_REPLY_M_MASK) as usize
}

/// Decoded DisplayPort DPCD capability block (`0x00000..0x00003`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DpcdCaps {
    pub dpcd_rev: u8,
    pub max_link_rate_270mhz: u8, // 0x06=1.62G, 0x0a=2.7G, 0x14=5.4G, 0x1e=8.1G
    pub max_lane_count: u8,
    pub enhanced_framing: bool,
    pub tps3_supported: bool,
    pub tps4_supported: bool,
}

impl DpcdCaps {
    pub const fn parse(raw: &[u8; 4]) -> Self {
        Self {
            dpcd_rev: raw[0],
            max_link_rate_270mhz: raw[1],
            max_lane_count: raw[2] & 0x1f,
            enhanced_framing: (raw[2] & 0x80) != 0,
            tps3_supported: (raw[2] & 0x40) != 0,
            tps4_supported: (raw[3] & 0x80) != 0,
        }
    }
}

/// Powers a hybrid pad up (`power_up = true`: `HYBRID_SPARE[0] = 0`) or down (`1`)
/// per `[BIN-580]` `_nv026194rm`.
pub fn dp_hybrid_pad_power(
    io: &mut impl RegisterIo,
    arch: DpAuxArch,
    port: u8,
    power_up: bool,
) -> Result<(), NvStatus> {
    let base = arch.port_base(port).ok_or(NvStatus::INVALID_ARGUMENT)?;
    let reg = base + DP_HYBRID_SPARE;
    let cur = read32_checked(io, reg)?;
    let next = if power_up {
        cur & !HYBRID_SPARE_PAD_PWR_POWERDOWN
    } else {
        cur | HYBRID_SPARE_PAD_PWR_POWERDOWN
    };
    io.write32(reg, next)
}

/// Performs the exact 2-step `HYBRID_PADCTL` mode switch (`_nv026273rm`) between AUX and I2C.
///
/// Step 1 flips `MODE` (bit 0) alone; step 2 updates the input receiver enables
/// (`AUX_INPUT_RCV` bit 1 vs `I2C_SCL/SDA_INPUT_RCV` bits 14..15) so the pad
/// never enables conflicting receivers simultaneously.
pub fn dp_hybrid_pad_set_mode(
    io: &mut impl RegisterIo,
    arch: DpAuxArch,
    port: u8,
    mode: HybridPadMode,
) -> Result<(), NvStatus> {
    let base = arch.port_base(port).ok_or(NvStatus::INVALID_ARGUMENT)?;
    let reg = base + DP_HYBRID_PADCTL;
    let step1 = read32_checked(io, reg)?;
    match mode {
        HybridPadMode::Aux => {
            io.write32(reg, step1 & !HYBRID_PADCTL_MODE_I2C)?;
            let step2 = read32_checked(io, reg)?;
            io.write32(
                reg,
                (step2 & !HYBRID_PADCTL_I2C_INPUT_RCV_MASK) | HYBRID_PADCTL_AUX_INPUT_RCV,
            )
        }
        HybridPadMode::I2c => {
            io.write32(reg, step1 | HYBRID_PADCTL_MODE_I2C)?;
            let step2 = read32_checked(io, reg)?;
            io.write32(
                reg,
                (step2 & !HYBRID_PADCTL_AUX_INPUT_RCV) | HYBRID_PADCTL_I2C_INPUT_RCV_MASK,
            )
        }
    }
}

/// Powers up `port`'s hybrid pad, switches it to DisplayPort AUX mode, and ensures
/// standard AUX timeout (`3200 us`) and HPD IRQ debounce (`250 us`) defaults.
pub fn dp_aux_init_port(
    io: &mut impl RegisterIo,
    arch: DpAuxArch,
    port: u8,
) -> Result<(), NvStatus> {
    let base = arch.port_base(port).ok_or(NvStatus::INVALID_ARGUMENT)?;
    dp_hybrid_pad_power(io, arch, port, true)?;
    dp_hybrid_pad_set_mode(io, arch, port, HybridPadMode::Aux)?;
    let aux_cfg = read32_checked(io, base + DP_AUX_CONFIG)?;
    if (aux_cfg & 0xffff) == 0 {
        io.write32(
            base + DP_AUX_CONFIG,
            (aux_cfg & !0xffff) | DP_AUX_CONFIG_TIMEOUT_US_DEFAULT,
        )?;
    }
    let hpd_irq = read32_checked(io, base + DP_HPD_IRQ_CONFIG)?;
    if (hpd_irq & 0xffff) == 0 {
        io.write32(
            base + DP_HPD_IRQ_CONFIG,
            (hpd_irq & !0xffff) | DP_HPD_IRQ_CONFIG_MIN_US_DEFAULT,
        )?;
    }
    Ok(())
}

/// Reads the live hardware `DP_AUXSTAT.HPD_STATUS` (bit 28, `0x1000_0000`) for `port`.
pub fn dp_aux_is_plugged(
    io: &mut impl RegisterIo,
    arch: DpAuxArch,
    port: u8,
) -> Result<bool, NvStatus> {
    let base = arch.port_base(port).ok_or(NvStatus::INVALID_ARGUMENT)?;
    let stat = read32_checked(io, base + DP_AUX_STAT)?;
    Ok((stat & DP_AUX_STAT_HPD_STATUS) != 0)
}

/// Reads the live GV100 PMGR GPIO input level from `NV_PMGR_GPIO_OUTPUT_CNTL(pin)`
/// (`0x0000_D610 + pin * 4`, bit 18 = `IO_INPUT`, `[BIN-580]` `_nv029950rm`).
pub fn gv100_pmgr_gpio_read_input(io: &mut impl RegisterIo, pin: u8) -> Result<bool, NvStatus> {
    if pin >= NV_PMGR_GPIO_MAX_PINS {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    let val = read32_checked(io, NV_PMGR_GPIO_OUTPUT_CNTL_BASE + u32::from(pin) * 4)?;
    Ok((val & NV_PMGR_GPIO_OUTPUT_CNTL_IO_INPUT) != 0)
}

/// Resolves a GV100 PMGR GPIO input function (`0..25`, `0x0000_D73C + func * 4`, `_nv030127rm`),
/// reads its physical pin level via [`gv100_pmgr_gpio_read_input`], and applies active-low
/// inversion (`bit 8`).
pub fn gv100_pmgr_gpio_read_func(io: &mut impl RegisterIo, func: u8) -> Result<bool, NvStatus> {
    if func >= NV_PMGR_GPIO_MAX_FUNCS {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    let cfg = read32_checked(io, NV_PMGR_GPIO_INPUT_CNTL_BASE + u32::from(func) * 4)?;
    let pin = (cfg & NV_PMGR_GPIO_INPUT_CNTL_PINNUM_MASK) as u8;
    let inv = (cfg & NV_PMGR_GPIO_INPUT_CNTL_INV) != 0;
    let level = gv100_pmgr_gpio_read_input(io, pin)?;
    Ok(level ^ inv)
}

/// Error wrapper for tracked AUX transactions that distinguishes pre-submission errors,
/// clean zero-byte sink NACKs, and post-submission errors where the sink may have accepted the
/// write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AuxTxnErr {
    pub status: NvStatus,
    pub submitted: bool,
    pub nacked: bool,
}

impl AuxTxnErr {
    #[inline]
    const fn pre(status: NvStatus) -> Self {
        Self {
            status,
            submitted: false,
            nacked: false,
        }
    }

    #[inline]
    const fn post(status: NvStatus) -> Self {
        Self {
            status,
            submitted: true,
            nacked: false,
        }
    }

    #[inline]
    const fn nack(status: NvStatus) -> Self {
        Self {
            status,
            submitted: true,
            nacked: true,
        }
    }

    /// Returns `true` when `TRANSACTREQ` was submitted and the sink did not confirm a zero-byte
    /// NACK, meaning the sink may have accepted the write before the error occurred.
    #[inline]
    pub const fn may_have_modified_sink(&self) -> bool {
        self.submitted && !self.nacked
    }
}

/// Core hardware AUX / I2C-over-AUX transaction engine matching `[BIN-580]` `_nv026155rm`.
///
/// Handles HPD presence verification, stale W1C error cleanup, explicit `DP_AUXCTL.RESET`
/// assert/deassert pulse, `TRANSACTREQ` (bit 16) trigger & completion poll, `DP_AUXSTAT`
/// W1C error reporting (`[11:8]`), and `DEFER` / `I2CDEFER` retries (`[19:16]`), enforcing an
/// optional [`DpAuxBudget`] before each hardware submission, poll wait, and DEFER retry.
#[allow(clippy::too_many_arguments)]
fn dp_aux_exec_txn_budgeted(
    io: &mut impl RegisterIo,
    arch: DpAuxArch,
    port: u8,
    cmd: u32,
    addr: u32,
    addr_only: bool,
    write_data: Option<&[u8]>,
    mut read_out: Option<&mut [u8]>,
    mut budget: Option<&mut DpAuxBudget>,
    delay_us: &mut impl FnMut(u32),
) -> Result<usize, AuxTxnErr> {
    if budget.as_deref().is_some_and(DpAuxBudget::is_exhausted) {
        return Err(AuxTxnErr::pre(NV_ERR_TIMEOUT));
    }
    let base = arch
        .port_base(port)
        .ok_or(AuxTxnErr::pre(NvStatus::INVALID_ARGUMENT))?;
    if addr >= (1 << 20) {
        return Err(AuxTxnErr::pre(NvStatus::INVALID_ARGUMENT));
    }

    let transfer_len = if addr_only {
        0usize
    } else if let Some(src) = write_data {
        if src.is_empty() || src.len() > 16 {
            return Err(AuxTxnErr::pre(NvStatus::INVALID_ARGUMENT));
        }
        src.len()
    } else if let Some(ref dst) = read_out {
        if dst.is_empty() || dst.len() > 16 {
            return Err(AuxTxnErr::pre(NvStatus::INVALID_ARGUMENT));
        }
        dst.len()
    } else {
        return Err(AuxTxnErr::pre(NvStatus::INVALID_ARGUMENT));
    };

    // Check HPD_STATUS_PLUGGED (bit 28) and clear any stale W1C error bits [11:8].
    let pre_stat = read32_checked(io, base + DP_AUX_STAT).map_err(AuxTxnErr::pre)?;
    if (pre_stat & DP_AUX_STAT_HPD_STATUS) == 0 {
        return Err(AuxTxnErr::pre(NV_ERR_INVALID_STATE));
    }
    if (pre_stat & DP_AUX_STAT_ERR_MASK) != 0 {
        io.write32(base + DP_AUX_STAT, pre_stat & DP_AUX_STAT_ERR_MASK)
            .map_err(AuxTxnErr::pre)?;
    }

    if let Some(src) = write_data {
        for (idx, chunk) in src.chunks(4).enumerate() {
            let mut word = 0u32;
            for (j, &byte) in chunk.iter().enumerate() {
                word |= u32::from(byte) << (j * 8);
            }
            io.write32(base + DP_AUX_DATA_OUT_0 + (idx as u32) * 4, word)
                .map_err(AuxTxnErr::pre)?;
        }
    }
    io.write32(base + DP_AUX_ADDR, addr)
        .map_err(AuxTxnErr::pre)?;

    let mut cur_cmd = cmd & DP_AUX_CTRL_CMD_MASK;
    let mut cur_addr_only = addr_only;
    let mut cur_cmdlen = if addr_only {
        0u32
    } else {
        ((transfer_len - 1) as u32) & DP_AUX_CTRL_CMDLEN_MASK
    };
    let mut submitted = false;

    for attempt in 0..=DP_AUX_MAX_DEFER_RETRIES {
        let mk_err = |status| AuxTxnErr {
            status,
            submitted,
            nacked: false,
        };
        if let Some(b) = budget.as_deref_mut()
            && !b.consume_txn()
        {
            return Err(mk_err(NV_ERR_TIMEOUT));
        }
        let old_ctl = read32_checked(io, base + DP_AUX_CTRL).map_err(mk_err)?;
        let ctl = (old_ctl & DP_AUX_CTRL_PRESERVE_MASK)
            | if cur_addr_only {
                DP_AUX_CTRL_ADDRESS_ONLY
            } else {
                0
            }
            | cur_cmd
            | cur_cmdlen;

        // Explicit RESET pulse (bit 31 assert then deassert) before triggering TRANSACTREQ (bit 16).
        io.write32(base + DP_AUX_CTRL, ctl | DP_AUX_CTRL_RESET)
            .map_err(mk_err)?;
        io.write32(base + DP_AUX_CTRL, ctl & !DP_AUX_CTRL_RESET)
            .map_err(mk_err)?;
        io.write32(base + DP_AUX_CTRL, ctl | DP_AUX_CTRL_TRANSACTREQ)
            .map_err(mk_err)?;
        submitted = true;

        let mut polls = 0u32;
        loop {
            let cur_ctl = read32_checked(io, base + DP_AUX_CTRL).map_err(AuxTxnErr::post)?;
            if (cur_ctl & DP_AUX_CTRL_TRANSACTREQ) == 0 {
                break;
            }
            polls += 1;
            if polls >= DP_AUX_POLL_LIMIT {
                return Err(AuxTxnErr::post(NV_ERR_TIMEOUT));
            }
            if let Some(b) = budget.as_deref_mut()
                && !b.try_consume_us(10)
            {
                return Err(AuxTxnErr::post(NV_ERR_TIMEOUT));
            }
            delay_us(10);
        }

        let stat = read32_checked(io, base + DP_AUX_STAT).map_err(AuxTxnErr::post)?;
        let errs = stat & DP_AUX_STAT_ERR_MASK;
        if errs != 0 {
            io.write32(base + DP_AUX_STAT, errs)
                .map_err(AuxTxnErr::post)?;
            if (errs & DP_AUX_STAT_TIMEOUT) != 0 {
                return Err(AuxTxnErr::post(NV_ERR_TIMEOUT));
            }
            return Err(AuxTxnErr::post(NV_ERR_INVALID_DATA));
        }

        match dp_aux_stat_reply_type(stat) {
            DP_AUX_STAT_REPLY_ACK => {
                if addr_only {
                    return Ok(0);
                }
                if let Some(dst) = read_out.as_deref_mut() {
                    let reply_m = dp_aux_stat_reply_m(stat);
                    if reply_m > dst.len() {
                        return Err(AuxTxnErr::post(NV_ERR_INVALID_DATA));
                    }
                    let words = reply_m.div_ceil(4);
                    for idx in 0..words {
                        let w = io
                            .read32(base + DP_AUX_DATA_IN_0 + (idx as u32) * 4)
                            .map_err(AuxTxnErr::post)?;
                        // Distinguish a legitimate 0xFFFF_FFFF payload word (e.g. EDID filler)
                        // from a lost GPU by confirming against DP_AUX_CTRL, whose reserved bits
                        // never read back all ones on live hardware.
                        if w == u32::MAX
                            && is_pri_fault_word(
                                io.read32(base + DP_AUX_CTRL).map_err(AuxTxnErr::post)?,
                            )
                        {
                            return Err(AuxTxnErr::post(NV_ERR_GPU_IS_LOST));
                        }
                        let base_byte = idx * 4;
                        let chunk_end = (base_byte + 4).min(reply_m);
                        for (j, byte_slot) in dst[base_byte..chunk_end].iter_mut().enumerate() {
                            *byte_slot = ((w >> (j * 8)) & 0xff) as u8;
                        }
                    }
                    return Ok(reply_m);
                }
                // Native AUX write ACK (DP 1.2 §2.7.5.1.1) carries no M byte -> full transfer_len.
                if cur_cmd == DP_AUX_CTRL_CMD_AUXWR {
                    return Ok(transfer_len);
                }
                // I2C-over-AUX write or I2C_WRITE_STATUS_UPDATE ACK (DP 1.2 §2.7.7.1.5):
                // - REPLY_M == 0 indicates a 1-byte full ACK (no M byte -> all transfer_len accepted).
                // - REPLY_M in 1..=transfer_len carries the sink's M count of bytes accepted
                //   (including partial progress on direct write ACK or status-update ACK).
                // - REPLY_M > transfer_len is malformed.
                let reply_m = dp_aux_stat_reply_m(stat);
                if reply_m == 0 {
                    return Ok(transfer_len);
                }
                if reply_m > transfer_len {
                    return Err(AuxTxnErr::post(NV_ERR_INVALID_DATA));
                }
                return Ok(reply_m);
            }
            DP_AUX_STAT_REPLY_DEFER => {
                // Native AUX DEFER: sink deferred the request before execution; retry identically.
                if attempt < DP_AUX_MAX_DEFER_RETRIES {
                    if let Some(b) = budget.as_deref_mut()
                        && !b.try_consume_retry_delay_us(DP_AUX_DEFER_DELAY_US)
                    {
                        return Err(AuxTxnErr::post(NV_ERR_TIMEOUT));
                    }
                    delay_us(DP_AUX_DEFER_DELAY_US);
                    continue;
                }
                return Err(AuxTxnErr::post(NV_ERR_TIMEOUT));
            }
            DP_AUX_STAT_REPLY_I2CDEFER => {
                // DP 1.2/1.4 §2.7.7.1.5.3: after I2CDEFER on an I2C write, poll completion via
                // I2C_WRITE_STATUS_UPDATE preserving MOT rather than replaying payload bytes.
                // I2C reads (§2.7.7.1.6.3) keep retrying the identical read request.
                if attempt < DP_AUX_MAX_DEFER_RETRIES {
                    if let Some(b) = budget.as_deref_mut()
                        && !b.try_consume_retry_delay_us(DP_AUX_DEFER_DELAY_US)
                    {
                        return Err(AuxTxnErr::post(NV_ERR_TIMEOUT));
                    }
                    if !cur_addr_only {
                        if cur_cmd == DP_AUX_CTRL_CMD_MOTWR {
                            cur_cmd = DP_AUX_CTRL_CMD_MOTREQWSTAT;
                            cur_addr_only = true;
                            cur_cmdlen = 0;
                        } else if cur_cmd == DP_AUX_CTRL_CMD_I2CWR {
                            cur_cmd = DP_AUX_CTRL_CMD_I2CREQWSTAT;
                            cur_addr_only = true;
                            cur_cmdlen = 0;
                        }
                    }
                    delay_us(DP_AUX_DEFER_DELAY_US);
                    continue;
                }
                return Err(AuxTxnErr::post(NV_ERR_TIMEOUT));
            }
            DP_AUX_STAT_REPLY_NACK | DP_AUX_STAT_REPLY_I2CNACK => {
                // Only a 0-byte NACK confirms the sink rejected the entire write; a partial-write
                // NACK (REPLY_M > 0) may have already updated leading DPCD bytes.
                if dp_aux_stat_reply_m(stat) == 0 {
                    return Err(AuxTxnErr::nack(NV_ERR_INVALID_DATA));
                }
                return Err(AuxTxnErr::post(NV_ERR_INVALID_DATA));
            }
            _ => return Err(AuxTxnErr::post(NV_ERR_INVALID_DATA)),
        }
    }

    Err(AuxTxnErr::post(NV_ERR_TIMEOUT))
}

#[allow(clippy::too_many_arguments)]
fn dp_aux_exec_txn_tracked(
    io: &mut impl RegisterIo,
    arch: DpAuxArch,
    port: u8,
    cmd: u32,
    addr: u32,
    addr_only: bool,
    write_data: Option<&[u8]>,
    read_out: Option<&mut [u8]>,
    delay_us: &mut impl FnMut(u32),
) -> Result<usize, AuxTxnErr> {
    dp_aux_exec_txn_budgeted(
        io, arch, port, cmd, addr, addr_only, write_data, read_out, None, delay_us,
    )
}

#[allow(clippy::too_many_arguments)]
fn dp_aux_exec_txn(
    io: &mut impl RegisterIo,
    arch: DpAuxArch,
    port: u8,
    cmd: u32,
    addr: u32,
    addr_only: bool,
    write_data: Option<&[u8]>,
    read_out: Option<&mut [u8]>,
    delay_us: &mut impl FnMut(u32),
) -> Result<usize, NvStatus> {
    dp_aux_exec_txn_tracked(
        io, arch, port, cmd, addr, addr_only, write_data, read_out, delay_us,
    )
    .map_err(|e| e.status)
}

/// Executes a bounded 1..=16 byte native DisplayPort AUX read on `arch`/`port` (`0..4`).
pub fn dp_aux_read_arch(
    io: &mut impl RegisterIo,
    arch: DpAuxArch,
    port: u8,
    dpcd_addr: u32,
    out: &mut [u8],
    delay_us: &mut impl FnMut(u32),
) -> Result<usize, NvStatus> {
    if out.is_empty() || out.len() > 16 {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    dp_aux_exec_txn(
        io,
        arch,
        port,
        DP_AUX_CTRL_CMD_AUXRD,
        dpcd_addr,
        false,
        None,
        Some(out),
        delay_us,
    )
}

/// Executes a bounded 1..=16 byte native DisplayPort AUX write on `arch`/`port` (`0..4`),
/// returning [`AuxTxnErr`] so callers can distinguish pre-submission errors and clean zero-byte
/// NACKs from post-submission failures that may have modified sink DPCD state.
pub fn dp_aux_write_arch_tracked(
    io: &mut impl RegisterIo,
    arch: DpAuxArch,
    port: u8,
    dpcd_addr: u32,
    data: &[u8],
    delay_us: &mut impl FnMut(u32),
) -> Result<usize, AuxTxnErr> {
    if data.is_empty() || data.len() > 16 {
        return Err(AuxTxnErr::pre(NvStatus::INVALID_ARGUMENT));
    }
    dp_aux_exec_txn_tracked(
        io,
        arch,
        port,
        DP_AUX_CTRL_CMD_AUXWR,
        dpcd_addr,
        false,
        Some(data),
        None,
        delay_us,
    )
}

/// Executes a bounded 1..=16 byte native DisplayPort AUX write on `arch`/`port` (`0..4`).
pub fn dp_aux_write_arch(
    io: &mut impl RegisterIo,
    arch: DpAuxArch,
    port: u8,
    dpcd_addr: u32,
    data: &[u8],
    delay_us: &mut impl FnMut(u32),
) -> Result<usize, NvStatus> {
    dp_aux_write_arch_tracked(io, arch, port, dpcd_addr, data, delay_us).map_err(|e| e.status)
}

/// Convenience wrapper for Volta GV100 native DisplayPort AUX read (`0xE4C0 + port * 0x50`).
///
/// Callers must supply a real microsecond `delay_us` callback so 10 us completion polls
/// and 400 us `DEFER` retry intervals are respected on hardware.
pub fn dp_aux_read(
    io: &mut impl RegisterIo,
    port: u8,
    dpcd_addr: u32,
    out: &mut [u8],
    delay_us: &mut impl FnMut(u32),
) -> Result<usize, NvStatus> {
    dp_aux_read_arch(io, DpAuxArch::Volta, port, dpcd_addr, out, delay_us)
}

/// Convenience wrapper for Volta GV100 native DisplayPort AUX write (`0xE4C0 + port * 0x50`).
///
/// Callers must supply a real microsecond `delay_us` callback so 10 us completion polls
/// and 400 us `DEFER` retry intervals are respected on hardware.
pub fn dp_aux_write(
    io: &mut impl RegisterIo,
    port: u8,
    dpcd_addr: u32,
    data: &[u8],
    delay_us: &mut impl FnMut(u32),
) -> Result<usize, NvStatus> {
    dp_aux_write_arch(io, DpAuxArch::Volta, port, dpcd_addr, data, delay_us)
}

/// Issues a best-effort 0-byte `ADDRESS_ONLY` `MOT=0` STOP to close an open sink I2C session
/// on error paths, returning `Ok(())` iff STOP completed cleanly or the failing [`NvStatus`].
fn i2c_over_aux_abort_stop(
    io: &mut impl RegisterIo,
    arch: DpAuxArch,
    port: u8,
    addr: u32,
    is_read: bool,
    stop_budget: Option<&mut DpAuxBudget>,
    delay_us: &mut impl FnMut(u32),
) -> Result<(), NvStatus> {
    let cmd = if is_read {
        DP_AUX_CTRL_CMD_I2CRD
    } else {
        DP_AUX_CTRL_CMD_I2CWR
    };
    dp_aux_exec_txn_budgeted(
        io,
        arch,
        port,
        cmd,
        addr,
        true,
        None,
        None,
        stop_budget,
        delay_us,
    )
    .map(|_| ())
    .map_err(|e| e.status)
}

/// Default per-AUX-transaction time charge (µs) accounted against [`DpAuxBudget`] in addition
/// to explicit `delay_us` waits, bounding worst-case lock hold time even when a pathological sink
/// replies with 1 byte per transaction and zero defer waits.
pub const DP_AUX_BUDGET_TXN_US: u32 = 500;
/// Overall time budget (µs) spanning an entire multi-block EDID / E-DDC I2C-over-AUX read
/// (200 ms, ample for 16 × 128-byte blocks at normal 16-byte chunks while capping pathological
/// 1-byte-per-reply / deferring sinks under RM locks).
pub const DP_AUX_EDID_MAX_BUDGET_US: u32 = 200_000;
/// Overall AUX transaction budget spanning an entire multi-block EDID / E-DDC I2C-over-AUX read.
pub const DP_AUX_EDID_MAX_TXNS: u32 = 384;
/// Explicit separate time allowance (µs) reserved for final or abort `STOP` cleanup so exhausting
/// the main transfer budget never skips `STOP`, while still bounding worst-case cleanup waits.
pub const DP_AUX_STOP_RESERVE_US: u32 = 8_000;
/// Explicit separate AUX-transaction allowance reserved for final or abort `STOP` cleanup.
pub const DP_AUX_STOP_RESERVE_TXNS: u32 = 8;

/// Shared time and AUX-transaction budget spanning a full multi-packet or multi-block
/// I2C-over-AUX read (e.g. `GET_EDID_V2`) without resetting per packet or reply, plus an explicit
/// separate reserve for final or abort `STOP` cleanup.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DpAuxBudget {
    remaining_us: u32,
    remaining_txns: u32,
    stop_init_us: u32,
    stop_init_txns: u32,
    stop_remaining_us: u32,
    stop_remaining_txns: u32,
}

impl DpAuxBudget {
    /// Creates a custom time (µs) and transaction budget with the default reserved `STOP`
    /// cleanup allowance ([`DP_AUX_STOP_RESERVE_US`], [`DP_AUX_STOP_RESERVE_TXNS`]).
    #[inline]
    pub const fn new(max_us: u32, max_txns: u32) -> Self {
        Self::new_with_stop(
            max_us,
            max_txns,
            DP_AUX_STOP_RESERVE_US,
            DP_AUX_STOP_RESERVE_TXNS,
        )
    }

    /// Creates a custom time (µs) and transaction budget with explicit per-cleanup `STOP` reserve
    /// bounds.
    #[inline]
    pub const fn new_with_stop(max_us: u32, max_txns: u32, stop_us: u32, stop_txns: u32) -> Self {
        Self {
            remaining_us: max_us,
            remaining_txns: max_txns,
            stop_init_us: stop_us,
            stop_init_txns: stop_txns,
            stop_remaining_us: stop_us,
            stop_remaining_txns: stop_txns,
        }
    }

    /// Creates the default budget covering a complete multi-block `GET_EDID_V2` read.
    #[inline]
    pub const fn for_edid() -> Self {
        Self::new(DP_AUX_EDID_MAX_BUDGET_US, DP_AUX_EDID_MAX_TXNS)
    }

    /// Refills the reserved `STOP` cleanup allowance back to its configured per-cleanup bound
    /// without altering the cumulative main transfer budget. Call at each independent block or
    /// cleanup boundary so multi-block reads (>8 blocks) do not exhaust the per-cleanup reserve.
    #[inline]
    pub fn refill_stop_reserve(&mut self) {
        self.stop_remaining_us = self.stop_init_us;
        self.stop_remaining_txns = self.stop_init_txns;
    }

    /// Returns `true` when either the time or transaction budget is exhausted.
    #[inline]
    pub const fn is_exhausted(&self) -> bool {
        self.remaining_us == 0 || self.remaining_txns == 0
    }

    #[inline]
    fn exhaust(&mut self) {
        self.remaining_us = 0;
        self.remaining_txns = 0;
    }

    #[inline]
    fn try_consume_us(&mut self, us: u32) -> bool {
        if self.remaining_us < us {
            self.remaining_us = 0;
            return false;
        }
        self.remaining_us -= us;
        true
    }

    #[inline]
    fn try_consume_retry_delay_us(&mut self, us: u32) -> bool {
        if self.remaining_txns == 0 || self.remaining_us <= us {
            self.exhaust();
            return false;
        }
        self.remaining_us -= us;
        true
    }

    #[inline]
    fn consume_txn(&mut self) -> bool {
        if self.is_exhausted() {
            return false;
        }
        self.remaining_txns -= 1;
        self.remaining_us = self.remaining_us.saturating_sub(DP_AUX_BUDGET_TXN_US);
        true
    }

    /// Runs a `STOP` cleanup operation strictly against the reserved `STOP` allowance, keeping
    /// the main budget untouched and updating the remaining `STOP` allowance on return.
    #[inline]
    fn with_stop_budget<R>(&mut self, f: impl FnOnce(&mut DpAuxBudget) -> R) -> R {
        let mut stop_b = DpAuxBudget {
            remaining_us: self.stop_remaining_us,
            remaining_txns: self.stop_remaining_txns,
            stop_init_us: 0,
            stop_init_txns: 0,
            stop_remaining_us: 0,
            stop_remaining_txns: 0,
        };
        let res = f(&mut stop_b);
        self.stop_remaining_us = stop_b.remaining_us;
        self.stop_remaining_txns = stop_b.remaining_txns;
        res
    }
}

#[inline]
fn run_with_stop_budget<R>(
    budget: &mut Option<&mut DpAuxBudget>,
    f: impl FnOnce(Option<&mut DpAuxBudget>) -> R,
) -> R {
    match budget.as_deref_mut() {
        Some(b) => b.with_stop_budget(|sb| f(Some(sb))),
        None => f(None),
    }
}

/// Tracks MOT (Middle-of-Transaction) session ownership across chained I2C-over-AUX transfers
/// on a single DP AUX port (`arch`, `port`).
///
/// Use [`DpAuxI2cSession`] whenever a multi-message I2C sequence keeps `mot = true` across calls
/// or whenever a caller needs retryable STOP recovery on error. Move-only (neither `Copy` nor
/// `Clone`) so session ownership cannot be duplicated. Ownership (`open_addr`) is cleared only
/// once STOP succeeds or `NV_ERR_GPU_IS_LOST` is observed; if any STOP/abort fails recoverably,
/// `is_open()` and `needs_stop_recovery()` remain `true`, blocking new `write()`/`read()` calls
/// with `NV_ERR_INVALID_STATE` until [`DpAuxI2cSession::stop`] confirms closure.
#[derive(Debug, PartialEq, Eq)]
pub struct DpAuxI2cSession {
    arch: DpAuxArch,
    port: u8,
    open_addr: Option<u8>,
    /// Set whenever a partial I2C write ACK or failed abort/close STOP left an unconfirmed I2C
    /// bus state; blocks subsequent `write()`/`read()` (including `MOTRD`) until `stop()` succeeds.
    needs_stop_recovery: bool,
}

impl DpAuxI2cSession {
    /// Creates a new closed I2C-over-AUX session for `(arch, port)`.
    #[inline]
    pub const fn new(arch: DpAuxArch, port: u8) -> Self {
        Self {
            arch,
            port,
            open_addr: None,
            needs_stop_recovery: false,
        }
    }

    /// Returns `true` while an unclosed `MOT=1` I2C transaction is owned by this session.
    #[inline]
    pub const fn is_open(&self) -> bool {
        self.open_addr.is_some()
    }

    /// Returns `true` when an error/abort left an unconfirmed I2C STOP and new transfers are
    /// blocked until [`Self::stop`] succeeds (or GPU loss is observed).
    #[inline]
    pub const fn needs_stop_recovery(&self) -> bool {
        self.needs_stop_recovery
    }

    fn close_with_cmd(
        &mut self,
        io: &mut impl RegisterIo,
        is_read: bool,
        mut stop_budget: Option<&mut DpAuxBudget>,
        delay_us: &mut impl FnMut(u32),
    ) -> Result<(), NvStatus> {
        let Some(prev) = self.open_addr else {
            self.needs_stop_recovery = false;
            return Ok(());
        };
        let cmd = if is_read {
            DP_AUX_CTRL_CMD_I2CRD
        } else {
            DP_AUX_CTRL_CMD_I2CWR
        };
        match dp_aux_exec_txn_budgeted(
            io,
            self.arch,
            self.port,
            cmd,
            u32::from(prev),
            true,
            None,
            None,
            stop_budget.as_deref_mut(),
            delay_us,
        ) {
            Ok(_) => {
                self.open_addr = None;
                self.needs_stop_recovery = false;
                Ok(())
            }
            Err(e) => {
                if e.status == NV_ERR_GPU_IS_LOST {
                    self.open_addr = None;
                    self.needs_stop_recovery = false;
                    return Err(NV_ERR_GPU_IS_LOST);
                }
                if !e.submitted {
                    match i2c_over_aux_abort_stop(
                        io,
                        self.arch,
                        self.port,
                        u32::from(prev),
                        is_read,
                        stop_budget,
                        delay_us,
                    ) {
                        Ok(()) => {
                            self.open_addr = None;
                            self.needs_stop_recovery = false;
                            return Err(e.status);
                        }
                        Err(NV_ERR_GPU_IS_LOST) => {
                            self.open_addr = None;
                            self.needs_stop_recovery = false;
                            return Err(NV_ERR_GPU_IS_LOST);
                        }
                        Err(_) => {
                            self.needs_stop_recovery = true;
                            return Err(e.status);
                        }
                    }
                }
                self.needs_stop_recovery = true;
                Err(e.status)
            }
        }
    }

    /// Attempts best-effort abort STOP on `target_addr` after a mid-transaction error.
    /// Clears session ownership if STOP succeeds or GPU loss is reported; otherwise retains
    /// `open_addr` and sets `needs_stop_recovery = true` so subsequent `write()`/`read()` calls
    /// are rejected until [`Self::stop`] confirms closure. Returns `Err(NV_ERR_GPU_IS_LOST)` iff
    /// the abort STOP observed GPU loss.
    fn abort_open_addr(
        &mut self,
        io: &mut impl RegisterIo,
        target_addr: u8,
        is_read: bool,
        stop_budget: Option<&mut DpAuxBudget>,
        delay_us: &mut impl FnMut(u32),
    ) -> Result<(), NvStatus> {
        match i2c_over_aux_abort_stop(
            io,
            self.arch,
            self.port,
            u32::from(target_addr),
            is_read,
            stop_budget,
            delay_us,
        ) {
            Ok(()) => {
                self.open_addr = None;
                self.needs_stop_recovery = false;
                Ok(())
            }
            Err(NV_ERR_GPU_IS_LOST) => {
                self.open_addr = None;
                self.needs_stop_recovery = false;
                Err(NV_ERR_GPU_IS_LOST)
            }
            Err(_) => {
                self.open_addr = Some(target_addr);
                self.needs_stop_recovery = true;
                Ok(())
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_txn_error(
        &mut self,
        io: &mut impl RegisterIo,
        e: AuxTxnErr,
        i2c_addr: u8,
        is_read: bool,
        close_on_submitted: bool,
        stop_budget: Option<&mut DpAuxBudget>,
        delay_us: &mut impl FnMut(u32),
    ) -> NvStatus {
        if e.status == NV_ERR_GPU_IS_LOST {
            self.open_addr = None;
            self.needs_stop_recovery = false;
            return NV_ERR_GPU_IS_LOST;
        }
        let abort_res = if e.submitted && close_on_submitted {
            self.abort_open_addr(io, i2c_addr, is_read, stop_budget, delay_us)
        } else if !e.submitted
            && let Some(prev_addr) = self.open_addr
        {
            self.abort_open_addr(io, prev_addr, is_read, stop_budget, delay_us)
        } else {
            Ok(())
        };
        if abort_res == Err(NV_ERR_GPU_IS_LOST) {
            NV_ERR_GPU_IS_LOST
        } else {
            e.status
        }
    }

    /// Closes any open `MOT=1` transaction with an `ADDRESS_ONLY` `I2CWR` STOP.
    ///
    /// Retains `open_addr` whenever closure is not confirmed (pre-submission error where fallback
    /// STOP also fails, or post-submission non-GPU-loss error) so a retry touches hardware rather
    /// than returning a no-op `Ok(())`.
    pub fn stop(
        &mut self,
        io: &mut impl RegisterIo,
        delay_us: &mut impl FnMut(u32),
    ) -> Result<(), NvStatus> {
        self.close_with_cmd(io, false, None, delay_us)
    }

    /// Budgeted variant of [`Self::stop`] consuming strictly from `budget`'s reserved `STOP`
    /// cleanup allowance so main budget exhaustion never skips `STOP`.
    pub fn stop_budgeted(
        &mut self,
        io: &mut impl RegisterIo,
        budget: &mut DpAuxBudget,
        delay_us: &mut impl FnMut(u32),
    ) -> Result<(), NvStatus> {
        budget.with_stop_budget(|sb| self.close_with_cmd(io, false, Some(sb), delay_us))
    }

    /// Retires an open or STOP-recovery session after a physical sink replacement (unplug epoch
    /// advance) by pulsing `DP_AUX_CTRL_RESET`, clearing stale W1C `DP_AUX_STAT` errors, and
    /// confirming the host `NV_PMGR_DP_AUX` controller is idle (`TRANSACTREQ == 0` and
    /// `AUXCTL_STATE == 0`), WITHOUT issuing an I2C-over-AUX STOP to the previous sink's slave
    /// address (which a replacement sink may NACK, e.g. E-DDC `0x30`).
    ///
    /// Clears session ownership once host idle is confirmed or `NV_ERR_GPU_IS_LOST` is observed;
    /// otherwise retains ownership so callers fail closed until reset succeeds.
    fn reset_for_new_sink_inner(
        &mut self,
        io: &mut impl RegisterIo,
        mut stop_budget: Option<&mut DpAuxBudget>,
        delay_us: &mut impl FnMut(u32),
    ) -> Result<(), NvStatus> {
        let Some(base) = self.arch.port_base(self.port) else {
            self.open_addr = None;
            self.needs_stop_recovery = false;
            return Ok(());
        };
        let mut handle_err = |st: NvStatus| -> NvStatus {
            if st == NV_ERR_GPU_IS_LOST {
                self.open_addr = None;
                self.needs_stop_recovery = false;
            }
            st
        };
        let old_ctl = read32_checked(io, base + DP_AUX_CTRL).map_err(&mut handle_err)?;
        let idle_ctl = old_ctl & DP_AUX_CTRL_PRESERVE_MASK;
        io.write32(base + DP_AUX_CTRL, idle_ctl | DP_AUX_CTRL_RESET)
            .map_err(&mut handle_err)?;
        io.write32(base + DP_AUX_CTRL, idle_ctl & !DP_AUX_CTRL_RESET)
            .map_err(&mut handle_err)?;

        let mut polls = 0u32;
        loop {
            let cur_ctl = read32_checked(io, base + DP_AUX_CTRL).map_err(&mut handle_err)?;
            let cur_stat = read32_checked(io, base + DP_AUX_STAT).map_err(&mut handle_err)?;
            if (cur_ctl & DP_AUX_CTRL_TRANSACTREQ) == 0
                && (cur_stat & DP_AUX_STAT_AUXCTL_STATE_MASK) == 0
            {
                let errs = cur_stat & DP_AUX_STAT_ERR_MASK;
                if errs != 0 {
                    io.write32(base + DP_AUX_STAT, errs)
                        .map_err(&mut handle_err)?;
                }
                self.open_addr = None;
                self.needs_stop_recovery = false;
                return Ok(());
            }
            polls += 1;
            if polls >= DP_AUX_POLL_LIMIT {
                return Err(NV_ERR_TIMEOUT);
            }
            if let Some(b) = stop_budget.as_deref_mut()
                && !b.try_consume_us(10)
            {
                return Err(NV_ERR_TIMEOUT);
            }
            delay_us(10);
        }
    }

    /// Unbudgeted variant of [`Self::reset_for_new_sink_budgeted`].
    pub fn reset_for_new_sink(
        &mut self,
        io: &mut impl RegisterIo,
        delay_us: &mut impl FnMut(u32),
    ) -> Result<(), NvStatus> {
        self.reset_for_new_sink_inner(io, None, delay_us)
    }

    /// Budgeted host AUX controller reset for retiring a session from a replaced sink, consuming
    /// strictly from `budget`'s reserved `STOP` cleanup allowance.
    pub fn reset_for_new_sink_budgeted(
        &mut self,
        io: &mut impl RegisterIo,
        budget: &mut DpAuxBudget,
        delay_us: &mut impl FnMut(u32),
    ) -> Result<(), NvStatus> {
        budget.with_stop_budget(|sb| self.reset_for_new_sink_inner(io, Some(sb), delay_us))
    }

    /// Executes an I2C-over-AUX write within this session, carrying `MOT` ownership across calls.
    ///
    /// Full-chunk ACKs return `Ok(written)` immediately (and preserve `mot = true` for repeated
    /// START). On a partial I2C write ACK (`M < chunk.len()`), per DP 1.2 §2.7.7.1.5.4 final
    /// accepted progress is unconfirmed pre-STOP and a subsequent `MOTRD` is disallowed: closes
    /// the session with STOP and returns `Err(NV_ERR_INVALID_DATA)` (or `Err(NV_ERR_GPU_IS_LOST)`),
    /// blocking further reads/writes until `stop()` succeeds if closure fails.
    pub fn write(
        &mut self,
        io: &mut impl RegisterIo,
        i2c_addr: u8,
        data: &[u8],
        mot: bool,
        delay_us: &mut impl FnMut(u32),
    ) -> Result<usize, NvStatus> {
        self.write_inner(io, i2c_addr, data, mot, None, delay_us)
    }

    /// Budgeted variant of [`Self::write`] sharing an overall [`DpAuxBudget`] across a multi-step
    /// I2C-over-AUX sequence.
    pub fn write_budgeted(
        &mut self,
        io: &mut impl RegisterIo,
        i2c_addr: u8,
        data: &[u8],
        mot: bool,
        budget: &mut DpAuxBudget,
        delay_us: &mut impl FnMut(u32),
    ) -> Result<usize, NvStatus> {
        self.write_inner(io, i2c_addr, data, mot, Some(budget), delay_us)
    }

    fn write_inner(
        &mut self,
        io: &mut impl RegisterIo,
        i2c_addr: u8,
        data: &[u8],
        mot: bool,
        mut budget: Option<&mut DpAuxBudget>,
        delay_us: &mut impl FnMut(u32),
    ) -> Result<usize, NvStatus> {
        if self.needs_stop_recovery {
            return Err(NV_ERR_INVALID_STATE);
        }
        if i2c_addr >= 0x80 {
            if let Some(prev) = self.open_addr
                && run_with_stop_budget(&mut budget, |sb| {
                    self.abort_open_addr(io, prev, false, sb, delay_us)
                }) == Err(NV_ERR_GPU_IS_LOST)
            {
                return Err(NV_ERR_GPU_IS_LOST);
            }
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        let addr = u32::from(i2c_addr);
        if data.is_empty() {
            let cmd = if mot {
                DP_AUX_CTRL_CMD_MOTWR
            } else {
                DP_AUX_CTRL_CMD_I2CWR
            };
            let txn_res = dp_aux_exec_txn_budgeted(
                io,
                self.arch,
                self.port,
                cmd,
                addr,
                true,
                None,
                None,
                budget.as_deref_mut(),
                delay_us,
            );
            if let Err(e) = txn_res {
                let close_on_sub = self.open_addr.is_some() || mot;
                return Err(run_with_stop_budget(&mut budget, |sb| {
                    self.finish_txn_error(io, e, i2c_addr, false, close_on_sub, sb, delay_us)
                }));
            }
            self.open_addr = if mot { Some(i2c_addr) } else { None };
            return Ok(0);
        }

        let mut written = 0usize;
        for chunk in data.chunks(16) {
            let txn_res = dp_aux_exec_txn_budgeted(
                io,
                self.arch,
                self.port,
                DP_AUX_CTRL_CMD_MOTWR,
                addr,
                false,
                Some(chunk),
                None,
                budget.as_deref_mut(),
                delay_us,
            );
            match txn_res {
                Ok(n) => {
                    self.open_addr = Some(i2c_addr);
                    if n < chunk.len() {
                        // DP 1.2 §2.7.7.1.5.4: a pre-STOP partial I2C write ACK does not establish
                        // final accepted byte count and forbids following with MOTRD. Close with
                        // STOP and report an error (preserving needs_stop_recovery if STOP fails).
                        self.needs_stop_recovery = true;
                        if let Err(NV_ERR_GPU_IS_LOST) = run_with_stop_budget(&mut budget, |sb| {
                            self.close_with_cmd(io, false, sb, delay_us)
                        }) {
                            return Err(NV_ERR_GPU_IS_LOST);
                        }
                        return Err(NV_ERR_INVALID_DATA);
                    }
                    written += n;
                }
                Err(e) => {
                    // Close any owned open MOT session or submitted MOT request (including
                    // first-chunk I2CNACK per DP 1.2 §2.7.7.1.5.5), while standalone
                    // pre-submission failures never emit an unsolicited STOP.
                    return Err(run_with_stop_budget(&mut budget, |sb| {
                        self.finish_txn_error(io, e, i2c_addr, false, true, sb, delay_us)
                    }));
                }
            }
        }
        if !mot {
            run_with_stop_budget(&mut budget, |sb| {
                self.close_with_cmd(io, false, sb, delay_us)
            })?;
        }
        Ok(written)
    }

    /// Executes an I2C-over-AUX read within this session, carrying `MOT` ownership across calls.
    pub fn read(
        &mut self,
        io: &mut impl RegisterIo,
        i2c_addr: u8,
        out: &mut [u8],
        mot: bool,
        delay_us: &mut impl FnMut(u32),
    ) -> Result<usize, NvStatus> {
        self.read_inner(io, i2c_addr, out, mot, None, delay_us)
    }

    /// Budgeted variant of [`Self::read`] sharing an overall [`DpAuxBudget`] across a full
    /// multi-packet or multi-block I2C-over-AUX read without resetting per reply.
    pub fn read_budgeted(
        &mut self,
        io: &mut impl RegisterIo,
        i2c_addr: u8,
        out: &mut [u8],
        mot: bool,
        budget: &mut DpAuxBudget,
        delay_us: &mut impl FnMut(u32),
    ) -> Result<usize, NvStatus> {
        self.read_inner(io, i2c_addr, out, mot, Some(budget), delay_us)
    }

    fn read_inner(
        &mut self,
        io: &mut impl RegisterIo,
        i2c_addr: u8,
        out: &mut [u8],
        mot: bool,
        mut budget: Option<&mut DpAuxBudget>,
        delay_us: &mut impl FnMut(u32),
    ) -> Result<usize, NvStatus> {
        if self.needs_stop_recovery {
            return Err(NV_ERR_INVALID_STATE);
        }
        if i2c_addr >= 0x80 {
            if let Some(prev) = self.open_addr
                && run_with_stop_budget(&mut budget, |sb| {
                    self.abort_open_addr(io, prev, true, sb, delay_us)
                }) == Err(NV_ERR_GPU_IS_LOST)
            {
                return Err(NV_ERR_GPU_IS_LOST);
            }
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        let addr = u32::from(i2c_addr);
        if out.is_empty() {
            let cmd = if mot {
                DP_AUX_CTRL_CMD_MOTRD
            } else {
                DP_AUX_CTRL_CMD_I2CRD
            };
            let txn_res = dp_aux_exec_txn_budgeted(
                io,
                self.arch,
                self.port,
                cmd,
                addr,
                true,
                None,
                None,
                budget.as_deref_mut(),
                delay_us,
            );
            if let Err(e) = txn_res {
                let close_on_sub = self.open_addr.is_some() || mot;
                return Err(run_with_stop_budget(&mut budget, |sb| {
                    self.finish_txn_error(io, e, i2c_addr, true, close_on_sub, sb, delay_us)
                }));
            }
            self.open_addr = if mot { Some(i2c_addr) } else { None };
            return Ok(0);
        }

        let mut offset = 0usize;
        let mut empty_reads = 0u32;
        let mut packet_remaining = 0usize;
        while offset < out.len() {
            if packet_remaining == 0 {
                packet_remaining = (out.len() - offset).min(16);
            }
            let req = packet_remaining;
            let txn_res = dp_aux_exec_txn_budgeted(
                io,
                self.arch,
                self.port,
                DP_AUX_CTRL_CMD_MOTRD,
                addr,
                false,
                None,
                Some(&mut out[offset..offset + req]),
                budget.as_deref_mut(),
                delay_us,
            );
            let got = match txn_res {
                Ok(n) => {
                    self.open_addr = Some(i2c_addr);
                    n
                }
                Err(e) => {
                    return Err(run_with_stop_budget(&mut budget, |sb| {
                        self.finish_txn_error(io, e, i2c_addr, true, true, sb, delay_us)
                    }));
                }
            };
            if got == 0 {
                empty_reads += 1;
                if empty_reads > DP_AUX_MAX_DEFER_RETRIES {
                    if run_with_stop_budget(&mut budget, |sb| {
                        self.abort_open_addr(io, i2c_addr, true, sb, delay_us)
                    }) == Err(NV_ERR_GPU_IS_LOST)
                    {
                        return Err(NV_ERR_GPU_IS_LOST);
                    }
                    return Err(NV_ERR_TIMEOUT);
                }
                if let Some(b) = budget.as_deref_mut()
                    && !b.try_consume_retry_delay_us(DP_AUX_DEFER_DELAY_US)
                {
                    if run_with_stop_budget(&mut budget, |sb| {
                        self.abort_open_addr(io, i2c_addr, true, sb, delay_us)
                    }) == Err(NV_ERR_GPU_IS_LOST)
                    {
                        return Err(NV_ERR_GPU_IS_LOST);
                    }
                    return Err(NV_ERR_TIMEOUT);
                }
                delay_us(DP_AUX_DEFER_DELAY_US);
                continue;
            }
            empty_reads = 0;
            packet_remaining = packet_remaining.saturating_sub(got);
            offset += got;
        }

        if !mot {
            run_with_stop_budget(&mut budget, |sb| {
                self.close_with_cmd(io, true, sb, delay_us)
            })?;
        }
        Ok(offset)
    }

    /// Executes one raw `DP_AUXCH_CTRL` I2C-over-AUX step (`read_out` or `write_data`, with `mot`)
    /// on a persistent per-port session:
    /// - If a prior error left `needs_stop_recovery` set, retries `stop()` first; if closure still
    ///   cannot be confirmed, retains recovery state and returns `Err(NvStatus::STATE_IN_USE)` (or
    ///   `Err(NV_ERR_GPU_IS_LOST)`). Once recovery `stop()` succeeds, dispatches the requested
    ///   transaction (including non-MOT address-only probes) to `i2c_addr` and returns that
    ///   slave's result.
    /// - Preserves `open_addr` across `mot = true` calls so a failed continuation issues `STOP`
    ///   with the saved address (returning `Err(NvStatus::STATE_IN_USE)` if STOP cannot be
    ///   confirmed), while keeping repeated START behavior unchanged when both requests succeed.
    pub fn exec_raw_step(
        &mut self,
        io: &mut impl RegisterIo,
        i2c_addr: u8,
        read_out: Option<&mut [u8]>,
        write_data: Option<&[u8]>,
        mot: bool,
        delay_us: &mut impl FnMut(u32),
    ) -> Result<usize, NvStatus> {
        if self.needs_stop_recovery {
            match self.stop(io, delay_us) {
                Ok(()) => {}
                Err(NV_ERR_GPU_IS_LOST) => return Err(NV_ERR_GPU_IS_LOST),
                Err(_) if !self.is_open() && !self.needs_stop_recovery => {}
                Err(_) => return Err(NvStatus::STATE_IN_USE),
            }
        }
        let res = match (read_out, write_data) {
            (Some(out), None) => self.read(io, i2c_addr, out, mot, delay_us),
            (None, Some(data)) => self.write(io, i2c_addr, data, mot, delay_us),
            _ => return Err(NvStatus::INVALID_ARGUMENT),
        };
        match res {
            Ok(n) => Ok(n),
            Err(NV_ERR_GPU_IS_LOST) => Err(NV_ERR_GPU_IS_LOST),
            Err(e) => {
                if self.needs_stop_recovery || self.is_open() {
                    Err(NvStatus::STATE_IN_USE)
                } else {
                    Err(e)
                }
            }
        }
    }
}

/// Maps a stateless one-shot convenience wrapper result before dropping its local
/// [`DpAuxI2cSession`]: preserves `Ok(v)` and `Err(NV_ERR_GPU_IS_LOST)`, and returns
/// `Err(NvStatus::STATE_IN_USE)` whenever an error left the session open or needing STOP
/// recovery (distinguishing unconfirmed bus closure from cleanly closed errors like
/// `NV_ERR_INVALID_DATA`).
#[inline]
fn finish_oneshot_session<T>(
    session: &DpAuxI2cSession,
    res: Result<T, NvStatus>,
) -> Result<T, NvStatus> {
    match res {
        Ok(v) => Ok(v),
        Err(NV_ERR_GPU_IS_LOST) => Err(NV_ERR_GPU_IS_LOST),
        Err(e) => {
            if session.needs_stop_recovery || session.is_open() {
                Err(NvStatus::STATE_IN_USE)
            } else {
                Err(e)
            }
        }
    }
}

/// Stateless one-shot I2C-over-AUX write helper to 7-bit `i2c_addr`.
///
/// - On partial I2C write ACKs (`M < chunk.len()`), closes with STOP and returns
///   `Err(NV_ERR_INVALID_DATA)` when STOP succeeds, `Err(NV_ERR_GPU_IS_LOST)` on GPU loss, or
///   `Err(NvStatus::STATE_IN_USE)` if STOP could not be confirmed before dropping the internal
///   session.
/// - Callers needing chained `MOT=true` sequences or retryable STOP recovery on failure should
///   use [`DpAuxI2cSession`] directly.
pub fn i2c_over_aux_write(
    io: &mut impl RegisterIo,
    arch: DpAuxArch,
    port: u8,
    i2c_addr: u8,
    data: &[u8],
    mot: bool,
    delay_us: &mut impl FnMut(u32),
) -> Result<usize, NvStatus> {
    let mut session = DpAuxI2cSession::new(arch, port);
    let res = session.write(io, i2c_addr, data, mot, delay_us);
    finish_oneshot_session(&session, res)
}

/// Stateless one-shot I2C-over-AUX read helper from 7-bit `i2c_addr`.
///
/// - Returns `Err(NvStatus::STATE_IN_USE)` if an error leaves STOP closure unconfirmed before
///   dropping the internal session (or `Err(NV_ERR_GPU_IS_LOST)` on GPU loss).
/// - Callers needing chained `MOT=true` sequences or retryable STOP recovery on failure should
///   use [`DpAuxI2cSession`] directly.
pub fn i2c_over_aux_read(
    io: &mut impl RegisterIo,
    arch: DpAuxArch,
    port: u8,
    i2c_addr: u8,
    out: &mut [u8],
    mot: bool,
    delay_us: &mut impl FnMut(u32),
) -> Result<usize, NvStatus> {
    let mut session = DpAuxI2cSession::new(arch, port);
    let res = session.read(io, i2c_addr, out, mot, delay_us);
    finish_oneshot_session(&session, res)
}

/// Stateless one-shot combined I2C-over-AUX write (`MOT=1`) followed by a repeated-START read
/// (`MOT=0`) within a local [`DpAuxI2cSession`].
///
/// - Issues an `ADDRESS_ONLY` STOP if the write or read phase fails (including pre-submission
///   errors), preserving the original error (e.g. `NV_ERR_INVALID_DATA`) when STOP succeeds and
///   returning `Err(NvStatus::STATE_IN_USE)` (or `Err(NV_ERR_GPU_IS_LOST)`) when STOP closure
///   could not be confirmed.
/// - Callers needing retryable STOP recovery on the port should drive [`DpAuxI2cSession`]
///   directly (`write(..., true)` -> `read(..., false)` -> `stop()` on failure).
pub fn i2c_over_aux_write_then_read(
    io: &mut impl RegisterIo,
    arch: DpAuxArch,
    port: u8,
    i2c_addr: u8,
    write_data: &[u8],
    read_out: &mut [u8],
    delay_us: &mut impl FnMut(u32),
) -> Result<usize, NvStatus> {
    let mut session = DpAuxI2cSession::new(arch, port);
    let res = session
        .write(io, i2c_addr, write_data, true, delay_us)
        .and_then(|wrote| {
            if wrote != write_data.len() {
                if let Err(NV_ERR_GPU_IS_LOST) = session.stop(io, delay_us) {
                    return Err(NV_ERR_GPU_IS_LOST);
                }
                return Err(NV_ERR_INVALID_DATA);
            }
            session.read(io, i2c_addr, read_out, false, delay_us)
        });
    finish_oneshot_session(&session, res)
}

/// Reads one 128-byte EDID / E-DDC block (`block_index = 0..=255`) over I2C-over-AUX using
/// a caller-owned [`DpAuxI2cSession`] and shared [`DpAuxBudget`].
///
/// Refills `budget`'s per-cleanup STOP reserve at the start of each independent block while
/// keeping the cumulative main budget shared across blocks, and leaves `session` open/needing
/// recovery whenever STOP closure could not be confirmed so the caller can retain it on the port.
pub fn dp_aux_read_edid_block_budgeted_with_session(
    io: &mut impl RegisterIo,
    session: &mut DpAuxI2cSession,
    block_index: u8,
    out: &mut [u8; EDID_BLOCK_LEN],
    budget: &mut DpAuxBudget,
    delay_us: &mut impl FnMut(u32),
) -> Result<(), NvStatus> {
    if budget.is_exhausted() {
        return Err(NV_ERR_TIMEOUT);
    }
    budget.refill_stop_reserve();
    let segment = block_index / 2;
    let offset = (block_index % 2) * (EDID_BLOCK_LEN as u8);
    let res = (|| {
        if segment > 0 {
            let wrote = session.write_budgeted(
                io,
                DDC_SEGMENT_I2C_ADDR,
                &[segment],
                true,
                budget,
                delay_us,
            )?;
            if wrote != 1 {
                if let Err(NV_ERR_GPU_IS_LOST) = session.stop_budgeted(io, budget, delay_us) {
                    return Err(NV_ERR_GPU_IS_LOST);
                }
                return Err(NV_ERR_INVALID_DATA);
            }
        }
        let wrote =
            session.write_budgeted(io, DDC_EDID_I2C_ADDR, &[offset], true, budget, delay_us)?;
        if wrote != 1 {
            if let Err(NV_ERR_GPU_IS_LOST) = session.stop_budgeted(io, budget, delay_us) {
                return Err(NV_ERR_GPU_IS_LOST);
            }
            return Err(NV_ERR_INVALID_DATA);
        }
        let read = session.read_budgeted(io, DDC_EDID_I2C_ADDR, out, false, budget, delay_us)?;
        if read != EDID_BLOCK_LEN {
            return Err(NV_ERR_INVALID_DATA);
        }
        Ok(())
    })();
    finish_oneshot_session(session, res)
}

/// Reads one 128-byte EDID / E-DDC block (`block_index = 0..=255`) over I2C-over-AUX under a
/// caller-owned [`DpAuxBudget`] spanning an entire multi-block EDID read.
pub fn dp_aux_read_edid_block_budgeted(
    io: &mut impl RegisterIo,
    arch: DpAuxArch,
    port: u8,
    block_index: u8,
    out: &mut [u8; EDID_BLOCK_LEN],
    budget: &mut DpAuxBudget,
    delay_us: &mut impl FnMut(u32),
) -> Result<(), NvStatus> {
    let mut session = DpAuxI2cSession::new(arch, port);
    dp_aux_read_edid_block_budgeted_with_session(
        io,
        &mut session,
        block_index,
        out,
        budget,
        delay_us,
    )
}

/// Stateless one-shot helper that reads one 128-byte EDID / E-DDC block (`block_index = 0..=255`)
/// over I2C-over-AUX.
///
/// - For blocks in segment `>= 1` (`block_index >= 2`), writes the E-DDC segment pointer
///   (`block_index / 2`) to 7-bit I2C address `0x30` (`MOT=1`) before writing the block
///   offset (`0x00` or `0x80`) to `0x50` (`MOT=1`), then reads 128 bytes from `0x50` and
///   issues an `ADDRESS_ONLY` I2C STOP (`MOT=0`).
/// - Uses a local [`DpAuxI2cSession`]: returns the original error when STOP cleanup succeeds,
///   `Err(NvStatus::STATE_IN_USE)` if STOP closure could not be confirmed, or
///   `Err(NV_ERR_GPU_IS_LOST)` on GPU loss. Callers needing retryable STOP recovery should
///   drive [`DpAuxI2cSession`] directly.
pub fn dp_aux_read_edid_block(
    io: &mut impl RegisterIo,
    arch: DpAuxArch,
    port: u8,
    block_index: u8,
    out: &mut [u8; EDID_BLOCK_LEN],
    delay_us: &mut impl FnMut(u32),
) -> Result<(), NvStatus> {
    let mut budget = DpAuxBudget::for_edid();
    dp_aux_read_edid_block_budgeted(io, arch, port, block_index, out, &mut budget, delay_us)
}

/// Stateless one-shot helper that reads EDID block 0 and any advertised extension blocks (up to
/// `out_blocks.len()`), returning the number of 128-byte blocks read.
///
/// Shares a single [`DpAuxBudget`] across all blocks so a pathological sink cannot extend the
/// read indefinitely. Propagates `Err(NvStatus::STATE_IN_USE)` if an internal STOP fails
/// recoverably (or `Err(NV_ERR_GPU_IS_LOST)` on GPU loss); callers requiring retryable STOP
/// recovery should use [`DpAuxI2cSession`] directly.
pub fn dp_aux_read_edid(
    io: &mut impl RegisterIo,
    arch: DpAuxArch,
    port: u8,
    out_blocks: &mut [[u8; EDID_BLOCK_LEN]],
    delay_us: &mut impl FnMut(u32),
) -> Result<usize, NvStatus> {
    if out_blocks.is_empty() {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    let mut budget = DpAuxBudget::for_edid();
    dp_aux_read_edid_block_budgeted(io, arch, port, 0, &mut out_blocks[0], &mut budget, delay_us)?;
    let ext_count = usize::from(out_blocks[0][126]);
    let total = (1 + ext_count).min(out_blocks.len()).min(256);
    for (idx, block) in out_blocks[1..total].iter_mut().enumerate() {
        dp_aux_read_edid_block_budgeted(
            io,
            arch,
            port,
            (idx + 1) as u8,
            block,
            &mut budget,
            delay_us,
        )?;
    }
    Ok(total)
}

/// Evaluates DPCD lane status bytes (`0x00202..0x00203`) for Clock Recovery (CR) completion.
pub const fn is_cr_done(lane_count: u8, lane0_1: u8, lane2_3: u8) -> bool {
    let mask = 0x01u8; // CR_DONE
    match lane_count {
        1 => (lane0_1 & mask) == mask,
        2 => (lane0_1 & mask) == mask && ((lane0_1 >> 4) & mask) == mask,
        4 => {
            (lane0_1 & mask) == mask
                && ((lane0_1 >> 4) & mask) == mask
                && (lane2_3 & mask) == mask
                && ((lane2_3 >> 4) & mask) == mask
        }
        _ => false,
    }
}

/// Evaluates DPCD lane status bytes (`0x00202..0x00204`) for CR + EQ link training completion.
pub const fn is_link_trained(lane_count: u8, lane0_1: u8, lane2_3: u8, align_status: u8) -> bool {
    if (align_status & 0x01) == 0 {
        return false; // INTERLANE_ALIGN_DONE not set
    }
    let mask = 0x07u8; // CR_DONE | CHANNEL_EQ_DONE | SYMBOL_LOCKED
    match lane_count {
        1 => (lane0_1 & mask) == mask,
        2 => (lane0_1 & mask) == mask && ((lane0_1 >> 4) & mask) == mask,
        4 => {
            (lane0_1 & mask) == mask
                && ((lane0_1 >> 4) & mask) == mask
                && (lane2_3 & mask) == mask
                && ((lane2_3 >> 4) & mask) == mask
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use crate::gpu::test_mmio::MockBar0;
    use std::vec::Vec;

    struct MockDpAux {
        base: u32,
        data_out: [u32; 4],
        data_in: [u32; 4],
        addr: u32,
        ctl: u32,
        stat: u32,
        aux_cfg: u32,
        hpd_irq_cfg: u32,
        padctl: u32,
        spare: u32,
        busy_polls_per_txn: u32,
        busy_left: u32,
        defer_left: u32,
        defer_reply: u32,
        stale_stat: u32,
        final_reply: u32,
        final_errs: u32,
        ctl_writes: Vec<u32>,
        padctl_writes: Vec<u32>,
        stat_w1c_writes: Vec<u32>,
        pre_trigger_w1c_writes: Vec<u32>,
    }

    impl MockDpAux {
        fn new(arch: DpAuxArch, port: u8) -> Self {
            Self {
                base: arch.port_base(port).unwrap(),
                data_out: [0; 4],
                data_in: [0; 4],
                addr: 0,
                ctl: 0,
                stat: DP_AUX_STAT_HPD_STATUS,
                aux_cfg: 0,
                hpd_irq_cfg: 0,
                padctl: 0x0000_c001, // starts in I2C mode
                spare: HYBRID_SPARE_PAD_PWR_POWERDOWN,
                busy_polls_per_txn: 0,
                busy_left: 0,
                defer_left: 0,
                defer_reply: DP_AUX_STAT_REPLY_DEFER,
                stale_stat: DP_AUX_STAT_HPD_STATUS,
                final_reply: DP_AUX_STAT_REPLY_ACK,
                final_errs: 0,
                ctl_writes: Vec::new(),
                padctl_writes: Vec::new(),
                stat_w1c_writes: Vec::new(),
                pre_trigger_w1c_writes: Vec::new(),
            }
        }
    }

    impl RegisterIo for MockDpAux {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            let rel = offset.wrapping_sub(self.base);
            match rel {
                0x10..=0x1c if (rel & 3) == 0 => Ok(self.data_in[((rel - 0x10) / 4) as usize]),
                x if x == DP_AUX_ADDR => Ok(self.addr),
                x if x == DP_AUX_CTRL => {
                    if self.busy_left > 0 {
                        self.busy_left -= 1;
                        Ok(self.ctl | DP_AUX_CTRL_TRANSACTREQ)
                    } else {
                        Ok(self.ctl & !DP_AUX_CTRL_TRANSACTREQ)
                    }
                }
                x if x == DP_AUX_STAT => {
                    if self.busy_left > 0 {
                        Ok(self.stale_stat)
                    } else {
                        Ok(self.stat)
                    }
                }
                x if x == DP_AUX_CONFIG => Ok(self.aux_cfg),
                x if x == DP_HPD_IRQ_CONFIG => Ok(self.hpd_irq_cfg),
                x if x == DP_HYBRID_PADCTL => Ok(self.padctl),
                x if x == DP_HYBRID_SPARE => Ok(self.spare),
                _ => Ok(0),
            }
        }

        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            let rel = offset.wrapping_sub(self.base);
            match rel {
                0x00..=0x0c if (rel & 3) == 0 => {
                    self.data_out[(rel / 4) as usize] = value;
                }
                x if x == DP_AUX_ADDR => self.addr = value,
                x if x == DP_AUX_CTRL => {
                    self.ctl_writes.push(value);
                    self.ctl = value;
                    if (value & DP_AUX_CTRL_TRANSACTREQ) != 0 {
                        self.busy_left = self.busy_polls_per_txn;
                        let hpd = self.stat & DP_AUX_STAT_HPD_STATUS;
                        if self.defer_left > 0 {
                            self.defer_left -= 1;
                            self.stat = hpd | (self.defer_reply << DP_AUX_STAT_REPLY_SHIFT);
                        } else {
                            let len = if (value & DP_AUX_CTRL_ADDRESS_ONLY) != 0 {
                                0
                            } else {
                                (value & DP_AUX_CTRL_CMDLEN_MASK) + 1
                            };
                            self.stat = hpd
                                | (self.final_reply << DP_AUX_STAT_REPLY_SHIFT)
                                | self.final_errs
                                | (len & DP_AUX_STAT_REPLY_M_MASK);
                        }
                    }
                }
                x if x == DP_AUX_STAT => {
                    if self.ctl_writes.is_empty() {
                        self.pre_trigger_w1c_writes.push(value);
                    }
                    self.stat_w1c_writes.push(value);
                    self.stat &= !value;
                }
                x if x == DP_AUX_CONFIG => self.aux_cfg = value,
                x if x == DP_HPD_IRQ_CONFIG => self.hpd_irq_cfg = value,
                x if x == DP_HYBRID_PADCTL => {
                    self.padctl = value;
                    self.padctl_writes.push(value);
                }
                x if x == DP_HYBRID_SPARE => self.spare = value,
                _ => {}
            }
            Ok(())
        }
    }

    #[test]
    fn arch_port_bases_and_bitfields_match_bin580() {
        // GV100: 0xE4C0 + p * 0x50 -> 0xE4C0, 0xE510, 0xE560, 0xE5B0
        assert_eq!(DpAuxArch::Volta.port_base(0), Some(0x0000_e4c0));
        assert_eq!(DpAuxArch::Volta.port_base(1), Some(0x0000_e510));
        assert_eq!(DpAuxArch::Volta.port_base(2), Some(0x0000_e560));
        assert_eq!(DpAuxArch::Volta.port_base(3), Some(0x0000_e5b0));
        assert_eq!(DpAuxArch::Volta.port_base(4), None);

        // TU104+: 0xD930 + p * 0x50
        assert_eq!(DpAuxArch::TuringPlus.port_base(0), Some(0x0000_d930));
        assert_eq!(DpAuxArch::TuringPlus.port_base(1), Some(0x0000_d980));
        assert_eq!(DpAuxArch::from_family(ArchFamily::Volta), DpAuxArch::Volta);
        assert_eq!(
            DpAuxArch::from_family(ArchFamily::Turing),
            DpAuxArch::TuringPlus
        );
        assert_eq!(
            DpAuxArch::from_family(ArchFamily::Ampere),
            DpAuxArch::TuringPlus
        );

        // Exact [BIN-580] DP_AUXCTL & DP_AUXSTAT bit positions
        assert_eq!(DP_AUX_CTRL_CMDLEN_MASK, 0x0000_00ff);
        assert_eq!(DP_AUX_CTRL_ADDRESS_ONLY, 0x0000_0100);
        assert_eq!(DP_AUX_CTRL_CMD_I2CWR, 0x0000_0000);
        assert_eq!(DP_AUX_CTRL_CMD_I2CRD, 0x0000_1000);
        assert_eq!(DP_AUX_CTRL_CMD_MOTWR, 0x0000_4000);
        assert_eq!(DP_AUX_CTRL_CMD_MOTRD, 0x0000_5000);
        assert_eq!(DP_AUX_CTRL_CMD_AUXWR, 0x0000_8000);
        assert_eq!(DP_AUX_CTRL_CMD_AUXRD, 0x0000_9000);
        assert_eq!(DP_AUX_CTRL_TRANSACTREQ, 0x0001_0000);
        assert_eq!(DP_AUX_CTRL_RESET, 0x8000_0000);

        assert_eq!(DP_AUX_STAT_TIMEOUT, 0x0000_0100);
        assert_eq!(DP_AUX_STAT_RX_ERROR, 0x0000_0200);
        assert_eq!(DP_AUX_STAT_SINKSTAT_ERROR, 0x0000_0400);
        assert_eq!(DP_AUX_STAT_NO_STOP_ERROR, 0x0000_0800);
        assert_eq!(DP_AUX_STAT_REPLY_MASK, 0x000f_0000);
        assert_eq!(DP_AUX_STAT_HPD_STATUS, 0x1000_0000);
    }

    #[test]
    fn dp_aux_reads_dpcd_14_hbr3_x4_pulses_reset_and_verifies_link_training() {
        let mut regs = MockDpAux::new(DpAuxArch::Volta, 0);
        // DPCD 1.4, HBR3 (0x1e = 8.1 Gbps), 4 lanes + TPS3 + enhanced framing (0xc4), TPS4 (0x81)
        regs.data_in[0] = u32::from_le_bytes([0x14, 0x1e, 0xc4, 0x81]);
        let mut raw = [0u8; 4];
        assert_eq!(
            dp_aux_read(&mut regs, 0, 0x00000, &mut raw, &mut |_| {}).unwrap(),
            4
        );
        let caps = DpcdCaps::parse(&raw);
        assert_eq!(caps.dpcd_rev, 0x14);
        assert_eq!(caps.max_link_rate_270mhz, 0x1e);
        assert_eq!(caps.max_lane_count, 4);
        assert!(caps.enhanced_framing);
        assert!(caps.tps3_supported);
        assert!(caps.tps4_supported);

        // Verify exact RESET assert -> RESET deassert -> TRANSACTREQ trigger order!
        let base_ctl = DP_AUX_CTRL_CMD_AUXRD | 3; // len - 1 = 3 in [7:0]
        assert_eq!(
            regs.ctl_writes,
            std::vec![
                base_ctl | DP_AUX_CTRL_RESET,
                base_ctl,
                base_ctl | DP_AUX_CTRL_TRANSACTREQ
            ]
        );

        assert!(is_cr_done(4, 0x11, 0x11));
        assert!(!is_cr_done(4, 0x11, 0x01));
        assert!(is_link_trained(4, 0x77, 0x77, 0x01));
        assert!(!is_link_trained(4, 0x77, 0x71, 0x01));
    }

    #[test]
    fn dp_aux_handles_defer_retries_stale_stat_w1c_errors_and_write() {
        let mut regs = MockDpAux::new(DpAuxArch::Volta, 1);
        regs.busy_polls_per_txn = 2;
        regs.stat = DP_AUX_STAT_HPD_STATUS | DP_AUX_STAT_TIMEOUT;
        regs.defer_left = 2; // 2 DEFER replies, then ACK on attempt 3
        regs.data_in[0] = u32::from_le_bytes([0x12, 0x0a, 0x04, 0x00]);
        let mut raw = [0u8; 4];
        let mut delays = Vec::new();
        assert_eq!(
            dp_aux_read_arch(
                &mut regs,
                DpAuxArch::Volta,
                1,
                0x00000,
                &mut raw,
                &mut |us| {
                    delays.push(us);
                }
            )
            .unwrap(),
            4
        );
        // Stale TIMEOUT bit in initial DP_AUXSTAT must be W1C-cleared BEFORE first trigger!
        assert_eq!(regs.pre_trigger_w1c_writes, std::vec![DP_AUX_STAT_TIMEOUT]);
        assert_eq!(raw, [0x12, 0x0a, 0x04, 0x00]);
        // 3 attempts * 3 writes each (RESET assert, deassert, TRANSACTREQ) = 9 writes
        assert_eq!(regs.ctl_writes.len(), 9);
        assert_eq!(
            delays
                .iter()
                .filter(|&&d| d == DP_AUX_DEFER_DELAY_US)
                .count(),
            2
        );

        // Native 5-byte AUX write packs DATA_OUT_0/1 little-endian, encodes CMDLEN=4 in [7:0],
        // and invokes the caller's delay callback while TRANSACTREQ is busy.
        regs.ctl_writes.clear();
        regs.busy_polls_per_txn = 1;
        let mut wr_delays = Vec::new();
        let payload = [0x01, 0x02, 0x03, 0x04, 0x05];
        assert_eq!(
            dp_aux_write(&mut regs, 1, 0x00100, &payload, &mut |us| wr_delays
                .push(us))
            .unwrap(),
            5
        );
        assert_eq!(wr_delays, std::vec![10]);
        assert_eq!(regs.addr, 0x00100);
        assert_eq!(
            *regs.ctl_writes.last().unwrap(),
            DP_AUX_CTRL_TRANSACTREQ | DP_AUX_CTRL_CMD_AUXWR | 4
        );
        assert_eq!(
            regs.data_out[0],
            u32::from_le_bytes([0x01, 0x02, 0x03, 0x04])
        );
        assert_eq!(
            regs.data_out[1],
            u32::from_le_bytes([0x05, 0x00, 0x00, 0x00])
        );

        // NACK in [19:16] returns NV_ERR_INVALID_DATA (0x25).
        regs.final_reply = DP_AUX_STAT_REPLY_NACK;
        assert_eq!(
            dp_aux_write(&mut regs, 1, 0x00100, &payload, &mut |_| {}),
            Err(NV_ERR_INVALID_DATA)
        );

        // W1C TIMEOUT bit 8 is cleared on error and returns NV_ERR_TIMEOUT (0x65).
        regs.final_reply = DP_AUX_STAT_REPLY_ACK;
        regs.final_errs = DP_AUX_STAT_TIMEOUT | DP_AUX_STAT_RX_ERROR;
        regs.stat_w1c_writes.clear();
        assert_eq!(
            dp_aux_write(&mut regs, 1, 0x00100, &payload, &mut |_| {}),
            Err(NV_ERR_TIMEOUT)
        );
        assert_eq!(
            regs.stat_w1c_writes,
            std::vec![DP_AUX_STAT_TIMEOUT | DP_AUX_STAT_RX_ERROR]
        );

        // Unplugged sink (HPD_STATUS bit 28 == 0) returns NV_ERR_INVALID_STATE.
        regs.final_errs = 0;
        regs.stat = 0;
        assert!(!dp_aux_is_plugged(&mut regs, DpAuxArch::Volta, 1).unwrap());
        assert_eq!(
            dp_aux_write(&mut regs, 1, 0x00100, &payload, &mut |_| {}),
            Err(NV_ERR_INVALID_STATE)
        );

        // Invalid arguments
        assert_eq!(
            dp_aux_write(&mut regs, 4, 0x00100, &payload, &mut |_| {}),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        assert_eq!(
            dp_aux_write(&mut regs, 0, 0x00100, &[], &mut |_| {}),
            Err(NvStatus::INVALID_ARGUMENT)
        );
    }

    #[test]
    fn hybrid_pad_two_step_switch_and_power_follow_bin580() {
        let mut regs = MockDpAux::new(DpAuxArch::Volta, 2);
        assert_eq!(regs.spare, HYBRID_SPARE_PAD_PWR_POWERDOWN);
        assert_eq!(regs.padctl, 0x0000_c001); // I2C mode + I2C RCV enabled

        dp_aux_init_port(&mut regs, DpAuxArch::Volta, 2).unwrap();
        // Power bit cleared, AUX timeout and HPD IRQ configured
        assert_eq!(regs.spare, 0);
        assert_eq!(regs.aux_cfg, DP_AUX_CONFIG_TIMEOUT_US_DEFAULT);
        assert_eq!(regs.hpd_irq_cfg, DP_HPD_IRQ_CONFIG_MIN_US_DEFAULT);
        // Exact 2-step AUX switch: step 1 clears bit 0 only, step 2 clears [15:14] and sets bit 1
        assert_eq!(regs.padctl_writes, std::vec![0x0000_c000, 0x0000_0002]);

        // Switch back to I2C mode: step 1 sets bit 0 only, step 2 clears bit 1 and sets [15:14]
        regs.padctl_writes.clear();
        dp_hybrid_pad_set_mode(&mut regs, DpAuxArch::Volta, 2, HybridPadMode::I2c).unwrap();
        assert_eq!(regs.padctl_writes, std::vec![0x0000_0003, 0x0000_c001]);

        dp_hybrid_pad_power(&mut regs, DpAuxArch::Volta, 2, false).unwrap();
        assert_eq!(regs.spare, HYBRID_SPARE_PAD_PWR_POWERDOWN);
    }

    #[test]
    fn i2c_over_aux_reads_256_byte_edid_and_eddc_segment_0x30() {
        struct MockEdidSink {
            base: u32,
            edid_mem: [u8; 512], // 4 blocks = 2 E-DDC segments
            segment: u8,
            offset: u8,
            data_out: [u32; 4],
            data_in: [u32; 4],
            addr: u32,
            ctl: u32,
            stat: u32,
            defer_every: u32,
            txn_count: u32,
            segment_writes: Vec<u8>,
            stop_count: u32,
        }

        impl RegisterIo for MockEdidSink {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                let rel = offset.wrapping_sub(self.base);
                match rel {
                    0x10..=0x1c if (rel & 3) == 0 => Ok(self.data_in[((rel - 0x10) / 4) as usize]),
                    x if x == DP_AUX_CTRL => Ok(self.ctl & !DP_AUX_CTRL_TRANSACTREQ),
                    x if x == DP_AUX_STAT => Ok(self.stat),
                    _ => Ok(0),
                }
            }

            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                let rel = offset.wrapping_sub(self.base);
                match rel {
                    0x00..=0x0c if (rel & 3) == 0 => self.data_out[(rel / 4) as usize] = value,
                    x if x == DP_AUX_ADDR => self.addr = value,
                    x if x == DP_AUX_CTRL => {
                        self.ctl = value;
                        if (value & DP_AUX_CTRL_TRANSACTREQ) == 0 {
                            return Ok(());
                        }
                        self.txn_count += 1;
                        let cmd = value & DP_AUX_CTRL_CMD_MASK;
                        let addr_only = (value & DP_AUX_CTRL_ADDRESS_ONLY) != 0;
                        let defer_now =
                            self.defer_every > 0 && self.txn_count.is_multiple_of(self.defer_every);
                        if addr_only {
                            if defer_now
                                && (cmd == DP_AUX_CTRL_CMD_MOTREQWSTAT
                                    || cmd == DP_AUX_CTRL_CMD_I2CREQWSTAT)
                            {
                                self.stat = DP_AUX_STAT_HPD_STATUS
                                    | (DP_AUX_STAT_REPLY_I2CDEFER << DP_AUX_STAT_REPLY_SHIFT);
                                return Ok(());
                            }
                            if cmd == DP_AUX_CTRL_CMD_I2CWR || cmd == DP_AUX_CTRL_CMD_I2CRD {
                                self.stop_count += 1;
                                // Per E-DDC 1.2, STOP resets segment pointer to 0.
                                self.segment = 0;
                            }
                            self.stat = DP_AUX_STAT_HPD_STATUS;
                            return Ok(());
                        }
                        let len = ((value & DP_AUX_CTRL_CMDLEN_MASK) + 1) as usize;
                        match cmd {
                            DP_AUX_CTRL_CMD_MOTWR | DP_AUX_CTRL_CMD_I2CWR => {
                                let b0 = (self.data_out[0] & 0xff) as u8;
                                if self.addr == u32::from(DDC_SEGMENT_I2C_ADDR) {
                                    self.segment = b0;
                                    self.segment_writes.push(b0);
                                } else if self.addr == u32::from(DDC_EDID_I2C_ADDR) {
                                    self.offset = b0;
                                }
                                if defer_now {
                                    // Sink accepted the bytes and is clocking I2C; replies I2CDEFER.
                                    self.stat = DP_AUX_STAT_HPD_STATUS
                                        | (DP_AUX_STAT_REPLY_I2CDEFER << DP_AUX_STAT_REPLY_SHIFT);
                                } else {
                                    self.stat = DP_AUX_STAT_HPD_STATUS | (len as u32);
                                }
                            }
                            DP_AUX_CTRL_CMD_MOTRD | DP_AUX_CTRL_CMD_I2CRD => {
                                if defer_now {
                                    self.stat = DP_AUX_STAT_HPD_STATUS
                                        | (DP_AUX_STAT_REPLY_I2CDEFER << DP_AUX_STAT_REPLY_SHIFT);
                                    return Ok(());
                                }
                                // Simulate 8-byte short reads to exercise MOTRD continuation!
                                let ret_len = len.min(8);
                                let start = (self.segment as usize) * 256 + (self.offset as usize);
                                self.data_in = [0; 4];
                                for i in 0..ret_len {
                                    let b = self.edid_mem[start + i];
                                    self.data_in[i / 4] |= u32::from(b) << ((i % 4) * 8);
                                }
                                self.offset = self.offset.wrapping_add(ret_len as u8);
                                self.stat = DP_AUX_STAT_HPD_STATUS | (ret_len as u32);
                            }
                            _ => {
                                self.stat = DP_AUX_STAT_HPD_STATUS
                                    | (DP_AUX_STAT_REPLY_I2CNACK << DP_AUX_STAT_REPLY_SHIFT);
                            }
                        }
                    }
                    _ => {}
                }
                Ok(())
            }
        }

        let mut edid_mem = [0u8; 512];
        for (i, b) in edid_mem.iter_mut().enumerate() {
            *b = ((i * 7 + 3) & 0xff) as u8;
        }
        // Standard EDID header in block 0, extension count = 1 (256-byte EDID)
        edid_mem[0..8].copy_from_slice(&[0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00]);
        edid_mem[126] = 1;
        // CEA-861 tag in block 1
        edid_mem[128] = 0x02;
        edid_mem[129] = 0x03;

        let mut sink = MockEdidSink {
            base: DpAuxArch::Volta.port_base(0).unwrap(),
            edid_mem,
            segment: 0,
            offset: 0,
            data_out: [0; 4],
            data_in: [0; 4],
            addr: 0,
            ctl: 0,
            stat: DP_AUX_STAT_HPD_STATUS,
            defer_every: 5, // periodic I2CDEFER retries
            txn_count: 0,
            segment_writes: Vec::new(),
            stop_count: 0,
        };

        let mut blocks = [[0u8; EDID_BLOCK_LEN]; 2];
        let mut delay_total = 0u32;
        let n = dp_aux_read_edid(&mut sink, DpAuxArch::Volta, 0, &mut blocks, &mut |us| {
            delay_total += us;
        })
        .unwrap();
        assert_eq!(n, 2);
        assert_eq!(&blocks[0][..], &edid_mem[0..128]);
        assert_eq!(&blocks[1][..], &edid_mem[128..256]);
        // Blocks 0..1 stay in segment 0 so E-DDC 0x30 is not written yet; 2 ADDRESS_ONLY STOPs sent.
        assert!(sink.segment_writes.is_empty());
        assert_eq!(sink.stop_count, 2);
        assert!(delay_total >= DP_AUX_DEFER_DELAY_US);

        // Reading block 2 exercises E-DDC segment pointer write `[1]` to 0x30.
        let mut block2 = [0u8; EDID_BLOCK_LEN];
        dp_aux_read_edid_block(&mut sink, DpAuxArch::Volta, 0, 2, &mut block2, &mut |_| {})
            .unwrap();
        assert_eq!(&block2[..], &edid_mem[256..384]);
        assert_eq!(sink.segment_writes, std::vec![1]);
        assert_eq!(sink.stop_count, 3);
    }

    #[test]
    fn gv100_pmgr_gpio_hpd_reads_bit_18_and_func_inversion() {
        let mut io = MockBar0::new();
        // Pin 5 high (bit 18 = 1), Pin 6 low (bit 18 = 0)
        io.set(NV_PMGR_GPIO_OUTPUT_CNTL_BASE + 5 * 4, 1 << 18)
            .set(NV_PMGR_GPIO_OUTPUT_CNTL_BASE + 6 * 4, 0x0002_0000)
            // Func 10 -> pin 5, non-inverted; Func 11 -> pin 6, active-low inverted (bit 8)
            .set(NV_PMGR_GPIO_INPUT_CNTL_BASE + 10 * 4, 5)
            .set(
                NV_PMGR_GPIO_INPUT_CNTL_BASE + 11 * 4,
                6 | NV_PMGR_GPIO_INPUT_CNTL_INV,
            );

        assert!(gv100_pmgr_gpio_read_input(&mut io, 5).unwrap());
        assert!(!gv100_pmgr_gpio_read_input(&mut io, 6).unwrap());
        assert!(gv100_pmgr_gpio_read_func(&mut io, 10).unwrap());
        assert!(gv100_pmgr_gpio_read_func(&mut io, 11).unwrap());
        assert_eq!(
            gv100_pmgr_gpio_read_input(&mut io, 32),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        assert_eq!(
            gv100_pmgr_gpio_read_func(&mut io, 25),
            Err(NvStatus::INVALID_ARGUMENT)
        );
    }

    #[test]
    fn dp_aux_payload_distinguishes_valid_all_ones_from_lost_gpu() {
        let base = DpAuxArch::Volta.port_base(0).unwrap();

        // Valid 0xFFFF_FFFF payload word succeeds on live GPU.
        let mut live = MockBar0::new();
        live.set(base + DP_AUX_DATA_IN_0, u32::MAX)
            .set(base + DP_AUX_STAT, DP_AUX_STAT_HPD_STATUS | 4)
            .set(base + DP_AUX_CTRL, DP_AUX_CTRL_CMD_AUXRD | 3)
            .set_read_only(base + DP_AUX_CTRL);
        let mut buf = [0u8; 4];
        assert_eq!(
            dp_aux_read(&mut live, 0, 0x00000, &mut buf, &mut |_| {}),
            Ok(4)
        );
        assert_eq!(buf, [0xff, 0xff, 0xff, 0xff]);

        // GPU dropping off bus during payload read (liveness check on DP_AUX_CTRL sees u32::MAX)
        // returns NV_ERR_GPU_IS_LOST.
        let mut lost = MockBar0::new();
        lost.set(base + DP_AUX_DATA_IN_0, u32::MAX)
            .set(base + DP_AUX_STAT, DP_AUX_STAT_HPD_STATUS | 4)
            .push_reads(base + DP_AUX_CTRL, &[0, 0, u32::MAX])
            .set_read_only(base + DP_AUX_CTRL);
        assert_eq!(
            dp_aux_read(&mut lost, 0, 0x00000, &mut buf, &mut |_| {}),
            Err(NV_ERR_GPU_IS_LOST)
        );
    }

    #[test]
    fn i2c_write_defer_polls_write_status_and_short_read_tracks_packet_remainder() {
        struct ProtocolCheckSink {
            base: u32,
            addr: u32,
            stat: u32,
            data_in: [u32; 4],
            txns: Vec<(u32, u32, bool, u32)>, // (addr, cmd, addr_only, cmdlen)
            wr_defer_left: u32,
            short_read_cap: usize,
            read_cursor: u8,
            fail_on_addr: Option<u32>,
            fail_on_txn_index: Option<usize>,
            partial_wr_m: Option<u32>,
        }
        impl RegisterIo for ProtocolCheckSink {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                let rel = offset.wrapping_sub(self.base);
                match rel {
                    0x10..=0x1c => Ok(self.data_in[((rel - 0x10) / 4) as usize]),
                    x if x == DP_AUX_STAT => Ok(self.stat),
                    _ => Ok(0),
                }
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                let rel = offset.wrapping_sub(self.base);
                if rel == DP_AUX_ADDR {
                    self.addr = value;
                } else if rel == DP_AUX_CTRL && (value & DP_AUX_CTRL_TRANSACTREQ) != 0 {
                    let cmd = value & DP_AUX_CTRL_CMD_MASK;
                    let addr_only = (value & DP_AUX_CTRL_ADDRESS_ONLY) != 0;
                    let cmdlen = value & DP_AUX_CTRL_CMDLEN_MASK;
                    let idx = self.txns.len();
                    self.txns.push((self.addr, cmd, addr_only, cmdlen));

                    if addr_only && (cmd == DP_AUX_CTRL_CMD_I2CWR || cmd == DP_AUX_CTRL_CMD_I2CRD) {
                        self.stat = DP_AUX_STAT_HPD_STATUS;
                        return Ok(());
                    }
                    if self.fail_on_addr == Some(self.addr) || self.fail_on_txn_index == Some(idx) {
                        self.stat = DP_AUX_STAT_HPD_STATUS
                            | (DP_AUX_STAT_REPLY_I2CNACK << DP_AUX_STAT_REPLY_SHIFT);
                        return Ok(());
                    }
                    match cmd {
                        DP_AUX_CTRL_CMD_MOTWR => {
                            if self.wr_defer_left > 0 {
                                self.wr_defer_left -= 1;
                                self.stat = DP_AUX_STAT_HPD_STATUS
                                    | (DP_AUX_STAT_REPLY_I2CDEFER << DP_AUX_STAT_REPLY_SHIFT);
                            } else {
                                let m = self.partial_wr_m.unwrap_or(cmdlen + 1);
                                self.stat = DP_AUX_STAT_HPD_STATUS | m;
                            }
                        }
                        DP_AUX_CTRL_CMD_MOTREQWSTAT => {
                            if self.wr_defer_left > 0 {
                                self.wr_defer_left -= 1;
                                self.stat = DP_AUX_STAT_HPD_STATUS
                                    | (DP_AUX_STAT_REPLY_I2CDEFER << DP_AUX_STAT_REPLY_SHIFT);
                            } else {
                                self.stat = DP_AUX_STAT_HPD_STATUS | self.partial_wr_m.unwrap_or(0);
                            }
                        }
                        DP_AUX_CTRL_CMD_MOTRD => {
                            let req = (cmdlen + 1) as usize;
                            let ret = req.min(self.short_read_cap);
                            self.data_in = [0; 4];
                            for i in 0..ret {
                                self.data_in[i / 4] |= u32::from(self.read_cursor) << ((i % 4) * 8);
                                self.read_cursor = self.read_cursor.wrapping_add(1);
                            }
                            self.stat = DP_AUX_STAT_HPD_STATUS | (ret as u32);
                        }
                        DP_AUX_CTRL_CMD_AUXWR => {
                            self.stat = DP_AUX_STAT_HPD_STATUS | self.partial_wr_m.unwrap_or(0);
                        }
                        _ => self.stat = DP_AUX_STAT_HPD_STATUS,
                    }
                }
                Ok(())
            }
        }

        let base = DpAuxArch::Volta.port_base(0).unwrap();

        // 1) I2C write I2CDEFER must switch MOTWR -> MOTREQWSTAT (ADDRESS_ONLY), never replay MOTWR!
        let mut sink = ProtocolCheckSink {
            base,
            addr: 0,
            stat: DP_AUX_STAT_HPD_STATUS,
            data_in: [0; 4],
            txns: Vec::new(),
            wr_defer_left: 2,
            short_read_cap: 8,
            read_cursor: 0,
            fail_on_addr: None,
            fail_on_txn_index: None,
            partial_wr_m: None,
        };
        assert_eq!(
            i2c_over_aux_write(
                &mut sink,
                DpAuxArch::Volta,
                0,
                0x50,
                &[0x80],
                false,
                &mut |_| {}
            ),
            Ok(1)
        );
        assert_eq!(
            sink.txns,
            std::vec![
                (0x50, DP_AUX_CTRL_CMD_MOTWR, false, 0),
                (0x50, DP_AUX_CTRL_CMD_MOTREQWSTAT, true, 0),
                (0x50, DP_AUX_CTRL_CMD_MOTREQWSTAT, true, 0),
                (0x50, DP_AUX_CTRL_CMD_I2CWR, true, 0),
            ]
        );

        // 2) Short 20-byte I2C read returning 8 bytes must request exact lengths [16, 8, 4] + STOP!
        sink.txns.clear();
        let mut out = [0u8; 20];
        assert_eq!(
            i2c_over_aux_read(
                &mut sink,
                DpAuxArch::Volta,
                0,
                0x50,
                &mut out,
                false,
                &mut |_| {}
            ),
            Ok(20)
        );
        for (i, &b) in out.iter().enumerate() {
            assert_eq!(b, i as u8);
        }
        assert_eq!(
            sink.txns,
            std::vec![
                (0x50, DP_AUX_CTRL_CMD_MOTRD, false, 15), // 16 bytes
                (0x50, DP_AUX_CTRL_CMD_MOTRD, false, 7),  // 8 remaining in packet 1 (NOT 12!)
                (0x50, DP_AUX_CTRL_CMD_MOTRD, false, 3),  // 4 bytes in packet 2
                (0x50, DP_AUX_CTRL_CMD_I2CRD, true, 0),   // STOP
            ]
        );

        // 3) 17-byte write failing on chunk 2 issues ADDRESS_ONLY STOP and preserves original error.
        sink.txns.clear();
        sink.fail_on_txn_index = Some(1);
        assert_eq!(
            i2c_over_aux_write(
                &mut sink,
                DpAuxArch::Volta,
                0,
                0x50,
                &[0xab; 17],
                false,
                &mut |_| {}
            ),
            Err(NV_ERR_INVALID_DATA)
        );
        assert_eq!(
            sink.txns.last().copied(),
            Some((0x50, DP_AUX_CTRL_CMD_I2CWR, true, 0))
        );

        // 4) EDID block 2 offset write failure after segment 0x30 write sends STOP and preserves error.
        sink.txns.clear();
        sink.fail_on_txn_index = None;
        sink.fail_on_addr = Some(0x50);
        let mut block = [0u8; EDID_BLOCK_LEN];
        assert_eq!(
            dp_aux_read_edid_block(&mut sink, DpAuxArch::Volta, 0, 2, &mut block, &mut |_| {}),
            Err(NV_ERR_INVALID_DATA)
        );
        assert_eq!(
            sink.txns,
            std::vec![
                (0x30, DP_AUX_CTRL_CMD_MOTWR, false, 0),
                (0x50, DP_AUX_CTRL_CMD_MOTWR, false, 0),
                (0x50, DP_AUX_CTRL_CMD_I2CWR, true, 0), // cleanup STOP!
            ]
        );

        // 5) First-chunk I2CNACK on block 0 (opened_mot == false) still sends STOP per DP 1.2 §2.7.7.1.5.5!
        sink.txns.clear();
        assert_eq!(
            dp_aux_read_edid_block(&mut sink, DpAuxArch::Volta, 0, 0, &mut block, &mut |_| {}),
            Err(NV_ERR_INVALID_DATA)
        );
        assert_eq!(
            sink.txns,
            std::vec![
                (0x50, DP_AUX_CTRL_CMD_MOTWR, false, 0),
                (0x50, DP_AUX_CTRL_CMD_I2CWR, true, 0), // cleanup STOP on first I2CNACK!
            ]
        );

        // 6) Transient pre-submission error on terminal STOP retries bounded cleanup STOP and
        //    preserves the original error (driven directly via MockBar0).
        let is_stop_trigger = |v: u32| {
            (v & DP_AUX_CTRL_TRANSACTREQ) != 0
                && (v & DP_AUX_CTRL_ADDRESS_ONLY) != 0
                && ((v & DP_AUX_CTRL_CMD_MASK) == DP_AUX_CTRL_CMD_I2CWR
                    || (v & DP_AUX_CTRL_CMD_MASK) == DP_AUX_CTRL_CMD_I2CRD)
        };
        let mut t_io = MockBar0::new();
        t_io.set(base + DP_AUX_STAT, DP_AUX_STAT_HPD_STATUS | 1)
            .set_read_only(base + DP_AUX_CTRL)
            // Reads 1..2 (data chunk pre_stat + reply): OK; Read 3 (STOP pre_stat): transient err;
            // Read 4+ (cleanup STOP): falls back to HPD_STATUS | 1.
            .push_reads(
                base + DP_AUX_STAT,
                &[DP_AUX_STAT_HPD_STATUS | 1, DP_AUX_STAT_HPD_STATUS | 1],
            )
            .push_read(base + DP_AUX_STAT, Err(NvStatus(0x55)));
        assert_eq!(
            i2c_over_aux_write(
                &mut t_io,
                DpAuxArch::Volta,
                0,
                0x50,
                &[0x00],
                false,
                &mut |_| {}
            ),
            Err(NvStatus(0x55))
        );
        assert_eq!(
            t_io.writes_to(base + DP_AUX_CTRL)
                .into_iter()
                .filter(|&v| is_stop_trigger(v))
                .count(),
            1
        );

        // 7) Partial I2C write ACK (both direct MOTWR and post-I2CDEFER MOTREQWSTAT) closes with
        //    STOP and returns Err(NV_ERR_INVALID_DATA) rather than an unconfirmed pre-STOP count,
        //    never transmits chunk 2, and does NOT affect native AUX writes.
        sink.fail_on_addr = None;
        sink.wr_defer_left = 0;
        sink.partial_wr_m = Some(4);
        sink.txns.clear();
        assert_eq!(
            i2c_over_aux_write(
                &mut sink,
                DpAuxArch::Volta,
                0,
                0x50,
                &[0xaa; 20],
                false,
                &mut |_| {}
            ),
            Err(NV_ERR_INVALID_DATA)
        );
        assert_eq!(
            sink.txns,
            std::vec![
                (0x50, DP_AUX_CTRL_CMD_MOTWR, false, 15),
                (0x50, DP_AUX_CTRL_CMD_I2CWR, true, 0),
            ]
        );

        // Post-I2CDEFER MOTREQWSTAT partial ACK (M = 3 on 8-byte write): stops and errors!
        sink.wr_defer_left = 1;
        sink.partial_wr_m = Some(3);
        sink.txns.clear();
        assert_eq!(
            i2c_over_aux_write(
                &mut sink,
                DpAuxArch::Volta,
                0,
                0x50,
                &[0xbb; 8],
                false,
                &mut |_| {}
            ),
            Err(NV_ERR_INVALID_DATA)
        );
        assert_eq!(
            sink.txns,
            std::vec![
                (0x50, DP_AUX_CTRL_CMD_MOTWR, false, 7),
                (0x50, DP_AUX_CTRL_CMD_MOTREQWSTAT, true, 0),
                (0x50, DP_AUX_CTRL_CMD_I2CWR, true, 0),
            ]
        );

        // Native AUX write ACK ignores REPLY_M (no M byte in native AUX ACK) and returns full len.
        sink.wr_defer_left = 0;
        sink.partial_wr_m = Some(2);
        assert_eq!(
            dp_aux_write(&mut sink, 0, 0x00100, &[1, 2, 3, 4, 5], &mut |_| {}),
            Ok(5)
        );

        // 8) DpAuxI2cSession / i2c_over_aux_write_then_read carries MOT ownership across calls:
        //    pre-submission error on the chained read sends STOP and preserves original error,
        //    whereas standalone pre-submission read failure emits NO unsolicited STOP.
        let mut chained = MockBar0::new();
        chained
            .set(base + DP_AUX_STAT, DP_AUX_STAT_HPD_STATUS | 1)
            .set_read_only(base + DP_AUX_CTRL)
            // Write uses stat reads 1 & 2; chained read fails on pre_stat read 3.
            .push_reads(
                base + DP_AUX_STAT,
                &[DP_AUX_STAT_HPD_STATUS | 1, DP_AUX_STAT_HPD_STATUS | 1],
            )
            .push_read(base + DP_AUX_STAT, Err(NvStatus(0x57)));
        let mut rbuf = [0u8; 4];
        assert_eq!(
            i2c_over_aux_write_then_read(
                &mut chained,
                DpAuxArch::Volta,
                0,
                0x50,
                &[0x00],
                &mut rbuf,
                &mut |_| {}
            ),
            Err(NvStatus(0x57))
        );
        assert_eq!(
            chained
                .writes_to(base + DP_AUX_CTRL)
                .into_iter()
                .filter(|&v| is_stop_trigger(v))
                .count(),
            1
        );
        assert_eq!(chained.last_write(base + DP_AUX_ADDR), Some(0x50));

        // Standalone read failing on pre_stat read 1 (no open session) -> NO unsolicited STOP!
        let mut standalone = MockBar0::new();
        standalone
            .set(base + DP_AUX_STAT, DP_AUX_STAT_HPD_STATUS | 1)
            .set_read_only(base + DP_AUX_CTRL)
            .push_read(base + DP_AUX_STAT, Err(NvStatus(0x57)));
        assert_eq!(
            i2c_over_aux_read(
                &mut standalone,
                DpAuxArch::Volta,
                0,
                0x50,
                &mut rbuf,
                false,
                &mut |_| {}
            ),
            Err(NvStatus(0x57))
        );
        assert!(standalone
            .writes_to(base + DP_AUX_CTRL)
            .into_iter()
            .all(|v| !is_stop_trigger(v)));

        // 9) Overlong read reply (REPLY_M > dst.len()) is rejected before copying DATA_IN.
        let mut overlong = MockBar0::new();
        overlong
            .set(base + DP_AUX_STAT, DP_AUX_STAT_HPD_STATUS | 7)
            .set(base + DP_AUX_DATA_IN_0, 0x1122_3344)
            .set_read_only(base + DP_AUX_CTRL);
        let mut six = [0xeeu8; 6];
        assert_eq!(
            dp_aux_read(&mut overlong, 0, 0x00202, &mut six, &mut |_| {}),
            Err(NV_ERR_INVALID_DATA)
        );
        assert_eq!(six, [0xee; 6]);
        assert!(!overlong.reads.contains(&(base + DP_AUX_DATA_IN_0)));

        // 10) Failed DpAuxI2cSession::stop retains open_addr on both pre-submission and
        //     post-submission errors so a retry actually issues STOP when hardware recovers.
        let mut retry_io = MockBar0::new();
        retry_io
            .set(base + DP_AUX_STAT, DP_AUX_STAT_HPD_STATUS)
            .set_w1c(base + DP_AUX_STAT, u32::MAX)
            .set_read_only(base + DP_AUX_CTRL);
        let mut sess = DpAuxI2cSession::new(DpAuxArch::Volta, 0);
        assert_eq!(
            sess.write(&mut retry_io, 0x50, &[0x00], true, &mut |_| {}),
            Ok(1)
        );
        assert!(sess.is_open());
        // Pre-submission failure for BOTH explicit STOP and fallback STOP: open_addr stays set!
        retry_io
            .push_read(base + DP_AUX_STAT, Err(NvStatus(0x58)))
            .push_read(base + DP_AUX_STAT, Err(NvStatus(0x59)));
        assert_eq!(sess.stop(&mut retry_io, &mut |_| {}), Err(NvStatus(0x58)));
        assert!(sess.is_open());
        // Post-submission STOP error (TIMEOUT bit 8): open_addr STILL stays set!
        retry_io
            .push_read(base + DP_AUX_STAT, Ok(DP_AUX_STAT_HPD_STATUS))
            .push_read(
                base + DP_AUX_STAT,
                Ok(DP_AUX_STAT_HPD_STATUS | DP_AUX_STAT_TIMEOUT),
            );
        assert_eq!(sess.stop(&mut retry_io, &mut |_| {}), Err(NV_ERR_TIMEOUT));
        assert!(sess.is_open());
        // Once hardware recovers, retry stop() submits STOP and clears ownership!
        retry_io.clear_logs();
        assert_eq!(sess.stop(&mut retry_io, &mut |_| {}), Ok(()));
        assert!(!sess.is_open());
        assert_eq!(
            retry_io
                .writes_to(base + DP_AUX_CTRL)
                .into_iter()
                .filter(|&v| is_stop_trigger(v))
                .count(),
            1
        );

        // 11) Unresolved partial MOT write blocks subsequent session.read() (MOTRD) until
        //     session.stop() confirms closure!
        let mut p_block = MockBar0::new();
        p_block
            .set(base + DP_AUX_STAT, DP_AUX_STAT_HPD_STATUS)
            .set_read_only(base + DP_AUX_CTRL)
            // Write chunk pre_stat + partial reply M=1 on 2-byte write; then STOP + fallback fail!
            .push_reads(
                base + DP_AUX_STAT,
                &[DP_AUX_STAT_HPD_STATUS, DP_AUX_STAT_HPD_STATUS | 1],
            )
            .push_read(base + DP_AUX_STAT, Err(NvStatus(0x5a)))
            .push_read(base + DP_AUX_STAT, Err(NvStatus(0x5b)));
        let mut p_sess = DpAuxI2cSession::new(DpAuxArch::Volta, 0);
        assert_eq!(
            p_sess.write(&mut p_block, 0x50, &[0x01, 0x02], true, &mut |_| {}),
            Err(NV_ERR_INVALID_DATA)
        );
        assert!(p_sess.is_open());
        assert!(p_sess.needs_stop_recovery());
        p_block.clear_logs();
        assert_eq!(
            p_sess.read(&mut p_block, 0x50, &mut rbuf, false, &mut |_| {}),
            Err(NV_ERR_INVALID_STATE)
        );
        assert!(p_block.writes.is_empty());
        assert_eq!(p_sess.stop(&mut p_block, &mut |_| {}), Ok(()));
        assert!(!p_sess.is_open());
        assert!(!p_sess.needs_stop_recovery());

        // 12) Fallback STOP observing GPU loss (0xFFFF_FFFF) clears ownership and propagates
        //     NV_ERR_GPU_IS_LOST instead of masking it as NV_ERR_INVALID_DATA.
        let mut fb_lost = MockBar0::new();
        fb_lost
            .set(base + DP_AUX_STAT, u32::MAX)
            .set_read_only(base + DP_AUX_CTRL)
            .push_reads(
                base + DP_AUX_STAT,
                &[DP_AUX_STAT_HPD_STATUS, DP_AUX_STAT_HPD_STATUS | 1],
            )
            .push_read(base + DP_AUX_STAT, Err(NvStatus(0x5c)));
        let mut fb_sess = DpAuxI2cSession::new(DpAuxArch::Volta, 0);
        assert_eq!(
            fb_sess.write(&mut fb_lost, 0x50, &[0x01, 0x02], true, &mut |_| {}),
            Err(NV_ERR_GPU_IS_LOST)
        );
        assert!(!fb_sess.is_open());
        assert!(!fb_sess.needs_stop_recovery());

        // 13) Unconfirmed abort STOP after exhausted I2C_WRITE_STATUS_UPDATE retries blocks
        //     subsequent read()/write() until stop() succeeds, while a fully ACKed mot=true
        //     write still permits repeated START read().
        let mut defer_io = MockBar0::new();
        defer_io
            .set(base + DP_AUX_STAT, DP_AUX_STAT_HPD_STATUS)
            .set_w1c(base + DP_AUX_STAT, u32::MAX)
            .set_read_only(base + DP_AUX_CTRL);
        // 1 pre_stat read, then 1 initial MOTWR + 8 MOTREQWSTAT polls all returning I2CDEFER
        // (-> NV_ERR_TIMEOUT), then abort STOP pre_stat fails -> retains open_addr + recovery!
        defer_io.push_read(base + DP_AUX_STAT, Ok(DP_AUX_STAT_HPD_STATUS));
        for _ in 0..=DP_AUX_MAX_DEFER_RETRIES {
            defer_io.push_read(
                base + DP_AUX_STAT,
                Ok(DP_AUX_STAT_HPD_STATUS
                    | (DP_AUX_STAT_REPLY_I2CDEFER << DP_AUX_STAT_REPLY_SHIFT)),
            );
        }
        defer_io.push_read(base + DP_AUX_STAT, Err(NvStatus(0x5d)));
        let mut defer_sess = DpAuxI2cSession::new(DpAuxArch::Volta, 0);
        assert_eq!(
            defer_sess.write(&mut defer_io, 0x50, &[0x01, 0x02], true, &mut |_| {}),
            Err(NV_ERR_TIMEOUT)
        );
        assert!(defer_sess.is_open());
        assert!(defer_sess.needs_stop_recovery());
        defer_io.clear_logs();
        assert_eq!(
            defer_sess.read(&mut defer_io, 0x50, &mut rbuf, false, &mut |_| {}),
            Err(NV_ERR_INVALID_STATE)
        );
        assert!(defer_io.writes.is_empty());
        assert_eq!(defer_sess.stop(&mut defer_io, &mut |_| {}), Ok(()));
        assert!(!defer_sess.is_open());
        assert!(!defer_sess.needs_stop_recovery());

        // Repeated START after a fully ACKed write(mot=true) stays allowed.
        let mut rs_io = MockBar0::new();
        rs_io
            .set(base + DP_AUX_STAT, DP_AUX_STAT_HPD_STATUS | 1)
            .set_read_only(base + DP_AUX_CTRL);
        assert_eq!(
            defer_sess.write(&mut rs_io, 0x50, &[0x00], true, &mut |_| {}),
            Ok(1)
        );
        assert!(defer_sess.is_open() && !defer_sess.needs_stop_recovery());
        let mut one = [0u8; 1];
        assert_eq!(
            defer_sess.read(&mut rs_io, 0x50, &mut one, false, &mut |_| {}),
            Ok(1)
        );
        assert!(!defer_sess.is_open());

        // 14) Stateless one-shot wrappers return STATE_IN_USE when STOP fails recoverably
        //     (distinguishing unconfirmed bus closure from cleanly closed NV_ERR_INVALID_DATA).
        let mut os_wr = MockBar0::new();
        os_wr
            .set(base + DP_AUX_STAT, DP_AUX_STAT_HPD_STATUS)
            .set_read_only(base + DP_AUX_CTRL)
            .push_reads(
                base + DP_AUX_STAT,
                &[DP_AUX_STAT_HPD_STATUS, DP_AUX_STAT_HPD_STATUS | 1],
            )
            .push_read(base + DP_AUX_STAT, Err(NvStatus(0x5e)))
            .push_read(base + DP_AUX_STAT, Err(NvStatus(0x5f)));
        assert_eq!(
            i2c_over_aux_write(
                &mut os_wr,
                DpAuxArch::Volta,
                0,
                0x50,
                &[0x01, 0x02],
                false,
                &mut |_| {}
            ),
            Err(NvStatus::STATE_IN_USE)
        );

        let mut os_comb = MockBar0::new();
        os_comb
            .set(base + DP_AUX_STAT, DP_AUX_STAT_HPD_STATUS | 1)
            .set_w1c(base + DP_AUX_STAT, u32::MAX)
            .set_read_only(base + DP_AUX_CTRL)
            // Write OK (2 reads), read 1 byte OK (2 reads), final STOP times out (2 reads)!
            .push_reads(
                base + DP_AUX_STAT,
                &[
                    DP_AUX_STAT_HPD_STATUS,
                    DP_AUX_STAT_HPD_STATUS | 1,
                    DP_AUX_STAT_HPD_STATUS,
                    DP_AUX_STAT_HPD_STATUS | 1,
                    DP_AUX_STAT_HPD_STATUS,
                    DP_AUX_STAT_HPD_STATUS | DP_AUX_STAT_TIMEOUT,
                ],
            );
        assert_eq!(
            i2c_over_aux_write_then_read(
                &mut os_comb,
                DpAuxArch::Volta,
                0,
                0x50,
                &[0x00],
                &mut one,
                &mut |_| {}
            ),
            Err(NvStatus::STATE_IN_USE)
        );
    }

    #[test]
    fn raw_aux_mot_session_recovers_failed_continuation_and_edid_budget_bounds_slow_sink() {
        let base = DpAuxArch::Volta.port_base(0).unwrap();

        // 1) Persistent raw MOT session: MOT=1 write to 0x50 succeeds, then continuation read
        //    fails BEFORE submission (CTRL busy / read error). `exec_raw_step` MUST issue STOP
        //    to the saved address 0x50; if STOP also fails recoverably, it MUST return
        //    STATE_IN_USE and retain `needs_stop_recovery` until a later step confirms STOP.
        let mut io = MockBar0::new();
        io.set(base + DP_AUX_STAT, DP_AUX_STAT_HPD_STATUS | 1)
            .set_w1c(base + DP_AUX_STAT, u32::MAX)
            .set_read_only(base + DP_AUX_CTRL)
            // Step 1 (MOT=1 write): pre-check OK, completion OK (1 byte written).
            .push_reads(
                base + DP_AUX_STAT,
                &[DP_AUX_STAT_HPD_STATUS, DP_AUX_STAT_HPD_STATUS | 1],
            )
            // Step 2 (MOT=0 read): pre-submission read fails -> abort STOP fails recoverably!
            .push_read(base + DP_AUX_STAT, Err(NvStatus(0x5e)))
            .push_read(base + DP_AUX_STAT, Err(NvStatus(0x5f)))
            // Step 3 (retry): STOP succeeds cleanly!
            .push_reads(
                base + DP_AUX_STAT,
                &[DP_AUX_STAT_HPD_STATUS, DP_AUX_STAT_HPD_STATUS | 1],
            );

        let mut sess = DpAuxI2cSession::new(DpAuxArch::Volta, 0);
        assert_eq!(
            sess.exec_raw_step(&mut io, 0x50, None, Some(&[0x00]), true, &mut |_| {}),
            Ok(1)
        );
        assert!(sess.is_open());
        assert!(!sess.needs_stop_recovery());

        let mut buf = [0u8; 4];
        assert_eq!(
            sess.exec_raw_step(&mut io, 0x50, Some(&mut buf), None, false, &mut |_| {}),
            Err(NvStatus::STATE_IN_USE)
        );
        assert!(sess.is_open());
        assert!(sess.needs_stop_recovery());

        // Next call confirms STOP closure on saved address 0x50 and clears recovery state.
        assert_eq!(
            sess.exec_raw_step(&mut io, 0x50, None, Some(&[]), false, &mut |_| {}),
            Ok(0)
        );
        assert!(!sess.is_open());
        assert!(!sess.needs_stop_recovery());

        // 2) Pathological 1-byte-per-reply + empty-reply EDID sink MUST be capped by the shared
        //    `DpAuxBudget` across `dp_aux_read_edid` (emitting bounded STOP and returning
        //    `NV_ERR_TIMEOUT` well within `DP_AUX_EDID_MAX_BUDGET_US`), rather than looping for
        //    thousands of AUX transactions / multiple seconds.
        struct SlowEdidIo {
            base: u32,
            last_ctrl: u32,
            last_addr: u32,
            txn_count: u32,
            stop_seen: bool,
            reply_phase: u8,
        }
        impl RegisterIo for SlowEdidIo {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                if offset == self.base + DP_AUX_STAT {
                    let cmd = self.last_ctrl & DP_AUX_CTRL_CMD_MASK;
                    if cmd == DP_AUX_CTRL_CMD_MOTWR {
                        return Ok(DP_AUX_STAT_HPD_STATUS | 1);
                    }
                    if cmd == DP_AUX_CTRL_CMD_I2CRD || cmd == DP_AUX_CTRL_CMD_I2CWR {
                        return Ok(DP_AUX_STAT_HPD_STATUS);
                    }
                    if cmd == DP_AUX_CTRL_CMD_MOTRD {
                        // Alternate 4 empty replies then a 1-byte reply so per-packet
                        // `empty_reads` alone would keep resetting forever.
                        let p = self.reply_phase;
                        self.reply_phase = (self.reply_phase + 1) % 5;
                        return if p == 4 {
                            Ok(DP_AUX_STAT_HPD_STATUS | 1)
                        } else {
                            Ok(DP_AUX_STAT_HPD_STATUS)
                        };
                    }
                    return Ok(DP_AUX_STAT_HPD_STATUS);
                }
                if offset == self.base + DP_AUX_CTRL {
                    return Ok(0);
                }
                Ok(0xaa55_aa55)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                if offset == self.base + DP_AUX_ADDR {
                    self.last_addr = value;
                } else if offset == self.base + DP_AUX_CTRL
                    && (value & DP_AUX_CTRL_TRANSACTREQ) != 0
                {
                    self.last_ctrl = value;
                    self.txn_count += 1;
                    let cmd = value & DP_AUX_CTRL_CMD_MASK;
                    if (cmd == DP_AUX_CTRL_CMD_I2CRD || cmd == DP_AUX_CTRL_CMD_I2CWR)
                        && (value & DP_AUX_CTRL_ADDRESS_ONLY) != 0
                        && self.last_addr == u32::from(DDC_EDID_I2C_ADDR)
                    {
                        self.stop_seen = true;
                    }
                }
                Ok(())
            }
        }
        let mut slow_io = SlowEdidIo {
            base,
            last_ctrl: 0,
            last_addr: 0,
            txn_count: 0,
            stop_seen: false,
            reply_phase: 0,
        };
        let mut total_delay_us = 0u32;
        let mut blocks = [[0u8; EDID_BLOCK_LEN]; 4];
        let err = dp_aux_read_edid(&mut slow_io, DpAuxArch::Volta, 0, &mut blocks, &mut |us| {
            total_delay_us = total_delay_us.saturating_add(us)
        });
        assert_eq!(err, Err(NV_ERR_TIMEOUT));
        assert!(
            slow_io.stop_seen,
            "budget expiry must emit bounded I2C STOP"
        );
        assert!(
            slow_io.txn_count <= DP_AUX_EDID_MAX_TXNS + 2,
            "txn_count={} exceeded budget",
            slow_io.txn_count
        );
        assert!(
            total_delay_us <= DP_AUX_EDID_MAX_BUDGET_US + DP_AUX_DEFER_DELAY_US,
            "total_delay_us={} exceeded budget",
            total_delay_us
        );
    }

    #[test]
    fn round9_budget_enforced_in_retry_and_poll_loops_and_recovery_dispatches_target_slave() {
        let base = DpAuxArch::Volta.port_base(0).unwrap();

        // 1) Item #6: `DpAuxBudget::new(500, 1)` allows an immediate ACK (with final STOP still
        //    running from the separate reserved STOP allowance), stops immediately on DEFER
        //    without sleeping or retrying, and stops immediately on poll wait without sleeping!
        {
            let mut io = MockBar0::new();
            io.set(base + DP_AUX_STAT, DP_AUX_STAT_HPD_STATUS | 1)
                .set_w1c(base + DP_AUX_STAT, u32::MAX)
                .set_read_only(base + DP_AUX_CTRL);
            let mut sess = DpAuxI2cSession::new(DpAuxArch::Volta, 0);
            let mut budget = DpAuxBudget::new(500, 1);
            let mut delays = 0u32;
            let mut out = [0u8; 1];
            assert_eq!(
                sess.read_budgeted(&mut io, 0x50, &mut out, false, &mut budget, &mut |us| {
                    delays += us;
                }),
                Ok(1)
            );
            assert_eq!(delays, 0, "immediate ACK must succeed with 0 delay");
            assert!(!sess.is_open(), "final STOP must run from STOP reserve");
            assert!(budget.is_exhausted(), "main budget consumed by 1 txn");
        }

        // 1b) DEFER on read/write with `DpAuxBudget::new(500, 1)`: 0 DEFER sleeps, 0 retry
        //     submissions, and abort STOP still runs from STOP reserve cleanly closing the session.
        {
            struct DeferOnceIo {
                base: u32,
                last_ctrl: u32,
                data_submits: u32,
                stop_submits: u32,
            }
            impl RegisterIo for DeferOnceIo {
                fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                    if offset == self.base + DP_AUX_CTRL {
                        return Ok(0);
                    }
                    if offset == self.base + DP_AUX_STAT {
                        if (self.last_ctrl & DP_AUX_CTRL_ADDRESS_ONLY) != 0 {
                            return Ok(DP_AUX_STAT_HPD_STATUS);
                        }
                        return Ok(DP_AUX_STAT_HPD_STATUS
                            | (DP_AUX_STAT_REPLY_I2CDEFER << DP_AUX_STAT_REPLY_SHIFT));
                    }
                    Ok(0)
                }
                fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                    if offset == self.base + DP_AUX_CTRL && (value & DP_AUX_CTRL_TRANSACTREQ) != 0 {
                        self.last_ctrl = value;
                        if (value & DP_AUX_CTRL_ADDRESS_ONLY) != 0 {
                            self.stop_submits += 1;
                        } else {
                            self.data_submits += 1;
                        }
                    }
                    Ok(())
                }
            }
            for is_write in [false, true] {
                let mut io = DeferOnceIo {
                    base,
                    last_ctrl: 0,
                    data_submits: 0,
                    stop_submits: 0,
                };
                let mut sess = DpAuxI2cSession::new(DpAuxArch::Volta, 0);
                let mut budget = DpAuxBudget::new(500, 1);
                let mut delays = 0u32;
                let res = if is_write {
                    sess.write_budgeted(&mut io, 0x50, &[0x00], false, &mut budget, &mut |us| {
                        delays += us;
                    })
                } else {
                    let mut buf = [0u8; 4];
                    sess.read_budgeted(&mut io, 0x50, &mut buf, false, &mut budget, &mut |us| {
                        delays += us;
                    })
                };
                assert_eq!(res, Err(NV_ERR_TIMEOUT));
                assert_eq!(
                    io.data_submits, 1,
                    "DEFER retry must not submit when exhausted"
                );
                assert_eq!(delays, 0, "DEFER sleep must not execute when exhausted");
                assert_eq!(io.stop_submits, 1, "abort STOP must run from STOP reserve");
                assert!(!sess.is_open());
                assert!(!sess.needs_stop_recovery());
            }
        }

        // 1c) Poll wait with `DpAuxBudget::new(500, 1)`: TRANSACTREQ stays set -> stops before
        //     first 10 us poll delay (0 delays), then abort STOP still runs from STOP reserve!
        {
            struct BusyPollIo {
                base: u32,
                in_stop: bool,
                stop_submits: u32,
            }
            impl RegisterIo for BusyPollIo {
                fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                    if offset == self.base + DP_AUX_CTRL {
                        return Ok(if self.in_stop {
                            0
                        } else {
                            DP_AUX_CTRL_TRANSACTREQ
                        });
                    }
                    if offset == self.base + DP_AUX_STAT {
                        return Ok(DP_AUX_STAT_HPD_STATUS);
                    }
                    Ok(0)
                }
                fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                    if offset == self.base + DP_AUX_CTRL
                        && (value & DP_AUX_CTRL_TRANSACTREQ) != 0
                        && (value & DP_AUX_CTRL_ADDRESS_ONLY) != 0
                    {
                        self.in_stop = true;
                        self.stop_submits += 1;
                    }
                    Ok(())
                }
            }
            let mut io = BusyPollIo {
                base,
                in_stop: false,
                stop_submits: 0,
            };
            let mut sess = DpAuxI2cSession::new(DpAuxArch::Volta, 0);
            let mut budget = DpAuxBudget::new(500, 1);
            let mut delays = 0u32;
            let mut buf = [0u8; 4];
            assert_eq!(
                sess.read_budgeted(&mut io, 0x50, &mut buf, false, &mut budget, &mut |us| {
                    delays += us;
                }),
                Err(NV_ERR_TIMEOUT)
            );
            assert_eq!(
                delays, 0,
                "poll wait must stop before delay_us when exhausted"
            );
            assert_eq!(
                io.stop_submits, 1,
                "abort STOP must still run from STOP reserve"
            );
            assert!(!sess.is_open());
        }

        // 1d) STOP itself is also bounded by its separate reserve (`stop_txns = 1`, `stop_us = 500`):
        //     if the sink DEFERs STOP forever, STOP stops after 1 attempt with 0 DEFER sleeps and
        //     leaves `needs_stop_recovery = true`.
        {
            struct AlwaysDeferIo {
                base: u32,
                stop_submits: u32,
            }
            impl RegisterIo for AlwaysDeferIo {
                fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                    if offset == self.base + DP_AUX_CTRL {
                        return Ok(0);
                    }
                    if offset == self.base + DP_AUX_STAT {
                        return Ok(DP_AUX_STAT_HPD_STATUS
                            | (DP_AUX_STAT_REPLY_I2CDEFER << DP_AUX_STAT_REPLY_SHIFT));
                    }
                    Ok(0)
                }
                fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                    if offset == self.base + DP_AUX_CTRL
                        && (value & DP_AUX_CTRL_TRANSACTREQ) != 0
                        && (value & DP_AUX_CTRL_ADDRESS_ONLY) != 0
                    {
                        self.stop_submits += 1;
                    }
                    Ok(())
                }
            }
            let mut io = AlwaysDeferIo {
                base,
                stop_submits: 0,
            };
            let mut sess = DpAuxI2cSession::new(DpAuxArch::Volta, 0);
            let mut budget = DpAuxBudget::new_with_stop(500, 1, 500, 1);
            let mut delays = 0u32;
            let mut buf = [0u8; 4];
            assert_eq!(
                sess.read_budgeted(&mut io, 0x50, &mut buf, false, &mut budget, &mut |us| {
                    delays += us;
                }),
                Err(NV_ERR_TIMEOUT)
            );
            assert_eq!(io.stop_submits, 1, "STOP must stop after its own reserve");
            assert_eq!(
                delays, 0,
                "STOP DEFER sleep must stop when STOP reserve exhausted"
            );
            assert!(sess.needs_stop_recovery());
        }

        // 2) Item #7: After failed MOT to slave 0x50 leaves `needs_stop_recovery = true`, a
        //    non-MOT address-only probe to a DIFFERENT slave 0x52 MUST first send STOP to 0x50,
        //    then dispatch the requested address-only probe to 0x52 and return 0x52's NACK
        //    (`NV_ERR_INVALID_DATA`) rather than returning `Ok(0)` from 0x50's recovery STOP!
        {
            struct RecoveryProbeIo {
                base: u32,
                last_addr: u32,
                addrs_submitted: std::vec::Vec<u32>,
                fail_next_stat: u8,
            }
            impl RegisterIo for RecoveryProbeIo {
                fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                    if offset == self.base + DP_AUX_CTRL {
                        return Ok(0);
                    }
                    if offset == self.base + DP_AUX_STAT {
                        if self.fail_next_stat > 0 {
                            self.fail_next_stat -= 1;
                            return Err(NvStatus(0x5e));
                        }
                        if self.last_addr == 0x52 {
                            return Ok(DP_AUX_STAT_HPD_STATUS
                                | (DP_AUX_STAT_REPLY_I2CNACK << DP_AUX_STAT_REPLY_SHIFT));
                        }
                        return Ok(DP_AUX_STAT_HPD_STATUS | 1);
                    }
                    Ok(0)
                }
                fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                    if offset == self.base + DP_AUX_ADDR {
                        self.last_addr = value;
                    } else if offset == self.base + DP_AUX_CTRL
                        && (value & DP_AUX_CTRL_TRANSACTREQ) != 0
                    {
                        self.addrs_submitted.push(self.last_addr);
                    }
                    Ok(())
                }
            }
            let mut io = RecoveryProbeIo {
                base,
                last_addr: 0,
                addrs_submitted: std::vec::Vec::new(),
                fail_next_stat: 0,
            };
            let mut sess = DpAuxI2cSession::new(DpAuxArch::Volta, 0);
            // Open MOT session on 0x50.
            assert_eq!(
                sess.exec_raw_step(&mut io, 0x50, None, Some(&[0x00]), true, &mut |_| {}),
                Ok(1)
            );
            // Fail continuation + abort STOP so `needs_stop_recovery = true` on 0x50.
            io.fail_next_stat = 2;
            let mut buf = [0u8; 1];
            assert_eq!(
                sess.exec_raw_step(&mut io, 0x50, Some(&mut buf), None, false, &mut |_| {}),
                Err(NvStatus::STATE_IN_USE)
            );
            assert!(sess.needs_stop_recovery());
            io.addrs_submitted.clear();

            // Non-MOT address-only probe to absent slave 0x52: must STOP 0x50 then probe 0x52
            // and return 0x52's NACK (`NV_ERR_INVALID_DATA`), NOT `Ok(0)`.
            assert_eq!(
                sess.exec_raw_step(&mut io, 0x52, None, Some(&[]), false, &mut |_| {}),
                Err(NV_ERR_INVALID_DATA)
            );
            assert_eq!(io.addrs_submitted.as_slice(), &[0x50, 0x52]);
            assert!(!sess.is_open());
            assert!(!sess.needs_stop_recovery());
        }

        // 3) Round 10 Item #7: Multi-block budgeted EDID read spanning >8 blocks (12 blocks)
        //    MUST refill the per-cleanup STOP reserve on each independent block so all 12 blocks
        //    succeed under one shared `DpAuxBudget::for_edid()`.
        {
            struct MultiBlockEdidIo {
                base: u32,
                last_ctrl: u32,
                last_addr: u32,
                last_data_out0: u8,
                cur_seg: u8,
                cur_off: u8,
                stop_count: u32,
            }
            impl RegisterIo for MultiBlockEdidIo {
                fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                    if offset == self.base + DP_AUX_CTRL {
                        return Ok(0);
                    }
                    if offset == self.base + DP_AUX_STAT {
                        let cmd = self.last_ctrl & DP_AUX_CTRL_CMD_MASK;
                        if (self.last_ctrl & DP_AUX_CTRL_ADDRESS_ONLY) != 0 {
                            return Ok(DP_AUX_STAT_HPD_STATUS);
                        }
                        if cmd == DP_AUX_CTRL_CMD_MOTWR {
                            return Ok(DP_AUX_STAT_HPD_STATUS | 1);
                        }
                        if cmd == DP_AUX_CTRL_CMD_MOTRD {
                            return Ok(DP_AUX_STAT_HPD_STATUS | 16);
                        }
                        return Ok(DP_AUX_STAT_HPD_STATUS);
                    }
                    if offset >= self.base + DP_AUX_DATA_IN_0
                        && offset <= self.base + DP_AUX_DATA_IN_0 + 12
                    {
                        let blk_id = self.cur_seg * 2 + (self.cur_off / 128);
                        return Ok(u32::from_le_bytes([blk_id; 4]));
                    }
                    Ok(0)
                }
                fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                    if offset == self.base + DP_AUX_ADDR {
                        self.last_addr = value;
                    } else if offset == self.base + DP_AUX_DATA_OUT_0 {
                        self.last_data_out0 = (value & 0xff) as u8;
                    } else if offset == self.base + DP_AUX_CTRL
                        && (value & DP_AUX_CTRL_TRANSACTREQ) != 0
                    {
                        self.last_ctrl = value;
                        let cmd = value & DP_AUX_CTRL_CMD_MASK;
                        if (value & DP_AUX_CTRL_ADDRESS_ONLY) != 0 {
                            self.stop_count += 1;
                            self.cur_seg = 0;
                        } else if cmd == DP_AUX_CTRL_CMD_MOTWR {
                            if self.last_addr == u32::from(DDC_SEGMENT_I2C_ADDR) {
                                self.cur_seg = self.last_data_out0;
                            } else if self.last_addr == u32::from(DDC_EDID_I2C_ADDR) {
                                self.cur_off = self.last_data_out0;
                            }
                        }
                    }
                    Ok(())
                }
            }
            let mut io = MultiBlockEdidIo {
                base,
                last_ctrl: 0,
                last_addr: 0,
                last_data_out0: 0,
                cur_seg: 0,
                cur_off: 0,
                stop_count: 0,
            };
            let mut sess = DpAuxI2cSession::new(DpAuxArch::Volta, 0);
            let mut budget = DpAuxBudget::for_edid();
            let mut blk = [0u8; EDID_BLOCK_LEN];
            for bidx in 0u8..12 {
                assert_eq!(
                    dp_aux_read_edid_block_budgeted_with_session(
                        &mut io,
                        &mut sess,
                        bidx,
                        &mut blk,
                        &mut budget,
                        &mut |_| {}
                    ),
                    Ok(()),
                    "EDID block {bidx} failed unexpectedly"
                );
                assert_eq!(blk[0], bidx);
                assert!(!sess.is_open());
                assert!(!sess.needs_stop_recovery());
            }
            assert_eq!(io.stop_count, 12);
        }

        // 4) Round 11: `reset_for_new_sink_budgeted` pulses `DP_AUX_CTRL_RESET`, clears stale
        //    `DP_AUX_STAT` errors, and retires a stuck session WITHOUT issuing an I2C-over-AUX
        //    transaction to the old sink's address; fails closed when the host AUX engine stays
        //    busy past its STOP budget, and clears on `NV_ERR_GPU_IS_LOST`.
        {
            struct ResetTestIo {
                base: u32,
                busy_polls_left: u32,
                lost: bool,
                reset_asserted: bool,
                reset_deasserted: bool,
                transact_submitted: bool,
                err_cleared: bool,
            }
            impl RegisterIo for ResetTestIo {
                fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                    if self.lost {
                        return Ok(u32::MAX);
                    }
                    if offset == self.base + DP_AUX_CTRL {
                        if self.busy_polls_left > 0 {
                            self.busy_polls_left -= 1;
                            return Ok(DP_AUX_CTRL_TRANSACTREQ);
                        }
                        return Ok(0);
                    }
                    if offset == self.base + DP_AUX_STAT {
                        let errs = if self.err_cleared {
                            0
                        } else {
                            DP_AUX_STAT_TIMEOUT
                        };
                        return Ok(DP_AUX_STAT_HPD_STATUS | errs);
                    }
                    Ok(0)
                }
                fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                    if offset == self.base + DP_AUX_CTRL {
                        if (value & DP_AUX_CTRL_RESET) != 0 {
                            self.reset_asserted = true;
                        } else if self.reset_asserted {
                            self.reset_deasserted = true;
                        }
                        if (value & DP_AUX_CTRL_TRANSACTREQ) != 0 {
                            self.transact_submitted = true;
                        }
                    } else if offset == self.base + DP_AUX_STAT
                        && (value & DP_AUX_STAT_TIMEOUT) != 0
                    {
                        self.err_cleared = true;
                    }
                    Ok(())
                }
            }

            let mut sess = DpAuxI2cSession {
                arch: DpAuxArch::Volta,
                port: 0,
                open_addr: Some(DDC_SEGMENT_I2C_ADDR),
                needs_stop_recovery: true,
            };
            // Busy past STOP reserve -> fails closed (`NV_ERR_TIMEOUT`) and keeps session retained.
            let mut busy_io = ResetTestIo {
                base,
                busy_polls_left: 100,
                lost: false,
                reset_asserted: false,
                reset_deasserted: false,
                transact_submitted: false,
                err_cleared: false,
            };
            let mut small_budget = DpAuxBudget::new_with_stop(1000, 4, 20, 1);
            assert_eq!(
                sess.reset_for_new_sink_budgeted(&mut busy_io, &mut small_budget, &mut |_| {}),
                Err(NV_ERR_TIMEOUT)
            );
            assert!(sess.is_open() && sess.needs_stop_recovery());
            assert!(!busy_io.transact_submitted);

            // Clean idle reset -> clears session without issuing any TRANSACTREQ to 0x30.
            let mut idle_io = ResetTestIo {
                base,
                busy_polls_left: 0,
                lost: false,
                reset_asserted: false,
                reset_deasserted: false,
                transact_submitted: false,
                err_cleared: false,
            };
            let mut budget = DpAuxBudget::for_edid();
            assert_eq!(
                sess.reset_for_new_sink_budgeted(&mut idle_io, &mut budget, &mut |_| {}),
                Ok(())
            );
            assert!(idle_io.reset_asserted && idle_io.reset_deasserted);
            assert!(idle_io.err_cleared);
            assert!(!idle_io.transact_submitted);
            assert!(!sess.is_open() && !sess.needs_stop_recovery());

            // GPU loss clears session and propagates `NV_ERR_GPU_IS_LOST`.
            let mut lost_sess = DpAuxI2cSession {
                arch: DpAuxArch::Volta,
                port: 0,
                open_addr: Some(DDC_SEGMENT_I2C_ADDR),
                needs_stop_recovery: true,
            };
            let mut lost_io = ResetTestIo {
                base,
                busy_polls_left: 0,
                lost: true,
                reset_asserted: false,
                reset_deasserted: false,
                transact_submitted: false,
                err_cleared: false,
            };
            assert_eq!(
                lost_sess.reset_for_new_sink_budgeted(&mut lost_io, &mut budget, &mut |_| {}),
                Err(NV_ERR_GPU_IS_LOST)
            );
            assert!(!lost_sess.is_open() && !lost_sess.needs_stop_recovery());
        }
    }
}
