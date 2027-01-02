//! GV11B (Tegra194 Volta iGPU) GR golden-context creation.
//!
//! Stock RM 580 does not support GV11B, so this follows NVIDIA's GPL nvgpu driver
//! (L4T R35.6.5, `drivers/gpu/nvgpu`), which the user approved as the reference for GV11B
//! hardware sequences. `[nvgpu] <function>` names the ported function. HAL bindings are
//! those of `hal/init/hal_gv11b.c`; register offsets and field encodings come from the
//! header the bound HAL file includes (`hw_gr_gv11b.h` unless a gm20b/gp10b HAL is bound,
//! in which case that chip's header is named next to the value).
//!
//! Build configuration followed is the Linux L4T one (`Makefile`,
//! `Makefile.linux.configs`): `CONFIG_NVGPU_GRAPHICS`, `GFXP`, `CILP`, `DEBUGGER`,
//! `NON_FUSA`, `HAL_NON_FUSA` and `MIG` are compiled in; `GR_GOLDEN_CTX_VERIFICATION`
//! (safety builds only, `Makefile.shared.configs`), `SM_DIVERSITY` and `DGPU` are not.
//! `NVGPU_SUPPORT_MIG` is never enabled on GV11B, so every MIG-only branch is dead here.
//! The golden context is taken for a compute class without the GFXP flag (graphics
//! preemption WFI, no preemption ctxsw buffer), as the first compute channel creates it.
//!
//! Nothing here has run on GV11B silicon.

use super::gr_golden::{inst_block_word, GoldenOutcome, Io, GENERIC, TIMEOUT};
use super::gr_golden::{
    CWD_FS, FECS_CTXSW_RESET_CTL, FECS_MAILBOX0, FECS_MAILBOX0_CLEAR, FECS_METHOD_BIND,
    FECS_METHOD_DATA, FECS_METHOD_GOLDEN_SAVE, FECS_METHOD_PUSH, FE_BUNDLE_ADDR, FE_BUNDLE_CONFIG,
    FE_BUNDLE_DATA, FE_METHOD_ADDR, FE_METHOD_DATA, GPC_STRIDE, GR_CUR_CTX, GR_STATUS, PPC_STRIDE,
    TPC_STRIDE,
};
// RM-derived names in `gr_golden` for registers nvgpu names differently.
use super::gr_golden::{
    FE_CTXSW_HALT_REG as GR_FE_GO_IDLE_TIMEOUT, FE_CTXSW_USER_STATE as GR_FE_PWR_MODE,
    GPCS_ATTRIB_CB_BASE as GR_GPCS_TPCS_TEX_RM_CB_0,
    GPCS_ATTRIB_CB_SIZE as GR_GPCS_TPCS_TEX_RM_CB_1, GPCS_GCC_RM_PAGEPOOL as GR_GPCS_GCC_PAGEPOOL,
    GPCS_GCC_RM_PAGEPOOL_BASE as GR_GPCS_GCC_PAGEPOOL_BASE,
    GPCS_SWDX_RM_BUNDLE_CB_BASE as GR_GPCS_SWDX_BUNDLE_CB_BASE,
    GPCS_SWDX_RM_BUNDLE_CB_SIZE as GR_GPCS_SWDX_BUNDLE_CB_SIZE,
    GR_ACTIVITY_PENDING as GR_ENGINE_STATUS, GR_CLK_GATE_CTRL as GR_DEBUG_2,
    SCC_RM_BUNDLE_CB_BASE as GR_SCC_BUNDLE_CB_BASE, SCC_RM_BUNDLE_CB_SIZE as GR_SCC_BUNDLE_CB_SIZE,
    SCC_RM_PAGEPOOL as GR_SCC_PAGEPOOL, SCC_RM_PAGEPOOL_BASE as GR_SCC_PAGEPOOL_BASE,
};
use super::gr_netlist::Netlist;
use super::gv11b_gr::{self, read, rmw, status, EsrReportMasks};
use super::gv11b_gr::{
    CTA_SUBPARTITION_SKEW_DISABLE, CTA_SUBPARTITION_SKEW_MASK, GPCS_TPCS_CTA_SKEW_REG,
    GPCS_TPCS_RE_SUPPRESS_REG, GPCS_TPCS_SM_TEXIO_CONTROL, GR_DEBUG_0, RE_SUPPRESS_MASK,
    RE_SUPPRESS_VALUE, SCG_FORCE_SLOW_DRAIN_TPC, TEXIO_OOR_ADDR_CHECK_MASK,
    TEXIO_OOR_ARM_63_48_MATCH,
};
use super::gv11b_gr::{GV11B_GPC_COUNT, GV11B_PES_PER_GPC, GV11B_SM_PER_TPC, GV11B_TPC_PER_GPC};
use crate::mmu::ramin::Aperture;
use nv_rs_abi::NvStatus;

// --- Topology bounds (`hal_gv11b_litter.c` / `hw_proj_gv11b.h`) -----------------------

/// `GPU_LIT_NUM_GPCS`.
pub const MAX_GPCS: usize = GV11B_GPC_COUNT as usize;
/// `GPU_LIT_NUM_TPC_PER_GPC`.
pub const MAX_TPC_PER_GPC: usize = GV11B_TPC_PER_GPC as usize;
/// `GPU_LIT_NUM_PES_PER_GPC`.
pub const MAX_PES_PER_GPC: usize = GV11B_PES_PER_GPC as usize;
/// Logical TPCs `init_sm_id_table` can order (`NUM_GPCS * NUM_TPC_PER_GPC`); also the
/// `map_tile_count` of `nvgpu_gr_config_init_map_tiles`.
pub const MAX_TPCS: usize = MAX_GPCS * MAX_TPC_PER_GPC;

// --- Netlist region ids (`common/netlist/netlist_priv.h`) ------------------------------

pub const NETLIST_SW_BUNDLE_INIT: u32 = 4;
pub const NETLIST_SW_CTX_LOAD: u32 = 5;
pub const NETLIST_SW_NON_CTX_LOAD: u32 = 6;
pub const NETLIST_SW_METHOD_INIT: u32 = 7;
pub const NETLIST_SW_VEID_BUNDLE_INIT: u32 = 28;
pub const NETLIST_SW_NON_CTX_LOCAL_COMPUTE_LOAD: u32 = 48;
pub const NETLIST_SW_NON_CTX_LOCAL_GFX_LOAD: u32 = 49;
pub const NETLIST_SW_NON_CTX_GLOBAL_COMPUTE_LOAD: u32 = 50;
pub const NETLIST_SW_NON_CTX_GLOBAL_GFX_LOAD: u32 = 51;

// --- Registers ------------------------------------------------------------------------

/// `fifo_engine_status_r(i)` = `0x2640 + 8 * i` (`hw_fifo_gv11b.h`).
const FIFO_ENGINE_STATUS: u32 = 0x2640;
const TOP_NUM_GPCS: u32 = 0x2_2430;
const TOP_TPC_PER_GPC: u32 = 0x2_2434;
/// `fuse_status_opt_tpc_gpc_r(i)` = `0x21c38 + 4 * i`.
const FUSE_STATUS_OPT_TPC_GPC: u32 = 0x2_1c38;
const PRI_RINGMASTER_ENUM_LTC: u32 = 0x12_006c;
const PRI_RINGMASTER_ENUM_GPC: u32 = 0x12_0078;
const GR_GPC0_FS_GPC: u32 = 0x50_2608;
/// `gr_gpc0_gpm_pd_pes_tpc_id_mask_r(i)` = `0x500c30 + 4 * i`.
const GR_GPC0_GPM_PD_PES_TPC_ID_MASK: u32 = 0x50_0c30;

const GR_PIPE_BUNDLE_CONFIG_OVERRIDE_PIPE_MODE_ENABLED: u32 = 0x8000_0000;
/// `GR_GO_IDLE_BUNDLE` (`gr_init_gm20b.h`), compared with `gr_pipe_bundle_address_value_v`.
const GR_GO_IDLE_BUNDLE: u32 = 0xe100;
/// `gr_pipe_bundle_address_veid_f(v)` = `(v & 0x3f) << 20`.
const GR_PIPE_BUNDLE_ADDRESS_VEID_SHIFT: u32 = 20;
/// `gr_pri_fe_chip_def_info_max_veid_count_init_v()` (`gv11b_gr_init_get_max_subctx_count`).
pub const GV11B_MAX_SUBCTX: u32 = 0x40;
const GR_PRI_MME_SHADOW_RAM_INDEX_WRITE_TRIGGER: u32 = 0x8000_0000;
const GR_FE_GO_IDLE_TIMEOUT_COUNT_PROD: u32 = 0x1800;
const GR_FE_GO_IDLE_TIMEOUT_COUNT_DISABLED: u32 = 0;

/// `gr_fe_pwr_mode_req_send_f()`; `req_v(r)` is bit 4, `req_done_v()` is 0.
const GR_FE_PWR_MODE_REQ_SEND: u32 = 0x10;
const GR_FE_PWR_MODE_MODE_FORCE_ON: u32 = 0x2;
const GR_FE_PWR_MODE_MODE_AUTO: u32 = 0x0;
/// `gm20b_gr_init_override_context_reset`: halts disabled, engine resets disabled
/// (`0x10|0x20|0x40`), context resets enabled (`0`), then context resets disabled
/// (`0x100|0x200|0x400`) (`hw_gr_gm20b.h`).
const GR_FECS_CTXSW_RESET_CTL_CONTEXT_RESET: u32 = 0x70;
const GR_FECS_CTXSW_RESET_CTL_CONTEXT_RUN: u32 = 0x770;
/// `FECS_CTXSW_RESET_DELAY_US` (`gr_init_gm20b_fusa.c`).
const FECS_CTXSW_RESET_DELAY_US: u32 = 10;

/// `gr_gpcs_tpcs_sms_hww_global_esr_r()`.
const GR_GPCS_TPCS_SMS_HWW_GLOBAL_ESR: u32 = 0x41_9eb4;
const GR_GPC0_TPC0_SM0_HWW_WARP_ESR_REPORT_MASK: u32 = 0x50_4728;
const GR_GPC0_TPC0_SM0_HWW_GLOBAL_ESR_REPORT_MASK: u32 = 0x50_472c;
/// `get_sm_hww_warp_esr_report_mask()` (`gr_intr_gv11b_fusa.c`): stack_error,
/// api_stack_error, pc_wrap, misaligned_pc, pc_overflow, misaligned_reg,
/// illegal_instr_encoding, illegal_instr_param, oor_reg, oor_addr, misaligned_addr,
/// invalid_addr_space, invalid_const_addr_ldc, stack_overflow, mmu_fault, mmu_nack.
pub const GV11B_SM_HWW_WARP_ESR_REPORT_MASK: u32 = 0x2
    | 0x4
    | 0x10
    | 0x20
    | 0x40
    | 0x100
    | 0x200
    | 0x800
    | 0x2000
    | 0x4000
    | 0x8000
    | 0x1_0000
    | 0x4_0000
    | 0x40_0000
    | 0x80_0000
    | 0x400_0000;
/// `get_sm_hww_global_esr_report_mask()`: multiple_warp_errors, bpt_int, bpt_pause,
/// single_step_complete, error_in_trap.
pub const GV11B_SM_HWW_GLOBAL_ESR_REPORT_MASK: u32 = 0x4 | 0x10 | 0x20 | 0x40 | 0x100;

/// `gr_debug_2_gfxp_wfi_timeout_unit_m()`; `_usec_f()` is 0.
const GR_DEBUG_2_GFXP_WFI_TIMEOUT_UNIT: u32 = 1 << 27;

// Global context buffer commit (`hw_gr_gp10b.h` for the gp10b HALs).
/// `gr_scc_bundle_cb_size_div_256b__prod_v()` (gv11b `get_bundle_cb_default_size`).
const GR_SCC_BUNDLE_CB_SIZE_DIV_256B_PROD: u32 = 0x30;
/// `gr_scc_bundle_cb_size_div_256b_byte_granularity_v()`; also
/// `gr_scc_pagepool_total_pages_byte_granularity_v()`.
const GR_SCC_BYTE_GRANULARITY_256: u32 = 0x100;
/// `gr_scc_bundle_cb_size_div_256b_f(v)` / `gr_gpcs_swdx_bundle_cb_size_div_256b_f(v)` mask.
const GR_SCC_BUNDLE_CB_SIZE_DIV_256B_MASK: u32 = 0x7ff;
const GR_VALID_TRUE_BIT31: u32 = 0x8000_0000;
const GR_PD_AB_DIST_CFG0: u32 = 0x40_64c0;
const GR_PD_AB_DIST_CFG1: u32 = 0x40_64c4;
const GR_PD_AB_DIST_CFG2: u32 = 0x40_64c8;
/// gv11b `get_bundle_cb_token_limit` = `gr_pd_ab_dist_cfg2_token_limit_init_v()`.
const GR_PD_AB_DIST_CFG2_TOKEN_LIMIT_INIT: u32 = 0x380;
/// gv11b `get_min_gpm_fifo_depth` = `gr_pd_ab_dist_cfg2_state_limit_min_gpm_fifo_depths_v()`.
const GR_PD_AB_DIST_CFG2_STATE_LIMIT_MIN_GPM_FIFO_DEPTHS: u32 = 0x302;
/// `gr_pd_ab_dist_cfg2_state_limit_scc_bundle_granularity_v()` (gp10b).
const GR_PD_AB_DIST_CFG2_STATE_LIMIT_SCC_BUNDLE_GRANULARITY: u32 = 0x20;
const GR_PD_AB_DIST_CFG_FIELD_MASK: u32 = 0x1fff;
/// gp10b `pagepool_default_size` = `gr_scc_pagepool_total_pages_hwmax_value_v()`.
const GR_SCC_PAGEPOOL_TOTAL_PAGES_HWMAX_VALUE: u32 = 0x200;
/// `gr_scc_pagepool_total_pages_hwmax_v()`.
const GR_SCC_PAGEPOOL_TOTAL_PAGES_HWMAX: u32 = 0;
const GR_SCC_PAGEPOOL_TOTAL_PAGES_MASK: u32 = 0x3ff;
/// `gr_gpcs_setup_attrib_cb_base_r()` (gm20b HAL, same offset in gv11b).
const GR_GPCS_SETUP_ATTRIB_CB_BASE: u32 = 0x41_8810;
const GR_GPCS_TPCS_PE_PIN_CB_GLOBAL_BASE_ADDR: u32 = 0x41_9848;
const GR_GPCS_TPCS_MPC_VTG_CB_GLOBAL_BASE_ADDR: u32 = 0x41_9c2c;
/// `..._addr_39_12_f` / `..._v_f` mask of the three attribute CB base registers.
const GR_ATTRIB_CB_BASE_ADDR_MASK: u32 = 0x0fff_ffff;
/// `..._valid_true_f()` of the pe_pin and mpc_vtg CB base registers.
const GR_ATTRIB_CB_GLOBAL_VALID: u32 = 0x1000_0000;
const GR_ATTRIB_CB_BASE_ALIGN_BITS: u32 = 12;
/// `gr_gpcs_tpcs_tex_rm_cb_1_size_div_128b_granularity_f()`.
const GR_TEX_RM_CB_1_SIZE_GRANULARITY: u32 = 0x80;
const GR_TEX_RM_CB_1_SIZE_DIV_128B_MASK: u32 = 0x1f_ffff;
/// gv11b `gr_gpc0_ppc0_cbm_beta_cb_size_v_default_v()` (`get_attrib_cb_default_size`).
const GR_CBM_BETA_CB_SIZE_V_DEFAULT: u32 = 0x800;
/// gv11b `gr_gpc0_ppc0_cbm_alpha_cb_size_v_default_v()` (`get_alpha_cb_default_size`).
const GR_CBM_ALPHA_CB_SIZE_V_DEFAULT: u32 = 0x800;
/// gv11b `gr_gpc0_ppc0_cbm_beta_cb_size_v_f(~0)` / `alpha_cb_size_v_f(~0)`.
const GR_CBM_BETA_CB_SIZE_V_MAX: u32 = 0x3f_ffff;
const GR_CBM_ALPHA_CB_SIZE_V_MAX: u32 = 0xffff;
/// `gr_gpc0_ppc0_cbm_{beta,alpha}_cb_size_v_granularity_v()` (gv11b and gp10b).
const GR_CBM_CB_SIZE_V_GRANULARITY: u32 = 0x20;
const GR_DS_TGA_CONSTRAINTLOGIC_BETA: u32 = 0x40_5830;
const GR_DS_TGA_CONSTRAINTLOGIC_ALPHA: u32 = 0x40_585c;
/// `gr_pd_ab_dist_cfg1_max_output_granularity_v()` (gp10b).
const GR_PD_AB_DIST_CFG1_MAX_OUTPUT_GRANULARITY: u32 = 0x80;
const GR_PD_AB_DIST_CFG1_MAX_BATCHES_INIT: u32 = 0xffff;
const GR_GPC0_PPC0_CBM_BETA_CB_SIZE: u32 = 0x50_30c0;
const GR_GPC0_PPC0_CBM_ALPHA_CB_SIZE: u32 = 0x50_30e4;
const GR_GPC0_PPC0_CBM_BETA_STEADY_STATE_CB_SIZE: u32 = 0x50_30f0;
const GR_GPC0_PPC0_CBM_BETA_CB_OFFSET: u32 = 0x50_30f4;
const GR_GPC0_PPC0_CBM_ALPHA_CB_OFFSET: u32 = 0x50_30f8;
/// `gr_gpcs_swdx_tc_beta_cb_size_r(i)` = `0x418ea0 + 4 * i`; `_v_f` mask `0x3fffff`.
const GR_GPCS_SWDX_TC_BETA_CB_SIZE: u32 = 0x41_8ea0;

// `gv11b_gr_init_commit_global_timeslice`.
const GR_DS_DEBUG: u32 = 0x40_5800;
const GR_GPCS_TPCS_MPC_VTG_DEBUG: u32 = 0x41_9c00;
const GR_GPCS_TPCS_PE_VAF: u32 = 0x41_980c;
const GR_GPCS_TPCS_PES_VSC_VPC: u32 = 0x41_be08;
const GR_PD_AB_DIST_CFG0_TIMESLICE_ENABLE_EN: u32 = 0x8000_0000;
const GR_DS_DEBUG_TIMESLICE_MODE_ENABLE: u32 = 0x800_0000;
const GR_MPC_VTG_DEBUG_TIMESLICE_MODE_ENABLED: u32 = 0x8;
const GR_PE_VAF_FAST_MODE_SWITCH_TRUE: u32 = 0x10;
const GR_PES_VSC_VPC_FAST_MODE_SWITCH_TRUE: u32 = 0x4;

// `gv11b_gr_init_fs_state`.
const GR_GPCS_PPCS_CBM_DEBUG: u32 = 0x41_bec4;
/// `invalidate_alpha_m() | invalidate_beta_m()`; both `_disable_f()` are 0.
const GR_CBM_DEBUG_INVALIDATE_ALPHA_BETA: u32 = 0x3;
const GR_SCC_DEBUG: u32 = 0x40_8000;
/// `gr_scc_debug_pagepool_invalidates_m()` == `_disable_f()`.
const GR_SCC_DEBUG_PAGEPOOL_INVALIDATES_DISABLE: u32 = 0x200;
const GR_GPCS_SWDX_SPILL_UNIT: u32 = 0x41_8e9c;
/// `spill_buffer_cache_mgmt_mode_m()`; `_disabled_f()` is 0.
const GR_SWDX_SPILL_UNIT_CACHE_MGMT_MODE: u32 = 0x1_0000;
const GR_FECS_FEATURE_OVERRIDE_ECC: u32 = 0x40_9658;
const GR_BES_ZROP_SETTINGS: u32 = 0x40_8850;
const GR_BES_CROP_SETTINGS: u32 = 0x40_8958;
/// `gr_bes_{zrop,crop}_settings_num_active_ltcs_f(v)` mask.
const GR_BES_NUM_ACTIVE_LTCS_MASK: u32 = 0xf;

// Floorsweep state (`nvgpu_gr_fs_state_init` callees).
const GR_GPC0_TPC0_SM_CFG: u32 = 0x50_4608;
/// `gr_gpc0_gpm_pd_sm_id_r(i)` = `0x500c10 + 4 * i`.
const GR_GPC0_GPM_PD_SM_ID: u32 = 0x50_0c10;
const GR_GPC0_TPC0_PE_CFG_SMID: u32 = 0x50_4088;
/// `gr_pd_num_tpc_per_gpc_r(i)` = `0x406028 + 4 * i`, `__size_1_v()` = 4 (gm20b).
const GR_PD_NUM_TPC_PER_GPC: u32 = 0x40_6028;
const GR_PD_NUM_TPC_PER_GPC_SIZE: u32 = 4;
/// `gr_ds_num_tpc_per_gpc_r(i)` = `0x405870 + 4 * i` (gm20b).
const GR_DS_NUM_TPC_PER_GPC: u32 = 0x40_5870;
/// `gr_pd_dist_skip_table_r(i)` = `0x4064d0 + 4 * i`, `__size_1_v()` = 8 (gm20b).
const GR_PD_DIST_SKIP_TABLE: u32 = 0x40_64d0;
const GR_PD_DIST_SKIP_TABLE_SIZE: u32 = 8;
/// `gr_cwd_gpc_tpc_id_r(i)` = `0x405b60 + 4 * i`; `gpc0_f` = `(v & 0xf) << 4`,
/// `tpc0_f` = `v & 0xf`, `gpc0_s + tpc0_s` = 8.
const GR_CWD_GPC_TPC_ID: u32 = 0x40_5b60;
const GR_CWD_GPC_TPC_ID_BIT_STRIDE: u32 = 8;
/// `gr_cwd_sm_id_r(i)` = `0x405ba0 + 4 * i`, `__size_1_v()` = 16 (gv11b and gp10b).
const GR_CWD_SM_ID: u32 = 0x40_5ba0;
const GR_CWD_SM_ID_SIZE: usize = 16;
const GR_CRSTR_MAP_TABLE_CFG: u32 = 0x41_8bb8;
/// `gr_crstr_gpc_map_r(i)` = `0x418b08 + 4 * i`; `tileN_f` = `(v & 0x1f) << 5N`.
const GR_CRSTR_GPC_MAP: u32 = 0x41_8b08;
const GR_PPCS_WWDX_MAP_GPC_MAP: u32 = 0x41_bf00;
const GR_RSTR2D_GPC_MAP: u32 = 0x40_780c;
const GR_PPCS_WWDX_MAP_TABLE_CFG: u32 = 0x41_bfd0;
/// `gr_ppcs_wwdx_map_table_cfg_coeff_r(i)` = `0x41bfb0 + 4 * i`, `__size_1_v()` = 5.
const GR_PPCS_WWDX_MAP_TABLE_CFG_COEFF: u32 = 0x41_bfb0;
const GR_PPCS_WWDX_MAP_TABLE_CFG_COEFF_SIZE: u32 = 5;
const GR_RSTR2D_MAP_TABLE_CFG: u32 = 0x40_78bc;
/// `GR_TPCS_INFO_FOR_MAPREGISTER` (`gr_init_gv11b_fusa.c`).
const GR_TPCS_INFO_FOR_MAPREGISTER: usize = 6;

/// `gv11b_blcg_gr` (`hal/power_features/cg/gv11b_gating_reglist.c`): `(addr, prod)`,
/// loaded by `nvgpu_cg_blcg_gr_load_enable` when BLCG is enabled (`platform_gv11b_tegra.c`
/// sets `enable_blcg` and `can_blcg`).
pub const GV11B_BLCG_GR: [(u32, u32); 50] = [
    (0x0040_41f0, 0x0000_c646),
    (0x0040_9890, 0x0000_007f),
    (0x0040_98b0, 0x0000_007f),
    (0x0040_78c0, 0x0000_4242),
    (0x0040_6000, 0x0000_c444),
    (0x0040_5860, 0x0000_c242),
    (0x0040_590c, 0x0000_c444),
    (0x0040_8040, 0x0000_c444),
    (0x0040_7000, 0x4000_c242),
    (0x0040_5bf0, 0x0000_c444),
    (0x0041_a890, 0x0000_427f),
    (0x0041_a8b0, 0x0000_007f),
    (0x0041_8500, 0x0000_c244),
    (0x0041_8608, 0x0000_c242),
    (0x0041_8688, 0x0000_c242),
    (0x0041_8718, 0x0000_0042),
    (0x0041_8828, 0x0000_8444),
    (0x0041_8bbc, 0x0000_c242),
    (0x0041_8970, 0x0000_c242),
    (0x0041_8c70, 0x0000_c444),
    (0x0041_8cf0, 0x0000_c444),
    (0x0041_8d70, 0x0000_c444),
    (0x0041_8f0c, 0x0000_c444),
    (0x0041_8e0c, 0x0000_c444),
    (0x0041_9020, 0x0000_c242),
    (0x0041_9038, 0x0000_0042),
    (0x0041_8898, 0x0000_4242),
    (0x0041_9868, 0x0000_8243),
    (0x0041_9c70, 0x0000_c444),
    (0x0041_9c80, 0x0000_4045),
    (0x0041_9c88, 0x0000_4043),
    (0x0041_9c90, 0x0000_004a),
    (0x0041_9c98, 0x0000_0042),
    (0x0041_9ca0, 0x0000_0043),
    (0x0041_9ca8, 0x0000_0003),
    (0x0041_9cb0, 0x0000_0002),
    (0x0041_9a40, 0x0000_0242),
    (0x0041_9a48, 0x0000_0242),
    (0x0041_9a50, 0x0000_0242),
    (0x0041_9a58, 0x0000_0242),
    (0x0041_9a60, 0x0000_0202),
    (0x0041_9a68, 0x0000_0202),
    (0x0041_9a78, 0x0000_0242),
    (0x0041_9a80, 0x0000_0242),
    (0x0041_be28, 0x0000_8242),
    (0x0041_bfe8, 0x0000_c444),
    (0x0041_bed0, 0x0000_c444),
    (0x0040_8810, 0x0000_c242),
    (0x0040_8a80, 0x0000_c242),
    (0x0040_89a8, 0x0000_c242),
];

// --- Polling ----------------------------------------------------------------------------

/// Poll timing. nvgpu bounds its waits by time, not by iteration count: the
/// `wait_idle`/`wait_fe_idle`/FECS waits use `nvgpu_get_poll_timeout` (3000 ms on silicon)
/// with a sleep that starts at `POLL_DELAY_MIN_US` (10) and doubles to `POLL_DELAY_MAX_US`
/// (200); `fe_pwr_mode_force_on` retries `FE_PWR_MODE_TIMEOUT_MAX_US /
/// FE_PWR_MODE_TIMEOUT_DEFAULT_US` (2000 / 10) times with a fixed 10 us delay. A separate
/// helper from `gv11b_gr`'s fixed-delay single-register poll because `wait_idle` reads three
/// registers per attempt and the timing contract differs.
#[derive(Clone, Copy)]
struct Poll {
    first_us: u32,
    max_us: u32,
    budget_us: u32,
}

const POLL_SLEEP: Poll = Poll {
    first_us: 10,
    max_us: 200,
    budget_us: 3_000_000,
};
const POLL_FE_PWR_MODE: Poll = Poll {
    first_us: 10,
    max_us: 10,
    budget_us: 2000,
};

/// Calls `attempt` until it yields a value; `TIMEOUT` once `p.budget_us` has been waited.
fn poll<I: Io, T>(
    io: &mut I,
    p: Poll,
    mut attempt: impl FnMut(&mut I) -> Result<Option<T>, NvStatus>,
) -> Result<T, NvStatus> {
    let mut waited = 0u32;
    let mut delay = p.first_us;
    loop {
        if let Some(v) = attempt(io)? {
            return Ok(v);
        }
        if waited >= p.budget_us {
            return Err(TIMEOUT);
        }
        io.delay_us(delay);
        waited = waited.saturating_add(delay);
        delay = delay.saturating_mul(2).min(p.max_us);
    }
}

// --- Config -----------------------------------------------------------------------------

/// GR floorsweeping configuration, `struct nvgpu_gr_config` as `nvgpu_gr_config_init` and
/// `nvgpu_gr_config_init_map_tiles` fill it, plus the few non-config inputs the golden
/// path reads (`ltc_count`, SoC revision, ECC override, BLCG, GR engine id).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Gv11bGrConfig {
    /// `top_num_gpcs` (`gm20b_top_get_max_gpc_count`).
    pub max_gpc_count: u32,
    /// `pri_ringmaster_enum_gpc` (`gm20b_priv_ring_get_gpc_count`).
    pub gpc_count: u32,
    /// `top_tpc_per_gpc` (`gm20b_top_get_max_tpc_per_gpc_count`).
    pub max_tpc_per_gpc_count: u32,
    /// `max_gpc_count * max_tpc_per_gpc_count`.
    pub max_tpc_count: u32,
    /// Sum of `gpc_tpc_count`.
    pub tpc_count: u32,
    /// Sum of `gpc_ppc_count`.
    pub ppc_count: u32,
    /// `gr_gpc0_fs_gpc.num_available_tpcs` per GPC.
    pub gpc_tpc_count: [u32; MAX_GPCS],
    /// `~fuse_status_opt_tpc_gpc & ((1 << max_tpc_per_gpc) - 1)` per GPC.
    pub gpc_tpc_mask: [u32; MAX_GPCS],
    /// PES with at least one TPC, per GPC.
    pub gpc_ppc_count: [u32; MAX_GPCS],
    /// `gr_gpc0_fs_gpc.num_available_zculls` per GPC.
    pub gpc_zcb_count: [u32; MAX_GPCS],
    /// `gr_gpc0_gpm_pd_pes_tpc_id_mask(pes)` per `[pes][gpc]`.
    pub pes_tpc_mask: [[u32; MAX_GPCS]; MAX_PES_PER_GPC],
    /// Popcount of `pes_tpc_mask`.
    pub pes_tpc_count: [[u32; MAX_GPCS]; MAX_PES_PER_GPC],
    /// `gr_config_init_gpc_skip_mask` per GPC.
    pub gpc_skip_mask: [u32; MAX_GPCS],
    /// `nvgpu_gr_config_init_map_tiles`.
    pub map_tiles: [u8; MAX_TPCS],
    pub map_row_offset: u32,
    /// `pri_ringmaster_enum_ltc` read whole, as `gm20b_priv_ring_enum_ltc` does.
    pub ltc_count: u32,
    /// `nvgpu_is_soc_t194_a01` (Tegra chip revision, not a GPU register). Default `false`.
    pub soc_t194_a01: bool,
    /// `g->fecs_feature_override_ecc_val`; written only when non-zero. Default 0.
    pub fecs_feature_override_ecc_val: u32,
    /// `g->blcg_enabled && NVGPU_GPU_CAN_BLCG` (both set by the GV11B platform data).
    pub blcg_enabled: bool,
    /// `nvgpu_engine_get_gr_id` (GR is host engine 0 on GV11B; set from device info).
    pub gr_engine_id: u32,
}

/// `nvgpu_gr_config_get_gpc_ppc_count`, bounded by the PES arrays.
fn gpc_ppcs(cfg: &Gv11bGrConfig, gpc: usize) -> usize {
    (cfg.gpc_ppc_count[gpc] as usize).min(MAX_PES_PER_GPC)
}

fn bit(n: u32) -> u32 {
    1u32.checked_shl(n).unwrap_or(0)
}

pub(super) fn low_mask(bits: u32) -> u32 {
    bit(bits).wrapping_sub(1)
}

/// `gr_config_init_gpc_skip_mask`.
fn gpc_skip_mask(cfg: &Gv11bGrConfig, gpc: usize) -> u32 {
    let c0 = cfg.pes_tpc_count[0][gpc];
    let c1 = cfg.pes_tpc_count[1][gpc];
    let pes_tpc_cnt = c0.saturating_add(c1);
    let heavy = if c0 > c1 { 0 } else { 1 };
    if pes_tpc_cnt == 5 || (pes_tpc_cnt == 4 && c0 != c1) {
        let mask = cfg.pes_tpc_mask[heavy][gpc];
        mask ^ (mask & mask.wrapping_sub(1))
    } else {
        0
    }
}

/// `prime_set` of `nvgpu_gr_config_init_map_tiles`.
const PRIME_SET: [u32; 18] = [
    2, 3, 5, 7, 11, 13, 17, 19, 23, 29, 31, 37, 41, 43, 47, 53, 59, 61,
];

/// `nvgpu_gr_config_init_map_tiles`: `map_row_offset` and the GPC of each map tile.
fn init_map_tiles(cfg: &mut Gv11bGrConfig) {
    let tpc_count = cfg.tpc_count;
    cfg.map_row_offset = if tpc_count == 3 {
        2
    } else if tpc_count < 3 {
        1
    } else {
        PRIME_SET[1..]
            .iter()
            .copied()
            .find(|&p| !tpc_count.is_multiple_of(p))
            .unwrap_or(3)
    };
    match tpc_count {
        15 => cfg.map_row_offset = 6,
        14 => cfg.map_row_offset = 5,
        13 => cfg.map_row_offset = 2,
        11 => cfg.map_row_offset = 7,
        10 => cfg.map_row_offset = 6,
        7 | 5 => cfg.map_row_offset = 1,
        _ => {}
    }

    let gpc_count = (cfg.gpc_count as usize).min(MAX_GPCS);
    let mut sorted_num_tpcs = [0i32; MAX_GPCS];
    let mut sorted_to_unsorted = [0u8; MAX_GPCS];
    for gpc in 0..gpc_count {
        sorted_num_tpcs[gpc] = cfg.gpc_tpc_count[gpc] as i32;
        sorted_to_unsorted[gpc] = gpc as u8;
    }
    // Bubble sort, descending TPC count (stable for equal counts).
    let mut sorted = false;
    while !sorted {
        sorted = true;
        for gpc in 0..gpc_count.saturating_sub(1) {
            if sorted_num_tpcs[gpc + 1] > sorted_num_tpcs[gpc] {
                sorted = false;
                sorted_num_tpcs.swap(gpc, gpc + 1);
                sorted_to_unsorted.swap(gpc, gpc + 1);
            }
        }
    }
    let max_tpc = cfg.gpc_tpc_count[..gpc_count]
        .iter()
        .copied()
        .max()
        .unwrap_or(0) as i32;
    let product = gpc_count as i32 * max_tpc;
    let mul_factor = if product & 1 != 0 { 2 } else { 1 };
    let comm_denom = product * mul_factor;
    let mut init_frac = [0i32; MAX_GPCS];
    let mut run_err = [0i32; MAX_GPCS];
    for gpc in 0..gpc_count {
        let num_tpc = sorted_num_tpcs[gpc];
        init_frac[gpc] = num_tpc * gpc_count as i32 * mul_factor;
        let init_err = if num_tpc != 0 {
            gpc as i32 * max_tpc * mul_factor - comm_denom / 2
        } else {
            0
        };
        run_err[gpc] = init_frac[gpc] + init_err;
    }
    cfg.map_tiles = [0; MAX_TPCS];
    let mut mark = 0usize;
    let tiles = (tpc_count as usize).min(MAX_TPCS);
    // Each sweep places at least one tile while any GPC has TPCs; `comm_denom == 0`
    // means no TPC at all, where nvgpu's loop would not terminate.
    while mark < tiles && comm_denom != 0 {
        for gpc in 0..gpc_count {
            if run_err[gpc] * 2 >= comm_denom {
                if mark < tiles {
                    cfg.map_tiles[mark] = sorted_to_unsorted[gpc];
                }
                mark += 1;
                run_err[gpc] += init_frac[gpc] - comm_denom;
            } else {
                run_err[gpc] += init_frac[gpc];
            }
        }
    }
}

/// Reads the floorsweeping configuration like `nvgpu_gr_config_init` (+
/// `nvgpu_gr_config_init_map_tiles`) and the LTC count like `gv11b_init_ltc_support`.
/// `soc_t194_a01`, `fecs_feature_override_ecc_val` and `gr_engine_id` default to
/// `false`/0/0 and `blcg_enabled` to `true`; the caller overrides them when it knows better.
/// The PES floorsweep masks (`NVGPU_SUPPORT_PES_FS`) are not read: nvgpu only uses them
/// in interrupt handling.
pub fn read_config<I: Io>(io: &mut I) -> Result<Gv11bGrConfig, NvStatus> {
    let mut cfg = Gv11bGrConfig {
        blcg_enabled: true,
        ..Gv11bGrConfig::default()
    };
    cfg.max_gpc_count = read(io, TOP_NUM_GPCS)? & 0x1f;
    cfg.gpc_count = read(io, PRI_RINGMASTER_ENUM_GPC)? & 0x1f;
    if cfg.gpc_count == 0 {
        return Err(GENERIC);
    }
    cfg.max_tpc_per_gpc_count = read(io, TOP_TPC_PER_GPC)? & 0x1f;
    // Arrays are sized by the GV11B litter values; a larger part is not a GV11B.
    if cfg.gpc_count as usize > MAX_GPCS
        || cfg.max_gpc_count as usize > MAX_GPCS
        || cfg.gpc_count > cfg.max_gpc_count
        || cfg.max_tpc_per_gpc_count as usize > MAX_TPC_PER_GPC
    {
        return Err(GENERIC);
    }
    cfg.max_tpc_count = cfg.max_gpc_count * cfg.max_tpc_per_gpc_count;
    let gpcs = cfg.gpc_count as usize;
    for gpc in 0..gpcs {
        // `gm20b_gr_config_get_gpc_tpc_mask` via `gm20b_fuse_status_opt_tpc_gpc`.
        let fuse = read(io, FUSE_STATUS_OPT_TPC_GPC + 4 * gpc as u32)?;
        cfg.gpc_tpc_mask[gpc] = !fuse & low_mask(cfg.max_tpc_per_gpc_count);
    }
    for gpc in 0..gpcs {
        let gpc_base = GPC_STRIDE * gpc as u32;
        // `gm20b_gr_config_get_tpc_count_in_gpc` / `get_zcull_count_in_gpc`.
        let fs = read(io, GR_GPC0_FS_GPC + gpc_base)?;
        let tpcs = fs & 0x1f;
        if tpcs as usize > MAX_TPC_PER_GPC {
            return Err(GENERIC);
        }
        cfg.gpc_tpc_count[gpc] = tpcs;
        cfg.tpc_count += tpcs;
        cfg.gpc_zcb_count[gpc] = (fs >> 16) & 0x1f;
        // `gr_config_init_pes_tpc` via `gm20b_gr_config_get_pes_tpc_mask`.
        for pes in 0..MAX_PES_PER_GPC {
            let mask = read(
                io,
                GR_GPC0_GPM_PD_PES_TPC_ID_MASK + 4 * pes as u32 + gpc_base,
            )? & 0xff;
            let count = mask.count_ones();
            if count != 0 {
                cfg.gpc_ppc_count[gpc] += 1;
            }
            cfg.pes_tpc_count[pes][gpc] = count;
            cfg.pes_tpc_mask[pes][gpc] = mask;
        }
        cfg.ppc_count += cfg.gpc_ppc_count[gpc];
        cfg.gpc_skip_mask[gpc] = gpc_skip_mask(&cfg, gpc);
    }
    if cfg.tpc_count == 0 {
        return Err(GENERIC);
    }
    cfg.ltc_count = read(io, PRI_RINGMASTER_ENUM_LTC)?;
    init_map_tiles(&mut cfg);
    Ok(cfg)
}

// --- Global context buffers -------------------------------------------------------------

/// Byte sizes of the GV11B global GR context buffers (`gr_alloc_global_ctx_buffers`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Gv11bGlobalSizes {
    /// `gm20b_gr_init_get_global_ctx_cb_buffer_size`: bundle CB default size * 256.
    pub bundle_cb: u32,
    /// `gm20b_gr_init_get_global_ctx_pagepool_buffer_size`: gp10b default pages * 256.
    pub pagepool: u32,
    /// `gv11b_gr_init_get_global_attr_cb_size(tpc_count, max_tpc_count)` (beta + alpha).
    pub attrib_cb: u32,
}

/// GPU virtual addresses of the global context buffers, mapped in the scratch instance's
/// VA space (`NVGPU_GR_CTX_CIRCULAR_VA`, `_PAGEPOOL_VA`, `_ATTRIBUTE_VA`). Each buffer is
/// [`global_buffer_sizes`] bytes long.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Gv11bGlobalCtxVa {
    pub bundle_cb_va: u64,
    pub pagepool_va: u64,
    pub attrib_cb_va: u64,
}

/// `gv11b_gr_init_get_attrib_cb_size`.
fn attrib_cb_size(tpc_count: u32) -> u32 {
    GR_CBM_BETA_CB_SIZE_V_DEFAULT.min(
        GR_CBM_BETA_CB_SIZE_V_MAX
            .checked_div(tpc_count)
            .unwrap_or(0),
    )
}

/// `gv11b_gr_init_get_alpha_cb_size`.
fn alpha_cb_size(tpc_count: u32) -> u32 {
    GR_CBM_ALPHA_CB_SIZE_V_DEFAULT.min(
        GR_CBM_ALPHA_CB_SIZE_V_MAX
            .checked_div(tpc_count)
            .unwrap_or(0),
    )
}

/// Global context buffer sizes for `cfg`, computed as nvgpu does.
pub fn global_buffer_sizes(cfg: &Gv11bGrConfig) -> Gv11bGlobalSizes {
    let per_tpc = GR_CBM_CB_SIZE_V_GRANULARITY.saturating_mul(cfg.max_tpc_count);
    let attrib = attrib_cb_size(cfg.tpc_count)
        .saturating_mul(per_tpc)
        .saturating_add(alpha_cb_size(cfg.tpc_count).saturating_mul(per_tpc));
    Gv11bGlobalSizes {
        bundle_cb: GR_SCC_BUNDLE_CB_SIZE_DIV_256B_PROD * GR_SCC_BYTE_GRANULARITY_256,
        pagepool: GR_SCC_PAGEPOOL_TOTAL_PAGES_HWMAX_VALUE * GR_SCC_BYTE_GRANULARITY_256,
        attrib_cb: attrib.saturating_add(127) & !127,
    }
}

/// `nvgpu_gr_obj_ctx_commit_global_ctx_buffers(.., patch = false)`: pagepool
/// (`gp10b_gr_init_commit_global_pagepool`, `global_ctx = true`), bundle CB
/// (`gp10b_gr_init_commit_global_bundle_cb`), attribute CB
/// (`gv11b_gr_init_commit_global_attrib_cb` -> `gm20b_..`) and CB manager
/// (`gp10b_gr_init_commit_global_cb_manager`). GV11B has no `commit_rtv_cb` or
/// `commit_rops_crop_override`; `SM_DIVERSITY` is not built.
pub fn commit_global_ctx_buffers<I: Io>(io: &mut I, cfg: &Gv11bGrConfig, va: &Gv11bGlobalCtxVa) {
    let sizes = global_buffer_sizes(cfg);

    let pp_addr = (va.pagepool_va >> 8) as u32;
    let mut pp_size = sizes.pagepool / GR_SCC_BYTE_GRANULARITY_256;
    if pp_size == GR_SCC_PAGEPOOL_TOTAL_PAGES_HWMAX_VALUE {
        pp_size = GR_SCC_PAGEPOOL_TOTAL_PAGES_HWMAX;
    }
    io.write32(GR_SCC_PAGEPOOL_BASE, pp_addr);
    io.write32(
        GR_SCC_PAGEPOOL,
        (pp_size & GR_SCC_PAGEPOOL_TOTAL_PAGES_MASK) | GR_VALID_TRUE_BIT31,
    );
    io.write32(GR_GPCS_GCC_PAGEPOOL_BASE, pp_addr);
    io.write32(
        GR_GPCS_GCC_PAGEPOOL,
        pp_size & GR_SCC_PAGEPOOL_TOTAL_PAGES_MASK,
    );

    let cb_addr = (va.bundle_cb_va >> 8) as u32;
    let cb_size = (GR_SCC_BUNDLE_CB_SIZE_DIV_256B_PROD & GR_SCC_BUNDLE_CB_SIZE_DIV_256B_MASK)
        | GR_VALID_TRUE_BIT31;
    io.write32(GR_SCC_BUNDLE_CB_BASE, cb_addr);
    io.write32(GR_SCC_BUNDLE_CB_SIZE, cb_size);
    io.write32(GR_GPCS_SWDX_BUNDLE_CB_BASE, cb_addr);
    io.write32(GR_GPCS_SWDX_BUNDLE_CB_SIZE, cb_size);
    let state_limit = (GR_SCC_BUNDLE_CB_SIZE_DIV_256B_PROD * GR_SCC_BYTE_GRANULARITY_256
        / GR_PD_AB_DIST_CFG2_STATE_LIMIT_SCC_BUNDLE_GRANULARITY)
        .min(GR_PD_AB_DIST_CFG2_STATE_LIMIT_MIN_GPM_FIFO_DEPTHS);
    io.write32(
        GR_PD_AB_DIST_CFG2,
        (GR_PD_AB_DIST_CFG2_TOKEN_LIMIT_INIT & GR_PD_AB_DIST_CFG_FIELD_MASK)
            | ((state_limit & GR_PD_AB_DIST_CFG_FIELD_MASK) << 16),
    );

    let attrib_addr = (va.attrib_cb_va >> GR_ATTRIB_CB_BASE_ALIGN_BITS) as u32;
    let attrib_field = attrib_addr & GR_ATTRIB_CB_BASE_ADDR_MASK;
    io.write32(
        GR_GPCS_SETUP_ATTRIB_CB_BASE,
        attrib_field | GR_VALID_TRUE_BIT31,
    );
    io.write32(
        GR_GPCS_TPCS_PE_PIN_CB_GLOBAL_BASE_ADDR,
        attrib_field | GR_ATTRIB_CB_GLOBAL_VALID,
    );
    io.write32(
        GR_GPCS_TPCS_MPC_VTG_CB_GLOBAL_BASE_ADDR,
        attrib_field | GR_ATTRIB_CB_GLOBAL_VALID,
    );
    // gv11b repeats the mpc_vtg write after the gm20b body, then programs the TEX RM CB.
    io.write32(
        GR_GPCS_TPCS_MPC_VTG_CB_GLOBAL_BASE_ADDR,
        attrib_field | GR_ATTRIB_CB_GLOBAL_VALID,
    );
    io.write32(GR_GPCS_TPCS_TEX_RM_CB_0, attrib_addr);
    io.write32(
        GR_GPCS_TPCS_TEX_RM_CB_1,
        ((sizes.attrib_cb / GR_TEX_RM_CB_1_SIZE_GRANULARITY) & GR_TEX_RM_CB_1_SIZE_DIV_128B_MASK)
            | GR_VALID_TRUE_BIT31,
    );

    commit_global_cb_manager(io, cfg);
}

/// `gp10b_gr_init_commit_global_cb_manager` (graphics preemption WFI: the attribute
/// chunk is `attrib_cb_size`, the cache init `attrib_cb_default_size`).
fn commit_global_cb_manager<I: Io>(io: &mut I, cfg: &Gv11bGrConfig) {
    let attrib_default = GR_CBM_BETA_CB_SIZE_V_DEFAULT;
    let alpha_default = GR_CBM_ALPHA_CB_SIZE_V_DEFAULT;
    let attrib_size = attrib_cb_size(cfg.tpc_count);
    let alpha_size = alpha_cb_size(cfg.tpc_count);
    io.write32(GR_DS_TGA_CONSTRAINTLOGIC_BETA, attrib_default);
    io.write32(GR_DS_TGA_CONSTRAINTLOGIC_ALPHA, alpha_default);
    let max_output =
        alpha_default * GR_CBM_CB_SIZE_V_GRANULARITY / GR_PD_AB_DIST_CFG1_MAX_OUTPUT_GRANULARITY;
    io.write32(
        GR_PD_AB_DIST_CFG1,
        ((max_output & 0xffff) << 16) | GR_PD_AB_DIST_CFG1_MAX_BATCHES_INIT,
    );
    let mut alpha_offset = 0u32;
    let mut attrib_offset = cfg.tpc_count.saturating_mul(alpha_size);
    for gpc in 0..(cfg.gpc_count as usize).min(MAX_GPCS) {
        let gpc_base = GPC_STRIDE * gpc as u32;
        let pes_base = GV11B_PES_PER_GPC * gpc as u32;
        for (ppc, counts) in cfg.pes_tpc_count[..gpc_ppcs(cfg, gpc)].iter().enumerate() {
            let pes_tpcs = counts[gpc];
            let base = gpc_base + PPC_STRIDE * ppc as u32;
            let beta = attrib_default.saturating_mul(pes_tpcs);
            let alpha = alpha_default.saturating_mul(pes_tpcs);
            let steady = attrib_default.saturating_mul(pes_tpcs);
            io.write32(GR_GPC0_PPC0_CBM_BETA_CB_SIZE + base, beta);
            io.write32(GR_GPC0_PPC0_CBM_BETA_CB_OFFSET + base, attrib_offset);
            io.write32(GR_GPC0_PPC0_CBM_BETA_STEADY_STATE_CB_SIZE + base, steady);
            attrib_offset = attrib_offset.saturating_add(attrib_size.saturating_mul(pes_tpcs));
            io.write32(GR_GPC0_PPC0_CBM_ALPHA_CB_SIZE + base, alpha);
            io.write32(GR_GPC0_PPC0_CBM_ALPHA_CB_OFFSET + base, alpha_offset);
            alpha_offset = alpha_offset.saturating_add(alpha_size.saturating_mul(pes_tpcs));
            io.write32(
                GR_GPCS_SWDX_TC_BETA_CB_SIZE + 4 * (ppc as u32 + pes_base),
                steady & GR_CBM_BETA_CB_SIZE_V_MAX,
            );
        }
    }
}

/// `gv11b_gr_init_commit_global_timeslice` (direct writes: `patch_write(.., NULL, .., false)`).
fn commit_global_timeslice<I: Io>(io: &mut I) -> Result<(), NvStatus> {
    let pd_ab_dist_cfg0 = read(io, GR_PD_AB_DIST_CFG0)?;
    let ds_debug = read(io, GR_DS_DEBUG)?;
    let mpc_vtg_debug = read(io, GR_GPCS_TPCS_MPC_VTG_DEBUG)?;
    let pe_vaf = read(io, GR_GPCS_TPCS_PE_VAF)?;
    let pe_vsc_vpc = read(io, GR_GPCS_TPCS_PES_VSC_VPC)?;
    io.write32(
        GR_GPCS_TPCS_PE_VAF,
        pe_vaf | GR_PE_VAF_FAST_MODE_SWITCH_TRUE,
    );
    io.write32(
        GR_GPCS_TPCS_PES_VSC_VPC,
        pe_vsc_vpc | GR_PES_VSC_VPC_FAST_MODE_SWITCH_TRUE,
    );
    io.write32(
        GR_PD_AB_DIST_CFG0,
        pd_ab_dist_cfg0 | GR_PD_AB_DIST_CFG0_TIMESLICE_ENABLE_EN,
    );
    io.write32(
        GR_GPCS_TPCS_MPC_VTG_DEBUG,
        mpc_vtg_debug | GR_MPC_VTG_DEBUG_TIMESLICE_MODE_ENABLED,
    );
    io.write32(GR_DS_DEBUG, ds_debug | GR_DS_DEBUG_TIMESLICE_MODE_ENABLE);
    Ok(())
}

// --- Floorsweep state (`nvgpu_gr_fs_state_init`) -----------------------------------------

/// `gv11b_gr_init_fs_state`: nvgpu's full function in its own order, interleaving the A01,
/// ECC and LTC writes.
fn gv11b_fs_state<I: Io>(io: &mut I, cfg: &Gv11bGrConfig) -> Result<(), NvStatus> {
    rmw(
        io,
        GPCS_TPCS_SM_TEXIO_CONTROL,
        TEXIO_OOR_ADDR_CHECK_MASK,
        TEXIO_OOR_ARM_63_48_MATCH,
    )?;
    if cfg.soc_t194_a01 {
        // T194 A01: no CBM alpha/beta invalidates, no SCC pagepool invalidates, no SWDX
        // spill buffer cache management.
        rmw(
            io,
            GR_GPCS_PPCS_CBM_DEBUG,
            GR_CBM_DEBUG_INVALIDATE_ALPHA_BETA,
            0,
        )?;
        rmw(
            io,
            GR_SCC_DEBUG,
            GR_SCC_DEBUG_PAGEPOOL_INVALIDATES_DISABLE,
            GR_SCC_DEBUG_PAGEPOOL_INVALIDATES_DISABLE,
        )?;
        rmw(
            io,
            GR_GPCS_SWDX_SPILL_UNIT,
            GR_SWDX_SPILL_UNIT_CACHE_MGMT_MODE,
            0,
        )?;
    }
    rmw(
        io,
        GPCS_TPCS_RE_SUPPRESS_REG,
        RE_SUPPRESS_MASK,
        RE_SUPPRESS_VALUE,
    )?;
    if cfg.fecs_feature_override_ecc_val != 0 {
        io.write32(
            GR_FECS_FEATURE_OVERRIDE_ECC,
            cfg.fecs_feature_override_ecc_val,
        );
    }
    rmw(
        io,
        GR_DEBUG_0,
        SCG_FORCE_SLOW_DRAIN_TPC,
        SCG_FORCE_SLOW_DRAIN_TPC,
    )?;
    io.write32(
        GR_BES_ZROP_SETTINGS,
        cfg.ltc_count & GR_BES_NUM_ACTIVE_LTCS_MASK,
    );
    io.write32(
        GR_BES_CROP_SETTINGS,
        cfg.ltc_count & GR_BES_NUM_ACTIVE_LTCS_MASK,
    );
    rmw(
        io,
        GPCS_TPCS_CTA_SKEW_REG,
        CTA_SUBPARTITION_SKEW_MASK,
        CTA_SUBPARTITION_SKEW_DISABLE,
    )
}

/// Logical TPC order from `gv100_gr_config_init_sm_id_table`: entry `i` is the
/// (GPC, TPC) of global TPC `i`; SMs `2i` and `2i + 1` belong to it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SmIdTable {
    pub gpc: [u8; MAX_TPCS],
    pub tpc: [u8; MAX_TPCS],
    /// `tpc_count`.
    pub tpcs: u32,
}

impl SmIdTable {
    /// `nvgpu_gr_config_get_no_of_sm`: `sm_count_per_tpc * tpc_count`.
    pub const fn no_of_sm(&self) -> u32 {
        self.tpcs * GV11B_SM_PER_TPC
    }

    /// `(gpc_index, tpc_index, global_tpc_index)` of `sm_id`.
    fn sm(&self, sm_id: u32) -> (u32, u32, u32) {
        let global = sm_id / GV11B_SM_PER_TPC;
        let i = global as usize;
        (u32::from(self.gpc[i]), u32::from(self.tpc[i]), global)
    }
}

/// Inputs of `gr_gv100_scg_estimate_perf` for one candidate (GPC, TPC) removal.
struct ScgCandidate<'a> {
    gpc_tpc_mask: &'a [u32; MAX_GPCS],
    disable_gpc: usize,
    disable_tpc: u32,
}

/// `gr_gv100_scg_estimate_perf` (with `gr_gr100_find_perf_reduction_rate_gpc`,
/// `gr_gv100_remove_logical_tpc`, `gr_gv100_calc_valid_pes`, `gr_gv100_scg_calculate_perf`).
fn scg_estimate_perf(cfg: &Gv11bGrConfig, c: &ScgCandidate<'_>) -> Result<u32, NvStatus> {
    const SCALE: u32 = 512;
    let gpc_count = (cfg.gpc_count as usize).min(MAX_GPCS);
    let mut num_tpc_gpc = [0u32; MAX_GPCS];
    let mut min_pix_perf = SCALE;
    let mut max_tpc_gpc = 0u32;
    let mut scg_num_pes = 0u32;
    let mut average_tpcs = 0u32;
    let mut removed_gpc = false;
    let mut removed_pes = false;
    for gpc in 0..gpc_count {
        let mut mask = c.gpc_tpc_mask[gpc];
        if gpc == c.disable_gpc && mask & bit(c.disable_tpc) != 0 {
            if removed_gpc {
                return Err(GENERIC);
            }
            mask &= !bit(c.disable_tpc);
            removed_gpc = true;
        }
        num_tpc_gpc[gpc] = mask.count_ones();
        average_tpcs += num_tpc_gpc[gpc];
        max_tpc_gpc = max_tpc_gpc.max(num_tpc_gpc[gpc]);
        let tpc_cnt = cfg.gpc_tpc_count[gpc];
        if tpc_cnt == 0 {
            return Err(GENERIC);
        }
        min_pix_perf = min_pix_perf.min(SCALE * num_tpc_gpc[gpc] / tpc_cnt);
        for masks in &cfg.pes_tpc_mask[..gpc_ppcs(cfg, gpc)] {
            let mut pes_mask = masks[gpc] & c.gpc_tpc_mask[gpc];
            if gpc == c.disable_gpc && pes_mask & bit(c.disable_tpc) != 0 {
                if removed_pes {
                    return Err(GENERIC);
                }
                pes_mask &= !bit(c.disable_tpc);
                removed_pes = true;
            }
            if pes_mask != 0 {
                scg_num_pes += 1;
            }
        }
    }
    if !removed_gpc || !removed_pes {
        return Err(GENERIC);
    }
    if max_tpc_gpc == 0 {
        return Ok(0);
    }
    let average_tpcs = SCALE * average_tpcs / gpc_count as u32;
    let scg_world_perf = (SCALE * scg_num_pes)
        .checked_div(cfg.ppc_count)
        .ok_or(GENERIC)?;
    let mut deviation = 0u32;
    for &n in &num_tpc_gpc[..gpc_count] {
        deviation += average_tpcs.abs_diff(SCALE * n);
    }
    deviation /= gpc_count as u32;
    let norm_tpc_deviation = deviation / max_tpc_gpc;
    let tpc_balance = SCALE.checked_sub(norm_tpc_deviation).ok_or(GENERIC)?;
    if tpc_balance > SCALE || scg_world_perf > SCALE || min_pix_perf > SCALE {
        return Err(GENERIC);
    }
    Ok((1024 * 1024) * min_pix_perf + 1024 * scg_world_perf + tpc_balance)
}

/// `gv100_gr_config_init_sm_id_table` (`gr_gv100_scg_estimate_perf_for_all_gpc_tpc`):
/// repeatedly removes the TPC whose loss costs the least SCG performance (ties go to the
/// last candidate); the removal order is the logical TPC order.
pub fn init_sm_id_table(cfg: &Gv11bGrConfig) -> Result<SmIdTable, NvStatus> {
    let gpc_count = (cfg.gpc_count as usize).min(MAX_GPCS);
    let mut gpc_tpc_mask = [0u32; MAX_GPCS];
    for (gpc, mask) in gpc_tpc_mask.iter_mut().enumerate().take(gpc_count) {
        for masks in &cfg.pes_tpc_mask[..gpc_ppcs(cfg, gpc)] {
            *mask |= masks[gpc];
        }
    }
    let tpcs = cfg.tpc_count;
    if tpcs == 0 || tpcs as usize > MAX_TPCS {
        return Err(GENERIC);
    }
    let mut table = SmIdTable {
        tpcs,
        ..SmIdTable::default()
    };
    for gtpc in 0..tpcs as usize {
        let mut max_perf = 0u32;
        let mut found = false;
        for gpc in 0..gpc_count {
            // Physical TPC ids span the whole mask: a floorswept part need not report them
            // compacted below its TPC count.
            for tpc in 0..u32::BITS {
                if gpc_tpc_mask[gpc] & bit(tpc) == 0 {
                    continue;
                }
                let perf = scg_estimate_perf(
                    cfg,
                    &ScgCandidate {
                        gpc_tpc_mask: &gpc_tpc_mask,
                        disable_gpc: gpc,
                        disable_tpc: tpc,
                    },
                )?;
                if perf >= max_perf {
                    max_perf = perf;
                    found = true;
                    table.gpc[gtpc] = gpc as u8;
                    table.tpc[gtpc] = tpc as u8;
                }
            }
        }
        // Fewer TPCs in the masks than the TPC count: no order exists for the rest.
        if !found {
            return Err(GENERIC);
        }
        let gpc = usize::from(table.gpc[gtpc]);
        gpc_tpc_mask[gpc] &= !bit(u32::from(table.tpc[gtpc]));
    }
    Ok(table)
}

/// `gv11b_gr_init_get_nonpes_aware_tpc`.
pub fn nonpes_aware_tpc(cfg: &Gv11bGrConfig, gpc: usize, tpc: u32) -> Result<u32, NvStatus> {
    let ppcs = gpc_ppcs(cfg, gpc);
    let mut tpc_new = 0u32;
    let mut pes = 0usize;
    while pes < ppcs {
        if cfg.pes_tpc_mask[pes][gpc] & bit(tpc) != 0 {
            break;
        }
        tpc_new += cfg.pes_tpc_count[pes][gpc];
        pes += 1;
    }
    // nvgpu asserts `pes < pe_count_per_gpc` when reading the mask.
    let pes_mask = *cfg
        .pes_tpc_mask
        .get(pes)
        .and_then(|m| m.get(gpc))
        .ok_or(GENERIC)?;
    Ok(tpc_new + (bit(tpc).wrapping_sub(1) & pes_mask).count_ones())
}

/// `gv11b_gr_init_sm_id_numbering` (direct writes).
fn sm_id_numbering<I: Io>(
    io: &mut I,
    cfg: &Gv11bGrConfig,
    gpc: u32,
    tpc: u32,
    global_tpc: u32,
) -> Result<(), NvStatus> {
    let gpc_offset = GPC_STRIDE * gpc;
    let tpc = nonpes_aware_tpc(cfg, gpc as usize, tpc)?;
    let offset = gpc_offset + TPC_STRIDE * tpc;
    io.write32(GR_GPC0_TPC0_SM_CFG + offset, global_tpc & 0xffff);
    io.write32(
        GR_GPC0_GPM_PD_SM_ID + 4 * tpc + gpc_offset,
        global_tpc & 0xff,
    );
    io.write32(GR_GPC0_TPC0_PE_CFG_SMID + offset, global_tpc & 0xffff);
    Ok(())
}

/// `gv11b_gr_init_sm_id_config` (direct writes; `tpc_sm_id` sized by the gp10b
/// `gr_cwd_sm_id__size_1_v()`).
fn sm_id_config<I: Io>(io: &mut I, table: &SmIdTable) -> Result<(), NvStatus> {
    let last_tpc = table.tpcs.checked_sub(1).ok_or(GENERIC)?;
    let no_of_sm = table.no_of_sm();
    let mut tpc_sm_id = [0u32; GR_CWD_SM_ID_SIZE];
    for i in 0..=last_tpc / 4 {
        let mut reg = 0u32;
        for j in 0..4u32 {
            let tpc_id = (i << 2) + j;
            let sm_id = tpc_id * GV11B_SM_PER_TPC;
            if sm_id >= no_of_sm {
                break;
            }
            let (gpc, tpc, _) = table.sm(sm_id);
            let bits = ((gpc & 0xf) << 4) | (tpc & 0xf);
            reg |= bits << (j * GR_CWD_GPC_TPC_ID_BIT_STRIDE);
            let index = (GV11B_GPC_COUNT * ((tpc & 4) >> 2) + gpc) as usize;
            let slot = tpc_sm_id.get_mut(index).ok_or(GENERIC)?;
            *slot |= tpc_id << ((tpc & 3) * GR_CWD_GPC_TPC_ID_BIT_STRIDE);
        }
        io.write32(GR_CWD_GPC_TPC_ID + 4 * i, reg);
    }
    for (i, &v) in tpc_sm_id.iter().enumerate() {
        io.write32(GR_CWD_SM_ID + 4 * i as u32, v);
    }
    Ok(())
}

/// `nvgpu_gr_config_get_gpc_tpc_count` (0 past `gpc_count`).
fn gpc_tpc_count(cfg: &Gv11bGrConfig, gpc: u32) -> u32 {
    if gpc < cfg.gpc_count {
        cfg.gpc_tpc_count.get(gpc as usize).copied().unwrap_or(0)
    } else {
        0
    }
}

/// `gm20b_gr_init_pd_tpc_per_gpc`.
fn pd_tpc_per_gpc<I: Io>(io: &mut I, cfg: &Gv11bGrConfig) {
    for reg in 0..GR_PD_NUM_TPC_PER_GPC_SIZE {
        let mut v = 0u32;
        for k in 0..8u32 {
            v |= (gpc_tpc_count(cfg, reg * 8 + k) & 0xf) << (4 * k);
        }
        io.write32(GR_PD_NUM_TPC_PER_GPC + 4 * reg, v);
        io.write32(GR_DS_NUM_TPC_PER_GPC + 4 * reg, v);
    }
}

/// `gv11b_gr_init_rop_mapping`.
fn rop_mapping<I: Io>(io: &mut I, cfg: &Gv11bGrConfig) {
    let tpc_count = cfg.tpc_count;
    let table_cfg = (cfg.map_row_offset & 0xff) | ((tpc_count & 0xff) << 8);
    io.write32(GR_CRSTR_MAP_TABLE_CFG, table_cfg);
    let mut num_tpcs = MAX_TPCS;
    let mapregs = MAX_TPCS.div_ceil(GR_TPCS_INFO_FOR_MAPREGISTER);
    for mapreg in 0..mapregs {
        let base = mapreg * GR_TPCS_INFO_FOR_MAPREGISTER;
        let mut map = 0u32;
        let mut offset = 0usize;
        while offset < GR_TPCS_INFO_FOR_MAPREGISTER && num_tpcs > 0 {
            let tile = cfg.map_tiles.get(base + offset).copied().unwrap_or(0);
            map |= (u32::from(tile) & 0x1f) << (5 * offset);
            num_tpcs -= 1;
            offset += 1;
        }
        let r = 4 * mapreg as u32;
        io.write32(GR_CRSTR_GPC_MAP + r, map);
        io.write32(GR_PPCS_WWDX_MAP_GPC_MAP + r, map);
        io.write32(GR_RSTR2D_GPC_MAP + r, map);
    }
    io.write32(GR_PPCS_WWDX_MAP_TABLE_CFG, table_cfg);
    let mut j = 1u32;
    for i in 0..GR_PPCS_WWDX_MAP_TABLE_CFG_COEFF_SIZE {
        let mut coeff = 0u32;
        for k in 0..4u32 {
            let m = bit(j + k).checked_rem(tpc_count).unwrap_or(0);
            coeff |= (m & 0xff) << (8 * k);
        }
        io.write32(GR_PPCS_WWDX_MAP_TABLE_CFG_COEFF + 4 * i, coeff);
        j += 4;
    }
    io.write32(GR_RSTR2D_MAP_TABLE_CFG, table_cfg);
}

/// `gm20b_gr_init_pd_skip_table_gpc` (the written flag stays set once any group has a
/// non-zero skip mask, as in nvgpu).
fn pd_skip_table_gpc<I: Io>(io: &mut I, cfg: &Gv11bGrConfig) {
    let mut skip = 0u32;
    for group in 0..GR_PD_DIST_SKIP_TABLE_SIZE {
        for k in 0..4u32 {
            let gpc = group * 4 + k;
            let mask = if gpc < cfg.gpc_count {
                cfg.gpc_skip_mask.get(gpc as usize).copied().unwrap_or(0)
            } else {
                0
            };
            if mask & 0xff != 0 {
                skip = 1;
            }
        }
        io.write32(GR_PD_DIST_SKIP_TABLE + 4 * group, skip);
    }
}

/// `nvgpu_gr_fs_state_init`: `gv11b_gr_init_fs_state`, SM table, per-SM numbering,
/// PD/DS TPC counts, ROP mapping and PD skip table (graphics build), `cwd_fs`
/// (`gm20b_gr_init_cwd_gpcs_tpcs_num`; `tpc_fs_mask_user` is 0) and the CWD SM id tables.
/// nvgpu runs this in `gr_init_setup_hw` and again inside golden creation.
pub fn fs_state_init<I: Io>(io: &mut I, cfg: &Gv11bGrConfig) -> NvStatus {
    status(fs_state(io, cfg))
}

fn fs_state<I: Io>(io: &mut I, cfg: &Gv11bGrConfig) -> Result<(), NvStatus> {
    gv11b_fs_state(io, cfg)?;
    let table = init_sm_id_table(cfg)?;
    for sm_id in 0..table.no_of_sm() {
        let (gpc, tpc, global) = table.sm(sm_id);
        sm_id_numbering(io, cfg, gpc, tpc, global)?;
    }
    pd_tpc_per_gpc(io, cfg);
    rop_mapping(io, cfg);
    pd_skip_table_gpc(io, cfg);
    io.write32(
        CWD_FS,
        (cfg.gpc_count & 0xff) | ((cfg.tpc_count & 0xff) << 8),
    );
    sm_id_config(io, &table)
}

// --- Netlist lists ----------------------------------------------------------------------

/// The netlist lists golden creation and `gr_init_prepare_hw_impl` replay. `av` lists are
/// 8-byte `(addr, value)` pairs, `aiv` lists 12-byte `(addr, index, value)` triples, both
/// little-endian; a trailing partial entry is ignored (`count = len / sizeof(entry)`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Gv11bNetlistLists<'a> {
    /// Region 4, av.
    pub sw_bundle_init: &'a [u8],
    /// Region 5, aiv.
    pub sw_ctx_load: &'a [u8],
    /// Region 6, av.
    pub sw_non_ctx_load: &'a [u8],
    /// Region 7, av.
    pub sw_method_init: &'a [u8],
    /// Region 28, av.
    pub sw_veid_bundle_init: &'a [u8],
    /// Regions 48..=51, av (empty when the netlist has none).
    pub sw_non_ctx_local_compute_load: &'a [u8],
    pub sw_non_ctx_local_gfx_load: &'a [u8],
    pub sw_non_ctx_global_compute_load: &'a [u8],
    pub sw_non_ctx_global_gfx_load: &'a [u8],
}

impl<'a> Gv11bNetlistLists<'a> {
    /// Picks the lists out of a parsed netlist; an absent region is an empty list.
    pub fn from_netlist(net: &Netlist<'a>) -> Self {
        let region = |id: u32| net.get(id).map_or(&[][..], |r| r.bytes);
        Self {
            sw_bundle_init: region(NETLIST_SW_BUNDLE_INIT),
            sw_ctx_load: region(NETLIST_SW_CTX_LOAD),
            sw_non_ctx_load: region(NETLIST_SW_NON_CTX_LOAD),
            sw_method_init: region(NETLIST_SW_METHOD_INIT),
            sw_veid_bundle_init: region(NETLIST_SW_VEID_BUNDLE_INIT),
            sw_non_ctx_local_compute_load: region(NETLIST_SW_NON_CTX_LOCAL_COMPUTE_LOAD),
            sw_non_ctx_local_gfx_load: region(NETLIST_SW_NON_CTX_LOCAL_GFX_LOAD),
            sw_non_ctx_global_compute_load: region(NETLIST_SW_NON_CTX_GLOBAL_COMPUTE_LOAD),
            sw_non_ctx_global_gfx_load: region(NETLIST_SW_NON_CTX_GLOBAL_GFX_LOAD),
        }
    }
}

/// `(addr, value)` entries of an av list.
fn av(list: &[u8]) -> impl Iterator<Item = (u32, u32)> + '_ {
    list.as_chunks::<8>()
        .0
        .iter()
        .map(|e| (crate::le::u32(e, 0), crate::le::u32(e, 4)))
}

/// `(addr, value)` entries of an aiv list (the index is unused by these loaders).
fn aiv(list: &[u8]) -> impl Iterator<Item = (u32, u32)> + '_ {
    list.as_chunks::<12>()
        .0
        .iter()
        .map(|e| (crate::le::u32(e, 0), crate::le::u32(e, 8)))
}

fn write_av<I: Io>(io: &mut I, list: &[u8]) {
    for (addr, value) in av(list) {
        io.write32(addr, value);
    }
}

/// The netlist part of `gr_init_prepare_hw_impl`: `sw_non_ctx_load`, then
/// `nvgpu_gr_init_reset_enable_hw_non_ctx_local` (compute, gfx) and `.._global`
/// (compute, gfx). nvgpu runs it at GR enable, before the ctxsw falcons boot.
pub fn load_non_ctx<I: Io>(io: &mut I, lists: &Gv11bNetlistLists<'_>) {
    write_av(io, lists.sw_non_ctx_load);
    write_av(io, lists.sw_non_ctx_local_compute_load);
    write_av(io, lists.sw_non_ctx_local_gfx_load);
    write_av(io, lists.sw_non_ctx_global_compute_load);
    write_av(io, lists.sw_non_ctx_global_gfx_load);
}

// --- HAL leaves -------------------------------------------------------------------------

/// `gm20b_gr_init_wait_idle`: idle once the GR engine's host context status is invalid,
/// or neither `gr_engine_status` busy nor ctxsw in progress. Differs from
/// `gr_golden::wait_gr_idle` (RM polls `GR_CUR_CTX`/`PMC_ENABLE`/`0x40060c`).
pub fn wait_idle<I: Io>(io: &mut I, gr_engine_id: u32) -> NvStatus {
    let engine_status = FIFO_ENGINE_STATUS.wrapping_add(gr_engine_id.wrapping_mul(8));
    status(poll(io, POLL_SLEEP, |io| {
        // fmodel only latches the engine status on a gr_status read; the value is unused.
        let _ = io.read32(GR_STATUS);
        let eng = read(io, engine_status)?;
        let gr_busy = read(io, GR_ENGINE_STATUS)? & 1 != 0;
        let ctxsw_active = eng & 0x8000 != 0;
        // `fifo_engine_status_ctx_status_v`: valid 1, ctxsw_load 5, save 6, switch 7.
        let ctx_status_invalid = !matches!((eng >> 13) & 7, 1 | 5 | 6 | 7);
        Ok((ctx_status_invalid || (!gr_busy && !ctxsw_active)).then_some(()))
    }))
}

/// `gm20b_gr_init_wait_fe_idle`: `gr_status.fe_method_lower` (bit 2) clear.
fn wait_fe_idle<I: Io>(io: &mut I) -> NvStatus {
    status(poll(io, POLL_SLEEP, |io| {
        Ok((read(io, GR_STATUS)? & 4 == 0).then_some(()))
    }))
}

/// `gm20b_gr_init_fe_pwr_mode_force_on`.
fn fe_pwr_mode_force_on<I: Io>(io: &mut I, force_on: bool) -> NvStatus {
    let mode = if force_on {
        GR_FE_PWR_MODE_MODE_FORCE_ON
    } else {
        GR_FE_PWR_MODE_MODE_AUTO
    };
    io.write32(GR_FE_PWR_MODE, GR_FE_PWR_MODE_REQ_SEND | mode);
    status(poll(io, POLL_FE_PWR_MODE, |io| {
        Ok((read(io, GR_FE_PWR_MODE)? & GR_FE_PWR_MODE_REQ_SEND == 0).then_some(()))
    }))
}

/// `gm20b_gr_init_override_context_reset`. Unlike RM's `_nv031734rm`
/// (`gr_golden::ctxsw_reset`), nvgpu does not force the FECS/GPCCS/BE clocks and waits
/// 10 us after each write.
fn override_context_reset<I: Io>(io: &mut I) {
    io.write32(FECS_CTXSW_RESET_CTL, GR_FECS_CTXSW_RESET_CTL_CONTEXT_RESET);
    io.delay_us(FECS_CTXSW_RESET_DELAY_US);
    let _ = io.read32(FECS_CTXSW_RESET_CTL);
    io.write32(FECS_CTXSW_RESET_CTL, GR_FECS_CTXSW_RESET_CTL_CONTEXT_RUN);
    io.delay_us(FECS_CTXSW_RESET_DELAY_US);
    let _ = io.read32(FECS_CTXSW_RESET_CTL);
}

/// `gm20b_gr_falcon_submit_fecs_method_op` + `gm20b_gr_falcon_ctx_wait_ucode` for the
/// `GR_IS_UCODE_OP_AND` methods (bind pointer, WFI golden save): done when
/// `mailbox0 & ok`, failed when `mailbox0 & fail` (the fail test runs second and wins).
/// RM (`gr_golden::fecs_bind_with_aperture`) instead waits for exact mailbox values.
fn fecs_ctrl_and<I: Io>(
    io: &mut I,
    method: u32,
    data: u32,
    clear: u32,
    ok: u32,
    fail: u32,
) -> NvStatus {
    io.write32(FECS_MAILBOX0_CLEAR, clear);
    io.write32(FECS_METHOD_DATA, data);
    io.write32(FECS_METHOD_PUSH, method & 0xfff);
    status(poll(io, POLL_SLEEP, |io| {
        let mb = read(io, FECS_MAILBOX0)?;
        if mb & fail != 0 {
            return Err(GENERIC);
        }
        Ok((mb & ok != 0).then_some(()))
    }))
}

/// `NVGPU_GR_FALCON_METHOD_ADDRESS_BIND_PTR`: clear `0x30`, ok `0x10`, fail `0x20`.
fn fecs_bind<I: Io>(io: &mut I, data: u32) -> NvStatus {
    fecs_ctrl_and(io, FECS_METHOD_BIND, data, 0x30, 0x10, 0x20)
}

/// `NVGPU_GR_FALCON_METHOD_GOLDEN_IMAGE_SAVE`: clear `0x3`, ok `0x1`, fail `0x2`.
fn fecs_golden_save<I: Io>(io: &mut I, data: u32) -> NvStatus {
    fecs_ctrl_and(io, FECS_METHOD_GOLDEN_SAVE, data, 0x3, 0x1, 0x2)
}

/// `gv11b_gr_intr_set_hww_esr_report_mask`: keep the `sw_ctx_load` defaults read from
/// GPC0/TPC0/SM0, clear the global ESR, then OR in the GV11B report masks.
pub fn set_hww_esr_report_mask<I: Io>(io: &mut I) -> NvStatus {
    status((|| {
        let warp = read(io, GR_GPC0_TPC0_SM0_HWW_WARP_ESR_REPORT_MASK)?;
        let global = read(io, GR_GPC0_TPC0_SM0_HWW_GLOBAL_ESR_REPORT_MASK)?;
        io.write32(GR_GPCS_TPCS_SMS_HWW_GLOBAL_ESR, u32::MAX);
        gv11b_gr::set_sm_hww_esr_report_masks(
            io,
            EsrReportMasks {
                warp: warp | GV11B_SM_HWW_WARP_ESR_REPORT_MASK,
                global: global | GV11B_SM_HWW_GLOBAL_ESR_REPORT_MASK,
            },
        );
        Ok(())
    })())
}

/// `gv11b_gr_init_preemption_state`: GFXP WFI timeout unit = microseconds.
pub fn preemption_state<I: Io>(io: &mut I) -> NvStatus {
    status(rmw(io, GR_DEBUG_2, GR_DEBUG_2_GFXP_WFI_TIMEOUT_UNIT, 0))
}

/// `gv11b_blcg_gr_load_gating_prod(g, true)`.
fn blcg_gr_load_gating_prod<I: Io>(io: &mut I) {
    for &(addr, prod) in &GV11B_BLCG_GR {
        io.write32(addr, prod);
    }
}

/// `gm20b_gr_init_pipe_mode_override`.
fn pipe_mode_override<I: Io>(io: &mut I, enable: bool) {
    let v = if enable {
        GR_PIPE_BUNDLE_CONFIG_OVERRIDE_PIPE_MODE_ENABLED
    } else {
        0
    };
    io.write32(FE_BUNDLE_CONFIG, v);
}

/// `gv11b_gr_init_fe_go_idle_timeout`.
fn fe_go_idle_timeout<I: Io>(io: &mut I, enable: bool) {
    let v = if enable {
        GR_FE_GO_IDLE_TIMEOUT_COUNT_PROD
    } else {
        GR_FE_GO_IDLE_TIMEOUT_COUNT_DISABLED
    };
    io.write32(GR_FE_GO_IDLE_TIMEOUT, v);
}

/// `gm20b_gr_init_load_sw_bundle_init` (the non-verification build; MIG off so every
/// bundle is allowed). After a GO_IDLE bundle nvgpu waits for GR idle and then, like
/// after every bundle, for FE idle; RM's `gr_golden` replay waits for one or the other.
fn load_sw_bundle_init<I: Io>(io: &mut I, list: &[u8], gr_engine_id: u32) -> NvStatus {
    let mut last = 0u32;
    for (i, (addr, value)) in av(list).enumerate() {
        if i == 0 || last != value {
            io.write32(FE_BUNDLE_DATA, value);
            last = value;
        }
        io.write32(FE_BUNDLE_ADDR, addr);
        if addr & 0xffff == GR_GO_IDLE_BUNDLE {
            let st = wait_idle(io, gr_engine_id);
            if st != NvStatus::OK {
                return st;
            }
        }
        let st = wait_fe_idle(io);
        if st != NvStatus::OK {
            return st;
        }
    }
    NvStatus::OK
}

/// `gv11b_gr_init_load_sw_veid_bundle` + `gv11b_gr_init_write_bundle_veid_state`. A
/// non-GO_IDLE bundle goes to all `GV11B_MAX_SUBCTX` VEIDs with an FE-idle wait after
/// each. nvgpu keeps only the last wait's status; here the first failed wait ends the
/// replay, so a later success cannot hide it and a stuck FE costs one wait budget, not 64.
fn load_sw_veid_bundle<I: Io>(io: &mut I, list: &[u8], gr_engine_id: u32) -> NvStatus {
    let mut last = 0u32;
    for (i, (addr, value)) in av(list).enumerate() {
        if i == 0 || last != value {
            io.write32(FE_BUNDLE_DATA, value);
            last = value;
        }
        let st = if addr & 0xffff == GR_GO_IDLE_BUNDLE {
            io.write32(FE_BUNDLE_ADDR, addr);
            wait_idle(io, gr_engine_id)
        } else {
            let mut st = NvStatus::OK;
            for veid in 0..GV11B_MAX_SUBCTX {
                io.write32(
                    FE_BUNDLE_ADDR,
                    addr | ((veid & 0x3f) << GR_PIPE_BUNDLE_ADDRESS_VEID_SHIFT),
                );
                st = wait_fe_idle(io);
                if st != NvStatus::OK {
                    break;
                }
            }
            st
        };
        if st != NvStatus::OK {
            return st;
        }
    }
    NvStatus::OK
}

/// `gm20b_gr_init_load_method_init`: every entry (no class filter with MIG off, unlike
/// RM's `_nv041172rm` filter in `gr_golden`), shadow RAM index with the write trigger.
fn load_method_init<I: Io>(io: &mut I, list: &[u8]) {
    let mut last = 0u32;
    for (i, (addr, value)) in av(list).enumerate() {
        if i == 0 || value != last {
            io.write32(FE_METHOD_DATA, value);
            last = value;
        }
        io.write32(
            FE_METHOD_ADDR,
            GR_PRI_MME_SHADOW_RAM_INDEX_WRITE_TRIGGER | addr,
        );
    }
}

/// `nvgpu_gr_obj_ctx_alloc_sw_bundle`.
fn alloc_sw_bundle<I: Io>(
    io: &mut I,
    lists: &Gv11bNetlistLists<'_>,
    gr_engine_id: u32,
) -> NvStatus {
    pipe_mode_override(io, true);
    let st = load_sw_bundle_init(io, lists.sw_bundle_init, gr_engine_id);
    if st != NvStatus::OK {
        pipe_mode_override(io, false);
        return st;
    }
    let st = load_sw_veid_bundle(io, lists.sw_veid_bundle_init, gr_engine_id);
    if st != NvStatus::OK {
        pipe_mode_override(io, false);
        return st;
    }
    pipe_mode_override(io, false);
    wait_idle(io, gr_engine_id)
}

// --- Golden creation --------------------------------------------------------------------

/// A failed golden step: the [`GoldenOutcome::step`] number and its status.
pub type StepResult = Result<(), (u32, NvStatus)>;

pub(super) fn step(n: u32, st: NvStatus) -> StepResult {
    if st == NvStatus::OK {
        Ok(())
    } else {
        Err((n, st))
    }
}

/// `nvgpu_gr_obj_ctx_init_hw_state` (steps 1-3).
pub fn init_hw_state<I: Io>(
    io: &mut I,
    inst_block_phys: u64,
    aperture: Aperture,
    lists: &Gv11bNetlistLists<'_>,
    cfg: &Gv11bGrConfig,
) -> StepResult {
    step(1, fe_pwr_mode_force_on(io, true))?;
    override_context_reset(io);
    step(1, fe_pwr_mode_force_on(io, false))?;
    // `gm20b_gr_falcon_get_fecs_current_ctx_data` is the same word as RM's operand.
    step(2, fecs_bind(io, inst_block_word(inst_block_phys, aperture)))?;
    // nvgpu overwrites this status before testing it.
    let _ = wait_idle(io, cfg.gr_engine_id);
    // The netlist parser bounds each region, not each register offset: an entry the
    // register path rejects fails the step instead of leaving a hole in the golden image.
    for (addr, value) in aiv(lists.sw_ctx_load) {
        io.write32_checked(addr, value).map_err(|st| (3, st))?;
    }
    step(3, set_hww_esr_report_mask(io))?;
    step(3, preemption_state(io))?;
    if cfg.blcg_enabled {
        blcg_gr_load_gating_prod(io);
    }
    step(3, wait_idle(io, cfg.gr_engine_id))
}

/// `nvgpu_gr_obj_ctx_commit_hw_state` (steps 4-6): FE go-idle timeout off, global
/// buffers, timeslice, floorsweep state, SW bundles, go-idle back on, method init.
pub fn commit_hw_state<I: Io>(
    io: &mut I,
    lists: &Gv11bNetlistLists<'_>,
    cfg: &Gv11bGrConfig,
    va: &Gv11bGlobalCtxVa,
) -> StepResult {
    fe_go_idle_timeout(io, false);
    commit_global_ctx_buffers(io, cfg, va);
    // A PRI fault on a timeslice readback leaves through the restore path.
    let r = commit_global_timeslice(io)
        .map_err(|st| (4, st))
        .and_then(|()| step(4, fs_state_init(io, cfg)))
        .and_then(|()| step(5, wait_idle(io, cfg.gr_engine_id)))
        .and_then(|()| step(5, alloc_sw_bundle(io, lists, cfg.gr_engine_id)));
    // `restore_fe_go_idle` on failure; the success path restores it too.
    fe_go_idle_timeout(io, true);
    r?;
    load_method_init(io, lists.sw_method_init);
    step(6, wait_idle(io, cfg.gr_engine_id))
}

/// `nvgpu_gr_obj_ctx_save_golden_ctx` (step 8): FECS WFI golden save of the bound
/// instance. The caller then copies `golden image size` bytes out of the context buffer.
pub fn save_golden_ctx<I: Io>(io: &mut I, inst_block_phys: u64, aperture: Aperture) -> NvStatus {
    fecs_golden_save(io, inst_block_word(inst_block_phys, aperture))
}

/// `gm20b_gr_falcon_set_current_ctx_invalid`.
pub fn set_current_ctx_invalid<I: Io>(io: &mut I) {
    io.write32(GR_CUR_CTX, 0);
}

/// `nvgpu_gr_obj_ctx_alloc_golden_ctx_image`, in nvgpu order. `GoldenOutcome::step` is
/// where it stopped:
///
/// 1. FE power mode force-on, context reset pulse, FE power mode auto;
/// 2. FECS bind of `inst_block_phys`;
/// 3. `sw_ctx_load`, SM ESR report masks, preemption state, BLCG, GR idle;
/// 4. FE go-idle timeout off, global buffers, timeslice, floorsweep state;
/// 5. GR idle, `sw_bundle_init` + `sw_veid_bundle_init` under pipe-mode override;
/// 6. FE go-idle timeout on, `sw_method_init`, GR idle;
/// 7. `before_save` (the caller's `nvgpu_gr_ctx_init_zcull`: L2 flush with invalidate,
///    then `zcull` = no_ctxsw and `zcull_ptr` = 0 in the context image);
/// 8. FECS WFI golden save;
/// 9. done: `GR_CUR_CTX` set invalid.
///
/// The instance block must already hold the PDB and the GR context pointer, and the
/// global buffers must be mapped at `va`; see the module report for the memory side.
pub fn create_golden<I: Io>(
    io: &mut I,
    inst_block_phys: u64,
    aperture: Aperture,
    lists: &Gv11bNetlistLists<'_>,
    cfg: &Gv11bGrConfig,
    va: &Gv11bGlobalCtxVa,
    before_save: impl FnOnce(&mut I) -> NvStatus,
) -> GoldenOutcome {
    let r = init_hw_state(io, inst_block_phys, aperture, lists, cfg)
        .and_then(|()| commit_hw_state(io, lists, cfg, va))
        .and_then(|()| step(7, before_save(io)))
        .and_then(|()| step(8, save_golden_ctx(io, inst_block_phys, aperture)));
    let (step_no, st) = match r {
        Ok(()) => {
            set_current_ctx_invalid(io);
            (9, NvStatus::OK)
        }
        Err(e) => e,
    };
    GoldenOutcome {
        status: st,
        step: step_no,
        fecs_mailbox0: io.read32_diag(FECS_MAILBOX0),
        gr_status: io.read32_diag(GR_STATUS),
        // From the FECS bind (step 2) on, a failure leaves the scratch context loaded: nothing
        // here unloads it, so the caller resets GR before releasing the scratch state.
        unload_failed: st != NvStatus::OK && step_no >= 2,
    }
}

#[cfg(test)]
#[path = "gv11b_golden_tests.rs"]
mod tests;
