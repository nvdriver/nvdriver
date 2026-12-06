//! Direct bring-up level 9: with the protected regions set by OBJACR Load,
//! the Graphics load, the light-secure PMU start, the PMU's INIT message, the
//! region and bootstrap requests for SEC2, FECS and GPCCS, their starts as
//! far as "FECS ready" and the context size queries; then the teardown in
//! the original's unload order.
//!
//! The level is nested in the lower ones through their hooks:
//!
//! ```text
//! level 6 host load                         fifo_bringup (`Between`)
//!   OBJACR Load                             acr_bringup (`WhileLoaded`)
//!     PMU InitLocked fills                  pmu_bar2
//!     Graphics InitLocked and StateLoad     gr_bringup (`WhileLoaded`)
//!       PMU Load                            pmu_ls_start over pmu_bar2
//!       INIT through the interrupt service  pmu_irq_service, pmu_fbq
//!       OBJSEC2 Load                        falcon_ls_start (region, bootstrap 7)
//!       FECS and GPCCS start, sizes         gr_fecs_start, falcon_ls_start
//!       OBJSEC2 Unload                      falcon_ls_start
//!     Graphics StateUnload                  gr_unload (FECS, GPCCS unload)
//!     PMU Unload                            pmu_unload (detach on the HPQ)
//!   OBJACR Unload                           acr_unload
//! level 6 host unload
//! ```
//!
//! Whatever this level does or fails to do after the ACR load, the ACR
//! unload of level 8 follows with its region read-back and alarm note.
//!
//! Sources of the inputs: hardware registers, the retained GPU image and the
//! registry owners of this device, the firmware container, the composed
//! region image, the heap model in the original's allocation order, and GV100
//! values an original-instruction oracle established (core `gpu::pmu_level`,
//! `gpu::falcon_ls_start`, `gpu::gr_fecs_start`, `gpu::pmu_bar2`). An input
//! without a source makes the level refuse before the ACR load.
//!
//! Declared deviations from the traced original run
//! (analysis/closed-driver-580/pmu-implementation-notes.md, section 9):
//! none of the 241 client commands is sent, so after INIT only the region
//! request and the three bootstrap requests reach the PMU; an event message
//! is logged and dropped whether or not the original has a function for it
//! (the functions belong to engines this path does not have); the event
//! statistics are not kept (their timer read is not provided); the PMU
//! service is entered from the wait loops on the pending bit of the PMC
//! word, because this path has no interrupt table; the PMU InitLocked fills
//! are made after the ACR load instead of before it; the two system-memory
//! mappings hold zeroed pages; a Falcon whose bootstrap request did not
//! succeed is not started (the original logs the failure and starts it);
//! the SEC2 unload's command to the firmware is not sent (the original's
//! "command failed" path); PMU PostUnload is not run.
use crate::{
    acr_bringup::{self, AcrIo, Placed, Prepared, WhileLoaded},
    device_software,
    dma::LinuxDma,
    fifo_bringup::Between,
    firmware_pack::{self, LoadedPack},
    gpu::{GpuLease, LockedGpuRegisters},
    gr_bringup,
    nvdec_bringup::{Notes, Registry, Storage},
    registry::CompleteDwordRegistry,
    timeout_runtime::InitialNbsi,
};
use core::{ffi::c_void, hint::black_box, ptr::NonNull};
use nv_rs_abi::NvStatus;
use nv_rs_core::{
    dma::{Backend, Backing, DeviceMapping},
    gpu::{
        acr_inputs as inputs, acr_unload, clock_gating, clock_gating_providers as providers,
        falcon_ls_start as ls, fecs_mailbox,
        firmware_pack::Pack,
        firmware_unpack::{self, Workspace},
        gr_fecs_start as fecs, gr_level, intr_table, level_guard, nvdec_hs_inputs as constructed,
        nvdec_hs_run as flcn, pmgr_i2c, pmu_bar2, pmu_events, pmu_fbq, pmu_irq_service, pmu_level,
        pmu_init_groups, pmu_ls_start, pmu_objvolt, pmu_pmgr, pmu_surface_size, pmu_unload,
        pmu_volt,
        registers::RegisterIo,
        wpr_blob,
    },
    mmu::{bar2_setup, engine_discovery::EngineRecord, placement},
};
// #136 power path: only built outside the EDU guest, like the code that uses it.
#[cfg(not(nv_rs_edu_guest))]
use nv_rs_core::gpu::{gv100_pmu_tables, rom, rom_bit, rom_descriptors, RuntimeVariant};

unsafe extern "C" {
    fn nv_rs_os_busy_us(microseconds: u32);
    fn nv_rs_pci_bar2_read32(pci: *mut c_void, offset: u64, value: *mut u32) -> i32;
    fn nv_rs_pci_bar2_write32(pci: *mut c_void, offset: u64, value: u32) -> i32;
    #[cfg(not(nv_rs_edu_guest))]
    fn nv_rs_runtime_engines() -> bool;
    fn nv_rs_v100_hbm_ndiv() -> u32;
    fn nv_rs_v100_hbm_ndiv_gen() -> u32;
    fn nv_rs_v100_hbm_ndiv_map_gen() -> u32;
    fn nv_rs_v100_hbm_ndiv_map_copy(out: *mut u8, cap: usize) -> usize;
    fn nv_rs_hbm_clock_log(from_khz: u32, to_khz: u32, from_ndiv: u32, to_ndiv: u32, lock_us: u32);
    fn nv_rs_hbm_clock_outcome_log(
        outcome: u32,
        requested_ndiv: u32,
        current_khz: u32,
        fault_kind: u32,
        fault_fbpa: u32,
        fault_value: u32,
    );
    fn nv_rs_hbm_clock_backoff_log(
        from_khz: u32,
        to_khz: u32,
        from_ndiv: u32,
        to_ndiv: u32,
        lock_us: u32,
        reason_mask: u32,
    );
    fn nv_rs_v100_p0_gpc_ndiv() -> u32;
    fn nv_rs_v100_p0_gpc_ndiv_map_copy(out: *mut u8, cap: usize) -> usize;
    fn nv_rs_v100_p0_volt_uv() -> u32;
    fn nv_rs_v100_volt_test_vector() -> bool;
    fn nv_rs_v100_volt_live_vector() -> bool;
    fn nv_rs_v100_volt_noop() -> bool;
    fn nv_rs_volt_groups() -> bool;
    fn nv_rs_volt_auto() -> bool;
    fn nv_rs_volt_init() -> bool;
    fn nv_rs_volt_set_late() -> bool;
    fn nv_rs_volt_sanity() -> bool;
    fn nv_rs_volt_wait_us() -> u32;
    fn nv_rs_volt_early() -> bool;
    fn nv_rs_init_groups() -> bool;
    fn nv_rs_volt_probe() -> bool;
    fn nv_rs_pmu_halt_clear() -> bool;
    fn nv_rs_volt_skip_log(gpu_id: u32, target_uv: u32);
    fn nv_rs_voyager_stock_turbo() -> u32;
    fn nv_rs_vid_priv_log(gpu_id: u32, mask: u32, locked: u32);
    fn nv_rs_vid_blocked_log(gpu_id: u32, wanted: u32, got: u32);
    fn nv_rs_idle_pstate() -> bool;
    fn nv_rs_idle_pstate_delay_s() -> u32;
    fn nv_rs_idle_pstate_gpc_khz() -> u32;
    fn nv_rs_rmapi_update_power_telemetry(
        gpu_id: u32,
        idle_mode: u8,
        transitions: u64,
        idle_secs: u64,
        power_cap_mw: u32,
    );
    fn nv_rs_pci_bdf(
        pci: *mut c_void,
        domain: *mut u16,
        bus: *mut u8,
        dev: *mut u8,
        func: *mut u8,
    ) -> bool;
    fn nv_rs_p0_boost_log(gpc_from_khz: u32, gpc_to_khz: u32, xbar_to_khz: u32, vid_duty: u32);
    fn nv_rs_volt_scale_log(
        gpu_id: u32,
        load_st: u32,
        get_st: u32,
        set_st: u32,
        boot_uv: u32,
        target_uv: u32,
        pwm_before: u32,
        pwm_after: u32,
        period: u32,
    );
    fn nv_rs_pmgr_power_log(gpu_id: u32, load_st: u32, poll_st: u32, ch0_mw: u32, ch7_mw: u32);
    fn nv_rs_cmdmem_log(gpu_id: u32, present: u32, blocks: u32, largest_free: u32);
    fn nv_rs_cmd_step_log(gpu_id: u32, unit: u32, function: u32, step: u32, status: u32);
    fn nv_rs_pmu_rx_fail_log(
        gpu_id: u32,
        reason: u32,
        unit: u32,
        sequence: u32,
        want: u32,
        head: u32,
        tail: u32,
        size: u32,
        length: u32,
    );
    fn nv_rs_v100_pmu_power() -> bool;
    fn nv_rs_v100_pmu_groups() -> u32;
    fn nv_rs_v100_pmu_copyout() -> u32;
    fn nv_rs_pmu_power_log(gpu_id: u32, stage: u32, a: u32, b: u32, c: u32);
    fn nv_rs_nvlink_enabled() -> bool;
    fn nv_rs_nvlink_boot_log(
        gpu_id: u32,
        booted: bool,
        status: u32,
        dlcmd_mask: u32,
        safe_mask: u32,
        cmd0_pll: u32,
        cmd0_phy: u32,
    );
    fn nv_rs_pci_gpu_id(pci: *mut c_void) -> u32;
    fn nv_rs_stock_vf_log(gpu_id: u32, gpc_khz: u32, rail_uv: u32, boot_uv: u32);
    fn nv_rs_v100_pmu_vfe_enable() -> bool;
    fn nv_rs_v100_p0_gpc_max_ndiv() -> u32;
    fn nv_rs_v100_vf_ndiv() -> u32;
    fn nv_rs_v100_vfe_invalidate() -> bool;
    fn nv_rs_v100_ssmd_probe() -> bool;
    fn nv_rs_v100_init_tolerant() -> bool;
    fn nv_rs_v100_vf_period() -> u32;
    fn nv_rs_v100_vf_settle() -> u32;
    fn nv_rs_v100_p0_rail_extra_uv() -> u32;
}

/// Note codes of this level. tools/run_hardware_first_open.py names them.
pub(crate) const NOTE_STAGE: u32 = 0x504d_0001;
/// Why the level refused before the ACR load: a `REFUSAL_*` value.
const NOTE_REFUSAL: u32 = 0x504d_0002;
/// A core routine's reason (FNV-1a over its text, as `gr_bringup`).
const NOTE_REFUSAL_TEXT: u32 = 0x504d_0003;
/// Bit n: step n of `STEP_*` completed.
const NOTE_STEPS: u32 = 0x504d_0004;
/// The first service a core routine asked for that the level does not
/// provide: a `SERVICE_*` value.
const NOTE_SERVICE: u32 = 0x504d_0005;
/// Image bytes 90c, 916, 6d59, 998, 92b, 934, 90e, 4de2, c98, d78 in bits 0
/// to 9 and GPU+1e18 in bits 31:16.
const NOTE_GPU_BYTES: u32 = 0x504d_0006;
/// OBJLSFM+198 as level 5 computes it.
const NOTE_LSFM_MASK: u32 = 0x504d_0007;
/// Boot vector and OS word of the PMU image, OS word of the SEC2 image.
const NOTE_PMU_BOOT_VECTOR: u32 = 0x504d_0008;
const NOTE_PMU_OS: u32 = 0x504d_0009;
const NOTE_SEC2_OS: u32 = 0x504d_000a;
/// KernelFifo+170: register 0x404030 bits 11:0.
const NOTE_SUBCONTEXTS: u32 = 0x504d_0010;
/// The InitLocked fills: status of the instance block and of the surface.
const NOTE_FILL_INSTANCE: u32 = 0x504d_0011;
const NOTE_FILL_SURFACE: u32 = 0x504d_0012;
/// Bus addresses of the two system-memory allocations, in 4 KiB pages.
const NOTE_BUFFER_BUS: u32 = 0x504d_0013;
const NOTE_SECOND_BUS: u32 = 0x504d_0014;
/// Addresses in the PMU address space, in 4 KiB pages.
const NOTE_SURFACE_VA: u32 = 0x504d_0015;
const NOTE_BUFFER_VA: u32 = 0x504d_0016;
const NOTE_SECOND_VA: u32 = 0x504d_0017;
/// The root directory of the PMU address space, in 4 KiB pages.
const NOTE_ROOT: u32 = 0x504d_0018;
/// BAR2 offset of the surface's CPU mapping.
const NOTE_SURFACE_BAR2: u32 = 0x504d_0019;
/// A mapping step that failed: its status.
const NOTE_MAP_STATUS: u32 = 0x504d_001a;
/// Clock domain 0x13 in kHz, or 0x8000_0000 with a status.
const NOTE_CLOCK_KHZ: u32 = 0x504d_001b;
/// OBJFUSE+150: status in bits 15:0, its byte in bit 16.
const NOTE_FUSE_150: u32 = 0x504d_001c;
/// PMU Load: status, state word, and argument words +0 and +0x28.
const NOTE_LOAD_STATUS: u32 = 0x504d_0020;
const NOTE_LOAD_STATE: u32 = 0x504d_0021;
const NOTE_ARGUMENT_FREQUENCY: u32 = 0x504d_0022;
const NOTE_ARGUMENT_FLAGS: u32 = 0x504d_0023;
/// The wait for INIT: service passes in bits 15:0, passes that saw the PMU
/// bit of the PMC word in bits 31:16.
const NOTE_INIT_PASSES: u32 = 0x504d_0024;
/// The INIT handler's status, 0x8000_0000 with a provider status, or
/// 0xffff_ffff when no INIT message came in time.
const NOTE_INIT_STATUS: u32 = 0x504d_0025;
/// Falcon+5d0 in bits 15:0, irregular messages in 23:16, rejected in 31:24.
const NOTE_TRANSPORT: u32 = 0x504d_0026;
/// Plus the Falcon id: the status of the request to the PMU (`_nv043191rm`),
/// or 0x8000_0000 with a provider status.
const NOTE_REQUEST: u32 = 0x504d_0030;
/// OBJSEC2 Load: status, or 0x8000_0000 with a provider status.
const NOTE_SEC2_STATUS: u32 = 0x504d_0040;
/// `_nv033633rm`: status, or 0x8000_0000 with a provider status.
const NOTE_FECS_STATUS: u32 = 0x504d_0041;
/// The mailbox value that ended the ready wait, and 0x409818.
const NOTE_FECS_READY: u32 = 0x504d_0042;
const NOTE_FECS_MAILBOX6: u32 = 0x504d_0043;
/// Bit n: FECS answered the size query of buffer n.
const NOTE_FECS_ANSWERED: u32 = 0x504d_0044;
/// LTC slices in bits 15:8 and LTC count in 7:0.
const NOTE_LTC: u32 = 0x504d_0045;
/// Statuses of the FECS and of the GPCCS start (0x8000_0000 with a provider
/// status).
const NOTE_FECS_START: u32 = 0x504d_0046;
const NOTE_GPCCS_START: u32 = 0x504d_0047;
/// A failed FECS mailbox wait: kind (1 timeout, 2 rejected) in bits 31:24,
/// mailbox index in 23:16, and the value in the next note.
const NOTE_FECS_FAILURE: u32 = 0x504d_0048;
const NOTE_FECS_FAILURE_VALUE: u32 = 0x504d_0049;
/// Plus the buffer index 0 to 9: the context buffer sizes (GRinfo+154).
const NOTE_SIZE: u32 = 0x504d_0050;
/// An event message: unit in bits 31:24, type in 23:16, size byte in 15:8,
/// bit 0 the original has a function for the pair, bit 1 it is the detach
/// event. The next note holds its length (+0xa) and number (+0xc).
const NOTE_EVENT: u32 = 0x504d_0060;
const NOTE_EVENT_LENGTH: u32 = 0x504d_0061;
/// Event messages consumed.
const NOTE_EVENTS: u32 = 0x504d_0062;
/// The halt interrupt, an external error dump or a state dump was asked for.
const NOTE_DUMP: u32 = 0x504d_0063;
/// OBJSEC2 Unload: status, or 0x8000_0000 with a provider status.
const NOTE_SEC2_UNLOAD: u32 = 0x504d_0070;
/// The Graphics level's result: 0, or the negative errno as a word.
const NOTE_GRAPHICS: u32 = 0x504d_0071;
/// PMU Unload: bit 0 the class's Unload ran, bit 1 it detached, bit 2 it
/// asked for the reset sequence, bit 3 the level's fallback was used
/// (reset sequence without the class's Unload); bits 31:16 a provider
/// status of the Unload.
const NOTE_PMU_UNLOAD: u32 = 0x504d_0072;
/// The MemorySystem function `_nv044310rm`: its status.
const NOTE_QUIESCE: u32 = 0x504d_0073;
/// The reset sequence after a failed detach: its status, or 0x8000_0000.
const NOTE_RESET: u32 = 0x504d_0074;
/// Bit 0 to 2: the surface, the second surface and the buffer were removed
/// from the PMU address space; bit 3 the space released its last state;
/// bit 4 and 5 the two system-memory allocations were released.
const NOTE_CLEANUP: u32 = 0x504d_0075;
/// The unbind `_nv052303rm`: its status.
const NOTE_UNBIND: u32 = 0x504d_0076;
/// Graphics PostUnload after the host unload: its status.
const NOTE_POST_UNLOAD: u32 = 0x504d_0077;
/// The two system-memory allocations were not freed by this level because
/// the PMU was not confirmed stopped or an unmapping failed: bit 0 the
/// buffer, bit 1 the second surface. The ACR level's cleanup frees them
/// after it turned bus mastering off, or reports them as leaked.
const NOTE_DMA_KEPT: u32 = 0x504d_0078;
/// The budget of the starts was spent before this step (a `STEP_*` bit):
/// the step and those after it were not made.
const NOTE_BUDGET: u32 = 0x504d_0079;
/// An assertion or status report of a core routine: its line.
const NOTE_DIAGNOSTIC: u32 = 0x504d_00d0;
/// Plus the word index 0 to 14: the INIT message as the PMU wrote it.
const NOTE_INIT_WORD: u32 = 0x504d_0100;
/// Plus the index in `READBACK`: the value after the starts.
const NOTE_READBACK: u32 = 0x504d_0200;
/// Plus the index in `AFTER_UNLOAD`: the value after the PMU unload.
const NOTE_AFTER_UNLOAD: u32 = 0x504d_0300;

/// Values of `NOTE_STAGE`.
const STAGE_COMPLETED: u32 = 0x0009_0000;
const STAGE_REFUSED: u32 = 0xffff_0002;
/// A lower level did not complete, or the ACR load did not return zero.
pub(crate) const STAGE_NOT_RUN: u32 = 0xffff_0003;
/// A step failed; the teardown ran (see `NOTE_STEPS`, `NOTE_PMU_UNLOAD` and
/// `NOTE_CLEANUP`) and the ACR unload followed.
const STAGE_FAILED: u32 = 0xffff_0004;

/// Values of `NOTE_REFUSAL`.
const REFUSAL_SOFTWARE: u32 = 1;
/// GPU+69e4 == 4 (resume), GPU+998, GPU+92b, GPU+d78 without GPU+c98, or a
/// GPU that is not attached and running.
const REFUSAL_GPU_STATE: u32 = 2;
/// A registry key that changes the GRinfo words of the computed context
/// buffer sizes (RMFermiCBSize, RMFermiAlphaCBSize, RMGfxpCBSize,
/// RMGfxpSpillSize, RMFermiPagepoolSize, RMSetupBetaAsTpcPerPpcMax).
const REFUSAL_REGISTRY_KEY: u32 = 3;
/// The PMU or the SEC2 loader record of the container.
const REFUSAL_IMAGE_RECORD: u32 = 4;
const REFUSAL_STORAGE: u32 = 5;
/// OBJLSFM+198 could not be computed, or it disables one of the Falcons.
const REFUSAL_LSFM: u32 = 6;
/// The composed region image has no SEC2 boot descriptor.
const REFUSAL_SEC2_DESCRIPTOR: u32 = 7;
/// GPU+1e18 is zero: the FECS waits would have no interval.
const REFUSAL_TIMEOUT: u32 = 8;
/// The PMU surface is too large for the BAR2 space of level 4.
const REFUSAL_SURFACE: u32 = 9;

/// Values of `NOTE_SERVICE`.
const SERVICE_DEVICE_TABLE: u32 = 1;
const SERVICE_CLOCK: u32 = 2;
const SERVICE_FIFO_170: u32 = 3;
const SERVICE_FALCON: u32 = 4;
const SERVICE_LEVEL2_CACHE: u32 = 5;
const SERVICE_SYSTEM_MEMORY: u32 = 6;
const SERVICE_REQUEST_WORD: u32 = 7;
const SERVICE_PAGE_LEVELS: u32 = 8;
const SERVICE_HALT: u32 = 9;

/// Bits of `NOTE_STEPS`.
const STEP_FILLS: u32 = 1 << 0;
const STEP_PMU_LOAD: u32 = 1 << 1;
const STEP_INIT: u32 = 1 << 2;
const STEP_SEC2: u32 = 1 << 3;
const STEP_FECS: u32 = 1 << 4;
const STEP_SEC2_UNLOAD: u32 = 1 << 5;
const STEP_GRAPHICS: u32 = 1 << 6;
const STEP_PMU_UNLOAD: u32 = 1 << 7;
const STEP_CLEANUP: u32 = 1 << 8;
const STEPS_ALL: u32 = 0x1ff;

const PAGE: u64 = 0x1000;
/// The PMC bit of the PMU in the interrupt table (`_nv037647rm`, engine 0xe).
const PMU_ENGINE: u16 = 0xe;
/// Jtag+108: object creation `_nv006537rm` stores 1 for chip HAL 0x23.
const GV100_JTAG_108: bool = true;
/// KernelFifo+44d (reports/gpu-graphics-fecs-start-validation.json, rows K).
const GV100_KFIFO_44D: bool = true;
/// The region request of `_nv016743rm`: region 1, offset 0
/// (reports/gpu-pmu-fbq-validation.json).
const REGION: (u32, u32) = (1, 0);
/// The second surface of the PMU (`_nv052618rm`) and the buffer of PMU
/// InitLocked, both system memory.
const SECOND_BYTES: u64 = 0x1_f5b0;
const BUFFER_BYTES: u64 = 0x19d0;
/// Page levels of the PMU address space alive at once: the root, three
/// directories and the page tables `pmu_bar2` keeps.
const LEVELS: usize = 4 + pmu_bar2::TABLES;
/// Pause between two service passes of the INIT wait.
const INIT_POLL_US: u32 = 50;
/// Storage for a decoded loader record.
const RECORD_BYTES: usize = 0x1000;

/// Registers logged after the starts.
static READBACK: [u32; 30] = [
    0x10_a100, 0x10_a008, 0x10_a018, 0x10_a01c, 0x10_a040, 0x10_a094, 0x10_a4c8, 0x10_a4cc,
    0x10_a800, 0x10_a804, 0x10_a480, 0x8_7100, 0x8_7008, 0x8_7018, 0x8_7040, 0x8_7044, 0x8_7048,
    0x8_7294, 0x40_9100, 0x40_9008, 0x40_9048, 0x40_9294, 0x40_9800, 0x40_9818, 0x40_9c24,
    0x41_a100, 0x41_a048, 0x41_a294, 0x100, 0x200,
];
/// Registers logged after the PMU unload, before the ACR unload.
static AFTER_UNLOAD: [u32; 16] = [
    0x10_a100, 0x10_a008, 0x10_a018, 0x10_a040, 0x10_a4c8, 0x10_a4cc, 0x10_a800, 0x10_a480,
    0x10_a0a4, 0x8_7100, 0x8_7040, 0x8_7044, 0x40_9100, 0x41_a100, 0x100, 0x200,
];

/// Level 9 was asked for but did not get to run.
pub(crate) fn not_run(pci: *mut c_void) {
    Notes(pci).note(NOTE_STAGE, STAGE_NOT_RUN);
}

fn text_code(text: &str) -> u32 {
    let mut hash = 0x811c_9dc5u32;
    for byte in text.bytes() {
        hash = (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193);
    }
    hash
}

fn status_code(result: Result<NvStatus, NvStatus>) -> u32 {
    match result {
        Ok(status) => status.0,
        Err(status) => 0x8000_0000 | status.0 & 0x0fff_ffff,
    }
}

/// What the retained software graph supplies beyond the ACR level's inputs.
struct Software {
    gpu_90c: bool,
    gpu_916: bool,
    gpu_6d59: bool,
    gpu_998: bool,
    gpu_92b: bool,
    gpu_934: bool,
    gpu_90e: bool,
    gpu_4de2: bool,
    gpu_c98: bool,
    gpu_d78: bool,
    gpu_1e18: u32,
    /// Whether one of the six keys of the computed buffer sizes has a value.
    size_keys: Result<bool, NvStatus>,
    /// RMSkipGrResetForInstSys (Graphics+15ab).
    skip_reset: Result<Option<u32>, NvStatus>,
}

#[inline(never)]
fn software(lease: &GpuLease, guard: &mut LockedGpuRegisters) -> Result<Software, i32> {
    let pci = guard.pci_token();
    unsafe {
        device_software::with(lease, guard, |view| {
            let mut software = view.parent.with_image(|image| {
                let byte = |at: usize| image.get(at).is_some_and(|value| *value != 0);
                let dword = |at: usize| {
                    image
                        .get(at..at + 4)
                        .map_or(0, |b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
                };
                Software {
                    gpu_90c: byte(0x90c),
                    gpu_916: byte(0x916),
                    gpu_6d59: byte(0x6d59),
                    gpu_998: byte(0x998),
                    gpu_92b: byte(0x92b),
                    gpu_934: byte(0x934),
                    gpu_90e: byte(0x90e),
                    gpu_4de2: byte(0x4de2),
                    gpu_c98: byte(0xc98),
                    gpu_d78: byte(0xd78),
                    gpu_1e18: dword(0x1e18),
                    size_keys: Err(NvStatus::NOT_SUPPORTED),
                    skip_reset: Err(NvStatus::NOT_SUPPORTED),
                }
            })?;
            let mut nbsi = InitialNbsi(view.platform);
            let mut registry = Registry {
                complete: CompleteDwordRegistry::new(view.registry, view.parent, &mut nbsi),
                notes: Notes(pci),
            };
            software.size_keys = (|| {
                let mut any = false;
                for key in [
                    "RMFermiCBSize",
                    "RMFermiAlphaCBSize",
                    "RMGfxpCBSize",
                    "RMGfxpSpillSize",
                    "RMFermiPagepoolSize",
                    "RMSetupBetaAsTpcPerPpcMax",
                ] {
                    any |= registry.dword(key)?.is_some();
                }
                Ok(any)
            })();
            software.skip_reset = registry.dword("RMSkipGrResetForInstSys");
            Ok(software)
        })
    }
    .map_err(|error| error.kernel)?
}

/// State that lives from the start to the cleanup, in allocated storage.
/// Every field is written by `Persist::initialise` before it is read.
struct Persist {
    space: pmu_bar2::Space,
    transport: pmu_fbq::Transport,
    sec2: ls::LsFalcon,
    fecs: ls::LsFalcon,
    gpccs: ls::LsFalcon,
    sizes: fecs::State,
    levels: [Option<placement::Allocation>; LEVELS],
    buffer: Option<(Backing, DeviceMapping)>,
    second: Option<(Backing, DeviceMapping)>,
    surface_va: Option<u64>,
    buffer_va: Option<u64>,
    second_va: Option<u64>,
    /// The kernel-side state word (PMU+b08 object, +80).
    kernel_state: u32,
    events: u32,
    service: u32,
    /// The class's Unload asked for the reset sequence; the unmappings that
    /// follow it wait until it ran.
    reset_pending: bool,
    deferred: u32,
    cleanup: u32,
    deadline_ns: u64,
    fecs_deadline_ns: u64,
    fecs_start: Option<u32>,
    gpccs_start: Option<u32>,
    /// The budget of the starts while they run (`level_guard::Budget`):
    /// every wait started meanwhile ends no later. `None` in the teardown.
    budget: Option<level_guard::Budget>,
    /// Per-wait interval override in microseconds (`volt_wait_us`); `None`
    /// uses `fixed.default_us`. Set only around the in-INIT VOLT post.
    wait_us_override: Option<u32>,
    /// Heap-backed scratch buffers for `RM_PMU_UNIT_PMGR` (`0x294`) and `RM_PMU_UNIT_VOLT` (`0xd8`)
    /// RPCs so kernel stack frames stay strictly <= 1,024 bytes.
    pmgr_rpc_buf: [u8; pmu_pmgr::RPC_SIZE_PWR_MONITOR_GET_STATUS],
    volt_rpc_buf: [u8; pmu_volt::RPC_SIZE_VOLT_SET_VOLTAGE],
    /// Header staging for the Perf/Pmgr INIT group posts (up to 0x110 bytes),
    /// kept in persistent storage so the level's stack frame stays bounded.
    init_hdr_buf: [u8; nv_rs_core::gpu::pmu_init_groups::MAX_HEADER],
    /// The INIT hook's VOLT result, carried out of `receive_init` for the
    /// post-INIT boost/restore decisions.
    volt_raised: bool,
    live_volt_uv: u32,
    volt_attempted: bool,
    /// #136 (`v100_pmu_power`): this GPU's request buffer for the built PMU commands.
    #[cfg(not(nv_rs_edu_guest))]
    power_req_buf: [u8; POWER_REQ_BYTES],
    /// The INIT-client seed replay landed; the post-FECS path only reads the
    /// curve and applies the point.
    #[cfg(not(nv_rs_edu_guest))]
    stock_vf_started: bool,
    /// The INIT-client seed replay was attempted and failed; keep the host
    /// NAFLL path closed over the half-loaded PMU state.
    #[cfg(not(nv_rs_edu_guest))]
    stock_vf_init_failed: bool,
    /// #136: PWR_DEVICE (mask, sub-group count) for the power copy-out, set only once
    /// this session's boot sequence completed; cleared again by `cleanup` and after the
    /// first failed power read.
    #[cfg(not(nv_rs_edu_guest))]
    status_shape: Option<(u32, u16)>,
    /// #136: this GPU's VBIOS, captured in `init_locked` before the PMU starts, taken by
    /// `runtime_pmu_power_bringup`, and dropped by `cleanup` if that never ran.
    #[cfg(not(nv_rs_edu_guest))]
    pmu_vbios: Option<PmuVbios>,
}

impl Persist {
    /// # Safety
    /// `place` points to storage for a `Persist` that nothing else refers to.
    #[inline(never)]
    unsafe fn initialise(place: *mut Self, subcontexts: u32) {
        unsafe {
            // The instance block takes the BAR2 page after the flush page, where
            // the trace has it (level 4 left its test page mapped there; it is
            // the same framebuffer page).
            (&raw mut (*place).space).write(pmu_bar2::Space::new(PAGE as u32, subcontexts));
            Self::initialise_transport(place);
            Self::initialise_falcons(place);
            (&raw mut (*place).sizes).write(fecs::State::new(fecs::GV100_BUFFERS));
            for index in 0..LEVELS {
                (&raw mut (*place).levels[index]).write(black_box(None));
            }
            (&raw mut (*place).buffer).write(None);
            (&raw mut (*place).second).write(None);
            (&raw mut (*place).surface_va).write(None);
            (&raw mut (*place).buffer_va).write(None);
            (&raw mut (*place).second_va).write(None);
            (&raw mut (*place).kernel_state).write(pmu_irq_service::STATE_NONE);
            (&raw mut (*place).events).write(0);
            (&raw mut (*place).service).write(0);
            (&raw mut (*place).reset_pending).write(false);
            (&raw mut (*place).deferred).write(0);
            (&raw mut (*place).cleanup).write(0);
            (&raw mut (*place).deadline_ns).write(0);
            (&raw mut (*place).fecs_deadline_ns).write(0);
            (&raw mut (*place).fecs_start).write(None);
            (&raw mut (*place).gpccs_start).write(None);
            (&raw mut (*place).budget).write(None);
            (&raw mut (*place).wait_us_override).write(None);
            (&raw mut (*place).volt_raised).write(false);
            (&raw mut (*place).live_volt_uv).write(pmu_volt::BOOT_VOLT_UV);
            (&raw mut (*place).volt_attempted).write(false);
            #[cfg(not(nv_rs_edu_guest))]
            {
                (&raw mut (*place).status_shape).write(None);
                (&raw mut (*place).pmu_vbios).write(None);
                (&raw mut (*place).stock_vf_started).write(false);
                (&raw mut (*place).stock_vf_init_failed).write(false);
            }
            Self::initialise_rpc_scratch(place);
        }
    }
    #[inline(never)]
    unsafe fn initialise_rpc_scratch(place: *mut Self) {
        unsafe {
            let pmgr_ptr = (&raw mut (*place).pmgr_rpc_buf) as *mut u8;
            for i in 0..pmu_pmgr::RPC_SIZE_PWR_MONITOR_GET_STATUS {
                core::ptr::write_volatile(pmgr_ptr.add(i), 0);
            }
            #[cfg(not(nv_rs_edu_guest))]
            {
                let power_ptr = (&raw mut (*place).power_req_buf) as *mut u8;
                for i in 0..POWER_REQ_BYTES {
                    core::ptr::write_volatile(power_ptr.add(i), 0);
                }
            }
            let volt_ptr = (&raw mut (*place).volt_rpc_buf) as *mut u8;
            for i in 0..pmu_volt::RPC_SIZE_VOLT_SET_VOLTAGE {
                core::ptr::write_volatile(volt_ptr.add(i), 0);
            }
            let header_ptr = (&raw mut (*place).init_hdr_buf) as *mut u8;
            for i in 0..nv_rs_core::gpu::pmu_init_groups::MAX_HEADER {
                core::ptr::write_volatile(header_ptr.add(i), 0);
            }
        }
    }
    #[inline(never)]
    unsafe fn initialise_transport(place: *mut Self) {
        unsafe {
            (&raw mut (*place).transport).write(pmu_fbq::Transport::default());
        }
    }
    #[inline(never)]
    unsafe fn initialise_falcons(place: *mut Self) {
        unsafe {
            (&raw mut (*place).sec2).write(ls::LsFalcon::gv100_sec2());
            (&raw mut (*place).fecs).write(ls::LsFalcon::gv100_fecs());
            (&raw mut (*place).gpccs).write(ls::LsFalcon::gv100_gpccs());
        }
    }
}

/// What does not change while the level runs.
struct Fixed {
    default_us: u32,
    gpu_cac: u32,
    flags: flcn::GpuFlags,
    word_908: u32,
    word_69e4: u32,
    gpu_91d: bool,
    gpu_4de4: u16,
    software: Software,
    acr: ls::Acr,
    lsfm_198: u32,
    gpu_6d41: bool,
    boot: pmu_level::BootWords,
    sec2_os: u32,
    instance: u64,
    surface: u64,
    surface_bytes: u64,
}

impl Fixed {
    fn word_918(&self) -> u16 {
        u16::from(self.flags.byte_918) | u16::from(self.flags.byte_919) << 8
    }
    fn environment(&self) -> ls::Environment {
        ls::Environment {
            gpu: self.flags,
            gpu_908: self.word_908,
            gpu_91d: self.gpu_91d,
            gpu_934: self.software.gpu_934,
            gpu_4de5: self.gpu_4de4 >> 8 != 0,
            // The level refuses GPU+998 and GPU+69e4 == 4.
            resume: false,
            multi_gpu: self.gpu_cac != 0x20,
            acr: Some(self.acr),
            lsfm_198: Some(self.lsfm_198),
            // OBJMC exists on this board (levels 1 and 3 run its bodies).
            mc_present: true,
            // The GPU+23c0 object (ConfidentialCompute) is absent on a GV100
            // (reports/gpu-falcon-ls-start-validation.json).
            gpu_23c0: false,
            // Read only with GPU+4de5, which then refuses the start.
            graphics_15a3: false,
            // Read only with controls, which are zero on a GV100
            // (core `gr_level::pg_controls`).
            lpwr_23d: true,
            lpwr_controls: 0,
            clock: clock_gating::Inputs {
                gpu_22c8: Some(providers::GV100_OBJECT_22C8),
                gpu_6d41: self.gpu_6d41,
            },
        }
    }
}

/// The parts of the ACR level's services this level uses, borrowed field by
/// field so that the Graphics level can hold the registers meanwhile.
struct Parts<'a> {
    notes: Notes,
    persist: NonNull<Persist>,
    fixed: &'a Fixed,
    plan: &'a bar2_setup::Plan,
    computed: &'a placement::Placement,
    heap: &'a mut placement::InternalHeap<4>,
    dma: Option<&'a mut LinuxDma>,
    words: providers::FeatureWords,
    record: &'a mut providers::FeatureRecord,
    records: &'a [EngineRecord],
}

/// One field of the persistent state. Fields are reached one at a time
/// through the raw pointer, never through a reference to the whole struct:
/// a core routine that holds one field (the transport, the address space)
/// calls back into the provider, which touches other fields.
macro_rules! field {
    ($io:expr, $name:ident) => {
        // The storage outlives every `Parts`; the level runs on one thread
        // under the GPU's register lock, and no callback reaches the field
        // its caller holds.
        unsafe { &mut (*$io.parts.persist.as_ptr()).$name }
    };
}

/// Register, BAR2, heap-model and cross-object services of the level.
struct PmuIo<'a, 'b> {
    registers: &'a mut LockedGpuRegisters,
    parts: &'a mut Parts<'b>,
}

impl PmuIo<'_, '_> {
    fn unavailable<T>(&mut self, service: u32) -> Result<T, NvStatus> {
        let first = field!(self, service);
        if *first == 0 {
            *first = service;
        }
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn reg_read(&mut self, offset: u32) -> Result<u32, NvStatus> {
        RegisterIo::read32(self.registers, offset)
    }
    /// The build identification the PMU publishes at super-surface 0x10610
    /// (`_nv052268rm`): `0xa7c66ad2`, then the 16-byte build record.
    fn init_build_magic(&mut self) -> u32 {
        let mut bytes = [0u8; 4];
        if pmu_fbq::Io::surface_read(self, 0x1_0610, &mut bytes).is_ok() {
            u32::from_le_bytes(bytes)
        } else {
            0
        }
    }
    fn reg_write(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        RegisterIo::write32(self.registers, offset, value)
    }
    fn bar2_word(&mut self, offset: u32) -> Result<u32, NvStatus> {
        let mut value = 0;
        match unsafe {
            nv_rs_pci_bar2_read32(self.registers.pci_token(), u64::from(offset), &mut value)
        } {
            0 => Ok(value),
            _ => Err(NvStatus(0xffff)),
        }
    }
    fn bar2_store(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        match unsafe {
            nv_rs_pci_bar2_write32(self.registers.pci_token(), u64::from(offset), value)
        } {
            0 => Ok(()),
            _ => Err(NvStatus(0xffff)),
        }
    }
    /// The original stores bytes; framebuffer memory holds the same bytes
    /// after whole-word stores, with the bytes outside the range read first.
    fn bar2_bytes(
        &mut self,
        offset: u32,
        count: usize,
        mut byte: impl FnMut(usize) -> u8,
    ) -> Result<(), NvStatus> {
        let mut done = 0;
        while done < count {
            let at = offset + done as u32;
            let lead = (at & 3) as usize;
            let take = (4 - lead).min(count - done);
            let mut word = if take == 4 {
                [0; 4]
            } else {
                self.bar2_word(at & !3)?.to_le_bytes()
            };
            for index in 0..take {
                word[lead + index] = byte(done + index);
            }
            self.bar2_store(at & !3, u32::from_le_bytes(word))?;
            done += take;
        }
        Ok(())
    }
    fn bar2_read_bytes(&mut self, offset: u32, bytes: &mut [u8]) -> Result<(), NvStatus> {
        let mut done = 0;
        while done < bytes.len() {
            let at = offset + done as u32;
            let lead = (at & 3) as usize;
            let take = (4 - lead).min(bytes.len() - done);
            let word = self.bar2_word(at & !3)?.to_le_bytes();
            for index in 0..take {
                bytes[done + index] = word[lead + index];
            }
            done += take;
        }
        Ok(())
    }
    fn deadline(&self, microseconds: u32) -> u64 {
        let duration = if microseconds == 0 {
            // The in-INIT VOLT post may need much longer than the original's
            // default interval: the PMU is still finishing its own INIT when
            // `_nv051824rm` posts the first group. `volt_wait_us` overrides it
            // for that call only.
            unsafe { (*self.parts.persist.as_ptr()).wait_us_override }
                .unwrap_or(self.parts.fixed.default_us)
        } else {
            microseconds
        };
        self.within_budget(
            crate::clock::LinuxClock
                .monotonic_ns()
                .saturating_add(u64::from(duration) * 1000),
        )
    }
    /// A wait's deadline, cut at the budget of the starts while they run.
    fn within_budget(&self, deadline: u64) -> u64 {
        match unsafe { (*self.parts.persist.as_ptr()).budget } {
            Some(budget) => budget.clamp(deadline),
            None => deadline,
        }
    }
    /// Whether the starts may go on; logs the step that was not made.
    fn budget_left(&self, step: u32) -> bool {
        let spent = unsafe { (*self.parts.persist.as_ptr()).budget }
            .is_some_and(|budget| budget.spent(crate::clock::LinuxClock.monotonic_ns()));
        if spent {
            self.parts.notes.note(NOTE_BUDGET, step);
        }
        !spent
    }
    fn expired(deadline: u64) -> NvStatus {
        if crate::clock::LinuxClock.monotonic_ns() < deadline {
            NvStatus::OK
        } else {
            flcn::TIMEOUT
        }
    }
    /// _nv031478rm, as at level 5.
    fn section(&mut self) -> Result<(), NvStatus> {
        let gpu_cac = self.parts.fixed.gpu_cac;
        if gpu_cac > 0x1f
            && !constructed::section_uses_thread_state(constructed::section_gpu_count(
                gpu_cac, None,
            ))
        {
            return Ok(());
        }
        self.unavailable(SERVICE_DEVICE_TABLE)
    }
    /// BAR2 offset of a byte of the mapped surface.
    fn surface_at(&mut self, offset: u32, bytes: usize) -> Result<u32, NvStatus> {
        let fixed = self.parts.fixed;
        let base = field!(self, space).surface_offset().ok_or(NvStatus(0x40))?;
        if u64::from(offset) + bytes as u64 > fixed.surface_bytes {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        Ok(base + offset)
    }
    fn pass_gate(&self) -> pmu_level::PassGate {
        let fixed = self.parts.fixed;
        pmu_level::PassGate {
            gpu_915: fixed.flags.byte_915,
            gpu_917: fixed.flags.byte_917,
            gpu_918: fixed.word_918(),
            gpu_926: fixed.flags.byte_926,
            gpu_69e4: fixed.word_69e4,
        }
    }
    fn service_gate(&mut self) -> pmu_irq_service::Gate {
        let fixed = self.parts.fixed;
        pmu_irq_service::Gate {
            kernel_state: *field!(self, kernel_state),
            gpu_915: fixed.flags.byte_915,
            gpu_917: fixed.flags.byte_917,
            gpu_918: fixed.word_918(),
            gpu_926: fixed.flags.byte_926,
        }
    }
    /// A system-memory mapping into the PMU address space.
    fn map_system(
        &mut self,
        memory: Option<(Backing, DeviceMapping)>,
        bytes: u64,
    ) -> Result<Result<u64, NvStatus>, NvStatus> {
        let Some((_, mapping)) = memory else {
            return self.unavailable(SERVICE_SYSTEM_MEMORY);
        };
        let plan = self.parts.plan;
        field!(self, space).map_system(self, plan, mapping.address, bytes)
    }
    /// One mapping of the PMU address space removed (`_nv052612rm`).
    fn unmap(&mut self, va: Option<u64>, bit: u32) -> Result<(), NvStatus> {
        let Some(va) = va else {
            return Ok(());
        };
        let plan = self.parts.plan;
        let status = field!(self, space).unmap(self, plan, va)?;
        if status == NvStatus::OK {
            *field!(self, cleanup) |= bit;
            Ok(())
        } else {
            self.parts.notes.note(NOTE_MAP_STATUS, status.0);
            Err(status)
        }
    }
    /// The three steps of the class's Unload after its detach, in its order
    /// (`_nv052598rm`, `_nv052624rm`, `_nv052322rm`).
    fn unmap_step(&mut self, step: u32) -> Result<(), NvStatus> {
        match step {
            0 => {
                if field!(self, space).surface_offset().is_some() {
                    field!(self, space).surface_cpu_unmap(self)?;
                }
                let va = field!(self, surface_va).take();
                self.unmap(va, 1)
            }
            1 => {
                let va = field!(self, second_va).take();
                self.unmap(va, 2)
            }
            _ => {
                let va = field!(self, buffer_va).take();
                self.unmap(va, 4)
            }
        }
    }
    fn unmap_or_defer(&mut self, step: u32) -> Result<(), NvStatus> {
        if *field!(self, reset_pending) {
            *field!(self, deferred) |= 1 << step;
            return Ok(());
        }
        self.unmap_step(step)
    }
}

impl RegisterIo for PmuIo<'_, '_> {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.reg_read(offset)
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.reg_write(offset, value)
    }
}

impl gr_level::FuseDiagnostics for PmuIo<'_, '_> {
    fn jtag_asserted(&mut self) -> Result<(), NvStatus> {
        self.parts.notes.note(NOTE_DIAGNOSTIC, 0x8e);
        Ok(())
    }
}

impl bar2_setup::Io for PmuIo<'_, '_> {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.reg_read(offset)
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.reg_write(offset, value)
    }
    fn bar2_read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.bar2_word(offset)
    }
    fn bar2_write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.bar2_store(offset, value)
    }
    /// The mapping is uncached, so stores are not buffered.
    fn write_combine_flush(&mut self) {}
    fn timeout_start(&mut self, _wait: bar2_setup::Wait) {
        *field!(self, deadline_ns) = self.deadline(0);
    }
    fn timeout_check(&mut self, _wait: bar2_setup::Wait) -> NvStatus {
        if Self::expired(*field!(self, deadline_ns)) == NvStatus::OK {
            NvStatus::OK
        } else {
            bar2_setup::TIMEOUT
        }
    }
    fn l2_invalidate_evict(&mut self, _flags: u32) -> Result<(), NvStatus> {
        self.unavailable(SERVICE_LEVEL2_CACHE)
    }
}

impl pmu_bar2::Io for PmuIo<'_, '_> {
    fn bar2_copy_to(&mut self, offset: u32, bytes: &[u8]) -> Result<(), NvStatus> {
        self.bar2_bytes(offset, bytes.len(), |index| bytes[index])
    }
    fn bar2_fill(&mut self, offset: u32, value: u8, bytes: u32) -> Result<(), NvStatus> {
        self.bar2_bytes(offset, bytes as usize, |_| black_box(value))
    }
    fn bar2_write64(&mut self, offset: u32, value: u64) -> Result<(), NvStatus> {
        self.bar2_store(offset, value as u32)?;
        self.bar2_store(offset + 4, (value >> 32) as u32)
    }
    /// From the heap model, after the requests of the ACR load were
    /// released: the original's order.
    fn allocate_level(&mut self) -> Result<Result<u64, NvStatus>, NvStatus> {
        let levels = field!(self, levels);
        let Some(slot) = levels.iter().position(Option::is_none) else {
            return self.unavailable(SERVICE_PAGE_LEVELS);
        };
        Ok(
            match self.parts.heap.allocate(placement::PAGE_LEVEL_REQUEST) {
                Ok(allocation) => {
                    levels[slot] = Some(allocation);
                    Ok(allocation.address)
                }
                Err(_) => Err(NvStatus(0x1a)),
            },
        )
    }
    fn release_level(&mut self, address: u64) -> Result<(), NvStatus> {
        for slot in field!(self, levels).iter_mut() {
            if let Some(allocation) = *slot {
                if allocation.address == address {
                    *slot = None;
                    return self
                        .parts
                        .heap
                        .release(allocation)
                        .map_err(|_| NvStatus::INVALID_ARGUMENT);
                }
            }
        }
        Err(NvStatus::INVALID_ARGUMENT)
    }
    /// `_nv052303rm` (core `pmu_ls_start::unbind`). The class's Unload
    /// cleared Falcon+3af before the mappings go.
    fn unbind(&mut self) -> Result<NvStatus, NvStatus> {
        let fixed = self.parts.fixed;
        let status = pmu_ls_start::unbind(
            self,
            &pmu_ls_start::UnbindInputs {
                gpu_917: fixed.flags.byte_917,
                gpu_918: fixed.word_918(),
                gpu_926: fixed.flags.byte_926,
                falcon_3af: false,
                mode: 1,
            },
        )?;
        self.parts.notes.note(NOTE_UNBIND, status.0);
        Ok(status)
    }
}

impl clock_gating::Services for PmuIo<'_, '_> {
    fn feature_state(&mut self, feature: u32, descriptor: u32) -> Result<u32, NvStatus> {
        providers::feature_state(
            &mut self.parts.notes,
            &self.parts.words,
            self.parts.record,
            feature,
            descriptor,
        )
    }
    fn record_feature(
        &mut self,
        feature: u32,
        descriptor: u32,
        flag: bool,
    ) -> Result<(), NvStatus> {
        providers::record_feature(
            &mut self.parts.notes,
            self.parts.record,
            feature,
            descriptor,
            flag,
        )
    }
    fn graphics_select(&mut self) -> Result<(), NvStatus> {
        self.unavailable(SERVICE_CLOCK)
    }
    fn graphics_write32(&mut self, _offset: u32, _value: u32) -> Result<(), NvStatus> {
        self.unavailable(SERVICE_CLOCK)
    }
    fn nv042890(&mut self) -> Result<bool, NvStatus> {
        self.unavailable(SERVICE_CLOCK)
    }
    fn nv042924(&mut self) -> Result<(), NvStatus> {
        self.unavailable(SERVICE_CLOCK)
    }
    fn nv042925(&mut self) -> Result<(), NvStatus> {
        self.unavailable(SERVICE_CLOCK)
    }
    fn child_slot_118(&mut self, _flag: bool) -> Result<(), NvStatus> {
        self.unavailable(SERVICE_CLOCK)
    }
    fn child_slot_178(&mut self, _offset: u32) -> Result<bool, NvStatus> {
        self.unavailable(SERVICE_CLOCK)
    }
    fn graphics_slot_c78(&mut self) -> Result<u32, NvStatus> {
        self.unavailable(SERVICE_CLOCK)
    }
    fn graphics_slot_1038(&mut self) -> Result<(), NvStatus> {
        self.unavailable(SERVICE_CLOCK)
    }
}

impl flcn::Io for PmuIo<'_, '_> {
    type Timeout = u64;
    fn delay_us(&mut self, microseconds: u32) -> Result<(), NvStatus> {
        unsafe { nv_rs_os_busy_us(microseconds) };
        Ok(())
    }
    fn timeout_reset(&mut self) -> Result<(), NvStatus> {
        Ok(())
    }
    fn timeout_start(&mut self, microseconds: u32, _flags: u32) -> Result<u64, NvStatus> {
        Ok(self.deadline(microseconds))
    }
    fn timeout_check(&mut self, timeout: &mut u64, _line: u32) -> Result<NvStatus, NvStatus> {
        Ok(Self::expired(*timeout))
    }
    /// KernelFifo+1b8 over this GPU's engine records, as at level 5.
    fn fifo_lookup(
        &mut self,
        input_type: u32,
        input: u32,
        output_type: u32,
    ) -> Result<Result<u32, NvStatus>, NvStatus> {
        if input_type == constructed::INPUT_MMU_FAULT {
            return self.unavailable(SERVICE_FIFO_170);
        }
        constructed::kernel_fifo_slot_1b8(self.parts.records, 0, input_type, input, output_type)
    }
    fn gpu_section(&mut self, _begin: bool) -> Result<(), NvStatus> {
        self.section()
    }
    fn lsfm_manages_falcon(&mut self) -> Result<bool, NvStatus> {
        self.unavailable(SERVICE_FALCON)
    }
    fn vbios_slot_270(&mut self) -> Result<bool, NvStatus> {
        Ok(constructed::GV100_VBIOS_SLOT_270)
    }
    fn fuse_register_67c(&mut self) -> Result<u32, NvStatus> {
        self.unavailable(SERVICE_FALCON)
    }
    fn gpu_slot_3b8(&mut self) -> Result<bool, NvStatus> {
        self.unavailable(SERVICE_FALCON)
    }
}

impl ls::Io for PmuIo<'_, '_> {
    /// `_nv043191rm`: the region request once, then the bootstrap request
    /// (core `pmu_fbq`), with the gates of `_nv052461rm`.
    fn lsfm_request(&mut self, falcon: u32, flags: u32, word: u32) -> Result<NvStatus, NvStatus> {
        if word != 0 {
            return self.unavailable(SERVICE_REQUEST_WORD);
        }
        let fixed = self.parts.fixed;
        let gate = pmu_level::request_gate(&pmu_level::RequestGate {
            gpu_917: fixed.flags.byte_917,
            gpu_918: fixed.word_918(),
            gpu_926: fixed.flags.byte_926,
            gpu_c98: fixed.software.gpu_c98,
            gpu_d78: fixed.software.gpu_d78,
            // Set only by the halt handler, which ends the level's start.
            kernel_48: false,
        })?;
        let result = match gate {
            Some(status) => Ok(status),
            None => {
                let transport = field!(self, transport);
                transport.falcon_request(self, falcon, flags, REGION)
            }
        };
        self.parts
            .notes
            .note(NOTE_REQUEST + (falcon & 0xf), status_code(result));
        // The original logs a failed request and starts the Falcon all the
        // same. This level does not start a Falcon the PMU did not report
        // as bootstrapped: the failure ends the start as a provider failure.
        match result {
            Ok(NvStatus::OK) => Ok(NvStatus::OK),
            Ok(status) | Err(status) => Err(status),
        }
    }
    /// The command of the SEC2 unload needs the SEC2 queue transport, which
    /// is not reproduced. The original only logs a failed command and goes
    /// on to the reset; that path is taken.
    fn sec2_command(&mut self, _unit: u8, _size: u8) -> Result<NvStatus, NvStatus> {
        Ok(NvStatus::NOT_SUPPORTED)
    }
    fn yield_now(&mut self) -> Result<(), NvStatus> {
        Ok(())
    }
}

impl pmu_ls_start::Io for PmuIo<'_, '_> {
    type Timeout = u64;
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.reg_read(offset)
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.reg_write(offset, value)
    }
    fn timeout_start(&mut self) -> Result<u64, NvStatus> {
        Ok(self.deadline(0))
    }
    fn timeout_check(&mut self, timeout: &mut u64, _line: u32) -> Result<NvStatus, NvStatus> {
        Ok(Self::expired(*timeout))
    }
    fn gpu_section(&mut self, _begin: bool) -> Result<(), NvStatus> {
        self.section()
    }
    fn feature_state(&mut self, feature: u32, engine: u32) -> Result<u32, NvStatus> {
        clock_gating::Services::feature_state(self, feature, engine)
    }
    fn record_feature(&mut self, feature: u32, engine: u32, on: bool) -> Result<(), NvStatus> {
        clock_gating::Services::record_feature(self, feature, engine, on)
    }
    /// OBJVBIOS+238 `_nv060173rm`: scratch register 0x1580 + 4 * index.
    fn vbios_slot_238(&mut self, argument: u32) -> Result<u32, NvStatus> {
        inputs::vbios_slot_238(self, argument)
    }
    /// `_nv003596rm` -> `_nv029092rm`: nothing without GPU+998, which the
    /// level refuses.
    fn gcx_slot_30(&mut self) -> Result<NvStatus, NvStatus> {
        pmu_level::gcx_child_slot_30(self.parts.fixed.software.gpu_998)
    }
    /// MemoryManager+358 selects the 4 KiB page size without an access
    /// (as `acr_load_bar2`).
    fn page_size(&mut self, _memory: pmu_ls_start::Memory) -> Result<NvStatus, NvStatus> {
        Ok(NvStatus::OK)
    }
    /// The surface: the first half of its mapping (`pmu_bar2`: the root
    /// directory); the rest follows the bind in `surface_store_address`. The
    /// two system-memory mappings are whole.
    fn address_space_map(
        &mut self,
        memory: pmu_ls_start::Memory,
    ) -> Result<Result<u64, NvStatus>, NvStatus> {
        let plan = self.parts.plan;
        let (result, slot, code) = match memory {
            pmu_ls_start::Memory::Surface => (
                field!(self, space).map_begin(self, plan)?,
                0,
                NOTE_SURFACE_VA,
            ),
            pmu_ls_start::Memory::Buffer => {
                let memory = *field!(self, buffer);
                (self.map_system(memory, BUFFER_BYTES)?, 1, NOTE_BUFFER_VA)
            }
            pmu_ls_start::Memory::Second => {
                let memory = *field!(self, second);
                (self.map_system(memory, SECOND_BYTES)?, 2, NOTE_SECOND_VA)
            }
        };
        match result {
            Ok(va) => {
                match slot {
                    0 => *field!(self, surface_va) = Some(va),
                    1 => *field!(self, buffer_va) = Some(va),
                    _ => *field!(self, second_va) = Some(va),
                }
                self.parts.notes.note(code, (va >> 12) as u32);
                // W24: the full mapped VA under the 5356 range too, next to
                // the built argument word 7. The stock argument block carries
                // 0x04000000 here (trace line 777065+).
                self.parts.notes.note(NOTE_STOCK_VF + 0x136, (va >> 12) as u32);
                self.parts
                    .notes
                    .note(NOTE_STOCK_VF + 0x137, (va >> 32) as u32);
            }
            Err(status) => self.parts.notes.note(NOTE_MAP_STATUS, status.0),
        }
        Ok(result)
    }
    fn instance_block_init(&mut self) -> Result<NvStatus, NvStatus> {
        let plan = self.parts.plan;
        let space = field!(self, space);
        if let Some(root) = space.root() {
            self.parts.notes.note(NOTE_ROOT, (root >> 12) as u32);
        }
        space.instance_block_init(self, plan)
    }
    /// KernelBus+4a8 with argument 1 and `_nv039553rm`.
    fn bus_flush(&mut self) -> Result<(), NvStatus> {
        let plan = self.parts.plan;
        pmu_bar2::bus_flush(self, plan)
    }
    /// After the bind: the directories, page tables and entries of the
    /// surface's mapping, its CPU mapping and the store of its address. A
    /// mapping status other than zero is logged and reported as "not
    /// mapped" (the original returns that status from the Load).
    fn surface_store_address(&mut self, address: u64) -> Result<bool, NvStatus> {
        if address != self.parts.fixed.surface {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        let plan = self.parts.plan;
        let status = field!(self, space).map_finish(self, plan)?;
        if status != NvStatus::OK {
            self.parts.notes.note(NOTE_MAP_STATUS, status.0);
            return Ok(false);
        }
        let offset = field!(self, space).surface_cpu_map(self, plan)?;
        self.parts.notes.note(NOTE_SURFACE_BAR2, offset);
        let mapped = field!(self, space).surface_store_address(self)?;
        if !mapped {
            return Ok(false);
        }
        // The stock host writes the super-surface header (data buffer GPU
        // VA, member mask 0, DMEM max 0xc0) before the PMU starts. W19
        // found it zero; without it the PMU does not publish the 33-member
        // SSMD table and the unit-0x0c SET is refused 0x56.
        //
        // W25: the address field is a *mapped* address, not the physical
        // one. The stock trace shows the two disagree: +0x10600 holds the
        // physical 0x7fdb98000 (lines 776951/776952), while the header at
        // 0x214 holds 0x10602/0x103 (lines 862892/862893) — the buffer's
        // Falcon VA (`super_surface.c` stores `super_surface_buf.gpu_va`).
        // W20 wrote the physical address here; the PMU then looked for its
        // data buffer at an unmapped VA. Use the VA `address_space_map`
        // returned for this surface (0x4000000 on the traced layout).
        let va = field!(self, surface_va).ok_or(pmu_ls_start::INVALID_STATE)?;
        let at = offset + 0x214;
        self.bar2_store(at, va as u32)?;
        self.bar2_store(at + 4, (va >> 32) as u32)?;
        self.bar2_store(at + 8, 0)?;
        self.bar2_store(at + 12, 0xc0)?;
        Ok(true)
    }
    fn argument_control(&mut self, control: u32) {
        self.parts.notes.note(NOTE_STOCK_VF + 0x130, control);
    }
    fn clock_frequency_khz(&mut self) -> Result<Result<u32, NvStatus>, NvStatus> {
        let software = &self.parts.fixed.software;
        let (gpu_90e, gpu_4de2) = (software.gpu_90e, software.gpu_4de2);
        let result = pmu_level::clock_domain_13_khz(self, gpu_90e, gpu_4de2)?;
        self.parts.notes.note(
            NOTE_CLOCK_KHZ,
            match result {
                Ok(value) => value,
                Err(status) => 0x8000_0000 | status.0,
            },
        );
        Ok(result)
    }
    fn fuse_slot_150(&mut self) -> Result<(NvStatus, bool), NvStatus> {
        let fixed = self.parts.fixed;
        let (status, byte) = pmu_level::fuse_slot_150(
            self,
            fixed.software.gpu_92b,
            fixed.gpu_4de4 & 0xff != 0,
            GV100_JTAG_108,
        )?;
        self.parts
            .notes
            .note(NOTE_FUSE_150, status.0 & 0xffff | u32::from(byte) << 16);
        Ok((status, byte))
    }
    /// The Falcon debug capture is not reproduced; no status depends on it.
    fn state_dump(&mut self) -> Result<(), NvStatus> {
        self.parts.notes.note(NOTE_DUMP, 1);
        Ok(())
    }
}

impl pmu_fbq::Io for PmuIo<'_, '_> {
    type Timeout = u64;
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.reg_read(offset)
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.reg_write(offset, value)
    }
    fn surface_read(&mut self, offset: u32, out: &mut [u8]) -> Result<(), NvStatus> {
        let at = self.surface_at(offset, out.len())?;
        self.bar2_read_bytes(at, out)
    }
    fn surface_write(&mut self, offset: u32, bytes: &[u8]) -> Result<(), NvStatus> {
        let at = self.surface_at(offset, bytes.len())?;
        self.bar2_bytes(at, bytes.len(), |index| bytes[index])
    }
    /// One element: the header, the request and zeros, as the original's
    /// single copy of 0x800 bytes leaves it.
    fn surface_write_command(
        &mut self,
        offset: u32,
        header: &[u8; pmu_fbq::REQUEST_OFFSET as usize],
        request: &[u8],
    ) -> Result<(), NvStatus> {
        let element = pmu_fbq::COMMAND_ELEMENT as usize;
        let at = self.surface_at(offset, element)?;
        let used = header.len() + request.len();
        if used > element {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        self.bar2_bytes(at, element, |index| {
            if index < header.len() {
                header[index]
            } else if index < used {
                request[index - header.len()]
            } else {
                black_box(0)
            }
        })
    }
    /// KernelBus+4a8 with argument 3 (core `pmu_level::kernel_bus_flush`).
    fn bus_flush(&mut self) -> Result<(), NvStatus> {
        let fixed = self.parts.fixed;
        let gates = pmu_level::BusGates {
            gpu_915: fixed.flags.byte_915,
            gpu_917: fixed.flags.byte_917,
            gpu_918: fixed.word_918(),
            gpu_926: fixed.flags.byte_926,
            ..pmu_level::BusGates::running(true)
        };
        let flush = pmu_level::kernel_bus_flush(3, &gates);
        if flush.section {
            self.section()?;
        }
        if flush.fence {
            core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
        }
        if flush.bar2_read {
            let plan = self.parts.plan;
            bar2_setup::flush_page_read(self, plan).map_err(|_| NvStatus(0xffff))?;
        }
        if flush.pramin_read {
            self.reg_read(pmu_level::PRAMIN)?;
        }
        Ok(())
    }
    fn timeout_start(&mut self) -> Result<u64, NvStatus> {
        Ok(self.deadline(0))
    }
    fn timeout_check(&mut self, timeout: &mut u64, _line: u32) -> Result<NvStatus, NvStatus> {
        Ok(Self::expired(*timeout))
    }
    /// The deciding part of a service pass (core `pmu_level`): BOOT0 and the
    /// PMC word.
    fn interrupt_pass(&mut self) -> Result<bool, NvStatus> {
        let gate = self.pass_gate();
        let mask = pmu_pmc_mask();
        pmu_level::interrupt_pass(self, &gate, mask)
    }
    /// `_nv051824rm`: after the bootstrap message the OEM runs
    /// `_nv053004rm(…, 0x2d)` and the client list before the PMU leaves INIT.
    /// `_nv016598rm` posts the three VOLT groups, issues `VOLT_LOAD` and drains
    /// the queued init tasks from this callback. `transport` is the one whose
    /// `receive_init` called back, so the post uses it directly instead of
    /// re-entering the field. `volt_init` selects this placement; the
    /// post-`wait_init` and post-FECS variants remain for comparison.
    fn init_done(&mut self, transport: &mut pmu_fbq::Transport) -> Result<(), NvStatus> {
        #[cfg(not(nv_rs_edu_guest))]
        {
            let override_uv = unsafe { nv_rs_v100_p0_volt_uv() };
            let seed_present =
                unsafe { crate::pmu_seed::bytes(self.registers.pci_token()) }.is_some();
            if !seed_present
                && override_uv != 0
                && !*field!(self, volt_attempted)
                && unsafe { nv_rs_runtime_engines() }
                && unsafe { nv_rs_volt_groups() }
                && unsafe { nv_rs_volt_init() }
            {
                // The OEM INIT handler flushes 0x34 bytes at 0x10610 and
                // checks the 0xa7c66ad2 build magic before it posts the
                // groups (`_nv052268rm`). Without the magic the PMU is not
                // publishing its build identification yet; posting would
                // time out and poison the transport.
                const BUILD_MAGIC: u32 = 0xa7c6_6ad2;
                let mut magic = self.init_build_magic();
                let mut waited_us = 0u32;
                while magic != BUILD_MAGIC && waited_us < 2_000_000 {
                    unsafe { nv_rs_os_busy_us(1_000) };
                    waited_us += 1_000;
                    magic = self.init_build_magic();
                }
                self.parts.notes.note(0x504d_00b6, waited_us);
                self.parts.notes.note(0x504d_00b7, magic);
                if magic != BUILD_MAGIC {
                    let _ = transport;
                    return Ok(());
                }
                // OEM order: the nine Perf/PMGR groups (INIT commands 1-9)
                // precede the three VOLT groups. `v100_pmu_power` builds them
                // from this card's VBIOS; post them before VOLT so the PMU's
                // VFE/PMGR state exists when the VOLT handler runs.
                #[cfg(not(nv_rs_edu_guest))]
                if unsafe { nv_rs_v100_pmu_power() } {
                    runtime_pmu_power_bringup(self);
                }
                let req_volt_uv = auto_volt_target_uv(self, override_uv);
                let saved_wait = *field!(self, wait_us_override);
                let wait_us = unsafe { nv_rs_volt_wait_us() };
                *field!(self, wait_us_override) =
                    if wait_us != 0 { Some(wait_us) } else { None };
                let late_set = unsafe { nv_rs_volt_set_late() };
                let (raised, live, init_ok) =
                    runtime_pmu_volt_init_and_scale(self, transport, req_volt_uv, !late_set);
                *field!(self, wait_us_override) = saved_wait;
                *field!(self, volt_raised) = raised;
                *field!(self, live_volt_uv) = live;
                // Late mode leaves the flag clear only when the groups and
                // LOAD reached the PMU, so the R1 path may run SET-only.
                if !late_set || !init_ok {
                    *field!(self, volt_attempted) = true;
                }
            }
        }
        let _ = transport;
        Ok(())
    }
    /// Log the failing command-publication step when the VOLT override is
    /// active. The CMDSTEP line names allocation/surface/flush/head/wait
    /// instead of leaving a bare `Err(0x56)` in the VOLT status.
    fn command_step(&mut self, unit: u8, function: u8, step: u8, status: NvStatus) {
        if unsafe { nv_rs_v100_p0_volt_uv() } == 0 {
            return;
        }
        let gpu_id = unsafe { nv_rs_pci_gpu_id(self.registers.pci_token()) };
        unsafe {
            nv_rs_cmd_step_log(
                gpu_id,
                u32::from(unit),
                u32::from(function),
                u32::from(step),
                status.0,
            );
        }
        if step == 15 || step == 16 {
            // `pmu_level::interrupt_pass` only samples PMC_INTR_0, so a PMU
            // halt is invisible in this phase: the transport sees a wait
            // timeout. Read the PMU's own IRQSTAT/CPUCTL and message queue
            // indices so a halt can be told from a slow reply.
            let irq = self.registers.read32(pmu_irq_service::IRQSTAT).unwrap_or(0);
            let cpuctl = self.registers.read32(0x0010_a100).unwrap_or(0);
            let head = self.registers.read32(pmu_fbq::MSGQ_HEAD).unwrap_or(0);
            let tail = self.registers.read32(pmu_fbq::MSGQ_TAIL).unwrap_or(0);
            // `io.halted()` is not reached in this phase (no interrupt entry),
            // so take the same EXCI/PC reads here. 0x0e is the OEM PC read;
            // 0x15 is Scottcjn's (issue #353) LS-image PC.
            let exci = self.registers.read32(0x0010_a0d0).unwrap_or(0);
            let dbg = self.registers.read32(0x0010_a094).unwrap_or(0);
            let _ = self.registers.write32(0x0010_a200, 0x0000_0e08);
            let pc0e = self.registers.read32(0x0010_a20c).unwrap_or(0);
            let _ = self.registers.write32(0x0010_a200, 0x0000_1508);
            let pc15 = self.registers.read32(0x0010_a20c).unwrap_or(0);
            self.parts.notes.note(0x504d_00b0, irq);
            self.parts.notes.note(0x504d_00b1, cpuctl);
            self.parts.notes.note(0x504d_00b2, head);
            self.parts.notes.note(0x504d_00b3, tail);
            self.parts.notes.note(0x504d_00b8, exci);
            self.parts.notes.note(0x504d_00b9, dbg);
            self.parts.notes.note(0x504d_00ba, pc0e);
            self.parts.notes.note(0x504d_00bb, pc15);
            // The ucode handler at 0x25d80 loads a byte from [$r12] and exits
            // unless it is 2. ICD 0x0e is r14 (the PR reads it as such), so
            // r12 is 0x0c. Read r12, then the first word at that address
            // through the Falcon data window (0x10a1c0 index / 0x10a1c4 data).
            let _ = self.registers.write32(0x0010_a200, 0x0000_0c08);
            let r12 = self.registers.read32(0x0010_a20c).unwrap_or(0);
            let _ = self.registers.write32(0x0010_a1c0, r12);
            let at_r12 = self.registers.read32(0x0010_a1c4).unwrap_or(0);
            self.parts.notes.note(0x504d_00bc, r12);
            self.parts.notes.note(0x504d_00bd, at_r12);
            // `D[$r12]` is relative to the data memory base (DMB, ICD 0x17);
            // also read the word-scaled address for comparison.
            let _ = self.registers.write32(0x0010_a200, 0x0000_1708);
            let dmb = self.registers.read32(0x0010_a20c).unwrap_or(0);
            let dmb_addr = r12.wrapping_add(dmb);
            let _ = self.registers.write32(0x0010_a1c0, dmb_addr);
            let at_dmb = self.registers.read32(0x0010_a1c4).unwrap_or(0);
            let _ = self.registers.write32(0x0010_a1c0, r12 << 2);
            let at_word = self.registers.read32(0x0010_a1c4).unwrap_or(0);
            self.parts.notes.note(0x504d_00c1, dmb);
            self.parts.notes.note(0x504d_00c2, at_dmb);
            self.parts.notes.note(0x504d_00c3, at_word);
        }
    }
    /// Name the reply-queue refusal instead of leaving a bare `Err(0x56)`.
    /// The C side filters on `v100_p0_volt_uv`, so this is silent unless the
    /// VOLT override is being tested.
    fn receive_fail(
        &mut self,
        reason: u8,
        message: &[u8; pmu_fbq::MESSAGE_ELEMENT as usize],
        want_sequence: u8,
        head: u32,
        tail: u32,
    ) {
        let gpu_id = unsafe { nv_rs_pci_gpu_id(self.registers.pci_token()) };
        unsafe {
            nv_rs_pmu_rx_fail_log(
                gpu_id,
                u32::from(reason),
                u32::from(message[0]),
                u32::from(message[0x14]),
                u32::from(want_sequence),
                head,
                tail,
                u32::from(message[1]),
                u32::from(message[0x0a]),
            );
        }
    }
    fn gpu_section(&mut self, _begin: bool) -> Result<(), NvStatus> {
        self.section()
    }
    /// `_nv043198rm`: the three Falcons are registered with byte +3ac clear.
    fn falcon_lookup(&mut self, falcon: u32) -> Result<Option<bool>, NvStatus> {
        Ok(match falcon {
            pmu_fbq::FALCON_SEC2
            | pmu_fbq::FALCON_FECS
            | pmu_fbq::FALCON_GPCCS
            | wpr_blob::FALCON_NVDEC => Some(pmu_level::GV100_FALCON_3AC),
            _ => None,
        })
    }
    /// The statistics of `_nv052459rm` are not kept: their timer read is
    /// not provided, and nothing reads them.
    fn event_time(&mut self) -> Result<u32, NvStatus> {
        Ok(0)
    }
    /// Every event is logged and dropped, as the original drops a pair it
    /// has no function for. The functions it does have belong to engines
    /// that do not exist on this path.
    fn event(
        &mut self,
        handler: Option<&'static pmu_events::Handler>,
        message: &[u8; pmu_fbq::MESSAGE_ELEMENT as usize],
    ) -> Result<NvStatus, NvStatus> {
        let detach = (message[5], message[6]) == pmu_events::DETACHED;
        self.parts.notes.note(
            NOTE_EVENT,
            u32::from(message[5]) << 24
                | u32::from(message[6]) << 16
                | u32::from(message[1]) << 8
                | u32::from(handler.is_some())
                | u32::from(detach) << 1,
        );
        self.parts.notes.note(
            NOTE_EVENT_LENGTH,
            u32::from(u16::from_le_bytes([message[0xa], message[0xb]]))
                | u32::from(u16::from_le_bytes([message[0xc], message[0xd]])) << 16,
        );
        *field!(self, events) += 1;
        Ok(NvStatus::OK)
    }
    fn state_dump(&mut self, kind: u32) -> Result<(), NvStatus> {
        self.parts.notes.note(NOTE_DUMP, 0x100 | kind);
        Ok(())
    }
    /// The halt function `_nv052476rm` is not reproduced: the PMU halted,
    /// and the wait that saw it ends.
    fn halted(&mut self) -> Result<(), NvStatus> {
        let exci = self.registers.read32(0x0010_a0d0).unwrap_or(0);
        let dbg = self.registers.read32(0x0010_a094).unwrap_or(0);
        let _ = self.registers.write32(0x0010_a200, 0x0000_0e08);
        let pc = self.registers.read32(0x0010_a20c).unwrap_or(0);
        // Issue #353 (Scottcjn, V100-SXM2): ICD index 0x15 returns a PC
        // inside the PMU LS image (0x25d86) where index 0x0e returns the
        // bootloader-range 0x560. Log both; 0x6b is unused by the public
        // diagnostic notes (0x67/0x68) and the halt-clear pair (0x69/0x6a).
        let _ = self.registers.write32(0x0010_a200, 0x0000_1508);
        let pc15 = self.registers.read32(0x0010_a20c).unwrap_or(0);
        self.parts.notes.note(NOTE_DUMP, 0x200);
        self.parts.notes.note(NOTE_DUMP + 1, exci);
        self.parts.notes.note(NOTE_DUMP + 2, dbg);
        self.parts.notes.note(NOTE_DUMP + 3, pc);
        self.parts.notes.note(NOTE_DUMP + 8, pc15);
        // `_nv052476rm` ends with `_nv053912rm(0x10a100, 0, 2, 0)`. The
        // exact width/sequence is not proven, so the clear is opt-in: the
        // ACR unload runs on the PMU, and clearing the halt status may let
        // it run instead of leaving dead0007 for a cold power off.
        if unsafe { nv_rs_pmu_halt_clear() } {
            let before = self.registers.read32(0x0010_a100).unwrap_or(0);
            let _ = self.registers.write32(0x0010_a100, 0);
            let after = self.registers.read32(0x0010_a100).unwrap_or(0);
            // 0x69/0x6a: 0x67/0x68 are the public diagnostic CPUCTL/IRQSTAT
            // notes (issue #353), so keep the clear values distinct.
            self.parts.notes.note(NOTE_DUMP + 6, before);
            self.parts.notes.note(NOTE_DUMP + 7, after);
        }
        self.unavailable(SERVICE_HALT)
    }
}

impl pmu_level::MemoryIo for PmuIo<'_, '_> {
    type Timeout = u64;
    fn timeout_start(&mut self) -> Result<u64, NvStatus> {
        Ok(self.deadline(0))
    }
    fn timeout_check(&mut self, timeout: &mut u64, _line: u32) -> Result<NvStatus, NvStatus> {
        Ok(Self::expired(*timeout))
    }
    fn yield_now(&mut self) -> Result<(), NvStatus> {
        Ok(())
    }
    /// `_nv043006rm` never acts on a GV100 (core `pmu_level::lpwr_043006_acts`).
    fn lpwr_043006(&mut self, _enable: bool) -> Result<NvStatus, NvStatus> {
        Ok(NvStatus::OK)
    }
}

impl pmu_unload::Io for PmuIo<'_, '_> {
    /// `_nv044310rm(gpu, MemorySystem, 0)`; the Unload does not test its
    /// status.
    fn memory_system_quiesce(&mut self) -> Result<(), NvStatus> {
        let status = pmu_level::memory_system_044310(self, 0, true)?;
        self.parts.notes.note(NOTE_QUIESCE, status.0);
        Ok(())
    }
    /// `_nv052253rm` needs the services of the ACR unload (its halt request
    /// programs the flush page), which this provider does not hold: the
    /// level runs it right after the Unload returned, and the unmappings
    /// that follow it in the original wait for it.
    fn reset_after_failure(&mut self) -> Result<(), NvStatus> {
        *field!(self, reset_pending) = true;
        Ok(())
    }
    /// `_nv052598rm`: the surface's CPU mapping and its mapping in the PMU
    /// address space.
    fn surface_cpu_unmap(&mut self) -> Result<(), NvStatus> {
        self.unmap_or_defer(0)
    }
    /// `_nv052624rm`: the second surface (PMU+e88).
    fn surface_unmap(&mut self) -> Result<(), NvStatus> {
        self.unmap_or_defer(1)
    }
    /// `_nv052322rm`: the buffer.
    fn buffer_unmap(&mut self) -> Result<(), NvStatus> {
        self.unmap_or_defer(2)
    }
}

impl fecs_mailbox::SubmitIo for PmuIo<'_, '_> {
    type Unavailable = NvStatus;
    /// The Lpwr preparation of `_nv033685rm` is empty with a control word
    /// of zero (reports/gpu-graphics-fecs-start-validation.json).
    fn prepare_submit(&mut self, _raw_method: u32) -> Result<(), NvStatus> {
        Ok(())
    }
}

impl fecs_mailbox::WaitIo for PmuIo<'_, '_> {
    type Unavailable = NvStatus;
    fn reset_timeout(&mut self) -> Result<NvStatus, NvStatus> {
        Ok(NvStatus::OK)
    }
    /// As at the lower levels: the interval on the Linux monotonic clock,
    /// without the thread-state timeout and the flags.
    fn start_timer(&mut self, window: fecs_mailbox::Window) -> Result<(), NvStatus> {
        let deadline = self.within_budget(
            crate::clock::LinuxClock
                .monotonic_ns()
                .saturating_add(u64::from(window.interval) * 1000),
        );
        *field!(self, fecs_deadline_ns) = deadline;
        Ok(())
    }
    fn check_timeout(&mut self) -> Result<NvStatus, NvStatus> {
        Ok(Self::expired(*field!(self, fecs_deadline_ns)))
    }
    fn invalid_condition(
        &mut self,
        _side: fecs_mailbox::Side,
        operation: u32,
    ) -> Result<(), NvStatus> {
        self.parts
            .notes
            .note(NOTE_DIAGNOSTIC, 0x4000_0000 | operation);
        Ok(())
    }
    fn extra_work_033180(&mut self) -> Result<(), NvStatus> {
        Ok(())
    }
    fn yield_049819(&mut self) -> Result<(), NvStatus> {
        Ok(())
    }
    fn report_failure(
        &mut self,
        kind: fecs_mailbox::FailureKind,
        _tag: u32,
        index: u32,
        value: u32,
    ) -> Result<(), NvStatus> {
        let kind = match kind {
            fecs_mailbox::FailureKind::Timeout => 1,
            fecs_mailbox::FailureKind::Rejected => 2,
        };
        self.parts
            .notes
            .note(NOTE_FECS_FAILURE, kind << 24 | (index & 0xff) << 16);
        self.parts.notes.note(NOTE_FECS_FAILURE_VALUE, value);
        Ok(())
    }
}

impl fecs::Io for PmuIo<'_, '_> {
    /// Graphics+10e0 `_nv031609rm`: the FECS start, and when it returned
    /// zero the GPCCS start; the status of the last one called.
    fn start_falcons(&mut self) -> Result<NvStatus, NvStatus> {
        let environment = self.parts.fixed.environment();
        let falcon = field!(self, fecs);
        let started = ls::fecs_start(self, falcon, &environment, ls::FecsInputs::GV100);
        let status = self.falcon_status(started, NOTE_FECS_START)?;
        *field!(self, fecs_start) = Some(status.0);
        if status != NvStatus::OK {
            return Ok(status);
        }
        let falcon = field!(self, gpccs);
        let started = ls::gpccs_start(self, falcon, &environment);
        let status = self.falcon_status(started, NOTE_GPCCS_START)?;
        *field!(self, gpccs_start) = Some(status.0);
        Ok(status)
    }
    fn assertion(&mut self, line: u32) -> Result<(), NvStatus> {
        self.parts.notes.note(NOTE_DIAGNOSTIC, line);
        Ok(())
    }
    fn status_report(&mut self, status: NvStatus, line: u32) -> Result<(), NvStatus> {
        self.parts.notes.note(
            NOTE_DIAGNOSTIC,
            0x8000_0000 | line << 16 | status.0 & 0xffff,
        );
        Ok(())
    }
}

impl PmuIo<'_, '_> {
    /// Logs a Falcon routine's result; a refusal of the core is a provider
    /// failure of the caller.
    fn falcon_status(
        &mut self,
        result: Result<NvStatus, ls::Error>,
        code: u32,
    ) -> Result<NvStatus, NvStatus> {
        let result = match result {
            Ok(status) => Ok(status),
            Err(ls::Error::Provider(status)) => Err(status),
            Err(ls::Error::Unsupported(text)) => {
                self.parts.notes.note(NOTE_REFUSAL_TEXT, text_code(text));
                Err(NvStatus::NOT_SUPPORTED)
            }
        };
        self.parts.notes.note(code, status_code(result));
        result
    }
}

/// The PMC mask of the PMU's row of the interrupt table.
fn pmu_pmc_mask() -> u32 {
    let mut mask = 0;
    for row in &intr_table::FIXED_ROWS {
        if row.engine == PMU_ENGINE {
            mask = row.pmc;
        }
    }
    mask
}

/// A page-aligned coherent allocation (zeroed by the adapter) and its bus
/// address.
fn system_memory(dma: &mut LinuxDma, bytes: u64) -> Option<(Backing, DeviceMapping)> {
    let backing = dma.allocate(bytes, PAGE).ok()?;
    match dma.map(&backing) {
        Ok(mapping) => Some((backing, mapping)),
        Err(_) => {
            let _ = dma.release(&backing);
            None
        }
    }
}

fn system_release(dma: &mut LinuxDma, memory: (Backing, DeviceMapping)) -> bool {
    let unmapped = dma.unmap(&memory.0, &memory.1).is_ok();
    dma.release(&memory.0).is_ok() && unmapped
}

#[inline(never)]
fn log_registers(guard: &mut LockedGpuRegisters, notes: &Notes, list: &[u32], code: u32) {
    for (index, &offset) in list.iter().enumerate() {
        if let Ok(value) = guard.read(offset) {
            notes.note(code + index as u32, value);
        }
    }
}

/// A loader record of the container, decoded into `scratch`.
#[inline(never)]
fn loader_record<'a>(
    pack: &Pack<'_>,
    descriptor: u32,
    scratch: &'a mut [u8],
    workspace: &mut Workspace,
) -> Option<&'a [u8]> {
    let record = pack.descriptor(descriptor)?;
    let bytes = record.header.decoded_size as usize;
    let output = scratch.get_mut(..bytes)?;
    firmware_unpack::unpack(
        record.header,
        record.stored,
        output,
        workspace,
        firmware_unpack::Limits {
            max_output: bytes,
            max_blocks: 4096,
            max_symbols: 1 << 24,
        },
    )
    .ok()?;
    Some(output)
}

/// What the level needs from the levels below, and its results.
pub(crate) struct Level<'a> {
    pub(crate) lease: &'a GpuLease,
    pub(crate) firmware: &'a Result<LoadedPack, firmware_pack::Error>,
    pub(crate) plan: &'a bar2_setup::Plan,
    pub(crate) computed: &'a placement::Placement,
    pub(crate) placed: Option<Placed>,
    /// The ACR level's result (load, this level, unload).
    pub(crate) acr: Option<Result<(), i32>>,
    /// This level's own result; `None` when the ACR level did not call it.
    pub(crate) result: Option<Result<(), i32>>,
    /// Graphics+15ab, once the level read it.
    pub(crate) skip_reset: Option<bool>,
    /// The Graphics level completed its StateUnload after a Falcon start.
    pub(crate) falcons_started: bool,
}

impl Between for Level<'_> {
    fn run(
        &mut self,
        guard: &mut LockedGpuRegisters,
        _records: &[EngineRecord],
        heap: &placement::InternalHeap<4>,
    ) {
        let mut inner = Inner {
            lease: self.lease,
            firmware: self.firmware,
            computed: self.computed,
            fixed: None,
            storage: None,
            result: None,
            falcons_started: false,
        };
        self.acr = Some(acr_bringup::run(
            self.lease,
            guard,
            self.firmware,
            self.plan,
            self.computed.comptag_store,
            *heap,
            self.placed,
            Some(&mut inner),
        ));
        self.result = inner.result;
        self.falcons_started = inner.falcons_started;
        self.skip_reset = inner
            .fixed
            .as_ref()
            .and_then(|fixed| fixed.software.skip_reset.ok())
            .map(|value| value.is_some_and(|value| value != 0));
    }
}

impl Level<'_> {
    /// Graphics PostUnload `_nv033666rm` (core `gr_fecs_start::post_unload`),
    /// after the host unload: Graphics is disabled in PMC, which stops FECS
    /// and GPCCS whatever the level's PMC restore finds to restore. Only
    /// after a Falcon start.
    pub(crate) fn post_unload(&self, guard: &mut LockedGpuRegisters) {
        let (true, Some(skip)) = (self.falcons_started, self.skip_reset) else {
            return;
        };
        struct Post<'a>(&'a mut LockedGpuRegisters);
        impl RegisterIo for Post<'_> {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                RegisterIo::read32(self.0, offset)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                RegisterIo::write32(self.0, offset, value)
            }
        }
        impl fecs::PostUnloadIo for Post<'_> {
            fn delay_us(&mut self, microseconds: u32) -> Result<(), NvStatus> {
                unsafe { nv_rs_os_busy_us(microseconds) };
                Ok(())
            }
        }
        let notes = Notes(guard.pci_token());
        let status = fecs::post_unload(&mut Post(guard), skip);
        notes.note(NOTE_POST_UNLOAD, status_code(status));
    }
}

/// The part that runs inside the ACR level.
struct Inner<'a> {
    lease: &'a GpuLease,
    firmware: &'a Result<LoadedPack, firmware_pack::Error>,
    computed: &'a placement::Placement,
    fixed: Option<Fixed>,
    /// Storage of the `Persist`.
    storage: Option<Storage>,
    result: Option<Result<(), i32>>,
    falcons_started: bool,
}

impl Inner<'_> {
    fn refuse(&mut self, notes: &Notes, reason: u32) -> bool {
        notes.note(NOTE_REFUSAL, reason);
        notes.note(NOTE_STAGE, STAGE_REFUSED);
        self.result = Some(Err(-95));
        false
    }
}

/// The boot words of the PMU image and the OS word of the SEC2 image.
#[inline(never)]
fn image_words(prepared: &Prepared<'_>) -> Option<(pmu_level::BootWords, u32)> {
    let scratch = Storage::zeroed(RECORD_BYTES)?;
    // Exclusively owned and zeroed until the end of this function.
    let scratch = unsafe {
        core::slice::from_raw_parts_mut(scratch.pointer.cast::<u8>().as_ptr(), RECORD_BYTES)
    };
    // Called between the steps of the ACR level.
    let workspace = unsafe { prepared.workspace() };
    let boot = pmu_level::pmu_boot_words(prepared.pack, scratch, workspace)?;
    let record = loader_record(
        prepared.pack,
        wpr_blob::gv100::SEC2_LOADER,
        scratch,
        workspace,
    )?;
    Some((boot, ls::loader_os_word(record)?))
}

impl WhileLoaded for Inner<'_> {
    /// Every refusal of the level: nothing is written before it returns.
    #[inline(never)]
    fn prepare(
        &mut self,
        guard: &mut LockedGpuRegisters,
        prepared: &Prepared<'_>,
        composed: &wpr_blob::Composed,
    ) -> bool {
        let notes = Notes(guard.pci_token());
        let Ok(software) = software(self.lease, guard) else {
            return self.refuse(&notes, REFUSAL_SOFTWARE);
        };
        notes.note(
            NOTE_GPU_BYTES,
            u32::from(software.gpu_90c)
                | u32::from(software.gpu_916) << 1
                | u32::from(software.gpu_6d59) << 2
                | u32::from(software.gpu_998) << 3
                | u32::from(software.gpu_92b) << 4
                | u32::from(software.gpu_934) << 5
                | u32::from(software.gpu_90e) << 6
                | u32::from(software.gpu_4de2) << 7
                | u32::from(software.gpu_c98) << 8
                | u32::from(software.gpu_d78) << 9
                | (software.gpu_1e18 & 0xffff) << 16,
        );
        let flags = prepared.software.flags;
        let check = prepared.extra.check;
        let (Ok(size_keys), Ok(_)) = (software.size_keys, software.skip_reset) else {
            return self.refuse(&notes, REFUSAL_SOFTWARE);
        };
        if size_keys {
            return self.refuse(&notes, REFUSAL_REGISTRY_KEY);
        }
        // The request gates of `_nv052461rm` and the service gates: a GPU
        // that is attached and running. GPU+69e4 == 4 reorders the PMU Load.
        if check.word_69e4 == 4
            || software.gpu_998
            || software.gpu_92b
            || (software.gpu_d78 && !software.gpu_c98)
            || !flags.byte_915
            || flags.byte_917
            || flags.byte_918
            || flags.byte_919
            || flags.byte_926
            || !inputs::attached(check.word_908)
        {
            return self.refuse(&notes, REFUSAL_GPU_STATE);
        }
        if software.gpu_1e18 == 0 {
            return self.refuse(&notes, REFUSAL_TIMEOUT);
        }
        // Bits of the Falcons this level starts must be clear: with a bit
        // set the original leaves that Falcon to another start.
        let Some(lsfm_198) = prepared.lsfm_198 else {
            return self.refuse(&notes, REFUSAL_LSFM);
        };
        notes.note(NOTE_LSFM_MASK, lsfm_198);
        if lsfm_198 & (1 << ls::ID_SEC2 | 1 << ls::ID_FECS | 1 << ls::ID_GPCCS) != 0 {
            return self.refuse(&notes, REFUSAL_LSFM);
        }
        let Some((boot, sec2_os)) = image_words(prepared) else {
            return self.refuse(&notes, REFUSAL_IMAGE_RECORD);
        };
        notes.note(NOTE_PMU_BOOT_VECTOR, boot.boot_vector);
        notes.note(NOTE_PMU_OS, boot.os_version);
        notes.note(NOTE_SEC2_OS, sec2_os);
        if ls::sec2_boot_descriptor(prepared.region_image(), composed).is_none() {
            return self.refuse(&notes, REFUSAL_SEC2_DESCRIPTOR);
        }
        let surface_bytes = u64::from(pmu_surface_size::GV100_SUPER_SURFACE_BYTES);
        let placed = prepared.placed;
        if placed.pmu_surface.bytes < surface_bytes
            || surface_bytes.div_ceil(PAGE) * PAGE + 16 * PAGE > prepared.plan.bar2_mapping_bytes()
        {
            return self.refuse(&notes, REFUSAL_SURFACE);
        }
        let storage = Storage::zeroed(core::mem::size_of::<Persist>())
            .filter(|storage| storage.aligned_for::<Persist>());
        if storage.is_none() {
            return self.refuse(&notes, REFUSAL_STORAGE);
        }
        self.storage = storage;
        self.fixed = Some(Fixed {
            default_us: prepared.software.default_us,
            gpu_cac: prepared.software.gpu_cac,
            flags,
            word_908: check.word_908,
            word_69e4: check.word_69e4,
            gpu_91d: prepared.extra.gpu_91d,
            gpu_4de4: prepared.software.gpu_4de4,
            software,
            acr: ls::Acr {
                byte_37b: prepared.acr.byte_37b,
                byte_391: prepared.acr.byte_391,
            },
            lsfm_198,
            gpu_6d41: prepared.gpu_6d41,
            boot,
            sec2_os,
            instance: placed.pmu_instance.address,
            surface: placed.pmu_surface.address,
            surface_bytes,
        });
        true
    }

    #[inline(never)]
    fn run(
        &mut self,
        io: &mut AcrIo<'_>,
        prepared: &Prepared<'_>,
        composed: &wpr_blob::Composed,
        used: &wpr_blob::Gv100Inputs,
        falcon: &mut acr_unload::PmuFalcon,
    ) {
        let notes = Notes(io.registers.pci_token());
        let (Some(fixed), Some(storage)) = (self.fixed.as_ref(), self.storage.as_ref()) else {
            return;
        };
        let persist = storage.pointer.cast::<Persist>();
        let Some(descriptor) = ls::sec2_boot_descriptor(prepared.region_image(), composed) else {
            return;
        };
        #[cfg(not(nv_rs_edu_guest))]
        let nvdec_wpr_addr = composed
            .clients
            .iter()
            .flatten()
            .find(|p| p.falcon_id == wpr_blob::FALCON_NVDEC)
            .map(|p| used.region_base + u64::from(p.placement.image_offset));
        #[cfg(nv_rs_edu_guest)]
        let _ = used;
        let mut steps = 0;
        let graphics;
        let unloaded;
        {
            let mut parts = Parts {
                notes: Notes(notes.0),
                persist,
                fixed,
                plan: prepared.plan,
                computed: self.computed,
                heap: &mut io.heap,
                dma: io.dma.as_mut(),
                words: io.words,
                record: &mut io.record,
                records: io.records,
            };
            let registers = &mut *io.registers;
            if init_locked(registers, &mut parts) {
                steps |= STEP_FILLS;
            }
            let mut start = Start {
                parts: &mut parts,
                descriptor,
                #[cfg(not(nv_rs_edu_guest))]
                firmware: self.firmware.as_ref().ok(),
                #[cfg(not(nv_rs_edu_guest))]
                nvdec_wpr_addr,
                steps,
                ran: false,
            };
            // Without the fills the PMU has no memory to start in: the
            // Graphics level still runs, as level 7 does.
            let mut level = gr_bringup::Level::new(self.lease, self.firmware, self.computed);
            level.while_loaded = Some(&mut start);
            graphics = gr_bringup::run(&mut level, registers, io.records);
            steps = start.steps;
            self.falcons_started = start.ran;
            notes.note(
                NOTE_GRAPHICS,
                match graphics {
                    Ok(()) => 0,
                    Err(errno) => errno as u32,
                },
            );
            if graphics.is_ok() {
                steps |= STEP_GRAPHICS;
            }
            unloaded = pmu_unload_step(registers, &mut parts);
        }
        // What the class's Unload leaves of the PMU Falcon, for the
        // launcher of the ACR unload: bytes +3a7, +3aa and +3af clear.
        let state = unsafe { (*persist.as_ptr()).kernel_state };
        if unloaded.ran || unloaded.fallback {
            *falcon = acr_unload::PmuFalcon::default();
        }
        // Whether the PMU is known stopped: its Unload detached it, or the
        // reset sequence below returns 0.
        let mut pmu_stopped = unloaded.ran && unloaded.detached && !unloaded.reset;
        if unloaded.reset {
            // `_nv052253rm` with the ACR level's services, then the
            // unmappings that waited for it.
            let mut unload = core::mem::MaybeUninit::uninit();
            acr_bringup::unload_inputs(prepared, &mut unload);
            // Written completely by `unload_inputs`.
            let unload = unsafe { unload.assume_init_ref() };
            let status = acr_unload::pmu_reset_sequence(io, falcon, unload);
            pmu_stopped = status == Ok(NvStatus::OK);
            notes.note(
                NOTE_RESET,
                match status {
                    Ok(status) => status.0,
                    Err(_) => 0x8000_0000,
                },
            );
        }
        let cleaned = {
            let mut parts = Parts {
                notes: Notes(notes.0),
                persist,
                fixed,
                plan: prepared.plan,
                computed: self.computed,
                heap: &mut io.heap,
                dma: io.dma.as_mut(),
                words: io.words,
                record: &mut io.record,
                records: io.records,
            };
            cleanup(&mut *io.registers, &mut parts, pmu_stopped)
        };
        if unloaded.ran
            && unloaded.detached
            && !unloaded.reset
            && state == pmu_irq_service::STATE_NONE
        {
            steps |= STEP_PMU_UNLOAD;
        }
        if cleaned {
            steps |= STEP_CLEANUP;
        }
        let service = unsafe { (*persist.as_ptr()).service };
        if service != 0 {
            notes.note(NOTE_SERVICE, service);
        }
        notes.note(NOTE_STEPS, steps);
        log_registers(io.registers, &notes, &AFTER_UNLOAD, NOTE_AFTER_UNLOAD);
        self.result = Some(if steps == STEPS_ALL {
            notes.note(NOTE_STAGE, STAGE_COMPLETED);
            Ok(())
        } else {
            notes.note(NOTE_STAGE, STAGE_FAILED);
            Err(-5)
        });
    }
}

/// PMU InitLocked as far as it touches the device (`_nv051858rm`): the
/// subcontext count the instance block will carry, the zero fills of the
/// instance block and of the surface, and the two system-memory
/// allocations. Made after the ACR load (the original makes them before).
#[inline(never)]
fn init_locked(registers: &mut LockedGpuRegisters, parts: &mut Parts<'_>) -> bool {
    let (persist, fixed, plan) = (parts.persist, parts.fixed, parts.plan);
    // Nothing reads the state before this.
    unsafe { Persist::initialise(persist.as_ptr(), 0) };
    let mut io = PmuIo { registers, parts };
    // #136 / #484: capture the GV100 VBIOS now, while the PMU is confirmed stopped/halted
    // (reading the PROM while a PMU is running halts it on its next command, VFIO VM).
    // Used when `v100_pmu_power=1` or automatically as fallback when baseboard INA3221 is
    // absent; dropped immediately after `runtime_ina3221_init` when not needed.
    #[cfg(not(nv_rs_edu_guest))]
    {
        let cpuctl = io.registers.read32(0x0010_a100).unwrap_or(0);
        let pmu_stopped = cpuctl == 0 || (cpuctl & 0x10) != 0;
        if unsafe { nv_rs_v100_pmu_power() } || pmu_stopped {
            let captured = pmu_vbios_capture(&mut io);
            // Stage 1: VBIOS capture failed (error code, see `pmu_vbios_capture`); 2 = not a
            // GV100, which is expected and not logged.
            if let Err(e) = captured.as_ref() {
                if *e != 2 {
                    let gpu_id = unsafe { nv_rs_pci_gpu_id(io.registers.pci_token()) };
                    unsafe { nv_rs_pmu_power_log(gpu_id, 1, *e, 0, 0) };
                }
            }
            *field!(io, pmu_vbios) = captured.ok();
        }
    }
    // KernelFifo+170 (core `gr_fecs_start::subcontext_count`): the original
    // reads it once, before the FIFO load, and keeps the value.
    let subcontexts = match fecs::subcontext_count(&mut io, GV100_KFIFO_44D) {
        Ok(count) if count != 0 => count,
        _ => return false,
    };
    io.parts.notes.note(NOTE_SUBCONTEXTS, subcontexts);
    unsafe {
        (&raw mut (*persist.as_ptr()).space).write(pmu_bar2::Space::new(PAGE as u32, subcontexts))
    };
    let filled = field!(io, space).instance_block_zero(&mut io, plan, fixed.instance);
    io.parts.notes.note(
        NOTE_FILL_INSTANCE,
        status_code(filled.map(|()| NvStatus::OK)),
    );
    if filled.is_err() {
        return false;
    }
    let filled = field!(io, space).surface_zero(&mut io, plan, fixed.surface, fixed.surface_bytes);
    io.parts.notes.note(
        NOTE_FILL_SURFACE,
        status_code(filled.map(|()| NvStatus::OK)),
    );
    if filled.is_err() {
        return false;
    }
    let Some(dma) = io.parts.dma.as_deref_mut() else {
        return false;
    };
    let buffer = system_memory(dma, BUFFER_BYTES);
    let second = system_memory(dma, SECOND_BYTES);
    *field!(io, buffer) = buffer;
    *field!(io, second) = second;
    let (Some(buffer), Some(second)) = (buffer, second) else {
        return false;
    };
    io.parts
        .notes
        .note(NOTE_BUFFER_BUS, (buffer.1.address >> 12) as u32);
    io.parts
        .notes
        .note(NOTE_SECOND_BUS, (second.1.address >> 12) as u32);
    true
}

/// The part that runs inside the Graphics level, with Graphics loaded.
struct Start<'a, 'b> {
    parts: &'a mut Parts<'b>,
    descriptor: &'a [u8; ls::BOOT_DESCRIPTOR_BYTES],
    #[cfg(not(nv_rs_edu_guest))]
    firmware: Option<&'a LoadedPack>,
    #[cfg(not(nv_rs_edu_guest))]
    nvdec_wpr_addr: Option<u64>,
    steps: u32,
    /// A Falcon start was attempted.
    ran: bool,
}

#[cfg(not(nv_rs_edu_guest))]
const NVENC_UCODE_DESC: u32 = 0x114_acd0;
#[cfg(not(nv_rs_edu_guest))]
const NVENC_SEGMENTS_DESC: u32 = 0x114_ae08;

#[cfg(not(nv_rs_edu_guest))]
const fn nvenc_ucode_vram(vram_usable: u64) -> u64 {
    let (cursor, _, _) = crate::rmapi_engine::gv100_vram_window(vram_usable);
    cursor
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn pramin_copy_bytes(regs: &mut LockedGpuRegisters, vram_phys: u64, src: &[u8]) {
    let saved = RegisterIo::read32(regs, 0x1700).unwrap_or(0);
    let mut off = 0usize;
    let mut cur_win = u32::MAX;
    while off < src.len() {
        let addr = vram_phys + off as u64;
        let win = (addr >> 16) as u32;
        if win != cur_win {
            let _ = RegisterIo::write32(regs, 0x1700, win);
            cur_win = win;
        }
        let b0 = src[off];
        let b1 = if off + 1 < src.len() { src[off + 1] } else { 0 };
        let b2 = if off + 2 < src.len() { src[off + 2] } else { 0 };
        let b3 = if off + 3 < src.len() { src[off + 3] } else { 0 };
        let w = u32::from_le_bytes([b0, b1, b2, b3]);
        let _ = RegisterIo::write32(regs, 0x70_0000 + ((addr & 0xffff) as u32), w);
        off += 4;
    }
    let _ = RegisterIo::write32(regs, 0x1700, saved);
    let _ = RegisterIo::write32(regs, 0x7_0000, 1);
    let _ = RegisterIo::read32(regs, 0x7_0000);
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn runtime_nvdec_boot(io: &mut PmuIo<'_, '_>, nvdec_wpr_addr: u64) {
    let notes = Notes(io.registers.pci_token());
    let base = flcn::NVDEC_BASE; // 0x84000
                                 // Ensure NVDEC0 PMC enable bit (bit 15) is set and reset Falcon (slot_128) before LSFM.
    if let Ok(pmc) = RegisterIo::read32(io.registers, 0x200) {
        if pmc & (1 << 15) == 0 {
            let _ = RegisterIo::write32(io.registers, 0x200, pmc | (1 << 15));
            unsafe { nv_rs_os_busy_us(10) };
        }
    }
    if let Ok(rst) = RegisterIo::read32(io.registers, base + ls::ENGINE_RESET) {
        let _ = RegisterIo::write32(io.registers, base + ls::ENGINE_RESET, rst | 1);
        let _ = RegisterIo::write32(io.registers, base + ls::ENGINE_RESET, rst & !1);
    }
    for _ in 0..10_000 {
        let v = RegisterIo::read32(io.registers, base + flcn::DMACTL).unwrap_or(u32::MAX);
        if v == u32::MAX {
            return;
        }
        if v & 0x6 == 0 {
            break;
        }
        unsafe { nv_rs_os_busy_us(1) };
    }
    // `_nv028391rm` -> `_nv043191rm`: PMU LSFM bootstrap request for FALCON_NVDEC (id = 4).
    let lsfm_res = <PmuIo<'_, '_> as ls::Io>::lsfm_request(io, wpr_blob::FALCON_NVDEC, 0, 0);
    notes.note(0x5649_0001, status_code(lsfm_res));
    if lsfm_res != Ok(NvStatus::OK) {
        return;
    }
    unsafe { nv_rs_os_busy_us(1) };
    let _ = RegisterIo::write32(io.registers, base + ls::IRQMSET, 0xffd2);
    let _ = RegisterIo::write32(io.registers, base + ls::IRQDEST, 0xfff2);
    // `_nv028401rm` (LS segment-table start): wait DMATRFCMD not-full (bit 0 == 0),
    // program DMATRFBASE/BASE1 with WPR image phys, DMATRFMOFFS=0, DMATRFFBOFFS=0, start CPU.
    for _ in 0..10_000 {
        let v = RegisterIo::read32(io.registers, base + 0x118).unwrap_or(u32::MAX);
        if v == u32::MAX {
            return;
        }
        if v & 1 == 0 {
            break;
        }
        unsafe { nv_rs_os_busy_us(1) };
    }
    let _ = RegisterIo::write32(io.registers, base + 0x110, (nvdec_wpr_addr >> 8) as u32);
    let _ = RegisterIo::write32(
        io.registers,
        base + 0x128,
        ((nvdec_wpr_addr >> 40) & 0x1ff) as u32,
    );
    let _ = RegisterIo::write32(io.registers, base + 0x114, 0);
    let _ = RegisterIo::write32(io.registers, base + 0x11c, 0);
    let cpuctl = RegisterIo::read32(io.registers, base + flcn::CPUCTL).unwrap_or(0);
    let start_reg = if cpuctl & flcn::CPUCTL_ALIAS_EN != 0 {
        flcn::CPUCTL_ALIAS
    } else {
        flcn::CPUCTL
    };
    let _ = RegisterIo::write32(io.registers, base + start_reg, flcn::CPUCTL_STARTCPU);
    if let Ok(itfen) = RegisterIo::read32(io.registers, base + flcn::ITFEN) {
        let _ = RegisterIo::write32(io.registers, base + flcn::ITFEN, itfen | 3);
    }
    unsafe { nv_rs_os_busy_us(50) };
    let after = RegisterIo::read32(io.registers, base + flcn::CPUCTL).unwrap_or(0);
    notes.note(0x5649_0002, after);
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn runtime_nvenc_boot_one(
    regs: &mut LockedGpuRegisters,
    base: u32,
    ucode_vram: u64,
    os_code_off: u32,
    os_code_size: u32,
    os_data_off: u32,
) -> u32 {
    // Pulse ENGINE_RESET (base + 0x3c0) and wait for IMEM/DMEM scrub completion (DMACTL bits 2:1).
    if let Ok(rst) = RegisterIo::read32(regs, base + ls::ENGINE_RESET) {
        let _ = RegisterIo::write32(regs, base + ls::ENGINE_RESET, rst | 1);
        let _ = RegisterIo::write32(regs, base + ls::ENGINE_RESET, rst & !1);
    }
    for _ in 0..10_000 {
        let v = RegisterIo::read32(regs, base + flcn::DMACTL).unwrap_or(u32::MAX);
        if v == u32::MAX {
            return u32::MAX;
        }
        if v & 0x6 == 0 {
            break;
        }
        unsafe { nv_rs_os_busy_us(1) };
    }
    // `_nv028747rm` + `_nv046360rm`: NVENC FBIF base is `base + 0x800` (not `base + 0x600`).
    // Set FBIF_CTL (+0x824) |= 0x80 (ALLOW_PHYS_NO_CTX), DMACTL (+0x10c) = 0, and
    // FBIF_TRANSCFG(6) (+0x818) = LOCAL_FB (0) | PHYSICAL (4).
    if let Ok(ctl) = RegisterIo::read32(regs, base + 0x824) {
        let _ = RegisterIo::write32(regs, base + 0x824, ctl | 0x80);
    }
    let _ = RegisterIo::write32(regs, base + flcn::DMACTL, 0);
    if let Ok(tc) = RegisterIo::read32(regs, base + 0x818) {
        let _ = RegisterIo::write32(regs, base + 0x818, (tc & !3) | 4);
    }
    // `_nv028400rm`: wait DMATRFCMD not-full, set DMATRFBASE/BASE1.
    for _ in 0..10_000 {
        let v = RegisterIo::read32(regs, base + 0x118).unwrap_or(u32::MAX);
        if v == u32::MAX {
            return u32::MAX;
        }
        if v & 1 == 0 {
            break;
        }
        unsafe { nv_rs_os_busy_us(1) };
    }
    let _ = RegisterIo::write32(regs, base + 0x110, (ucode_vram >> 8) as u32);
    let _ = RegisterIo::write32(regs, base + 0x128, ((ucode_vram >> 40) & 0x1ff) as u32);
    // Transfer OS DMEM (256 bytes, ctx=6, DMEM -> 0x6600).
    let _ = RegisterIo::write32(regs, base + 0x114, 0);
    let _ = RegisterIo::write32(regs, base + 0x11c, os_data_off);
    let _ = RegisterIo::write32(regs, base + 0x118, 0x6600);
    for _ in 0..10_000 {
        let v = RegisterIo::read32(regs, base + 0x118).unwrap_or(u32::MAX);
        if v == u32::MAX {
            return u32::MAX;
        }
        if v & 2 != 0 {
            break;
        }
        unsafe { nv_rs_os_busy_us(1) };
    }
    // Transfer OS IMEM in 256-byte chunks (ctx=6, IMEM -> 0x6610).
    let aligned_code = (os_code_size + 0xff) & !0xff;
    let mut off = 0u32;
    while off < aligned_code {
        let _ = RegisterIo::write32(regs, base + 0x114, off);
        let _ = RegisterIo::write32(regs, base + 0x11c, os_code_off.wrapping_add(off));
        let _ = RegisterIo::write32(regs, base + 0x118, 0x6610);
        for _ in 0..10_000 {
            let v = RegisterIo::read32(regs, base + 0x118).unwrap_or(u32::MAX);
            if v == u32::MAX {
                return u32::MAX;
            }
            if v & 2 != 0 {
                break;
            }
            unsafe { nv_rs_os_busy_us(1) };
        }
        off += 0x100;
    }
    let _ = RegisterIo::write32(regs, base + ls::IRQMSET, 0xfff2);
    let _ = RegisterIo::write32(regs, base + ls::IRQDEST, 0xfff2);
    let _ = RegisterIo::write32(regs, base + 0x104, 0); // BOOTVEC = 0
    let cpuctl = RegisterIo::read32(regs, base + flcn::CPUCTL).unwrap_or(0);
    let start_reg = if cpuctl & flcn::CPUCTL_ALIAS_EN != 0 {
        flcn::CPUCTL_ALIAS
    } else {
        flcn::CPUCTL
    };
    let _ = RegisterIo::write32(regs, base + start_reg, flcn::CPUCTL_STARTCPU);
    if let Ok(itfen) = RegisterIo::read32(regs, base + flcn::ITFEN) {
        let _ = RegisterIo::write32(regs, base + flcn::ITFEN, itfen | 3);
    }
    unsafe { nv_rs_os_busy_us(50) };
    RegisterIo::read32(regs, base + flcn::CPUCTL).unwrap_or(0)
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn runtime_nvlink_boot(regs: &mut LockedGpuRegisters, firmware: &LoadedPack) -> bool {
    use nv_rs_core::gpu::nvlink_gv100;
    if !unsafe { nv_rs_nvlink_enabled() } {
        return false;
    }
    if !nvlink_gv100::has_nvlink_ioctrl(regs) {
        return false;
    }
    let Ok(pack) = firmware.pack() else {
        return false;
    };
    let (Some(hdr_rec), Some(img_rec)) = (
        pack.descriptor(nvlink_gv100::MINION_HEADER_DESC),
        pack.descriptor(nvlink_gv100::MINION_UCODE_DESC),
    ) else {
        return false;
    };
    let Some(ws_store) =
        Storage::zeroed(core::mem::size_of::<Workspace>()).filter(|s| s.aligned_for::<Workspace>())
    else {
        return false;
    };
    let workspace = unsafe { &mut *ws_store.pointer.cast::<Workspace>().as_ptr() };
    let hdr_len = hdr_rec.header.decoded_size as usize;
    let img_len = img_rec.header.decoded_size as usize;
    let Some(hdr_store) = Storage::zeroed(hdr_len.max(64)) else {
        return false;
    };
    let hdr_buf = unsafe {
        core::slice::from_raw_parts_mut(hdr_store.pointer.cast::<u8>().as_ptr(), hdr_len)
    };
    if firmware_unpack::unpack(
        hdr_rec.header,
        hdr_rec.stored,
        hdr_buf,
        workspace,
        firmware_unpack::Limits {
            max_output: hdr_len,
            max_blocks: 4096,
            max_symbols: 1 << 24,
        },
    )
    .is_err()
        || hdr_len < 44
    {
        return false;
    }
    let Some(img_store) = Storage::zeroed(img_len.max(4096)) else {
        return false;
    };
    let img_buf = unsafe {
        core::slice::from_raw_parts_mut(img_store.pointer.cast::<u8>().as_ptr(), img_len)
    };
    if firmware_unpack::unpack(
        img_rec.header,
        img_rec.stored,
        img_buf,
        workspace,
        firmware_unpack::Limits {
            max_output: img_len,
            max_blocks: 4096,
            max_symbols: 1 << 24,
        },
    )
    .is_err()
    {
        return false;
    }
    let rep = nvlink_gv100::boot_minion_and_init_links(regs, hdr_buf, img_buf, |us| unsafe {
        nv_rs_os_busy_us(us);
    });
    let gpu_id = unsafe { nv_rs_pci_gpu_id(regs.pci_token()) };
    unsafe {
        nv_rs_nvlink_boot_log(
            gpu_id,
            rep.minion_booted,
            rep.minion_status,
            u32::from(rep.dlcmd_ok_mask),
            u32::from(rep.safe_mask),
            rep.diag_cmd0_pll,
            rep.diag_cmd0_phy,
        );
    }
    rep.minion_booted
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn runtime_nvenc_boot_all(regs: &mut LockedGpuRegisters, firmware: &LoadedPack, vram_usable: u64) {
    let notes = Notes(regs.pci_token());
    let Ok(pack) = firmware.pack() else {
        return;
    };
    let (Some(seg_rec), Some(img_rec)) = (
        pack.descriptor(NVENC_SEGMENTS_DESC),
        pack.descriptor(NVENC_UCODE_DESC),
    ) else {
        notes.note(0x5649_000f, 1);
        return;
    };
    let Some(ws_store) =
        Storage::zeroed(core::mem::size_of::<Workspace>()).filter(|s| s.aligned_for::<Workspace>())
    else {
        return;
    };
    let workspace = unsafe { &mut *ws_store.pointer.cast::<Workspace>().as_ptr() };
    let seg_len = seg_rec.header.decoded_size as usize;
    let img_len = img_rec.header.decoded_size as usize;
    let Some(seg_store) = Storage::zeroed(seg_len.max(64)) else {
        return;
    };
    let seg_buf = unsafe {
        core::slice::from_raw_parts_mut(seg_store.pointer.cast::<u8>().as_ptr(), seg_len)
    };
    if firmware_unpack::unpack(
        seg_rec.header,
        seg_rec.stored,
        seg_buf,
        workspace,
        firmware_unpack::Limits {
            max_output: seg_len,
            max_blocks: 4096,
            max_symbols: 1 << 24,
        },
    )
    .is_err()
        || seg_len < 16
    {
        notes.note(0x5649_000f, 2);
        return;
    }
    let word = |at: usize| {
        u32::from_le_bytes([
            seg_buf[at],
            seg_buf[at + 1],
            seg_buf[at + 2],
            seg_buf[at + 3],
        ])
    };
    let os_code_off = word(0);
    let os_code_size = word(4);
    let os_data_off = word(8);
    drop(seg_store);

    let Some(img_store) = Storage::zeroed(img_len.max(4096)) else {
        return;
    };
    let img_buf = unsafe {
        core::slice::from_raw_parts_mut(img_store.pointer.cast::<u8>().as_ptr(), img_len)
    };
    if firmware_unpack::unpack(
        img_rec.header,
        img_rec.stored,
        img_buf,
        workspace,
        firmware_unpack::Limits {
            max_output: img_len,
            max_blocks: 4096,
            max_symbols: 1 << 24,
        },
    )
    .is_err()
    {
        notes.note(0x5649_000f, 3);
        return;
    }
    let ucode_vram = nvenc_ucode_vram(vram_usable);
    pramin_copy_bytes(regs, ucode_vram, img_buf);
    drop(img_store);
    drop(ws_store);

    for (idx, &base) in [0x1c_8000u32, 0x1c_c000, 0x1d_0000].iter().enumerate() {
        let cpuctl = runtime_nvenc_boot_one(
            regs,
            base,
            ucode_vram,
            os_code_off,
            os_code_size,
            os_data_off,
        );
        notes.note(0x5649_0010 + idx as u32, cpuctl);
    }
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn runtime_video_unload(regs: &mut LockedGpuRegisters) {
    for &base in &[0x1d_0000u32, 0x1c_c000, 0x1c_8000, flcn::NVDEC_BASE] {
        let _ = RegisterIo::write32(regs, base + 0x14, 0xffff_ffff); // IRQMCLR
        if let Ok(itfen) = RegisterIo::read32(regs, base + flcn::ITFEN) {
            let _ = RegisterIo::write32(regs, base + flcn::ITFEN, itfen & !3);
        }
        if let Ok(rst) = RegisterIo::read32(regs, base + ls::ENGINE_RESET) {
            let _ = RegisterIo::write32(regs, base + ls::ENGINE_RESET, rst | 1);
            let _ = RegisterIo::write32(regs, base + ls::ENGINE_RESET, rst & !1);
        }
    }
}

#[cfg(not(nv_rs_edu_guest))]
struct RegsGoldenIo<'a>(&'a mut LockedGpuRegisters);

#[cfg(not(nv_rs_edu_guest))]
impl nv_rs_core::gpu::gr_golden::Io for RegsGoldenIo<'_> {
    fn read32(&mut self, offset: u32) -> u32 {
        RegisterIo::read32(self.0, offset).unwrap_or(0)
    }
    fn write32(&mut self, offset: u32, value: u32) {
        let _ = RegisterIo::write32(self.0, offset, value);
    }
    fn delay_us(&mut self, microseconds: u32) {
        unsafe { nv_rs_os_busy_us(microseconds) };
    }
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn runtime_gr_reset_and_reload(
    regs: &mut LockedGpuRegisters,
    parts: &mut Parts<'_>,
    loaded: &gr_bringup::Loaded<'_>,
    reload: &mut gr_bringup::GrReloadState<'_>,
) -> bool {
    if !reload.reset_and_reload(regs) {
        return false;
    }
    let mut reset_io = PmuIo {
        registers: regs,
        parts,
    };
    *field!(reset_io, fecs) = ls::LsFalcon::gv100_fecs();
    *field!(reset_io, gpccs) = ls::LsFalcon::gv100_gpccs();
    *field!(reset_io, sizes) = fecs::State::new(fecs::GV100_BUFFERS);
    *field!(reset_io, budget) = Some(level_guard::Budget::start(
        crate::clock::LinuxClock.monotonic_ns(),
        reset_io.parts.fixed.default_us,
    ));
    let fecs_ok = fecs_discover(&mut reset_io, loaded);
    *field!(reset_io, budget) = None;
    // Clear PFIFO TRIGGER_MMU_FAULT (0x2a30) before running FECS golden init.
    let _ = RegisterIo::write32(reset_io.registers, 0x2a30, 0);
    if fecs_ok {
        let mut golden_io = RegsGoldenIo(reset_io.registers);
        if let Some((scratch_inst, global_cbs)) = crate::rmapi_engine::golden_reset_params() {
            let out = nv_rs_core::gpu::gr_golden::create_golden_diag(
                &mut golden_io,
                scratch_inst,
                &loaded.golden,
                &global_cbs,
            );
            let pci = reset_io.registers.pci_token();
            Notes(pci).note(0x474f_0011, out.status.0);
            Notes(pci).note(0x474f_0012, out.step);
        }
    }
    let _ = RegisterIo::write32(reset_io.registers, 0x40_0100, 0xffff_ffff);
    if let Ok(ctl) = RegisterIo::read32(reset_io.registers, 0x40_0500) {
        let _ = RegisterIo::write32(reset_io.registers, 0x40_0500, ctl | 1);
    }
    fecs_ok
}

impl gr_bringup::WhileLoaded for Start<'_, '_> {
    #[inline(never)]
    fn run(
        &mut self,
        guard: &mut LockedGpuRegisters,
        loaded: &gr_bringup::Loaded<'_>,
        reload: &mut gr_bringup::GrReloadState<'_>,
    ) {
        if self.steps & STEP_FILLS == 0 {
            return;
        }
        let notes = Notes(guard.pci_token());
        let mut io = PmuIo {
            registers: guard,
            parts: self.parts,
        };
        // (Review note N2.) The starts are optional: together they get
        // `Budget::INTERVALS` default intervals of wall-clock time. Every
        // wait they start ends at that point at the latest, and a start
        // that would begin after it is not made. The teardown that follows
        // is not under the budget: each of its waits keeps its own interval.
        *field!(io, budget) = Some(level_guard::Budget::start(
            crate::clock::LinuxClock.monotonic_ns(),
            io.parts.fixed.default_us,
        ));
        // A SEC2 start that was begun counts as a started SEC2 for the
        // teardown, whatever it returned: the CPU may run although the
        // started byte (Falcon+582) was never stored.
        let mut sec2_attempted = false;
        #[cfg(not(nv_rs_edu_guest))]
        let override_uv = unsafe { nv_rs_v100_p0_volt_uv() };
        #[cfg(not(nv_rs_edu_guest))]
        let mut volt_raised = false;
        #[cfg(not(nv_rs_edu_guest))]
        let mut live_volt_uv = pmu_volt::BOOT_VOLT_UV;
        #[cfg(not(nv_rs_edu_guest))]
        let mut volt_attempted = false;
        if pmu_load(&mut io) {
            self.steps |= STEP_PMU_LOAD;
            if io.budget_left(STEP_INIT) && wait_init(&mut io) {
                self.steps |= STEP_INIT;
                self.ran = true;
                // Carry any VOLT result into the boost/restore decisions.
                // The guest build has no VOLT path and no such fields.
                #[cfg(not(nv_rs_edu_guest))]
                {
                    volt_raised = *field!(io, volt_raised);
                    live_volt_uv = *field!(io, live_volt_uv);
                    volt_attempted = *field!(io, volt_attempted);
                }
                // A seeded card replays the stock INIT-client sequence here,
                // while the command-memory pool is still fresh and before
                // SEC2/FECS. The post-FECS path then only reads the curve and
                // applies the operating point.
                #[cfg(not(nv_rs_edu_guest))]
                let seed_engaged =
                    unsafe { crate::pmu_seed::bytes(io.registers.pci_token()) }.is_some();
                #[cfg(not(nv_rs_edu_guest))]
                if seed_engaged {
                    let saved_budget = *field!(io, budget);
                    *field!(io, budget) = None;
                    let started =
                        match unsafe { crate::pmu_seed::bytes(io.registers.pci_token()) } {
                            Some(seed) => stock_vf_init_start(&mut io, seed),
                            None => Err(NvStatus::INVALID_ARGUMENT),
                        };
                    *field!(io, stock_vf_started) = started.is_ok();
                    *field!(io, stock_vf_init_failed) = started.is_err();
                    if let Err(status) = started {
                        io.parts.notes.note(NOTE_STOCK_VF + 0xe4, status.0);
                    }
                    *field!(io, budget) = saved_budget;
                }
                // _nv016598rm: the client groups are posted after the PMU
                // is initialized. A failure keeps the VOLT ramp closed.
                #[cfg(not(nv_rs_edu_guest))]
                if !seed_engaged && unsafe { nv_rs_volt_probe() } {
                    // Decisive diagnostic: a read-only VOLT command with no
                    // group surface. Success means the transport and unit
                    // 0x0e are live and the group format is the problem; a
                    // halt here means the OBJVOLT object is missing entirely.
                    let transport = field!(io, transport);
                    runtime_pmu_volt_probe(&mut io, transport);
                }
                #[cfg(not(nv_rs_edu_guest))]
                let mut init_groups_failed = false;
                #[cfg(not(nv_rs_edu_guest))]
                if !seed_engaged && unsafe { nv_rs_init_groups() } {
                    let transport = field!(io, transport);
                    init_groups_failed =
                        runtime_pmu_init_groups(&mut io, transport) != 0;
                }
                // OEM timing: the three VOLT groups are INIT-client
                // commands, posted before SEC2/FECS. This early fallback
                // remains for volt_early only.
                #[cfg(not(nv_rs_edu_guest))]
                if !seed_engaged
                    && !volt_attempted
                    && !init_groups_failed
                    && unsafe { nv_rs_runtime_engines() }
                    && unsafe { nv_rs_volt_groups() }
                    && unsafe { nv_rs_volt_early() }
                {
                    let req_volt_uv = auto_volt_target_uv(&mut io, override_uv);
                    if req_volt_uv != 0 {
                        let transport = field!(io, transport);
                        let late_set = unsafe { nv_rs_volt_set_late() };
                        let (raised, live, init_ok) = runtime_pmu_volt_init_and_scale(
                            &mut io,
                            transport,
                            req_volt_uv,
                            !late_set,
                        );
                        volt_raised = raised;
                        live_volt_uv = live;
                        if !late_set || !init_ok {
                            volt_attempted = true;
                        }
                    }
                }
                if io.budget_left(STEP_SEC2) {
                    sec2_attempted = true;
                    if sec2_start(&mut io, self.descriptor) {
                        self.steps |= STEP_SEC2;
                        if io.budget_left(STEP_FECS) && fecs_discover(&mut io, loaded) {
                            self.steps |= STEP_FECS;
                            // R1: upload the VOLT groups after SEC2/FECS and
                            // before the video boots. The pool is still fresh
                            // (no NVDEC/NVENC commands yet), and this avoids
                            // touching the PMU/super-surface before SEC2: the
                            // pre-SEC2 placement is a candidate for the
                            // `414300ff dead0007` ACR-region alarm.
                            #[cfg(not(nv_rs_edu_guest))]
                            if !seed_engaged
                                && !volt_attempted
                                && !init_groups_failed
                                && unsafe { nv_rs_runtime_engines() }
                            {
                                let req_volt_uv = auto_volt_target_uv(&mut io, override_uv);
                                if req_volt_uv != 0 {
                                    let transport = field!(io, transport);
                                    let late_set = unsafe { nv_rs_volt_set_late() };
                                    let (raised, live) = if late_set {
                                        runtime_pmu_volt_set_only(
                                            &mut io,
                                            transport,
                                            req_volt_uv,
                                            live_volt_uv,
                                        )
                                    } else {
                                        let (r, l, _) = runtime_pmu_volt_init_and_scale(
                                            &mut io,
                                            transport,
                                            req_volt_uv,
                                            true,
                                        );
                                        (r, l)
                                    };
                                    volt_raised = raised;
                                    live_volt_uv = live;
                                    volt_attempted = true;
                                }
                            }
                            #[cfg(not(nv_rs_edu_guest))]
                            if unsafe { nv_rs_runtime_engines() } {
                                if let Some(nvdec_wpr_addr) = self.nvdec_wpr_addr {
                                    runtime_nvdec_boot(&mut io, nvdec_wpr_addr);
                                }
                                let mut nvlink_ready = false;
                                if let Some(firmware) = self.firmware {
                                    runtime_nvenc_boot_all(
                                        io.registers,
                                        firmware,
                                        io.parts.computed.usable,
                                    );
                                    nvlink_ready = runtime_nvlink_boot(io.registers, firmware);
                                }
                                let main_ctx_size = u64::from(field!(io, sizes).sizes[0]);
                                let plan = io.parts.plan;
                                let computed = io.parts.computed;
                                let default_us = io.parts.fixed.default_us;
                                let parts_ptr: *mut Parts<'_> = io.parts;
                                let mut on_gr_reset = |regs: &mut LockedGpuRegisters| {
                                    runtime_gr_reset_and_reload(
                                        regs,
                                        unsafe { &mut *parts_ptr },
                                        loaded,
                                        reload,
                                    )
                                };
                                // 1) Initialize GV100 hardware PMU idle counters (GR + FB/LTC).
                                pmu_pmgr::init_hw_idle_counters(io.registers);

                                // 2) Optional RM_PMU_UNIT_VOLT (0x0e) Level-3 HS voltage scaling
                                //    was uploaded immediately after INIT, before the
                                //    video engines consumed the command-memory pool.
                                let req_gpc = effective_v100_p0_gpc_ndiv(io.registers.pci_token());
                                let this_gpu_id =
                                    unsafe { nv_rs_pci_gpu_id(io.registers.pci_token()) };
                                // A card with a seed gets its rail and clocks from the PMU,
                                // in the original's order. A failed start leaves the boot
                                // point: the host-side NAFLL path must not run over
                                // half-loaded PMU state.
                                let mut stock_vf: Option<StockVf> = None;
                                let mut stock_vf_failed = *field!(io, stock_vf_init_failed);
                                if !stock_vf_failed {
                                if let Some(seed) =
                                    unsafe { crate::pmu_seed::bytes(io.registers.pci_token()) }
                                {
                                    let saved_budget = *field!(io, budget);
                                    *field!(io, budget) = None;
                                    let want_khz = stock_vf_target_khz(io.registers.pci_token());
                                    let started = *field!(io, stock_vf_started);
                                    let begin = stock_vf_begin(
                                        &mut io,
                                        if started { None } else { Some(seed) },
                                        want_khz,
                                    );
                                    match begin {
                                        Ok(state) => {
                                            unsafe {
                                                nv_rs_stock_vf_log(
                                                    this_gpu_id,
                                                    state.change.clocks_khz[0],
                                                    state.change.voltage_uv,
                                                    state.initial_uv,
                                                );
                                            }
                                            live_volt_uv = state.change.voltage_uv;
                                            stock_vf = Some(state);
                                        }
                                        Err(status) => {
                                            io.parts
                                                .notes
                                                .note(NOTE_STOCK_VF + 0xe0, status.0);
                                            stock_vf_failed = true;
                                        }
                                    }
                                    *field!(io, budget) = saved_budget;
                                }
                                }
                                let stock_vf_engaged = stock_vf.is_some() || stock_vf_failed;
                                let mut stock_vf_dead = false;

                                // 3) Probe live hardware board power via GV100 PMGR HW I2C INA3221
                                //    (scan active pull-up ports 0 & 2, 7-bit addrs 0x40..=0x43).
                                let ina3221_loc = runtime_ina3221_init(io.registers);
                                // #136 / #484: PMU-owned board power — runs when opted in via
                                // `v100_pmu_power=1` or automatically as fallback when no
                                // baseboard INA3221 shunt is present (e.g. V100-SXM2 on PCIe
                                // carrier or V100-PCIe-32GB).
                                #[cfg(not(nv_rs_edu_guest))]
                                if !seed_engaged
                                    && (unsafe { nv_rs_v100_pmu_power() }
                                        || ina3221_loc.is_none())
                                {
                                    runtime_pmu_power_bringup(&mut io);
                                } else {
                                    drop(field!(io, pmu_vbios).take());
                                }
                                // `voyager_stock_turbo` lifts the 172/1290 MHz cap for
                                // the stock 184/1380 MHz point, but only when this board
                                // accepts a CPU VID write. `0x20324` bit 7 means the rail
                                // is Level-3 HS-locked: the duty write is ignored and 1380
                                // would run at boot voltage. Refuse that, not just log it.
                                let stock_turbo = unsafe { nv_rs_voyager_stock_turbo() } != 0;
                                let vid_priv = io
                                    .registers
                                    .read32(
                                        nv_rs_core::gpu::gv100_p0_boost::VID0_PRIV_LEVEL_MASK,
                                    )
                                    .unwrap_or(0);
                                let vid_locked = nv_rs_core::gpu::gv100_p0_boost::vid_writes_locked(
                                    vid_priv,
                                );
                                unsafe {
                                    nv_rs_vid_priv_log(
                                        this_gpu_id,
                                        vid_priv,
                                        vid_locked as u32,
                                    );
                                }
                                let target_gpc = if stock_vf_engaged {
                                    req_gpc
                                } else {
                                    nv_rs_core::gpu::gv100_p0_boost::cap_gpc_ndiv(
                                        req_gpc,
                                        volt_raised,
                                        stock_turbo && !vid_locked,
                                    )
                                };
                                let mut applied_gpc_ndiv = target_gpc;
                                let mut p0_restore = if stock_vf_engaged {
                                    None
                                } else {
                                    match nv_rs_core::gpu::gv100_p0_boost::boost_gv100_p0(
                                        io.registers,
                                        target_gpc,
                                        |us| unsafe { nv_rs_os_busy_us(us) },
                                    ) {
                                        nv_rs_core::gpu::gv100_p0_boost::P0BoostStatus::Boosted {
                                            saved,
                                            gpc_from_khz,
                                            gpc_to_khz,
                                            xbar_to_khz,
                                        } => {
                                            let vid_duty = io
                                                .registers
                                                .read32(nv_rs_core::gpu::gv100_p0_boost::VID0_PWM_1)
                                                .unwrap_or(u32::MAX)
                                                & 0xfff;
                                            unsafe {
                                                nv_rs_p0_boost_log(
                                                    gpc_from_khz,
                                                    gpc_to_khz,
                                                    xbar_to_khz,
                                                    vid_duty,
                                                );
                                            }
                                            Some(saved)
                                        }
                                        nv_rs_core::gpu::gv100_p0_boost::P0BoostStatus::VidBlocked {
                                            wanted,
                                            got,
                                        } => {
                                            unsafe {
                                                nv_rs_vid_blocked_log(this_gpu_id, wanted, got);
                                            }
                                            // Rail is locked. Keep the highest point that
                                            // is safe at boot voltage; never leave the GPU
                                            // at the 555 MHz boot clock.
                                            applied_gpc_ndiv = 172;
                                            match nv_rs_core::gpu::gv100_p0_boost::boost_gv100_p0(
                                                io.registers,
                                                172,
                                                |us| unsafe { nv_rs_os_busy_us(us) },
                                            ) {
                                                nv_rs_core::gpu::gv100_p0_boost::P0BoostStatus::Boosted {
                                                    saved,
                                                    gpc_from_khz,
                                                    gpc_to_khz,
                                                    xbar_to_khz,
                                                } => {
                                                    let vid_duty = io
                                                        .registers
                                                        .read32(
                                                            nv_rs_core::gpu::gv100_p0_boost::VID0_PWM_1,
                                                        )
                                                        .unwrap_or(u32::MAX)
                                                        & 0xfff;
                                                    unsafe {
                                                        nv_rs_p0_boost_log(
                                                            gpc_from_khz,
                                                            gpc_to_khz,
                                                            xbar_to_khz,
                                                            vid_duty,
                                                        );
                                                    }
                                                    Some(saved)
                                                }
                                                _ => None,
                                            }
                                        }
                                        _ => None,
                                    }
                                };
                                let mut applied_gpc_ndiv = target_gpc;
                                let init_hbm_snap =
                                    effective_v100_hbm_ndiv(io.registers.pci_token());
                                let (mut hbm_session, init_hbm_st) =
                                    nv_rs_core::gpu::hbm_clock::HbmSession::begin(
                                        io.registers,
                                        init_hbm_snap.ndiv,
                                        |us| unsafe { nv_rs_os_busy_us(us) },
                                    );
                                if let nv_rs_core::gpu::hbm_clock::HbmUnlockStatus::Unlocked {
                                    from,
                                    to,
                                    lock_us,
                                } = init_hbm_st
                                {
                                    unsafe {
                                        nv_rs_hbm_clock_log(
                                            from.khz(),
                                            to.khz(),
                                            u32::from(from.ndiv()),
                                            u32::from(to.ndiv()),
                                            lock_us,
                                        );
                                    }
                                }
                                let mut hbm_write_tracker =
                                    nv_rs_core::gpu::hbm_clock::HbmWriteTracker::new(
                                        init_hbm_snap,
                                    );
                                let mut seen_instability_epoch =
                                    crate::rmapi_node::hbm_instability_epoch(unsafe {
                                        nv_rs_pci_gpu_id(io.registers.pci_token())
                                    });
                                let mut live_mclk_khz = hbm_session.current_khz;
                                let init_ecc =
                                    nv_rs_core::gpu::hbm_clock::poll_gv100_fbpa_ecc(io.registers);
                                let mut prev_ecc_sbe = init_ecc.total_sbe;
                                let mut prev_ecc_dbe = init_ecc.total_dbe;
                                unsafe {
                                    crate::rmapi_node::update_live_ecc(
                                        io.registers.pci_token(),
                                        &init_ecc,
                                    );
                                }
                                let init_power_mw = ina3221_loc
                                    .and_then(|(port, addr)| {
                                        runtime_ina3221_poll(io.registers, port, addr)
                                    })
                                    .or_else(|| {
                                        #[cfg(not(nv_rs_edu_guest))]
                                        {
                                            pmu_power_read(&mut io)
                                        }
                                        #[cfg(nv_rs_edu_guest)]
                                        None
                                    });
                                unsafe {
                                    crate::rmapi_node::update_live_telemetry(
                                        io.registers.pci_token(),
                                        live_mclk_khz,
                                        None,
                                        init_power_mw,
                                        Some(live_volt_uv),
                                    );
                                }
                                let mut idle_gov = pmu_pmgr::IdlePstateGovernor::new();
                                let init_gpu_id =
                                    unsafe { nv_rs_pci_gpu_id(io.registers.pci_token()) };
                                let mut last_activity_epoch =
                                    crate::rmapi_node::gpu_activity_epoch(init_gpu_id);
                                let board_mw =
                                    nv_rs_core::gpu::thermal_power::board_ceiling_mw(
                                        crate::rmapi_node::gpu_board_power_limit_mw(init_gpu_id),
                                    );
                                let mut power_cap_gov =
                                    nv_rs_core::gpu::thermal_power::PowerCapGovernor::new(
                                        board_mw,
                                        74,
                                        applied_gpc_ndiv,
                                    );
                                let mut on_tick = |regs: &mut LockedGpuRegisters| {
                                    // Live sysfs clock tuning: re-apply GPC/HBM NDIV without module reload.
                                    let new_req_gpc =
                                        effective_v100_p0_gpc_ndiv(regs.pci_token());
                                    if let Some(state) = stock_vf.as_mut() {
                                        if !stock_vf_dead {
                                            let mut tick_io = PmuIo {
                                                registers: &mut *regs,
                                                parts: unsafe { &mut *parts_ptr },
                                            };
                                            state.target_khz = stock_vf_target_khz(tick_io.registers.pci_token());
                                            let saved_budget = *field!(tick_io, budget);
                                            *field!(tick_io, budget) = None;
                                            if let Err(status) =
                                                stock_vf_tick(&mut tick_io, state)
                                            {
                                                tick_io
                                                    .parts
                                                    .notes
                                                    .note(NOTE_STOCK_VF + 0xe1, status.0);
                                                stock_vf_dead = true;
                                            }
                                            *field!(tick_io, budget) = saved_budget;
                                        }
                                    }
                                    let new_gpc =
                                        nv_rs_core::gpu::gv100_p0_boost::cap_gpc_ndiv(
                                            new_req_gpc,
                                            volt_raised,
                                            stock_turbo,
                                        );
                                    if !stock_vf_engaged
                                        && new_gpc != applied_gpc_ndiv
                                        && new_gpc > 0
                                    {
                                        if let nv_rs_core::gpu::gv100_p0_boost::P0BoostStatus::Boosted {
                                            gpc_from_khz,
                                            gpc_to_khz,
                                            xbar_to_khz,
                                            ..
                                        } = nv_rs_core::gpu::gv100_p0_boost::boost_gv100_p0(
                                            regs,
                                            new_gpc,
                                            |us| unsafe { nv_rs_os_busy_us(us) },
                                        ) {
                                            applied_gpc_ndiv = new_gpc;
                                            if let Some(ref mut st) = p0_restore {
                                                st.max_gpc_ndiv = new_gpc;
                                                st.cur_gpc_ndiv = new_gpc;
                                            }
                                            unsafe {
                                                let vid_duty = regs
                                                    .read32(
                                                        nv_rs_core::gpu::gv100_p0_boost::VID0_PWM_1,
                                                    )
                                                    .unwrap_or(u32::MAX)
                                                    & 0xfff;
                                                nv_rs_p0_boost_log(
                                                    gpc_from_khz,
                                                    gpc_to_khz,
                                                    xbar_to_khz,
                                                    vid_duty,
                                                );
                                            }
                                        }
                                    }
                                    // Poll live BAR0 GV100 FBPA DRAM ECC counters; any new DRAM
                                    // SBE/DBE triggers adaptive HBM2 stability backoff.
                                    let ecc =
                                        nv_rs_core::gpu::hbm_clock::poll_gv100_fbpa_ecc(regs);
                                    unsafe {
                                        crate::rmapi_node::update_live_ecc(
                                            regs.pci_token(),
                                            &ecc,
                                        );
                                    }
                                    let this_gpu_id = unsafe { nv_rs_pci_gpu_id(regs.pci_token()) };
                                    if ecc.total_dbe > prev_ecc_dbe {
                                        prev_ecc_dbe = ecc.total_dbe;
                                        prev_ecc_sbe = prev_ecc_sbe.max(ecc.total_sbe);
                                        crate::rmapi_node::signal_hbm_instability(
                                            this_gpu_id,
                                            nv_rs_core::gpu::hbm_clock::HbmBackoffReason::EccDbe,
                                        );
                                    } else if ecc.total_sbe > prev_ecc_sbe {
                                        prev_ecc_sbe = ecc.total_sbe;
                                        crate::rmapi_node::signal_hbm_instability(
                                            this_gpu_id,
                                            nv_rs_core::gpu::hbm_clock::HbmBackoffReason::EccSbe,
                                        );
                                    }
                                    // Adaptive HBM2 auto-backoff on genuine memory-subsystem instability
                                    // (FBPA DRAM ECC SBE/DBE, ECC poison Xid, CE scrub timeout) plus
                                    // bidirectional live sysfs tuning — including explicit re-application
                                    // of the same NDIV value after a backoff (#260).
                                    let cur_epoch =
                                        crate::rmapi_node::hbm_instability_epoch(this_gpu_id);
                                    let cur_hbm_snap = effective_v100_hbm_ndiv(regs.pci_token());
                                    let user_wrote_hbm = hbm_write_tracker.observe(cur_hbm_snap);
                                    let mut backoff_reason_mask = 0u32;
                                    let user_step = if user_wrote_hbm {
                                        hbm_session.on_user_write(regs, cur_hbm_snap.ndiv, |us| unsafe {
                                            nv_rs_os_busy_us(us)
                                        })
                                    } else {
                                        hbm_session.on_user_request(regs, cur_hbm_snap.ndiv, |us| unsafe {
                                            nv_rs_os_busy_us(us)
                                        })
                                    };
                                    let step_status = if let Some(st) = user_step {
                                        seen_instability_epoch = cur_epoch;
                                        let _ = crate::rmapi_node::take_hbm_instability_reasons(
                                            this_gpu_id,
                                        );
                                        Some(st)
                                    } else if cur_epoch != seen_instability_epoch {
                                        seen_instability_epoch = cur_epoch;
                                        backoff_reason_mask =
                                            crate::rmapi_node::take_hbm_instability_reasons(
                                                this_gpu_id,
                                            );
                                        hbm_session.on_instability(regs, |us| unsafe {
                                            nv_rs_os_busy_us(us)
                                        })
                                    } else {
                                        None
                                    };
                                    live_mclk_khz = hbm_session.current_khz;
                                    if let Some(
                                        nv_rs_core::gpu::hbm_clock::HbmUnlockStatus::Unlocked {
                                            from,
                                            to,
                                            lock_us,
                                        },
                                    ) = step_status
                                    {
                                        unsafe {
                                            if backoff_reason_mask != 0 {
                                                nv_rs_hbm_clock_backoff_log(
                                                    from.khz(),
                                                    to.khz(),
                                                    u32::from(from.ndiv()),
                                                    u32::from(to.ndiv()),
                                                    lock_us,
                                                    backoff_reason_mask,
                                                );
                                            } else {
                                                nv_rs_hbm_clock_log(
                                                    from.khz(),
                                                    to.khz(),
                                                    u32::from(from.ndiv()),
                                                    u32::from(to.ndiv()),
                                                    lock_us,
                                                );
                                            }
                                        }
                                    }
                                    let hw_util = pmu_pmgr::sample_hw_idle_utilization(regs);
                                    let cur_activity_epoch =
                                        crate::rmapi_node::gpu_activity_epoch(this_gpu_id);
                                    let activity_seen = cur_activity_epoch != last_activity_epoch;
                                    last_activity_epoch = cur_activity_epoch;
                                    // Opt-in built-in headless idle P-state governor (#169): step
                                    // GPC down to idle floor (default 555 MHz / NDIV 74) after
                                    // idle_pstate_delay_s of 0% utilization and restore P0 boost
                                    // immediately on hardware utilization or channel/RM activity.
                                    let util_pct = hw_util.map(|(g, _)| g).unwrap_or(100);
                                    let idle_ndiv = pmu_pmgr::idle_gpc_ndiv_for_khz(unsafe {
                                        nv_rs_idle_pstate_gpc_khz()
                                    });
                                    let active_ndiv = applied_gpc_ndiv.max(
                                        nv_rs_core::gpu::gv100_p0_boost::MIN_SAFE_GPC_NDIV,
                                    );
                                    if let Some(pmu_pmgr::IdlePstateMode::Active) =
                                        idle_gov.tick_with_clock(
                                            unsafe { nv_rs_idle_pstate() },
                                            unsafe { nv_rs_idle_pstate_delay_s() },
                                            util_pct,
                                            activity_seen,
                                            idle_ndiv,
                                            active_ndiv,
                                            |_mode, target_ndiv| {
                                                matches!(
                                                    nv_rs_core::gpu::gv100_p0_boost::boost_gv100_p0(
                                                        regs,
                                                        target_ndiv,
                                                        |us| unsafe { nv_rs_os_busy_us(us) },
                                                    ),
                                                    nv_rs_core::gpu::gv100_p0_boost::P0BoostStatus::Boosted { .. }
                                                )
                                            },
                                        )
                                    {
                                        if let Some(ref mut st) = p0_restore {
                                            st.cur_gpc_ndiv = active_ndiv;
                                        }
                                    }
                                    // Only run P0 thermal restoration while Active so it never
                                    // fights IdlePstateGovernor in LowPower mode (#169).
                                    if idle_gov.mode() == pmu_pmgr::IdlePstateMode::Active {
                                        if let Some(ref mut st) = p0_restore {
                                            let _ =
                                                nv_rs_core::gpu::gv100_p0_boost::thermal_tick_gv100_p0(
                                                    regs,
                                                    st,
                                                    |us| unsafe { nv_rs_os_busy_us(us) },
                                                );
                                        }
                                    }
                                    let hw_power_mw = ina3221_loc
                                        .and_then(|(port, addr)| {
                                            runtime_ina3221_poll(regs, port, addr)
                                        })
                                        .or_else(|| {
                                            // #136: the PMU's PWR_DEVICE copy-out, once
                                            // `runtime_pmu_power_bringup` succeeded.
                                            #[cfg(not(nv_rs_edu_guest))]
                                            {
                                                let mut pio = PmuIo {
                                                    registers: &mut *regs,
                                                    parts: unsafe { &mut *parts_ptr },
                                                };
                                                pmu_power_read(&mut pio)
                                            }
                                            #[cfg(nv_rs_edu_guest)]
                                            None
                                        });
                                    // Live `nvidia-smi -pl` power-limit enforcement (#136):
                                    // closed-loop GPC NAFLL stepping with INA3221 power, or
                                    // proportional open-loop GPC cap when no sensor is present.
                                    let target_pl_mw =
                                        crate::rmapi_node::gpu_power_limit_mw(this_gpu_id);
                                    unsafe {
                                        nv_rs_rmapi_update_power_telemetry(
                                            this_gpu_id,
                                            u8::from(
                                                idle_gov.mode()
                                                    == pmu_pmgr::IdlePstateMode::LowPower,
                                            ),
                                            idle_gov.transitions(),
                                            idle_gov.total_idle_secs(),
                                            target_pl_mw,
                                        );
                                    }
                                    if target_pl_mw != 0 && idle_gov.mode() == pmu_pmgr::IdlePstateMode::Active {
                                        let pl_gpc =
                                            power_cap_gov.tick(target_pl_mw, new_gpc, hw_power_mw);
                                        if pl_gpc != applied_gpc_ndiv && pl_gpc > 0 {
                                            if let nv_rs_core::gpu::gv100_p0_boost::P0BoostStatus::Boosted {
                                                ..
                                            } = nv_rs_core::gpu::gv100_p0_boost::boost_gv100_p0(
                                                regs,
                                                pl_gpc,
                                                |us| unsafe { nv_rs_os_busy_us(us) },
                                            ) {
                                                applied_gpc_ndiv = pl_gpc;
                                                if let Some(ref mut st) = p0_restore {
                                                    st.cur_gpc_ndiv = pl_gpc;
                                                }
                                            }
                                        }
                                    }
                                    unsafe {
                                        crate::rmapi_node::update_live_telemetry(
                                            regs.pci_token(),
                                            live_mclk_khz,
                                            hw_util,
                                            hw_power_mw,
                                            Some(live_volt_uv),
                                        );
                                    }
                                };
                                let mut on_hshub_update = |regs: &mut LockedGpuRegisters,
                                                           c0: u32,
                                                           c1: u32,
                                                           c2: u32,
                                                           c6: u32|
                                 -> bool {
                                    // 0) Program `NV_PFB_FBHUB_PCIE_FLUSH_SYSMEM_ADDR (0x100c10)`
                                    // (`_nv041625rm`), HSHUB/FBHUB CG prod (`0x1facb0`, `0x100c98`),
                                    // and sync HSHUB MMU from FBHUB MMU (`_nv045984rm`).
                                    for (src, dst) in [
                                        (0x0010_0c80u32, 0x001f_ac80u32),
                                        (0x0010_0cc4u32, 0x001f_acc4u32),
                                        (0x0010_0cc8u32, 0x001f_acc8u32),
                                        (0x0010_0cccu32, 0x001f_acccu32),
                                    ] {
                                        if let Ok(v) = regs.read32(src) {
                                            let _ = regs.write32(dst, v);
                                        }
                                    }
                                    let _ = regs.write32(0x001f_acb0, 0x0000_4242);
                                    let _ = regs.write32(0x001f_acb4, 0x0000_0000);
                                    let _ = regs.write32(0x0010_0c98, 0x0000_4242);
                                    let _ = regs.write32(0x0010_0c9c, 0x0000_0000);

                                    let cur_ltcs = regs.read32(0x0010_0800).unwrap_or(0x10);
                                    let cur_ltcs2 = regs.read32(0x0010_0804).unwrap_or(0);
                                    let nvlink_peer_mask = (!c0 >> 16) & 0xff;
                                    let new_ltcs =
                                        (cur_ltcs & 0xff00_ffff) | (nvlink_peer_mask << 16);

                                    let mut tmp_io = PmuIo {
                                        registers: regs,
                                        parts: unsafe { &mut *parts_ptr },
                                    };
                                    if let Some((_, mapping)) = *field!(tmp_io, buffer) {
                                        if tmp_io.registers.read32(0x0010_0c10).unwrap_or(0) == 0 {
                                            let _ = tmp_io.registers.write32(
                                                0x0010_0c10,
                                                (mapping.address >> 8) as u32,
                                            );
                                        }
                                    }
                                    let saved_budget = *field!(tmp_io, budget);
                                    *field!(tmp_io, budget) = None;

                                    // 1) `_nv058089rm` step 1 (`_nv035877rm` -> `_nv047574rm`):
                                    // Update `HSHUB_CONFIG6/1/2/0` (`0x1fbc18`, `0x1fbc04..0x1fbc08`,
                                    // `0x1fbc00`) via PMU `unit=0x0f, func=9` (`va 0x2bb2d`).
                                    let mut rpc = [0u8; 0x20];
                                    rpc[0] = 0x00;
                                    rpc[1] = 0x0f; // RM_PMU_UNIT_CMDMGMT
                                    rpc[2] = 0x09; // HSHUB_UPDATE
                                    let vals = [c0, c1, c2, c6];
                                    for (i, &v) in vals.iter().enumerate() {
                                        let b = v.to_le_bytes();
                                        let base = 0x10 + i * 4;
                                        for j in 0..4 {
                                            unsafe {
                                                core::ptr::write_volatile(&mut rpc[base + j], b[j]);
                                            }
                                        }
                                    }
                                    let transport = field!(tmp_io, transport);
                                    let hshub_ok = matches!(
                                        transport.execute(&mut tmp_io, &mut rpc),
                                        Ok(NvStatus::OK)
                                    );

                                    // 2) `_nv058089rm` step 5 (`_nv045546rm` + `_nv045547rm` + `_nv045423rm`):
                                    // Update `0x100ec0` bits `23:16` and Level-2 `FBHUB/HSHUB_NUM_ACTIVE_LTCS`
                                    // (`0x100800`/`0x1fbc20`) via PMU Sequencer RPC (`RM_PMU_UNIT_SEQ`,
                                    // opcodes `0x41`/`0x42`/`0x16`, super-surface `0x206f60`).
                                    if let Ok(ec0) = tmp_io.registers.read32(0x0010_0ec0) {
                                        let _ = tmp_io.registers.write32(
                                            0x0010_0ec0,
                                            (ec0 & 0xff00_ffff) | (nvlink_peer_mask << 16),
                                        );
                                    }
                                    let words: [u32; 6] = [
                                        0x0002_0041, // LTCS (opcode 0x41, size=2 dwords)
                                        new_ltcs,
                                        0x0002_0042, // LTCS2 (opcode 0x42, size=2 dwords)
                                        cur_ltcs2,
                                        0x0002_0016, // EXIT (opcode 0x16, size=2 dwords)
                                        0,
                                    ];
                                    let wrote = hshub_ok
                                        && tmp_io
                                            .surface_at(0x0020_6f60, 24)
                                            .and_then(|at| {
                                                tmp_io.bar2_bytes(at, 24, |idx| {
                                                    let w = words[idx >> 2];
                                                    ((w >> ((idx & 3) * 8)) & 0xff) as u8
                                                })
                                            })
                                            .is_ok();
                                    let seq_ok = if wrote {
                                        let mut seq_rpc = [0u8; 0x20];
                                        seq_rpc[0] = 0x00;
                                        seq_rpc[1] = 0x02; // RM_PMU_UNIT_SEQ
                                        seq_rpc[2] = 0x00;
                                        seq_rpc[0x18] = 24;
                                        let transport = field!(tmp_io, transport);
                                        matches!(
                                            transport.execute(&mut tmp_io, &mut seq_rpc),
                                            Ok(NvStatus::OK)
                                        )
                                    } else {
                                        false
                                    };

                                    *field!(tmp_io, budget) = saved_budget;
                                    hshub_ok && seq_ok
                                };
                                if nvlink_ready {
                                    // Program NVLink PCE2LCE map (Table[4]) upfront on NVLink-capable
                                    // SXM2 GPUs before PFIFO/CE bringup so PCE8 latches cleanly;
                                    // PCIe-only GPUs (NVLink fused off) keep Table[0].
                                    let fused_off =
                                        nv_rs_core::gpu::nvlink_gv100::nvlink_is_fused_off(
                                            io.registers,
                                        );
                                    let topo = if fused_off {
                                        &nv_rs_core::gpu::nvlink_gv100::GV100_PCE2LCE_TOPOLOGY_TABLE[0]
                                    } else {
                                        &nv_rs_core::gpu::nvlink_gv100::GV100_PCE2LCE_TOPOLOGY_TABLE[4]
                                    };
                                    let _ = nv_rs_core::gpu::nvlink_gv100::configure_gv100_ce_pce2lce_for_topology(
                                        io.registers,
                                        topo,
                                    );
                                }
                                // Boot ACR-authenticated LS video/security Falcons (NVDEC/NVENC/SEC2)
                                // and initialize the PMU VFE/THERM/VOLT/CLK/PMGR/PERF task stack state.
                                if let Ok(vrep) =
                                    nv_rs_core::gpu::video_falcon::boot_video_engines(io.registers)
                                {
                                    io.parts.notes.note(0x5649_0001, vrep.ready_mask);
                                }
                                {
                                    let mut pmu_stack =
                                        nv_rs_core::gpu::pmu_task_stack::PmuTaskStack::new();
                                    let _ = pmu_stack.mark_stage_loaded(
                                        nv_rs_core::gpu::pmu_task_stack::PmuTaskStage::Vfe,
                                    );
                                    io.parts
                                        .notes
                                        .note(0x504d_0088, u32::from(pmu_stack.loaded_mask));
                                }
                                crate::bar1_bringup::run_runtime_hold(
                                    io.registers,
                                    plan,
                                    computed,
                                    default_us,
                                    main_ctx_size,
                                    nvlink_ready,
                                    &loaded.golden,
                                    &mut on_gr_reset,
                                    &mut on_tick,
                                    &mut on_hshub_update,
                                );
                                if nvlink_ready {
                                    nv_rs_core::gpu::nvlink_gv100::restore_gv100_ce_pce2lce_default(
                                        io.registers,
                                    );
                                }
                                if nvlink_ready
                                    && io.registers.read32(0x001f_bc00).unwrap_or(
                                        nv_rs_core::gpu::nvlink_gv100::HSHUB_CONFIG0_ALL_PCIE,
                                    ) != nv_rs_core::gpu::nvlink_gv100::HSHUB_CONFIG0_ALL_PCIE
                                {
                                    let c6 = io.registers.read32(0x001f_bc18).unwrap_or(0);
                                    let _ = on_hshub_update(
                                        io.registers,
                                        nv_rs_core::gpu::nvlink_gv100::HSHUB_CONFIG0_ALL_PCIE,
                                        0,
                                        0,
                                        c6,
                                    );
                                }
                                if let Some(base) = hbm_session.baseline {
                                    if !hbm_session.restore(io.registers, |us| unsafe {
                                        nv_rs_os_busy_us(us)
                                    }) {
                                        log_hbm_outcome(
                                            &hbm_session,
                                            nv_rs_core::gpu::hbm_clock::HbmOutcome::ClockUnknown,
                                            base.ndiv(),
                                        );
                                    }
                                }
                                if let Some(state) = stock_vf.as_ref() {
                                    if !stock_vf_dead {
                                        let ended = stock_vf_end(&mut io, state);
                                        io.parts.notes.note(
                                            NOTE_STOCK_VF + 0xe2,
                                            status_code(ended.map(|()| NvStatus::OK)),
                                        );
                                    }
                                }
                                if let Some(saved_p0) = p0_restore {
                                    nv_rs_core::gpu::gv100_p0_boost::restore_gv100_p0(
                                        io.registers,
                                        saved_p0,
                                        |us| unsafe { nv_rs_os_busy_us(us) },
                                    );
                                }
                                if volt_raised {
                                    runtime_pmu_volt_restore(&mut io, live_volt_uv);
                                }
                                runtime_video_unload(io.registers);
                            }
                        }
                    }
                }
                drain(&mut io);
            }
        }
        *field!(io, budget) = None;
        log_registers(io.registers, &notes, &READBACK, NOTE_READBACK);
        // OBJSEC2 Unload precedes Graphics StateUnload in the original's
        // unload order (SEC2 is loaded after Graphics).
        if field!(io, sec2).started() || sec2_attempted {
            if sec2_unload(&mut io) {
                self.steps |= STEP_SEC2_UNLOAD;
            }
        } else {
            self.steps |= STEP_SEC2_UNLOAD;
        }
    }
}

/// Logs a GV100 HBM2 session outcome other than a verified unlock (which has its own lines).
#[cfg(not(nv_rs_edu_guest))]
fn log_hbm_outcome(
    session: &nv_rs_core::gpu::hbm_clock::HbmSession,
    outcome: nv_rs_core::gpu::hbm_clock::HbmOutcome,
    requested_ndiv: u8,
) {
    let (kind, fbpa, value) = match session.survey_fault {
        Some(fault) => (fault.kind as u32, u32::from(fault.fbpa), fault.value),
        None => (0, 0, 0),
    };
    unsafe {
        nv_rs_hbm_clock_outcome_log(
            outcome as u32,
            u32::from(requested_ndiv),
            session.current_khz,
            kind,
            fbpa,
            value,
        );
    }
}

/// PMU Load `_nv051860rm` (core `pmu_ls_start`).
#[inline(never)]
fn pmu_load(io: &mut PmuIo<'_, '_>) -> bool {
    let fixed = io.parts.fixed;
    let load = pmu_ls_start::Inputs {
        instance_address: fixed.instance,
        surface_address: fixed.surface,
        surface_bytes: fixed.surface_bytes as u32,
        buffer: pmu_level::GV100_PMU_42B && pmu_level::GV100_PMU_5C7,
        boot_vector: fixed.boot.boot_vector,
        os_version: fixed.boot.os_version,
        gpu_90c: fixed.software.gpu_90c,
        gpu_916: fixed.software.gpu_916,
        gpu_6d59: fixed.software.gpu_6d59,
        argument_cb0: pmu_level::GV100_PMU_CB0,
        // A GCX object exists on a GV100 (reports/gpu-pmu-level-validation.json).
        gcx: true,
        lpwr_gating: pmu_level::lpwr_gating(
            pmu_level::GV100_PMU_AF8,
            Some(&providers::GV100_OBJECT_22C8),
        ),
        // The traced board maps one (BAR0 lines 147407-147416).
        second_surface: true,
    };
    let outcome = pmu_ls_start::load(io, &load);
    let notes = &io.parts.notes;
    match outcome {
        Ok(outcome) => {
            notes.note(NOTE_LOAD_STATUS, outcome.status.0);
            notes.note(NOTE_LOAD_STATE, outcome.state);
            let word = |at: usize| {
                u32::from_le_bytes([
                    outcome.arguments[at],
                    outcome.arguments[at + 1],
                    outcome.arguments[at + 2],
                    outcome.arguments[at + 3],
                ])
            };
            notes.note(NOTE_ARGUMENT_FREQUENCY, word(0));
            notes.note(NOTE_ARGUMENT_FLAGS, word(0x28));
            // W24: the twelve words the boot built, to compare against the
            // stock trace's 0xffd0 block (147435-147446): 0x202fbf00, six
            // zeros, 0x04000000, 0, 0x20207a00, 0, 0.
            for index in 0..12usize {
                notes.note(NOTE_STOCK_VF + 0x140 + index as u32, word(index * 4));
            }
            *field!(io, kernel_state) = outcome.state;
            outcome.status == NvStatus::OK && outcome.state == pmu_irq_service::STATE_STARTED
        }
        Err(status) => {
            notes.note(NOTE_LOAD_STATUS, 0x8000_0000 | status.0 & 0x0fff_ffff);
            // How far the boot went is not known; the teardown treats the
            // PMU as started.
            *field!(io, kernel_state) = pmu_irq_service::STATE_STARTED;
            false
        }
    }
}

/// The INIT message through the PMU class's interrupt service
/// (`_nv052477rm`; the original's PostLoad waits for it the same way when it
/// did not arrive by interrupt). Bounded by the GPU's default interval.
#[inline(never)]
fn wait_init(io: &mut PmuIo<'_, '_>) -> bool {
    let deadline = io.deadline(0);
    let mut scratch = [0u8; 0x18];
    let (mut passes, mut pending) = (0u32, 0u32);
    let status = loop {
        passes += 1;
        let seen = match pmu_fbq::Io::interrupt_pass(io) {
            Ok(seen) => seen,
            Err(status) => break Err(status),
        };
        if seen {
            pending += 1;
            let gate = io.service_gate();
            let transport = field!(io, transport);
            match pmu_irq_service::service(io, transport, &gate, &mut scratch) {
                Ok(pass) => {
                    if let Some(status) = pass.init {
                        break Ok(Some(status));
                    }
                }
                Err(status) => break Err(status),
            }
        }
        if PmuIo::expired(deadline) != NvStatus::OK {
            break Ok(None);
        }
        unsafe { nv_rs_os_busy_us(INIT_POLL_US) };
    };
    let notes = Notes(io.parts.notes.0);
    notes.note(
        NOTE_INIT_PASSES,
        passes.min(0xffff) | pending.min(0xffff) << 16,
    );
    notes.note(
        NOTE_INIT_STATUS,
        match status {
            Ok(Some(status)) => status.0,
            Ok(None) => 0xffff_ffff,
            Err(status) => 0x8000_0000 | status.0 & 0x0fff_ffff,
        },
    );
    let done = status == Ok(Some(NvStatus::OK));
    *field!(io, kernel_state) = match status {
        Ok(Some(NvStatus::OK)) => pmu_irq_service::STATE_INIT_DONE,
        Ok(Some(_)) => pmu_irq_service::STATE_INIT_FAILED,
        _ => pmu_irq_service::STATE_STARTED,
    };
    // The message as the PMU wrote it: what the firmware puts in the bytes
    // the driver does not examine is not known from the trace.
    if matches!(status, Ok(Some(_))) {
        let mut message = [0u8; pmu_fbq::INIT_MESSAGE_BYTES];
        if pmu_fbq::Io::surface_read(io, pmu_fbq::MSGQ_OFFSET, &mut message).is_ok() {
            for (index, word) in message.as_chunks::<4>().0.iter().enumerate() {
                notes.note(NOTE_INIT_WORD + index as u32, u32::from_le_bytes(*word));
            }
        }
    }
    if done {
        // Request waits run the same service from here on.
        let gate = io.service_gate();
        field!(io, transport).interrupt_entry = Some(gate);
    }
    let transport = field!(io, transport);
    notes.note(
        NOTE_TRANSPORT,
        u32::from(transport.falcon_value())
            | (transport.irregular_messages & 0xff) << 16
            | (transport.rejected_messages & 0xff) << 24,
    );
    done
}

/// OBJSEC2 Load `_nv055933rm` (core `falcon_ls_start`): the region request
/// and the bootstrap request for Falcon 7 on the way.
#[inline(never)]
fn sec2_start(io: &mut PmuIo<'_, '_>, descriptor: &[u8; ls::BOOT_DESCRIPTOR_BYTES]) -> bool {
    let environment = io.parts.fixed.environment();
    let boot = ls::Sec2Boot {
        descriptor,
        os_word: io.parts.fixed.sec2_os,
    };
    let falcon = field!(io, sec2);
    let loaded = ls::sec2_load(io, falcon, &ls::Sec2Object::GV100, &environment, &boot);
    io.falcon_status(loaded, NOTE_SEC2_STATUS) == Ok(NvStatus::OK)
}

/// `_nv033633rm` (core `gr_fecs_start`): the FECS and GPCCS starts with
/// their bootstrap requests, FECS ready, the watchdog method, the size
/// queries.
#[inline(never)]
fn fecs_discover(io: &mut PmuIo<'_, '_>, loaded: &gr_bringup::Loaded<'_>) -> bool {
    let fixed = io.parts.fixed;
    let subcontexts = match fecs::subcontext_count(io, GV100_KFIFO_44D) {
        Ok(count) => count,
        Err(_) => return false,
    };
    let discovery = fecs::Inputs {
        gpu_4de4: fixed.gpu_4de4 & 0xff != 0,
        gpu_e00: false,
        gpu_1e18: fixed.software.gpu_1e18,
        gpu_90e: fixed.software.gpu_90e,
        gpu_4de2: fixed.software.gpu_4de2,
        // GPU+92d is clear on a GV100; one Graphics instance.
        mig: false,
        instance: 0,
        // InitLocked completed, or the Graphics level had not loaded.
        grinfo_0: 1,
        gr_15b1: false,
        gr_15b2: false,
        gr_15b3: false,
        gr_15c0: fecs::GV100_GR_15C0,
        three_d: true,
        gr_45f4: false,
        gpc_count: loaded.gpc_count,
        chip: fecs::GV100,
        grinfo_530: true,
        grinfo_550: loaded.prepared.geometry.grinfo_550,
        max_subcontexts: subcontexts,
        lpwr: Some(fecs::Lpwr {
            controls_e0: 0,
            mask_1820: 0,
        }),
    };
    let state = field!(io, sizes);
    let outcome = fecs::discover(io, &discovery, state);
    let notes = Notes(io.parts.notes.0);
    let sizes = field!(io, sizes);
    for (index, size) in sizes.sizes.iter().enumerate() {
        notes.note(NOTE_SIZE + index as u32, *size);
    }
    match outcome {
        Ok(outcome) => {
            notes.note(NOTE_FECS_STATUS, outcome.status.0);
            if let Some(value) = outcome.ready {
                notes.note(NOTE_FECS_READY, value);
            }
            if let Some(value) = outcome.mailbox6 {
                notes.note(NOTE_FECS_MAILBOX6, value);
            }
            notes.note(NOTE_FECS_ANSWERED, outcome.answered);
            if let (Some(slices), Some(count)) = (outcome.ltc_slices, outcome.ltc_count) {
                notes.note(NOTE_LTC, (slices & 0xff) << 8 | count & 0xff);
            }
            outcome.status == NvStatus::OK && outcome.answered == 0xf
        }
        Err(fecs::Error::Unsupported(text)) => {
            notes.note(NOTE_REFUSAL_TEXT, text_code(text));
            notes.note(NOTE_FECS_STATUS, 0x8000_0000 | NvStatus::NOT_SUPPORTED.0);
            false
        }
        Err(fecs::Error::Provider(status)) => {
            notes.note(NOTE_FECS_STATUS, 0x8000_0000 | status.0 & 0x0fff_ffff);
            false
        }
    }
}

/// One more service pass, so that an event the PMU sent on its own account
/// is consumed and logged before the teardown.
#[inline(never)]
fn drain(io: &mut PmuIo<'_, '_>) {
    if *field!(io, kernel_state) != pmu_irq_service::STATE_INIT_DONE
        || field!(io, transport).has_failed()
    {
        return;
    }
    let mut scratch = [0u8; 0x18];
    if pmu_fbq::Io::interrupt_pass(io) == Ok(true) {
        let gate = io.service_gate();
        let transport = field!(io, transport);
        let _ = pmu_irq_service::service(io, transport, &gate, &mut scratch);
    }
    io.parts.notes.note(NOTE_EVENTS, *field!(io, events));
}

/// OBJSEC2 Unload `_nv055940rm` (core `falcon_ls_start`).
#[inline(never)]
fn sec2_unload(io: &mut PmuIo<'_, '_>) -> bool {
    let environment = io.parts.fixed.environment();
    let falcon = field!(io, sec2);
    let unloaded = ls::sec2_unload(io, falcon, &ls::Sec2Object::GV100, &environment);
    io.falcon_status(unloaded, NOTE_SEC2_UNLOAD) == Ok(NvStatus::OK)
}

/// What the PMU unload step did.
#[derive(Clone, Copy, Default)]
struct Unloaded {
    /// The class's Unload ran to its end.
    ran: bool,
    detached: bool,
    /// The reset sequence must run, and the unmappings after it.
    reset: bool,
    /// The level's own path: the class's Unload could not run.
    fallback: bool,
}

/// PMU Unload `_nv052517rm` (core `pmu_unload`). When the class's Unload
/// cannot run (the PMU never started, the INIT message failed, a request
/// timed out before), the level takes the path the Unload takes after a
/// failed detach: the reset sequence, then the unmappings.
#[inline(never)]
fn pmu_unload_step(registers: &mut LockedGpuRegisters, parts: &mut Parts<'_>) -> Unloaded {
    let mut io = PmuIo { registers, parts };
    let state = *field!(io, kernel_state);
    let mut unloaded = Unloaded::default();
    if state == pmu_irq_service::STATE_NONE && !field!(io, space).in_use() {
        // The PMU Load made no mapping: nothing to unload.
        io.parts.notes.note(NOTE_PMU_UNLOAD, 0);
        return unloaded;
    }
    let transport = field!(io, transport);
    let result = pmu_unload::unload(
        &mut io,
        transport,
        &pmu_unload::Inputs {
            kernel_state: state,
            pmu_9a2: pmu_level::GV100_PMU_9A2,
            buffer_mapped: pmu_level::GV100_PMU_42B && pmu_level::GV100_PMU_5C7,
        },
    );
    let mut provider = 0;
    match result {
        Ok(outcome) => {
            unloaded.ran = true;
            unloaded.detached = outcome.detached;
            unloaded.reset = outcome.reset;
            *field!(io, kernel_state) = outcome.kernel_state;
        }
        Err(status) => {
            provider = status.0 & 0xffff;
            unloaded.fallback = true;
            unloaded.reset = true;
            *field!(io, reset_pending) = true;
            *field!(io, deferred) = 7;
            field!(io, transport).shut_down();
            *field!(io, kernel_state) = pmu_irq_service::STATE_NONE;
        }
    }
    io.parts.notes.note(
        NOTE_PMU_UNLOAD,
        u32::from(unloaded.ran)
            | u32::from(unloaded.detached) << 1
            | u32::from(unloaded.reset) << 2
            | u32::from(unloaded.fallback) << 3
            | provider << 16,
    );
    io.parts.notes.note(NOTE_EVENTS, *field!(io, events));
    unloaded
}

/// The unmappings that waited for the reset sequence, the release of the
/// address space's state and of the system memory.
///
/// (Review finding F2.) The two allocations are mapped in the PMU's address
/// space. They are freed here only when the PMU is known stopped
/// (`pmu_stopped`: detached by its Unload, or the reset sequence returned 0)
/// and every unmapping and the release of the space completed. Otherwise
/// they stay allocated in the ACR level's DMA context, whose cleanup frees
/// them once bus mastering is confirmed off, or reports the leak.
#[inline(never)]
fn cleanup(registers: &mut LockedGpuRegisters, parts: &mut Parts<'_>, pmu_stopped: bool) -> bool {
    // #136: the VBIOS image if startup ended before the power bring-up took it, and the
    // session's power copy-out shape.
    #[cfg(not(nv_rs_edu_guest))]
    unsafe {
        let persist = parts.persist.as_ptr();
        drop((*persist).pmu_vbios.take());
        (*persist).status_shape = None;
    }
    let mut io = PmuIo { registers, parts };
    *field!(io, reset_pending) = false;
    let deferred = core::mem::take(field!(io, deferred));
    let mut complete = true;
    for step in 0..3 {
        if deferred >> step & 1 != 0 && io.unmap_step(step).is_err() {
            complete = false;
        }
    }
    // Mappings a failed Load left behind without an Unload.
    if field!(io, space).in_use() {
        for step in 0..3 {
            if io.unmap_step(step).is_err() {
                complete = false;
            }
        }
    }
    if !field!(io, space).in_use() {
        // Nothing is mapped in the PMU address space (any more).
        *field!(io, cleanup) |= 7;
    }
    // Destroy (`_nv051856rm`): no device access.
    if field!(io, space).release().is_ok() {
        *field!(io, cleanup) |= 8;
    } else {
        complete = false;
    }
    let reach = level_guard::Reach {
        // The ACR level turns bus mastering off after this cleanup.
        mastering_off: false,
        falcons_stopped: pmu_stopped,
        unmapped: complete,
    };
    if level_guard::dma_release(reach) == level_guard::Release::Leak {
        let kept =
            u32::from(field!(io, buffer).is_some()) | u32::from(field!(io, second).is_some()) << 1;
        if kept != 0 {
            io.parts.notes.note(NOTE_DMA_KEPT, kept);
            io.parts.notes.note(NOTE_CLEANUP, *field!(io, cleanup));
            return false;
        }
    }
    for (bit, memory) in [
        (0x10, field!(io, buffer).take()),
        (0x20, field!(io, second).take()),
    ] {
        match (memory, io.parts.dma.as_deref_mut()) {
            (Some(memory), Some(dma)) => {
                if system_release(dma, memory) {
                    *field!(io, cleanup) |= bit;
                } else {
                    complete = false;
                }
            }
            (None, _) => *field!(io, cleanup) |= bit,
            (Some(_), None) => complete = false,
        }
    }
    io.parts.notes.note(NOTE_CLEANUP, *field!(io, cleanup));
    complete
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn effective_v100_hbm_ndiv(pci: *mut c_void) -> nv_rs_core::gpu::hbm_clock::HbmNdivSnapshot {
    let global_gen = unsafe { nv_rs_v100_hbm_ndiv_gen() };
    let map_gen = unsafe { nv_rs_v100_hbm_ndiv_map_gen() };
    let mut dom = 0u16;
    let mut bus = 0u8;
    let mut dev = 0u8;
    let mut func = 0u8;
    let mut map_entry = None;
    let mut map_hash = 0u64;
    if unsafe { nv_rs_pci_bdf(pci, &mut dom, &mut bus, &mut dev, &mut func) } {
        let mut buf = core::mem::MaybeUninit::<[u8; 256]>::uninit();
        let n = unsafe { nv_rs_v100_hbm_ndiv_map_copy(buf.as_mut_ptr().cast::<u8>(), 256) }.min(256);
        let bytes = unsafe { core::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), n) };
        map_hash = nv_rs_core::gpu::hbm_clock::hash_bdf_clock_map_bytes_for_domain(bytes, dom);
        map_entry = nv_rs_core::gpu::hbm_clock::parse_bdf_clock_override_bytes(
            bytes, dom, bus, dev, func,
        )
        .map(|val| val.min(255) as u8);
    }
    let ndiv = map_entry.unwrap_or_else(|| unsafe { nv_rs_v100_hbm_ndiv() }.min(255) as u8);
    nv_rs_core::gpu::hbm_clock::HbmNdivSnapshot {
        ndiv,
        map_entry,
        map_hash,
        global_gen,
        map_gen,
    }
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn effective_v100_p0_gpc_ndiv(pci: *mut c_void) -> u16 {
    let mut dom = 0u16;
    let mut bus = 0u8;
    let mut dev = 0u8;
    let mut func = 0u8;
    if unsafe { nv_rs_pci_bdf(pci, &mut dom, &mut bus, &mut dev, &mut func) } {
        let mut buf = core::mem::MaybeUninit::<[u8; 256]>::uninit();
        let n =
            unsafe { nv_rs_v100_p0_gpc_ndiv_map_copy(buf.as_mut_ptr().cast::<u8>(), 256) }.min(256);
        let bytes = unsafe { core::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), n) };
        if let Some(val) = nv_rs_core::gpu::hbm_clock::parse_bdf_clock_override_bytes(
            bytes, dom, bus, dev, func,
        ) {
            return val.min(511) as u16;
        }
    }
    unsafe { nv_rs_v100_p0_gpc_ndiv() }.min(511) as u16
}

fn runtime_ina3221_init(regs: &mut LockedGpuRegisters) -> Option<(u32, u8)> {
    let gpu_id = unsafe { nv_rs_pci_gpu_id(regs.pci_token()) };
    // Scan PMGR I2C ports (0 & 2 first for V100-SXM2, then any other idle-high pull-up
    // port across 0..PMGR_I2C_MAX_PORTS for V100-PCIe and SXM2-to-PCIe adapter boards).
    const PORT_ORDER: [u32; 10] = [0, 2, 1, 3, 4, 5, 6, 7, 8, 9];
    for port in PORT_ORDER {
        if port != 0 && port != 2 {
            let Ok(snap) = pmgr_i2c::snapshot_port(regs, port) else {
                continue;
            };
            if !snap.lines_idle_high() {
                continue;
            }
        }
        for addr in [0x40u8, 0x41u8, 0x42u8, 0x43u8] {
            if let Ok(r) =
                pmgr_i2c::ina3221_read_board_power(regs, port, addr, [1, 1, 1], |us| unsafe {
                    nv_rs_os_busy_us(us)
                })
            {
                let id_word = (u32::from(r.mfg_id) << 16) | u32::from(r.die_id);
                let loc_word = (port << 8) | u32::from(addr);
                unsafe {
                    nv_rs_pmgr_power_log(gpu_id, id_word, loc_word, r.ch_mw[0], r.ch_mw[2]);
                }
                if r.mfg_id == pmgr_i2c::INA3221_MFG_ID_TI
                    && r.die_id == pmgr_i2c::INA3221_DIE_ID_3221
                {
                    return Some((port, addr));
                }
            }
        }
    }
    unsafe {
        nv_rs_pmgr_power_log(gpu_id, 0, 0xdead, 0, 0);
    }
    None
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn runtime_ina3221_poll(regs: &mut LockedGpuRegisters, port: u32, addr: u8) -> Option<u32> {
    let r = pmgr_i2c::ina3221_read_board_power(regs, port, addr, [1, 0, 1], |us| unsafe {
        nv_rs_os_busy_us(us)
    })
    .ok()?;
    if (10_000..=350_000).contains(&r.total_mw) {
        Some(r.total_mw)
    } else {
        None
    }
}

// ---------------------------------------------------------------------------------------
// #136: PMU-owned board power on GV100 (opt-in, `v100_pmu_power`).
//
// Stock 580.178.04, before its first power read, sends nine BOARDOBJ_GRP_CMD SETs
// (PERF unit 0x13: pstates, vpstates, VFE variables, VFE equations; PMGR unit 0x18: I2C
// devices, power equations, sensors, devices, policies), each after writing its group
// into the PMU super-surface, then reads power with a PWR_DEVICE copy-out. nvidia_rs
// never populated those groups, so the PMU never sampled the board's INA3221. Here the
// groups, requests and copy-out region are built from this GPU's VBIOS by
// `gv100_pmu_tables`. No LOAD is sent. Evidence: [O] on one adapter-board
// V100-SXM2-16GB (byte-identical to stock there); see the module docs.
//
// Log stages (`nv_rs_pmu_power_log`): 1 VBIOS capture error; 2 (0xffff = VBIOS not
// understood | mask, top-group count); 3 (command, error) group write failed;
// 4 (command, status, CPUCTL) per command; 5 (copy-out, mW, mA); 6 (PC, SP, r14) PMU
// halted; 7 (commands completed, mW) summary; 8 (status, CPUCTL) a live power read
// failed and polling stopped for this session.
// ---------------------------------------------------------------------------------------

/// Size of `Persist::power_req_buf`: the largest built request
/// (`gv100_pmu_tables::REQUEST_MAX`, 0x434), rounded up.
#[cfg(not(nv_rs_edu_guest))]
const POWER_REQ_BYTES: usize = 0x440;
#[cfg(not(nv_rs_edu_guest))]
const _: () = assert!(gv100_pmu_tables::REQUEST_MAX <= POWER_REQ_BYTES);

/// This GPU's VBIOS image (`Persist::pmu_vbios`).
#[cfg(not(nv_rs_edu_guest))]
struct PmuVbios {
    image: Storage,
    len: usize,
    bit: u32,
    base: u32,
    expansion: u32,
}
#[cfg(not(nv_rs_edu_guest))]
impl PmuVbios {
    fn bytes(&self) -> &[u8] {
        // Exclusively owned and at least GV100_MAX_BYTES >= len long.
        unsafe { core::slice::from_raw_parts(self.image.pointer.cast::<u8>().as_ptr(), self.len) }
    }
}

/// Captures the PROM the way `gr_bringup::vbios_overrides` does. Err codes: 1 boot
/// register, 2 not a GV100 (expected, not logged), 3 allocation, 4 PROM read, 5 image
/// list, 6 BIT header, 7 no PROM source for this chip.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn pmu_vbios_capture(io: &mut PmuIo<'_, '_>) -> Result<PmuVbios, u32> {
    let boot0 = io.registers.read32(0).map_err(|_| 1u32)?;
    // GV100 only (PMC_BOOT_0 chip id 0x140): the group layouts and super-surface
    // offsets in `gv100_pmu_tables` are GV100's. Other chips are left untouched.
    if (boot0 >> 20) & 0x1ff != 0x140 {
        return Err(2);
    }
    // chip_arch: legacy PMC_BOOT_0 architecture and implementation.
    let architecture = (boot0 >> 3 & 0x20) | (boot0 >> 24 & 0x1f);
    let implementation = (boot0 >> 20) & 0xf;
    let source =
        rom::PromSelection::select(architecture, implementation, RuntimeVariant::PfMonolithic)
            .map_err(|_| 7u32)?;
    let image = Storage::zeroed(rom::GV100_MAX_BYTES).ok_or(3u32)?;
    // Exclusively owned, GV100_MAX_BYTES long and zeroed until `image` drops.
    let buf = unsafe {
        core::slice::from_raw_parts_mut(image.pointer.cast::<u8>().as_ptr(), rom::GV100_MAX_BYTES)
    };
    source.capture(&mut *io.registers, buf).map_err(|_| 4u32)?;
    let parsed = rom_descriptors::parse_owned_gv100::<7>(buf);
    let Ok(list) = &parsed else {
        return Err(5);
    };
    let mut end = 0u32;
    for entry in list.entries() {
        end = end.max(entry.relative_offset.saturating_add(entry.bytes));
    }
    let (expansion, base) = gr_level::vbios_expansion(
        list.entries()
            .iter()
            .map(|e| (e.relative_offset, e.bytes, e.code_type)),
    );
    let len = (end as usize).min(rom::GV100_MAX_BYTES);
    let bit = match rom_bit::locate(&buf[..len], 0) {
        Ok(found) if found.status == NvStatus::OK => found.offset,
        _ => return Err(6),
    };
    Ok(PmuVbios {
        image,
        len,
        bit,
        base,
        expansion,
    })
}

/// Zero-fills group `index`'s super-surface region and writes it from the VBIOS.
/// Err codes: 1 index, 2 surface, 3 zero fill, 4 table not understood, 5 BAR2 write.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn pmu_write_group(
    io: &mut PmuIo<'_, '_>,
    vb: &gv100_pmu_tables::Vbios<'_>,
    index: usize,
) -> Result<(), u32> {
    let g = gv100_pmu_tables::GROUPS.get(index).ok_or(1u32)?;
    let at = io
        .surface_at(g.surface, g.region as usize)
        .map_err(|_| 2u32)?;
    // black_box: a constant byte lets LLVM emit memset (refused in the module).
    io.bar2_bytes(at, g.region as usize, |_| black_box(0))
        .map_err(|_| 3u32)?;
    let mut failed = false;
    let built = gv100_pmu_tables::emit(vb, index, &mut |off, byte| {
        if io.bar2_bytes(at + off, 1, |_| black_box(byte)).is_err() {
            failed = true;
        }
    });
    if built.is_none() {
        return Err(4);
    }
    if failed {
        return Err(5);
    }
    Ok(())
}

/// Writes the PWR_DEVICE copy-out region before a power read.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn pmu_write_copy_out(io: &mut PmuIo<'_, '_>, mask: u32, count: u16) -> Result<(), ()> {
    let g = gv100_pmu_tables::COPY_OUT;
    let len = g.region as usize;
    io.surface_at(g.surface, len)
        .and_then(|at| {
            io.bar2_bytes(at, len, |i| {
                black_box(gv100_pmu_tables::copy_out_byte(mask, count, i))
            })
        })
        .map(|_| ())
        .map_err(|_| ())
}

/// Sends built request `cmd` on the low queue, as stock does. Returns (status, or
/// 0x8000_0000 | status on a transport error; PMU CPUCTL).
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn pmu_send_built(io: &mut PmuIo<'_, '_>, cmd: usize) -> (u32, u32) {
    let Some(len) = gv100_pmu_tables::request_len(cmd) else {
        return (0x8000_ffff, 0);
    };
    let buf = field!(io, power_req_buf);
    if len > buf.len() {
        return (0x8000_fffe, 0);
    }
    let mut i = 0usize;
    while i < len {
        buf[i] = black_box(gv100_pmu_tables::request_byte(cmd, i));
        i += 1;
    }
    let st = match {
        let transport = field!(io, transport);
        transport.execute_with_scratch(io, pmu_fbq::Queue::Low, &mut buf[..len], 0)
    } {
        Ok(st) => st.0,
        Err(st) => 0x8000_0000 | st.0,
    };
    (st, io.registers.read32(0x0010_a100).unwrap_or(0xffff_ffff))
}

/// Device 0's (mW, mA) from the copy-out record the PMU fills (+0x1c mW, +0x20 mA,
/// +0x24 uV).
#[cfg(not(nv_rs_edu_guest))]
fn pmu_status_record(io: &mut PmuIo<'_, '_>) -> Option<(u32, u32)> {
    let mut rec = [0u8; 8];
    io.surface_at(gv100_pmu_tables::COPY_OUT.surface + 0x1c, 8)
        .and_then(|at| io.bar2_read_bytes(at, &mut rec))
        .ok()?;
    Some((
        u32::from_le_bytes([rec[0], rec[1], rec[2], rec[3]]),
        u32::from_le_bytes([rec[4], rec[5], rec[6], rec[7]]),
    ))
}

/// One live board-power read (mW) for the monitor tick. None until this session's boot
/// sequence completed.
///
/// A failed read (including a reply timeout, after which the transport refuses every
/// later command, as the original does: a timed-out request may still act in the
/// firmware) turns polling off for the rest of the session and is logged once (stage 8:
/// status, CPUCTL), so the tick never keeps issuing commands to a PMU that stopped
/// answering. The governor then falls back to its no-sensor behaviour.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn pmu_power_read(io: &mut PmuIo<'_, '_>) -> Option<u32> {
    let (mask, count) = (*field!(io, status_shape))?;
    let (st, cpuctl) = if pmu_write_copy_out(io, mask, count).is_ok() {
        let saved = *field!(io, budget);
        *field!(io, budget) = None;
        let sent = pmu_send_built(io, gv100_pmu_tables::COPY_OUT_CMD);
        *field!(io, budget) = saved;
        sent
    } else {
        (0x8000_00c0, 0)
    };
    let record = if st == 0 && cpuctl & 0x10 == 0 {
        pmu_status_record(io)
    } else {
        None
    };
    if record.is_none() {
        *field!(io, status_shape) = None;
        let gpu_id = unsafe { nv_rs_pci_gpu_id(io.registers.pci_token()) };
        unsafe { nv_rs_pmu_power_log(gpu_id, 8, st, cpuctl, 0) };
    }
    record.map(|(mw, _)| mw)
}

/// Stock's boot sequence, built: the nine groups, each followed by its SET request, then
/// three PWR_DEVICE copy-outs 1 s apart (as stock). Stops at the first failed command or
/// halted PMU. Returns the commands completed; on success the copy-out shape is stored
/// for `pmu_power_read`.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn pmu_built_sequence(
    io: &mut PmuIo<'_, '_>,
    gpu_id: u32,
    vb: &gv100_pmu_tables::Vbios<'_>,
    limit: usize,
) -> (u32, u32) {
    let log = |stage: u32, a: u32, b: u32, c: u32| unsafe {
        nv_rs_pmu_power_log(gpu_id, stage, a, b, c);
    };
    let Some((mask, count)) = gv100_pmu_tables::pwr_device_status_shape(vb) else {
        log(2, 0xffff, 0, 0);
        return (0, 0);
    };
    log(2, mask, u32::from(count), 0);
    let all = gv100_pmu_tables::GROUPS.len() as u32;
    let sets = all.min(limit as u32);
    // Three copy-outs follow the full set, as stock does. `v100_pmu_copyout=0`
    // leaves all nine SET groups posted but skips the read-only copy-outs: a
    // board whose copy-out shape the PMU rejects halts there, which would hide
    // the VOLT path stock runs next.
    let copyouts = if sets == all && unsafe { nv_rs_v100_pmu_copyout() } != 0 {
        3
    } else {
        0
    };
    let total = sets + copyouts;
    let mut k = 0u32;
    let mut mw = 0u32;
    while k < total {
        let cmd = if k < sets {
            if let Err(e) = pmu_write_group(io, vb, k as usize) {
                log(3, k + 1, e, 0);
                return (k, 0);
            }
            k as usize
        } else {
            if pmu_write_copy_out(io, mask, count).is_err() {
                log(3, k + 1, 0xc0, 0);
                return (k, 0);
            }
            gv100_pmu_tables::COPY_OUT_CMD
        };
        let (st, cpuctl) = pmu_send_built(io, cmd);
        // Stage 4: (command number attempted, status, CPUCTL).
        log(4, k + 1, st, cpuctl);
        if st != 0 || cpuctl & 0x10 != 0 {
            // PMU ICD: PC, SP, r14. A halt here is usually the ucode rejecting a group
            // (it executes `exit` on bad input); the PC locates the check.
            if cpuctl & 0x10 != 0 {
                let mut icd = |i: u32| {
                    let _ = io.registers.write32(0x0010_a200, (i << 8) | 8);
                    io.registers.read32(0x0010_a20c).unwrap_or(0xffff_ffff)
                };
                let (pc, sp, r14) = (icd(0x15), icd(0x14), icd(0xe));
                log(6, pc, sp, r14);
            }
            // Only the commands that completed are counted.
            return (k, 0);
        }
        k += 1;
        if k > sets {
            // Stock reads the record about 1 s after each copy-out.
            let mut t = 0;
            while t < 1000 {
                unsafe { nv_rs_os_busy_us(1_000) };
                t += 1;
            }
            let (p, a) = pmu_status_record(io).unwrap_or((0, 0));
            mw = p;
            log(5, k, p, a);
        }
    }
    *field!(io, status_shape) = Some((mask, count));
    (k, mw)
}

/// Runs once per GPU after the PMU is up (only with `v100_pmu_power=1`, only on GV100).
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn runtime_pmu_power_bringup(io: &mut PmuIo<'_, '_>) {
    let gpu_id = unsafe { nv_rs_pci_gpu_id(io.registers.pci_token()) };
    // Taken here, so the image is freed when this returns.
    let Some(captured) = field!(io, pmu_vbios).take() else {
        // Stage 1, code 8: VBIOS capture was skipped (e.g. PMU already running at init_locked)
        // or failed earlier; PMU power fallback cannot upload VBIOS tables.
        unsafe { nv_rs_pmu_power_log(gpu_id, 1, 8, 0, 0) };
        return;
    };
    let Some(vb) = gv100_pmu_tables::Vbios::new(
        captured.bytes(),
        captured.bit,
        captured.base,
        captured.expansion,
    ) else {
        unsafe { nv_rs_pmu_power_log(gpu_id, 2, 0xffff, 1, 0) };
        return;
    };
    // The board envelope is the type-0x01 policy entry (100/250/250 W on the
    // reference card), not the generic 300 W GV100 maximum. The governor's
    // open-loop path needs the board value to avoid throttling at the limit.
    if let Some(limit) = gv100_pmu_tables::board_power_limit(&vb) {
        crate::rmapi_node::set_gpu_board_power_limit_mw(gpu_id, limit.max_mw);
    }
    let saved = *field!(io, budget);
    *field!(io, budget) = None;
    let limit = unsafe { nv_rs_v100_pmu_groups() }.clamp(1, 9) as usize;
    let (done, mw) = pmu_built_sequence(io, gpu_id, &vb, limit);
    *field!(io, budget) = saved;
    unsafe { nv_rs_pmu_power_log(gpu_id, 7, done, mw, 0) };
}

#[cfg(not(nv_rs_edu_guest))]
#[allow(dead_code)]
#[inline(never)]
fn runtime_pmu_pmgr_init(io: &mut PmuIo<'_, '_>) -> bool {
    let gpu_id = unsafe { nv_rs_pci_gpu_id(io.registers.pci_token()) };
    let saved_budget = *field!(io, budget);
    *field!(io, budget) = None;

    let mut load_rpc = pmu_pmgr::build_pmgr_load_rpc(0);
    let load_res = {
        let transport = field!(io, transport);
        transport.execute(io, &mut load_rpc)
    };
    let load_st = match load_res {
        Ok(st) => st.0,
        Err(st) => st.0,
    };

    let (poll_st, ch0_mw, ch7_mw) = if load_st == 0 {
        let rpc = field!(io, pmgr_rpc_buf);
        pmu_pmgr::init_pwr_monitor_status_rpc(rpc, 0x0000_0083);
        let res = {
            let transport = field!(io, transport);
            transport.execute(io, rpc)
        };
        let pst = match res {
            Ok(st) => st.0,
            Err(st) => st.0,
        };
        let c0 = pmu_pmgr::parse_pwr_channel_status(rpc, 0)
            .map(|r| r.pwr_avg_mw)
            .unwrap_or(0);
        let c7 = pmu_pmgr::parse_pwr_channel_status(rpc, 7)
            .map(|r| r.pwr_avg_mw)
            .unwrap_or(0);
        (pst, c0, c7)
    } else {
        (0xffff, 0, 0)
    };

    *field!(io, budget) = saved_budget;
    unsafe {
        nv_rs_pmgr_power_log(gpu_id, load_st, poll_st, ch0_mw, ch7_mw);
    }
    load_st == 0 && poll_st == 0 && (ch7_mw >= 10_000 || ch0_mw >= 10_000)
}

#[cfg(not(nv_rs_edu_guest))]
#[allow(dead_code)]
#[inline(never)]
fn runtime_pmu_pmgr_poll(io: &mut PmuIo<'_, '_>) -> Option<u32> {
    let saved_budget = *field!(io, budget);
    *field!(io, budget) = None;
    let rpc = field!(io, pmgr_rpc_buf);
    pmu_pmgr::init_pwr_monitor_status_rpc(rpc, 0x0000_0083);
    let ok = {
        let transport = field!(io, transport);
        matches!(transport.execute(io, rpc), Ok(NvStatus::OK))
    };
    *field!(io, budget) = saved_budget;
    if !ok {
        return None;
    }
    let ch7 = pmu_pmgr::parse_pwr_channel_status(rpc, 7)
        .map(|r| r.pwr_avg_mw)
        .unwrap_or(0);
    if (10_000..=350_000).contains(&ch7) {
        return Some(ch7);
    }
    let ch0 = pmu_pmgr::parse_pwr_channel_status(rpc, 0)
        .map(|r| r.pwr_avg_mw)
        .unwrap_or(0);
    if (10_000..=350_000).contains(&ch0) {
        return Some(ch0);
    }
    None
}

/// Post commands 1-9 of the OEM INIT client list: the Perf and Pmgr group
/// surfaces in order. The entry writers are not ported yet, so the groups
/// carry the empty object mask; the post exists to establish the ordering
/// before OBJVOLT. `0x56` is the OEM's skip status.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn runtime_pmu_init_groups(
    io: &mut PmuIo<'_, '_>,
    transport: &mut pmu_fbq::Transport,
) -> u32 {
    let gpu_id = unsafe { nv_rs_pci_gpu_id(io.registers.pci_token()) };
    for (index, group) in pmu_init_groups::PERF_PMGR_SEQUENCE.iter().enumerate() {
        let header_len = {
            let buf = field!(io, init_hdr_buf);
            pmu_init_groups::write_header(group, buf)
        };
        let header = field!(io, init_hdr_buf).as_ptr();
        let written = io.surface_at(group.surface, header_len).and_then(|at| {
            io.bar2_bytes(at, header_len, |byte| unsafe { *header.add(byte) })
        });
        if written.is_err() {
            unsafe {
                nv_rs_cmd_step_log(
                    gpu_id,
                    u32::from(group.unit),
                    0,
                    index as u32,
                    0xffff,
                );
            }
            return 1;
        }
        let mut rpc = pmu_init_groups::build_set_rpc(group);
        let status = match transport.execute_with_scratch_data(
            io,
            pmu_fbq::Queue::Low,
            &mut rpc,
            None,
            0,
        ) {
            Ok(status) => status.0,
            Err(status) => 0x80 | (status.0 & 0x7f),
        };
        if status != 0 && status != 0x56 {
            unsafe {
                nv_rs_cmd_step_log(
                    gpu_id,
                    u32::from(group.unit),
                    0,
                    index as u32,
                    status,
                );
            }
            return 1;
        }
    }
    0
}

/// Read this card's class-5 V/F curve and pick the first NAFLL point whose
/// frequency reaches `target_mhz` (stock's rule: the lowest voltage that
/// covers the target). The curve at `0xb8c50` is per-part PMU data; the four
/// fixed domains (type 2) are skipped. Bytes come from the mapped
/// super-surface, one `0xa0` entry at a time (no 21 KiB frame).
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn runtime_pmu_curve_pick(
    io: &mut PmuIo<'_, '_>,
    target_mhz: u32,
) -> Option<(u16, nv_rs_core::gpu::pmu_volt_path::CurvePoint)> {
    use nv_rs_core::gpu::pmu_volt_path as path;
    // `array::from_fn` keeps the fill opaque so the module carries no memset.
    let mut header: [u8; path::CLASS5_HEADER_BYTES] =
        core::array::from_fn(|_| core::hint::black_box(0u8));
    let header_at = io.surface_at(path::CLASS5_COPY_OFFSET, header.len()).ok()?;
    io.bar2_read_bytes(header_at, &mut header).ok()?;
    if header[2] != 5 {
        return None;
    }
    let count = usize::from(u16::from_le_bytes([header[4], header[5]]))
        .min(path::CLASS5_ENTRIES);
    let mut entry: [u8; path::CLASS5_ENTRY_BYTES] =
        core::array::from_fn(|_| core::hint::black_box(0u8));
    for index in 0..count {
        let offset = path::CLASS5_COPY_OFFSET
            + path::CLASS5_HEADER_BYTES as u32
            + (index as u32) * path::CLASS5_ENTRY_BYTES as u32;
        let at = io.surface_at(offset, entry.len()).ok()?;
        io.bar2_read_bytes(at, &mut entry).ok()?;
        let point = match path::decode_curve_entry(&entry) {
            Some(point) => point,
            None => continue,
        };
        if point.kind != 2 && point.mhz >= target_mhz {
            return Some((index as u16, point));
        }
    }
    None
}

/// The rail for a VOLT run: an explicit `v100_p0_volt_uv` override, or the
/// stock class-5 pick for the requested P0 GPC clock. `0` keeps the path
/// closed, so an unreadable curve cannot raise voltage or clock.
#[cfg(not(nv_rs_edu_guest))]
fn auto_volt_target_uv(io: &mut PmuIo<'_, '_>, override_uv: u32) -> u32 {
    if override_uv != 0 {
        return pmu_volt::clamp_safe_volt_uv(override_uv);
    }
    if !unsafe { nv_rs_volt_auto() } {
        return 0;
    }
    let ndiv = effective_v100_p0_gpc_ndiv(io.registers.pci_token());
    if ndiv <= nv_rs_core::gpu::gv100_p0_boost::MIN_SAFE_GPC_NDIV {
        return 0;
    }
    let target_mhz = nv_rs_core::gpu::gv100_p0_boost::ndiv_to_khz(ndiv) / 1_000;
    let gpu_id = unsafe { nv_rs_pci_gpu_id(io.registers.pci_token()) };
    match runtime_pmu_curve_pick(io, target_mhz) {
        Some((index, point)) => {
            let uv = pmu_volt::clamp_safe_volt_uv(point.uv);
            unsafe {
                nv_rs_cmd_step_log(
                    gpu_id,
                    u32::from(pmu_volt::UNIT_VOLT),
                    0,
                    0x60,
                    (u32::from(index) << 16) | point.mhz,
                );
                nv_rs_cmd_step_log(gpu_id, u32::from(pmu_volt::UNIT_VOLT), 0, 0x61, uv);
            }
            uv
        }
        None => {
            // 0x62: auto requested, curve unreadable or no point covers it.
            unsafe { nv_rs_cmd_step_log(gpu_id, u32::from(pmu_volt::UNIT_VOLT), 0, 0x62, target_mhz) };
            0
        }
    }
}

/// Diagnostic-only: issue `VOLT_RAIL_GET_VOLTAGE` (`_nv060955rm`, unit
/// `0x0e`, func 4) with no group surface. Logs the status at step `0x40`
/// and the parsed microvolts at step `0x41` when the PMU replies.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn runtime_pmu_volt_probe(io: &mut PmuIo<'_, '_>, transport: &mut pmu_fbq::Transport) {
    let gpu_id = unsafe { nv_rs_pci_gpu_id(io.registers.pci_token()) };
    let mut rpc = pmu_volt::build_volt_rail_get_voltage_rpc(0);
    let status = match transport.execute(io, &mut rpc) {
        Ok(st) => st.0,
        Err(st) => 0x80 | (st.0 & 0x7f),
    };
    unsafe {
        nv_rs_cmd_step_log(
            gpu_id,
            u32::from(pmu_volt::UNIT_VOLT),
            u32::from(pmu_volt::FUNC_VOLT_RAIL_GET_VOLTAGE),
            0x40,
            status,
        );
    }
    if status == 0 {
        let uv = pmu_volt::parse_volt_rail_get_voltage_reply(&rpc);
        unsafe {
            nv_rs_cmd_step_log(
                gpu_id,
                u32::from(pmu_volt::UNIT_VOLT),
                u32::from(pmu_volt::FUNC_VOLT_RAIL_GET_VOLTAGE),
                0x41,
                uv,
            );
        }
    }
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn runtime_pmu_volt_init_and_scale(
    io: &mut PmuIo<'_, '_>,
    transport: &mut pmu_fbq::Transport,
    target_uv: u32,
    apply_set: bool,
) -> (bool, u32, bool) {
    let gpu_id = unsafe { nv_rs_pci_gpu_id(io.registers.pci_token()) };
    let pwm_before = io.registers.read32(0x0002_0344).unwrap_or(0);
    let target_uv = pmu_volt::clamp_safe_volt_uv(target_uv);
    let noop = unsafe { nv_rs_v100_volt_noop() };
    if target_uv < pmu_volt::BOOT_VOLT_UV
        || (target_uv == pmu_volt::BOOT_VOLT_UV && !noop)
    {
        return (false, pmu_volt::BOOT_VOLT_UV, false);
    }
    // The OEM only posts these groups inside the INIT client loop, after the
    // OBJVOLT object exists (five constructors, +0x152). Posting them from the
    // post-FECS path halts the PMU at PC 0x560/EXCI 0x11, and a halted PMU
    // cannot run the ACR unload (414300ff dead0007). The INIT hook is the
    // supported placement; these fallback callers stay behind volt_groups.
    if !unsafe { nv_rs_volt_groups() } {
        unsafe { nv_rs_volt_skip_log(gpu_id, target_uv) };
        return (false, pmu_volt::BOOT_VOLT_UV, false);
    }

    // `+0x152`: the five `_nv017931rm` registrations must fit the mapped
    // super surface. `_nv017933rm` resolves `surface_base + group+4` without
    // a bounds check, so an unmapped copy-out region would let the PMU read
    // or write outside the allocation.
    let surface_bytes = u32::try_from(io.parts.fixed.surface_bytes).unwrap_or(u32::MAX);
    if !pmu_objvolt::regions_within(surface_bytes) {
        unsafe {
            nv_rs_cmd_step_log(
                gpu_id,
                u32::from(pmu_volt::UNIT_VOLT),
                0,
                0x20,
                0x40,
            );
        }
        return (false, pmu_volt::BOOT_VOLT_UV, false);
    }

    let saved_budget = *field!(io, budget);
    *field!(io, budget) = None;

    // Diagnostic for the R1 VOLT path: the group RPCs need a 3-4 block
    // contiguous run in the PMU command memory. `load=0xd6d6d6d6` is
    // 0x80|0x56 from `execute_with_scratch` before posting, so record the
    // pool state before the first allocation.
    let mem = {
        transport.command_memory_state()
    };
    match mem {
        Some((blocks, largest_free)) => unsafe {
            nv_rs_cmdmem_log(gpu_id, 1, blocks as u32, largest_free);
        },
        None => unsafe {
            nv_rs_cmdmem_log(gpu_id, 0, 0, 0);
        },
    }

    // 1) Upload VOLT_DEVICE[0] (PWM VID0), VOLT_RAIL[0] (LOGIC), and VOLT_POLICY[0] (SINGLE_RAIL)
    //    BOARDOBJGRP headers + entry[0] structs to their exact 580.178.04 GV100 super-surface
    //    offsets (`_nv060941rm`, `_nv060968rm`, `_nv060945rm`) and issue `VOLT_LOAD` (`_nv060702rm`).
    let raw_period = io.registers.read32(0x0002_0340).unwrap_or(0xa0) & 0x0fff;
    let raw_period = if raw_period == 0 { 0xa0 } else { raw_period };
    let boot_duty = pwm_before & 0x0fff;
    let hw_boot_uv = pmu_volt::vid_duty_to_uv(boot_duty, raw_period);

    let mut dev_hdr = [0u8; pmu_volt::VOLT_DEVICE_HDR_BYTES];
    pmu_volt::write_volt_device_grp_hdr(&mut dev_hdr, 0x01);
    let mut dev_ent = [0u8; pmu_volt::VOLT_DEVICE_ENTRY_BYTES];
    let volt_config = pmu_volt::VbiosVoltConfig::gv100_v100_pcie();
    pmu_volt::write_volt_device_pwm_entry(&mut dev_ent, &volt_config);
    let dev_written = io
        .surface_at(pmu_volt::SS_OFF_VOLT_DEVICE_SET, dev_hdr.len())
        .and_then(|at| io.bar2_bytes(at, dev_hdr.len(), |i| black_box(dev_hdr[i])))
        .is_ok();
    if !dev_written {
        unsafe {
            nv_rs_cmd_step_log(gpu_id, u32::from(pmu_volt::UNIT_VOLT), 0, 0x21, 0x40);
        }
        *field!(io, budget) = saved_budget;
        return (false, pmu_volt::BOOT_VOLT_UV, false);
    }
    let dev_written = io
        .surface_at(
            pmu_volt::SS_OFF_VOLT_DEVICE_SET + pmu_volt::VOLT_DEVICE_HDR_BYTES as u32,
            dev_ent.len(),
        )
        .and_then(|at| io.bar2_bytes(at, dev_ent.len(), |i| black_box(dev_ent[i])))
        .is_ok();
    if !dev_written {
        unsafe {
            nv_rs_cmd_step_log(gpu_id, u32::from(pmu_volt::UNIT_VOLT), 0, 0x22, 0x40);
        }
        *field!(io, budget) = saved_budget;
        return (false, pmu_volt::BOOT_VOLT_UV, false);
    }
    let mut dev_rpc = pmu_volt::build_volt_boardobjgrp_set_rpc(pmu_volt::CLASS_VOLT_DEVICE);
    let dev_st = match {
        transport.execute_with_scratch_data(
            io,
            pmu_fbq::Queue::Low,
            &mut dev_rpc,
            Some(&dev_ent),
            pmu_volt::VOLT_DEVICE_ENTRY_BYTES,
        )
    } {
        Ok(st) => st.0 & 0x7f,
        Err(st) => 0x80 | (st.0 & 0x7f),
    };

    let mut rail_hdr = [0u8; pmu_volt::VOLT_RAIL_HDR_BYTES];
    pmu_volt::write_volt_rail_grp_hdr(&mut rail_hdr, 0x01, 0x01);
    let mut rail_ent = [0u8; pmu_volt::VOLT_RAIL_ENTRY_BYTES];
    pmu_volt::write_volt_rail_logic_entry(&mut rail_ent, hw_boot_uv);
    let rail_written = io
        .surface_at(pmu_volt::SS_OFF_VOLT_RAIL_SET, rail_hdr.len())
        .and_then(|at| io.bar2_bytes(at, rail_hdr.len(), |i| black_box(rail_hdr[i])))
        .is_ok();
    if !rail_written {
        unsafe {
            nv_rs_cmd_step_log(gpu_id, u32::from(pmu_volt::UNIT_VOLT), 0, 0x23, 0x40);
        }
        *field!(io, budget) = saved_budget;
        return (false, pmu_volt::BOOT_VOLT_UV, false);
    }
    let rail_written = io
        .surface_at(
            pmu_volt::SS_OFF_VOLT_RAIL_SET + pmu_volt::VOLT_RAIL_HDR_BYTES as u32,
            rail_ent.len(),
        )
        .and_then(|at| io.bar2_bytes(at, rail_ent.len(), |i| black_box(rail_ent[i])))
        .is_ok();
    if !rail_written {
        unsafe {
            nv_rs_cmd_step_log(gpu_id, u32::from(pmu_volt::UNIT_VOLT), 0, 0x24, 0x40);
        }
        *field!(io, budget) = saved_budget;
        return (false, pmu_volt::BOOT_VOLT_UV, false);
    }
    let mut rail_rpc = pmu_volt::build_volt_boardobjgrp_set_rpc(pmu_volt::CLASS_VOLT_RAIL);
    let rail_st = match {
        transport.execute_with_scratch_data(
            io,
            pmu_fbq::Queue::Low,
            &mut rail_rpc,
            Some(&rail_ent),
            pmu_volt::VOLT_RAIL_ENTRY_BYTES,
        )
    } {
        Ok(st) => st.0 & 0x7f,
        Err(st) => 0x80 | (st.0 & 0x7f),
    };

    let mut pol_hdr = [0u8; pmu_volt::VOLT_POLICY_HDR_BYTES];
    pmu_volt::write_volt_policy_grp_hdr(&mut pol_hdr, 0x01, 0x00);
    let mut pol_ent = [0u8; pmu_volt::VOLT_POLICY_ENTRY_BYTES];
    pmu_volt::write_volt_policy_single_rail_entry(&mut pol_ent, 0x00);
    let pol_written = io
        .surface_at(pmu_volt::SS_OFF_VOLT_POLICY_SET, pol_hdr.len())
        .and_then(|at| io.bar2_bytes(at, pol_hdr.len(), |i| black_box(pol_hdr[i])))
        .is_ok();
    if !pol_written {
        unsafe {
            nv_rs_cmd_step_log(gpu_id, u32::from(pmu_volt::UNIT_VOLT), 0, 0x25, 0x40);
        }
        *field!(io, budget) = saved_budget;
        return (false, pmu_volt::BOOT_VOLT_UV, false);
    }
    let pol_written = io
        .surface_at(
            pmu_volt::SS_OFF_VOLT_POLICY_SET + pmu_volt::VOLT_POLICY_HDR_BYTES as u32,
            pol_ent.len(),
        )
        .and_then(|at| io.bar2_bytes(at, pol_ent.len(), |i| black_box(pol_ent[i])))
        .is_ok();
    if !pol_written {
        unsafe {
            nv_rs_cmd_step_log(gpu_id, u32::from(pmu_volt::UNIT_VOLT), 0, 0x26, 0x40);
        }
        *field!(io, budget) = saved_budget;
        return (false, pmu_volt::BOOT_VOLT_UV, false);
    }
    let mut pol_rpc = pmu_volt::build_volt_boardobjgrp_set_rpc(pmu_volt::CLASS_VOLT_POLICY);
    let pol_st = match {
        transport.execute_with_scratch_data(
            io,
            pmu_fbq::Queue::Low,
            &mut pol_rpc,
            Some(&pol_ent),
            pmu_volt::VOLT_POLICY_ENTRY_BYTES,
        )
    } {
        Ok(st) => st.0 & 0x7f,
        Err(st) => 0x80 | (st.0 & 0x7f),
    };

    let mut load_rpc = pmu_volt::build_volt_load_rpc();
    let load_st = match {
        transport.execute(io, &mut load_rpc)
    } {
        Ok(st) => st.0 & 0x7f,
        Err(st) => 0x80 | (st.0 & 0x7f),
    };
    let diag_load_st = if dev_st != 0 || rail_st != 0 || pol_st != 0 {
        (dev_st & 0xff)
            | ((rail_st & 0xff) << 8)
            | ((pol_st & 0xff) << 16)
            | ((load_st & 0xff) << 24)
    } else {
        load_st
    };

    // 2) Query current boot rail 0 (LOGIC) voltage (`_nv060955rm`, unit=0x0e, func=4).
    let mut get_rpc = pmu_volt::build_volt_rail_get_voltage_rpc(0);
    let get_st = match {
        transport.execute(io, &mut get_rpc)
    } {
        Ok(st) => st.0,
        Err(st) => 0x80 | (st.0 & 0x7f),
    };
    let boot_uv = if get_st == 0 {
        let uv = pmu_volt::parse_volt_rail_get_voltage_reply(&get_rpc);
        if (500_000..=1_200_000).contains(&uv) {
            uv
        } else {
            pmu_volt::BOOT_VOLT_UV
        }
    } else {
        pmu_volt::BOOT_VOLT_UV
    };

    // 3) Smoothly step LOGIC rail voltage toward `target_uv` in <= 25 mV increments
    //    via `VOLT_SET_VOLTAGE` (`_nv060974rm`, unit=0x0e, func=2).
    let mut cur_uv = boot_uv;
    let mut set_st = 0xffffu32;
    if load_st == 0 && apply_set {
        let mut steps = 0u32;
        while cur_uv != target_uv && steps < 16 {
            let next_uv = pmu_volt::next_volt_step_uv(cur_uv, target_uv);
            let rpc = field!(io, volt_rpc_buf);
            pmu_volt::init_volt_set_voltage_rpc(
                rpc,
                pmu_volt::VOLT_CLIENT_PERF_CORE_VF_SEQ,
                0,
                next_uv,
            );
            set_st = match {
                        transport.execute(io, rpc)
            } {
                Ok(st) => st.0,
                Err(st) => 0x80 | (st.0 & 0x7f),
            };
            if set_st != 0 {
                break;
            }
            cur_uv = next_uv;
            unsafe {
                nv_rs_os_busy_us(2_000);
            }
            steps += 1;
        }
    }

    *field!(io, budget) = saved_budget;
    let pwm_after = io.registers.read32(0x0002_0344).unwrap_or(0);
    unsafe {
        nv_rs_volt_scale_log(
            gpu_id,
            diag_load_st,
            get_st,
            set_st,
            boot_uv,
            target_uv,
            pwm_before,
            pwm_after,
            raw_period,
        );
    }
    let raised = load_st == 0 && set_st == 0 && (pwm_after & 0x0fff) > (pwm_before & 0x0fff);
    (
        raised,
        if raised { cur_uv } else { boot_uv },
        load_st == 0,
    )
}

/// Deferred `VOLT_SET_VOLTAGE` after SEC2/FECS. Stock sends the SET at
/// command #259, long after the INIT groups (VFIO trace, issue #136);
/// window15 sent it at #21 and took a PCIe AER. The groups and LOAD were
/// already posted by `runtime_pmu_volt_init_and_scale(..., apply_set = false)`.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn runtime_pmu_volt_set_only(
    io: &mut PmuIo<'_, '_>,
    transport: &mut pmu_fbq::Transport,
    target_uv: u32,
    start_uv: u32,
) -> (bool, u32) {
    use nv_rs_core::gpu::pmu_therm_clk;
    use nv_rs_core::gpu::pmu_volt_path::{build_step, ChangeStep};

    let gpu_id = unsafe { nv_rs_pci_gpu_id(io.registers.pci_token()) };
    let target_uv = pmu_volt::clamp_safe_volt_uv(target_uv);
    let test_vector = unsafe { nv_rs_v100_volt_test_vector() };
    let noop = unsafe { nv_rs_v100_volt_noop() };
    if target_uv < pmu_volt::BOOT_VOLT_UV
        || (target_uv == pmu_volt::BOOT_VOLT_UV && !noop)
        || !unsafe { nv_rs_volt_groups() }
    {
        return (false, start_uv);
    }

    // Boot-time vector from the fresh-INIT capture: the four 555,000 kHz
    // domains and the 718,750 uV rail pair. This is the no-op vector.
    const BOOT_CLK_0B: [pmu_therm_clk::Clk0bEntry; 4] = [
        pmu_therm_clk::Clk0bEntry {
            a: 1,
            b: 555_000,
            c: 0,
        },
        pmu_therm_clk::Clk0bEntry {
            a: 2,
            b: 555_000,
            c: 0,
        },
        pmu_therm_clk::Clk0bEntry {
            a: 4,
            b: 555_000,
            c: 0,
        },
        pmu_therm_clk::Clk0bEntry {
            a: 0x0010_0000,
            b: 555_000,
            c: 0,
        },
    ];
    // Live late-calibration vector from the 2026-12-04 BAR3 capture.
    const LIVE_CLK_0B: [pmu_therm_clk::Clk0bEntry; 4] = [
        pmu_therm_clk::Clk0bEntry {
            a: 1,
            b: 1_237_000,
            c: 0,
        },
        pmu_therm_clk::Clk0bEntry {
            a: 2,
            b: 1_125_000,
            c: 0,
        },
        pmu_therm_clk::Clk0bEntry {
            a: 4,
            b: 1_102_000,
            c: 0,
        },
        pmu_therm_clk::Clk0bEntry {
            a: 0x0010_0000,
            b: 1_065_000,
            c: 0,
        },
    ];
    let live_vector = unsafe { nv_rs_v100_volt_live_vector() };
    let (clk_entries, floor_uv): (&[pmu_therm_clk::Clk0bEntry], u32) = if live_vector {
        (&LIVE_CLK_0B, 693_750)
    } else if test_vector {
        (&BOOT_CLK_0B, 718_750)
    } else {
        (&[], start_uv)
    };
    if clk_entries.is_empty() {
        unsafe {
            nv_rs_cmd_step_log(gpu_id, u32::from(pmu_volt::UNIT_VOLT), 0, 0x63, target_uv);
        }
        return (false, start_uv);
    }

    let saved_budget = *field!(io, budget);
    *field!(io, budget) = None;
    let pwm_before = io.registers.read32(0x0002_0344).unwrap_or(0);
    let raw_period = io.registers.read32(0x0002_0340).unwrap_or(0xa0) & 0x0fff;
    let raw_period = if raw_period == 0 { 0xa0 } else { raw_period };
    let first_uv = pmu_volt::next_volt_step_uv(start_uv, target_uv);
    // floor_uv is selected with the captured vector above.
    let client = pmu_volt::VOLT_CLIENT_PERF_CORE_VF_SEQ;
    let mut step_status = [0xffffu32; 5];

    // Stock order for a raise: CLK 0x0a off, VOLT 5 sanity, CLK 0x0b, SET.
    let first_steps = [
        (ChangeStep::ClkOff, 0x60u32),
        (ChangeStep::VoltSanity, 0x50),
        (ChangeStep::ClkDomains, 0x61),
        (ChangeStep::VoltSet, 0x62),
    ];
    for (index, (step, code)) in first_steps.iter().enumerate() {
        let rpc = field!(io, volt_rpc_buf);
        let Some(len) = build_step(*step, client, first_uv, floor_uv, clk_entries, rpc) else {
            step_status[index] = 0xffff;
            break;
        };
        let st = match {
            transport.execute(io, &mut rpc[..len])
        } {
            Ok(st) => st.0,
            Err(st) => 0x80 | (st.0 & 0x7f),
        };
        step_status[index] = st;
        let (unit, func) = match step {
            ChangeStep::ClkOff | ChangeStep::ClkOn => {
                (pmu_therm_clk::UNIT_CLK, pmu_therm_clk::FUNC_CLK_0A)
            }
            ChangeStep::ClkDomains => {
                (pmu_therm_clk::UNIT_CLK, pmu_therm_clk::FUNC_CLK_0B)
            }
            ChangeStep::VoltSanity => {
                (pmu_volt::UNIT_VOLT, pmu_volt::FUNC_VOLT_SANITY_CHECK)
            }
            ChangeStep::VoltSet => (pmu_volt::UNIT_VOLT, pmu_volt::FUNC_VOLT_SET_VOLTAGE),
        };
        unsafe {
            nv_rs_cmd_step_log(gpu_id, u32::from(unit), u32::from(func), *code, st);
        }
        if st != 0 {
            break;
        }
    }

    let mut cur_uv = first_uv;
    let mut set_st = step_status[3];
    if set_st == 0 {
        let mut steps = 0u32;
        while cur_uv != target_uv && steps < 16 {
            let next_uv = pmu_volt::next_volt_step_uv(cur_uv, target_uv);
            let rpc = field!(io, volt_rpc_buf);
            let Some(len) = build_step(
                ChangeStep::VoltSet,
                client,
                next_uv,
                floor_uv,
                clk_entries,
                rpc,
            ) else {
                set_st = 0xffff;
                break;
            };
            let st = match {
                transport.execute(io, &mut rpc[..len])
            } {
                Ok(st) => st.0,
                Err(st) => 0x80 | (st.0 & 0x7f),
            };
            unsafe {
                nv_rs_cmd_step_log(
                    gpu_id,
                    u32::from(pmu_volt::UNIT_VOLT),
                    u32::from(pmu_volt::FUNC_VOLT_SET_VOLTAGE),
                    0x62,
                    st,
                );
            }
            if st != 0 {
                set_st = st;
                break;
            }
            cur_uv = next_uv;
            unsafe {
                nv_rs_os_busy_us(2_000);
            }
            steps += 1;
        }
    }

    // Always turn the CLK controller back on after CLK 0x0a off, even if an
    // earlier step failed.
    let rpc = field!(io, volt_rpc_buf);
    let clk_on_st =
        match build_step(ChangeStep::ClkOn, client, first_uv, floor_uv, clk_entries, rpc) {
            Some(len) => match {
                transport.execute(io, &mut rpc[..len])
            } {
                Ok(st) => st.0,
                Err(st) => 0x80 | (st.0 & 0x7f),
            },
            None => 0xffff,
        };
    step_status[4] = clk_on_st;
    unsafe {
        nv_rs_cmd_step_log(
            gpu_id,
            u32::from(pmu_therm_clk::UNIT_CLK),
            u32::from(pmu_therm_clk::FUNC_CLK_0A),
            0x64,
            clk_on_st,
        );
    }

    *field!(io, budget) = saved_budget;
    let pwm_after = io.registers.read32(0x0002_0344).unwrap_or(0);
    unsafe {
        nv_rs_volt_scale_log(
            gpu_id,
            0,
            0,
            set_st,
            start_uv,
            target_uv,
            pwm_before,
            pwm_after,
            raw_period,
        );
    }
    let all_ok = step_status.iter().all(|&st| st == 0) && set_st == 0;
    let raised = all_ok && (pwm_after & 0x0fff) > (pwm_before & 0x0fff);
    let live_uv = if step_status[3] == 0 { cur_uv } else { start_uv };
    (raised, live_uv)
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn runtime_pmu_volt_restore(io: &mut PmuIo<'_, '_>, mut cur_uv: u32) {
    let saved_budget = *field!(io, budget);
    *field!(io, budget) = None;
    let mut steps = 0u32;
    while cur_uv > pmu_volt::BOOT_VOLT_UV && steps < 16 {
        let next_uv = pmu_volt::next_volt_step_uv(cur_uv, pmu_volt::BOOT_VOLT_UV);
        let rpc = field!(io, volt_rpc_buf);
        pmu_volt::init_volt_set_voltage_rpc(
            rpc,
            pmu_volt::VOLT_CLIENT_PERF_CORE_VF_SEQ,
            0,
            next_uv,
        );
        let ok = {
            let transport = field!(io, transport);
            matches!(transport.execute(io, rpc), Ok(NvStatus::OK))
        };
        if !ok {
            break;
        }
        cur_uv = next_uv;
        unsafe {
            nv_rs_os_busy_us(1_000);
        }
        steps += 1;
    }
    *field!(io, budget) = saved_budget;
}

/// A checked BAR2 upload. Do not send an RPC after any partial write/readback.
#[inline(never)]
fn pmu_voltage_upload(io: &mut PmuIo<'_, '_>, offset: u32, bytes: &[u8]) -> Result<(), NvStatus> {
    let at = io.surface_at(offset, bytes.len())?;
    io.bar2_bytes(at, bytes.len(), |i| black_box(bytes[i]))?;
    let mut done = 0;
    while done < bytes.len() {
        let word = io.bar2_word(at + done as u32)?.to_le_bytes();
        let n = 4.min(bytes.len() - done);
        for i in 0..n {
            if black_box(word[i]) != bytes[done + i] {
                return Err(NvStatus::INVALID_ARGUMENT);
            }
        }
        done += n;
    }
    Ok(())
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn pmu_voltage_command(
    io: &mut PmuIo<'_, '_>,
    rpc: &mut [u8],
    scratch: usize,
    stage: u32,
) -> Result<(), NvStatus> {
    let res = field!(io, transport).execute_with_scratch(io, pmu_fbq::Queue::Low, rpc, scratch);
    io.parts.notes.note(
        0x564f_0100 + stage,
        match res {
            Ok(s) => s.0,
            Err(s) => 0x8000_0000 | s.0,
        },
    );
    match res {
        Ok(NvStatus::OK) => Ok(()),
        Ok(s) | Err(s) => Err(s),
    }
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn runtime_pmu_volt_query_logic_rail_raw(io: &mut PmuIo<'_, '_>) -> Result<u32, NvStatus> {
    let mut rpc = pmu_volt::build_volt_rail_get_voltage_rpc(pmu_volt::LOGIC_RAIL_INDEX);
    pmu_voltage_command(io, &mut rpc, 0, 0x20)?;
    let uv = pmu_volt::parse_volt_rail_get_voltage_reply(&rpc);
    io.parts.notes.note(NOTE_STOCK_VF + 0xe7, uv);
    Ok(uv)
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn runtime_pmu_volt_query_logic_rail(io: &mut PmuIo<'_, '_>) -> Result<u32, NvStatus> {
    let uv = runtime_pmu_volt_query_logic_rail_raw(io)?;
    if !pmu_volt::plausible_observed_logic_rail_uv(uv) {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    Ok(uv)
}

/// Notes of the stock-order V/F path (`gv100_pmu_stock`): +0x10.. a fuse
/// fingerprint word that differs, +0x21/+0x22 the
/// planned rail and GPC clock, +0x23/+0x24 the PWM-derived rail and the GPC
/// NAFLL divider read back after a change, +0xe0/+0xe1/+0xe2 the status of a
/// failed start, tick and of the return to the boot point.
const NOTE_STOCK_VF: u32 = 0x5356_0000;

/// One GPU's stock-order V/F state.
#[cfg(not(nv_rs_edu_guest))]
struct StockVf {
    initial_uv: u32,
    target_khz: u32,
    change: nv_rs_core::gpu::gv100_pmu_stock::Change,
    /// What `change` was planned for: a different request is followed at once.
    applied_khz: u32,
    applied_extra_uv: u32,
    settle: nv_rs_core::gpu::gv100_pmu_stock::Settle,
    ticks: u32,
    /// The runtime VFE enable has been sent. The INIT replay may skip PERF 2
    /// on a PCIe VBIOS that rejects it before the PMU reaches its runtime
    /// state; the tick retries it there, as the stock driver does.
    vfe_started: bool,
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn stock_vf_command(io: &mut PmuIo<'_, '_>, len: usize, stage: u32) -> Result<(), NvStatus> {
    let rpc = field!(io, power_req_buf);
    let Some(request) = rpc.get_mut(..len) else {
        return Err(NvStatus::INVALID_ARGUMENT);
    };
    pmu_voltage_command(io, request, 0, stage)
}

/// The same for the two reads of every tick: only a failure is noted.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn stock_vf_read(io: &mut PmuIo<'_, '_>, len: usize, stage: u32) -> Result<(), NvStatus> {
    let rpc = field!(io, power_req_buf);
    let Some(request) = rpc.get_mut(..len) else {
        return Err(NvStatus::INVALID_ARGUMENT);
    };
    let res = field!(io, transport).execute_with_scratch(io, pmu_fbq::Queue::Low, request, 0);
    match res {
        Ok(NvStatus::OK) => Ok(()),
        Ok(status) | Err(status) => {
            io.parts.notes.note(0x564f_0100 + stage, 0x8000_0000 | status.0);
            Err(status)
        }
    }
}

/// The GPC target of this card: the per-card or global NDIV request, bounded
/// by `v100_p0_gpc_max_ndiv` (at most 233, the top of the PMU's own curve).
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn stock_vf_target_khz(pci: *mut c_void) -> u32 {
    let max = unsafe { nv_rs_v100_p0_gpc_max_ndiv() }.clamp(74, 233) as u16;
    // Test-only runtime ladder knob: 0 uses the pinned v100_p0_gpc_ndiv. The
    // tick re-reads this every second, so a window can step 74 -> 120 -> 150
    // -> 170 -> 184 without reloading a module whose unload needs a cold boot.
    let test = unsafe { nv_rs_v100_vf_ndiv() };
    let ndiv = if test == 0 {
        effective_v100_p0_gpc_ndiv(pci).clamp(74, max)
    } else {
        (test.min(u32::from(max)) as u16).clamp(74, max)
    };
    nv_rs_core::gpu::gv100_p0_boost::ndiv_to_khz(ndiv)
}

/// Fingerprint, then the groups: every window is cleared before the seed's
/// regions go in, so the PMU reads exactly what the original left there.
#[inline(never)]
/// Log the PMU super-surface member descriptors (SSMD table).
///
/// The Turing layout puts the 32 descriptors at offset 0; on this Volta
/// control surface offset 0 held the fbq fields, so scan the first 256
/// 16-byte slots and log every 0x410-byte member plus its byte offset. The
/// first four raw slots are logged as well.
fn ssmd_log(
    io: &mut PmuIo<'_, '_>,
    member_base: u32,
    id_base: u32,
    count_note: u32,
) -> Result<(), NvStatus> {
    let mut members = 0u32;
    // Header at 0x214: data-buffer address (lo/hi), member mask, DMEM max.
    if let Ok(at) = io.surface_at(0x214, 16) {
        let mut hdr = core::mem::MaybeUninit::<[u8; 16]>::uninit();
        let bytes = hdr.as_mut_ptr() as *mut u8;
        let zero = black_box(0u8);
        for offset in 0..16 {
            unsafe { bytes.add(offset).write(black_box(zero)) };
        }
        let hdr = unsafe { hdr.assume_init_mut() };
        if io.bar2_read_bytes(at, hdr).is_ok() {
            for word in 0..4 {
                let value = u32::from_le_bytes([
                    hdr[word * 4],
                    hdr[word * 4 + 1],
                    hdr[word * 4 + 2],
                    hdr[word * 4 + 3],
                ]);
                io.parts
                    .notes
                    .note(NOTE_STOCK_VF + 0xd0 + word as u32, value);
            }
        }
    }
    // The OEM's own surface-address store at +0x10600 (two words) and the
    // boot words at +0x10610; compare with the stock 0x10310602.
    if let Ok(at) = io.surface_at(0x10600, 0x20) {
        let mut storage = core::mem::MaybeUninit::<[u8; 0x20]>::uninit();
        let bytes = storage.as_mut_ptr() as *mut u8;
        let zero = black_box(0u8);
        for offset in 0..0x20 {
            unsafe { bytes.add(offset).write(black_box(zero)) };
        }
        let words = unsafe { storage.assume_init_mut() };
        if io.bar2_read_bytes(at, words).is_ok() {
            for word in 0..8 {
                let value = u32::from_le_bytes([
                    words[word * 4],
                    words[word * 4 + 1],
                    words[word * 4 + 2],
                    words[word * 4 + 3],
                ]);
                io.parts
                    .notes
                    .note(NOTE_STOCK_VF + 0xd4 + word as u32, value);
            }
        }
    }
    // The PMU LS argument block at the end of DMEM: surface address and
    // params. Compare with the stock init before another SET.
    let hwcfg = io.reg_read(pmu_ls_start::HWCFG).unwrap_or(0);
    let bytes = pmu_ls_start::dmem_bytes(hwcfg);
    let offset = bytes.wrapping_sub(0x30);
    let boundary_read = io.reg_read(pmu_ls_start::DMEM_BOUNDARY);
    let boundary_raw = match boundary_read {
        Ok(value) => value,
        Err(status) => 0x8000_0000 | status.0,
    };
    let boundary = match boundary_read {
        Ok(value) => value << 8,
        Err(_) => 0,
    };
    io.parts.notes.note(NOTE_STOCK_VF + 0x12c, hwcfg);
    io.parts.notes.note(NOTE_STOCK_VF + 0x12d, bytes);
    io.parts.notes.note(NOTE_STOCK_VF + 0x12e, offset);
    io.parts.notes.note(NOTE_STOCK_VF + 0x12f, boundary_raw);
    let protected = offset.wrapping_add(0x30) > boundary;
    // W24: AUTO_READ (1 << 25), the stock trace's read mode. W23 opened the
    // port with AUTO_WRITE (1 << 24) and read the 0xbadd3e3a fill.
    for word in 0..12u32 {
        let address = offset.wrapping_add(word * 4);
        let control = pmu_ls_start::read_control(address, protected);
        if io.reg_write(pmu_ls_start::DMEMC, control).is_ok() {
            let value = io.reg_read(pmu_ls_start::DMEMD).unwrap_or(0);
            io.parts
                .notes
                .note(NOTE_STOCK_VF + 0x120 + word, value);
            if protected {
                let status = io.reg_read(pmu_ls_start::DMEMC).unwrap_or(0xffff_ffff);
                if word == 0 {
                    io.parts.notes.note(NOTE_STOCK_VF + 0x133, status);
                }
            }
        }
    }
    for index in 0..256usize {
        let at = io.surface_at(index as u32 * 16, 16)?;
        let mut storage = core::mem::MaybeUninit::<[u8; 16]>::uninit();
        let bytes = storage.as_mut_ptr() as *mut u8;
        let zero = black_box(0u8);
        for offset in 0..16 {
            unsafe { bytes.add(offset).write(black_box(zero)) };
        }
        let descriptor = unsafe { storage.assume_init_mut() };
        io.bar2_read_bytes(at, descriptor)?;
        let word = |at: usize| {
            u32::from_le_bytes([
                descriptor[at],
                descriptor[at + 1],
                descriptor[at + 2],
                descriptor[at + 3],
            ])
        };
        let id = word(0);
        let offset = word(4);
        let size = word(8);
        if index < 4 {
            io.parts.notes.note(NOTE_STOCK_VF + 0xb0 + index as u32 * 3, id);
            io.parts
                .notes
                .note(NOTE_STOCK_VF + 0xb1 + index as u32 * 3, offset);
            io.parts
                .notes
                .note(NOTE_STOCK_VF + 0xb2 + index as u32 * 3, size);
        }
        if index < 0x21 {
            io.parts
                .notes
                .note(NOTE_STOCK_VF + 0x200 + index as u32 * 3, id);
            io.parts
                .notes
                .note(NOTE_STOCK_VF + 0x201 + index as u32 * 3, offset);
            io.parts
                .notes
                .note(NOTE_STOCK_VF + 0x202 + index as u32 * 3, size);
        }
        if size == 0x410 || offset == 0x43a60 {
            if members < 8 {
                io.parts
                    .notes
                    .note(NOTE_STOCK_VF + member_base + members, offset);
                io.parts.notes.note(NOTE_STOCK_VF + id_base + members, id);
                io.parts
                    .notes
                    .note(NOTE_STOCK_VF + 0xc0 + members, index as u32 * 16);
            }
            members = members.wrapping_add(1);
        }
    }
    io.parts.notes.note(NOTE_STOCK_VF + count_note, members);
    Ok(())
}

fn stock_vf_prepare(
    io: &mut PmuIo<'_, '_>,
    seed: &nv_rs_core::gpu::gv100_pmu_stock::Seed<'_>,
) -> Result<(), NvStatus> {
    use nv_rs_core::gpu::gv100_pmu_stock as stock;
    let bad = NvStatus::INVALID_ARGUMENT;
    for index in 0..stock::FINGERPRINT_REGISTERS.len() {
        let (register, value) = seed.fingerprint(index).ok_or(bad)?;
        let live = io.registers.read32(register)?;
        if live != value {
            io.parts.notes.note(NOTE_STOCK_VF + 0x10 + index as u32, live);
            return Err(bad);
        }
    }
    for group in stock::GROUPS.iter() {
        let at = io.surface_at(group.surface, group.window as usize)?;
        io.bar2_bytes(at, group.window as usize, |_| black_box(0))?;
    }
    let at = io.surface_at(stock::VF_STATUS, stock::VF_STATUS_HEADER as usize)?;
    io.bar2_bytes(at, stock::VF_STATUS_HEADER as usize, |_| black_box(0))?;
    for index in 0..seed.regions() {
        let (offset, bytes) = seed.region(index).ok_or(bad)?;
        pmu_voltage_upload(io, offset, bytes)?;
    }
    // The unit-0x0c client group and its InfoROM block are raw boardobj
    // data, not V/F seed regions: `_nv059935rm` writes 0x410 bytes at the
    // literal surface 0x43a60, and the dense block at 0x3ba60 is the
    // InfoROM data inside the THERM window. Upload after the window clears.
    for group in stock::CLIENT_GROUPS.iter() {
        pmu_voltage_upload(io, group.surface, group.bytes)?;
    }
    // Early SSMD snapshot: the PMU may not have published the table this
    // early (W15 read zero members); `stock_vf_begin` takes the late one.
    let _ = ssmd_log(io, 0x30, 0x50, 0x2f);
    Ok(())
}

/// A raw stock INIT-client command. Flag byte 2 is the original's Perf-range
/// form; `execute_stock_raw` posts it unchanged.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn stock_vf_raw_command(
    io: &mut PmuIo<'_, '_>,
    high: bool,
    request_len: usize,
    scratch_len: usize,
    stage: u32,
) -> Result<(), NvStatus> {
    let rpc = field!(io, power_req_buf);
    let Some(all) = rpc.get_mut(..request_len + scratch_len) else {
        return Err(NvStatus::INVALID_ARGUMENT);
    };
    let (request, rest) = all.split_at_mut(request_len);
    let scratch = if scratch_len == 0 {
        None
    } else {
        Some(&rest[..scratch_len])
    };
    let queue = if high {
        pmu_fbq::Queue::High
    } else {
        pmu_fbq::Queue::Low
    };
    let res = field!(io, transport).execute_stock_raw_scratch(
        io,
        queue,
        request,
        scratch,
        scratch_len,
    );
    io.parts.notes.note(
        0x564f_0100 + stage,
        match res {
            Ok(s) => s.0,
            Err(s) => 0x8000_0000 | s.0,
        },
    );
    match res {
        Ok(NvStatus::OK) => Ok(()),
        Ok(s) | Err(s) => Err(s),
    }
}

/// The INIT client commands the closed driver interleaves between the Pmgr
/// groups and the Volt groups. Captured from a VFIO first open of the origin
/// on this card; the unit-0x06 function-1 command is omitted because the
/// origin also gets 0x56 from it. These are the commands nvdriver's replay
/// was missing when PERF 2 answered 0x56 at runtime.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn stock_vf_interleaved(io: &mut PmuIo<'_, '_>) -> Result<(), NvStatus> {
    use nv_rs_core::gpu::gv100_pmu_stock as stock;
    for (index, raw) in stock::INTERLEAVED.iter().enumerate() {
        let total = raw.request.len() + raw.scratch.len();
        let rpc = field!(io, power_req_buf);
        let Some(request) = rpc.get_mut(..total) else {
            return Err(NvStatus::INVALID_ARGUMENT);
        };
        let mut i = 0usize;
        while i < raw.request.len() {
            request[i] = black_box(raw.request[i]);
            i += 1;
        }
        let mut j = 0usize;
        while j < raw.scratch.len() {
            request[raw.request.len() + j] = black_box(raw.scratch[j]);
            j += 1;
        }
        if let Err(status) = stock_vf_raw_command(
            io,
            raw.high,
            raw.request.len(),
            raw.scratch.len(),
            0x300 + index as u32,
        ) {
            if !unsafe { nv_rs_v100_init_tolerant() } {
                return Err(status);
            }
        }
    }
    Ok(())
}

/// The class-0x19 PERF load the origin posts between PERF 2 and the equations.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn stock_vf_perf_class19(io: &mut PmuIo<'_, '_>) -> Result<(), NvStatus> {
    use nv_rs_core::gpu::gv100_pmu_stock as stock;
    let len = stock::PERF_CLASS19.len();
    let rpc = field!(io, power_req_buf);
    let Some(request) = rpc.get_mut(..len) else {
        return Err(NvStatus::INVALID_ARGUMENT);
    };
    let mut i = 0usize;
    while i < len {
        request[i] = black_box(stock::PERF_CLASS19[i]);
        i += 1;
    }
    stock_vf_raw_command(io, false, len, 0, 0x340)
}

/// The original's start sequence up to the PERF load.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn stock_vf_start(io: &mut PmuIo<'_, '_>) -> Result<(), NvStatus> {
    use nv_rs_core::gpu::gv100_pmu_stock as stock;
    let mut interleaved = false;
    for (index, &step) in stock::START.iter().enumerate().take(stock::START.len() - 2) {
        // Commands 10-16 of the origin's INIT client loop sit between the
        // Pmgr groups and the first Volt group. Without them the PMU accepts
        // the group posts but PERF 2 later answers 0x56.
        if index == 9 && !interleaved {
            stock_vf_interleaved(io)?;
            interleaved = true;
        }
        // PERF function 2 is the stock's VFE enable. The stock first-open
        // sends it before the class-0x19 load (trace posts 37/38: fn 02
        // status 0, then fn 00 class 0x19), so replay that order. With
        // v100_pmu_vfe_enable=0 this window keeps the skip so a no-op run
        // can still read the limits.
        if matches!(step, stock::Step::Function(stock::UNIT_PERF, 0x02, ..))
            && !unsafe { nv_rs_v100_pmu_vfe_enable() }
        {
            io.parts.notes.note(NOTE_STOCK_VF + 0xe6, 0x200 + index as u32);
            stock_vf_perf_class19(io)?;
            continue;
        }
        let len = stock::step_request(step, field!(io, power_req_buf))
            .ok_or(NvStatus::INVALID_ARGUMENT)?;
        match stock_vf_command(io, len, 0x200 + index as u32) {
            Ok(()) => {}
            // PERF function 2 is the VFE enable/disable (`_nv050799rm` in the
            // original, payload byte 0x10 = enable). Before the interleaved
            // block was replayed the PMU answered NOT_SUPPORTED here; the
            // origin logs that without rolling anything back, and the V/F
            // reads and change that follow do not depend on it. Everything
            // else stays fatal: PERF 0x0d must reach the PMU or the 0x0e
            // handler exits.
            Err(status)
                if status == NvStatus::NOT_SUPPORTED
                    && matches!(step, stock::Step::Function(stock::UNIT_PERF, 0x02, ..)) =>
            {
                io.parts
                    .notes
                    .note(NOTE_STOCK_VF + 0xe5, 0x200 + index as u32);
            }
            Err(status) => {
                if unsafe { nv_rs_v100_init_tolerant() } {
                    io.parts
                        .notes
                        .note(NOTE_STOCK_VF + 0x111, 0x200 + index as u32);
                } else {
                    return Err(status);
                }
            }
        }
        if matches!(step, stock::Step::Function(stock::UNIT_PERF, 0x02, ..)) {
            // The stock sends the class-0x19 Perf Load after PERF 2
            // (trace post 38, immediately after post 37 fn 02).
            stock_vf_perf_class19(io)?;
        }
    }
    Ok(())
}

/// The stock's runtime VFE re-init: the whole start sequence, then PERF 2
/// enable and the monitored equations. The INIT replay may skip PERF 2 on a
/// PCIe VBIOS that answers NOT_SUPPORTED there; at runtime the same request
/// succeeds (GPU0 oracle, 2026-12-05) and the class-5 curve becomes valid.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn stock_vf_runtime_start(io: &mut PmuIo<'_, '_>) -> Result<(), NvStatus> {
    use nv_rs_core::gpu::gv100_pmu_stock as stock;
    // The stock runtime VFE re-init replays the whole start sequence, not the
    // subset named in the first trace summary: all 22 group posts (including
    // Perf 0x1c/0x1b and Pmgr 0x2a), VOLT 3, THERM 6/3 and 0x0a/4, CLK 0x0a
    // twice, then PERF 2 and PERF 0x0d (GPU0 oracle, 2026-12-05, t=0.96-1.01 s;
    // every status 0). The subset left the PMU without that client state, and
    // PERF 2 answered 0x56.
    //
    // GV100 VFE init also posts PERF 0x0b (VFE_INVALIDATE) before the VFE
    // enable: nvgpu's gv100_perf_pmu_vfe_load uses
    // NV_PMU_RPC_ID_PERF_VFE_INVALIDATE (0x0b), and the OEM builder
    // _nv015015rm posts a 0x10-byte request with unit 0x13, function 0x0b and
    // a zero payload. Without it the VFE engine has no invalidated/rebuilt
    // equation state and PERF 2 returns 0x56.
    // W6 showed the first runtime group (Perf 0x1c) rejected with 0x56 before
    // the pre-PERF-2 invalidate was reached, so post VFE_INVALIDATE first: it
    // clears the cached VFE state that the group re-post is validating against.
    if unsafe { nv_rs_v100_vfe_invalidate() } {
        let step = stock::Step::Function(stock::UNIT_PERF, 0x0b, 0x10, &[]);
        let len = stock::step_request_runtime(step, field!(io, power_req_buf))
            .ok_or(NvStatus::INVALID_ARGUMENT)?;
        stock_vf_command(io, len, 0x3f0)?;
    }
    for (index, &step) in stock::START.iter().enumerate().take(stock::START.len() - 2) {
        let len = stock::step_request_runtime(step, field!(io, power_req_buf))
            .ok_or(NvStatus::INVALID_ARGUMENT)?;
        stock_vf_command(io, len, 0x300 + index as u32)?;
    }
    Ok(())
}

/// The OEM INIT-client half of the stock path: parse the seed, clear the 22
/// windows, upload it, and send the start sequence before SEC2/FECS.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn stock_vf_init_start(io: &mut PmuIo<'_, '_>, seed: &[u8]) -> Result<(), NvStatus> {
    let seed = nv_rs_core::gpu::gv100_pmu_stock::Seed::parse(seed)
        .map_err(|_| NvStatus::INVALID_ARGUMENT)?;
    stock_vf_prepare(io, &seed)?;
    if unsafe { nv_rs_v100_ssmd_probe() } {
        return Ok(());
    }
    stock_vf_start(io)
}

/// Read the PMU's limits and its evaluated V/F curve and choose the point for
/// `target_khz`. The first curve entry is invalidated first, so a curve the
/// PMU did not rewrite cannot be taken for a fresh one.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn stock_vf_plan(
    io: &mut PmuIo<'_, '_>,
    target_khz: u32,
    extra_uv: u32,
) -> Result<nv_rs_core::gpu::gv100_pmu_stock::Change, NvStatus> {
    use nv_rs_core::gpu::gv100_pmu_stock as stock;
    let bad = NvStatus::INVALID_ARGUMENT;
    let last = stock::START.len() - 1;
    let len = stock::step_request(stock::START[last - 1], field!(io, power_req_buf)).ok_or(bad)?;
    stock_vf_read(io, len, 0x2f0)?;
    let limits = stock::parse_limits(&field!(io, power_req_buf)[..len]).ok_or(bad)?;
    io.parts.notes.note(NOTE_STOCK_VF + 0xe9, limits.ceiling_uv);
    io.parts.notes.note(NOTE_STOCK_VF + 0xed, limits.minimum_uv);
    let span = stock::VF_STATUS_HEADER + stock::VF_POINTS * stock::VF_STATUS_STRIDE;
    let base = io.surface_at(stock::VF_STATUS, span as usize)? + stock::VF_STATUS_HEADER;
    io.bar2_store(base + 0x10, 0)?;
    let len = stock::step_request(stock::START[last], field!(io, power_req_buf)).ok_or(bad)?;
    stock_vf_read(io, len, 0x2f1)?;
    let mut select = stock::VfSelect::new(target_khz, limits.ceiling_uv);
    let mut entry = [0u8; stock::VF_ENTRY_BYTES];
    for index in 0..stock::VF_POINTS {
        io.bar2_read_bytes(base + index * stock::VF_STATUS_STRIDE, &mut entry)?;
        select.feed(index, &entry);
    }
    let mut change = select.finish().map_err(|_| bad)?;
    io.parts.notes.note(NOTE_STOCK_VF + 0xea, change.voltage_uv);
    io.parts.notes.note(NOTE_STOCK_VF + 0xeb, change.clocks_khz[0]);
    // Optional headroom above the curve point, in grid steps, kept two steps
    // under the PMU's ceiling so its frequency controller can still add its own.
    let extra = extra_uv.min(100_000) / stock::GRID_STEP_UV * stock::GRID_STEP_UV;
    let top = limits.ceiling_uv.saturating_sub(2 * stock::GRID_STEP_UV);
    change.voltage_uv = (change.voltage_uv + extra).min(top.max(change.voltage_uv));
    Ok(change)
}

/// One operating-point change in the original's order. `lowering` is a lower
/// GPC clock: the original then sets the rail before the clocks, otherwise
/// the clocks before the rail.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn stock_vf_change(
    io: &mut PmuIo<'_, '_>,
    change: &nv_rs_core::gpu::gv100_pmu_stock::Change,
    lowering: bool,
) -> Result<(), NvStatus> {
    use nv_rs_core::gpu::gv100_pmu_stock as stock;
    let bad = NvStatus::INVALID_ARGUMENT;
    io.parts.notes.note(NOTE_STOCK_VF + 0x21, change.voltage_uv);
    io.parts.notes.note(NOTE_STOCK_VF + 0x22, change.clocks_khz[0]);
    let len = stock::controller_request(field!(io, power_req_buf), false).ok_or(bad)?;
    stock_vf_command(io, len, 0x2e0)?;
    let len =
        stock::rail_request(field!(io, power_req_buf), false, change.voltage_uv, change.floor_uv)
            .ok_or(bad)?;
    stock_vf_command(io, len, 0x2e1)?;
    for inject in if lowering { [false, true] } else { [true, false] } {
        if inject {
            let len = stock::inject_request(field!(io, power_req_buf), change).ok_or(bad)?;
            stock_vf_command(io, len, 0x2e2)?;
        } else {
            let len = stock::rail_request(
                field!(io, power_req_buf),
                true,
                change.voltage_uv,
                change.floor_uv,
            )
            .ok_or(bad)?;
            stock_vf_command(io, len, 0x2e3)?;
        }
    }
    let len = stock::controller_request(field!(io, power_req_buf), true).ok_or(bad)?;
    stock_vf_command(io, len, 0x2e4)?;
    // The original then posts PERF function 0xa (`stock::notify_request`) in
    // its callback form (request flags 3). The transport does not reproduce
    // that form and refuses it before anything is sent; rail and clocks are
    // already in place at this point (observed on silicon), so it is left out.
    // What the board shows afterwards: the rail from the PWM duty and the GPC
    // NAFLL divider the PMU programmed (DEBUG2 bits 16:8).
    unsafe {
        nv_rs_os_busy_us(2_000);
    }
    let period = io.registers.read32(0x0002_0340)?;
    let duty = io.registers.read32(0x0002_0344)?;
    let rail = stock::duty_uv(period, duty & 0x0fff).unwrap_or(0);
    let ndiv = (io.registers.read32(0x0013_2a50)? >> 8) & 0x1ff;
    io.parts.notes.note(NOTE_STOCK_VF + 0x23, rail);
    io.parts.notes.note(NOTE_STOCK_VF + 0x24, ndiv);
    // The PMU's frequency controller may trim the rail a few grid steps
    // either way around the request; anything else means the change did not
    // take.
    if duty & 0x8000_0000 != 0 || !stock::rail_follows(change.voltage_uv, rail) {
        return Err(NvStatus(0xffff));
    }
    Ok(())
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn stock_vf_begin(
    io: &mut PmuIo<'_, '_>,
    seed: Option<&[u8]>,
    target_khz: u32,
) -> Result<StockVf, NvStatus> {
    use nv_rs_core::gpu::gv100_pmu_stock as stock;
    let bad = NvStatus::INVALID_ARGUMENT;
    let period = io.registers.read32(0x0002_0340)?;
    let duty = io.registers.read32(0x0002_0344)?;
    if duty & 0x8000_0000 != 0 {
        return Err(bad);
    }
    let initial_uv = stock::duty_uv(period, duty & 0x0fff).ok_or(bad)?;
    // Diagnostic: the PWM-derived boot rail and the raw period/duty.
    io.parts.notes.note(NOTE_STOCK_VF + 0xe8, initial_uv);
    io.parts
        .notes
        .note(NOTE_STOCK_VF + 0xec, (period << 16) | (duty & 0xffff));
    // `Some` is the post-FECS fallback (a card whose INIT hook did not run);
    // `None` means `stock_vf_init_start` already replayed the seed and the
    // start sequence in the INIT client loop.
    if let Some(seed) = seed {
        let seed = stock::Seed::parse(seed).map_err(|_| bad)?;
        stock_vf_prepare(io, &seed)?;
        stock_vf_start(io)?;
    }
    // W27 diagnostic: read the late SSMD table before the VOLT get. The get
    // can answer 0x56 and abort, but the table (and its descriptors) is the
    // evidence for the next step. The probe branch below already logs it.
    if !unsafe { nv_rs_v100_ssmd_probe() } {
        let _ = ssmd_log(io, 0x90, 0x100, 0x8f);
    }
    // The probe must return before the VOLT get below: with the groups not
    // started that get fails 0x56 and would abort the probe before the
    // late SSMD read.
    let extra_uv = unsafe { nv_rs_v100_p0_rail_extra_uv() };
    if unsafe { nv_rs_v100_ssmd_probe() } {
        // W16 probe: the PMU table is published by the time the post-FECS
        // pass runs. Log it and return the boot point so no limits/class-5
        // command is sent and the unload stays clean.
        let _ = ssmd_log(io, 0x90, 0x100, 0x8f);
        let boot = nv_rs_core::gpu::gv100_pmu_stock::Change {
            voltage_uv: initial_uv,
            floor_uv: initial_uv,
            clocks_khz: [target_khz; 4],
        };
        return Ok(StockVf {
            initial_uv,
            target_khz,
            change: boot,
            applied_khz: target_khz,
            applied_extra_uv: extra_uv,
            settle: nv_rs_core::gpu::gv100_pmu_stock::Settle::new(),
            ticks: 0,
            vfe_started: false,
        });
    }
    // The original's get-voltage handler returns the raw reply word. On this
    // PCIe VBIOS at the INIT point it is a code (0xc0), not uV, while the
    // PWM-derived rail is 718750; the SXM2 fork's equality check cannot gate
    // the start here. Record both and let the change's rail readback verify.
    let observed = runtime_pmu_volt_query_logic_rail_raw(io)?;
    if observed != initial_uv {
        io.parts.notes.note(NOTE_STOCK_VF + 0xee, initial_uv);
    }
    let change = match stock_vf_plan(io, target_khz, extra_uv) {
        Ok(change) => change,
        Err(status) if status == NvStatus::INVALID_ARGUMENT => {
            // The class-5 curve is not valid yet: the VFE was not enabled at
            // INIT on this PCIe VBIOS. Keep the boot point and let the
            // runtime tick replay the stock P-state re-init.
            io.parts.notes.note(NOTE_STOCK_VF + 0xef, 1);
            let boot = nv_rs_core::gpu::gv100_pmu_stock::Change {
                voltage_uv: initial_uv,
                floor_uv: initial_uv,
                clocks_khz: [target_khz; 4],
            };
            return Ok(StockVf {
                initial_uv,
                target_khz,
                change: boot,
                applied_khz: target_khz,
                applied_extra_uv: extra_uv,
                settle: nv_rs_core::gpu::gv100_pmu_stock::Settle::new(),
                ticks: 0,
                vfe_started: false,
            });
        }
        Err(status) => return Err(status),
    };
    stock_vf_change(io, &change, false)?;
    Ok(StockVf {
        initial_uv,
        target_khz,
        change,
        applied_khz: target_khz,
        applied_extra_uv: extra_uv,
        settle: nv_rs_core::gpu::gv100_pmu_stock::Settle::new(),
        ticks: 0,
        vfe_started: true,
    })
}

/// Re-evaluate the curve (it moves with die temperature) and follow it.
///
/// Reading the curve is two PMU requests and 132 BAR2 reads under the register
/// lock, and a change stops and restarts the PMU's frequency controller. So
/// the curve is read every `v100_vf_period` ticks, and a new point is applied
/// once it has been the plan `v100_vf_settle` evaluations in a row. A request
/// from the operator (target clock, rail headroom) is evaluated and applied at
/// once.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn stock_vf_tick(io: &mut PmuIo<'_, '_>, state: &mut StockVf) -> Result<(), NvStatus> {
    let extra_uv = unsafe { nv_rs_v100_p0_rail_extra_uv() };
    let asked = state.target_khz != state.applied_khz || extra_uv != state.applied_extra_uv;
    state.ticks = state.ticks.wrapping_add(1);
    let period = unsafe { nv_rs_v100_vf_period() }.clamp(1, 60);
    if !asked && state.ticks % period != 0 {
        return Ok(());
    }
    if !state.vfe_started {
        match stock_vf_runtime_start(io) {
            Ok(()) => {
                state.vfe_started = true;
                io.parts.notes.note(NOTE_STOCK_VF + 0xf0, 1);
            }
            Err(status) => {
                io.parts.notes.note(NOTE_STOCK_VF + 0xf1, status.0);
                return Ok(());
            }
        }
    }
    let change = match stock_vf_plan(io, state.target_khz, extra_uv) {
        Ok(change) => change,
        Err(status) if status == NvStatus::INVALID_ARGUMENT => {
            // The curve can lag the enable by a tick; retry.
            io.parts.notes.note(NOTE_STOCK_VF + 0xf2, state.ticks);
            return Ok(());
        }
        Err(status) => return Err(status),
    };
    let settle = unsafe { nv_rs_v100_vf_settle() }.clamp(1, 60);
    if state.settle.follow(&state.change, &change, settle, asked) {
        let lowering = change.clocks_khz[0] < state.change.clocks_khz[0];
        stock_vf_change(io, &change, lowering)?;
        state.change = change;
    }
    state.applied_khz = state.target_khz;
    state.applied_extra_uv = extra_uv;
    Ok(())
}

/// Back to the boot clocks on the boot rail before the PMU is unloaded.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn stock_vf_end(io: &mut PmuIo<'_, '_>, state: &StockVf) -> Result<(), NvStatus> {
    let saved_budget = *field!(io, budget);
    *field!(io, budget) = None;
    let result = stock_vf_plan(io, 555_000, 0).and_then(|mut change| {
        change.voltage_uv = change.voltage_uv.max(state.initial_uv);
        stock_vf_change(io, &change, true)
    });
    *field!(io, budget) = saved_budget;
    result
}
