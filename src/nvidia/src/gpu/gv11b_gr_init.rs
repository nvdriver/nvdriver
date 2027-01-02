//! GV11B (Tegra194 Volta iGPU) GR engine power-on: the parts of nvgpu's
//! `gr_init_prepare_hw_impl` and `gr_init_setup_hw` not already ported in `gv11b_gr` and
//! `gv11b_golden`.
//!
//! Stock RM 580 does not support GV11B; this follows NVIDIA's GPL nvgpu driver (L4T
//! R35.6.5, `drivers/gpu/nvgpu`), approved by the user as the GV11B reference. Every item
//! names the ported function as `[nvgpu] <function>`. HAL bindings are those of
//! `hal/init/hal_gv11b.c`; each value comes from the header the bound HAL file includes
//! (`hw_gr_gm20b.h` for gm20b HALs, `hw_gr_gp10b.h` for gp10b HALs, `hw_gr_gv11b.h`,
//! `hw_ltc_gm20b.h` / `hw_ltc_gv11b.h`, `hw_pri_ringstation_{sys,gpc}_gm20b.h`,
//! `hw_fuse_gv11b.h`). Where a gm20b/gp10b header is named its value equals the gv11b one
//! unless noted.
//!
//! Build configuration: the Linux L4T one (`CONFIG_NVGPU_GRAPHICS`, `GFXP`, `NON_FUSA`,
//! `DEBUGGER` on); `NVGPU_SUPPORT_MIG` is never set on GV11B, so the MIG-only branches are
//! dead and the legacy (graphics + compute) branches run. `NVGPU_SUPPORT_ZBC_STENCIL` is
//! set by `hal_gv11b.c`.
//!
//! nvgpu order on power-on (`nvgpu_gr_enable_hw` -> `gr_init_prepare_hw_impl`, later
//! `nvgpu_gr_init_support` -> ... -> ctxsw falcon boot -> `gr_init_setup_hw`):
//!
//! 1. [`enable_interrupts_and_fifo_access`];
//! 2. `gv11b_golden::load_non_ctx` (`sw_non_ctx_load` + the local/global non-ctx lists);
//! 3. [`prepare_hw_after_non_ctx`] (falcon memory scrubbing, GR idle);
//! 4. FECS/GPCCS boot (`gv11b_gr::start_fecs_gpccs_and_handshake`);
//! 5. [`setup_hw`].
//!
//! Nothing here has run on GV11B silicon. `[nvgpu]` marks source-derived evidence only.

use super::gr_golden::{Io, GENERIC, GPC_STRIDE, MAX_POLLS, TIMEOUT};
use super::gv11b_golden::{self, low_mask, step, Gv11bGrConfig, StepResult, MAX_GPCS, MAX_TPCS};
use super::gv11b_gr::{self, read, rmw, status};
use super::gv11b_gr::{
    gpc0_tpc_reg, FECS_HOST_INT_ENABLE, FECS_HOST_INT_ENABLE_VALUE, GV11B_SM_ECC_CONTROL_REGS,
};
use nv_rs_abi::NvStatus;

// --- Registers (hw_gr_gm20b.h / hw_gr_gv11b.h, identical offsets) --------------------------

/// `gr_intr_r`.
pub const GR_INTR: u32 = 0x40_0100;
/// `gr_intr_en_r`.
pub const GR_INTR_EN: u32 = 0x40_013c;
/// `gr_gpfifo_ctl_r`.
pub const GR_GPFIFO_CTL: u32 = 0x40_0500;
/// `gr_gpfifo_ctl_access_f(1)` | `gr_gpfifo_ctl_semaphore_access_f(1)`; enabling sets
/// both `_enabled_f` values (bit 0, bit 16), disabling clears them.
pub const GR_GPFIFO_CTL_ACCESS_BITS: u32 = 0x1_0001;
/// `gr_fecs_dmactl_r`.
pub const GR_FECS_DMACTL: u32 = 0x40_910c;
/// `gr_gpccs_dmactl_r`.
pub const GR_GPCCS_DMACTL: u32 = 0x41_a10c;
/// `gr_*_dmactl_dmem_scrubbing_m`.
const DMACTL_DMEM_SCRUBBING: u32 = 1 << 1;
/// `gr_*_dmactl_imem_scrubbing_m`.
const DMACTL_IMEM_SCRUBBING: u32 = 1 << 2;
/// `gr_gpc0_ppc0_pes_vsc_strem_r`.
pub const GR_GPC0_PPC0_PES_VSC_STREM: u32 = 0x50_3018;
/// `gr_gpc0_ppc0_pes_vsc_strem_master_pe_m` / `_true_f`.
const PES_VSC_STREM_MASTER_PE: u32 = 0x1;
/// `pri_ringstation_sys_master_config_r(0x15)` (`hw_pri_ringstation_sys_gm20b.h`).
pub const PRI_RINGSTATION_SYS_MASTER_CONFIG_15: u32 = 0x12_2300 + 0x15 * 4;
/// `pri_ringstation_gpc_master_config_r(0xa)` (`hw_pri_ringstation_gpc_gm20b.h`).
pub const PRI_RINGSTATION_GPC_MASTER_CONFIG_A: u32 = 0x12_8300 + 0xa * 4;
/// `gm20b_priv_set_timeout_settings` value (bug 1340570, default 0x400).
const PPRIV_MASTER_CONFIG_TIMEOUT: u32 = 0x800;

/// `gr_<unit>_hww_esr_en_enable_f` (`_en_enabled_f` for DS).
const HWW_ESR_EN: u32 = 0x8000_0000;
/// `gr_<unit>_hww_esr_reset_active_f` (`_reset_task_f` for DS).
const HWW_ESR_RESET: u32 = 0x4000_0000;
/// `gr_fe_hww_esr_r`.
pub const GR_FE_HWW_ESR: u32 = 0x40_4000;
/// `gr_memfmt_hww_esr_r`.
pub const GR_MEMFMT_HWW_ESR: u32 = 0x40_4600;
/// `gr_pd_hww_esr_r`.
pub const GR_PD_HWW_ESR: u32 = 0x40_6018;
/// `gr_scc_hww_esr_r`.
pub const GR_SCC_HWW_ESR: u32 = 0x40_8030;
/// `gr_ds_hww_esr_r`.
pub const GR_DS_HWW_ESR: u32 = 0x40_5840;
/// `gr_ssync_hww_esr_r`.
pub const GR_SSYNC_HWW_ESR: u32 = 0x40_5a14;
/// `gr_mme_hww_esr_r`.
pub const GR_MME_HWW_ESR: u32 = 0x40_4490;
/// `gr_sked_hww_esr_en_r` (read for a debug log only; the read still happens).
pub const GR_SKED_HWW_ESR_EN: u32 = 0x40_7024;

/// `gr_gpcs_tpcs_tpccs_tpc_exception_en_r`.
pub const GR_GPCS_TPCS_TPCCS_TPC_EXCEPTION_EN: u32 = 0x41_9d0c;
/// `_sm_enabled_f` (0x2) | `_pe_enabled_f` (0x4) | `_mpc_enabled_f` (0x10).
const TPC_EXCEPTION_EN_SM_PE_MPC: u32 = 0x2 | 0x4 | 0x10;
/// `gr_gpcs_gpccs_gpc_exception_en_r`.
pub const GR_GPCS_GPCCS_GPC_EXCEPTION_EN: u32 = 0x41_ac94;
/// `_gcc_f(1)` (bit 2) | `_gpccs_f(1)` (bit 14) | `_gpcmmu_f(1)` (bit 15).
const GPC_EXCEPTION_EN_GCC_GPCCS_GPCMMU: u32 = (1 << 2) | (1 << 14) | (1 << 15);
/// `gr_exception_en_r`.
pub const GR_EXCEPTION_EN: u32 = 0x40_0138;
/// `gr_exception1_en_r`.
pub const GR_EXCEPTION1_EN: u32 = 0x40_0130;
/// `gr_exception2_en_r`.
pub const GR_EXCEPTION2_EN: u32 = 0x40_0134;
/// `gr_exception2_en_be_enabled_f`.
const EXCEPTION2_EN_BE: u32 = 0x1;
/// fe 0x1 | memfmt 0x2 | pd 0x4 | scc 0x8 | ds 0x10 | ssync 0x20 | mme 0x80 | sked 0x100 |
/// gpc 0x100_0000 (`gr_exception_en_*_enabled_f`).
const EXCEPTION_EN_UNITS: u32 = 0x1 | 0x2 | 0x4 | 0x8 | 0x10 | 0x20 | 0x80 | 0x100 | 0x100_0000;

/// `fuse_opt_feature_fuses_override_disable_r` (`hw_fuse_gv11b.h`).
pub const FUSE_OPT_FEATURE_FUSES_OVERRIDE_DISABLE: u32 = 0x2_13f0;
/// `gr_fecs_feature_override_ecc_r`.
pub const GR_FECS_FEATURE_OVERRIDE_ECC: u32 = 0x40_9658;
/// `gr_fecs_feature_override_ecc_1_r`.
pub const GR_FECS_FEATURE_OVERRIDE_ECC_1: u32 = 0x40_965c;

// Zcull (`hw_gr_gm20b.h` for `gm20b_gr_init_zcull_hw`, `hw_gr_gv11b.h` for the mapping).
/// `gr_gpc0_zcull_total_ram_size_r`.
pub const GR_GPC0_ZCULL_TOTAL_RAM_SIZE: u32 = 0x50_0920;
/// `gr_gpc0_zcull_ram_addr_r`.
pub const GR_GPC0_ZCULL_RAM_ADDR: u32 = 0x50_0914;
/// `gr_gpc0_zcull_fs_r`.
pub const GR_GPC0_ZCULL_FS: u32 = 0x50_0910;
/// `gr_gpc0_zcull_sm_num_rcp_r`.
pub const GR_GPC0_ZCULL_SM_NUM_RCP: u32 = 0x50_0918;
/// `gr_gpc0_zcull_sm_num_rcp_conservative__max_v`.
const ZCULL_SM_NUM_RCP_CONSERVATIVE_MAX: u32 = 0x80_0000;
/// `gr_gpcs_ppcs_wwdx_sm_num_rcp_r`.
pub const GR_GPCS_PPCS_WWDX_SM_NUM_RCP: u32 = 0x41_bfd4;
/// `gr_gpcs_zcull_sm_in_gpc_number_map_r(0)`; register `i` is at `+ 4 * i`.
pub const GR_GPCS_ZCULL_SM_IN_GPC_NUMBER_MAP: u32 = 0x41_8980;
/// `GPU_LIT_NUM_ZCULL_BANKS` (`proj_scal_litter_num_zcull_banks_v`), nvgpu's
/// `max_zcull_per_gpc_count`.
pub const GV11B_NUM_ZCULL_BANKS: u32 = 4;

// ZBC (`hw_gr_gp10b.h` / `hw_gr_gv11b.h`, `hw_ltc_gm20b.h` / `hw_ltc_gv11b.h`).
/// `ltc_ltcs_ltss_dstg_zbc_index_r`.
pub const LTC_LTCS_LTSS_DSTG_ZBC_INDEX: u32 = 0x17_e338;
/// `ltc_ltcs_ltss_dstg_zbc_color_clear_value_r(0)`; four registers, stride 4.
pub const LTC_LTCS_LTSS_DSTG_ZBC_COLOR_CLEAR_VALUE: u32 = 0x17_e33c;
/// `ltc_ltcs_ltss_dstg_zbc_depth_clear_value_r`.
pub const LTC_LTCS_LTSS_DSTG_ZBC_DEPTH_CLEAR_VALUE: u32 = 0x17_e34c;
/// `ltc_ltcs_ltss_dstg_zbc_stencil_clear_value_r` (`hw_ltc_gv11b.h`).
pub const LTC_LTCS_LTSS_DSTG_ZBC_STENCIL_CLEAR_VALUE: u32 = 0x17_e204;
/// `gr_gpcs_swdx_dss_zbc_color_{r,g,b,a}_r(0)`; entry `i` is at `+ 4 * i`.
pub const GR_GPCS_SWDX_DSS_ZBC_COLOR_RGBA: [u32; 4] = [0x41_8010, 0x41_804c, 0x41_8088, 0x41_80c4];
/// `gr_gpcs_swdx_dss_zbc_c_01_to_04_format_r` (`hw_gr_gv11b.h`; gp10b's differs).
pub const GR_GPCS_SWDX_DSS_ZBC_C_FORMAT: u32 = 0x41_8100;
/// `gr_gpcs_swdx_dss_zbc_z_r(0)`.
pub const GR_GPCS_SWDX_DSS_ZBC_Z: u32 = 0x41_8110;
/// `gr_gpcs_swdx_dss_zbc_z_01_to_04_format_r` (`hw_gr_gv11b.h`; gp10b's differs).
pub const GR_GPCS_SWDX_DSS_ZBC_Z_FORMAT: u32 = 0x41_814c;
/// `gr_gpcs_swdx_dss_zbc_s_r(0)`.
pub const GR_GPCS_SWDX_DSS_ZBC_S: u32 = 0x41_815c;
/// `gr_gpcs_swdx_dss_zbc_s_01_to_04_format_r`.
pub const GR_GPCS_SWDX_DSS_ZBC_S_FORMAT: u32 = 0x41_8198;
/// `gr_gpcs_swdx_dss_zbc_{color_r,z,s}__size_1_v`: table indices
/// `NVGPU_GR_ZBC_STARTOF_TABLE (1) ..= 15`.
pub const ZBC_TABLE_ENTRIES: usize = 15;

// --- Retry timeouts -----------------------------------------------------------------------

/// `CTXSW_MEM_SCRUBBING_TIMEOUT_{MAX,DEFAULT}_US` and `GR_ECC_SCRUBBING_TIMEOUT_*`: both
/// 1000 us / 10 us, used as a retry count of 100 with a 10 us delay.
const SCRUB_DELAY_US: u32 = 10;
const SCRUB_RETRIES: u32 = 1000 / SCRUB_DELAY_US;

/// `nvgpu_timeout_init_retry` + `nvgpu_timeout_expired` (Linux `timers.c`): expired once
/// `max` non-expired checks have been made.
struct Retries {
    attempted: u32,
    max: u32,
}

impl Retries {
    const fn new(max: u32) -> Self {
        Self { attempted: 0, max }
    }

    fn expired(&mut self) -> bool {
        if self.attempted >= self.max {
            return true;
        }
        self.attempted += 1;
        false
    }
}

// --- gr_init_prepare_hw_impl --------------------------------------------------------------

/// `[nvgpu] gm20b_gr_init_fifo_access`: read `gr_gpfifo_ctl`, clear access and semaphore
/// access, set both when `enable`.
pub fn fifo_access<I: Io>(io: &mut I, enable: bool) -> NvStatus {
    let set = if enable { GR_GPFIFO_CTL_ACCESS_BITS } else { 0 };
    status(rmw(io, GR_GPFIFO_CTL, GR_GPFIFO_CTL_ACCESS_BITS, set))
}

/// `[nvgpu] gm20b_gr_intr_enable_interrupts`: `gr_intr` then `gr_intr_en`, all ones when
/// `enable`, else zero. nvgpu enables the GR unit at MC level first
/// (`nvgpu_cic_mon_intr_stall_unit_config` in `gr_init_prepare_hw`); that is not done here.
pub fn enable_interrupts<I: Io>(io: &mut I, enable: bool) {
    let v = if enable { u32::MAX } else { 0 };
    io.write32(GR_INTR, v);
    io.write32(GR_INTR_EN, v);
}

/// The head of `[nvgpu] gr_init_prepare_hw_impl`: `g->ops.gr.intr.enable_interrupts(g,
/// true)` then `g->ops.gr.init.fifo_access(g, true)`. Runs before the non-ctx netlist load.
pub fn enable_interrupts_and_fifo_access<I: Io>(io: &mut I) -> NvStatus {
    enable_interrupts(io, true);
    fifo_access(io, true)
}

/// `[nvgpu] gm20b_gr_falcon_wait_mem_scrubbing`: FECS IMEM/DMEM and GPCCS scrubbing done.
/// nvgpu tests the GPCCS IMEM bit twice (`imem_scrubbing_m() | imem_scrubbing_m()`), so the
/// GPCCS DMEM bit is not waited for; kept as is. Up to 101 checks, 10 us apart.
pub fn wait_mem_scrubbing<I: Io>(io: &mut I) -> NvStatus {
    let mut timeout = Retries::new(SCRUB_RETRIES);
    status((|| loop {
        let fecs = read(io, GR_FECS_DMACTL)? & (DMACTL_IMEM_SCRUBBING | DMACTL_DMEM_SCRUBBING);
        let gpccs = read(io, GR_GPCCS_DMACTL)? & DMACTL_IMEM_SCRUBBING;
        if fecs == 0 && gpccs == 0 {
            return Ok(());
        }
        io.delay_us(SCRUB_DELAY_US);
        if timeout.expired() {
            return Err(TIMEOUT);
        }
    })())
}

/// The tail of `[nvgpu] gr_init_prepare_hw_impl` after the netlist loads
/// (`gv11b_golden::load_non_ctx` already covers `sw_non_ctx_load` and
/// `nvgpu_gr_init_reset_enable_hw_non_ctx_local` / `_global`):
/// `g->ops.gr.falcon.wait_mem_scrubbing`, then `g->ops.gr.init.wait_idle`.
pub fn prepare_hw_after_non_ctx<I: Io>(io: &mut I, cfg: &Gv11bGrConfig) -> NvStatus {
    let st = wait_mem_scrubbing(io);
    if st != NvStatus::OK {
        return st;
    }
    gv11b_golden::wait_idle(io, cfg.gr_engine_id)
}

// --- gr_init_setup_hw leaves --------------------------------------------------------------

/// `[nvgpu] gm20b_gr_init_pes_vsc_stream`: `master_pe` = true in GPC0/PPC0.
pub fn pes_vsc_stream<I: Io>(io: &mut I) -> NvStatus {
    status(rmw(
        io,
        GR_GPC0_PPC0_PES_VSC_STREM,
        PES_VSC_STREM_MASTER_PE,
        PES_VSC_STREM_MASTER_PE,
    ))
}

/// `[nvgpu] gm20b_priv_set_timeout_settings` (`priv_ring.set_ppriv_timeout_settings`).
pub fn set_ppriv_timeout_settings<I: Io>(io: &mut I) {
    io.write32(
        PRI_RINGSTATION_SYS_MASTER_CONFIG_15,
        PPRIV_MASTER_CONFIG_TIMEOUT,
    );
    io.write32(
        PRI_RINGSTATION_GPC_MASTER_CONFIG_A,
        PPRIV_MASTER_CONFIG_TIMEOUT,
    );
}

/// `[nvgpu] gv11b_gr_falcon_fecs_host_int_enable`: ctxsw intr0/1, fault during ctxsw,
/// unimplemented firmware/illegal method, watchdog, flush when busy, ECC corrected and
/// uncorrected (`0x007f_0003`).
pub fn fecs_host_int_enable<I: Io>(io: &mut I) {
    io.write32(FECS_HOST_INT_ENABLE, FECS_HOST_INT_ENABLE_VALUE);
}

/// `[nvgpu] gv11b_gr_intr_enable_hww_exceptions` (legacy, non-MIG branch).
pub fn enable_hww_exceptions<I: Io>(io: &mut I) {
    for reg in [
        GR_FE_HWW_ESR,
        GR_MEMFMT_HWW_ESR,
        GR_PD_HWW_ESR,
        GR_SCC_HWW_ESR,
        GR_DS_HWW_ESR,
        GR_SSYNC_HWW_ESR,
        GR_MME_HWW_ESR,
    ] {
        io.write32(reg, HWW_ESR_EN | HWW_ESR_RESET);
    }
    // nvgpu logs `gr_sked_hww_esr_en` and leaves its POR value; the log reads it.
    let _ = io.read32(GR_SKED_HWW_ESR_EN);
}

/// `[nvgpu] gv11b_gr_intr_enable_gpc_exceptions`: SM/PE/MPC TPC exceptions, then the GPC
/// exception enable with one TPC bit per `max_tpc_per_gpc_count` plus GCC, GPCCS, GPCMMU.
pub fn enable_gpc_exceptions<I: Io>(io: &mut I, cfg: &Gv11bGrConfig) {
    io.write32(
        GR_GPCS_TPCS_TPCCS_TPC_EXCEPTION_EN,
        TPC_EXCEPTION_EN_SM_PE_MPC,
    );
    let tpc_mask = (low_mask(cfg.max_tpc_per_gpc_count) & 0xff) << 16;
    io.write32(
        GR_GPCS_GPCCS_GPC_EXCEPTION_EN,
        tpc_mask | GPC_EXCEPTION_EN_GCC_GPCCS_GPCMMU,
    );
}

/// `[nvgpu] gv11b_gr_intr_enable_exceptions`: enable writes `exception2` (BE),
/// `exception1` (one bit per GPC), then `exception` (FE, MEMFMT, PD, SCC, DS, SSYNC, MME,
/// SKED, GPC); disable zeroes `exception`, `exception1`, `exception2` in that order.
pub fn enable_exceptions<I: Io>(io: &mut I, cfg: &Gv11bGrConfig, enable: bool) {
    if !enable {
        io.write32(GR_EXCEPTION_EN, 0);
        io.write32(GR_EXCEPTION1_EN, 0);
        io.write32(GR_EXCEPTION2_EN, 0);
        return;
    }
    io.write32(GR_EXCEPTION2_EN, EXCEPTION2_EN_BE);
    io.write32(GR_EXCEPTION1_EN, low_mask(cfg.gpc_count));
    io.write32(GR_EXCEPTION_EN, EXCEPTION_EN_UNITS);
}

// --- ECC ----------------------------------------------------------------------------------

/// The `NVGPU_ECC_ENABLED_*` flags `gv11b_ecc_detect_enabled_units` sets (all start clear).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EccUnits {
    pub sm_lrf: bool,
    pub sm_l1_data: bool,
    pub sm_l1_tag: bool,
    pub sm_icache: bool,
    pub ltc: bool,
    pub sm_cbu: bool,
}

/// `gv11b_ecc_enable_sm*` / `gv11b_ecc_enable_ltc`: the unit's override bits all set picks
/// its value bits (all set = on), otherwise the `opt_ecc_en` fuse decides.
fn ecc_unit(reg: u32, value_bits: u32, override_bits: u32, opt_ecc_en: bool) -> bool {
    if reg & override_bits == override_bits {
        reg & value_bits == value_bits
    } else {
        opt_ecc_en
    }
}

/// `[nvgpu] gv11b_ecc_detect_enabled_units` (`gr.ecc.detect`), with
/// `gp10b_fuse_is_opt_ecc_enable` and `gp10b_fuse_is_opt_feature_override_disable`. Reads
/// in nvgpu order: `fuse_opt_ecc_en`, `fuse_opt_feature_fuses_override_disable`,
/// `gr_fecs_feature_override_ecc`, `gr_fecs_feature_override_ecc_1`.
pub fn detect_ecc_units<I: Io>(io: &mut I) -> Result<EccUnits, NvStatus> {
    let opt_ecc_en = gv11b_gr::gv11b_ecc_enabled(io)?;
    let override_disable = read(io, FUSE_OPT_FEATURE_FUSES_OVERRIDE_DISABLE)? != 0;
    let ecc = read(io, GR_FECS_FEATURE_OVERRIDE_ECC)?;
    let ecc_1 = read(io, GR_FECS_FEATURE_OVERRIDE_ECC_1)?;
    if override_disable {
        return Ok(EccUnits {
            sm_lrf: opt_ecc_en,
            sm_l1_data: opt_ecc_en,
            sm_l1_tag: opt_ecc_en,
            sm_icache: opt_ecc_en,
            ltc: opt_ecc_en,
            sm_cbu: opt_ecc_en,
        });
    }
    // `gr_fecs_feature_override_ecc{,_1}_*_v` / `_override_v` bit positions.
    Ok(EccUnits {
        sm_lrf: ecc_unit(ecc, 1 << 0, 1 << 3, opt_ecc_en),
        sm_l1_data: ecc_unit(ecc, 1 << 4, 1 << 7, opt_ecc_en),
        sm_l1_tag: ecc_unit(ecc, 1 << 8, 1 << 11, opt_ecc_en),
        // L0 and L1 icache: both override bits, then both value bits.
        sm_icache: ecc_unit(ecc_1, (1 << 0) | (1 << 2), (1 << 1) | (1 << 3), opt_ecc_en),
        ltc: ecc_unit(ecc, 1 << 12, 1 << 15, opt_ecc_en),
        sm_cbu: ecc_unit(ecc, 1 << 20, 1 << 23, opt_ecc_en),
    })
}

/// `[nvgpu] gr_gv11b_ecc_scrub_is_done`: for every GPC and each of its `gpc_tpc_count` TPCs,
/// poll the unicast control register until the scrub bits read back as their `_init_f`
/// value (0 for every GV11B unit). One 100-retry budget is shared by all TPCs.
fn ecc_scrub_is_done<I: Io>(
    io: &mut I,
    cfg: &Gv11bGrConfig,
    broadcast: u32,
    mask: u32,
) -> Result<(), NvStatus> {
    let mut timeout = Retries::new(SCRUB_RETRIES);
    let gpcs = (cfg.gpc_count as usize).min(MAX_GPCS);
    for (gpc, &tpcs) in cfg.gpc_tpc_count.iter().enumerate().take(gpcs) {
        let gpc_offset = GPC_STRIDE * gpc as u32;
        for tpc in 0..tpcs {
            let reg = gpc0_tpc_reg(broadcast, tpc) + gpc_offset;
            loop {
                if read(io, reg)? & mask == 0 {
                    break;
                }
                if timeout.expired() {
                    return Err(TIMEOUT);
                }
                io.delay_us(SCRUB_DELAY_US);
            }
        }
    }
    Ok(())
}

/// `[nvgpu] gv11b_gr_init_ecc_scrub_reg`: for each enabled SM unit in nvgpu order (LRF,
/// L1 data, L1 tag, CBU, ICACHE) write the scrub task bits to the broadcast control
/// register, then wait on every TPC. The first failing unit's status is returned.
pub fn ecc_scrub_reg<I: Io>(io: &mut I, cfg: &Gv11bGrConfig, units: EccUnits) -> NvStatus {
    // `GV11B_SM_ECC_CONTROL_REGS` is LRF, L1 data, L1 tag, CBU, ICACHE; the masks are the
    // `gr_pri_gpcs_tpcs_sm_*_ecc_control_scrub_*_task_f` values.
    let plan = [
        (units.sm_lrf, GV11B_SM_ECC_CONTROL_REGS[0], 0xff),
        (units.sm_l1_data, GV11B_SM_ECC_CONTROL_REGS[1], 0x3),
        (units.sm_l1_tag, GV11B_SM_ECC_CONTROL_REGS[2], 0x33),
        (units.sm_cbu, GV11B_SM_ECC_CONTROL_REGS[3], 0xf),
        (units.sm_icache, GV11B_SM_ECC_CONTROL_REGS[4], 0xf),
    ];
    for (enabled, broadcast, mask) in plan {
        if !enabled {
            continue;
        }
        io.write32(broadcast, mask);
        if let Err(st) = ecc_scrub_is_done(io, cfg, broadcast, mask) {
            return st;
        }
    }
    NvStatus::OK
}

// --- Zcull --------------------------------------------------------------------------------

/// `zcull_alloc_num` of `nvgpu_gr_zcull_init_hw`: `NUM_GPCS * NUM_TPC_PER_GPC`, plus its
/// remainder mod 8 when not a multiple of 8 (nvgpu's rounding, 4 -> 8 on GV11B).
const ZCULL_ALLOC_NUM: usize = if !MAX_TPCS.is_multiple_of(8) {
    MAX_TPCS + MAX_TPCS % 8
} else {
    MAX_TPCS
};

/// `[nvgpu] gv11b_gr_program_zcull_mapping`: eight 3-bit tiles per register, 4 bits apart.
fn program_zcull_mapping<I: Io>(io: &mut I, tiles: &[u32; ZCULL_ALLOC_NUM]) {
    for (i, chunk) in tiles.as_chunks::<8>().0.iter().enumerate() {
        let mut val = 0u32;
        for (j, &tile) in chunk.iter().enumerate() {
            val |= (tile & 0x7) << (4 * j);
        }
        io.write32(GR_GPCS_ZCULL_SM_IN_GPC_NUMBER_MAP + 4 * i as u32, val);
    }
}

/// `[nvgpu] gm20b_gr_init_zcull_hw` (`gr.zcull.init_zcull_hw`). Returns the zcull
/// `total_aliquots`. A GPC with fewer zcull banks than TPCs (and not the full
/// `GV11B_NUM_ZCULL_BANKS`) is `-EINVAL` in nvgpu, `GENERIC` here.
fn init_zcull_hw<I: Io>(io: &mut I, cfg: &Gv11bGrConfig) -> Result<u32, NvStatus> {
    let total_aliquots = read(io, GR_GPC0_ZCULL_TOTAL_RAM_SIZE)? & 0xffff;
    let gpcs = (cfg.gpc_count as usize).min(MAX_GPCS);
    let mut floorsweep = false;
    for gpc in 0..gpcs {
        let zcb = cfg.gpc_zcb_count[gpc];
        if zcb != GV11B_NUM_ZCULL_BANKS && zcb < cfg.gpc_tpc_count[gpc] {
            return Err(GENERIC);
        }
        if zcb != GV11B_NUM_ZCULL_BANKS && zcb != 0 {
            floorsweep = true;
        }
    }
    // ceil(sm_num_rcp_conservative__max / tpc_count); "sm_num" is the TPC count.
    let rcp_conserv = ZCULL_SM_NUM_RCP_CONSERVATIVE_MAX
        .checked_add(cfg.tpc_count.wrapping_sub(1))
        .and_then(|n| n.checked_div(cfg.tpc_count))
        .ok_or(GENERIC)?;
    for gpc in 0..gpcs {
        let offset = GPC_STRIDE * gpc as u32;
        let tiles_per_row = if floorsweep {
            GV11B_NUM_ZCULL_BANKS
        } else {
            cfg.gpc_tpc_count[gpc]
        };
        io.write32(
            GR_GPC0_ZCULL_RAM_ADDR + offset,
            ((cfg.map_row_offset & 0xf) << 8) | (tiles_per_row & 0xf),
        );
        io.write32(
            GR_GPC0_ZCULL_FS + offset,
            ((cfg.gpc_zcb_count[gpc] & 0xf) << 16) | (cfg.tpc_count & 0x1ff),
        );
        io.write32(GR_GPC0_ZCULL_SM_NUM_RCP + offset, rcp_conserv & 0xff_ffff);
    }
    io.write32(GR_GPCS_PPCS_WWDX_SM_NUM_RCP, rcp_conserv & 0xff_ffff);
    Ok(total_aliquots)
}

/// `[nvgpu] nvgpu_gr_zcull_init_hw`: per map tile, the running count of tiles already on
/// that GPC goes to the zcull SM-in-GPC map (`gv11b_gr_program_zcull_mapping`), then
/// `gm20b_gr_init_zcull_hw`. Returns the zcull `total_aliquots` nvgpu keeps for
/// `get_zcull_info`.
pub fn zcull_init_hw<I: Io>(io: &mut I, cfg: &Gv11bGrConfig) -> Result<u32, NvStatus> {
    let mut tiles = [0u32; ZCULL_ALLOC_NUM];
    let mut bank_counters = [0u32; ZCULL_ALLOC_NUM];
    let tpcs = (cfg.tpc_count as usize).min(MAX_TPCS);
    for (slot, &gpc) in tiles.iter_mut().zip(&cfg.map_tiles[..tpcs]) {
        let counter = bank_counters.get_mut(gpc as usize).ok_or(GENERIC)?;
        *slot = *counter;
        *counter += 1;
    }
    program_zcull_mapping(io, &tiles);
    init_zcull_hw(io, cfg)
}

// --- ZBC ----------------------------------------------------------------------------------

/// A ZBC color entry (`struct zbc_color_table`): DS values go to the SWDX table, L2 values
/// to the LTC clear values.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ZbcColor {
    pub format: u32,
    pub ds: [u32; 4],
    pub l2: [u32; 4],
}

/// A ZBC depth or stencil entry (`struct zbc_depth_table` / `zbc_stencil_table`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ZbcValue {
    pub format: u32,
    pub value: u32,
}

/// `GR_ZBC_SOLID_BLACK_COLOR_FMT`, `GR_ZBC_TRANSPARENT_BLACK_COLOR_FMT`,
/// `GR_ZBC_SOLID_WHITE_COLOR_FMT`, `GR_ZBC_Z_FMT_VAL_FP32`, `GR_ZBC_STENCIL_CLEAR_FMT_U8`
/// (`common/gr/zbc_priv.h`).
const ZBC_SOLID_BLACK: u32 = 0x28;
const ZBC_TRANSPARENT_BLACK: u32 = 0x1;
const ZBC_SOLID_WHITE: u32 = 0x2;
const ZBC_Z_FP32: u32 = 0x1;
const ZBC_STENCIL_U8: u32 = 0x1;
const FP32_ONE: u32 = 0x3f80_0000;

/// `[nvgpu] nvgpu_gr_zbc_load_default_sw_color_table`: opaque black, transparent black,
/// opaque white at indices 1, 2, 3.
pub const GV11B_ZBC_DEFAULT_COLOR: [ZbcColor; 3] = [
    ZbcColor {
        format: ZBC_SOLID_BLACK,
        ds: [0, 0, 0, FP32_ONE],
        l2: [0xff00_0000; 4],
    },
    ZbcColor {
        format: ZBC_TRANSPARENT_BLACK,
        ds: [0; 4],
        l2: [0; 4],
    },
    ZbcColor {
        format: ZBC_SOLID_WHITE,
        ds: [FP32_ONE; 4],
        l2: [u32::MAX; 4],
    },
];

/// `[nvgpu] nvgpu_gr_zbc_load_default_sw_depth_table`: 1.0 then 0.0 (FP32).
pub const GV11B_ZBC_DEFAULT_DEPTH: [ZbcValue; 2] = [
    ZbcValue {
        format: ZBC_Z_FP32,
        value: FP32_ONE,
    },
    ZbcValue {
        format: ZBC_Z_FP32,
        value: 0,
    },
];

/// `[nvgpu] nvgpu_gr_zbc_load_default_sw_stencil_table`: 0, 1, 0xff (U8).
pub const GV11B_ZBC_DEFAULT_STENCIL: [ZbcValue; 3] = [
    ZbcValue {
        format: ZBC_STENCIL_U8,
        value: 0,
    },
    ZbcValue {
        format: ZBC_STENCIL_U8,
        value: 1,
    },
    ZbcValue {
        format: ZBC_STENCIL_U8,
        value: 0xff,
    },
];

/// `[nvgpu] nvgpu_writel_loop`: write until the register reads back the value. nvgpu
/// loops without bound; this stops after `MAX_POLLS` attempts with `TIMEOUT`.
fn write_loop<I: Io>(io: &mut I, reg: u32, value: u32) -> Result<(), NvStatus> {
    for _ in 0..MAX_POLLS {
        io.write32(reg, value);
        if io.read32(reg) == value {
            return Ok(());
        }
    }
    Err(TIMEOUT)
}

/// The format-register update shared by `gp10b_gr_zbc_add_color`, `gp10b_gr_zbc_add_depth`
/// and `gv11b_gr_zbc_add_stencil`: four 7-bit formats per register at byte offset
/// `hw_index & !3`; color writes it with `nvgpu_writel_loop`, depth and stencil plainly.
fn zbc_set_format<I: Io>(
    io: &mut I,
    base: u32,
    hw_index: u32,
    format: u32,
    looped: bool,
) -> Result<(), NvStatus> {
    let reg = base + (hw_index & !3);
    let shift = (hw_index % 4) * 7;
    let v = (read(io, reg)? & !(0x7f << shift)) | (format << shift);
    if looped {
        write_loop(io, reg, v)
    } else {
        io.write32(reg, v);
        Ok(())
    }
}

/// `ltc_ltcs_ltss_dstg_zbc_index` = `index` (`_address_f`, 4 bits), as each
/// `*_ltc_set_zbc_*_entry` starts.
fn ltc_zbc_index<I: Io>(io: &mut I, index: u32) {
    io.write32(LTC_LTCS_LTSS_DSTG_ZBC_INDEX, index & 0xf);
}

/// `nvgpu_gr_zbc_update_color_reg`: `gm20b_ltc_set_zbc_color_entry` then
/// `gp10b_gr_zbc_add_color` (with the gv11b format register).
fn zbc_color<I: Io>(io: &mut I, index: u32, c: &ZbcColor) -> Result<(), NvStatus> {
    ltc_zbc_index(io, index);
    for (i, &v) in c.l2.iter().enumerate() {
        io.write32(LTC_LTCS_LTSS_DSTG_ZBC_COLOR_CLEAR_VALUE + 4 * i as u32, v);
    }
    let hw_index = index - 1;
    for (&base, &v) in GR_GPCS_SWDX_DSS_ZBC_COLOR_RGBA.iter().zip(&c.ds) {
        write_loop(io, base + 4 * hw_index, v)?;
    }
    zbc_set_format(io, GR_GPCS_SWDX_DSS_ZBC_C_FORMAT, hw_index, c.format, true)
}

/// `nvgpu_gr_zbc_update_depth_reg`: `gm20b_ltc_set_zbc_depth_entry` then
/// `gp10b_gr_zbc_add_depth` (with the gv11b format register).
fn zbc_depth<I: Io>(io: &mut I, index: u32, d: &ZbcValue) -> Result<(), NvStatus> {
    ltc_zbc_index(io, index);
    io.write32(LTC_LTCS_LTSS_DSTG_ZBC_DEPTH_CLEAR_VALUE, d.value);
    let hw_index = index - 1;
    io.write32(GR_GPCS_SWDX_DSS_ZBC_Z + 4 * hw_index, d.value);
    zbc_set_format(io, GR_GPCS_SWDX_DSS_ZBC_Z_FORMAT, hw_index, d.format, false)
}

/// `nvgpu_gr_zbc_update_stencil_reg`: `gv11b_ltc_set_zbc_stencil_entry` then
/// `gv11b_gr_zbc_add_stencil`.
fn zbc_stencil<I: Io>(io: &mut I, index: u32, s: &ZbcValue) -> Result<(), NvStatus> {
    ltc_zbc_index(io, index);
    io.write32(LTC_LTCS_LTSS_DSTG_ZBC_STENCIL_CLEAR_VALUE, s.value);
    let hw_index = index - 1;
    io.write32(GR_GPCS_SWDX_DSS_ZBC_S + 4 * hw_index, s.value);
    zbc_set_format(io, GR_GPCS_SWDX_DSS_ZBC_S_FORMAT, hw_index, s.format, false)
}

/// `[nvgpu] nvgpu_gr_zbc_load_table`: colors, depths, then (ZBC stencil supported on
/// GV11B) stencils, each from table index 1 (`NVGPU_GR_ZBC_STARTOF_TABLE`). A table with
/// more than `ZBC_TABLE_ENTRIES` entries is `INVALID_ARGUMENT`.
pub fn zbc_load_table<I: Io>(
    io: &mut I,
    colors: &[ZbcColor],
    depths: &[ZbcValue],
    stencils: &[ZbcValue],
) -> NvStatus {
    if colors.len() > ZBC_TABLE_ENTRIES
        || depths.len() > ZBC_TABLE_ENTRIES
        || stencils.len() > ZBC_TABLE_ENTRIES
    {
        return NvStatus::INVALID_ARGUMENT;
    }
    status((|| {
        for (index, c) in (1u32..).zip(colors) {
            zbc_color(io, index, c)?;
        }
        for (index, d) in (1u32..).zip(depths) {
            zbc_depth(io, index, d)?;
        }
        for (index, s) in (1u32..).zip(stencils) {
            zbc_stencil(io, index, s)?;
        }
        Ok(())
    })())
}

/// [`zbc_load_table`] with the table `nvgpu_gr_zbc_init` installs (no user entries yet).
pub fn zbc_load_default_table<I: Io>(io: &mut I) -> NvStatus {
    zbc_load_table(
        io,
        &GV11B_ZBC_DEFAULT_COLOR,
        &GV11B_ZBC_DEFAULT_DEPTH,
        &GV11B_ZBC_DEFAULT_STENCIL,
    )
}

// --- gr_init_setup_hw ---------------------------------------------------------------------

/// `[nvgpu] gr_init_setup_hw` on GV11B silicon, after the ctxsw falcons have booted. Steps
/// (the `Err` step number):
///
/// 1. `gv11b_gr_init_gpc_mmu` (`eng_config` is NULL on GV11B, skipped);
/// 2. `gm20b_gr_init_pes_vsc_stream`, `gm20b_priv_set_timeout_settings`,
///    `gv11b_gr_falcon_fecs_host_int_enable`, `gv11b_gr_intr_enable_hww_exceptions`,
///    `gv11b_gr_intr_enable_gpc_exceptions`, `gv11b_gr_intr_enable_exceptions(true)`;
/// 3. `gv11b_gr_init_ecc_scrub_reg` for the `ecc` units ([`detect_ecc_units`]);
/// 4. `nvgpu_gr_zcull_init_hw`;
/// 5. `nvgpu_gr_zbc_load_table` (default table) and `gv11b_gr_init_preemption_state`;
/// 6. `nvgpu_gr_fs_state_init` (`su_coalesce` / `lg_coalesce` are NULL on GV11B, skipped);
/// 7. `gm20b_gr_init_wait_idle` (errata 2557724 is GA100-only and
///    `set_sm_l1tag_surface_collector` is NULL on GV11B, skipped).
///
/// Returns the zcull `total_aliquots`.
pub fn setup_hw<I: Io>(
    io: &mut I,
    cfg: &Gv11bGrConfig,
    ecc: EccUnits,
) -> Result<u32, (u32, NvStatus)> {
    gv11b_gr::sync_gpc_mmu(io).map_err(|st| (1, st))?;
    step(2, pes_vsc_stream(io))?;
    set_ppriv_timeout_settings(io);
    fecs_host_int_enable(io);
    enable_hww_exceptions(io);
    enable_gpc_exceptions(io, cfg);
    enable_exceptions(io, cfg, true);
    step(3, ecc_scrub_reg(io, cfg, ecc))?;
    let total_aliquots = zcull_init_hw(io, cfg).map_err(|st| (4, st))?;
    let r: StepResult = step(5, zbc_load_default_table(io))
        .and_then(|()| step(5, gv11b_golden::preemption_state(io)))
        .and_then(|()| step(6, gv11b_golden::fs_state_init(io, cfg)))
        .and_then(|()| step(7, gv11b_golden::wait_idle(io, cfg.gr_engine_id)));
    r.map(|()| total_aliquots)
}

#[cfg(test)]
#[path = "gv11b_gr_init_tests.rs"]
mod tests;
