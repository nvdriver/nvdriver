//! Maxwell/Pascal EVO (`v02_01` / `v02_05` / `v02_08`) display engine (`PDISP`) hardware
//! register map, `DisplayInstanceMemory` codec, channel-control bring-up state machines,
//! and armed core head-geometry readout.
//!
//! Evidence sources:
//! - `[D]` Static REA of NVIDIA 580.178.04 `nv-kernel.o_binary` (`_nv040092rm`, `_nv040093rm`,
//!   `_nv040098rm`, `_nv040099rm`, `_nv040108rm`, matching `gpu::display::display_channels`).
//! - `[O]` Stock `580.196.07` cold-boot and warm-modeset BAR0 mmiotraces on a real Zotac
//!   GeForce GTX 1070 AMP Extreme (`GP104`, `10de:1b81`, EVO `v02_08`):
//!   - `NV_PDISP_CLASSES` (`0x610000`) = `0x987d_0280`
//!   - `NV_PDISP_DSI_INST_MEM0` (`0x610010`) = `0x01ff_fe09` (`0x1_fffe_0000` top-of-VRAM, `VID_MEM | VALID`)
//!   - `NV_PDISP_DSI_HW_SYS_CAP` (`0x610018`) = `0x0208_0000` (`v02_08`)
//!   - `NV_PDISP_DSI_SYS_CAP` (`0x612004`) = `0x3070_0f0f` (4 heads, 4 SORs)
//!   - `NV_PDISP_CHNCTL_*` (`0x610490 + slot * 0x10`, slots `0..=16`) & DMA `PBBASE`/`PBSUBDEV`/`PBCLIENT`
//!     (`0x611494`/`0x611498`/`0x61149c + slot * 0x10`, slots `0..=8`)
//!   - `NV_UDISP_DSI_CHN_ARMED_BASEADR(0)` (`0x660000`, per-head `0x660400 + head * 0x300`)
//!   - `NV_UDISP_EVO_SFUSER_BASE` (`0x690000`, per-head stride `0x400`)

use crate::gpu::bar0_poll::{checked, is_pri_fault_word, Wait, WaitError};
use crate::gpu::chip_arch::ArchFamily;
use crate::gpu::display::display_channels::{
    evo_user_area, evo_v0201_channel_num, evo_v0205_channel_num, DispChannelClass, DispUserArea,
    NV_ERR_INVALID_ARGUMENT, NV_ERR_NOT_SUPPORTED,
};
use crate::gpu::registers::RegisterIo;
use crate::gpu::stage::GPU_IS_LOST;
use crate::rmapi::status;
use nv_rs_abi::NvStatus;

/// EVO `PDISP` BAR0 register offsets verified against `[O]` GP104 `580.196.07` mmiotraces.
pub mod regs {
    /// Core channel RM class (`[31:16]`) and EVO hardware revision (`[15:0]`).
    pub const NV_PDISP_CLASSES: u32 = 0x0061_0000;
    /// `DisplayInstanceMemory` base/target/valid register (`[31:8] = addr >> 8`, `[1:0] = target`, `[3] = valid`).
    pub const NV_PDISP_DSI_INST_MEM0: u32 = 0x0061_0010;
    /// EVO hardware version (`[31:24] = major`, `[23:16] = minor`, e.g. `0x0208_0000` on GP104).
    pub const NV_PDISP_DSI_HW_SYS_CAP: u32 = 0x0061_0018;
    /// Software mirror of `NV_PDISP_DSI_SYS_CAP`.
    pub const NV_PDISP_DSI_SW_SYS_CAP: u32 = 0x0061_01a0;
    /// Hardware head/SOR/DAC/PIOR presence bitmasks (`[3:0] = heads`, `[11:8] = SORs`).
    pub const NV_PDISP_DSI_SYS_CAP: u32 = 0x0061_2004;

    /// Base of `NV_PDISP_CHNCTL_*` array (`Core = 0`, `Base = 1..4`, `Overlay = 5..8`,
    /// `OverlayImm = 9..12`, `CursorImm = 13..16`), stride `0x10`.
    pub const NV_PDISP_CHNCTL_BASE: u32 = 0x0061_0490;
    pub const NV_PDISP_CHNCTL_STRIDE: u32 = 0x0000_0010;

    /// Base of EVO DMA channel pushbuffer setup registers (`slots 0..=8`), stride `0x10`.
    pub const NV_PDISP_PBBASE_BASE: u32 = 0x0061_1494;
    pub const NV_PDISP_PBSUBDEV_BASE: u32 = 0x0061_1498;
    pub const NV_PDISP_PBCLIENT_BASE: u32 = 0x0061_149c;

    /// Base of EVO Core channel ARMED state mirror (`head` block at `+0x400 + head * 0x300`).
    pub const NV_UDISP_DSI_CHN_ARMED_CORE_HEAD_BASE: u32 = 0x0066_0400;
    pub const NV_UDISP_DSI_CHN_ARMED_CORE_HEAD_STRIDE: u32 = 0x0000_0300;
    pub use crate::gpu::evo_pushbuf::methods::{
        EVO_HEAD_SET_PIXEL_CLOCK_FREQ as ARMED_HEAD_PIXEL_CLK_OFF,
        EVO_HEAD_SET_RASTER_SIZE as ARMED_HEAD_RASTER_SIZE_OFF,
        EVO_HEAD_SET_VIEWPORT_SIZE_IN as ARMED_HEAD_VIEWPORT_IN_OFF,
        EVO_HEAD_SET_VIEWPORT_SIZE_OUT as ARMED_HEAD_VIEWPORT_OUT_OFF,
    };
}

/// `NV_PDISP_DSI_INST_MEM0` (`0x610010`) bitfield definitions.
pub const INST_MEM0_TARGET_MASK: u32 = 0x3;
pub const INST_MEM0_STATUS_VALID: u32 = 1 << 3;
/// Reserved low bits that must stay zero for a 64 KiB-aligned `DisplayInstanceMemory` base.
const INST_MEM0_RESERVED_LOW_MASK: u32 = 0xf4;

/// `NV_PDISP_CHNCTL_*` (`0x610490 + slot * 0x10`) control & status bitfields.
pub const CHNCTL_DMA_CONNECTION_CONNECT: u32 = 1 << 0;
pub const CHNCTL_DMA_PUTPTR_WRITE_ENABLE: u32 = 1 << 1;
pub const CHNCTL_DMA_ALLOCATION_ALLOCATE: u32 = 1 << 4;
pub const CHNCTL_DMA_STATUS_PENDING: u32 = 1 << 31;
pub const CHNCTL_STATE_SHIFT: u32 = 16;
pub const CHNCTL_STATE_MASK: u32 = 0x1f << CHNCTL_STATE_SHIFT;
/// Core DMA channel `IDLE` state observed in `[O]` GP104 (`0x490a_009b`).
pub const CHNCTL_CORE_STATE_IDLE: u32 = 0x0a;
/// Satellite DMA (`Base` / `Overlay`) channel `IDLE` state observed in `[O]` GP104 (`0x4003_009b`).
pub const CHNCTL_SATELLITE_STATE_IDLE: u32 = 0x03;
/// PIO (`OverlayImm` / `CursorImm`) allocate bit (`0x1`) and `IDLE` state (`0x0001_0085`).
pub const CHNCTL_PIO_ALLOCATION_ALLOCATE: u32 = 1 << 0;
pub const CHNCTL_PIO_STATE_IDLE: u32 = 0x01;

/// `NV_PDISP_DSI_INST_MEM0` backing aperture target (`bits [1:0]`).
#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EvoInstTarget {
    VidMem = 1,
    CohSysMem = 2,
    NcohSysMem = 3,
}

/// Encodes `NV_PDISP_DSI_INST_MEM0` (`0x610010`) for a 64 KiB-aligned `DisplayInstanceMemory`
/// physical base address below 1 TiB (`phys_addr < 2^40`), excluding PRI fault encodings.
///
/// Verified against `[O]` 8 GiB GP104 (`0x1_fffe_0000`, `VidMem` -> `0x01ff_fe09`).
pub const fn encode_inst_mem0(phys_addr: u64, target: EvoInstTarget) -> Option<u32> {
    if (phys_addr & 0xffff) != 0 || (phys_addr >> 40) != 0 {
        return None;
    }
    let word = ((phys_addr >> 8) as u32) | (target as u32) | INST_MEM0_STATUS_VALID;
    if is_pri_fault_word(word) {
        return None;
    }
    Some(word)
}

/// Decodes a valid `NV_PDISP_DSI_INST_MEM0` (`0x610010`) register word into
/// `(phys_addr, target)`, rejecting invalid, PRI-fault, or misaligned words.
pub const fn decode_inst_mem0(raw: u32) -> Option<(u64, EvoInstTarget)> {
    if is_pri_fault_word(raw)
        || (raw & INST_MEM0_STATUS_VALID) == 0
        || (raw & INST_MEM0_RESERVED_LOW_MASK) != 0
    {
        return None;
    }
    let target = match raw & INST_MEM0_TARGET_MASK {
        1 => EvoInstTarget::VidMem,
        2 => EvoInstTarget::CohSysMem,
        3 => EvoInstTarget::NcohSysMem,
        _ => return None,
    };
    let phys_addr = ((raw & !0xff) as u64) << 8;
    Some((phys_addr, target))
}

/// Programs `NV_PDISP_DSI_INST_MEM0` (`0x610010`) with a validated 64 KiB-aligned base address.
pub fn program_inst_mem0(
    io: &mut impl RegisterIo,
    phys_addr: u64,
    target: EvoInstTarget,
) -> Result<u32, NvStatus> {
    let word = encode_inst_mem0(phys_addr, target).ok_or(status::INVALID_ARGUMENT)?;
    io.write32(regs::NV_PDISP_DSI_INST_MEM0, word)?;
    Ok(word)
}

/// Hardware capabilities probed from EVO `PDISP` capability registers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EvoHwCaps {
    /// Core channel class from `NV_PDISP_CLASSES[31:16]` (e.g. `0x987d` on GP104).
    pub core_class: u16,
    /// EVO class revision from `NV_PDISP_CLASSES[15:0]` (e.g. `0x0280` on GP104).
    pub class_rev: u16,
    /// EVO major version from `NV_PDISP_DSI_HW_SYS_CAP[31:24]` (`2`).
    pub evo_major: u8,
    /// EVO minor version from `NV_PDISP_DSI_HW_SYS_CAP[23:16]` (e.g. `8` for `v02_08`).
    pub evo_minor: u8,
    /// Present head bitmask from `NV_PDISP_DSI_SYS_CAP[3:0]`.
    pub head_mask: u8,
    /// Present SOR bitmask from `NV_PDISP_DSI_SYS_CAP[11:8]`.
    pub sor_mask: u8,
}

impl EvoHwCaps {
    /// Decodes EVO hardware capabilities from `(NV_PDISP_CLASSES, HW_SYS_CAP, SYS_CAP)`.
    pub const fn decode(classes: u32, hw_sys_cap: u32, sys_cap: u32) -> Result<Self, NvStatus> {
        if is_pri_fault_word(classes) || is_pri_fault_word(hw_sys_cap) || is_pri_fault_word(sys_cap)
        {
            return Err(GPU_IS_LOST);
        }
        let evo_major = ((hw_sys_cap >> 24) & 0xff) as u8;
        if evo_major != 2 {
            return Err(status::NOT_SUPPORTED);
        }
        Ok(Self {
            core_class: (classes >> 16) as u16,
            class_rev: (classes & 0xffff) as u16,
            evo_major,
            evo_minor: ((hw_sys_cap >> 16) & 0xff) as u8,
            head_mask: (sys_cap & 0xf) as u8,
            sor_mask: ((sys_cap >> 8) & 0xf) as u8,
        })
    }

    /// Reads EVO hardware capabilities directly from BAR0.
    pub fn read(io: &mut impl RegisterIo) -> Result<Self, NvStatus> {
        let classes = io.read32(regs::NV_PDISP_CLASSES)?;
        let hw_sys_cap = io.read32(regs::NV_PDISP_DSI_HW_SYS_CAP)?;
        let sys_cap = io.read32(regs::NV_PDISP_DSI_SYS_CAP)?;
        Self::decode(classes, hw_sys_cap, sys_cap)
    }

    /// Number of hardware heads present in `head_mask`.
    pub const fn head_count(&self) -> u32 {
        self.head_mask.count_ones()
    }

    /// Number of hardware SORs present in `sor_mask`.
    pub const fn sor_count(&self) -> u32 {
        self.sor_mask.count_ones()
    }
}

/// Computes the EVO channel number and BAR0 user-area window for Maxwell/Pascal,
/// matching `_nv040092rm` (Maxwell1 `v02_01`), `_nv040093rm` (Maxwell2/Pascal `v02_05+`),
/// and `_nv040098rm`/`_nv040099rm` (`evo_user_area`).
///
/// For non-Core channels (`Base`, `Overlay`, `OverlayImm`, `CursorImm`), instances outside
/// `head_mask` within `0..4` return `Err(NV_ERR_NOT_SUPPORTED)`, while out-of-architecture
/// instances (`>= 4`) preserve the stock decoder error code (`NV_ERR_GENERIC` on Maxwell1,
/// `NV_ERR_INVALID_ARGUMENT` on Maxwell2/Pascal).
pub const fn evo_channel_user_area(
    family: ArchFamily,
    class: DispChannelClass,
    instance: u32,
    head_mask: u32,
) -> Result<(u32, DispUserArea), u32> {
    if !matches!(
        family,
        ArchFamily::Maxwell1 | ArchFamily::Maxwell2 | ArchFamily::Pascal
    ) {
        return Err(NV_ERR_NOT_SUPPORTED);
    }
    let ch = match family {
        ArchFamily::Maxwell1 => match evo_v0201_channel_num(class, instance) {
            Ok(n) => n,
            Err(e) => return Err(e),
        },
        ArchFamily::Maxwell2 | ArchFamily::Pascal => match evo_v0205_channel_num(class, instance) {
            Ok(n) => n,
            Err(e) => return Err(e),
        },
        _ => return Err(NV_ERR_NOT_SUPPORTED),
    };
    if !matches!(class, DispChannelClass::Core) && ((head_mask >> instance) & 1) == 0 {
        return Err(NV_ERR_NOT_SUPPORTED);
    }
    Ok((ch, evo_user_area(ch)))
}

/// Returns the `NV_PDISP_CHNCTL_*` register offset (`0x610490 + slot * 0x10`) for an EVO
/// display channel (`Core = 0`, `Base = 1..=4`, `Overlay = 5..=8`, `OverlayImm = 9..=12`,
/// `CursorImm = 13..=16`).
///
/// Note that on EVO `v02_05` / `v02_08`, `NV_PDISP_CHNCTL_*` keeps dense `0..=16` slots
/// (`OverlayImm` at `0x610520..=0x610550`, `CursorImm` at `0x610560..=0x610590`) even though
/// the BAR0 user-area pages use the `v02_05` offsets (`0x64d000..=0x654000`).
pub const fn evo_chnctl_reg(class: DispChannelClass, instance: u32) -> Option<u32> {
    if matches!(class, DispChannelClass::Core) && instance != 0 {
        return None;
    }
    match evo_v0201_channel_num(class, instance) {
        Ok(slot) => Some(regs::NV_PDISP_CHNCTL_BASE + slot * regs::NV_PDISP_CHNCTL_STRIDE),
        Err(_) => None,
    }
}

/// BAR0 pushbuffer setup registers for an EVO DMA display channel (`Core`, `Base`, `Overlay`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EvoDmaPbRegs {
    pub chnctl: u32,
    pub pbbase: u32,
    pub pbsubdev: u32,
    pub pbclient: u32,
}

/// Returns the `(CHNCTL, PBBASE, PBSUBDEV, PBCLIENT)` registers for an EVO DMA channel
/// (`Core`, `Base 0..3`, `Overlay 0..3`); returns `None` for PIO or non-EVO classes.
pub const fn evo_dma_pb_regs(class: DispChannelClass, instance: u32) -> Option<EvoDmaPbRegs> {
    if !matches!(
        class,
        DispChannelClass::Core | DispChannelClass::Base | DispChannelClass::Overlay
    ) {
        return None;
    }
    let Some(chnctl) = evo_chnctl_reg(class, instance) else {
        return None;
    };
    let slot = (chnctl - regs::NV_PDISP_CHNCTL_BASE) / regs::NV_PDISP_CHNCTL_STRIDE;
    Some(EvoDmaPbRegs {
        chnctl,
        pbbase: regs::NV_PDISP_PBBASE_BASE + slot * regs::NV_PDISP_CHNCTL_STRIDE,
        pbsubdev: regs::NV_PDISP_PBSUBDEV_BASE + slot * regs::NV_PDISP_CHNCTL_STRIDE,
        pbclient: regs::NV_PDISP_PBCLIENT_BASE + slot * regs::NV_PDISP_CHNCTL_STRIDE,
    })
}

/// Pushbuffer configuration parameters for connecting an EVO DMA display channel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EvoDmaConnectConfig {
    /// `NV_PDISP_PBBASE_*` value (e.g. `0x0000_3101` for Core in `[O]` GP104).
    pub pbbase: u32,
    /// `NV_PDISP_PBSUBDEV_*` value (e.g. `0x0001_0000` in `[O]` GP104).
    pub pbsubdev: u32,
    /// `NV_PDISP_PBCLIENT_*` value (e.g. `0x0000_000b` in `[O]` GP104).
    pub pbclient: u32,
    /// Final `NV_PDISP_CHNCTL_*` connect word (`0x0100_0013` Core / `0x0000_0013` Base & Overlay).
    pub chnctl_connect: u32,
}

/// Connects and brings an EVO DMA display channel (`Core`, `Base`, or `Overlay`) to `IDLE`,
/// following the stock `580.196.07` GP104 register sequence (`PBBASE`/`PBSUBDEV`/`PBCLIENT` ->
/// `ALLOCATE` -> zero PUT doorbell -> `CONNECT` -> bounded poll until `!PENDING && IDLE`).
pub fn connect_evo_dma_channel<R: RegisterIo, D: FnMut(u32)>(
    io: &mut R,
    family: ArchFamily,
    class: DispChannelClass,
    instance: u32,
    head_mask: u32,
    cfg: EvoDmaConnectConfig,
    max_iters: u32,
    delay_us: u32,
    delay: D,
) -> Result<u32, NvStatus> {
    if max_iters == 0 {
        return Err(status::INVALID_ARGUMENT);
    }
    let pb = evo_dma_pb_regs(class, instance).ok_or(NvStatus(NV_ERR_INVALID_ARGUMENT))?;
    let (_, user_area) =
        evo_channel_user_area(family, class, instance, head_mask).map_err(NvStatus)?;
    let required_bits = CHNCTL_DMA_CONNECTION_CONNECT
        | CHNCTL_DMA_PUTPTR_WRITE_ENABLE
        | CHNCTL_DMA_ALLOCATION_ALLOCATE;
    if (cfg.chnctl_connect & required_bits) != required_bits {
        return Err(status::INVALID_ARGUMENT);
    }

    let cur = io.read32(pb.chnctl)?;
    if is_pri_fault_word(cur) {
        return Err(GPU_IS_LOST);
    }
    io.write32(pb.pbbase, cfg.pbbase)?;
    io.write32(pb.pbsubdev, cfg.pbsubdev)?;
    io.write32(pb.pbclient, cfg.pbclient)?;
    io.write32(pb.chnctl, cur | CHNCTL_DMA_ALLOCATION_ALLOCATE)?;
    let put_word = io.read32(user_area.offset)?;
    if is_pri_fault_word(put_word) {
        return Err(GPU_IS_LOST);
    }
    io.write32(user_area.offset, 0)?;
    io.write32(pb.chnctl, cfg.chnctl_connect)?;

    let expected_idle = if matches!(class, DispChannelClass::Core) {
        CHNCTL_CORE_STATE_IDLE
    } else {
        CHNCTL_SATELLITE_STATE_IDLE
    };
    poll_idle(io, pb.chnctl, expected_idle, max_iters, delay_us, delay)
}

fn poll_idle(
    io: &mut impl RegisterIo,
    reg: u32,
    expected_idle: u32,
    max_iters: u32,
    delay_us: u32,
    mut delay: impl FnMut(u32),
) -> Result<u32, NvStatus> {
    Wait {
        tries: max_iters,
        step_us: delay_us,
    }
    .until(
        io,
        |io| checked(io.read32(reg)?),
        |_, us| delay(us),
        |v| {
            (v & CHNCTL_DMA_STATUS_PENDING) == 0
                && ((v & CHNCTL_STATE_MASK) >> CHNCTL_STATE_SHIFT) == expected_idle
        },
    )
    .map_err(|error| match error {
        WaitError::Status(status) => status,
        WaitError::TimeOver(_) => status::TIMEOUT,
        WaitError::ReadFailed(_) | WaitError::GpuGone => GPU_IS_LOST,
    })
}

/// Allocates an EVO PIO display channel (`OverlayImm` or `CursorImm`) and polls until `IDLE`,
/// matching `[O]` GP104 (`W chnctl = 0x1` -> `0x0001_0085`).
pub fn allocate_evo_pio_channel<R: RegisterIo, D: FnMut(u32)>(
    io: &mut R,
    class: DispChannelClass,
    instance: u32,
    head_mask: u32,
    max_iters: u32,
    delay_us: u32,
    delay: D,
) -> Result<u32, NvStatus> {
    if max_iters == 0 {
        return Err(status::INVALID_ARGUMENT);
    }
    if !matches!(
        class,
        DispChannelClass::OverlayImm | DispChannelClass::CursorImm
    ) {
        return Err(NvStatus(NV_ERR_INVALID_ARGUMENT));
    }
    let chnctl = evo_chnctl_reg(class, instance).ok_or(NvStatus(NV_ERR_INVALID_ARGUMENT))?;
    if ((head_mask >> instance) & 1) == 0 {
        return Err(status::NOT_SUPPORTED);
    }
    io.write32(chnctl, CHNCTL_PIO_ALLOCATION_ALLOCATE)?;
    poll_idle(
        io,
        chnctl,
        CHNCTL_PIO_STATE_IDLE,
        max_iters,
        delay_us,
        delay,
    )
}

/// Decoded active mode geometry from the EVO Core ARMED head register bank
/// (`0x660400 + head * 0x300`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EvoArmedHeadMode {
    pub raster_width: u16,
    pub raster_height: u16,
    pub active_width: u16,
    pub active_height: u16,
    pub viewport_out_width: u16,
    pub viewport_out_height: u16,
    pub pixel_clock_hz: u32,
}

impl EvoArmedHeadMode {
    /// Returns `true` when the head has a non-zero pixel clock and active viewport.
    pub const fn is_active(&self) -> bool {
        self.pixel_clock_hz != 0 && self.active_width != 0 && self.active_height != 0
    }

    /// Reads the ARMED head timing & viewport state for `head` (`0..4`).
    pub fn read(io: &mut impl RegisterIo, head: u32) -> Result<Self, NvStatus> {
        if head >= 4 {
            return Err(status::INVALID_ARGUMENT);
        }
        let base = regs::NV_UDISP_DSI_CHN_ARMED_CORE_HEAD_BASE
            + head * regs::NV_UDISP_DSI_CHN_ARMED_CORE_HEAD_STRIDE;
        let raster = io.read32(base + regs::ARMED_HEAD_RASTER_SIZE_OFF)?;
        let pclk = io.read32(base + regs::ARMED_HEAD_PIXEL_CLK_OFF)?;
        let vp_in = io.read32(base + regs::ARMED_HEAD_VIEWPORT_IN_OFF)?;
        let vp_out = io.read32(base + regs::ARMED_HEAD_VIEWPORT_OUT_OFF)?;
        if is_pri_fault_word(raster)
            || is_pri_fault_word(pclk)
            || is_pri_fault_word(vp_in)
            || is_pri_fault_word(vp_out)
        {
            return Err(GPU_IS_LOST);
        }
        Ok(Self {
            raster_width: (raster & 0xffff) as u16,
            raster_height: (raster >> 16) as u16,
            active_width: (vp_in & 0xffff) as u16,
            active_height: (vp_in >> 16) as u16,
            viewport_out_width: (vp_out & 0xffff) as u16,
            viewport_out_height: (vp_out >> 16) as u16,
            pixel_clock_hz: pclk,
        })
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use crate::gpu::test_mmio::MockBar0;
    use std::vec;

    #[test]
    fn inst_mem0_matches_live_gp104_8gib_and_rejects_invalid_inputs() {
        // [O] Zotac GTX 1070 (8 GiB GP104): 0x610010 = 0x01ff_fe09 -> VRAM 0x1_fffe_0000.
        let encoded = encode_inst_mem0(0x1_fffe_0000, EvoInstTarget::VidMem).unwrap();
        assert_eq!(encoded, 0x01ff_fe09);
        assert_eq!(
            decode_inst_mem0(encoded),
            Some((0x1_fffe_0000, EvoInstTarget::VidMem))
        );

        let sys = encode_inst_mem0(0x0010_0000, EvoInstTarget::CohSysMem).unwrap();
        assert_eq!(sys, 0x0000_100a);
        assert_eq!(
            decode_inst_mem0(sys),
            Some((0x0010_0000, EvoInstTarget::CohSysMem))
        );

        // Misaligned (< 64 KiB) or >= 1 TiB addresses fail closed.
        assert_eq!(encode_inst_mem0(0x1_fffe_1000, EvoInstTarget::VidMem), None);
        assert_eq!(encode_inst_mem0(1u64 << 40, EvoInstTarget::VidMem), None);

        // Invalid bit, target=0, reserved bits, and PRI fault words fail decode.
        assert_eq!(decode_inst_mem0(0x01ff_fe01), None);
        assert_eq!(decode_inst_mem0(0x01ff_fe08), None);
        assert_eq!(decode_inst_mem0(0x01ff_fe19), None);
        assert_eq!(decode_inst_mem0(u32::MAX), None);
        assert_eq!(decode_inst_mem0(0xbadf_0009), None);
        assert_eq!(
            encode_inst_mem0(0x00ba_d000_0000, EvoInstTarget::VidMem),
            None
        );

        let mut bar0 = MockBar0::new();
        assert_eq!(
            program_inst_mem0(&mut bar0, 0x1_fffe_0000, EvoInstTarget::VidMem),
            Ok(0x01ff_fe09)
        );
        assert_eq!(
            bar0.writes,
            vec![(regs::NV_PDISP_DSI_INST_MEM0, 0x01ff_fe09)]
        );
    }

    #[test]
    fn hw_caps_decodes_live_gp104_evo_v0208_and_rejects_faults() {
        let mut bar0 = MockBar0::new();
        bar0.set(regs::NV_PDISP_CLASSES, 0x987d_0280)
            .set(regs::NV_PDISP_DSI_HW_SYS_CAP, 0x0208_0000)
            .set(regs::NV_PDISP_DSI_SYS_CAP, 0x3070_0f0f);

        let caps = EvoHwCaps::read(&mut bar0).unwrap();
        assert_eq!(caps.core_class, 0x987d);
        assert_eq!(caps.class_rev, 0x0280);
        assert_eq!((caps.evo_major, caps.evo_minor), (2, 8));
        assert_eq!(caps.head_mask, 0x0f);
        assert_eq!(caps.sor_mask, 0x0f);
        assert_eq!((caps.head_count(), caps.sor_count()), (4, 4));

        // Non-EVO major (e.g. NvDisplay v03_00) returns NOT_SUPPORTED; PRI fault returns GPU_IS_LOST.
        assert_eq!(
            EvoHwCaps::decode(0xc37d_0300, 0x0300_0000, 0x3070_0f0f),
            Err(status::NOT_SUPPORTED)
        );
        assert_eq!(
            EvoHwCaps::decode(0xbadf_0100, 0x0208_0000, 0x3070_0f0f),
            Err(GPU_IS_LOST)
        );
    }

    #[test]
    fn evo_chnctl_pb_and_user_area_match_live_gp104_table() {
        assert_eq!(evo_chnctl_reg(DispChannelClass::Core, 0), Some(0x61_0490));
        assert_eq!(evo_chnctl_reg(DispChannelClass::Core, 1), None);
        assert_eq!(evo_chnctl_reg(DispChannelClass::Base, 0), Some(0x61_04a0));
        assert_eq!(evo_chnctl_reg(DispChannelClass::Base, 3), Some(0x61_04d0));
        assert_eq!(
            evo_chnctl_reg(DispChannelClass::Overlay, 0),
            Some(0x61_04e0)
        );
        assert_eq!(
            evo_chnctl_reg(DispChannelClass::Overlay, 3),
            Some(0x61_0510)
        );
        assert_eq!(
            evo_chnctl_reg(DispChannelClass::OverlayImm, 0),
            Some(0x61_0520)
        );
        assert_eq!(
            evo_chnctl_reg(DispChannelClass::OverlayImm, 3),
            Some(0x61_0550)
        );
        assert_eq!(
            evo_chnctl_reg(DispChannelClass::CursorImm, 0),
            Some(0x61_0560)
        );
        assert_eq!(
            evo_chnctl_reg(DispChannelClass::CursorImm, 3),
            Some(0x61_0590)
        );
        assert_eq!(evo_chnctl_reg(DispChannelClass::CursorImm, 4), None);

        assert_eq!(
            evo_dma_pb_regs(DispChannelClass::Core, 0),
            Some(EvoDmaPbRegs {
                chnctl: 0x61_0490,
                pbbase: 0x61_1494,
                pbsubdev: 0x61_1498,
                pbclient: 0x61_149c,
            })
        );
        assert_eq!(
            evo_dma_pb_regs(DispChannelClass::Overlay, 3),
            Some(EvoDmaPbRegs {
                chnctl: 0x61_0510,
                pbbase: 0x61_1514,
                pbsubdev: 0x61_1518,
                pbclient: 0x61_151c,
            })
        );
        assert_eq!(evo_dma_pb_regs(DispChannelClass::OverlayImm, 0), None);
        assert_eq!(evo_dma_pb_regs(DispChannelClass::CursorImm, 0), None);

        // User-area divergence between Maxwell1 (v02_01) and Maxwell2/Pascal (v02_05+):
        assert_eq!(
            evo_channel_user_area(ArchFamily::Maxwell1, DispChannelClass::CursorImm, 3, 0xf),
            Ok((
                16,
                DispUserArea {
                    offset: 0x65_0000,
                    size: 0x1000
                }
            ))
        );
        assert_eq!(
            evo_channel_user_area(ArchFamily::Pascal, DispChannelClass::CursorImm, 3, 0xf),
            Ok((
                20,
                DispUserArea {
                    offset: 0x65_4000,
                    size: 0x1000
                }
            ))
        );
        assert_eq!(
            evo_channel_user_area(ArchFamily::Pascal, DispChannelClass::Base, 2, 0x3),
            Err(NV_ERR_NOT_SUPPORTED)
        );
    }

    #[test]
    fn connect_dma_and_allocate_pio_replay_live_gp104_sequences() {
        // Core channel (0x610490 / 0x640000): pending -> IDLE (0x490a_009b).
        let mut bar0 = MockBar0::new();
        bar0.set(0x64_0000, 0x0000_0090);
        bar0.push_reads(0x61_0490, &[0x4900_0088, 0xc909_009b, 0x490a_009b]);
        let mut delays = 0u32;
        let final_ctl = connect_evo_dma_channel(
            &mut bar0,
            ArchFamily::Pascal,
            DispChannelClass::Core,
            0,
            0x0f,
            EvoDmaConnectConfig {
                pbbase: 0x0000_3101,
                pbsubdev: 0x0001_0000,
                pbclient: 0x0000_000b,
                chnctl_connect: 0x0100_0013,
            },
            10,
            5,
            |_| delays += 1,
        )
        .unwrap();
        assert_eq!(final_ctl, 0x490a_009b);
        assert_eq!(delays, 1);
        assert_eq!(
            bar0.writes,
            vec![
                (0x61_1494, 0x0000_3101),
                (0x61_1498, 0x0001_0000),
                (0x61_149c, 0x0000_000b),
                (0x61_0490, 0x4900_0098),
                (0x64_0000, 0x0000_0000),
                (0x61_0490, 0x0100_0013),
            ]
        );

        // Base 0 channel (0x6104a0 / 0x641000): immediate IDLE (0x4003_009b).
        let mut bar0 = MockBar0::new();
        bar0.set(0x64_1000, 0x20);
        bar0.push_reads(0x61_04a0, &[0x4000_1088, 0x4003_009b]);
        let base_ctl = connect_evo_dma_channel(
            &mut bar0,
            ArchFamily::Pascal,
            DispChannelClass::Base,
            0,
            0x0f,
            EvoDmaConnectConfig {
                pbbase: 0x0000_3301,
                pbsubdev: 0x0001_0000,
                pbclient: 0x0000_000b,
                chnctl_connect: 0x0000_0013,
            },
            4,
            5,
            |_| {},
        )
        .unwrap();
        assert_eq!(base_ctl, 0x4003_009b);

        // PUT doorbell PRI fault aborts DMA connect before writing PUT or CONNECT.
        let mut bar0 = MockBar0::new();
        bar0.set(0x64_1000, 0xbadf_0100);
        bar0.push_reads(0x61_04a0, &[0x4000_1088]);
        assert_eq!(
            connect_evo_dma_channel(
                &mut bar0,
                ArchFamily::Pascal,
                DispChannelClass::Base,
                0,
                0x0f,
                EvoDmaConnectConfig {
                    pbbase: 0x0000_3301,
                    pbsubdev: 0x0001_0000,
                    pbclient: 0x0000_000b,
                    chnctl_connect: 0x0000_0013,
                },
                4,
                5,
                |_| {},
            ),
            Err(GPU_IS_LOST)
        );
        assert_eq!(bar0.writes.len(), 4);

        // CursorImm head 3 (0x610590): W 0x1 -> 0x0001_0085.
        let mut bar0 = MockBar0::new();
        bar0.push_reads(0x61_0590, &[0x0001_0085]);
        let curs_ctl = allocate_evo_pio_channel(
            &mut bar0,
            DispChannelClass::CursorImm,
            3,
            0x0f,
            4,
            5,
            |_| {},
        )
        .unwrap();
        assert_eq!(curs_ctl, 0x0001_0085);
        assert_eq!(bar0.writes, vec![(0x61_0590, 0x0000_0001)]);

        // PRI fault during poll aborts immediately with GPU_IS_LOST.
        let mut bar0 = MockBar0::new();
        bar0.push_reads(0x61_0560, &[u32::MAX]);
        assert_eq!(
            allocate_evo_pio_channel(
                &mut bar0,
                DispChannelClass::CursorImm,
                0,
                0x0f,
                4,
                5,
                |_| {},
            ),
            Err(GPU_IS_LOST)
        );

        // Zero polling budget fails closed with INVALID_ARGUMENT before any MMIO write.
        let mut bar0 = MockBar0::new();
        assert_eq!(
            connect_evo_dma_channel(
                &mut bar0,
                ArchFamily::Pascal,
                DispChannelClass::Core,
                0,
                0x0f,
                EvoDmaConnectConfig {
                    pbbase: 0x0000_3101,
                    pbsubdev: 0x0001_0000,
                    pbclient: 0x0000_000b,
                    chnctl_connect: 0x0100_0013,
                },
                0,
                5,
                |_| {},
            ),
            Err(status::INVALID_ARGUMENT)
        );
        assert!(bar0.writes.is_empty());

        let mut bar0 = MockBar0::new();
        assert_eq!(
            allocate_evo_pio_channel(
                &mut bar0,
                DispChannelClass::CursorImm,
                0,
                0x0f,
                0,
                5,
                |_| {},
            ),
            Err(status::INVALID_ARGUMENT)
        );
        assert!(bar0.writes.is_empty());
    }

    #[test]
    fn armed_head_mode_decodes_live_gp104_head3_1080p60() {
        // [O] Zotac GTX 1070 warm trace Head 3 (0x660d00): 1920x1080@60 (2200x1125, 148.5 MHz).
        let mut bar0 = MockBar0::new();
        bar0.set(0x66_0d14, 0x0465_0898)
            .set(0x66_0d50, 0x08d9_ee20)
            .set(0x66_0db8, 0x0438_0780)
            .set(0x66_0dc0, 0x0438_0780)
            .set(0x66_0dc4, 0x02d0_0500);

        let mode = EvoArmedHeadMode::read(&mut bar0, 3).unwrap();
        assert!(mode.is_active());
        assert_eq!((mode.raster_width, mode.raster_height), (2200, 1125));
        assert_eq!((mode.active_width, mode.active_height), (1920, 1080));
        assert_eq!(
            (mode.viewport_out_width, mode.viewport_out_height),
            (1920, 1080)
        );
        assert_eq!(mode.pixel_clock_hz, 148_500_000);

        // Inactive head (zero clock) decodes cleanly as inactive; head >= 4 returns INVALID_ARGUMENT.
        let idle = EvoArmedHeadMode::read(&mut bar0, 0).unwrap();
        assert!(!idle.is_active());
        assert_eq!(
            EvoArmedHeadMode::read(&mut bar0, 4),
            Err(status::INVALID_ARGUMENT)
        );
    }
}
