//! GV100 FECS golden context initialization: `_nv031734rm` (ctxsw reset),
//! `_nv031605rm` (FECS bind instance block), `_nv033275rm` (netlist `sw_ctx_load`,
//! `sw_bundle_init`, `sw_veid_bundle_init`, `sw_method_init` replay), and
//! `_nv013582rm` mode 2 (FECS WFI golden save).
//!
//! Every register offset, bitmask, mailbox clear register (`0x409840` via
//! `_nv031679rm`), instance operand encoding (`0x8000_0000 | (phys >> 12)` via
//! `_nv033352rm`), and method class filter (`_nv041172rm`) is verified against
//! `nv-kernel.o_binary` (580.178.04) and physical GV100 transcript lines
//! 169469-177468.
use crate::mmu::ramin::Aperture;
use nv_rs_abi::NvStatus;

pub const GR_STATUS: u32 = 0x40_0700;
pub const GR_ACTIVITY_PENDING: u32 = 0x40_060c;
pub const GR_CUR_CTX: u32 = 0x40_9b00;
pub const PMC_ENABLE: u32 = 0x200;
pub const PMC_ENABLE_GR: u32 = 1 << 12;

pub const FE_CTXSW_USER_STATE: u32 = 0x40_4170;
pub const FE_CTXSW_HALT_REG: u32 = 0x40_4154;
pub const FE_BUNDLE_ADDR: u32 = 0x40_0200;
pub const FE_BUNDLE_DATA: u32 = 0x40_0204;
pub const FE_BUNDLE_CONFIG: u32 = 0x40_0208;
pub const FE_METHOD_ADDR: u32 = 0x40_4488;
pub const FE_METHOD_DATA: u32 = 0x40_448c;
pub const GR_CLK_GATE_CTRL: u32 = 0x40_0088;

pub const FECS_METHOD_DATA: u32 = 0x40_9500;
pub const FECS_METHOD_PUSH: u32 = 0x40_9504;
pub const FECS_CTXSW_RESET_CTL: u32 = 0x40_9614;
pub const FECS_MAILBOX0: u32 = 0x40_9800;
pub const FECS_MAILBOX0_CLEAR: u32 = 0x40_9840;
pub const FECS_FORCE_CLK: u32 = 0x40_988c;
pub const GPCCS_FORCE_CLK: u32 = 0x41_a88c;
pub const BE_FORCE_CLK: u32 = 0x40_8a14;

pub const FECS_METHOD_SAVE: u32 = 0x01;
pub const FECS_METHOD_BIND: u32 = 0x03;
pub const FECS_METHOD_GOLDEN_SAVE: u32 = 0x09;

pub const CWD_GPC_TPC_ID_BASE: u32 = 0x40_5870;
pub const PD_GPC_TPC_ID_BASE: u32 = 0x40_6028;
pub const CWD_FS: u32 = 0x40_5b00;
pub const CWD_SM_ID_BASE: u32 = 0x40_5b60;
pub const CWD_GPC_TPC_SM_ID_BASE: u32 = 0x40_5ba0;
pub const GPC_UNICAST_BASE: u32 = 0x50_0000;
pub const GPC_STRIDE: u32 = 0x8000;
pub const TPC_IN_GPC_BASE: u32 = 0x4000;
pub const TPC_STRIDE: u32 = 0x800;
pub const PPC_IN_GPC_BASE: u32 = 0x3000;
pub const PPC_STRIDE: u32 = 0x200;
pub const GV100_MAX_SUBCTX: u32 = 64;

pub const SCC_RM_BUNDLE_CB_BASE: u32 = 0x40_8004;
pub const SCC_RM_BUNDLE_CB_SIZE: u32 = 0x40_8008;
pub const SCC_RM_PAGEPOOL_BASE: u32 = 0x40_800c;
pub const SCC_RM_PAGEPOOL: u32 = 0x40_8010;
pub const GPCS_SWDX_RM_BUNDLE_CB_BASE: u32 = 0x41_8e24;
pub const GPCS_SWDX_RM_BUNDLE_CB_SIZE: u32 = 0x41_8e28;
pub const GPCS_GCC_RM_PAGEPOOL_BASE: u32 = 0x41_9004;
pub const GPCS_GCC_RM_PAGEPOOL: u32 = 0x41_9008;
pub const GPCS_ATTRIB_CB_BASE: u32 = 0x41_9e00;
pub const GPCS_ATTRIB_CB_SIZE: u32 = 0x41_9e04;

/// GPU virtual addresses and sizes of the GV100 global GR circular buffers
/// programmed directly to registers by `_nv033774rm(..., 0)` (Row 9 of `_nv033275rm`).
#[derive(Clone, Copy, Debug, Default)]
pub struct GlobalCtxBuffers {
    /// `BUNDLE_CB` GPU VA (e.g. `0x1_0000_6000`), size `0x3000`.
    pub bundle_cb_va: u64,
    pub bundle_cb_size: u32,
    /// `PAGEPOOL` GPU VA (e.g. `0x1_0020_0000`), size `0x2_0000`.
    pub pagepool_va: u64,
    /// `ATTRIBUTE_CB` GPU VA (e.g. `0x1_0100_0000`), size `0x98_2c00`.
    pub attrib_cb_va: u64,
    pub attrib_cb_size: u32,
}

pub const TIMEOUT: NvStatus = NvStatus(0x65);
pub const GENERIC: NvStatus = NvStatus(0xffff);

pub(crate) const MAX_POLLS: u32 = 200_000;

/// Live Pascal (`GP102`/`GP104`/`GP106`) PPC/GPC geometry used by `gp104_grctx`
/// golden context generation (`gp102_grctx_generate_attrib`, `gm107_grctx_generate_sm_id`,
/// `gm200_grctx_generate_dist_skip_table`, `gm200_grctx_generate_tpc_mask`,
/// `gp100_grctx_generate_smid_config`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PascalTopology {
    /// Per-GPC per-PPC TPC counts (popcount of `ppc_tpc_masks[gpc][ppc]`).
    pub ppc_tpc_counts: [[u8; 3]; 6],
    /// Per-GPC per-PPC TPC bitmasks read from `0x50_0c30 + gpc * 0x8000 + ppc * 4`.
    pub ppc_tpc_masks: [[u8; 3]; 6],
    /// Per-GPC active PPC mask read from `0x50_0c50 + gpc * 0x8000` (low 3 bits).
    pub ppc_masks: [u8; 6],
    /// Maximum TPCs in any active PPC across the chip (3 on GP106).
    pub max_tpc_per_ppc: u8,
    /// Minimum non-zero TPCs in any active PPC across the chip (2 on GP106).
    pub min_tpc_per_ppc: u8,
    /// Architectural GPC ceiling for inverse SM table indexing (6 on GP102/104/106).
    pub gpc_max: u8,
    /// Architectural TPC-per-GPC stride for `0x40_41c4` TPC mask (5 on GP102/104/106).
    pub tpc_max: u8,
}

/// Netlist regions and floorsweep geometry replayed by `_nv033275rm` + `_nv033195rm`.
#[derive(Clone, Copy, Debug, Default)]
pub struct GoldenRegions<'a> {
    /// Netlist region 4: 8-byte `(addr, data)` pairs (`GRinfo + 0x68/0x70`).
    pub sw_bundle_init: &'a [u8],
    /// Netlist region 5: 12-byte `(addr, index, value)` triples (`GRinfo + 0x180/0x188`).
    pub sw_ctx_load: &'a [u8],
    /// Netlist region 7: 8-byte `(addr, data)` pairs (`GRinfo + 0x98/0xa0`).
    pub sw_method_init: &'a [u8],
    /// Netlist region 0x1c: 8-byte `(addr, data)` pairs (`GRinfo + 0x78/0x80`).
    pub sw_veid_bundle_init: &'a [u8],
    /// Per-GPC TPC counts (up to 32 GPCs; unused entries are 0) for `_nv033195rm`.
    pub gpc_tpc_counts: [u8; 32],
    /// Active GPC count (`Graphics+c78`) for `CWD_FS` (`0x405b00`).
    pub gpc_count: u8,
    /// Total active TPC count (`Graphics+c90`) for `CWD_FS` (`0x405b00`).
    pub tpc_count: u8,
}

/// Register and delay provider for golden context creation.
pub trait Io {
    fn read32(&mut self, offset: u32) -> u32;
    /// Non-latching diagnostic register read (defaults to [`Self::read32`]).
    /// Implementations that latch operational I/O errors override this so post-step
    /// diagnostic sampling does not reject an otherwise successful golden save.
    fn read32_diag(&mut self, offset: u32) -> u32 {
        self.read32(offset)
    }
    fn write32(&mut self, offset: u32, value: u32);
    fn delay_us(&mut self, microseconds: u32);
    /// Optional bring-up note sink; tests and non-live callers keep the no-op default.
    fn note(&mut self, _code: u32, _value: u32) {}
}

/// Instance-block target field (bits 29:28) of the FECS operand; same
/// encoding as the RAMIN PDB aperture (`VID_MEM` 0, `SYS_MEM_COH` 2, `SYS_MEM_NCOH` 3).
const fn aperture_target(aperture: Aperture) -> u32 {
    match aperture {
        Aperture::Video => 0,
        Aperture::SystemCoherent => 2,
        Aperture::SystemNoncoherent => 3,
    }
}

/// `_nv033352rm(gpu, gr, phys_addr, 1)`: FECS instance operand
/// `0x8000_0000 | (target << 28) | ((phys_addr >> 12) & 0x0fff_ffff)`.
#[inline]
pub const fn inst_block_word(phys_addr: u64, aperture: Aperture) -> u32 {
    0x8000_0000 | (aperture_target(aperture) << 28) | (((phys_addr >> 12) as u32) & 0x0fff_ffff)
}

/// Whether RC may reset GR, given `fecs_cur_ctx` (0x409b00, laid out as
/// [`inst_block_word`]: valid bit 31, pointer 27:0). `is_faulting_context` says whether an
/// instance address belongs to the faulting TSG (any member channel can be the one FECS
/// loaded). When another group's valid context is resident, the faulting one was already
/// switched out; a reset would drop the resident context of another client without a save.
pub fn rc_may_reset_gr(fecs_cur_ctx: u32, is_faulting_context: impl Fn(u64) -> bool) -> bool {
    fecs_cur_ctx & 0x8000_0000 == 0
        || is_faulting_context(u64::from(fecs_cur_ctx & 0x0fff_ffff) << 12)
}

/// Shared-GR0 RC reset policy covering both single-client (`allow_sole_gr0_reset == true`)
/// and multi-client (`allow_sole_gr0_reset == false`, e.g. another idle CUDA context shares
/// runlist 0) recovery. Callers must hold `SCHED_DISABLE` on runlist 0 before reading
/// `fecs_cur_ctx` (`0x409b00`) so PFIFO cannot switch another client onto GR0 concurrently.
///
/// - Rejects PCI/PRI error words (`0xffff_ffff`, `0xbad*`) unconditionally.
/// - When sole occupant (`allow_sole_gr0_reset == true`): resets whenever
///   [`rc_may_reset_gr`] holds and either `gr_stuck` or a valid context is loaded.
/// - When sharing runlist 0 (`allow_sole_gr0_reset == false`): resets ONLY when GR0 is
///   physically stuck (`gr_stuck == true`) AND `fecs_cur_ctx` carries a valid resident
///   context (`bit 31 == 1`) belonging to the faulting TSG (`is_faulting_context`), proving
///   every unrelated TSG's context is already saved in VRAM and leaving GR0 unreset would
///   wedge the entire GPU.
pub fn rc_may_reset_shared_gr(
    allow_sole_gr0_reset: bool,
    fecs_cur_ctx: u32,
    gr_stuck: bool,
    is_faulting_context: impl Fn(u64) -> bool,
) -> bool {
    if crate::gpu::bar0_poll::is_pri_fault_word(fecs_cur_ctx) {
        return false;
    }
    let valid = (fecs_cur_ctx & 0x8000_0000) != 0;
    let inst = u64::from(fecs_cur_ctx & 0x0fff_ffff) << 12;
    if allow_sole_gr0_reset {
        (!valid || is_faulting_context(inst)) && (gr_stuck || valid)
    } else {
        gr_stuck && valid && is_faulting_context(inst)
    }
}

/// `inst_block_word` for `ADDR_FBMEM` (VID_MEM, target = 0).
#[inline]
pub const fn inst_block_word_vidmem(phys_addr: u64) -> u32 {
    inst_block_word(phys_addr, Aperture::Video)
}

/// `_nv041172rm(class_id)`: maps a method-init class ID to its GR class kind:
/// `0` = 3D, `1` = 2D (`0x902d`), `2` = I2M (`0xa140`/`0xcd40`), `3` = Compute, `4` = unknown.
pub const fn method_class_kind(class_id: u16) -> u32 {
    match class_id {
        0xb097 | 0xb197 | 0xc097 | 0xc197 | 0xc397 | 0xc597 | 0xc697 | 0xc797 | 0xc997 | 0xcb97
        | 0xcd97 | 0xce97 => 0,
        0x902d => 1,
        0xa140 | 0xcd40 => 2,
        0xb0c0 | 0xb1c0 | 0xc0c0 | 0xc1c0 | 0xc3c0 | 0xc5c0 | 0xc6c0 | 0xc7c0 | 0xc9c0 | 0xcbc0
        | 0xcdc0 | 0xcec0 => 3,
        _ => 4,
    }
}

pub use super::bar0_poll::is_pri_fault_word as is_pri_error;

/// Polls GR until idle (`_nv033729rm` core check: `0x400700`, `0x409b00`, `0x200`, `0x40060c`).
pub fn wait_gr_idle<I: Io>(io: &mut I) -> NvStatus {
    for _ in 0..MAX_POLLS {
        // Check PMC_ENABLE_GR before reading PGRAPH registers: when GR is held in
        // reset (e.g. Maxwell GM108 teardown/suspend), GR_STATUS and GR_CUR_CTX
        // return 0xbadf_1100 (PRI_ERROR) and would falsely report TIMEOUT.
        let pmc = io.read32(PMC_ENABLE);
        if is_pri_error(pmc) {
            return TIMEOUT;
        }
        if (pmc & PMC_ENABLE_GR) == 0 {
            return NvStatus::OK;
        }
        let status = io.read32(GR_STATUS);
        let cur = io.read32(GR_CUR_CTX);
        if is_pri_error(status) || is_pri_error(cur) {
            return TIMEOUT;
        }
        if (cur & 0x8000_0000) == 0 {
            return NvStatus::OK;
        }
        let pending = io.read32(GR_ACTIVITY_PENDING);
        if is_pri_error(pending) {
            return TIMEOUT;
        }
        if (pending & 1) == 0 {
            return NvStatus::OK;
        }
        io.delay_us(1);
    }
    TIMEOUT
}

/// `_nv031734rm` (slot `+0xf70`): halt FE ctxsw, force FECS/GPCCS/BE clocks,
/// assert & release ctxsw reset (`0x409614 = 0x70` -> `0x770`), restore clocks, unhalt FE.
pub fn ctxsw_reset<I: Io>(io: &mut I) -> NvStatus {
    io.write32(FE_CTXSW_USER_STATE, 0x12);
    let mut halted = false;
    for _ in 0..MAX_POLLS {
        let state = io.read32(FE_CTXSW_USER_STATE);
        if is_pri_error(state) {
            io.write32(FE_CTXSW_USER_STATE, 0x10);
            return TIMEOUT;
        }
        if (state & 0x10) == 0 {
            halted = true;
            break;
        }
        io.delay_us(1);
    }
    if !halted {
        io.write32(FE_CTXSW_USER_STATE, 0x10);
        return TIMEOUT;
    }

    // Slot +0x1240(1) (_nv031731rm): force FECS/GPCCS/BE clocks on + readback.
    // FE is halted from here until FE_CTXSW_USER_STATE = 0x10; every error exit
    // must issue a best-effort FE unhalt so context switching is not left stopped.
    let fecs_clk = io.read32(FECS_FORCE_CLK);
    if is_pri_error(fecs_clk) {
        io.write32(FE_CTXSW_USER_STATE, 0x10);
        return TIMEOUT;
    }
    io.write32(FECS_FORCE_CLK, fecs_clk | 0x10);
    let _ = io.read32(FECS_FORCE_CLK);
    let gpccs_clk = io.read32(GPCCS_FORCE_CLK);
    if is_pri_error(gpccs_clk) {
        io.write32(FECS_FORCE_CLK, fecs_clk & !0x10);
        let _ = io.read32(FECS_FORCE_CLK);
        io.write32(FE_CTXSW_USER_STATE, 0x10);
        return TIMEOUT;
    }
    io.write32(GPCCS_FORCE_CLK, gpccs_clk | 0x10);
    let _ = io.read32(GPCCS_FORCE_CLK);
    let be_clk = io.read32(BE_FORCE_CLK);
    if is_pri_error(be_clk) {
        io.write32(GPCCS_FORCE_CLK, gpccs_clk & !0x10);
        let _ = io.read32(GPCCS_FORCE_CLK);
        io.write32(FECS_FORCE_CLK, fecs_clk & !0x10);
        let _ = io.read32(FECS_FORCE_CLK);
        io.write32(FE_CTXSW_USER_STATE, 0x10);
        return TIMEOUT;
    }
    io.write32(BE_FORCE_CLK, be_clk | 0x10);
    let _ = io.read32(BE_FORCE_CLK);

    // Slot +0x11a0 (_nv033330rm): ctxsw reset pulse (3 us + readback each).
    let mut cleanup_ok = true;
    io.write32(FECS_CTXSW_RESET_CTL, 0x70);
    io.delay_us(3);
    if is_pri_error(io.read32(FECS_CTXSW_RESET_CTL)) {
        cleanup_ok = false;
    }
    io.write32(FECS_CTXSW_RESET_CTL, 0x770);
    io.delay_us(3);
    if is_pri_error(io.read32(FECS_CTXSW_RESET_CTL)) {
        cleanup_ok = false;
    }

    // Slot +0x1240(0) (_nv031731rm): clear force-clock bit 4 + readback.
    for (reg, prev) in [
        (FECS_FORCE_CLK, fecs_clk),
        (GPCCS_FORCE_CLK, gpccs_clk),
        (BE_FORCE_CLK, be_clk),
    ] {
        let v = io.read32(reg);
        if is_pri_error(v) {
            cleanup_ok = false;
            io.write32(reg, prev & !0x10);
        } else {
            io.write32(reg, v & !0x10);
        }
        let _ = io.read32(reg);
    }
    if !cleanup_ok {
        io.write32(FE_CTXSW_USER_STATE, 0x10);
        return TIMEOUT;
    }

    io.write32(FE_CTXSW_USER_STATE, 0x10);
    for _ in 0..MAX_POLLS {
        let state = io.read32(FE_CTXSW_USER_STATE);
        if is_pri_error(state) {
            return TIMEOUT;
        }
        if (state & 0x10) == 0 {
            return NvStatus::OK;
        }
        io.delay_us(1);
    }
    TIMEOUT
}

/// `_nv031605rm` for a video-memory instance block.
pub fn fecs_bind<I: Io>(io: &mut I, inst_block_phys: u64) -> NvStatus {
    fecs_bind_with_aperture(io, inst_block_phys, Aperture::Video)
}

/// `_nv031605rm`: clears `0x409840 = 0x30`, submits FECS method `0x03` with
/// `inst_block_word(inst_block_phys, aperture)`, polls `0x409800` for `0x10` (ok) or `0x21` (fail).
pub fn fecs_bind_with_aperture<I: Io>(
    io: &mut I,
    inst_block_phys: u64,
    aperture: Aperture,
) -> NvStatus {
    let inst_word = inst_block_word(inst_block_phys, aperture);
    io.write32(FECS_MAILBOX0_CLEAR, 0x30);
    io.write32(FECS_METHOD_DATA, inst_word);
    io.write32(FECS_METHOD_PUSH, FECS_METHOD_BIND);
    for _ in 0..MAX_POLLS {
        let mb0 = io.read32(FECS_MAILBOX0);
        if is_pri_error(mb0) {
            return TIMEOUT;
        }
        if mb0 == 0x10 {
            return NvStatus::OK;
        }
        if mb0 == 0x21 {
            return GENERIC;
        }
        io.delay_us(1);
    }
    TIMEOUT
}

/// `_nv013582rm` for a video-memory instance block.
pub fn fecs_save<I: Io>(io: &mut I, inst_block_phys: u64, method: u32) -> NvStatus {
    fecs_save_with_aperture(io, inst_block_phys, Aperture::Video, method)
}

/// `_nv013582rm` mode 0 (method `0x01`) or mode 2 (method `0x09`):
/// clears `0x409840 = 0x03`, submits FECS method with `inst_block_word(inst_block_phys, aperture)`,
/// polls `0x409800` for `0x01` (ok) or `0x02` (fail).
pub fn fecs_save_with_aperture<I: Io>(
    io: &mut I,
    inst_block_phys: u64,
    aperture: Aperture,
    method: u32,
) -> NvStatus {
    let inst_word = inst_block_word(inst_block_phys, aperture);
    io.write32(FECS_MAILBOX0_CLEAR, 0x03);
    io.write32(FECS_METHOD_DATA, inst_word);
    io.write32(FECS_METHOD_PUSH, method);
    for _ in 0..MAX_POLLS {
        let mb0 = io.read32(FECS_MAILBOX0);
        if is_pri_error(mb0) {
            return TIMEOUT;
        }
        if mb0 == 0x01 {
            return NvStatus::OK;
        }
        if mb0 == 0x02 {
            return GENERIC;
        }
        io.delay_us(1);
    }
    TIMEOUT
}

/// `_nv013582rm` mode 2: FECS WFI golden save (method `0x09`).
pub fn fecs_golden_save<I: Io>(io: &mut I, inst_block_phys: u64) -> NvStatus {
    fecs_save(io, inst_block_phys, FECS_METHOD_GOLDEN_SAVE)
}

/// `_nv033702rm`: unloads the scratch context via FECS bind (method `0x03`) +
/// save/unload (method `0x01`), then clears bit 31 of `0x409b00` (`GR_CUR_CTX`).
pub fn fecs_unload_ctx<I: Io>(io: &mut I, inst_block_phys: u64) -> NvStatus {
    let st = fecs_bind(io, inst_block_phys);
    if st != NvStatus::OK {
        return st;
    }
    let st = fecs_save(io, inst_block_phys, FECS_METHOD_SAVE);
    let cur = io.read32(GR_CUR_CTX);
    if is_pri_error(cur) {
        return if st != NvStatus::OK { st } else { TIMEOUT };
    }
    io.write32(GR_CUR_CTX, cur & 0x7fff_ffff);
    st
}

/// Validates global circular-buffer GPU VAs before any MMIO write.
/// Returns `Ok(false)` for explicit all-zero no-buffer mode, `Ok(true)` when all
/// three VAs are non-zero, aligned, and encodable in 40-bit fields, or
/// `Err(NvStatus::INVALID_ARGUMENT)` for a partially populated or unencodable set.
fn validate_global_cb_vas(cb: &GlobalCtxBuffers) -> Result<bool, NvStatus> {
    let vas = [cb.bundle_cb_va, cb.pagepool_va, cb.attrib_cb_va];
    if vas.iter().all(|&va| va == 0) {
        return Ok(false);
    }
    if vas.contains(&0)
        || cb.pagepool_va & 0xff != 0
        || cb.bundle_cb_va & 0xff != 0
        || cb.attrib_cb_va & 0xfff != 0
        || vas.iter().any(|&va| va >> 40 != 0)
    {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    Ok(true)
}

/// Programs the common Volta/Pascal `PAGEPOOL` and `BUNDLE_CB` registers and
/// returns `(attrib_base, attrib_sz_word)`.
fn write_common_pagepool_and_bundle_cbs<I: Io>(io: &mut I, cb: &GlobalCtxBuffers) -> (u32, u32) {
    let pagepool_base = (cb.pagepool_va >> 8) as u32;
    let bundle_base = (cb.bundle_cb_va >> 8) as u32;
    let bundle_sz_word = 0x8000_0000 | (cb.bundle_cb_size >> 8);
    let attrib_base = (cb.attrib_cb_va >> 12) as u32;
    let attrib_sz_word = 0x8000_0000 | (cb.attrib_cb_size >> 7);

    io.write32(SCC_RM_PAGEPOOL_BASE, pagepool_base);
    io.write32(SCC_RM_PAGEPOOL, 0x8007_d800);
    io.write32(GPCS_GCC_RM_PAGEPOOL_BASE, pagepool_base);
    io.write32(GPCS_GCC_RM_PAGEPOOL, 0);
    io.write32(SCC_RM_BUNDLE_CB_BASE, bundle_base);
    io.write32(SCC_RM_BUNDLE_CB_SIZE, bundle_sz_word);
    io.write32(GPCS_SWDX_RM_BUNDLE_CB_BASE, bundle_base);
    io.write32(GPCS_SWDX_RM_BUNDLE_CB_SIZE, bundle_sz_word);
    (attrib_base, attrib_sz_word)
}

/// `_nv033774rm(..., 0)` + `_nv031689rm` (Rows 9-10 of `_nv033275rm`):
/// programs global circular buffers (`PAGEPOOL`, `BUNDLE_CB`, `ATTRIBUTE_CB`) and
/// per-PPC CB sizes directly into PGRAPH registers before `sw_bundle_init`.
/// Matches `target/trace/b3-bar0.txt` lines 170373-170505.
pub fn program_global_ctx_buffers<I: Io>(
    io: &mut I,
    regions: &GoldenRegions<'_>,
    cb: &GlobalCtxBuffers,
) -> NvStatus {
    match validate_global_cb_vas(cb) {
        Ok(false) => return NvStatus::OK,
        Ok(true) => {}
        Err(st) => return st,
    }
    let (attrib_base, attrib_sz_word) = write_common_pagepool_and_bundle_cbs(io, cb);
    io.write32(0x40_64c8, 0x0180_1680);
    io.write32(0x41_8810, 0x8000_0000 | attrib_base);
    io.write32(0x41_9848, 0x1000_0000 | attrib_base);
    io.write32(0x41_9c2c, 0x1000_0000 | attrib_base);
    io.write32(GPCS_ATTRIB_CB_BASE, attrib_base);
    io.write32(GPCS_ATTRIB_CB_SIZE, attrib_sz_word);
    io.write32(0x40_5830, 0x480);
    io.write32(0x40_585c, 0x800);
    io.write32(0x40_64c4, 0x0200_ffff);

    // `_nv031689rm` -> `_nv031699rm`: per-PPC CB offsets & sizes (3 PPCs per GPC on GV100).
    let gpc_count = usize::from(regions.gpc_count).min(6);
    let mut beta_off = 0x1_e000u32;
    let mut alpha_off = 0u32;
    let mut ppc_global = 0u32;
    for (gpc, &tpc_cnt_u8) in regions.gpc_tpc_counts.iter().enumerate().take(gpc_count) {
        let gpc_base = GPC_UNICAST_BASE + (gpc as u32) * GPC_STRIDE;
        let tpc_cnt = usize::from(tpc_cnt_u8);
        for ppc in 0..3u32 {
            let ppc_base = gpc_base + PPC_IN_GPC_BASE + ppc * PPC_STRIDE;
            let ppc_tpcs = if ppc == 0 && tpc_cnt >= 7 { 3u32 } else { 2u32 };
            io.write32(ppc_base + 0xc0, 0x2730);
            io.write32(ppc_base + 0xf4, beta_off);
            io.write32(ppc_base + 0xf0, 0xd80);
            io.write32(ppc_base + 0xe4, ppc_tpcs * 0x800);
            io.write32(ppc_base + 0xf8, alpha_off);
            io.write32(0x41_8ea0 + ppc_global * 4, 0xd80);
            beta_off += 0x2730;
            alpha_off += ppc_tpcs * 0xc00;
            ppc_global += 1;
        }
    }
    io.write32(0x41_81e4, 0x100);
    io.write32(0x41_befc, 0x100);
    let v = io.read32(0x41_980c);
    if is_pri_error(v) {
        return TIMEOUT;
    }
    io.write32(0x41_980c, v | 0x10);
    let v = io.read32(0x41_be08);
    if is_pri_error(v) {
        return TIMEOUT;
    }
    io.write32(0x41_be08, v | 0x4);
    NvStatus::OK
}

/// GM107 global circular buffers (`_nv031693rm`, `_nv031695rm`, `_nv031690rm`, `_nv031684rm`,
/// `_nv031669rm`, `_nv031637rm` in 580.178.04 `nv-kernel.o_binary`):
/// - Bundle CB: `0x3000` B (`0x4064c8 = 0x0180_02c0`)
/// - Pagepool: `0x80` pages (`0x408010/0x4064cc/0x418e30 = 0x8000_0080`, `0x419008 = 0x80`)
/// - Attrib CB: `attrib_default = 0xaa0`, `attrib_max = 0xff0`, `alpha_default = 0x1000`,
///   `alpha_max = 0x1800`, 1 PPC per GPC (`0x405830 = 0x0aa0_1000`, `0x4064c4 = 0x0400_ffff`).
pub fn program_global_ctx_buffers_gm107<I: Io>(
    io: &mut I,
    regions: &GoldenRegions<'_>,
    cb: &GlobalCtxBuffers,
) -> NvStatus {
    match validate_global_cb_vas(cb) {
        Ok(false) => return NvStatus::OK,
        Ok(true) => {}
        Err(st) => return st,
    }
    const ATTRIB_DEFAULT: u32 = 0xaa0;
    const ATTRIB_MAX: u32 = 0xff0;
    const ALPHA_DEFAULT: u32 = 0x1000;
    const ALPHA_MAX: u32 = 0x1800;
    const PAGEPOOL_PAGES: u32 = 0x80;

    let pagepool_base = (cb.pagepool_va >> 8) as u32;
    let bundle_base = (cb.bundle_cb_va >> 8) as u32;
    let bundle_chunks = (cb.bundle_cb_size >> 8) & 0x7ff;
    let bundle_sz_word = 0x8000_0000 | bundle_chunks;
    let bundle_state_limit = ((cb.bundle_cb_size >> 5).min(0x2c0)) & 0xfff;
    let attrib_base = ((cb.attrib_cb_va >> 12) as u32) & 0x0fff_ffff;

    // `_nv031695rm`: Pagepool.
    io.write32(SCC_RM_PAGEPOOL_BASE, pagepool_base);
    io.write32(SCC_RM_PAGEPOOL, 0x8000_0000 | PAGEPOOL_PAGES);
    io.write32(GPCS_GCC_RM_PAGEPOOL_BASE, pagepool_base);
    io.write32(GPCS_GCC_RM_PAGEPOOL, PAGEPOOL_PAGES);
    io.write32(0x40_64cc, 0x8000_0000 | PAGEPOOL_PAGES);
    io.write32(0x41_8e30, 0x8000_0000 | PAGEPOOL_PAGES);

    // `_nv031693rm`: Bundle CB.
    io.write32(SCC_RM_BUNDLE_CB_BASE, bundle_base);
    io.write32(SCC_RM_BUNDLE_CB_SIZE, bundle_sz_word);
    io.write32(GPCS_SWDX_RM_BUNDLE_CB_BASE, bundle_base);
    io.write32(GPCS_SWDX_RM_BUNDLE_CB_SIZE, bundle_sz_word);
    io.write32(0x40_64c8, (bundle_state_limit << 16) | 0x2c0);

    // `_nv031690rm`: Attrib CB base (GM107: SETUP + PE + MPC; no 0x419e00/0x419e04).
    io.write32(0x41_8810, 0x8000_0000 | attrib_base);
    io.write32(0x41_9848, 0x1000_0000 | attrib_base);
    io.write32(0x41_9c2c, 0x1000_0000 | attrib_base);

    // `_nv031684rm`: Attrib/Alpha CB sizes + per-PPC layout (GM107 has 1 PPC per GPC).
    io.write32(0x40_5830, (ATTRIB_DEFAULT << 16) | ALPHA_DEFAULT);
    io.write32(0x40_64c4, (ALPHA_DEFAULT << 14) | 0xffff);

    let gpc_count = usize::from(regions.gpc_count).min(32);
    let total_tpcs = u32::from(regions.tpc_count);
    let mut beta_off = 0u32;
    let mut alpha_off = total_tpcs.saturating_mul(ATTRIB_MAX);
    let mut ppc_global = 0u32;
    for (gpc, &tpc_cnt_u8) in regions.gpc_tpc_counts.iter().enumerate().take(gpc_count) {
        let tpc_cnt = u32::from(tpc_cnt_u8);
        if tpc_cnt == 0 {
            continue;
        }
        let gpc_base = GPC_UNICAST_BASE + (gpc as u32) * GPC_STRIDE;
        let ppc_base = gpc_base + PPC_IN_GPC_BASE;
        let beta_size = ATTRIB_DEFAULT.saturating_mul(tpc_cnt) & 0xffff;
        let alpha_size = ALPHA_DEFAULT.saturating_mul(tpc_cnt) & 0xffff;
        io.write32(ppc_base + 0xc0, beta_size);
        io.write32(ppc_base + 0xf4, beta_off & 0x3f_ffff);
        io.write32(ppc_base + 0xe4, alpha_size);
        io.write32(ppc_base + 0xf8, alpha_off & 0x3f_ffff);
        io.write32(
            0x41_8ea0 + ppc_global * 4,
            ((beta_size / 3) << 16) | beta_size,
        );
        beta_off = beta_off.saturating_add(ATTRIB_MAX.saturating_mul(tpc_cnt));
        alpha_off = alpha_off.saturating_add(ALPHA_MAX.saturating_mul(tpc_cnt));
        ppc_global += 1;
    }

    // `_nv031687rm` (GM107 OBJGR slot `+0xd48`, called by `_nv033275rm`): enable global
    // circular buffers across PE, WWDX, PD, DS, SETUP, and MPC broadcast registers.
    for (reg, mask) in [
        (0x41_980c, 0x10),
        (0x41_be08, 0x4),
        (0x40_64c0, 0x8000_0000),
        (0x40_5800, 0x0800_0000),
        (0x41_8c6c, 0x1),
        (0x41_9c00, 0x8),
    ] {
        let v = io.read32(reg);
        if is_pri_error(v) {
            return TIMEOUT;
        }
        io.write32(reg, v | mask);
    }
    NvStatus::OK
}

/// Writes the CWD/PD per-GPC TPC counts, `CWD_FS`, and CWD SM-ID forward/inverse tables.
fn write_cwd_pd_tables<I: Io>(
    io: &mut I,
    regions: &GoldenRegions<'_>,
    sm_id: u32,
    cwd_sm_words: &[u32; 16],
    inv_sm_words: &[u32; 16],
) {
    // `_nv033195rm`: CWD and PD per-GPC TPC counts.
    for word_idx in 0..4usize {
        let base = word_idx * 8;
        let mut packed = 0u32;
        for lane in 0..8usize {
            let cnt = u32::from(regions.gpc_tpc_counts[base + lane] & 0xf);
            packed |= cnt << (lane * 4);
        }
        io.write32(CWD_GPC_TPC_ID_BASE + (word_idx as u32) * 4, packed);
        io.write32(PD_GPC_TPC_ID_BASE + (word_idx as u32) * 4, packed);
    }
    io.write32(
        CWD_FS,
        (u32::from(regions.tpc_count) << 8) | u32::from(regions.gpc_count),
    );

    // `_nv033310rm` (slot +0xa80): CWD SM-to-GPC/TPC and inverse GPC/TPC-to-SM tables.
    let num_sm_words = if sm_id == 0 {
        0
    } else {
        (((sm_id - 1) >> 2) + 1).min(16) as usize
    };
    for (i, &w) in cwd_sm_words.iter().enumerate().take(num_sm_words) {
        io.write32(CWD_SM_ID_BASE + (i as u32) * 4, w);
    }
    for (i, &w) in inv_sm_words.iter().enumerate() {
        io.write32(CWD_GPC_TPC_SM_ID_BASE + (i as u32) * 4, w);
    }
}

/// `_nv033196rm` (`_nv033195rm` + `_nv033400rm`/`_nv033409rm` + `_nv033310rm`):
/// programs per-TPC/GPC SM ID registers, CWD/PD per-GPC TPC counts (`0x405870..0x40587c`,
/// `0x406028..0x406034`), `CWD_FS` (`0x405b00 = (tpc_count << 8) | gpc_count`),
/// and CWD SM ID lookup tables (`0x405b60..`, `0x405ba0..0x405bdc`).
pub fn program_cwd_floorsweep<I: Io>(io: &mut I, regions: &GoldenRegions<'_>) {
    if regions.gpc_count == 0 {
        return;
    }
    let gpc_count = usize::from(regions.gpc_count).min(32);

    // `_nv033400rm` -> `_nv033409rm`: program per-GPC/TPC SM IDs.
    let mut sm_id = 0u32;
    let mut cwd_sm_words = [0u32; 16];
    let mut inv_sm_words = [0u32; 16];
    for (gpc, &tpc_cnt_u8) in regions.gpc_tpc_counts.iter().enumerate().take(gpc_count) {
        let tpc_cnt = usize::from(tpc_cnt_u8);
        let gpc_base = GPC_UNICAST_BASE + (gpc as u32) * GPC_STRIDE;
        for tpc in 0..tpc_cnt {
            let tpc_base = gpc_base + TPC_IN_GPC_BASE + (tpc as u32) * TPC_STRIDE;
            io.write32(tpc_base + 0x608, sm_id);
            io.write32(gpc_base + 0xc10 + (tpc as u32) * 4, sm_id & 0xff);
            io.write32(tpc_base + 0x088, sm_id);

            let word = (sm_id / 4) as usize;
            let lane = (sm_id % 4) * 8;
            if word < cwd_sm_words.len() {
                cwd_sm_words[word] |= (((gpc as u32) & 0xf) << 4 | ((tpc as u32) & 0xf)) << lane;
            }
            let inv_idx = (tpc >> 2) * gpc_count + gpc;
            if inv_idx < inv_sm_words.len() {
                inv_sm_words[inv_idx] |= (sm_id & 0xff) << ((tpc & 3) * 8);
            }
            sm_id += 1;
        }
    }

    write_cwd_pd_tables(io, regions, sm_id, &cwd_sm_words, &inv_sm_words);
}

fn wait_fe_bundle_ready<I: Io>(io: &mut I) -> NvStatus {
    for _ in 0..MAX_POLLS {
        let st = io.read32(GR_STATUS);
        if is_pri_error(st) {
            return TIMEOUT;
        }
        if (st & 4) == 0 {
            return NvStatus::OK;
        }
        io.delay_us(1);
    }
    TIMEOUT
}

fn replay_bundle_list<I: Io>(io: &mut I, list: &[u8]) -> NvStatus {
    let mut last_data = 0u32;
    let mut first = true;
    for chunk in list.as_chunks::<8>().0 {
        let addr = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        let data = u32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]);
        if first || data != last_data {
            io.write32(FE_BUNDLE_DATA, data);
            last_data = data;
            first = false;
        }
        io.write32(FE_BUNDLE_ADDR, addr);
        let st = if (addr as i16) == -0x1f00 {
            wait_gr_idle(io)
        } else {
            wait_fe_bundle_ready(io)
        };
        if st != NvStatus::OK {
            return st;
        }
    }
    NvStatus::OK
}

/// `_nv033228rm` (slot +0x1148) + `_nv033739rm` (slot +0x1150):
/// for every `sw_veid_bundle_init` entry with `(addr as i16) != -0x1f00`,
/// broadcasts `addr | ((veid & 0x3f) << 20)` across all 64 GV100 VEIDs;
/// for `(addr as i16) == -0x1f00` (`0xe100`), writes `addr` once and waits for GR idle.
fn replay_veid_bundle_list<I: Io>(io: &mut I, list: &[u8]) -> NvStatus {
    let mut last_data = 0u32;
    let mut first = true;
    for chunk in list.as_chunks::<8>().0 {
        let addr = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        let data = u32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]);
        if first || data != last_data {
            io.write32(FE_BUNDLE_DATA, data);
            last_data = data;
            first = false;
        }
        if (addr as i16) == -0x1f00 {
            io.write32(FE_BUNDLE_ADDR, addr);
            let st = wait_gr_idle(io);
            if st != NvStatus::OK {
                return st;
            }
        } else {
            for veid in 0..GV100_MAX_SUBCTX {
                io.write32(FE_BUNDLE_ADDR, addr | ((veid & 0x3f) << 20));
                let st = wait_fe_bundle_ready(io);
                if st != NvStatus::OK {
                    return st;
                }
            }
        }
    }
    NvStatus::OK
}

fn replay_sw_ctx_load<I: Io>(io: &mut I, list: &[u8]) {
    for chunk in list.as_chunks::<12>().0 {
        let addr = crate::le::idx::u32(chunk, 0);
        let value = crate::le::idx::u32(chunk, 8);
        io.write32(addr, value);
    }
}

fn replay_sw_method_init<I: Io>(io: &mut I, list: &[u8]) {
    let mut last_data = 0u32;
    let mut first = true;
    for chunk in list.as_chunks::<8>().0 {
        let addr = crate::le::idx::u32(chunk, 0);
        let data = crate::le::idx::u32(chunk, 4);
        if method_class_kind(addr as u16) == 4 {
            continue;
        }
        if first || data != last_data {
            io.write32(FE_METHOD_DATA, data);
            last_data = data;
            first = false;
        }
        io.write32(FE_METHOD_ADDR, addr | 0x8000_0000);
    }
}

/// Replays `sw_bundle_init` and `sw_veid_bundle_init` while holding `GR_CLK_GATE_CTRL`
/// bits 18:17 clear (`_nv033490rm`), restoring both `GR_CLK_GATE_CTRL` and
/// `FE_CTXSW_HALT_REG` (`saved_404154`) on every path.
fn replay_bundles_with_clk_gate<I: Io>(
    io: &mut I,
    regions: &GoldenRegions<'_>,
    saved_404154: u32,
) -> NvStatus {
    let saved_clk = io.read32(GR_CLK_GATE_CTRL);
    if is_pri_error(saved_clk) {
        io.write32(FE_CTXSW_HALT_REG, saved_404154);
        return TIMEOUT;
    }
    io.write32(GR_CLK_GATE_CTRL, saved_clk & 0xfff9_ffff);

    io.write32(FE_BUNDLE_CONFIG, 0x8000_0000);
    let mut st = replay_bundle_list(io, regions.sw_bundle_init);
    if st == NvStatus::OK {
        st = replay_veid_bundle_list(io, regions.sw_veid_bundle_init);
    }
    io.write32(FE_BUNDLE_CONFIG, 0);
    if st == NvStatus::OK {
        st = wait_gr_idle(io);
    }
    let clk = io.read32(GR_CLK_GATE_CTRL);
    let clk_err = is_pri_error(clk);
    let restore_clk = if clk_err { saved_clk } else { clk };
    io.write32(GR_CLK_GATE_CTRL, restore_clk | 0x6_0000);
    io.write32(FE_CTXSW_HALT_REG, saved_404154);
    if st != NvStatus::OK {
        return st;
    }
    if clk_err {
        return TIMEOUT;
    }
    NvStatus::OK
}

/// `_nv033275rm`: replays `sw_ctx_load`, global CBs, `sw_bundle_init`,
/// `sw_veid_bundle_init`, and `sw_method_init` onto the bound Graphics context.
pub fn replay_init_lists<I: Io>(
    io: &mut I,
    regions: &GoldenRegions<'_>,
    global_cbs: &GlobalCtxBuffers,
) -> NvStatus {
    let st = wait_gr_idle(io);
    if st != NvStatus::OK {
        return st;
    }

    // sw_ctx_load (netlist region 5): 12-byte (addr, index, value) triples.
    replay_sw_ctx_load(io, regions.sw_ctx_load);

    // Slot +0xbb0 (_nv033574rm).
    let r = io.read32(0x41_9bd8);
    if is_pri_error(r) {
        return TIMEOUT;
    }
    io.write32(0x41_9bd8, (r & 0xffff_f8ff) | 0x300);

    let st = wait_gr_idle(io);
    if st != NvStatus::OK {
        return st;
    }

    // Save & clear 0x404154; abort before modifying or restoring on failed read.
    let saved_404154 = io.read32(FE_CTXSW_HALT_REG);
    if is_pri_error(saved_404154) || is_pri_error(io.read32(FE_CTXSW_HALT_REG)) {
        return TIMEOUT;
    }
    io.write32(FE_CTXSW_HALT_REG, 0);

    // Row 9 & 10: `_nv033774rm(..., 0)` global CBs + `_nv031689rm` per-PPC CBs.
    let st = program_global_ctx_buffers(io, regions, global_cbs);
    if st != NvStatus::OK {
        io.write32(FE_CTXSW_HALT_REG, saved_404154);
        return st;
    }

    // Slot +0xa48 (_nv033196rm -> _nv033195rm): CWD/PD floorsweep + SM ID tables.
    program_cwd_floorsweep(io, regions);

    let st = wait_gr_idle(io);
    if st != NvStatus::OK {
        io.write32(FE_CTXSW_HALT_REG, saved_404154);
        return st;
    }

    let st = replay_bundles_with_clk_gate(io, regions, saved_404154);
    if st != NvStatus::OK {
        return st;
    }

    // sw_method_init (netlist region 7): 8-byte (addr, data) pairs.
    replay_sw_method_init(io, regions.sw_method_init);

    // Slot +0x1008 (_nv031591rm) post-init enables observed in GV100 transcript.
    for (reg, mask) in [
        (0x41_8800, 0x20_0000),
        (0x41_be10, 0x80_0000),
        (0x40_8804, 0x400_0000),
    ] {
        let r = io.read32(reg);
        if is_pri_error(r) {
            return TIMEOUT;
        }
        io.write32(reg, r | mask);
    }

    wait_gr_idle(io)
}

/// Diagnostic outcome of [`create_golden_diag`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GoldenOutcome {
    pub status: NvStatus,
    /// Step where execution stopped (or `7` on full completion):
    /// `1` = pre-idle, `2` = ctxsw_reset, `3` = fecs_bind, `4` = replay_init_lists,
    /// `5` = fecs_golden_save, `6` = fecs_unload_ctx, `7` = post-idle / done.
    pub step: u32,
    pub fecs_mailbox0: u32,
    pub gr_status: u32,
    /// True when FECS context retirement failed (bind timeout or failed cleanup/step-6 unload),
    /// signalling that the caller must quiesce/reset GR before releasing scratch state.
    pub unload_failed: bool,
}

fn create_golden_diag_with<I: Io>(
    io: &mut I,
    inst_block_phys: u64,
    replay: impl FnOnce(&mut I) -> NvStatus,
) -> GoldenOutcome {
    let finish = |io: &mut I, status: NvStatus, step: u32, unload_failed: bool| GoldenOutcome {
        status,
        step,
        fecs_mailbox0: io.read32_diag(FECS_MAILBOX0),
        gr_status: io.read32_diag(GR_STATUS),
        unload_failed,
    };
    let st = wait_gr_idle(io);
    if st != NvStatus::OK {
        return finish(io, st, 1, false);
    }
    let st = ctxsw_reset(io);
    if st != NvStatus::OK {
        return finish(io, st, 2, false);
    }
    let st = fecs_bind(io, inst_block_phys);
    if st != NvStatus::OK {
        // Bind may have already been accepted by FECS before polling failed; attempt
        // ctxsw reset and verify GR idle so callers know whether scratch state is still live.
        let mut diag = finish(io, st, 3, false);
        let reset_ok = ctxsw_reset(io) == NvStatus::OK;
        let idle_ok = wait_gr_idle(io) == NvStatus::OK;
        // Reset and idle alone do not prove the scratch context is unloaded:
        // GR_CUR_CTX bit 31 stays set while it is live.
        let cur = io.read32(GR_CUR_CTX);
        let retired = !is_pri_error(cur) && (cur & 0x8000_0000) == 0;
        if !(reset_ok && idle_ok && retired) {
            diag.unload_failed = true;
        }
        return diag;
    }
    let st = replay(io);
    if st != NvStatus::OK {
        let mut diag = finish(io, st, 4, false);
        if fecs_unload_ctx(io, inst_block_phys) != NvStatus::OK || wait_gr_idle(io) != NvStatus::OK
        {
            diag.unload_failed = true;
            let _ = ctxsw_reset(io);
        }
        return diag;
    }
    let st = fecs_golden_save(io, inst_block_phys);
    if st != NvStatus::OK {
        let mut diag = finish(io, st, 5, false);
        if fecs_unload_ctx(io, inst_block_phys) != NvStatus::OK || wait_gr_idle(io) != NvStatus::OK
        {
            diag.unload_failed = true;
            let _ = ctxsw_reset(io);
        }
        return diag;
    }
    // `_nv033702rm`: unload scratch context and clear GR_CUR_CTX valid bit 31.
    let st = fecs_unload_ctx(io, inst_block_phys);
    if st != NvStatus::OK {
        let diag = finish(io, st, 6, true);
        let _ = ctxsw_reset(io);
        let _ = wait_gr_idle(io);
        return diag;
    }
    let st = wait_gr_idle(io);
    finish(io, st, 7, st != NvStatus::OK)
}

/// Complete GV100 golden context creation sequence with per-step diagnostics.
pub fn create_golden_diag<I: Io>(
    io: &mut I,
    inst_block_phys: u64,
    regions: &GoldenRegions<'_>,
    global_cbs: &GlobalCtxBuffers,
) -> GoldenOutcome {
    create_golden_diag_with(io, inst_block_phys, |io| {
        replay_init_lists(io, regions, global_cbs)
    })
}

/// Exact `580.196.07` `.rodata+0x4ce4660` scale-shift table used by `_nv033641rm`
/// (`Graphics+0xe98` on Pascal) to scale `tpc_total` into `[16, 31]` for `WWDX`.
const PASCAL_WWDX_SCALE_SHIFTS: [u32; 15] = [4, 3, 3, 2, 2, 2, 2, 1, 1, 1, 1, 1, 1, 1, 1];

/// Validates Pascal `GP102`/`GP104`/`GP106` GPC/PPC/TPC topology invariants before any
/// MMIO register is written.
pub fn validate_pascal_topology(
    regions: &GoldenRegions<'_>,
    pascal: &PascalTopology,
) -> Result<(), NvStatus> {
    if regions.gpc_count == 0
        || regions.gpc_count > 6
        || regions.tpc_count == 0
        || regions.tpc_count > 30
        || pascal.gpc_max < regions.gpc_count
        || pascal.gpc_max > 6
        || pascal.tpc_max == 0
        || pascal.tpc_max > 5
        || pascal.max_tpc_per_ppc == 0
        || pascal.min_tpc_per_ppc == 0
        || pascal.min_tpc_per_ppc > pascal.max_tpc_per_ppc
        || pascal.max_tpc_per_ppc > pascal.tpc_max
    {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    let gpc_count = usize::from(regions.gpc_count);
    let active = &regions.gpc_tpc_counts[..gpc_count];
    let unused = &regions.gpc_tpc_counts[gpc_count..];
    if unused.iter().any(|&cnt| cnt != 0) {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    let valid_tpc_bits = (1u8 << pascal.tpc_max) - 1;
    let mut total_tpcs = 0u32;
    let mut observed_min_ppc_tpc = u8::MAX;
    for (gpc, &gpc_tpcs) in active.iter().enumerate() {
        if gpc_tpcs == 0 || gpc_tpcs > pascal.tpc_max {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        let ppc_mask = pascal.ppc_masks[gpc];
        if ppc_mask == 0 || (ppc_mask & !0x7) != 0 {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        let mut gpc_ppc_sum = 0u32;
        let mut seen_tpc_bits = 0u8;
        for ppc in 0..3usize {
            let cnt = pascal.ppc_tpc_counts[gpc][ppc];
            let mask = pascal.ppc_tpc_masks[gpc][ppc];
            if (ppc_mask & (1u8 << ppc)) != 0 {
                if cnt < pascal.min_tpc_per_ppc
                    || cnt > pascal.max_tpc_per_ppc
                    || u32::from(cnt) != mask.count_ones()
                    || (mask & !valid_tpc_bits) != 0
                    || (seen_tpc_bits & mask) != 0
                {
                    return Err(NvStatus::INVALID_ARGUMENT);
                }
                observed_min_ppc_tpc = observed_min_ppc_tpc.min(cnt);
                seen_tpc_bits |= mask;
                gpc_ppc_sum += u32::from(cnt);
            } else if cnt != 0 || mask != 0 {
                return Err(NvStatus::INVALID_ARGUMENT);
            }
        }
        if gpc_ppc_sum != u32::from(gpc_tpcs) {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        total_tpcs += u32::from(gpc_tpcs);
    }
    if total_tpcs != u32::from(regions.tpc_count) || observed_min_ppc_tpc != pascal.min_tpc_per_ppc
    {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    for gpc in gpc_count..6 {
        if pascal.ppc_masks[gpc] != 0
            || pascal.ppc_tpc_counts[gpc] != [0; 3]
            || pascal.ppc_tpc_masks[gpc] != [0; 3]
        {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
    }
    Ok(())
}

/// Validates required Pascal GP10x netlist init-list regions and live PPC/GPC topology.
pub fn validate_regions_gp10x(
    regions: &GoldenRegions<'_>,
    pascal: &PascalTopology,
) -> Result<(), NvStatus> {
    validate_regions_gm107(regions)?;
    validate_pascal_topology(regions, pascal)
}

/// Computes the stock `_nv033215rm` tile map (`[0x1f; 32]` for unused slots)
/// and `row_offset` for Pascal `GP10x`.
#[inline(never)]
pub fn pascal_tile_map(gpc_tpc_counts: &[u8], gpc_count: usize, total: u32) -> (u32, [u8; 32]) {
    let gpcs = gpc_count
        .min(super::gr_init::MAX_GPCS)
        .min(gpc_tpc_counts.len());
    let mut counts = [0u32; super::gr_init::MAX_GPCS];
    for i in 0..gpcs {
        counts[i] = u32::from(gpc_tpc_counts[i]);
    }
    let mut map = [0x1fu8; 32];
    let row_offset = super::gr_init::compute_tile_map(&counts[..gpcs], total, &mut map);
    (row_offset, map)
}

/// Encodes the four `NV_PGRAPH_PRI_GPCS_CRSTR_MAP_TABLE(0..3)` (`0x41_8980..0x41_898c`)
/// words matching `580.196.07` `_nv033647rm` -> `_nv033422rm`: each active tile gets its
/// owning GPC's running within-GPC TPC index (3 bits per entry, 8 entries per word);
/// unused slots above `total` stay zero.
#[inline(never)]
pub fn encode_crstr_tile_map(map: &[u8; 32], total: u32) -> [u32; 4] {
    let mut per_gpc_seen = [0u32; 8];
    let mut words = [0u32; 4];
    let count = (total as usize).min(32);
    for (tile, &owner_byte) in map.iter().take(count).enumerate() {
        let owner = usize::from(owner_byte & 7);
        let idx = per_gpc_seen[owner];
        per_gpc_seen[owner] = idx + 1;
        let word_idx = tile >> 3;
        let lane = (tile & 7) * 4;
        words[word_idx] |= (idx & 7) << lane;
    }
    words
}

/// Exact `_nv053882rm[total - 1] & 0xff_ffff`: `ceil(2^23 / total)` for `CRSTR`/`WWDX`.
#[inline]
pub const fn crstr_share(total: u32) -> u32 {
    if total == 0 {
        0
    } else {
        (1u32 << 23).div_ceil(total) & 0xff_ffff
    }
}

/// Pascal `GP10x` global circular buffers (`gp100_grctx_generate_{pagepool,attrib_cb}`,
/// `gm107_grctx_generate_bundle`, `gp102_grctx_generate_attrib`, `gk104_grctx_generate_unkn`).
#[inline(never)]
pub fn program_global_ctx_buffers_gp10x<I: Io>(
    io: &mut I,
    regions: &GoldenRegions<'_>,
    pascal: &PascalTopology,
    cb: &GlobalCtxBuffers,
) -> NvStatus {
    match validate_global_cb_vas(cb) {
        Ok(false) => return NvStatus::OK,
        Ok(true) => {}
        Err(st) => return st,
    }
    if let Err(st) = validate_pascal_topology(regions, pascal) {
        return st;
    }
    let (attrib_base, attrib_sz_word) = write_common_pagepool_and_bundle_cbs(io, cb);
    io.write32(0x40_64c8, 0x0180_0900);
    io.write32(0x41_8810, 0x8000_0000 | attrib_base);
    io.write32(0x41_9848, 0x1000_0000 | attrib_base);
    io.write32(0x41_9c2c, 0x1000_0000 | attrib_base);
    io.write32(0x41_9b00, attrib_base);
    io.write32(0x41_9b04, attrib_sz_word);
    io.write32(GPCS_ATTRIB_CB_BASE, attrib_base);
    io.write32(GPCS_ATTRIB_CB_SIZE, attrib_sz_word);
    io.write32(0x40_5830, 0x320);
    io.write32(0x40_585c, 0x800);
    io.write32(0x40_64c4, 0x0200_ffff);

    let gpc_count = usize::from(regions.gpc_count);
    let max_tpc = u32::from(pascal.max_tpc_per_ppc);
    let s_max = max_tpc * 0xba8;
    let s_def = max_tpc * 0x320;
    let mut beta_off = u32::from(regions.tpc_count) * 0xc00;
    let mut alpha_off = 0u32;
    let mut ppc_global = 0u32;
    for gpc in 0..gpc_count {
        let gpc_base = GPC_UNICAST_BASE + (gpc as u32) * GPC_STRIDE;
        let ppc_mask = pascal.ppc_masks[gpc];
        for ppc in 0..3u32 {
            if (ppc_mask & (1u8 << ppc)) != 0 {
                let ppc_base = gpc_base + PPC_IN_GPC_BASE + ppc * PPC_STRIDE;
                let ppc_tpcs = u32::from(pascal.ppc_tpc_counts[gpc][ppc as usize]);
                io.write32(ppc_base + 0xc0, s_max);
                io.write32(gpc_base + 0xc44 + ppc * 4, s_def);
                io.write32(ppc_base + 0xf4, beta_off);
                io.write32(ppc_base + 0xf0, s_def);
                io.write32(ppc_base + 0xe4, ppc_tpcs * 0x800);
                beta_off += s_max;
                io.write32(ppc_base + 0xf8, alpha_off);
                alpha_off += ppc_tpcs * 0xc00;
                io.write32(0x41_8ea0 + ppc_global * 4, s_def);
            }
            ppc_global += 1;
        }
    }
    io.write32(0x41_81e4, 0x100);
    io.write32(0x41_befc, 0x100);
    // `gk104_grctx_generate_unkn`: enable attrib/bundle/sked gates.
    for (reg, bit) in [
        (0x41_8c6c, 0x0000_0001u32),
        (0x41_980c, 0x0000_0010),
        (0x41_be08, 0x0000_0004),
        (0x40_64c0, 0x8000_0000),
        (0x40_5800, 0x0800_0000),
        (0x41_9c00, 0x0000_0008),
    ] {
        let v = io.read32(reg);
        if is_pri_error(v) {
            return TIMEOUT;
        }
        io.write32(reg, v | bit);
    }
    NvStatus::OK
}

/// Exact `580.196.07` `_nv033641rm` (`Graphics+0xe98` on `GP106`/`GP107`/`GP108`,
/// called by `_nv033199rm` during golden context initialization after `sw_ctx_load`):
/// overwrites the GP102-default `GPM/PD` (`0x41_8b08..1c`, `0x41_8bb8`), `WWDX`
/// (`0x41_bf00..14`, `0x41_bfd0`, `0x41_bfe4`), and `RSTR2D` (`0x40_780c..20`, `0x40_78bc`)
/// screen-space tile-distribution tables with the live GPC/TPC topology.
#[inline(never)]
fn program_pascal_screen_tile_map<I: Io>(io: &mut I, regions: &GoldenRegions<'_>) {
    let total = u32::from(regions.tpc_count);
    if total == 0 || regions.gpc_count == 0 {
        return;
    }
    let (row_offset, map) = pascal_tile_map(
        &regions.gpc_tpc_counts,
        usize::from(regions.gpc_count),
        total,
    );
    let mut words = [0u32; 6];
    for w in 0..5usize {
        let mut word = 0u32;
        for k in 0..6usize {
            word |= u32::from(map[w * 6 + k] & 7) << (k * 5);
        }
        words[w] = word;
    }
    words[5] = u32::from(map[30] & 7) | (u32::from(map[31] & 7) << 5);

    let cfg_hdr = ((total << 8) & 0xff00) | (row_offset & 0xff);
    io.write32(0x41_8bb8, cfg_hdr);
    for (i, &w) in words.iter().enumerate() {
        io.write32(0x41_8b08 + (i as u32) * 4, w);
    }

    let shift = if total <= PASCAL_WWDX_SCALE_SHIFTS.len() as u32 {
        PASCAL_WWDX_SCALE_SHIFTS[(total - 1) as usize]
    } else {
        0
    };
    let scaled = total << shift;
    if scaled != 0 {
        let wwdx_cfg = cfg_hdr
            | ((scaled & 0x1f) << 16)
            | ((shift & 7) << 21)
            | (((32 % scaled) & 0x1f) << 24);
        io.write32(0x41_bfd0, wwdx_cfg);
        let wwdx_mod = ((64 % scaled) & 0x1f)
            | (((128 % scaled) & 0x1f) << 5)
            | (((256 % scaled) & 0x1f) << 10)
            | (((512 % scaled) & 0x1f) << 15)
            | (((1024 % scaled) & 0x1f) << 20)
            | (((2048 % scaled) & 0x1f) << 25);
        io.write32(0x41_bfe4, wwdx_mod);
        for (i, &w) in words.iter().enumerate() {
            io.write32(0x41_bf00 + (i as u32) * 4, w);
        }
    }

    io.write32(0x40_78bc, cfg_hdr);
    for (i, &w) in words.iter().enumerate() {
        io.write32(0x40_780c + (i as u32) * 4, w);
    }
}

/// Pascal `GP10x` CWD/PD floorsweep, striped SM ID tables, screen-space tile map,
/// dist-skip table (`0x40_64d0..0x40_64ec`), and TPC mask (`0x40_41c4`).
#[inline(never)]
pub fn program_cwd_floorsweep_gp10x<I: Io>(
    io: &mut I,
    regions: &GoldenRegions<'_>,
    pascal: &PascalTopology,
) -> NvStatus {
    if let Err(st) = validate_pascal_topology(regions, pascal) {
        return st;
    }
    let gpc_count = usize::from(regions.gpc_count);
    let gpc_max = usize::from(pascal.gpc_max);
    let tpc_max = usize::from(pascal.tpc_max);

    // `gm200_gr_oneinit_sm_id` + `gm107_grctx_generate_sm_id` + `gp100_grctx_generate_smid_config`:
    // stripe SM IDs across GPCs first, write TPC `+0x698`, and index inverse table by `gpc_max`.
    let mut sm_id = 0u32;
    let mut cwd_sm_words = [0u32; 16];
    let mut inv_sm_words = [0u32; 16];
    for tpc in 0..tpc_max {
        for (gpc, &tpc_cnt_u8) in regions.gpc_tpc_counts.iter().enumerate().take(gpc_count) {
            if tpc >= usize::from(tpc_cnt_u8) {
                continue;
            }
            let gpc_base = GPC_UNICAST_BASE + (gpc as u32) * GPC_STRIDE;
            let tpc_base = gpc_base + TPC_IN_GPC_BASE + (tpc as u32) * TPC_STRIDE;
            io.write32(tpc_base + 0x698, sm_id);
            io.write32(gpc_base + 0xc10 + (tpc as u32) * 4, sm_id & 0xff);
            io.write32(tpc_base + 0x088, sm_id);

            let word = (sm_id / 4) as usize;
            let lane = (sm_id % 4) * 8;
            if word < cwd_sm_words.len() {
                cwd_sm_words[word] |= (((gpc as u32) & 0xf) << 4 | ((tpc as u32) & 0xf)) << lane;
            }
            let inv_idx = (tpc >> 2) * gpc_max + gpc;
            if inv_idx < inv_sm_words.len() {
                inv_sm_words[inv_idx] |= (sm_id & 0xff) << ((tpc & 3) * 8);
            }
            sm_id += 1;
        }
    }

    // `_nv033199rm` -> `Graphics+0xe98` (`_nv033641rm`): program screen-space tile map
    // across `GPM/PD` (`0x41_8b08..`), `WWDX` (`0x41_bf00..`), and `RSTR2D` (`0x40_780c..`).
    program_pascal_screen_tile_map(io, regions);

    // `gm200_grctx_generate_dist_skip_table`: `0x40_64d0..0x40_64ec`.
    let mut skip_bytes = [0u8; 32];
    for gpc in 0..gpc_count {
        for ppc in 0..3usize {
            let mut n = pascal.ppc_tpc_counts[gpc][ppc];
            if n > pascal.min_tpc_per_ppc {
                let tm = pascal.ppc_tpc_masks[gpc][ppc];
                let mut drop = tm;
                while n > pascal.min_tpc_per_ppc {
                    drop &= drop.wrapping_sub(1);
                    n -= 1;
                }
                skip_bytes[gpc] |= tm ^ drop;
            }
        }
    }
    for i in 0..8usize {
        let word = crate::le::idx::u32(&skip_bytes, i * 4);
        io.write32(0x40_64d0 + (i as u32) * 4, word);
    }
    // `gm200_grctx_generate_r406500` and `gm200_grctx_generate_tpc_mask`.
    io.write32(0x40_6500, 0);
    let mut tpc_mask = 0u32;
    let stride = u32::from(pascal.tpc_max);
    for (gpc, &cnt) in regions.gpc_tpc_counts.iter().enumerate().take(gpc_count) {
        let shift = (gpc as u32) * stride;
        tpc_mask |= ((1u32 << cnt) - 1) << shift;
    }
    io.write32(0x40_41c4, tpc_mask);

    write_cwd_pd_tables(io, regions, sm_id, &cwd_sm_words, &inv_sm_words);
    NvStatus::OK
}

/// Pascal `GP10x` init-list replay (`_nv033275rm`): replays `sw_ctx_load`,
/// `program_global_ctx_buffers_gp10x`, `program_cwd_floorsweep_gp10x`,
/// `sw_bundle_init` / `sw_veid_bundle_init` under `GR_CLK_GATE_CTRL`,
/// `sw_method_init`, and `gm200_grctx_generate_r419a3c` (`0x41_9a3c &= !0x14`).
pub fn replay_init_lists_gp10x<I: Io>(
    io: &mut I,
    regions: &GoldenRegions<'_>,
    pascal: &PascalTopology,
    global_cbs: &GlobalCtxBuffers,
) -> NvStatus {
    if let Err(st) = validate_regions_gp10x(regions, pascal) {
        return st;
    }
    if let Err(st) = validate_global_cb_vas(global_cbs) {
        return st;
    }
    let st = wait_gr_idle(io);
    if st != NvStatus::OK {
        return st;
    }
    replay_sw_ctx_load(io, regions.sw_ctx_load);
    let st = wait_gr_idle(io);
    if st != NvStatus::OK {
        return st;
    }
    let saved_404154 = io.read32(FE_CTXSW_HALT_REG);
    if is_pri_error(saved_404154) || is_pri_error(io.read32(FE_CTXSW_HALT_REG)) {
        return TIMEOUT;
    }
    io.write32(FE_CTXSW_HALT_REG, 0);

    let st = program_global_ctx_buffers_gp10x(io, regions, pascal, global_cbs);
    if st != NvStatus::OK {
        io.write32(FE_CTXSW_HALT_REG, saved_404154);
        return st;
    }
    let st = program_cwd_floorsweep_gp10x(io, regions, pascal);
    if st != NvStatus::OK {
        io.write32(FE_CTXSW_HALT_REG, saved_404154);
        return st;
    }
    let st = wait_gr_idle(io);
    if st != NvStatus::OK {
        io.write32(FE_CTXSW_HALT_REG, saved_404154);
        return st;
    }
    let st = replay_bundles_with_clk_gate(io, regions, saved_404154);
    if st != NvStatus::OK {
        return st;
    }
    replay_sw_method_init(io, regions.sw_method_init);

    // `gm200_grctx_generate_r419a3c`: clear bits 2 & 4 on Pascal GP10x.
    let r = io.read32(0x41_9a3c);
    if is_pri_error(r) {
        return TIMEOUT;
    }
    io.write32(0x41_9a3c, r & !0x14);
    wait_gr_idle(io)
}

/// Complete Pascal `GP10x` golden context creation sequence with per-step diagnostics.
pub fn create_golden_diag_gp10x<I: Io>(
    io: &mut I,
    inst_block_phys: u64,
    regions: &GoldenRegions<'_>,
    pascal: &PascalTopology,
    global_cbs: &GlobalCtxBuffers,
) -> GoldenOutcome {
    if let Err(st) = validate_regions_gp10x(regions, pascal)
        .and_then(|()| validate_global_cb_vas(global_cbs).map(|_| ()))
    {
        return GoldenOutcome {
            status: st,
            step: 0,
            fecs_mailbox0: 0,
            gr_status: 0,
            unload_failed: false,
        };
    }
    create_golden_diag_with(io, inst_block_phys, |io| {
        replay_init_lists_gp10x(io, regions, pascal, global_cbs)
    })
}

/// GM107 CWD/PD floorsweep + SM ID programming (`_nv033405rm` writes `TPC + 0x698`,
/// `GPC + 0xc10 + tpc*4`, `TPC + 0x088`, and `_nv033340rm` writes `0x406500 = 1`).
pub fn program_cwd_floorsweep_gm107<I: Io>(io: &mut I, regions: &GoldenRegions<'_>) -> NvStatus {
    // Direct callers get the same topology checks as the replay path.
    if let Err(st) = validate_regions_gm107(regions) {
        return st;
    }
    let gpc_count = usize::from(regions.gpc_count).min(32);

    let mut sm_id = 0u32;
    let mut cwd_sm_words = [0u32; 16];
    let mut inv_sm_words = [0u32; 16];
    for (gpc, &tpc_cnt_u8) in regions.gpc_tpc_counts.iter().enumerate().take(gpc_count) {
        let tpc_cnt = usize::from(tpc_cnt_u8);
        let gpc_base = GPC_UNICAST_BASE + (gpc as u32) * GPC_STRIDE;
        for tpc in 0..tpc_cnt {
            let tpc_base = gpc_base + TPC_IN_GPC_BASE + (tpc as u32) * TPC_STRIDE;
            io.write32(tpc_base + 0x698, sm_id);
            io.write32(gpc_base + 0xc10 + (tpc as u32) * 4, sm_id & 0xff);
            io.write32(tpc_base + 0x088, sm_id);

            let word = (sm_id / 4) as usize;
            let lane = (sm_id % 4) * 8;
            if word < cwd_sm_words.len() {
                cwd_sm_words[word] |= (((gpc as u32) & 0xf) << 4 | ((tpc as u32) & 0xf)) << lane;
            }
            let inv_idx = (tpc >> 2) * gpc_count + gpc;
            if inv_idx < inv_sm_words.len() {
                inv_sm_words[inv_idx] |= (sm_id & 0xff) << ((tpc & 3) * 8);
            }
            sm_id += 1;
        }
    }

    for word_idx in 0..4usize {
        let base = word_idx * 8;
        let mut packed = 0u32;
        for lane in 0..8usize {
            let cnt = u32::from(regions.gpc_tpc_counts[base + lane] & 0xf);
            packed |= cnt << (lane * 4);
        }
        io.write32(CWD_GPC_TPC_ID_BASE + (word_idx as u32) * 4, packed);
        io.write32(PD_GPC_TPC_ID_BASE + (word_idx as u32) * 4, packed);
    }
    for i in 0..8u32 {
        io.write32(0x40_64d0 + i * 4, 0);
    }
    io.write32(0x40_6500, 1);
    io.write32(
        CWD_FS,
        (u32::from(regions.tpc_count) << 8) | u32::from(regions.gpc_count),
    );
    if regions.tpc_count > 0 && regions.tpc_count < 32 {
        io.write32(0x40_41c4, (1u32 << regions.tpc_count) - 1);
    }

    let num_sm_words = if sm_id == 0 {
        0
    } else {
        (((sm_id - 1) >> 2) + 1).min(16) as usize
    };
    for (i, &w) in cwd_sm_words.iter().enumerate().take(num_sm_words) {
        io.write32(CWD_SM_ID_BASE + (i as u32) * 4, w);
    }
    for (i, &w) in inv_sm_words.iter().enumerate() {
        io.write32(CWD_GPC_TPC_SM_ID_BASE + (i as u32) * 4, w);
    }
    NvStatus::OK
}

/// Validates required GM107 netlist init-list regions and record widths before touching GR:
/// - Required: `sw_ctx_load` (non-empty, 12-byte records), `sw_bundle_init` (non-empty, 8-byte
///   records), `sw_method_init` (non-empty, 8-byte records), and live GPC/TPC counts.
/// - Optional on GM107: `sw_veid_bundle_init` (may be empty; if present, must be 8-byte aligned).
pub fn validate_regions_gm107(regions: &GoldenRegions<'_>) -> Result<(), NvStatus> {
    if regions.sw_ctx_load.is_empty()
        || !regions.sw_ctx_load.len().is_multiple_of(12)
        || regions.sw_bundle_init.is_empty()
        || !regions.sw_bundle_init.len().is_multiple_of(8)
        || regions.sw_method_init.is_empty()
        || !regions.sw_method_init.len().is_multiple_of(8)
        || !regions.sw_veid_bundle_init.len().is_multiple_of(8)
        || regions.gpc_count == 0
        || regions.gpc_count > 32
        || regions.tpc_count == 0
    {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    let gpc_count = usize::from(regions.gpc_count).min(32);
    let active = &regions.gpc_tpc_counts[..gpc_count];
    let unused = &regions.gpc_tpc_counts[gpc_count..];
    // Each count is packed into a 4-bit register field, unused GPC entries
    // must stay zero, and the active counts are the total TPC count.
    let total: u32 = active.iter().map(|&count| u32::from(count)).sum();
    if active.iter().any(|&count| count > 0xf)
        || unused.iter().any(|&count| count != 0)
        || total != u32::from(regions.tpc_count)
    {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    Ok(())
}

/// GM107 init-list replay (`_nv033275rm` Maxwell 1 variant): replays `sw_ctx_load`,
/// GM107 global CBs (`program_global_ctx_buffers_gm107`), `program_cwd_floorsweep_gm107`,
/// `sw_bundle_init`, `sw_method_init`, and `_nv031590rm` (`0x418800`/`0x41be10`).
pub fn replay_init_lists_gm107<I: Io>(
    io: &mut I,
    regions: &GoldenRegions<'_>,
    global_cbs: &GlobalCtxBuffers,
) -> NvStatus {
    if let Err(st) = validate_regions_gm107(regions) {
        return st;
    }
    let st = wait_gr_idle(io);
    if st != NvStatus::OK {
        return st;
    }
    replay_sw_ctx_load(io, regions.sw_ctx_load);
    let st = wait_gr_idle(io);
    if st != NvStatus::OK {
        return st;
    }
    let saved_404154 = io.read32(FE_CTXSW_HALT_REG);
    if is_pri_error(saved_404154) || is_pri_error(io.read32(FE_CTXSW_HALT_REG)) {
        return TIMEOUT;
    }
    io.write32(FE_CTXSW_HALT_REG, 0);

    let st = program_global_ctx_buffers_gm107(io, regions, global_cbs);
    if st != NvStatus::OK {
        io.write32(FE_CTXSW_HALT_REG, saved_404154);
        return st;
    }
    let st = program_cwd_floorsweep_gm107(io, regions);
    if st != NvStatus::OK {
        return st;
    }

    let st = wait_gr_idle(io);
    if st != NvStatus::OK {
        io.write32(FE_CTXSW_HALT_REG, saved_404154);
        return st;
    }
    // GM107 slot `+0x1248` (`_nv033491rm`) is a no-op; preserve `sw_non_ctx_load`'s `0x40_0088`.
    io.write32(FE_BUNDLE_CONFIG, 0x8000_0000);
    let st = replay_bundle_list(io, regions.sw_bundle_init);
    io.write32(FE_BUNDLE_CONFIG, 0);
    io.write32(FE_CTXSW_HALT_REG, saved_404154);
    if st != NvStatus::OK {
        return st;
    }
    let st = wait_gr_idle(io);
    if st != NvStatus::OK {
        return st;
    }
    replay_sw_method_init(io, regions.sw_method_init);
    // GM107 slot `+0x1008` (`_nv031590rm`): GPC/PPC post-init enables.
    for (reg, mask) in [(0x41_8800, 0x20_0000), (0x41_be10, 0x80_0000)] {
        let r = io.read32(reg);
        if is_pri_error(r) {
            return TIMEOUT;
        }
        io.write32(reg, r | mask);
    }
    wait_gr_idle(io)
}

/// GM107 `_nv031734rm` (slot `+0xf70`): halt FE ctxsw (`0x404170 = 0x12`), assert & release
/// ctxsw reset (`_nv033330rm`: `0x409614 = 0x70` -> `0x770`), unhalt FE (`0x404170 = 0x10`).
/// Slot `+0x1240` is no-op stub `_nv031732rm` on GM107 (no Volta/Pascal force-clock writes).
pub fn ctxsw_reset_gm107<I: Io>(io: &mut I) -> NvStatus {
    io.write32(FE_CTXSW_USER_STATE, 0x12);
    let mut halted = false;
    for _ in 0..MAX_POLLS {
        let state = io.read32(FE_CTXSW_USER_STATE);
        if is_pri_error(state) {
            io.write32(FE_CTXSW_USER_STATE, 0x10);
            return TIMEOUT;
        }
        if (state & 0x10) == 0 {
            halted = true;
            break;
        }
        io.delay_us(1);
    }
    if !halted {
        io.write32(FE_CTXSW_USER_STATE, 0x10);
        return TIMEOUT;
    }

    io.write32(FECS_CTXSW_RESET_CTL, 0x70);
    io.delay_us(3);
    let assert_readback = io.read32(FECS_CTXSW_RESET_CTL);
    // Release the reset even when the assert readback reported a PRI error:
    // it must never stay asserted, and FE is unhalted either way.
    io.write32(FECS_CTXSW_RESET_CTL, 0x770);
    io.delay_us(3);
    let release_readback = io.read32(FECS_CTXSW_RESET_CTL);
    if is_pri_error(assert_readback) || is_pri_error(release_readback) {
        io.write32(FE_CTXSW_USER_STATE, 0x10);
        return TIMEOUT;
    }

    io.write32(FE_CTXSW_USER_STATE, 0x10);
    for _ in 0..MAX_POLLS {
        let state = io.read32(FE_CTXSW_USER_STATE);
        if is_pri_error(state) {
            return TIMEOUT;
        }
        if (state & 0x10) == 0 {
            return NvStatus::OK;
        }
        io.delay_us(1);
    }
    TIMEOUT
}

/// Complete GM107 golden context creation sequence with per-step diagnostics.
pub fn create_golden_diag_gm107<I: Io>(
    io: &mut I,
    inst_block_phys: u64,
    regions: &GoldenRegions<'_>,
    global_cbs: &GlobalCtxBuffers,
) -> GoldenOutcome {
    let finish = |io: &mut I, status: NvStatus, step: u32, unload_failed: bool| GoldenOutcome {
        status,
        step,
        fecs_mailbox0: io.read32_diag(FECS_MAILBOX0),
        gr_status: io.read32_diag(GR_STATUS),
        unload_failed,
    };
    if let Err(st) = validate_regions_gm107(regions) {
        return GoldenOutcome {
            status: st,
            step: 0,
            fecs_mailbox0: 0,
            gr_status: 0,
            unload_failed: false,
        };
    }
    let st = wait_gr_idle(io);
    if st != NvStatus::OK {
        return finish(io, st, 1, false);
    }
    let st = ctxsw_reset_gm107(io);
    if st != NvStatus::OK {
        return finish(io, st, 2, false);
    }
    io.write32(0x40_802c, 1);
    let st = fecs_bind(io, inst_block_phys);
    if st != NvStatus::OK {
        // Bind may have already been accepted by FECS before polling failed; reset ctxsw
        // and flag `unload_failed` so the caller quiesces GR before releasing scratch state.
        let diag = finish(io, st, 3, true);
        let _ = ctxsw_reset_gm107(io);
        return diag;
    }
    let st = replay_init_lists_gm107(io, regions, global_cbs);
    if st != NvStatus::OK {
        let mut diag = finish(io, st, 4, false);
        if fecs_unload_ctx(io, inst_block_phys) != NvStatus::OK || wait_gr_idle(io) != NvStatus::OK
        {
            diag.unload_failed = true;
            let _ = ctxsw_reset_gm107(io);
        }
        return diag;
    }
    let st = fecs_golden_save(io, inst_block_phys);
    if st != NvStatus::OK {
        let mut diag = finish(io, st, 5, false);
        if fecs_unload_ctx(io, inst_block_phys) != NvStatus::OK || wait_gr_idle(io) != NvStatus::OK
        {
            diag.unload_failed = true;
            let _ = ctxsw_reset_gm107(io);
        }
        return diag;
    }
    let st = fecs_unload_ctx(io, inst_block_phys);
    if st != NvStatus::OK {
        let diag = finish(io, st, 6, true);
        let _ = ctxsw_reset_gm107(io);
        return diag;
    }
    let st = wait_gr_idle(io);
    finish(io, st, 7, st != NvStatus::OK)
}

/// Complete GV100 golden context creation sequence:
/// 1. `wait_gr_idle`
/// 2. `ctxsw_reset` (`_nv031734rm`)
/// 3. `fecs_bind` (`_nv031605rm`)
/// 4. `replay_init_lists` (`_nv033275rm`)
/// 5. `fecs_golden_save` (`_nv013582rm` mode 2)
/// 6. `fecs_unload_ctx` (`_nv033702rm`)
/// 7. `wait_gr_idle`
///
/// The caller must have initialized `inst_block_phys` with a valid GV100 V2 page directory
/// (`0x200/0x204`, `0x208`, `0x298/0x2a0..`) mapping the target VRAM context buffer at a GPU VA,
/// committed `NV_RAMIN_ENGINE_WFI_PTR_LO/HI` (`0x210/0x214`) to `(va & !0xfff) | 4` (`MODE_VIRTUAL`),
/// set `RAMFC + 0xac |= 0x1_0000`, flushed the MMU TLB, and written `1` to `ctx_buf + 0x1c`.
pub fn create_golden<I: Io>(
    io: &mut I,
    inst_block_phys: u64,
    regions: &GoldenRegions<'_>,
) -> NvStatus {
    create_golden_diag(io, inst_block_phys, regions, &GlobalCtxBuffers::default()).status
}


// ---- GP104/Pascal proven golden-context path (ported from Gen 700) ----
/// PFIFO engine status (`0x2640 + id*8`, gk104 layout: bit 31 busy,
pub const FIFO_ENGINE_STATUS: u32 = 0x26_40;

/// PFIFO runlist base/submit pair (`0x2270`/`0x2274`); the submit word's
/// bits 23:20 select the runlist and the low 16 bits count its entries.
pub const FIFO_RUNLIST_BASE: u32 = 0x22_70;

pub const FECS_TRACEPC: u32 = 0x40_914c;

pub const GPCCS_TRACEPC: u32 = 0x41_a14c;

/// PGRAPH command FIFO control: bit 0 `PULL` enables executing commands
/// arriving through `DISPATCH_CMD`; bit 16 is normally set too. The reference
/// leaves `0x400500 = 0x10001` for the whole golden create (reference 217516.448).
pub const PGRAPH_FIFO_CONTROL: u32 = 0x40_0500;

/// PGRAPH command FIFO status: bit 0 `EMPTY`, bits 4-15 `OCCUPIED`,
/// bits 16-23 `GET`, bits 24-31 `PUT`.
pub const PGRAPH_FIFO_STATUS: u32 = 0x40_0504;

/// PFIFO flush control (`NV_PFIFO_FLUSH`). The reference's golden create issues
/// `0x70000 = 1` (GR engine) just before the ctxsw reset (reference 217533.836732;
/// the readback is 0). Gen 379 pairs it with the GR-context invalidate so
/// the following bind arms a real context load.
pub const NV_PFIFO_FLUSH: u32 = 0x70_000;

/// FECS host interrupt status: bit 0 = ucode/method error, bit 19 = watchdog.
/// Nouveau's `gf100_gr_ctxctl_isr` decodes the error block and W1C-acks the
/// status through [`FECS_INTR_ACK`]; nothing in our path ever did.
pub const FECS_INTR_STATUS: u32 = 0x40_9c18;

pub const FECS_INTR_ACK: u32 = 0x40_9c20;

pub const FECS_ERR_CLASS: u32 = 0x40_9808;

pub const FECS_ERR_ADDR: u32 = 0x40_980c;

pub const FECS_ERR_DATA: u32 = 0x40_9810;

pub const FECS_ERR_CODE: u32 = 0x40_9814;

pub const MMU_INVALIDATE_PDB: u32 = 0x10_0cb8;

pub const MMU_INVALIDATE_UPPER: u32 = 0x10_0cec;

pub const MMU_INVALIDATE_TRIGGER: u32 = 0x10_0cbc;

pub const MMU_INVALIDATE_STATUS: u32 = 0x10_0c80;

/// PGRAPH SCC RAM init trigger. GP104 `gf100_grctx_generate` (nouveau,
/// analysis: `nvkm_wr32(device, 0x40802c, 1)` "Init SCC RAM") issues this
/// after the ctxsw reset and before the FECS bind / golden pack. The
/// installed GP104 netlist `sw_ctx.bin` does not contain the word (518
/// 12-byte records checked), so no generation before 378 ever wrote it.
pub const PGRAPH_SCC_RAM_INIT: u32 = 0x40_802c;

/// PMC PFIFO engine control. `gf100_grctx_generate_main` clears it for
/// the whole MMIO + icmd pack (`nvkm_mc_unk260(device, 0)`) and restores
/// 1 after the `sw_method_init` replay (`nvkm_mc_unk260(device, 1)`).
pub const PMC_UNK260: u32 = 0x260;

/// GP104 `gp102_grctx_generate_attrib` constants (`gp104_grctx` in
/// nouveau's ctxgp104.c): attrib_nr = 0x320, alpha_nr = 0x800,
/// alpha_nr_max = 0xc00, gfxp_nr = 0xba8.
pub const GP104_ATTRIB_NR: u32 = 0x320;

pub const GP104_ALPHA_NR: u32 = 0x800;

pub const GP104_ALPHA_NR_MAX: u32 = 0xc00;

pub const GP104_GFXP_NR: u32 = 0xba8;

/// FECS ctxsw-control mailbox (`0x409804`), the status word of the
/// `0xffffffff`-data method family (`gf100_gr_fecs_ctrl_ctxsw`).
pub const FECS_MAILBOX1: u32 = 0x40_9804;

/// programs per-TPC/GPC SM ID registers, CWD/PD per-GPC TPC counts (`0x405870..0x40587c`,
/// `0x406028..0x406034`), `CWD_FS` (`0x405b00 = (tpc_count << 8) | gpc_count`),
/// and CWD SM ID lookup tables (`0x405b60..`, `0x405ba0..0x405bdc`).
///
/// Gen 640: shared `gf117_grctx_generate_rop_mapping` result. The boot
/// golden save rebuilds its context image from the FECS template, which
/// restores the static `sw_ctx` defaults on the GPC/TPC-broadcast words
/// (`418bxx`/`41bfxx`) on every channel load, so the kernel also needs
/// these values for its per-channel MMIO patch list.
#[derive(Clone, Copy)]
pub struct RopMapping {
    pub row_word: u32,
    pub data: [u32; 6],
    pub data2: [u32; 2],
}

/// Derive `gf117_grctx_generate_rop_mapping` from the live GPC/TPC
/// geometry (`gf100_gr_oneinit_tiles` + the GP104 row-offset rule).
pub fn compute_rop_mapping(gpc_tpc_counts: &[u8]) -> Option<RopMapping> {
    let gpc_count = gpc_tpc_counts.len().min(32);
    let mut tpc_total = 0u32;
    let mut tpc_max = 0u32;
    let mut i = 0usize;
    while i < gpc_count {
        let n = u32::from(gpc_tpc_counts[i]);
        tpc_total += n;
        if n > tpc_max {
            tpc_max = n;
        }
        i += 1;
    }
    if gpc_count == 0 || tpc_total == 0 {
        return None;
    }
    let row_offset: u32 = match tpc_total {
        15 => 0x06,
        14 => 0x05,
        13 => 0x02,
        11 => 0x07,
        10 => 0x06,
        7 | 5 => 0x01,
        3 => 0x02,
        2 | 1 => 0x01,
        _ => {
            let primes = [3u32, 5, 7, 11, 13, 17, 19, 23, 29, 31, 37, 41, 43, 47, 53, 59, 61];
            let mut r = 3u32;
            for &p in primes.iter() {
                if tpc_total % p != 0 {
                    r = p;
                    break;
                }
            }
            r
        }
    };
    let mut gpc_map = [0u8; 32];
    let mut i = 0usize;
    while i < gpc_count {
        gpc_map[i] = i as u8;
        i += 1;
    }
    let mut sorted = false;
    while !sorted {
        sorted = true;
        let mut j = 0usize;
        while j + 1 < gpc_count {
            let a = usize::from(gpc_map[j]);
            let b = usize::from(gpc_map[j + 1]);
            if u8::from(gpc_tpc_counts[b]) > u8::from(gpc_tpc_counts[a]) {
                gpc_map.swap(j, j + 1);
                sorted = false;
            }
            j += 1;
        }
    }
    let tpc_max_i = tpc_max as i32;
    let mut mul_factor = gpc_count as i32 * tpc_max_i;
    mul_factor = if mul_factor & 1 != 0 { 2 } else { 1 };
    let comm_denom = gpc_count as i32 * tpc_max_i * mul_factor;
    let mut init_frac = [0i32; 32];
    let mut run_err = [0i32; 32];
    let mut j = 0usize;
    while j < gpc_count {
        let g = usize::from(gpc_map[j]);
        let frac = i32::from(gpc_tpc_counts[g]) * gpc_count as i32 * mul_factor;
        init_frac[j] = frac;
        run_err[j] = frac + (j as i32 * tpc_max_i * mul_factor - comm_denom / 2);
        j += 1;
    }
    let mut tile = [0u8; 32];
    let mut filled = 0u32;
    while filled < tpc_total && filled < 32 {
        let mut k = 0usize;
        while k < gpc_count && filled < tpc_total && filled < 32 {
            if run_err[k] * 2 >= comm_denom {
                tile[filled as usize] = gpc_map[k];
                filled += 1;
                run_err[k] += init_frac[k] - comm_denom;
            } else {
                run_err[k] += init_frac[k];
            }
            k += 1;
        }
    }
    let mut rop_data = [0u32; 6];
    i = 0;
    while i < 32 {
        rop_data[i / 6] |= u32::from(tile[i] & 0x7) << ((i % 6) * 5);
        i += 1;
    }
    let mut ntpcv = (tpc_total & 0xff) as u8;
    let mut shift = 0u32;
    while ntpcv != 0 && (ntpcv & 0x10) == 0 {
        ntpcv <<= 1;
        shift += 1;
    }
    let mut data2 = [0u32; 2];
    if ntpcv != 0 {
        let n = u32::from(ntpcv);
        data2[0] = (n << 16) | (shift << 21) | ((((1u32 << 5) % n) << 24) & 0xffff_ffff);
        let mut q = 1u32;
        while q < 7 {
            data2[1] |= (((1u32 << (q + 5)) % n) << ((q - 1) * 5)) & 0xffff_ffff;
            q += 1;
        }
    }
    Some(RopMapping {
        row_word: (tpc_total << 8) | row_offset,
        data: rop_data,
        data2,
    })
}

/// Gen 381: reference-rate idle wait for the first GO_IDLE. Nouveau's
/// `gf100_gr_wait_idle` polls at ~ms intervals (`nvkm_msec`, 2 s) and only
/// looks at `0x40060c` bit 0 plus the FECS chsw bit; the 1 us hammering in
/// [`wait_gr_idle`] is a different timing profile (gen 329/330 already showed
/// that tight PGRAPH polling starves an in-flight switch). Poll at 0.5 ms for
/// 2.5 s and use the reference condition.
pub fn wait_gr_idle_sparse<I: Io>(io: &mut I) -> NvStatus {
    for _ in 0..5000 {
        let _ = io.read32(GR_STATUS);
        let enabled = (io.read32(PMC_ENABLE) & PMC_ENABLE_GR) != 0;
        if !enabled {
            return NvStatus::OK;
        }
        let gr_busy = io.read32(GR_ACTIVITY_PENDING) & 1 != 0;
        let chsw = io.read32(0x40_9808) & 0x0008_0000 != 0;
        if !gr_busy && !chsw {
            return NvStatus::OK;
        }
        io.delay_us(500);
    }
    TIMEOUT
}

/// Gen 322: complete the FECS `SIGNAL.BAR_0` request from the host.
///
/// `SIGNAL` (`0x409400`) bit 8 is documented as "BAR_0: when BAR has all bits
/// from `BAR_REQMASK[0] & BAR_REQMASK[1]` set" (`gf100_pgraph/ctxctl.xml`).
/// The FECS boot routine reads fuse `0x409604` (GP104: `0x08040004`, low five
/// bits `4`) and programs the mask to `(1 << 4) - 1 = 0xf`. The four GPCCS
/// instances normally answer a forwarded FECS command by writing their own
/// one-hot bit to `BAR_SET` (`0x409418 = 1 << gpc`). During this bring-up the
/// aggregate BAR is left incomplete (observed live: the FECS stays in the
/// `0x2521` BAR_0 spin after the `0x21` push and after the bind's `0x13`
/// forward), so every FECS `0x2521` wait needs the host to supply the bits.
/// `BAR_SET` accepts one one-hot write at a time; a multi-bit write (`0xf`)
/// is ignored, while the sequence `1, 2, 4, 8` completes the mask.
///
/// The mask registers read back zero from the host, so the writes below are
/// write-only by design; re-asserting them is harmless when the FECS boot
/// already programmed `0xf`.
pub fn fecs_bar_kick<I: Io>(io: &mut I) {
    io.write32(0x40_940c, 0x0000_000f); // BAR_REQMASK[0]
    io.write32(0x40_9410, 0x0000_000f); // BAR_REQMASK[1]
    for bit in [1u32, 2, 4, 8] {
        io.write32(0x40_9418, bit); // BAR_SET[0]
    }
}

/// True for the FECS `0x2521` BAR_0 wait loop (`0x2521..0x254a`). The branch
/// history PC alternates between `0x2537` and `0x2546` while the loop spins.
#[inline]
pub fn fecs_in_bar_wait(pc: u32) -> bool {
    (0x2521..=0x254a).contains(&pc)
}

/// `gf100_gr_fecs_ctrl_ctxsw` (nouveau `gr/gf100.c`): `0x409804 =
/// 0xffffffff`, `0x409800 = 0`, then `0x409500 = 0xffffffff` and the
/// method into `0x409504`; the ucode overwrites `0x409804` with `1`
/// (done) or `2` (error). Method `0x04` is `gf100_gr_fecs_halt_pipeline`
/// (the only quiesce the reference runs *before* its PGRAPH block reset),
/// `0x38` is stop-ctxsw and `0x39` start-ctxsw.
///
/// Gen 609: the method handler drives the same `0x2521..0x254a` BAR_0
/// wait every FECS command does, and each proxy is preceded by the
/// handler's own `I[0x10500] = 0` BAR clear, so a single kick can be
/// erased. Re-assert `fecs_bar_kick` while the branch-history PC is
/// inside the loop, exactly like `fecs_bind_gp104`/`fecs_save_gp104`.
pub fn fecs_ctrl_ctxsw<I: Io>(io: &mut I, mthd: u32) -> NvStatus {
    io.write32(FECS_MAILBOX1, 0xffff_ffff);
    io.write32(FECS_MAILBOX0, 0);
    io.write32(FECS_METHOD_DATA, 0xffff_ffff);
    io.write32(FECS_METHOD_PUSH, mthd);
    for i in 0..MAX_POLLS {
        let st = io.read32(FECS_MAILBOX1);
        if st == 0x0000_0001 {
            return NvStatus::OK;
        }
        if st == 0x0000_0002 {
            return GENERIC;
        }
        if (i & 0x3f) == 0 && fecs_in_bar_wait(io.read32(FECS_TRACEPC)) {
            fecs_bar_kick(io);
        }
        io.delay_us(1);
    }
    TIMEOUT
}

/// `inst_block_word_vidmem(inst_block_phys)`, polls `0x409800` for `0x10` (ok) or `0x21` (fail).
///
/// Gen 322: the bind handler forwards a GPCCS command, then waits in `0x2521`
/// for the aggregate BAR_0. The kick is applied only once the branch history
/// shows the FECS actually inside that wait, so a fast reference bind is not
/// disturbed and the earliest kick cannot be erased by the handler's own
/// `I[0x10500] = 0` BAR clear.
pub fn fecs_bind_gp104<I: Io>(io: &mut I, inst_block_phys: u64) -> NvStatus {
    let inst_word = inst_block_word_vidmem(inst_block_phys);
    io.write32(FECS_MAILBOX0_CLEAR, 0x30);
    io.write32(FECS_METHOD_DATA, inst_word);
    io.write32(FECS_METHOD_PUSH, FECS_METHOD_BIND);
    // Gen 370: re-kick for the whole poll. The bind path has a single
    // `0x2521` wait today, but the branch-history PC can still read inside
    // the loop from the previous wait, so a one-shot kick can fire before
    // the handler's own `I[0x10500] = 0` BAR clear and be erased.
    for i in 0..MAX_POLLS {
        let mb0 = io.read32(FECS_MAILBOX0);
        if mb0 == 0x10 {
            return NvStatus::OK;
        }
        if mb0 == 0x21 {
            return GENERIC;
        }
        if (i & 0x3ff) == 0 && fecs_in_bar_wait(io.read32(0x40_914c)) {
            fecs_bar_kick(io);
        }
        io.delay_us(1);
    }
    TIMEOUT
}

/// clears `0x409840 = 0x03`, submits FECS method with `inst_block_word_vidmem(inst_block_phys)`,
/// polls `0x409800` for `0x01` (ok) or `0x02` (fail).
pub fn fecs_save_gp104<I: Io>(io: &mut I, inst_block_phys: u64, method: u32) -> NvStatus {
    let inst_word = inst_block_word_vidmem(inst_block_phys);
    io.write32(FECS_MAILBOX0_CLEAR, 0x03);
    io.write32(FECS_METHOD_DATA, inst_word);
    io.write32(FECS_METHOD_PUSH, method);
    // Gen 369/370: the golden-save handler (`0x5457` -> `0x4c82` ->
    // `0x410c`) drives the FECS `0x2521..0x254a` BAR_0 wait, but the method
    // performs *several* of them (`0x42b0`, `0x4405`, `0x4442`), each
    // preceded by the `0x6dc` proxy that writes `I[0x10500] = 0` (BAR
    // clear). Gen 369 kicked once, at `i = 0`: the branch-history PC still
    // read inside `0x2521` from the bind's wait, the kick was erased by the
    // handler's next BAR clear, and the save timed out (`0x65`,
    // `0x801b = 2`, BHPC `0x2537`, SIGNAL `0x202`). Gen 370 re-kicks every
    // ~1 ms for the whole poll while the BHPC is inside the loop.
    // Live gen 369 proof that the kick itself works: a fresh method-`0x21`
    // push parks the FECS at `0x2537` with SIGNAL `0x202`, and
    // `fecs_bar_kick` (`0x40940c/0x409410 = 0xf` + one-hot `0x409418 =
    // 1,2,4,8`) sets SIGNAL to `0x302` and returns the FECS to `0x58b6`.
    let mut kicks = 0u32;
    for i in 0..MAX_POLLS {
        let mb0 = io.read32(FECS_MAILBOX0);
        if mb0 == 0x01 {
            io.note(0x4643_801c, kicks);
            if kicks > 0 {
                io.note(0x4643_801b, 1);
            }
            return NvStatus::OK;
        }
        if mb0 == 0x02 {
            io.note(0x4643_801c, kicks);
            return GENERIC;
        }
        if (i & 0x3ff) == 0 && fecs_in_bar_wait(io.read32(0x40_914c)) {
            fecs_bar_kick(io);
            kicks = kicks.saturating_add(1);
        }
        io.delay_us(1);
    }
    io.note(0x4643_801c, kicks);
    if kicks > 0 {
        io.note(0x4643_801b, 2);
    }
    TIMEOUT
}

pub fn fecs_golden_save_gp104<I: Io>(io: &mut I, inst_block_phys: u64) -> NvStatus {
    fecs_save_gp104(io, inst_block_phys, FECS_METHOD_GOLDEN_SAVE)
}

/// save/unload (method `0x01`), then clears bit 31 of `0x409b00` (`GR_CUR_CTX`).
pub fn fecs_unload_ctx_gp104<I: Io>(io: &mut I, inst_block_phys: u64) -> NvStatus {
    let st = fecs_bind_gp104(io, inst_block_phys);
    let st = if st == NvStatus::OK {
        fecs_save_gp104(io, inst_block_phys, FECS_METHOD_SAVE)
    } else {
        st
    };
    // The current-context valid bit is host state, not a FECS method result:
    // clear it even when the teardown methods time out, or the next context
    // switch sees a context that is no longer bound.
    let cur = io.read32(GR_CUR_CTX);
    io.write32(GR_CUR_CTX, cur & 0x7fff_ffff);
    st
}

/// programs global circular buffers (`PAGEPOOL`, `BUNDLE_CB`, `ATTRIBUTE_CB`) and
/// per-PPC CB sizes directly into PGRAPH registers before `sw_bundle_init`.
/// gen 372 GP104 overrides: `0x405830 = 0x320` (attrib_nr),
/// `0x4064c8 = 0x01800900` (0x180 state limit, 0x900 token limit) and the
/// GP104 attrib-CB base/size pair `0x419b00/0x419b04`
/// (`gp100_grctx_generate_attrib_cb`). The Volta pair `0x419e00/0x419e04`
/// is kept for the GV100 path.
pub fn program_global_ctx_buffers_gp104<I: Io>(
    io: &mut I,
    regions: &GoldenRegions<'_>,
    cb: &GlobalCtxBuffers,
) {
    if cb.bundle_cb_va == 0 || cb.pagepool_va == 0 || cb.attrib_cb_va == 0 {
        return;
    }
    let pagepool_base = (cb.pagepool_va >> 8) as u32;
    let bundle_base = (cb.bundle_cb_va >> 8) as u32;
    let bundle_sz_word = 0x8000_0000 | (cb.bundle_cb_size >> 8);
    let attrib_base = (cb.attrib_cb_va >> 12) as u32;
    let attrib_sz_word = 0x8000_0000 | (cb.attrib_cb_size >> 7);

    io.write32(SCC_RM_PAGEPOOL_BASE, pagepool_base);
    io.write32(SCC_RM_PAGEPOOL, 0x8007_d800);
    io.write32(GPCS_GCC_RM_PAGEPOOL_BASE, pagepool_base);
    io.write32(GPCS_GCC_RM_PAGEPOOL, 0);
    io.write32(SCC_RM_BUNDLE_CB_BASE, bundle_base);
    io.write32(SCC_RM_BUNDLE_CB_SIZE, bundle_sz_word);
    io.write32(GPCS_SWDX_RM_BUNDLE_CB_BASE, bundle_base);
    io.write32(GPCS_SWDX_RM_BUNDLE_CB_SIZE, bundle_sz_word);
    io.write32(0x40_64c8, 0x0180_0900);
    io.write32(0x41_8810, 0x8000_0000 | attrib_base);
    io.write32(0x41_9848, 0x1000_0000 | attrib_base);
    io.write32(0x41_9c2c, 0x1000_0000 | attrib_base);
    // Gen 372: GP104 attrib-CB base/size pair (`gp100_grctx_generate_attrib_cb`).
    io.write32(0x41_9b00, attrib_base);
    io.write32(0x41_9b04, attrib_sz_word);
    io.write32(GPCS_ATTRIB_CB_BASE, attrib_base);
    io.write32(GPCS_ATTRIB_CB_SIZE, attrib_sz_word);
    io.write32(0x40_5830, 0x320);
    io.write32(0x40_585c, 0x800);
    io.write32(0x40_64c4, 0x0200_ffff);

    // Gen 378: GP104 `gp102_grctx_generate_attrib` direct values. The
    // pre-378 block carried GV100 constants (o+0xc0 = 0x2730, o+0xf0 =
    // 0xd80, bo base 0x1e000 = 0xc00*40, fixed 2/3 TPCs per PPC). The
    // installed GP104 geometry (live: 4 GPCs, TPCs 5/5/4/5 = 19, PPC TPC
    // masks 0x09/0x12/0x04 per GPC) gives ppc_tpc_max = 2, gs =
    // 0xba8*2 = 0x1750, bs = 0x320*2 = 0x640 and bo = 0xc00*19 =
    // 0xe400. `write_golden_ctx_header` already builds the per-channel
    // MMIO patch list with exactly these formulas; the golden template
    // itself must match it, not the GV100 values. Per-PPC presence comes
    // from the live PPC TPC mask (`GPC + 0xc30 + ppc*4`), as in nouveau's
    // `gr->ppc_mask`/`ppc_tpc_nr`.
    let gpc_count = usize::from(regions.gpc_count).min(6);
    let mut tpc_total = 0u32;
    for &tpc_cnt_u8 in regions.gpc_tpc_counts.iter().take(gpc_count) {
        tpc_total += u32::from(tpc_cnt_u8);
    }
    let mut ppc_tpc_max = 1u32;
    for gpc in 0..gpc_count {
        let gpc_base = GPC_UNICAST_BASE + (gpc as u32) * GPC_STRIDE;
        for ppc in 0..3u32 {
            let raw = io.read32(gpc_base + 0xc30 + ppc * 4);
            if raw & 0xffff_0000 == 0xbadf_0000 {
                continue;
            }
            ppc_tpc_max = ppc_tpc_max.max((raw & 0x1f).count_ones());
        }
    }
    let gs = GP104_GFXP_NR * ppc_tpc_max;
    let bs = GP104_ATTRIB_NR * ppc_tpc_max;
    let mut beta_off = GP104_ALPHA_NR_MAX * tpc_total;
    let mut alpha_off = 0u32;
    let mut first_note = true;
    for gpc in 0..gpc_count {
        let gpc_base = GPC_UNICAST_BASE + (gpc as u32) * GPC_STRIDE;
        for ppc in 0..3u32 {
            let mask = io.read32(gpc_base + 0xc30 + ppc * 4) & 0x1f;
            if mask == 0 {
                continue;
            }
            let n = mask.count_ones();
            let ppc_base = gpc_base + PPC_IN_GPC_BASE + ppc * PPC_STRIDE;
            io.write32(ppc_base + 0xc0, gs);
            io.write32(gpc_base + 0xc44 + ppc * 4, bs);
            io.write32(ppc_base + 0xf4, beta_off);
            io.write32(ppc_base + 0xf0, bs);
            io.write32(ppc_base + 0xe4, GP104_ALPHA_NR * n);
            io.write32(ppc_base + 0xf8, alpha_off);
            io.write32(0x41_8ea0 + (gpc as u32 * 3 + ppc) * 4, bs);
            if first_note {
                let read_ppc_c0 = io.read32(ppc_base + 0xc0);
                let read_ppc_f0 = io.read32(ppc_base + 0xf0);
                let read_gpc_c44 = io.read32(gpc_base + 0xc44 + ppc * 4);
                io.note(0x4643_8043, read_ppc_c0);
                io.note(0x4643_8044, read_ppc_f0);
                io.note(0x4643_8045, read_gpc_c44);
                first_note = false;
            }
            beta_off += gs;
            alpha_off += GP104_ALPHA_NR_MAX * n;
        }
    }
    io.write32(0x41_81e4, 0x100);
    io.write32(0x41_befc, 0x100);
    let v = io.read32(0x41_980c);
    io.write32(0x41_980c, v | 0x10);
    let v = io.read32(0x41_be08);
    io.write32(0x41_be08, v | 0x4);
}

pub fn program_cwd_floorsweep_gp104<I: Io>(io: &mut I, regions: &GoldenRegions<'_>) {
    if regions.gpc_count == 0 {
        return;
    }
    let gpc_count = usize::from(regions.gpc_count).min(32);

    // Gen 351: the original walks the chip's geometry records in fuse order;
    // TPC0, then every GPC's TPC1, ...), so a record's flat id is its
    // position in that walk. The forward map byte is `(gpc << 4) | tpc`; the
    // inverse map is word `gpc + (tpc >> 2) * gpc_count`, byte `tpc & 3`
    // (reference: word 0 = 0x120c0600 for GPC0/TPC0..3 with six GPCs).
    //
    // Gen 641: GP104 uses the gm107-class SM-ID triple (`TPC+0x698`,
    // offset `TPC+0x608` (which is PM_B_SIGSEL on GP104; live gen 640
    // showed `TPC+0x698 = 0` and `GPC+0xc10 = 0` in the client context).
    let max_tpc = regions
        .gpc_tpc_counts
        .iter()
        .take(gpc_count)
        .copied()
        .max()
        .unwrap_or(0);
    let mut sm_id = 0u32;
    let mut cwd_sm_words = [0u32; 16];
    let mut inv_sm_words = [0u32; 16];
    for tpc in 0..usize::from(max_tpc) {
        for gpc in 0..gpc_count {
            if tpc >= usize::from(regions.gpc_tpc_counts[gpc]) {
                continue;
            }
            let gpc_base = GPC_UNICAST_BASE + (gpc as u32) * GPC_STRIDE;
            let tpc_base = gpc_base + TPC_IN_GPC_BASE + (tpc as u32) * TPC_STRIDE;
            io.write32(tpc_base + 0x698, sm_id);
            io.write32(gpc_base + 0xc10 + (tpc as u32) * 4, sm_id & 0xff);
            io.write32(tpc_base + 0x088, sm_id);

            let word = (sm_id / 4) as usize;
            let lane = (sm_id % 4) * 8;
            if word < cwd_sm_words.len() {
                cwd_sm_words[word] |= (((gpc as u32) & 0xf) << 4 | ((tpc as u32) & 0xf)) << lane;
            }
            let inv_idx = gpc + (tpc >> 2) * gpc_count;
            if inv_idx < inv_sm_words.len() {
                inv_sm_words[inv_idx] |= (sm_id & 0xff) << ((tpc & 3) * 8);
            }
            sm_id += 1;
        }
    }

    for word_idx in 0..4usize {
        let base = word_idx * 8;
        let mut packed = 0u32;
        for lane in 0..8usize {
            let cnt = u32::from(regions.gpc_tpc_counts[base + lane] & 0xf);
            packed |= cnt << (lane * 4);
        }
        io.write32(CWD_GPC_TPC_ID_BASE + (word_idx as u32) * 4, packed);
        io.write32(PD_GPC_TPC_ID_BASE + (word_idx as u32) * 4, packed);
    }
    io.write32(
        CWD_FS,
        (u32::from(regions.tpc_count) << 8) | u32::from(regions.gpc_count),
    );

    // Gen 401: `gm200_grctx_generate_tpc_mask` (gp104's `.tpc_mask`
    // callback, called from `gf100_grctx_generate_floorsweep` right after
    // `gpc_tpc_nr`): the FE's context broadcast selects TPCs from
    // `0x4041c4`, one `func->tpc_nr`-wide group per GPC (GP104
    // `func->tpc_nr` = 5), each group `(1 << live_tpc_count) - 1`.
    // Nothing in the live path wrote it, so it read 0 at the gen 400
    // failure while the GPCs wedged from bundle entry 0x80 — the first
    // TPC-context method (`0xb1`).
    let mut tpc_mask = 0u32;
    for gpc in 0..gpc_count {
        let n = u32::from(regions.gpc_tpc_counts[gpc] & 0x1f);
        let group = if n == 0 { 0 } else { u32::MAX >> (32 - n) };
        let shift = gpc as u32 * 5;
        if shift < 32 {
            tpc_mask |= group << shift;
        }
    }
    io.write32(0x40_41c4, tpc_mask);
    io.note(0x4643_80d8, tpc_mask);

    let num_sm_words = if sm_id == 0 {
        0
    } else {
        (((sm_id - 1) >> 2) + 1).min(16) as usize
    };
    for (i, &w) in cwd_sm_words.iter().enumerate().take(num_sm_words) {
        io.write32(CWD_SM_ID_BASE + (i as u32) * 4, w);
    }
    // Two words per GPC cover the eight TPC slots `(tpc >> 2) * gpc_count`.
    for (i, &w) in inv_sm_words.iter().enumerate().take(2 * gpc_count) {
        io.write32(CWD_GPC_TPC_SM_ID_BASE + (i as u32) * 4, w);
    }
    // Gen 639: the two remaining `gf100_grctx_generate_floorsweep`
    // callbacks for GP104 (`gp104_grctx.rop_mapping =
    // gf117_grctx_generate_rop_mapping` and `.dist_skip_table =
    // gm200_grctx_generate_dist_skip_table`). The kernel's `sw_ctx` pack
    // leaves static defaults here (reference `.842585/.843045/.843131/
    // .843498` writes `4064d0 = 0`, `418bb8/41bfd0/4078bc = 0x103`), and
    // the reference golden create overwrites them with topology-derived
    // values at `.844432-.844500`. Without the dynamic pass the golden
    // context carries a 1-TPC / empty-skip map on a 4-GPC 19-TPC chip.
    if let Some(rop) = compute_rop_mapping(&regions.gpc_tpc_counts[..gpc_count]) {
        let row_word = rop.row_word;
        io.write32(0x41_8bb8, row_word);
        io.write32(0x41_bfd0, row_word | rop.data2[0]);
        io.write32(0x41_bfe4, rop.data2[1]);
        io.write32(0x40_78bc, row_word);
        let mut i = 0usize;
        while i < 6 {
            io.write32(0x41_8b08 + (i as u32) * 4, rop.data[i]);
            io.write32(0x41_bf00 + (i as u32) * 4, rop.data[i]);
            io.write32(0x40_780c + (i as u32) * 4, rop.data[i]);
            i += 1;
        }

        // `gm200_grctx_generate_dist_skip_table`: excess TPCs above the
        // smallest PPC TPC count are skipped in the PD distribution map.
        // Read the live per-PPC TPC masks (GP104 has 3 PPCs per GPC).
        let mut ppc_masks = [[0u8; 3]; 32];
        let mut ppc_tpc_min = 0u8;
        let mut g = 0usize;
        while g < gpc_count && g < 32 {
            let gpc_base = GPC_UNICAST_BASE + (g as u32) * GPC_STRIDE;
            let mut ppc = 0usize;
            while ppc < 3 {
                let raw = io.read32(gpc_base + 0xc30 + (ppc as u32) * 4);
                let m = (raw & 0xff) as u8;
                ppc_masks[g][ppc] = m;
                if m != 0 {
                    let n = m.count_ones() as u8;
                    if ppc_tpc_min == 0 || n < ppc_tpc_min {
                        ppc_tpc_min = n;
                    }
                }
                ppc += 1;
            }
            g += 1;
        }
        let mut skip_bytes = [0u8; 32];
        let mut g = 0usize;
        while g < gpc_count && g < 32 {
            let mut ppc = 0usize;
            while ppc < 3 {
                let mask = ppc_masks[g][ppc];
                if mask != 0 {
                    let mut kept = mask;
                    let mut n = mask.count_ones() as u8;
                    while n > ppc_tpc_min {
                        kept &= kept.wrapping_sub(1);
                        n -= 1;
                    }
                    skip_bytes[g] |= kept ^ mask;
                }
                ppc += 1;
            }
            g += 1;
        }
        let mut skip_data = [0u32; 8];
        let mut w = 0usize;
        while w < 8 {
            let b = w * 4;
            skip_data[w] = u32::from_le_bytes([
                skip_bytes[b],
                skip_bytes[b + 1],
                skip_bytes[b + 2],
                skip_bytes[b + 3],
            ]);
            io.write32(0x40_64d0 + (w as u32) * 4, skip_data[w]);
            w += 1;
        }
        io.note(0x4643_80d9, skip_data[0]);
    }
    // `gm200_grctx_generate_r406500` (GP104 `.r406500`): runs right after
    // the dist-skip table in the floorsweep.
    io.write32(0x40_6500, 0);
}

/// page directory. The PDB word is `(pdb >> 12) << 4`, the upper 40:40+ bits
/// land in `0x100cec`, and the trigger is `0x8000_0005` (all-VA + sysmembar).
/// Hardware sets bit 15 of `0x100c80` when the invalidation retires
pub fn gmmu_invalidate_pdb<I: Io>(io: &mut I, pdb: u64) {
    io.write32(MMU_INVALIDATE_PDB, ((pdb >> 12) as u32) << 4);
    io.write32(MMU_INVALIDATE_UPPER, ((pdb >> 40) & 0xf_ffff) as u32);
    io.write32(MMU_INVALIDATE_TRIGGER, 0x8000_0005);
    for _ in 0..MAX_POLLS {
        if (io.read32(MMU_INVALIDATE_STATUS) & 0x0000_8000) != 0 {
            return;
        }
        io.delay_us(1);
    }
}

fn replay_bundle_list_gp104<I: Io>(io: &mut I, list: &[u8], progress: &mut u32) -> NvStatus {
    let mut last_data = 0u32;
    let mut first = true;
    // `0xe100` GO_IDLE entries; after a GO_IDLE it calls the idle helper,
    // shows `R 40060c = 0` right after the entry, but the reference code does
    // not abort when it is set). Gen 384 skipped the GO_IDLEs and later
    // hit the post-config idle wait, whose result the reference discards; gen
    // 386 restores that wait as non-fatal (see `replay_init_lists_gp104`).
    let mut go_idle_written = 0u32;
    let mut go_idle_timeouts = 0u32;
    let mut last_go_idle_ok = 0u32;
    let mut entries_written = 0u32;
    for (idx, chunk) in list.as_chunks::<8>().0.iter().enumerate() {
        *progress = idx as u32;
        let addr = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        let data = u32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]);
        entries_written += 1;
        if first || data != last_data {
            io.write32(FE_BUNDLE_DATA, data);
            last_data = data;
            first = false;
        }
        io.write32(FE_BUNDLE_ADDR, addr);
        // Keep the gen 350/381 entry samples (0x805c/0x8056..0x805b).
        let activity = io.read32(GR_ACTIVITY_PENDING);
        let fifo = io.read32(FIFO_ENGINE_STATUS);
        match idx {
            0 => {
                let gpc_busy = io.read32(0x40_0604);
                let gpccs_pc = io.read32(GPCCS_TRACEPC);
                io.note(0x4643_7f6e, activity);
                io.note(0x4643_7f6f, fifo);
                io.note(0x4643_805c, gpc_busy);
                io.note(0x4643_805d, gpccs_pc);
            }
            1 => {
                let gpc_busy = io.read32(0x40_0604);
                let gpccs_pc = io.read32(GPCCS_TRACEPC);
                io.note(0x4643_8056, activity);
                io.note(0x4643_8057, gpc_busy);
                io.note(0x4643_8058, gpccs_pc);
            }
            4 => {
                let gpc_busy = io.read32(0x40_0604);
                let gpccs_pc = io.read32(GPCCS_TRACEPC);
                io.note(0x4643_8059, activity);
                io.note(0x4643_805a, gpc_busy);
                io.note(0x4643_805b, gpccs_pc);
            }
            16 => {
                io.note(0x4643_7f39, activity);
                io.note(0x4643_7f3a, fifo);
            }
            _ => {}
        }
        // 0/1/4 and `0x400604 = 0x0f` after the list, but not where the
        // transition happens. Sample the busy/FE/status state over the first
        // 24 entries (the first arm + GO_IDLE window) and sparsely after.
        // `0x8080` packs idx | gpc_busy << 16 | fe << 31.
        if idx < 24 || idx % 64 == 0 || idx == 959 {
            let gpc_busy = io.read32(0x40_0604) & 0xf;
            let activity = io.read32(GR_ACTIVITY_PENDING) & 1;
            let bundle_status = io.read32(GR_STATUS);
            let ctxctl_status = io.read32(0x40_9c00);
            let fifo_status = io.read32(FIFO_ENGINE_STATUS);
            io.note(
                0x4643_8080,
                (idx as u32 & 0xffff) | (gpc_busy << 16) | (activity << 31),
            );
            io.note(0x4643_8081, bundle_status);
            io.note(0x4643_8082, ctxctl_status);
            io.note(0x4643_8086, fifo_status);
        }
        if (addr as i16) == -0x1f00 {
            go_idle_written += 1;
            // Gen 388: snapshot both sides of the GO_IDLE drain. `0x8083`
            // packs idx | pre_gpc << 16 | post_gpc << 20 | pre_fe << 24 |
            // post_fe << 25 | ok << 26.
            let pre_gpc = io.read32(0x40_0604) & 0xf;
            let pre_fe = io.read32(GR_ACTIVITY_PENDING) & 1;
            let st = wait_gr_idle_sparse(io);
            let post_gpc = io.read32(0x40_0604) & 0xf;
            let post_fe = io.read32(GR_ACTIVITY_PENDING) & 1;
            last_go_idle_ok = u32::from(st == NvStatus::OK);
            if st != NvStatus::OK {
                go_idle_timeouts += 1;
            }
            io.note(
                0x4643_8083,
                (idx as u32 & 0xffff)
                    | (pre_gpc << 16)
                    | (post_gpc << 20)
                    | (pre_fe << 24)
                    | (post_fe << 25)
                    | (last_go_idle_ok << 26),
            );
            if st != NvStatus::OK {
                // Gen 388: who is still running after a failed drain. The
                // FECS BHPC and GPCCS BHPC tell whether either daemon was
                // asked to service the GO_IDLE.
                let fecs_pc = io.read32(0x40_914c);
                let gpccs_pc = io.read32(0x41_a14c);
                io.note(0x4643_8084, fecs_pc);
                io.note(0x4643_8085, gpccs_pc);
                // Gen 399: distinguish an illegal-method/class trap on the
                // first icmd from a pure FE/GPC context handshake stall.
                // `0x400100` = PGRAPH INTR, `0x400704`/`0x400708` = trapped
                // method/data, `0x400504` = dispatch FIFO status (bit 0
                // EMPTY), `0x409c00` = HUB ctxctl, `0x400604` = GPC status.
                let pgraph_intr = io.read32(0x40_0100);
                let trapped_addr = io.read32(0x40_0704);
                let trapped_data = io.read32(0x40_0708);
                let dispatch_fifo = io.read32(PGRAPH_FIFO_STATUS);
                let hub_ctxctl = io.read32(0x40_9c00);
                let gpc_status = io.read32(0x40_0604);
                io.note(0x4643_808a, pgraph_intr);
                io.note(0x4643_808b, trapped_addr);
                io.note(0x4643_808c, trapped_data);
                io.note(0x4643_808d, dispatch_fifo);
                io.note(0x4643_808e, hub_ctxctl);
                io.note(0x4643_808f, gpc_status);
            }
        }
        // The reference `gf100_gr_icmd` always polls 0x400700 bit 2 after the
        // entry, GO_IDLE included.
        let st = wait_fe_bundle_ready(io);
        if st != NvStatus::OK {
            return st;
        }
    }
    io.note(0x4643_806c, go_idle_written);
    io.note(0x4643_806d, go_idle_timeouts);
    io.note(0x4643_806e, entries_written);
    let final_activity = io.read32(GR_ACTIVITY_PENDING);
    let final_gpc_busy = io.read32(0x40_0604);
    let final_fifo = io.read32(FIFO_ENGINE_STATUS);
    io.note(0x4643_806f, final_activity);
    io.note(0x4643_8070, final_gpc_busy);
    io.note(0x4643_8071, final_fifo);
    io.note(0x4643_8072, last_go_idle_ok);
    NvStatus::OK
}

/// for every `sw_veid_bundle_init` entry with `(addr as i16) != -0x1f00`,
/// broadcasts `addr | ((veid & 0x3f) << 20)` across all 64 GV100 VEIDs;
/// for `(addr as i16) == -0x1f00` (`0xe100`), writes `addr` once and waits for GR idle.
fn replay_veid_bundle_list_gp104<I: Io>(io: &mut I, list: &[u8], progress: &mut u32) -> NvStatus {
    let mut last_data = 0u32;
    let mut first = true;
    for (idx, chunk) in list.as_chunks::<8>().0.iter().enumerate() {
        *progress = idx as u32;
        let addr = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        let data = u32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]);
        if first || data != last_data {
            io.write32(FE_BUNDLE_DATA, data);
            last_data = data;
            first = false;
        }
        if (addr as i16) == -0x1f00 {
            io.write32(FE_BUNDLE_ADDR, addr);
            // Gen 385: the reference ignores a GO_IDLE idle-wait timeout and
            // keeps replaying; the bundle-ready poll that `gf100_gr_icmd`
            // always performs is the real gate.
            let _ = wait_gr_idle_sparse(io);
            let st = wait_fe_bundle_ready(io);
            if st != NvStatus::OK {
                return st;
            }
        } else {
            for veid in 0..GV100_MAX_SUBCTX {
                io.write32(FE_BUNDLE_ADDR, addr | ((veid & 0x3f) << 20));
                let st = wait_fe_bundle_ready(io);
                if st != NvStatus::OK {
                    return st;
                }
            }
        }
    }
    NvStatus::OK
}

/// `sw_veid_bundle_init`, and `sw_method_init` onto the bound Graphics context.
pub fn replay_init_lists_gp104<I: Io>(
    io: &mut I,
    regions: &GoldenRegions<'_>,
    global_cbs: &GlobalCtxBuffers,
    pdb: u64,
    substep: &mut u32,
    progress: &mut u32,
) -> NvStatus {
    // Gen 400: record `0x400500` at the top of the replay (before the
    // `sw_ctx_load` MMIO pack and the global-CB/CWD writes) so the probe can
    // tell whether the pre-create force actually holds for the whole pack.
    let replay_fifo_ctl = io.read32(PGRAPH_FIFO_CONTROL);
    io.note(0x4643_80fb, replay_fifo_ctl);

    // Gen 329: the reference invalidates the scratch PDB right after the FECS
    // `R 100c80 0x208001; W 100cb8 0x7fffa20; W 100cec 0; W 100cbc
    // 0x80000005; R 100c80 0x208001`). Without it the FECS context switch
    // never retires and `0x40060c` bit 0 stays set forever (gen 328:
    // substep 1, `0x409b00 = 0x801fc73f`).
    if pdb != 0 {
        gmmu_invalidate_pdb(io, pdb);
    }

    // Gen 379: PMC 0x260 is a GF100-only `nvkm_mc_unk260` register. GP104's
    // `gp100_mc` has no `.unk260` callback and the read returns the
    // `0xbad00200` sentinel; gen 378's write had no effect on the wedge.
    // Keep the read as a diagnostic and do not write it. Sample the pack
    // entry state: `0x8041`/`0x8049` = `0x40060c`/`0x2640`, `0x8048` =
    // `0x409b00`, `0x804a`/`0x804b` = `0x400700`/`0x400604`.
    let pmc_unk260_off = io.read32(PMC_UNK260);
    let pack_entry_activity = io.read32(GR_ACTIVITY_PENDING);
    let pack_entry_cur_ctx = io.read32(GR_CUR_CTX);
    let pack_entry_fifo = io.read32(FIFO_ENGINE_STATUS);
    let pack_entry_status = io.read32(GR_STATUS);
    let pack_entry_gpc_busy = io.read32(0x40_0604);
    io.note(0x4643_8040, pmc_unk260_off);
    io.note(0x4643_8041, pack_entry_activity);
    io.note(0x4643_8048, pack_entry_cur_ctx);
    io.note(0x4643_8049, pack_entry_fifo);
    io.note(0x4643_804a, pack_entry_status);
    io.note(0x4643_804b, pack_entry_gpc_busy);
    // Gen 387: the GPCCS PM arm (`0x41acfc`, aliases GPC0+0xcfc) and the
    // daemon PC at pack entry. With the `0x13e8` patch the arm must read 0
    // and the PC must be in the 0x33xx main loop, not parked at
    // 0x0eb6-0x0ec1 in the `0xe97` wait.
    let pack_entry_gpccs_arm = io.read32(0x41_acfc);
    let pack_entry_gpccs_pc = io.read32(0x41_a14c);
    io.note(0x4643_8079, pack_entry_gpccs_arm);
    io.note(0x4643_807a, pack_entry_gpccs_pc);

    // Gen 381: the reference resets the FE bundle engine at the very start of
    // `0x400204 = 0`, `0x400208 = 0`, `0x400208 = 0`. Gens 349-380 set
    // only `0x400208 = 0x80000000` immediately before the bundle, so a
    // stale bundle data/config register from the pre-save could survive
    // into the create's first entry. Reproduce the reference reset here.
    io.write32(FE_BUNDLE_DATA, 0);
    io.write32(FE_BUNDLE_CONFIG, 0);
    io.write32(FE_BUNDLE_CONFIG, 0);

    // Gen 346: restore the pre-pack idle wait and make it succeed. The reference
    // `0x40060c` read (0) -> MMIO pack (217533.836866..842214), so the wait
    // belongs here; gen 345 proved the pack itself does not clear the
    // FECS-boot-armed latch (its post-pack substep-2 wait timed out). The real
    // difference was the CCSR enable trigger: the bench wrote bit 8 (`0x100`),
    // so the channels it bound were never ENABLED (gen 340/341 read back
    // `0x7f83 = 0x12000000`). The reference writes bit 10 (`0x400`) and reads back
    // `0x11000001` (reference 217504.748597 / 217534.116164), so fixing the trigger
    // lets the post-FECS-boot republish actually start the channels and leave
    // the FE idle for this wait.
    *substep = 1;
    let st = wait_gr_idle(io);
    if st != NvStatus::OK {
        return st;
    }

    // sw_ctx_load (netlist region 5): 12-byte (addr, index, value) triples.
    for chunk in regions.sw_ctx_load.as_chunks::<12>().0 {
        let addr = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        let value = u32::from_le_bytes([chunk[8], chunk[9], chunk[10], chunk[11]]);
        io.write32(addr, value);
    }

    // reads back 0x33e (written by its sw_ctx pack) and writes 0x3e, i.e.
    // CLEARS bits 8:9. Gen 352: that register is GV100-only. The installed
    // GP104 `sw_ctx.bin` (gp102 symlink) has no `0x419bd8` record, and a raw
    // read returns the unallocated-PIO pattern `0xbadf5040`; gen 351 then
    // through an accessor object (`index 0x3d8`), not a hardcoded address.
    // Only apply the read-modify-write when the read is real.
    let r = io.read32(0x41_9bd8);
    let written = if r & 0xffff_0000 == 0xbadf_0000 {
        r
    } else {
        let w = r & 0xffff_f8ff;
        io.write32(0x41_9bd8, w);
        w
    };
    io.note(0x4643_7f3d, r);
    io.note(0x4643_7f3f, written);

    // Gen 350: activity/FIFO right after the `sw_ctx` pack, before its idle
    // wait, so a busy FE can be attributed to the pack rather than the
    // upcoming bundle list.
    let activity = io.read32(GR_ACTIVITY_PENDING);
    let fifo = io.read32(FIFO_ENGINE_STATUS);
    io.note(0x4643_7f6b, activity);
    io.note(0x4643_7f6c, fifo);

    *substep = 2;
    let st = wait_gr_idle(io);
    if st != NvStatus::OK {
        return st;
    }

    // Save & clear 0x404154.
    let saved_404154 = io.read32(FE_CTXSW_HALT_REG);
    let _ = io.read32(FE_CTXSW_HALT_REG);
    io.write32(FE_CTXSW_HALT_REG, 0);

    program_global_ctx_buffers_gp104(io, regions, global_cbs);
    // Gen 372: prove the GP104 direct values landed (expect
    // `0x01800900`, `0x320`, `0x80013058`).
    let read_4064c8 = io.read32(0x40_64c8);
    let read_405830 = io.read32(0x40_5830);
    let read_419b04 = io.read32(0x41_9b04);
    io.note(0x4643_800d, read_4064c8);
    io.note(0x4643_800e, read_405830);
    io.note(0x4643_800f, read_419b04);

    program_cwd_floorsweep_gp104(io, regions);

    *substep = 3;
    let st = wait_gr_idle(io);
    if st != NvStatus::OK {
        return st;
    }

    // Gen 382: this is GV100-only. `gp104_grctx` has no `.r400088`
    // callback, and the GP104 `sw_nonctx.bin` itself writes
    // `0x400088 = 0xfe17bfe7` (bits 18:17 set). Gen 381 sampled the
    // GV100-style clear result (`0x8054 = 0xfe11bfe7`) and the first
    // GO_IDLE still never drained with the GPCs idle, so the reference
    // GP104's forced clock bits are the remaining bundle-path
    // difference.
    if false {
        let clk = io.read32(GR_CLK_GATE_CTRL);
        io.write32(GR_CLK_GATE_CTRL, clk & 0xfff9_ffff);
    }

    // Gen 381: sample the live context's global-CB/SCC view at pack entry.
    // If these do not hold the gen 371 patch values, the bind did not apply
    // the MMIO list (or applied it to a different context) and the GPCs
    // cannot consume the bundle. Notes `0x804e..0x8055`.
    // Gen 382: `0x8054` now proves the GP104 path left `0x400088` at the
    // `sw_nonctx` value (`0xfe17bfe7`, bits 18:17 set); the GV100 path
    // still clears them (`0xfe01bfe7`).
    let cb_bundle_base = io.read32(0x40_8004);
    let cb_bundle_size = io.read32(0x40_8008);
    let cb_pagepool_base = io.read32(0x40_800c);
    let cb_pagepool = io.read32(0x40_8010);
    let cb_attrib_base = io.read32(0x41_9b00);
    let cb_attrib_size = io.read32(0x41_9b04);
    let cb_clk = io.read32(GR_CLK_GATE_CTRL);
    let cb_scc = io.read32(PGRAPH_SCC_RAM_INIT);
    io.note(0x4643_804e, cb_bundle_base);
    io.note(0x4643_804f, cb_bundle_size);
    io.note(0x4643_8050, cb_pagepool_base);
    io.note(0x4643_8051, cb_pagepool);
    io.note(0x4643_8052, cb_attrib_base);
    io.note(0x4643_8053, cb_attrib_size);
    io.note(0x4643_8054, cb_clk);
    io.note(0x4643_8055, cb_scc);

    // Gen 399: the PGRAPH command FIFO is the path the FE uses to dispatch
    // commands (GO_IDLE included) to the GPCs: `0x400500` bit 0 `PULL`
    // enables executing commands arriving via `DISPATCH_CMD`, bit 16 is
    // normally set. The reference leaves `0x10001` there for the whole golden
    // create, while the gen 398 failed state read 0 with the dispatch FIFO
    // already empty (the GO_IDLE had been consumed; re-enabling afterwards
    // did not drain the engine). Force the reference value at pack entry if
    // PULL is clear so a disabled FIFO cannot gate the GO_IDLE, and record
    // the entry state plus the FECS host-interrupt enable (the reference
    // re-arms `0x409c24 = 0xe0002` after its FECS boot). Notes `0x8087` =
    // `0x400500`, `0x8088` = `0x400504`, `0x8089` = `0x409c24`,
    // `0x8090` = forced-PULL count.
    let fifo_ctl_before = io.read32(PGRAPH_FIFO_CONTROL);
    let fifo_status = io.read32(PGRAPH_FIFO_STATUS);
    let fecs_intr_enable = io.read32(0x40_9c24);
    let mut fifo_pull_forced = 0u32;
    if fifo_ctl_before & 1 == 0 {
        io.write32(PGRAPH_FIFO_CONTROL, 0x0001_0001);
        fifo_pull_forced = 1;
    }
    io.note(0x4643_8087, fifo_ctl_before);
    io.note(0x4643_8088, fifo_status);
    io.note(0x4643_8089, fecs_intr_enable);
    io.note(0x4643_8090, fifo_pull_forced);

    // Enable bundle broadcast and replay sw_bundle_init + sw_veid_bundle_init.
    io.write32(FE_BUNDLE_CONFIG, 0x8000_0000);
    let activity = io.read32(GR_ACTIVITY_PENDING);
    io.note(0x4643_7f6d, activity);
    *substep = 4;
    let st = replay_bundle_list_gp104(io, regions.sw_bundle_init, progress);
    if st != NvStatus::OK {
        io.write32(FE_BUNDLE_CONFIG, 0);
        if false {
            let clk = io.read32(GR_CLK_GATE_CTRL);
            io.write32(GR_CLK_GATE_CTRL, clk | 0x6_0000);
        }
        io.write32(FE_CTXSW_HALT_REG, saved_404154);
        return st;
    }
    *substep = 5;
    let st = replay_veid_bundle_list_gp104(io, regions.sw_veid_bundle_init, progress);
    io.write32(FE_BUNDLE_CONFIG, 0);
    if st != NvStatus::OK {
        if false {
            let clk = io.read32(GR_CLK_GATE_CTRL);
            io.write32(GR_CLK_GATE_CTRL, clk | 0x6_0000);
        }
        io.write32(FE_CTXSW_HALT_REG, saved_404154);
        return st;
    }

    // 0x64611f — a full idle wait whose result is discarded; only after
    // that does it call slot +0x1248 (r400088) and restore `0x404154`
    // (0x64613c), then enter the method loop at 0x646158. A second
    // both drains (`R 003080/002640/409b00/000200` then `R 40060c`) on
    // either side of `W 400208 = 0`. Gen 385 removed the first wait based
    // on a partial read of this tail; that was wrong. Gen 386 restores
    // it, and mirrors the reference by ignoring both results: the FECS
    // re-establishes the engine state.
    *substep = 6;
    let post_cfg_wait = wait_gr_idle_sparse(io);
    let post_cfg_gpc_busy = io.read32(0x40_0604);
    let post_cfg_status = io.read32(GR_STATUS);
    io.note(0x4643_8076, u32::from(post_cfg_wait == NvStatus::OK));
    io.note(0x4643_8077, post_cfg_gpc_busy);
    io.note(0x4643_8078, post_cfg_status);

    if false {
        let clk = io.read32(GR_CLK_GATE_CTRL);
        io.write32(GR_CLK_GATE_CTRL, clk | 0x6_0000);
    }
    io.write32(FE_CTXSW_HALT_REG, saved_404154);
    // sw_method_init (netlist region 7): 8-byte (addr, data) pairs.
    *substep = 7;
    let mut last_data = 0u32;
    let mut first = true;
    for chunk in regions.sw_method_init.as_chunks::<8>().0 {
        let addr = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        let data = u32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]);
        if method_class_kind(addr as u16) == 4 {
            continue;
        }
        if first || data != last_data {
            io.write32(FE_METHOD_DATA, data);
            last_data = data;
            first = false;
        }
        io.write32(FE_METHOD_ADDR, addr | 0x8000_0000);
    }

    // Gen 379: no PMC 0x260 restore; the register is not implemented on
    // GP104 (see the pack-entry comment above).

    let r = io.read32(0x41_8800);
    io.write32(0x41_8800, r | 0x20_0000);
    let r = io.read32(0x41_be10);
    io.write32(0x41_be10, r | 0x80_0000);
    let r = io.read32(0x40_8804);
    io.write32(0x40_8804, r | 0x400_0000);

    // Gen 484: GP104 `gp104_grctx.r419a3c` -> `gm200_grctx_generate_r419a3c`,
    // called by the reference right after `sw_method_init` (`nmask(0x419a3c,
    // 0x14, 0)`). The GP102 netlist template carries `0x8000181e`; the reference
    // golden image must read `0x8000180a` (TPCS bits 2/4 clear).
    // Gen 485 notes the immediate readback (`0x4643_80fc`): the live engine
    // does take `0x8000180a`, but the saved image and the per-client FECS
    // golden save keep the template word, so the image itself is patched in
    // `activate`/`gr_object_alloc`.
    let r = io.read32(0x41_9a3c);
    io.write32(0x41_9a3c, r & !0x14);
    let tpcs_after = io.read32(0x41_9a3c);
    io.note(0x4643_80fc, tpcs_after);

    // straight into the epilogue, so its result is discarded. Log it and
    // continue to step 5 (`fecs_golden_save_gp104`), which is what actually
    // re-establishes the engine state for the golden image.
    let final_activity = io.read32(GR_ACTIVITY_PENDING);
    let final_gpc_busy = io.read32(0x40_0604);
    io.note(0x4643_8073, final_activity);
    io.note(0x4643_8074, final_gpc_busy);
    let st = wait_gr_idle(io);
    io.note(0x4643_8075, u32::from(st == NvStatus::OK));
    NvStatus::OK
}

/// Diagnostic outcome of [`create_golden_diag_gp104`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gp104GoldenOutcome {
    pub status: NvStatus,
    /// Step where execution stopped (or `7` on full completion):
    /// `1` = pre-idle, `2` = ctxsw_reset, `3` = fecs_bind_gp104, `4` = replay_init_lists_gp104,
    /// `5` = fecs_golden_save_gp104, `6` = fecs_unload_ctx_gp104, `7` = post-idle / done.
    pub step: u32,
    /// Gen 328: within step 4, which wait/replay stopped:
    /// `1` = pre-idle, `2` = after `sw_ctx_load`, `3` = after global CBs/CWD,
    /// `4` = `sw_bundle_init`, `5` = `sw_veid_bundle_init`,
    /// `6` = idle wait after `0x400208 = 0`, `7` = `sw_method_init` pass and
    /// the final idle wait (both reference idle results are non-fatal).
    pub substep: u32,
    /// Entry index reached in the failing bundle/VEID list.
    pub progress: u32,
    pub fecs_mailbox0: u32,
    pub gr_status: u32,
    /// Gen 328: register snapshot taken at the failure point, so the live
    /// probe can tell a stuck engine from a cleared one after the fact.
    pub activity: u32,
    pub cur_ctx: u32,
    pub bundle_config: u32,
    pub halt: u32,
    /// Gen 329: `0x100c80` at the failure point; bit 15 set means the last
    /// golden PDB invalidate retired.
    pub mmu_status: u32,
    /// Gen 330: `0x40060c` after the reference post-bind settle window.
    pub settle_activity: u32,
    /// Gen 330: `0x2640` (PFIFO engine status) after the settle window.
    pub settle_fifo: u32,
    /// Gen 332: cold-start context-switch outcome. 0 = `0x40060c` bit 0 was
    /// already clear at the 5 ms settle, 1 = the retry bind retired it,
    /// 2 = still busy after the retry bind plus a 200 ms wait, 3 = the
    /// retry bind failed.
    pub idle_delay_ms: u32,
    pub idle_fecs_pc: u32,
    pub idle_gpccs_pc: u32,
    /// Gen 333: register state at function entry, before the pre-idle wait,
    /// so the probe can tell whether the cold failure starts from a stale
    /// current context (`0x409b00`) or a FIFO already switching (`0x2640`,
    /// `0x40060c`) before the golden code touches anything.
    pub pre_ctx: u32,
    pub pre_fifo: u32,
    pub pre_activity: u32,
    pub pre_runlist: u32,
}

/// Take the failure-point snapshot used by [`Gp104GoldenOutcome`].
fn golden_finish_gp104<I: Io>(
    io: &mut I,
    status: NvStatus,
    step: u32,
    substep: u32,
    progress: u32,
) -> Gp104GoldenOutcome {
    Gp104GoldenOutcome {
        status,
        step,
        substep,
        progress,
        fecs_mailbox0: io.read32(FECS_MAILBOX0),
        gr_status: io.read32(GR_STATUS),
        activity: io.read32(GR_ACTIVITY_PENDING),
        cur_ctx: io.read32(GR_CUR_CTX),
        bundle_config: io.read32(FE_BUNDLE_CONFIG),
        halt: io.read32(FE_CTXSW_HALT_REG),
        mmu_status: io.read32(MMU_INVALIDATE_STATUS),
        settle_activity: 0,
        settle_fifo: 0,
        idle_delay_ms: 0,
        idle_fecs_pc: 0,
        idle_gpccs_pc: 0,
        pre_ctx: 0,
        pre_fifo: 0,
        pre_activity: 0,
        pre_runlist: 0,
    }
}

/// Complete GV100 golden context creation sequence with per-step diagnostics.
pub fn create_golden_diag_gp104<I: Io>(
    io: &mut I,
    inst_block_phys: u64,
    pdb: u64,
    regions: &GoldenRegions<'_>,
    global_cbs: &GlobalCtxBuffers,
) -> Gp104GoldenOutcome {
    // Gen 333: the state the golden code inherits. If the FIFO was already
    // switching a stale runlist channel before the first bind, `0x2640`
    // bit 31 is set here and the golden bind's switch cannot retire behind
    // it (live gen 332: `0x2640 = 0x8a980080`, next.id 0xa98, while the
    // runlist memory held uninitialized VRAM).
    let pre_ctx = io.read32(GR_CUR_CTX);
    let pre_fifo = io.read32(FIFO_ENGINE_STATUS);
    let pre_activity = io.read32(GR_ACTIVITY_PENDING);
    let pre_runlist = io.read32(FIFO_RUNLIST_BASE);
    // Gen 379/380: the reference enters the golden create with no GR context.
    // instance at .836866/.836869, and only then reads `0x807fdb90` at
    // .842162; the 5.2 ms settle (.836902 -> .842109) retires that load
    // before the pack starts at .8422. The reference also flushes PFIFO GR
    // (`0x70000 = 1`) at .836732. Our `schedule_golden_bench` pre-save
    // leaves the context bound; gen 380 therefore runs the reference's FECS
    // unload teardown (`bind` + method 1) in `create_golden_from_files`
    // before this call, so `0x409b00` already has bit 31 clear here and
    // the GPCs are empty. This clear is now a defensive no-op for callers
    // that did not run the unload (e.g. the activation path); the flush is
    // still the reference's pre-create step.
    let unload_ctx = pre_ctx & 0x7fff_ffff;
    io.write32(GR_CUR_CTX, unload_ctx);
    io.write32(NV_PFIFO_FLUSH, 1);
    let mut flush_clear = 0u32;
    for _ in 0..MAX_POLLS {
        if io.read32(NV_PFIFO_FLUSH) == 0 {
            flush_clear = 1;
            break;
        }
        io.delay_us(1);
    }
    let unloaded_ctx = io.read32(GR_CUR_CTX);
    io.note(0x4643_8046, unloaded_ctx);
    io.note(0x4643_8047, flush_clear);
    let mut substep = 0u32;
    let mut progress = 0u32;
    let st = wait_gr_idle(io);
    if st != NvStatus::OK {
        return golden_finish_gp104(io, st, 1, 0, 0);
    }
    let st = ctxsw_reset(io);
    if st != NvStatus::OK {
        return golden_finish_gp104(io, st, 2, 0, 0);
    }
    // Gen 378: GP104 `gf100_grctx_generate` initializes SCC RAM right
    // after the ctxsw reset and before the instance bind / pack
    // (`nvkm_wr32(device, 0x40802c, 1)`, "Init SCC RAM"). The installed
    // GP104 `sw_ctx.bin` has no 0x40802c record and no earlier generation
    // wrote it, so the FE's first cached-method write has always run
    // against uninitialized SCC RAM (gens 322-377 all time out on that
    // first write with all GPCs reporting busy).
    io.write32(PGRAPH_SCC_RAM_INIT, 1);
    let scc_ram_init = io.read32(PGRAPH_SCC_RAM_INIT);
    io.note(0x4643_803f, scc_ram_init);
    let st = fecs_bind_gp104(io, inst_block_phys);
    if st != NvStatus::OK {
        return golden_finish_gp104(io, st, 3, 0, 0);
    }
    // Gen 330: the reference leaves a ~5.2 ms host-only window between the bind
    // no MMIO in between). The FECS context switch retires during it; the
    // next read of `0x40060c` is already 0. Polling the GR/FIFO registers
    // immediately starves that switch (gen 329 live: the bit only cleared
    // after the driver stopped polling, with the golden context still
    // current). Reproduce the settle window with no register accesses.
    io.delay_us(5_000);
    let settle_activity = io.read32(GR_ACTIVITY_PENDING);
    let settle_fifo = io.read32(FIFO_ENGINE_STATUS);
    // Gen 358: the FECS boot/bind leaves its host interrupt asserted
    // (`0x409c18 = 1`, `0x409c20 = 0` live). The reference ISR decodes the
    // method-error block and W1C-acks it. Ack before the pack so a stale
    // error interrupt cannot hold the falcon's attention during the
    // first context switch.
    let fecs_intr = io.read32(FECS_INTR_STATUS);
    if fecs_intr != 0 {
        let err_class = io.read32(FECS_ERR_CLASS);
        let err_code = io.read32(FECS_ERR_CODE);
        let err_addr = io.read32(FECS_ERR_ADDR);
        let err_data = io.read32(FECS_ERR_DATA);
        io.note(0x4643_7fb8, fecs_intr);
        io.note(0x4643_7fb9, err_class);
        io.note(0x4643_7fba, err_code);
        io.note(0x4643_7fbb, err_addr);
        io.note(0x4643_7fbc, err_data);
        io.write32(FECS_INTR_ACK, fecs_intr);
        let after_ack = io.read32(FECS_INTR_STATUS);
        io.note(0x4643_7fbd, after_ack);
    }
    // Gen 331 measured the cold start: `0x40060c` bit 0 stayed set through
    // an 8 s sparse-sampling window even though both falcons were back in
    // their idle loops (`0x58b6` FECS, `0x33xx` GPCCS). The failure snapshot
    // shows `0x409b00` already holds the bound instance (bit 31 set), so the
    // FE committed the instance but never retired the switch.
    //
    // Gen 330 live probes proved that re-pushing the same bind on this card
    // ACKs (mailbox `0x10`) and leaves `0x40060c` at 0 immediately, and that
    // a warm bind after a full `ctxsw_reset` does the same. Gen 332 therefore
    // retries the bind once when the cold switch has not retired after the
    // reference's 5.2 ms window, then waits a bounded 200 ms without further
    // binds. `idle_delay_ms` records the outcome: 0 = idle at the settle,
    // 1 = cleared after the retry bind, 2 = still busy after the retry,
    // 3 = the retry bind itself failed.
    let mut idle_delay_ms = 0u32;
    let mut idle_fecs_pc = io.read32(FECS_TRACEPC);
    let mut idle_gpccs_pc = io.read32(GPCCS_TRACEPC);
    if settle_activity & 1 != 0 {
        idle_delay_ms = 2;
        if fecs_bind_gp104(io, inst_block_phys) != NvStatus::OK {
            idle_delay_ms = 3;
        } else {
            for _ in 0..MAX_POLLS {
                if io.read32(GR_ACTIVITY_PENDING) & 1 == 0 {
                    idle_delay_ms = 1;
                    break;
                }
                io.delay_us(1);
            }
        }
        idle_fecs_pc = io.read32(FECS_TRACEPC);
        idle_gpccs_pc = io.read32(GPCCS_TRACEPC);
    }
    let st = replay_init_lists_gp104(io, regions, global_cbs, pdb, &mut substep, &mut progress);
    let mut out = if st != NvStatus::OK {
        golden_finish_gp104(io, st, 4, substep, progress)
    } else {
        let st = fecs_golden_save_gp104(io, inst_block_phys);
        if st != NvStatus::OK {
            golden_finish_gp104(io, st, 5, 0, 0)
        } else {
            // bit 31. The golden image was saved by step 5 already; on this
            // GP104 the teardown's second bind does not complete even though
            // the bind/save protocol itself works. Keep the saved image and
            // finish instead of discarding an otherwise complete golden
            // context.
            let _unload = fecs_unload_ctx_gp104(io, inst_block_phys);
            // The FECS teardown can leave the engine busy on this GP104; the
            // golden image itself has been written by step 5, so the idle wait
            // must not discard it. The first channel context switch
            // re-establishes the engine state from that image.
            let _ = wait_gr_idle(io);
            golden_finish_gp104(io, NvStatus::OK, 7, 0, 0)
        }
    };
    out.settle_activity = settle_activity;
    out.settle_fifo = settle_fifo;
    out.idle_delay_ms = idle_delay_ms;
    out.idle_fecs_pc = idle_fecs_pc;
    out.idle_gpccs_pc = idle_gpccs_pc;
    out.pre_ctx = pre_ctx;
    out.pre_fifo = pre_fifo;
    out.pre_activity = pre_activity;
    out.pre_runlist = pre_runlist;
    out
}

#[cfg(test)]
mod tests {
    // RC for one client's fault must not reset GR while another client's context is
    // the one resident on FECS.
    #[test]
    fn rc_resets_gr_only_for_the_faulting_or_no_resident_context() {
        let faulting = |inst: u64| inst == 0x7_fdb9_0000 || inst == 0x7_fdb9_1000;
        // A context of the faulting TSG is resident (valid): reset as before.
        assert!(super::rc_may_reset_gr(
            super::inst_block_word_vidmem(0x7_fdb9_0000),
            faulting
        ));
        assert!(super::rc_may_reset_gr(
            super::inst_block_word_vidmem(0x7_fdb9_1000),
            faulting
        ));
        // No valid resident context (stuck mid-switch): reset as before.
        assert!(super::rc_may_reset_gr(0x007f_db80, faulting));
        // Another client's context is resident: no reset.
        assert!(!super::rc_may_reset_gr(
            super::inst_block_word_vidmem(0x7_fdb8_0000),
            faulting
        ));
        // The target bits 29:28 are not part of the pointer.
        assert!(super::rc_may_reset_gr(
            super::inst_block_word(0x7_fdb9_0000, Aperture::SystemCoherent),
            faulting
        ));

        // Multi-client shared GR0 (`allow_sole_gr0_reset = false`):
        // resets ONLY when GR is physically stuck AND FECS_CURRENT_CTX is valid and
        // matches the faulting TSG (never on empty, unrelated, idle, or PRI-fault words).
        let fault_word = super::inst_block_word_vidmem(0x7_fdb9_0000);
        let other_word = super::inst_block_word_vidmem(0x7_fdb8_0000);
        assert!(super::rc_may_reset_shared_gr(
            false, fault_word, true, faulting
        ));
        assert!(!super::rc_may_reset_shared_gr(
            false, fault_word, false, faulting
        ));
        assert!(!super::rc_may_reset_shared_gr(
            false, other_word, true, faulting
        ));
        assert!(!super::rc_may_reset_shared_gr(
            false,
            0x007f_db80,
            true,
            faulting
        ));
        assert!(!super::rc_may_reset_shared_gr(
            false,
            u32::MAX,
            true,
            faulting
        ));
        assert!(!super::rc_may_reset_shared_gr(
            false,
            0xbadf_5040,
            true,
            faulting
        ));
        // Sole occupant (`allow_sole_gr0_reset = true`) keeps empty-ctx + stuck reset,
        // still refusing another client's resident context or PRI faults.
        assert!(super::rc_may_reset_shared_gr(
            true,
            0x007f_db80,
            true,
            faulting
        ));
        assert!(!super::rc_may_reset_shared_gr(
            true,
            0x007f_db80,
            false,
            faulting
        ));
        assert!(!super::rc_may_reset_shared_gr(
            true, other_word, true, faulting
        ));
        assert!(!super::rc_may_reset_shared_gr(
            true,
            0xbadf_5040,
            true,
            faulting
        ));
    }

    use super::*;
    extern crate std;
    use std::vec::Vec;

    struct FakeGr {
        writes: Vec<(u32, u32)>,
        last_fecs_method: u32,
        fail_save: bool,
    }

    impl FakeGr {
        fn new() -> Self {
            Self {
                writes: Vec::new(),
                last_fecs_method: 0,
                fail_save: false,
            }
        }
    }

    impl Io for FakeGr {
        fn read32(&mut self, offset: u32) -> u32 {
            match offset {
                GR_STATUS => 0,
                GR_CUR_CTX => 0x807f_db90,
                PMC_ENABLE => PMC_ENABLE_GR,
                GR_ACTIVITY_PENDING => 0,
                FE_CTXSW_USER_STATE => 0,
                FE_CTXSW_HALT_REG => 0x1800,
                GR_CLK_GATE_CTRL => 0xfe07_bfe7,
                FECS_MAILBOX0 => match self.last_fecs_method {
                    FECS_METHOD_BIND => 0x10,
                    FECS_METHOD_GOLDEN_SAVE | FECS_METHOD_SAVE => {
                        if self.fail_save {
                            0x02
                        } else {
                            0x01
                        }
                    }
                    _ => 0,
                },
                _ => 0,
            }
        }
        fn write32(&mut self, offset: u32, value: u32) {
            self.writes.push((offset, value));
            if offset == FECS_METHOD_PUSH {
                self.last_fecs_method = value;
            }
        }
        fn delay_us(&mut self, _microseconds: u32) {}
    }

    #[test]
    fn inst_block_word_matches_gv100_transcript() {
        // Observed [T]: instance block 0x7_fdb9_0000 -> 0x807f_db90.
        assert_eq!(inst_block_word_vidmem(0x7_fdb9_0000), 0x807f_db90);
    }

    #[test]
    fn inst_block_word_encodes_aperture_target() {
        let phys = 0x7_fdb9_0000;
        assert_eq!(inst_block_word(phys, Aperture::Video), 0x807f_db90);
        assert_eq!(inst_block_word(phys, Aperture::SystemCoherent), 0xa07f_db90);
        assert_eq!(
            inst_block_word(phys, Aperture::SystemNoncoherent),
            0xb07f_db90
        );
        // 40-bit sysmem address: bits above 39 are outside the 28-bit page field.
        assert_eq!(
            inst_block_word(0xff_ffff_f000, Aperture::SystemNoncoherent),
            0xbfff_ffff
        );
        assert_eq!(
            inst_block_word(0x100_0000_0000, Aperture::Video),
            0x8000_0000
        );
    }

    struct MailboxGr {
        writes: Vec<(u32, u32)>,
        reply: u32,
    }

    impl Io for MailboxGr {
        fn read32(&mut self, offset: u32) -> u32 {
            if offset == FECS_MAILBOX0 {
                self.reply
            } else {
                0
            }
        }
        fn write32(&mut self, offset: u32, value: u32) {
            self.writes.push((offset, value));
        }
        fn delay_us(&mut self, _us: u32) {}
    }

    fn mailbox_gr(reply: u32) -> MailboxGr {
        MailboxGr {
            writes: Vec::new(),
            reply,
        }
    }

    #[test]
    fn fecs_bind_and_save_with_aperture_emit_target_bits() {
        let mut gr = mailbox_gr(0x10);
        let st = fecs_bind_with_aperture(&mut gr, 0x8000_0000, Aperture::SystemNoncoherent);
        assert_eq!(st, NvStatus::OK);
        assert_eq!(
            gr.writes,
            [
                (FECS_MAILBOX0_CLEAR, 0x30),
                (FECS_METHOD_DATA, 0xb008_0000),
                (FECS_METHOD_PUSH, FECS_METHOD_BIND),
            ]
        );
        let mut gr = mailbox_gr(0x01);
        let st = fecs_save_with_aperture(
            &mut gr,
            0x8000_0000,
            Aperture::SystemCoherent,
            FECS_METHOD_GOLDEN_SAVE,
        );
        assert_eq!(st, NvStatus::OK);
        assert_eq!(
            gr.writes,
            [
                (FECS_MAILBOX0_CLEAR, 0x03),
                (FECS_METHOD_DATA, 0xa008_0000),
                (FECS_METHOD_PUSH, FECS_METHOD_GOLDEN_SAVE),
            ]
        );
    }

    #[test]
    fn fecs_bind_and_save_video_delegates_are_unchanged() {
        let phys = 0x7_fdb9_0000;
        let mut a = mailbox_gr(0x10);
        let mut b = mailbox_gr(0x10);
        assert_eq!(fecs_bind(&mut a, phys), NvStatus::OK);
        assert_eq!(
            fecs_bind_with_aperture(&mut b, phys, Aperture::Video),
            NvStatus::OK
        );
        assert_eq!(a.writes, b.writes);
        assert!(a.writes.contains(&(FECS_METHOD_DATA, 0x807f_db90)));

        let mut a = mailbox_gr(0x02);
        let mut b = mailbox_gr(0x02);
        assert_eq!(fecs_save(&mut a, phys, FECS_METHOD_SAVE), GENERIC);
        assert_eq!(
            fecs_save_with_aperture(&mut b, phys, Aperture::Video, FECS_METHOD_SAVE),
            GENERIC
        );
        assert_eq!(a.writes, b.writes);
        assert_eq!(fecs_bind(&mut mailbox_gr(0x21), phys), GENERIC);
    }

    #[test]
    fn method_class_kind_matches_nv041172rm() {
        assert_eq!(method_class_kind(0xc397), 0); // Volta 3D
        assert_eq!(method_class_kind(0x902d), 1); // 2D
        assert_eq!(method_class_kind(0xa140), 2); // I2M
        assert_eq!(method_class_kind(0xc3c0), 3); // Volta Compute
        assert_eq!(method_class_kind(0x1234), 4); // Unknown
    }

    #[test]
    fn create_golden_emits_exact_fecs_and_list_sequence() {
        let mut ctx_load = [0u8; 12];
        ctx_load[0..4].copy_from_slice(&0x40_5000u32.to_le_bytes());
        ctx_load[8..12].copy_from_slice(&0xdead_beefu32.to_le_bytes());

        let mut bundle = [0u8; 16];
        bundle[0..4].copy_from_slice(&0x0001_0004u32.to_le_bytes());
        bundle[4..8].copy_from_slice(&0x1111_2222u32.to_le_bytes());
        bundle[8..12].copy_from_slice(&0x0001_0008u32.to_le_bytes());
        bundle[12..16].copy_from_slice(&0x1111_2222u32.to_le_bytes()); // same data -> deduped

        let mut methods = [0u8; 16];
        methods[0..4].copy_from_slice(&0x0001_c3c0u32.to_le_bytes());
        methods[4..8].copy_from_slice(&0x5555_6666u32.to_le_bytes());
        methods[8..12].copy_from_slice(&0x0001_1234u32.to_le_bytes()); // unknown class -> skipped
        methods[12..16].copy_from_slice(&0x7777_8888u32.to_le_bytes());

        let mut veid_bundle = [0u8; 16];
        veid_bundle[0..4].copy_from_slice(&0x0001_000cu32.to_le_bytes()); // normal -> 64 VEIDs
        veid_bundle[4..8].copy_from_slice(&0x3333_4444u32.to_le_bytes());
        veid_bundle[8..12].copy_from_slice(&0x0001_e100u32.to_le_bytes()); // 0xe100 -> once + wait_idle
        veid_bundle[12..16].copy_from_slice(&0x0200_0001u32.to_le_bytes());

        let mut gpc_tpc_counts = [0u8; 32];
        gpc_tpc_counts[..6].copy_from_slice(&[7, 7, 7, 6, 7, 6]);
        let regions = GoldenRegions {
            sw_bundle_init: &bundle,
            sw_ctx_load: &ctx_load,
            sw_method_init: &methods,
            sw_veid_bundle_init: &veid_bundle,
            gpc_tpc_counts,
            gpc_count: 6,
            tpc_count: 40,
        };
        let global_cbs = GlobalCtxBuffers {
            bundle_cb_va: 0x1_0000_6000,
            bundle_cb_size: 0x3000,
            pagepool_va: 0x1_0020_0000,
            attrib_cb_va: 0x1_0100_0000,
            attrib_cb_size: 0x98_2c00,
        };
        let mut gr = FakeGr::new();
        let out = create_golden_diag(&mut gr, 0x7_fdb9_0000, &regions, &global_cbs);
        assert_eq!(out.status, NvStatus::OK);
        assert_eq!(out.step, 7);

        // Verify global circular buffers (_nv033774rm + _nv031689rm).
        assert!(gr.writes.contains(&(SCC_RM_BUNDLE_CB_BASE, 0x0100_0060)));
        assert!(gr.writes.contains(&(SCC_RM_BUNDLE_CB_SIZE, 0x8000_0030)));
        assert!(gr.writes.contains(&(SCC_RM_PAGEPOOL_BASE, 0x0100_2000)));
        assert!(gr.writes.contains(&(SCC_RM_PAGEPOOL, 0x8007_d800)));
        assert!(gr.writes.contains(&(GPCS_ATTRIB_CB_BASE, 0x0010_1000)));
        assert!(gr.writes.contains(&(GPCS_ATTRIB_CB_SIZE, 0x8001_3058)));
        assert!(gr.writes.contains(&(0x50_30c0, 0x2730)));
        assert!(gr.writes.contains(&(0x50_30f4, 0x1_e000)));

        // Verify FECS bind uses 0x409840 = 0x30 and 0x807fdb90.
        assert!(gr.writes.contains(&(FECS_MAILBOX0_CLEAR, 0x30)));
        assert!(gr.writes.contains(&(FECS_METHOD_DATA, 0x807f_db90)));
        assert!(gr.writes.contains(&(FECS_METHOD_PUSH, FECS_METHOD_BIND)));
        // Verify sw_ctx_load write.
        assert!(gr.writes.contains(&(0x40_5000, 0xdead_beef)));
        // Verify CWD floorsweep + SM ID tables (_nv033195rm + _nv033409rm + _nv033310rm).
        assert!(gr.writes.contains(&(CWD_GPC_TPC_ID_BASE, 0x0067_6777)));
        assert!(gr.writes.contains(&(CWD_FS, (40 << 8) | 6)));
        assert!(gr.writes.contains(&(CWD_SM_ID_BASE, 0x0302_0100)));
        assert!(gr.writes.contains(&(CWD_GPC_TPC_SM_ID_BASE, 0x0302_0100)));
        // Verify sw_veid_bundle_init broadcasts 64 VEIDs for non-0xe100 + 1 write for 0xe100.
        let veid_writes = gr
            .writes
            .iter()
            .filter(|&&(a, v)| a == FE_BUNDLE_ADDR && (v & 0xffff) == 0x000c)
            .count();
        assert_eq!(veid_writes, 64);
        assert!(gr
            .writes
            .contains(&(FE_BUNDLE_ADDR, 0x0001_000c | (63 << 20))));
        assert!(gr.writes.contains(&(FE_BUNDLE_ADDR, 0x0001_e100)));
        // Verify bundle data written once for sw_bundle_init (deduped) + twice for sw_veid_bundle_init.
        let bundle_data_writes = gr
            .writes
            .iter()
            .filter(|&&(a, _)| a == FE_BUNDLE_DATA)
            .count();
        assert_eq!(bundle_data_writes, 3);
        assert!(gr.writes.contains(&(FE_BUNDLE_ADDR, 0x0001_0004)));
        assert!(gr.writes.contains(&(FE_BUNDLE_ADDR, 0x0001_0008)));
        // Verify valid method written with bit 31 set, unknown class skipped.
        assert!(gr.writes.contains(&(FE_METHOD_ADDR, 0x8001_c3c0)));
        assert!(!gr
            .writes
            .iter()
            .any(|&(a, v)| a == FE_METHOD_ADDR && (v & 0xffff) == 0x1234));
        // Verify 0x404154 restored to 0x1800.
        assert!(gr.writes.contains(&(FE_CTXSW_HALT_REG, 0x1800)));
        // Verify FECS golden save (0x09) and unload (_nv033702rm: 0x01 + GR_CUR_CTX bit 31 cleared).
        assert!(gr.writes.contains(&(FECS_MAILBOX0_CLEAR, 0x03)));
        assert!(gr
            .writes
            .contains(&(FECS_METHOD_PUSH, FECS_METHOD_GOLDEN_SAVE)));
        assert!(gr.writes.contains(&(FECS_METHOD_PUSH, FECS_METHOD_SAVE)));
        assert!(gr.writes.contains(&(GR_CUR_CTX, 0x007f_db90)));
    }

    #[test]
    fn fecs_golden_save_reports_failure() {
        let mut gr = FakeGr::new();
        gr.fail_save = true;
        let st = create_golden(&mut gr, 0x7_fdb9_0000, &GoldenRegions::default());
        assert_eq!(st, GENERIC);
    }

    #[test]
    fn gpu_lost_readbacks_bail_immediately_without_spinning() {
        struct DeadGpu {
            delays: u32,
        }
        impl Io for DeadGpu {
            fn read32(&mut self, _offset: u32) -> u32 {
                u32::MAX
            }
            fn write32(&mut self, _offset: u32, _value: u32) {}
            fn delay_us(&mut self, us: u32) {
                self.delays += us;
            }
        }
        let mut dead = DeadGpu { delays: 0 };
        assert_eq!(wait_gr_idle(&mut dead), TIMEOUT);
        assert_eq!(ctxsw_reset(&mut dead), TIMEOUT);
        assert_eq!(fecs_bind(&mut dead, 0x7_fdb9_0000), TIMEOUT);
        assert_eq!(fecs_golden_save(&mut dead, 0x7_fdb9_0000), TIMEOUT);
        assert_eq!(dead.delays, 0);

        // 0xbad0_xxxx PRI error readbacks must also fail with TIMEOUT rather than OK.
        struct PriErrorGpu;
        impl Io for PriErrorGpu {
            fn read32(&mut self, offset: u32) -> u32 {
                match offset {
                    GR_CUR_CTX => 0x8000_0001,
                    PMC_ENABLE => PMC_ENABLE_GR,
                    _ => 0xbad0_0000,
                }
            }
            fn write32(&mut self, _offset: u32, _value: u32) {}
            fn delay_us(&mut self, _us: u32) {}
        }
        let mut pri_err = PriErrorGpu;
        assert_eq!(wait_gr_idle(&mut pri_err), TIMEOUT);
        assert_eq!(ctxsw_reset(&mut pri_err), TIMEOUT);

        // When PMC_ENABLE_GR == 0 (GR held in reset), wait_gr_idle must return OK
        // without touching GR_STATUS / GR_CUR_CTX (which return 0xbadf_1100 on GM108).
        struct GrInResetGpu {
            pgraph_reads: u32,
        }
        impl Io for GrInResetGpu {
            fn read32(&mut self, offset: u32) -> u32 {
                if offset == PMC_ENABLE {
                    0
                } else {
                    self.pgraph_reads += 1;
                    0xbadf_1100
                }
            }
            fn write32(&mut self, _offset: u32, _value: u32) {}
            fn delay_us(&mut self, _us: u32) {}
        }
        let mut gr_reset = GrInResetGpu { pgraph_reads: 0 };
        assert_eq!(wait_gr_idle(&mut gr_reset), NvStatus::OK);
        assert_eq!(gr_reset.pgraph_reads, 0);

        // 0xbad0_xxxx PRI error on FECS_MAILBOX0 must bail immediately in fecs_bind and fecs_save.
        struct MailboxPriErr {
            delays: u32,
        }
        impl Io for MailboxPriErr {
            fn read32(&mut self, _offset: u32) -> u32 {
                0xbad0_0001
            }
            fn write32(&mut self, _offset: u32, _value: u32) {}
            fn delay_us(&mut self, us: u32) {
                self.delays += us;
            }
        }
        let mut mb_err = MailboxPriErr { delays: 0 };
        assert_eq!(fecs_bind(&mut mb_err, 0x7_fdb9_0000), TIMEOUT);
        assert_eq!(fecs_golden_save(&mut mb_err, 0x7_fdb9_0000), TIMEOUT);
        assert_eq!(mb_err.delays, 0);

        // Force-clock PRI error on GPCCS/BE after FECS/GPCCS was forced on must clear prior force-clock bits.
        struct PartialForceClkPriErr {
            fail_reg: u32,
            writes: Vec<(u32, u32)>,
        }
        impl Io for PartialForceClkPriErr {
            fn read32(&mut self, offset: u32) -> u32 {
                if offset == FE_CTXSW_USER_STATE {
                    0
                } else if offset == self.fail_reg {
                    0xbad0_0000
                } else {
                    0x0000_0001
                }
            }
            fn write32(&mut self, offset: u32, value: u32) {
                self.writes.push((offset, value));
            }
            fn delay_us(&mut self, _us: u32) {}
        }
        let mut gpccs_err = PartialForceClkPriErr {
            fail_reg: GPCCS_FORCE_CLK,
            writes: Vec::new(),
        };
        assert_eq!(ctxsw_reset(&mut gpccs_err), TIMEOUT);
        assert_eq!(
            gpccs_err
                .writes
                .iter()
                .rev()
                .find(|&&(r, _)| r == FECS_FORCE_CLK)
                .map(|&(_, v)| v & 0x10),
            Some(0)
        );
        let mut be_err = PartialForceClkPriErr {
            fail_reg: BE_FORCE_CLK,
            writes: Vec::new(),
        };
        assert_eq!(ctxsw_reset(&mut be_err), TIMEOUT);
        assert_eq!(
            be_err
                .writes
                .iter()
                .rev()
                .find(|&&(r, _)| r == GPCCS_FORCE_CLK)
                .map(|&(_, v)| v & 0x10),
            Some(0)
        );
        assert_eq!(
            be_err
                .writes
                .iter()
                .rev()
                .find(|&&(r, _)| r == FECS_FORCE_CLK)
                .map(|&(_, v)| v & 0x10),
            Some(0)
        );

        // Force-clock read returning 0xbad0_0000 after healthy halt poll must bail without writing.
        struct ForceClkPriErr {
            writes: Vec<(u32, u32)>,
        }
        impl Io for ForceClkPriErr {
            fn read32(&mut self, offset: u32) -> u32 {
                if offset == FE_CTXSW_USER_STATE {
                    0
                } else {
                    0xbad0_0000
                }
            }
            fn write32(&mut self, offset: u32, value: u32) {
                self.writes.push((offset, value));
            }
            fn delay_us(&mut self, _us: u32) {}
        }
        let mut fc_err = ForceClkPriErr { writes: Vec::new() };
        assert_eq!(ctxsw_reset(&mut fc_err), TIMEOUT);
        assert!(!fc_err.writes.iter().any(|&(r, _)| r == FECS_FORCE_CLK));
        assert_eq!(
            fc_err
                .writes
                .iter()
                .rev()
                .find(|&&(r, _)| r == FE_CTXSW_USER_STATE),
            Some(&(FE_CTXSW_USER_STATE, 0x10))
        );

        // Final FE_CTXSW_USER_STATE reset poll returning 0xbad0_0000 must return TIMEOUT, not OK.
        struct FinalPollPriErr {
            fe_reads: u32,
        }
        impl Io for FinalPollPriErr {
            fn read32(&mut self, offset: u32) -> u32 {
                if offset == FE_CTXSW_USER_STATE {
                    self.fe_reads += 1;
                    if self.fe_reads == 1 {
                        0
                    } else {
                        0xbad0_0000
                    }
                } else {
                    0
                }
            }
            fn write32(&mut self, _offset: u32, _value: u32) {}
            fn delay_us(&mut self, _us: u32) {}
        }
        let mut final_err = FinalPollPriErr { fe_reads: 0 };
        assert_eq!(ctxsw_reset(&mut final_err), TIMEOUT);

        // Initial halt-state poll returning 0xbad0_0000 after writing 0x12 must still issue 0x10 unhalt.
        struct HaltPollPriErr {
            writes: Vec<(u32, u32)>,
        }
        impl Io for HaltPollPriErr {
            fn read32(&mut self, _offset: u32) -> u32 {
                0xbad0_0000
            }
            fn write32(&mut self, offset: u32, value: u32) {
                self.writes.push((offset, value));
            }
            fn delay_us(&mut self, _us: u32) {}
        }
        let mut halt_err = HaltPollPriErr { writes: Vec::new() };
        assert_eq!(ctxsw_reset(&mut halt_err), TIMEOUT);
        assert_eq!(
            halt_err.writes.as_slice(),
            &[(FE_CTXSW_USER_STATE, 0x12), (FE_CTXSW_USER_STATE, 0x10)]
        );
    }

    #[test]
    fn create_golden_gm107_emits_exact_fecs_and_list_sequence() {
        let mut ctx_load = [0u8; 12];
        ctx_load[0..4].copy_from_slice(&0x40_5000u32.to_le_bytes());
        ctx_load[8..12].copy_from_slice(&0xdead_beefu32.to_le_bytes());

        let mut bundle = [0u8; 8];
        bundle[0..4].copy_from_slice(&0x0001_0004u32.to_le_bytes());
        bundle[4..8].copy_from_slice(&0x1111_2222u32.to_le_bytes());

        let mut methods = [0u8; 16];
        methods[0..4].copy_from_slice(&0x0001_b0c0u32.to_le_bytes());
        methods[4..8].copy_from_slice(&0x5555_6666u32.to_le_bytes());
        methods[8..12].copy_from_slice(&0x0001_1234u32.to_le_bytes());
        methods[12..16].copy_from_slice(&0x7777_8888u32.to_le_bytes());

        let mut gpc_tpc_counts = [0u8; 32];
        gpc_tpc_counts[0] = 4; // Desktop GTX 750: 1 GPC, 4 TPCs
        let regions = GoldenRegions {
            sw_bundle_init: &bundle,
            sw_ctx_load: &ctx_load,
            sw_method_init: &methods,
            sw_veid_bundle_init: &[],
            gpc_tpc_counts,
            gpc_count: 1,
            tpc_count: 4,
        };
        let global_cbs = GlobalCtxBuffers {
            bundle_cb_va: 0x1_0000_6000,
            bundle_cb_size: 0x3000,
            pagepool_va: 0x1_0020_0000,
            attrib_cb_va: 0x1_0100_0000,
            attrib_cb_size: 0x20_0000,
        };
        let mut gr = FakeGr::new();
        let out = create_golden_diag_gm107(&mut gr, 0x3f80_0000, &regions, &global_cbs);
        assert_eq!(out.status, NvStatus::OK);
        assert_eq!(out.step, 7);

        // GM107 ctxsw_reset skips Volta/Pascal force-clock writes (`+0x1240` is stub `_nv031732rm`).
        assert!(!gr.writes.iter().any(|&(r, _)| r == FECS_FORCE_CLK));
        assert!(!gr.writes.iter().any(|&(r, _)| r == GPCCS_FORCE_CLK));
        assert!(!gr.writes.iter().any(|&(r, _)| r == BE_FORCE_CLK));
        let reset_assert = gr
            .writes
            .iter()
            .position(|&w| w == (FECS_CTXSW_RESET_CTL, 0x70))
            .expect("reset assert written");
        let reset_release = gr
            .writes
            .iter()
            .position(|&w| w == (FECS_CTXSW_RESET_CTL, 0x770))
            .expect("reset release written");
        assert!(
            reset_assert < reset_release,
            "reset assert must precede release"
        );

        // Global circular buffers (`_nv031695rm`, `_nv031693rm`, `_nv031690rm`, `_nv031684rm`).
        assert!(gr.writes.contains(&(SCC_RM_BUNDLE_CB_BASE, 0x0100_0060)));
        assert!(gr.writes.contains(&(SCC_RM_BUNDLE_CB_SIZE, 0x8000_0030)));
        assert!(gr.writes.contains(&(SCC_RM_PAGEPOOL, 0x8000_0080)));
        assert!(gr.writes.contains(&(0x41_8810, 0x8010_1000)));
        assert!(!gr.writes.iter().any(|&(r, _)| r == GPCS_ATTRIB_CB_BASE));
        assert!(gr.writes.contains(&(0x50_30c0, 0xaa0 * 4)));
        assert!(gr.writes.contains(&(0x50_30e4, 0x1000 * 4)));

        // CWD floorsweep & SM ID table for 1 GPC / 4 TPCs (`_nv033340rm` writes 1 to 0x406500).
        assert!(gr.writes.contains(&(0x40_6500, 1)));
        assert!(gr.writes.contains(&(CWD_FS, (4 << 8) | 1)));
        assert!(gr.writes.contains(&(PD_GPC_TPC_ID_BASE, 4)));
        assert!(gr.writes.contains(&(CWD_SM_ID_BASE, 0x0302_0100)));

        // Netlist replay: sw_ctx_load, sw_bundle_init (while broadcast enabled), sw_method_init.
        let ctx_load_pos = gr
            .writes
            .iter()
            .position(|&w| w == (0x40_5000, 0xdead_beef))
            .expect("sw_ctx_load write");
        let bundle_on = gr
            .writes
            .iter()
            .position(|&w| w == (FE_BUNDLE_CONFIG, 0x8000_0000))
            .expect("bundle broadcast enabled");
        let bundle_data = gr
            .writes
            .iter()
            .position(|&w| w == (FE_BUNDLE_DATA, 0x1111_2222))
            .expect("fixture bundle data written");
        let bundle_addr = gr
            .writes
            .iter()
            .position(|&w| w == (FE_BUNDLE_ADDR, 0x0001_0004))
            .expect("fixture bundle addr written");
        let bundle_off = gr
            .writes
            .iter()
            .skip(bundle_on + 1)
            .position(|&w| w == (FE_BUNDLE_CONFIG, 0))
            .map(|off| bundle_on + 1 + off)
            .expect("bundle broadcast disabled");
        assert!(
            ctx_load_pos < bundle_on
                && bundle_on < bundle_data
                && bundle_data < bundle_addr
                && bundle_addr < bundle_off,
            "bundle data/addr must be submitted while FE_BUNDLE_CONFIG broadcast is enabled"
        );
        let method_data = gr
            .writes
            .iter()
            .position(|&w| w == (FE_METHOD_DATA, 0x5555_6666))
            .expect("method data written");
        let method_addr = gr
            .writes
            .iter()
            .position(|&w| w == (FE_METHOD_ADDR, 0x8001_b0c0))
            .expect("method addr written");
        assert!(bundle_off < method_data && method_data < method_addr);
        assert!(!gr
            .writes
            .iter()
            .any(|&(r, v)| r == FE_METHOD_ADDR && (v as u16) == 0x1234));

        // FECS bind, golden save, and unload in exact order.
        let fecs_bind_pos = gr
            .writes
            .iter()
            .position(|&w| w == (FECS_METHOD_PUSH, FECS_METHOD_BIND))
            .expect("FECS bind pushed");
        let fecs_golden_pos = gr
            .writes
            .iter()
            .position(|&w| w == (FECS_METHOD_PUSH, FECS_METHOD_GOLDEN_SAVE))
            .expect("FECS golden save pushed");
        let fecs_unload_pos = gr
            .writes
            .iter()
            .position(|&w| w == (FECS_METHOD_PUSH, FECS_METHOD_SAVE))
            .expect("FECS unload pushed");
        assert!(
            reset_release < fecs_bind_pos
                && fecs_bind_pos < ctx_load_pos
                && method_addr < fecs_golden_pos
                && fecs_golden_pos < fecs_unload_pos,
            "FECS bind -> replay -> golden save -> unload ordering violated"
        );
    }

    #[test]
    fn gm107_rejects_missing_or_malformed_required_regions_before_mmio() {
        let valid_ctx = [0u8; 12];
        let valid_bundle = [0u8; 8];
        let valid_methods = [0u8; 8];
        let mut gpc_tpc_counts = [0u8; 32];
        gpc_tpc_counts[0] = 4;
        let global_cbs = GlobalCtxBuffers {
            bundle_cb_va: 0x1_0000_6000,
            bundle_cb_size: 0x3000,
            pagepool_va: 0x1_0020_0000,
            attrib_cb_va: 0x1_0100_0000,
            attrib_cb_size: 0x20_0000,
        };
        let bad_cases = [
            GoldenRegions {
                sw_bundle_init: &valid_bundle,
                sw_ctx_load: &[],
                sw_method_init: &valid_methods,
                sw_veid_bundle_init: &[],
                gpc_tpc_counts,
                gpc_count: 1,
                tpc_count: 4,
            },
            GoldenRegions {
                sw_bundle_init: &valid_bundle,
                sw_ctx_load: &[0u8; 10],
                sw_method_init: &valid_methods,
                sw_veid_bundle_init: &[],
                gpc_tpc_counts,
                gpc_count: 1,
                tpc_count: 4,
            },
            GoldenRegions {
                sw_bundle_init: &[],
                sw_ctx_load: &valid_ctx,
                sw_method_init: &valid_methods,
                sw_veid_bundle_init: &[],
                gpc_tpc_counts,
                gpc_count: 1,
                tpc_count: 4,
            },
            GoldenRegions {
                sw_bundle_init: &valid_bundle,
                sw_ctx_load: &valid_ctx,
                sw_method_init: &[0u8; 4],
                sw_veid_bundle_init: &[],
                gpc_tpc_counts,
                gpc_count: 1,
                tpc_count: 4,
            },
        ];
        for bad in bad_cases {
            let mut gr = FakeGr::new();
            let out = create_golden_diag_gm107(&mut gr, 0x3f80_0000, &bad, &global_cbs);
            assert_eq!(out.status, NvStatus::INVALID_ARGUMENT);
            assert_eq!(out.step, 0);
            assert!(
                gr.writes.is_empty(),
                "must not touch GR on malformed netlist"
            );
        }
    }

    #[test]
    fn gm107_golden_save_failure_unloads_bound_scratch_context() {
        struct FailGoldenSave {
            inner: FakeGr,
            last_method: u32,
        }
        impl Io for FailGoldenSave {
            fn read32(&mut self, reg: u32) -> u32 {
                if reg == FECS_MAILBOX0 && self.last_method == FECS_METHOD_GOLDEN_SAVE {
                    return 0xbad0_0001;
                }
                self.inner.read32(reg)
            }
            fn write32(&mut self, reg: u32, val: u32) {
                if reg == FECS_METHOD_PUSH {
                    self.last_method = val;
                }
                self.inner.write32(reg, val);
            }
            fn delay_us(&mut self, us: u32) {
                self.inner.delay_us(us);
            }
        }
        let ctx_load = [0u8; 12];
        let bundle = [0u8; 8];
        let methods = [0u8; 8];
        let mut gpc_tpc_counts = [0u8; 32];
        gpc_tpc_counts[0] = 4;
        let regions = GoldenRegions {
            sw_bundle_init: &bundle,
            sw_ctx_load: &ctx_load,
            sw_method_init: &methods,
            sw_veid_bundle_init: &[],
            gpc_tpc_counts,
            gpc_count: 1,
            tpc_count: 4,
        };
        let global_cbs = GlobalCtxBuffers {
            bundle_cb_va: 0x1_0000_6000,
            bundle_cb_size: 0x3000,
            pagepool_va: 0x1_0020_0000,
            attrib_cb_va: 0x1_0100_0000,
            attrib_cb_size: 0x20_0000,
        };
        let mut gr = FailGoldenSave {
            inner: FakeGr::new(),
            last_method: 0,
        };
        let out = create_golden_diag_gm107(&mut gr, 0x3f80_0000, &regions, &global_cbs);
        assert_ne!(out.status, NvStatus::OK);
        assert_eq!(out.step, 5);
        assert_eq!(out.fecs_mailbox0, 0xbad0_0001);
        assert!(!out.unload_failed);
        let save_pos = gr
            .inner
            .writes
            .iter()
            .position(|&w| w == (FECS_METHOD_PUSH, FECS_METHOD_GOLDEN_SAVE))
            .expect("golden save attempted");
        let unload_pos = gr
            .inner
            .writes
            .iter()
            .position(|&w| w == (FECS_METHOD_PUSH, FECS_METHOD_SAVE))
            .expect("bound scratch context unloaded on golden save failure");
        assert!(save_pos < unload_pos);

        // If cleanup unload ALSO fails, `unload_failed` is flagged and `ctxsw_reset_gm107` runs.
        struct FailSaveAndUnload {
            inner: FakeGr,
            last_method: u32,
        }
        impl Io for FailSaveAndUnload {
            fn read32(&mut self, reg: u32) -> u32 {
                if reg == FECS_MAILBOX0
                    && matches!(self.last_method, FECS_METHOD_GOLDEN_SAVE | FECS_METHOD_SAVE)
                {
                    return 0xbad0_0002;
                }
                self.inner.read32(reg)
            }
            fn write32(&mut self, reg: u32, val: u32) {
                if reg == FECS_METHOD_PUSH {
                    self.last_method = val;
                }
                self.inner.write32(reg, val);
            }
            fn delay_us(&mut self, us: u32) {
                self.inner.delay_us(us);
            }
        }
        let mut gr2 = FailSaveAndUnload {
            inner: FakeGr::new(),
            last_method: 0,
        };
        let out2 = create_golden_diag_gm107(&mut gr2, 0x3f80_0000, &regions, &global_cbs);
        assert_ne!(out2.status, NvStatus::OK);
        assert_eq!(out2.step, 5);
        assert!(out2.unload_failed);
        let reset_count = gr2
            .inner
            .writes
            .iter()
            .filter(|&&w| w == (FECS_CTXSW_RESET_CTL, 0x70))
            .count();
        assert_eq!(
            reset_count, 2,
            "failed cleanup unload must trigger a recovery ctxsw reset"
        );
    }

    #[test]
    fn ctxsw_reset_gm107_rejects_pri_error_on_both_reset_readbacks() {
        for fail_on_read in [1u32, 2u32] {
            struct PriFailReset {
                inner: FakeGr,
                reset_reads: u32,
                fail_on_read: u32,
            }
            impl Io for PriFailReset {
                fn read32(&mut self, reg: u32) -> u32 {
                    if reg == FECS_CTXSW_RESET_CTL {
                        self.reset_reads += 1;
                        if self.reset_reads == self.fail_on_read {
                            return 0xbad0_0001;
                        }
                        return 0x70;
                    }
                    self.inner.read32(reg)
                }
                fn write32(&mut self, reg: u32, val: u32) {
                    self.inner.write32(reg, val);
                }
                fn delay_us(&mut self, us: u32) {
                    self.inner.delay_us(us);
                }
            }
            let mut io = PriFailReset {
                inner: FakeGr::new(),
                reset_reads: 0,
                fail_on_read,
            };
            assert_eq!(ctxsw_reset_gm107(&mut io), TIMEOUT);
            // Both readbacks run: the release is attempted even after the assert readback failed.
            assert_eq!(io.reset_reads, 2);
            assert_eq!(
                io.inner.writes.last().copied(),
                Some((FE_CTXSW_USER_STATE, 0x10)),
                "FE ctxsw must be unhalted on PRI error during reset readback #{fail_on_read}"
            );
            assert!(
                io.inner.writes.contains(&(FECS_CTXSW_RESET_CTL, 0x770)),
                "reset must be released even when readback #{fail_on_read} returned a PRI error"
            );
        }
    }

    #[test]
    fn fecs_unload_ctx_rejects_failed_cur_ctx_read_without_writing_cur_ctx() {
        for sentinel in [u32::MAX, 0xbad0_0001] {
            struct FailCurCtxRead {
                inner: FakeGr,
                sentinel: u32,
            }
            impl Io for FailCurCtxRead {
                fn read32(&mut self, reg: u32) -> u32 {
                    if reg == GR_CUR_CTX {
                        return self.sentinel;
                    }
                    self.inner.read32(reg)
                }
                fn write32(&mut self, reg: u32, val: u32) {
                    self.inner.write32(reg, val);
                }
                fn delay_us(&mut self, us: u32) {
                    self.inner.delay_us(us);
                }
            }
            let mut io = FailCurCtxRead {
                inner: FakeGr::new(),
                sentinel,
            };
            assert_eq!(fecs_unload_ctx(&mut io, 0x3f80_0000), TIMEOUT);
            assert!(
                !io.inner.writes.iter().any(|&(r, _)| r == GR_CUR_CTX),
                "must not write masked sentinel back to GR_CUR_CTX when read failed ({sentinel:#x})"
            );
        }
    }

    #[test]
    fn replay_init_lists_gm107_rejects_failed_reads_without_restoring_sentinel() {
        let ctx_load = [0u8; 12];
        let bundle = [0u8; 8];
        let methods = [0u8; 8];
        let mut gpc_tpc_counts = [0u8; 32];
        gpc_tpc_counts[0] = 4;
        let regions = GoldenRegions {
            sw_bundle_init: &bundle,
            sw_ctx_load: &ctx_load,
            sw_method_init: &methods,
            sw_veid_bundle_init: &[],
            gpc_tpc_counts,
            gpc_count: 1,
            tpc_count: 4,
        };
        let global_cbs = GlobalCtxBuffers {
            bundle_cb_va: 0x1_0000_6000,
            bundle_cb_size: 0x3000,
            pagepool_va: 0x1_0020_0000,
            attrib_cb_va: 0x1_0100_0000,
            attrib_cb_size: 0x20_0000,
        };

        for (fail_on_read, sentinel) in [
            (1u32, u32::MAX),
            (1u32, 0xbad0_0001),
            (2u32, u32::MAX),
            (2u32, 0xbad0_0002),
        ] {
            struct FailHaltReg {
                inner: FakeGr,
                reads: u32,
                fail_on_read: u32,
                sentinel: u32,
            }
            impl Io for FailHaltReg {
                fn read32(&mut self, reg: u32) -> u32 {
                    if reg == FE_CTXSW_HALT_REG {
                        self.reads += 1;
                        if self.reads == self.fail_on_read {
                            return self.sentinel;
                        }
                    }
                    self.inner.read32(reg)
                }
                fn write32(&mut self, reg: u32, val: u32) {
                    self.inner.write32(reg, val);
                }
                fn delay_us(&mut self, us: u32) {
                    self.inner.delay_us(us);
                }
            }
            let mut io = FailHaltReg {
                inner: FakeGr::new(),
                reads: 0,
                fail_on_read,
                sentinel,
            };
            assert_eq!(
                replay_init_lists_gm107(&mut io, &regions, &global_cbs),
                TIMEOUT
            );
            assert!(
                !io.inner.writes.iter().any(|&(r, _)| r == FE_CTXSW_HALT_REG),
                "must not clear or restore FE_CTXSW_HALT_REG after failed read #{fail_on_read} ({sentinel:#x})"
            );

            // GV100 replay must also reject failed FE_CTXSW_HALT_REG read without restoring sentinel.
            let mut io_v = FailHaltReg {
                inner: FakeGr::new(),
                reads: 0,
                fail_on_read,
                sentinel,
            };
            assert_eq!(replay_init_lists(&mut io_v, &regions, &global_cbs), TIMEOUT);
            assert!(!io_v
                .inner
                .writes
                .iter()
                .any(|&(r, _)| r == FE_CTXSW_HALT_REG));
        }

        // Global CB RMW read failure must abort replay and restore the valid saved FE_CTXSW_HALT_REG.
        struct FailGlobalCbRmw {
            inner: FakeGr,
        }
        impl Io for FailGlobalCbRmw {
            fn read32(&mut self, reg: u32) -> u32 {
                if reg == 0x41_980c {
                    return u32::MAX;
                }
                self.inner.read32(reg)
            }
            fn write32(&mut self, reg: u32, val: u32) {
                self.inner.write32(reg, val);
            }
            fn delay_us(&mut self, us: u32) {
                self.inner.delay_us(us);
            }
        }
        let mut io = FailGlobalCbRmw {
            inner: FakeGr::new(),
        };
        assert_eq!(
            replay_init_lists_gm107(&mut io, &regions, &global_cbs),
            TIMEOUT
        );
        assert!(!io.inner.writes.iter().any(|&(r, _)| r == 0x41_980c));
        assert_eq!(
            io.inner.writes.last().copied(),
            Some((FE_CTXSW_HALT_REG, 0x1800))
        );
    }

    #[test]
    fn create_golden_diag_keeps_unload_failed_after_step6_cur_ctx_pri_error() {
        let ctx_load = [0u8; 12];
        let bundle = [0u8; 8];
        let methods = [0u8; 8];
        let mut gpc_tpc_counts = [0u8; 32];
        gpc_tpc_counts[0] = 4;
        let regions = GoldenRegions {
            sw_bundle_init: &bundle,
            sw_ctx_load: &ctx_load,
            sw_method_init: &methods,
            sw_veid_bundle_init: &[],
            gpc_tpc_counts,
            gpc_count: 1,
            tpc_count: 4,
        };
        let global_cbs = GlobalCtxBuffers::default();

        struct FailStep6CurCtx {
            inner: FakeGr,
            saw_save_unload: bool,
            failed_once: bool,
        }
        impl Io for FailStep6CurCtx {
            fn read32(&mut self, reg: u32) -> u32 {
                if reg == GR_CUR_CTX && self.saw_save_unload && !self.failed_once {
                    self.failed_once = true;
                    return 0xbad0_0001;
                }
                self.inner.read32(reg)
            }
            fn write32(&mut self, reg: u32, val: u32) {
                if reg == FECS_METHOD_PUSH && val == FECS_METHOD_SAVE {
                    self.saw_save_unload = true;
                }
                self.inner.write32(reg, val);
            }
            fn delay_us(&mut self, us: u32) {
                self.inner.delay_us(us);
            }
        }
        let mut io = FailStep6CurCtx {
            inner: FakeGr::new(),
            saw_save_unload: false,
            failed_once: false,
        };
        let out = create_golden_diag(&mut io, 0x3f80_0000, &regions, &global_cbs);
        assert_eq!(out.step, 6);
        assert_eq!(out.status, TIMEOUT);
        assert!(
            out.unload_failed,
            "step-6 unload failure must keep unload_failed set even when ctxsw_reset + wait_gr_idle return OK"
        );
        // Recovery ctxsw_reset must still have executed after step-6 unload failure.
        let reset_count = io
            .inner
            .writes
            .iter()
            .filter(|&&w| w == (FECS_CTXSW_RESET_CTL, 0x70))
            .count();
        assert_eq!(reset_count, 2);
    }

    #[test]
    fn create_golden_diag_gm107_uses_non_latching_diag_reads_on_finish() {
        let ctx_load = [0u8; 12];
        let bundle = [0u8; 8];
        let methods = [0u8; 8];
        let mut gpc_tpc_counts = [0u8; 32];
        gpc_tpc_counts[0] = 4;
        let regions = GoldenRegions {
            sw_bundle_init: &bundle,
            sw_ctx_load: &ctx_load,
            sw_method_init: &methods,
            sw_veid_bundle_init: &[],
            gpc_tpc_counts,
            gpc_count: 1,
            tpc_count: 4,
        };
        let global_cbs = GlobalCtxBuffers {
            bundle_cb_va: 0x1_0000_6000,
            bundle_cb_size: 0x3000,
            pagepool_va: 0x1_0020_0000,
            attrib_cb_va: 0x1_0100_0000,
            attrib_cb_size: 0x20_0000,
        };

        struct LatchingTestIo {
            inner: FakeGr,
            first_io_err: Option<i32>,
            diag_reads: u32,
        }
        impl Io for LatchingTestIo {
            fn read32(&mut self, reg: u32) -> u32 {
                let v = self.inner.read32(reg);
                if is_pri_error(v) && self.first_io_err.is_none() {
                    self.first_io_err = Some(-5);
                }
                v
            }
            fn read32_diag(&mut self, _reg: u32) -> u32 {
                self.diag_reads += 1;
                // Transient PRI error on diagnostic read must NOT latch first_io_err.
                0xbad0_00ff
            }
            fn write32(&mut self, reg: u32, val: u32) {
                self.inner.write32(reg, val);
            }
            fn delay_us(&mut self, us: u32) {
                self.inner.delay_us(us);
            }
        }
        let mut io = LatchingTestIo {
            inner: FakeGr::new(),
            first_io_err: None,
            diag_reads: 0,
        };
        let out = create_golden_diag_gm107(&mut io, 0x3f80_0000, &regions, &global_cbs);
        assert_eq!(out.status, NvStatus::OK);
        assert_eq!(out.step, 7);
        assert_eq!(io.diag_reads, 2);
        assert_eq!(out.fecs_mailbox0, 0xbad0_00ff);
        assert_eq!(out.gr_status, 0xbad0_00ff);
        assert_eq!(
            io.first_io_err, None,
            "diagnostic read PRI errors must not latch operational first_io_err"
        );

        // Both public global-buffer helpers return TIMEOUT directly on PRI error.
        struct PriOnEnable {
            inner: FakeGr,
        }
        impl Io for PriOnEnable {
            fn read32(&mut self, reg: u32) -> u32 {
                if reg == 0x41_980c {
                    return 0xbad0_0001;
                }
                self.inner.read32(reg)
            }
            fn write32(&mut self, reg: u32, val: u32) {
                self.inner.write32(reg, val);
            }
            fn delay_us(&mut self, us: u32) {
                self.inner.delay_us(us);
            }
        }
        let mut pri_io = PriOnEnable {
            inner: FakeGr::new(),
        };
        assert_eq!(
            program_global_ctx_buffers(&mut pri_io, &regions, &global_cbs),
            TIMEOUT
        );
        assert_eq!(
            program_global_ctx_buffers_gm107(&mut pri_io, &regions, &global_cbs),
            TIMEOUT
        );
    }
    #[test]
    fn validate_regions_gm107_rejects_each_malformed_field() {
        let ctx = [0u8; 12];
        let bundle = [0u8; 8];
        let methods = [0u8; 8];
        let veid = [0u8; 8];
        let mut counts = [0u8; 32];
        counts[0] = 1;
        let valid = GoldenRegions {
            sw_bundle_init: &bundle,
            sw_ctx_load: &ctx,
            sw_method_init: &methods,
            sw_veid_bundle_init: &veid,
            gpc_tpc_counts: counts,
            gpc_count: 1,
            tpc_count: 1,
        };
        assert_eq!(validate_regions_gm107(&valid), Ok(()));
        let bad = [
            GoldenRegions {
                sw_ctx_load: &[],
                ..valid
            },
            GoldenRegions {
                sw_ctx_load: &[0u8; 10],
                ..valid
            },
            GoldenRegions {
                sw_bundle_init: &[],
                ..valid
            },
            GoldenRegions {
                sw_bundle_init: &[0u8; 4],
                ..valid
            },
            GoldenRegions {
                sw_method_init: &[],
                ..valid
            },
            GoldenRegions {
                sw_veid_bundle_init: &[0u8; 4],
                ..valid
            },
            GoldenRegions {
                gpc_count: 0,
                ..valid
            },
            GoldenRegions {
                tpc_count: 0,
                ..valid
            },
            GoldenRegions {
                gpc_count: 33,
                ..valid
            },
            // Active counts must sum to tpc_count ...
            GoldenRegions {
                tpc_count: 2,
                ..valid
            },
            // ... fit their 4-bit field ...
            GoldenRegions {
                gpc_tpc_counts: {
                    let mut c = counts;
                    c[0] = 0x10;
                    c
                },
                tpc_count: 0x10,
                ..valid
            },
            // ... and unused GPC entries must stay zero.
            GoldenRegions {
                gpc_tpc_counts: {
                    let mut c = counts;
                    c[1] = 1;
                    c
                },
                ..valid
            },
        ];
        for regions in bad {
            assert_eq!(
                validate_regions_gm107(&regions),
                Err(NvStatus::INVALID_ARGUMENT)
            );
        }
    }

    #[test]
    fn program_cwd_floorsweep_gm107_enumerates_tpcs_in_gpc_order() {
        let mut counts = [0u8; 32];
        counts[0] = 2;
        counts[1] = 1;
        let regions = GoldenRegions {
            sw_ctx_load: &[0u8; 12],
            sw_bundle_init: &[0u8; 8],
            sw_method_init: &[0u8; 8],
            gpc_tpc_counts: counts,
            gpc_count: 2,
            tpc_count: 3,
            ..GoldenRegions::default()
        };

        // An inconsistent topology is rejected before any programming.
        for bad in [
            GoldenRegions {
                gpc_count: 0,
                ..regions
            },
            GoldenRegions {
                tpc_count: 4,
                ..regions
            },
        ] {
            let mut gr = FakeGr::new();
            assert_eq!(
                program_cwd_floorsweep_gm107(&mut gr, &bad),
                NvStatus::INVALID_ARGUMENT
            );
            assert!(gr.writes.is_empty());
        }

        let mut gr = FakeGr::new();
        assert_eq!(
            program_cwd_floorsweep_gm107(&mut gr, &regions),
            NvStatus::OK
        );
        // 3 TPCs x 3 writes, 4 CWD + 4 PD GPC/TPC words, 8 zeroed words,
        // 0x406500, CWD_FS, the TPC mask, one CWD SM word and 16 inverse words.
        assert_eq!(gr.writes.len(), 9 + 8 + 8 + 1 + 1 + 1 + 1 + 16);
        let tpc_bases = [
            GPC_UNICAST_BASE + TPC_IN_GPC_BASE,
            GPC_UNICAST_BASE + TPC_IN_GPC_BASE + TPC_STRIDE,
            GPC_UNICAST_BASE + GPC_STRIDE + TPC_IN_GPC_BASE,
        ];
        let sm_sequence: Vec<u32> = tpc_bases
            .iter()
            .map(|&base| {
                gr.writes
                    .iter()
                    .find(|&&(reg, _)| reg == base + 0x698)
                    .unwrap()
                    .1
            })
            .collect();
        assert_eq!(sm_sequence, [0, 1, 2]);
        assert!(gr.writes.contains(&(CWD_FS, (3 << 8) | 2)));
        assert!(gr.writes.contains(&(0x40_41c4, 7)));
        assert!(gr.writes.contains(&(CWD_GPC_TPC_ID_BASE, 0x12)));
        assert!(gr.writes.contains(&(PD_GPC_TPC_ID_BASE, 0x12)));
        assert!(gr.writes.contains(&(CWD_SM_ID_BASE, 0x0010_0100)));
        assert!(gr.writes.contains(&(CWD_GPC_TPC_SM_ID_BASE, 0x100)));
        assert!(gr.writes.contains(&(CWD_GPC_TPC_SM_ID_BASE + 4, 2)));
    }

    #[test]
    fn program_global_ctx_buffers_gm107_writes_the_global_buffer_registers() {
        let regions = GoldenRegions::default();
        let cb = GlobalCtxBuffers {
            bundle_cb_va: 0x1_0000_6000,
            bundle_cb_size: 0x3000,
            pagepool_va: 0x1_0020_0000,
            attrib_cb_va: 0x1_0100_0000,
            attrib_cb_size: 0x20_0000,
        };
        let mut gr = FakeGr::new();
        assert_eq!(
            program_global_ctx_buffers_gm107(&mut gr, &regions, &cb),
            NvStatus::OK
        );
        assert!(gr.writes.contains(&(SCC_RM_PAGEPOOL_BASE, 0x0100_2000)));
        assert!(gr.writes.contains(&(SCC_RM_PAGEPOOL, 0x8000_0080)));
        assert!(gr.writes.contains(&(SCC_RM_BUNDLE_CB_BASE, 0x0100_0060)));
        assert!(gr.writes.contains(&(GPCS_GCC_RM_PAGEPOOL, 0x80)));

        // A partially populated or unencodable set is rejected before any write.
        for bad in [
            GlobalCtxBuffers {
                bundle_cb_va: 0,
                ..cb
            },
            GlobalCtxBuffers {
                pagepool_va: 0,
                ..cb
            },
            GlobalCtxBuffers {
                attrib_cb_va: 0,
                ..cb
            },
            GlobalCtxBuffers {
                pagepool_va: cb.pagepool_va + 1,
                ..cb
            },
            GlobalCtxBuffers {
                bundle_cb_va: cb.bundle_cb_va + 1,
                ..cb
            },
            GlobalCtxBuffers {
                attrib_cb_va: cb.attrib_cb_va + 0x100,
                ..cb
            },
            GlobalCtxBuffers {
                bundle_cb_va: 1 << 40,
                ..cb
            },
        ] {
            let mut gr = FakeGr::new();
            assert_eq!(
                program_global_ctx_buffers_gm107(&mut gr, &regions, &bad),
                NvStatus::INVALID_ARGUMENT
            );
            assert!(gr.writes.is_empty());
            let mut gr = FakeGr::new();
            assert_eq!(
                program_global_ctx_buffers(&mut gr, &regions, &bad),
                NvStatus::INVALID_ARGUMENT
            );
            assert!(gr.writes.is_empty());
        }

        // No global buffers: no register is touched.
        let mut gr = FakeGr::new();
        let empty = GlobalCtxBuffers {
            bundle_cb_va: 0,
            bundle_cb_size: 0,
            pagepool_va: 0,
            attrib_cb_va: 0,
            attrib_cb_size: 0,
        };
        assert_eq!(
            program_global_ctx_buffers_gm107(&mut gr, &regions, &empty),
            NvStatus::OK
        );
        assert!(gr.writes.is_empty());
    }

    fn gp106_sample_regions_and_topology<'a>(
        ctx_load: &'a [u8],
        bundle: &'a [u8],
        method: &'a [u8],
    ) -> (GoldenRegions<'a>, PascalTopology) {
        let mut gpc_tpc_counts = [0u8; 32];
        gpc_tpc_counts[0] = 5;
        gpc_tpc_counts[1] = 5;
        let regions = GoldenRegions {
            sw_bundle_init: bundle,
            sw_ctx_load: ctx_load,
            sw_method_init: method,
            sw_veid_bundle_init: &[],
            gpc_tpc_counts,
            gpc_count: 2,
            tpc_count: 10,
        };
        let mut ppc_tpc_counts = [[0u8; 3]; 6];
        let mut ppc_tpc_masks = [[0u8; 3]; 6];
        let mut ppc_masks = [0u8; 6];
        // GP106: 2 GPCs, 2 active PPCs per GPC: PPC0 owns TPCs 0..=2 (3 TPCs, mask 0x07),
        // PPC1 owns TPCs 3..=4 (2 TPCs, mask 0x18).
        for gpc in 0..2 {
            ppc_masks[gpc] = 0b011;
            ppc_tpc_counts[gpc] = [3, 2, 0];
            ppc_tpc_masks[gpc] = [0x07, 0x18, 0x00];
        }
        let pascal = PascalTopology {
            ppc_tpc_counts,
            ppc_tpc_masks,
            ppc_masks,
            max_tpc_per_ppc: 3,
            min_tpc_per_ppc: 2,
            gpc_max: 6,
            tpc_max: 5,
        };
        (regions, pascal)
    }

    #[test]
    fn gp10x_tile_map_crstr_and_share_match_stock_gp106() {
        let (row_off, map) = pascal_tile_map(&[5, 5], 2, 10);
        assert_eq!(row_off, 6);
        // Alternating GPC0/GPC1 across 10 active tiles, unused slots stay 0x1f.
        assert_eq!(&map[..10], &[0, 1, 0, 1, 0, 1, 0, 1, 0, 1]);
        assert!(map[10..].iter().all(|&b| b == 0x1f));

        let crstr = encode_crstr_tile_map(&map, 10);
        // Tiles 0..8 get per-GPC running indices [0,0,1,1,2,2,3,3]; tiles 8..10 get [4,4].
        assert_eq!(crstr, [0x3322_1100, 0x0000_0044, 0, 0]);
        assert_eq!(crstr_share(0), 0);
        assert_eq!(crstr_share(10), (1u32 << 23).div_ceil(10));
    }

    #[test]
    fn validate_regions_gp10x_rejects_malformed_topology_without_mmio() {
        let ctx_load = [0u8; 12];
        let bundle = [0u8; 8];
        let method = [0u8; 8];
        let (regions, pascal) = gp106_sample_regions_and_topology(&ctx_load, &bundle, &method);
        assert_eq!(validate_regions_gp10x(&regions, &pascal), Ok(()));

        let cb = GlobalCtxBuffers {
            bundle_cb_va: 0x1_0000_0000,
            bundle_cb_size: 0x3000,
            pagepool_va: 0x1_0010_0000,
            attrib_cb_va: 0x1_0020_0000,
            attrib_cb_size: 0x20_7c00,
        };

        let mut bad_gpc_max = pascal;
        bad_gpc_max.gpc_max = 1;
        let mut bad_tpc_max = pascal;
        bad_tpc_max.tpc_max = 6;
        let mut bad_min_max = pascal;
        bad_min_max.min_tpc_per_ppc = 4;
        let mut bad_min_understated = pascal;
        bad_min_understated.min_tpc_per_ppc = 1; // smallest active PPC has 2 TPCs, not 1
        let mut bad_overlap = pascal;
        bad_overlap.ppc_tpc_masks[0][1] = 0x0c; // overlaps bit 2 of PPC0 (0x07)
        let mut bad_popcnt = pascal;
        bad_popcnt.ppc_tpc_counts[0][0] = 2;
        let mut bad_unused_ppc = pascal;
        bad_unused_ppc.ppc_tpc_masks[0][2] = 0x01;
        let mut bad_unused_gpc = pascal;
        bad_unused_gpc.ppc_masks[2] = 0x01;
        let mut bad_high_mask = pascal;
        bad_high_mask.ppc_tpc_masks[0][1] = 0x28; // bit 5 >= tpc_max (5)

        for bad in [
            bad_gpc_max,
            bad_tpc_max,
            bad_min_max,
            bad_min_understated,
            bad_overlap,
            bad_popcnt,
            bad_unused_ppc,
            bad_unused_gpc,
            bad_high_mask,
        ] {
            assert_eq!(
                validate_regions_gp10x(&regions, &bad),
                Err(NvStatus::INVALID_ARGUMENT)
            );
            let mut gr = FakeGr::new();
            assert_eq!(
                program_cwd_floorsweep_gp10x(&mut gr, &regions, &bad),
                NvStatus::INVALID_ARGUMENT
            );
            assert!(gr.writes.is_empty());
            let mut gr = FakeGr::new();
            assert_eq!(
                program_global_ctx_buffers_gp10x(&mut gr, &regions, &bad, &cb),
                NvStatus::INVALID_ARGUMENT
            );
            assert!(gr.writes.is_empty());
            let mut gr = FakeGr::new();
            let out = create_golden_diag_gp10x(&mut gr, 0x10_0000, &regions, &bad, &cb);
            assert_eq!(out.status, NvStatus::INVALID_ARGUMENT);
            assert_eq!(out.step, 0);
            assert!(!out.unload_failed);
            assert!(gr.writes.is_empty());
        }
    }

    #[test]
    fn program_global_ctx_buffers_gp10x_programs_per_ppc_cbs_and_checks_pri_errors() {
        let ctx_load = [0u8; 12];
        let bundle = [0u8; 8];
        let method = [0u8; 8];
        let (regions, pascal) = gp106_sample_regions_and_topology(&ctx_load, &bundle, &method);
        let cb = GlobalCtxBuffers {
            bundle_cb_va: 0x1_0000_0000,
            bundle_cb_size: 0x3000,
            pagepool_va: 0x1_0010_0000,
            attrib_cb_va: 0x1_0020_0000,
            attrib_cb_size: 0x20_7c00,
        };

        let mut gr = FakeGr::new();
        assert_eq!(
            program_global_ctx_buffers_gp10x(&mut gr, &regions, &pascal, &cb),
            NvStatus::OK
        );
        let find = |gr: &FakeGr, reg: u32| {
            gr.writes
                .iter()
                .rev()
                .find(|&&(r, _)| r == reg)
                .map(|&(_, v)| v)
        };
        assert_eq!(find(&gr, 0x40_64c8), Some(0x0180_0900));
        assert_eq!(find(&gr, 0x41_9b00), Some((cb.attrib_cb_va >> 12) as u32));
        assert_eq!(find(&gr, 0x41_9b04), Some(0x8000_0000 | (0x20_7c00 >> 7)));
        assert_eq!(find(&gr, 0x40_5830), Some(0x320));
        // GP106: max_tpc=3 -> s_max=3*0xba8=0x22f8, s_def=3*0x320=0x960, beta_off starts at 10*0xc00=0x7800.
        let ppc00 = GPC_UNICAST_BASE + PPC_IN_GPC_BASE;
        let ppc01 = ppc00 + PPC_STRIDE;
        let ppc10 = GPC_UNICAST_BASE + GPC_STRIDE + PPC_IN_GPC_BASE;
        assert_eq!(find(&gr, ppc00 + 0xc0), Some(0x22f8));
        assert_eq!(find(&gr, ppc00 + 0xf4), Some(0x7800));
        assert_eq!(find(&gr, ppc00 + 0xf8), Some(0x0));
        assert_eq!(find(&gr, ppc01 + 0xf4), Some(0x7800 + 0x22f8));
        assert_eq!(find(&gr, ppc01 + 0xf8), Some(3 * 0xc00));
        assert_eq!(find(&gr, ppc10 + 0xf4), Some(0x7800 + 2 * 0x22f8));
        assert_eq!(find(&gr, ppc10 + 0xf8), Some(5 * 0xc00));
        // Active PPC global slots: 0, 1 (GPC0) and 3, 4 (GPC1); inactive slot 2 untouched.
        assert_eq!(find(&gr, 0x41_8ea0), Some(0x960));
        assert_eq!(find(&gr, 0x41_8ea0 + 4), Some(0x960));
        assert_eq!(find(&gr, 0x41_8ea0 + 8), None);
        assert_eq!(find(&gr, 0x41_8ea0 + 12), Some(0x960));
        assert_eq!(find(&gr, 0x41_8ea0 + 16), Some(0x960));
        // All 6 RMW enable gates set.
        assert_eq!(find(&gr, 0x41_8c6c), Some(0x1));
        assert_eq!(find(&gr, 0x41_9c00), Some(0x8));

        // All-zero CBs remain a no-op; malformed VA rejects with zero writes.
        let mut gr = FakeGr::new();
        assert_eq!(
            program_global_ctx_buffers_gp10x(
                &mut gr,
                &regions,
                &pascal,
                &GlobalCtxBuffers::default()
            ),
            NvStatus::OK
        );
        assert!(gr.writes.is_empty());
        let mut gr = FakeGr::new();
        let bad_cb = GlobalCtxBuffers {
            bundle_cb_va: 0,
            ..cb
        };
        assert_eq!(
            program_global_ctx_buffers_gp10x(&mut gr, &regions, &pascal, &bad_cb),
            NvStatus::INVALID_ARGUMENT
        );
        assert!(gr.writes.is_empty());

        // PRI error on an RMW gate register returns TIMEOUT.
        struct PriErrorGateGr(FakeGr);
        impl Io for PriErrorGateGr {
            fn read32(&mut self, offset: u32) -> u32 {
                if offset == 0x40_5800 {
                    0xbadf_1000
                } else {
                    self.0.read32(offset)
                }
            }
            fn write32(&mut self, offset: u32, value: u32) {
                self.0.write32(offset, value);
            }
            fn delay_us(&mut self, us: u32) {
                self.0.delay_us(us);
            }
        }
        let mut pri_gr = PriErrorGateGr(FakeGr::new());
        assert_eq!(
            program_global_ctx_buffers_gp10x(&mut pri_gr, &regions, &pascal, &cb),
            TIMEOUT
        );
    }

    #[test]
    fn program_cwd_floorsweep_gp10x_stripes_sm_ids_and_programs_tables() {
        let ctx_load = [0u8; 12];
        let bundle = [0u8; 8];
        let method = [0u8; 8];
        let (regions, pascal) = gp106_sample_regions_and_topology(&ctx_load, &bundle, &method);

        let mut gr = FakeGr::new();
        assert_eq!(
            program_cwd_floorsweep_gp10x(&mut gr, &regions, &pascal),
            NvStatus::OK
        );
        let find = |reg: u32| {
            gr.writes
                .iter()
                .rev()
                .find(|&&(r, _)| r == reg)
                .map(|&(_, v)| v)
        };
        // Striped SM IDs: GPC0 gets even SM IDs (0,2,4,6,8), GPC1 gets odd (1,3,5,7,9) at TPC+0x698.
        for tpc in 0..5u32 {
            let g0_tpc = GPC_UNICAST_BASE + TPC_IN_GPC_BASE + tpc * TPC_STRIDE;
            let g1_tpc = GPC_UNICAST_BASE + GPC_STRIDE + TPC_IN_GPC_BASE + tpc * TPC_STRIDE;
            assert_eq!(find(g0_tpc + 0x698), Some(tpc * 2));
            assert_eq!(find(g1_tpc + 0x698), Some(tpc * 2 + 1));
        }
        // Inverse SM table uses `gpc_max = 6`: TPC 4 of GPC0 lands at inv_idx = 1*6 + 0 = 6.
        assert_eq!(find(CWD_GPC_TPC_SM_ID_BASE), Some(0x0604_0200));
        assert_eq!(find(CWD_GPC_TPC_SM_ID_BASE + 4), Some(0x0705_0301));
        assert_eq!(find(CWD_GPC_TPC_SM_ID_BASE + 6 * 4), Some(0x0000_0008));
        assert_eq!(find(CWD_GPC_TPC_SM_ID_BASE + 7 * 4), Some(0x0000_0009));
        // Screen tile map header: (total=10 << 8) | row_offset=6 = 0x0a06.
        assert_eq!(find(0x41_8bb8), Some(0x0a06));
        assert_eq!(find(0x40_78bc), Some(0x0a06));
        // WWDX shift for total=10 is 1 (scaled=20, 32%20=12): 0x0a06 | (20<<16) | (1<<21) | (12<<24).
        assert_eq!(
            find(0x41_bfd0),
            Some(0x0a06 | (20 << 16) | (1 << 21) | (12 << 24))
        );
        // Dist-skip table: PPC0 on each GPC has 3 TPCs vs min=2, dropping lowest bit (bit 0 -> 0x01).
        assert_eq!(find(0x40_64d0), Some(0x0000_0101));
        assert_eq!(find(0x40_6500), Some(0));
        // TPC mask: GPC0 bits 0..5 = 0x1f, GPC1 bits 5..10 = 0x3e0 -> 0x3ff.
        assert_eq!(find(0x40_41c4), Some(0x3ff));
        assert_eq!(find(CWD_FS), Some((10 << 8) | 2));
    }

    #[test]
    fn create_golden_diag_gp10x_completes_and_runs_r419a3c_post_hook() {
        let mut ctx_load = [0u8; 12];
        ctx_load[0..4].copy_from_slice(&0x40_4000u32.to_le_bytes());
        ctx_load[8..12].copy_from_slice(&0x1234_5678u32.to_le_bytes());
        let mut bundle = [0u8; 8];
        bundle[0..4].copy_from_slice(&0x0000_0004u32.to_le_bytes());
        bundle[4..8].copy_from_slice(&0xdead_beefu32.to_le_bytes());
        let mut method = [0u8; 8];
        method[0..4].copy_from_slice(&0x0000_0010u32.to_le_bytes());
        method[4..8].copy_from_slice(&0xcafe_babeu32.to_le_bytes());
        let (regions, pascal) = gp106_sample_regions_and_topology(&ctx_load, &bundle, &method);
        let cb = GlobalCtxBuffers {
            bundle_cb_va: 0x1_0000_0000,
            bundle_cb_size: 0x3000,
            pagepool_va: 0x1_0010_0000,
            attrib_cb_va: 0x1_0020_0000,
            attrib_cb_size: 0x20_7c00,
        };

        struct R419Gr(FakeGr);
        impl Io for R419Gr {
            fn read32(&mut self, offset: u32) -> u32 {
                if offset == 0x41_9a3c {
                    0x0000_00ff
                } else {
                    self.0.read32(offset)
                }
            }
            fn write32(&mut self, offset: u32, value: u32) {
                self.0.write32(offset, value);
            }
            fn delay_us(&mut self, us: u32) {
                self.0.delay_us(us);
            }
        }

        let mut gr = R419Gr(FakeGr::new());
        let out = create_golden_diag_gp10x(&mut gr, 0x10_0000, &regions, &pascal, &cb);
        assert_eq!(out.status, NvStatus::OK);
        assert_eq!(out.step, 7);
        assert!(!out.unload_failed);
        // Pascal post-hook clears bits 2 & 4 (`& !0x14`) on `0x41_9a3c` and never writes GV100 `0x41_9bd8`.
        assert!(gr.0.writes.contains(&(0x41_9a3c, 0x0000_00eb)));
        assert!(!gr.0.writes.iter().any(|&(r, _)| r == 0x41_9bd8));

        // Partial CB VAs fail at step 0 before touching hardware.
        let mut bad_gr = FakeGr::new();
        let bad_cb = GlobalCtxBuffers {
            attrib_cb_va: 0,
            ..cb
        };
        let out = create_golden_diag_gp10x(&mut bad_gr, 0x10_0000, &regions, &pascal, &bad_cb);
        assert_eq!(out.status, NvStatus::INVALID_ARGUMENT);
        assert_eq!(out.step, 0);
        assert!(!out.unload_failed);
        assert!(bad_gr.writes.is_empty());
    }
}
