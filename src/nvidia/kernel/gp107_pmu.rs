//! GP107 PMU startup and shutdown on the authenticated firmware image.
//!
//! The caller owns the saved framebuffer range, the exclusive register lease,
//! and the ACR rollback. The transport lives until the caller closes it.

use crate::kernel_vec::KernelVec;
use core::{
    ffi::c_void,
    sync::atomic::{fence, Ordering},
};
use nv_rs_abi::NvStatus;
use nv_rs_core::gpu::gp107_boost;
use nv_rs_core::gpu::gp107_clock_transition::{
    FllClocks, LogicRail, OperatingPoint, VoltageAction, GPC2CLK, SYS2CLK, XBAR2CLK,
};
use nv_rs_core::gpu::gp107_pmu_init::Framebuffer;
use nv_rs_core::gpu::{
    gp107_clock_control, gp107_clock_domains, gp107_clock_fll, gp107_clock_points,
    gp107_clock_programs, gp107_clock_pstate, gp107_clock_thermal, gp107_clock_transition,
    gp107_clock_vfe, gp107_clock_vin, gp107_pmu_init, gp107_voltage, gp10x_boost3, gp10x_fan,
    gp10x_idle_park, gp10x_mclk_p0, gr_level, pmu_bar2, pmu_events, pmu_fbq, pmu_irq_service,
    pmu_level, pmu_ls_start, pmu_pmgr, pmu_reply, pmu_unload, pmu_volt,
};

use super::{
    instance_image, nv_rs_bringup_note, nv_rs_os_schedule_tick, reset_falcon, write_image,
    Aperture, ImageBuffer, PAGE, PMU, SEC2,
};
use crate::{clock::LinuxClock, gpu::LockedGpuRegisters};

const DEADLINE_NS: u64 = 2_000_000_000;
const INVALID_STATE: NvStatus = NvStatus(0x40);
const IO_ERROR: NvStatus = NvStatus(0xffff);
const BOOT_VECTOR: u32 = 0x5e00;
const OS_WORD: u32 = 0x0249_8436;
const BUILD_MAGIC_OFFSET: u64 = 0x1_0610;
const BUS_FLUSH: u32 = 0x7_0000;
const LTC_FLUSH: u32 = 0x7_0010;
// Controller IDs 3 and 4 (GPC), 2 (XBAR), and 0 (SYS).
const FLL_BASES: [u32; 4] = [0x1e0200, 0x1e0600, 0x136400, 0x136e00];
const FLL_READBACK: [(u32, u8); 4] = [(GPC2CLK, 3), (GPC2CLK, 4), (XBAR2CLK, 2), (SYS2CLK, 0)];
const FLL_LOCK_ENABLED: u32 = 0x0001_0001;
const LIVE_ROLLBACK_RETRIES: u8 = 2;
/// Route that produced a board-power sample: `PMGR` fn `0x08`
/// (`PWR_MONITOR_GET_STATUS`, stock) or the class `0x28` super-surface `GET_STATUS`.
const PMGR_POWER_PATH_PWR_MONITOR_STATUS: u32 = 1;
const PMGR_POWER_PATH_CHANNEL_STATUS: u32 = 2;

const FLL_CONTROLLERS: [(u32, u8, u32); 8] = [
    (GPC2CLK, 3, 0x1e0200),
    (GPC2CLK, 4, 0x1e0600),
    (GPC2CLK, 5, 0x1e0a00),
    (GPC2CLK, 6, 0x1e0e00),
    (GPC2CLK, 7, 0x1e1200),
    (GPC2CLK, 8, 0x1e1600),
    (XBAR2CLK, 2, 0x136400),
    (SYS2CLK, 0, 0x136e00),
];

/// A GP107 board exposes controllers 3 and 4 (physical GPC0/GPC1); GP102
/// exposes all six GPC controllers. A fused-off physical GPC's controller is
/// absent and answers with a PRI error.
const fn fll_controller_active(gp102: bool, id: u8, disabled_gpcs: u32) -> bool {
    (gp102 || id <= 4) && gp107_clock_fll::controller_present(id, disabled_gpcs)
}
const PROM_BASE: u32 = 0x30_0000;
const PROM_BYTES: usize = 0x40000;

pub(super) struct ClockState {
    words: [u32; 18],
    gp102: bool,
}

/// Snapshot the voltage command and active clock controllers before loading the
/// optional firmware policy. Keep the raw requests for comparison even when a
/// controller has not been initialized by the PMU yet. The words of a
/// fused-off GPC's controller stay 0, because that controller is unreadable.
#[inline(never)]
pub(super) fn read_clock_state(
    guard: &mut LockedGpuRegisters,
    gp102: bool,
) -> Result<ClockState, NvStatus> {
    let read = |guard: &mut LockedGpuRegisters, register| {
        let value = guard.read(register).map_err(|_| IO_ERROR)?;
        if value == u32::MAX || value & 0xfff0_0000 == 0xbad0_0000 {
            return Err(IO_ERROR);
        }
        Ok(value)
    };
    let mut state = [0; 18];
    state[0] = read(guard, gp107_voltage::VID_PERIOD_REGISTER)?;
    state[1] = read(guard, gp107_voltage::VID_DUTY_REGISTER)?;
    let disabled_gpcs = read(guard, gp107_clock_fll::GPC_DISABLE_FUSE)?;
    // GP102 tracks the enable bit only; bit 16 is a GP107 lock bit and stays
    // clear on GP102 across PMU transitions (ab754fae).
    let lock_mask = if gp102 { 1 } else { FLL_LOCK_ENABLED };
    for ((pair, base), (_, id)) in state[2..]
        .chunks_exact_mut(2)
        .zip(FLL_BASES)
        .zip(FLL_READBACK)
    {
        if !gp107_clock_fll::controller_present(id, disabled_gpcs) {
            continue;
        }
        pair[0] = read(guard, base)? & lock_mask;
        pair[1] = read(guard, base + 0x58)?;
    }
    if gp102 {
        for (pair, &(_, id, base)) in state[10..].chunks_exact_mut(2).zip(&FLL_CONTROLLERS[2..6]) {
            if !gp107_clock_fll::controller_present(id, disabled_gpcs) {
                continue;
            }
            pair[0] = read(guard, base)? & lock_mask;
            pair[1] = read(guard, base + 0x58)?;
        }
    }
    Ok(ClockState {
        words: state,
        gp102,
    })
}

#[inline(never)]
pub(super) fn verify_clock_state(
    guard: &mut LockedGpuRegisters,
    state: &ClockState,
) -> Result<(), NvStatus> {
    let observed = read_clock_state(guard, state.gp102)?;
    let pci = guard.pci_token();
    for (index, (actual, expected)) in observed.words.iter().zip(&state.words).enumerate() {
        // Compare individual words so LLVM does not emit a kernel GOT memcmp.
        // SAFETY: `actual` points inside `observed.words`, which outlives this
        // iteration and is not aliased mutably while it is read here.
        let actual = unsafe { core::ptr::read_volatile(actual) };
        // The firmware request bit was seen on GP102 only (#483); GP107 compares every bit,
        // as its full-clock and bootstrap-only (hardi-ux) checks did.
        let matches = if state.gp102 {
            gp107_clock_fll::clock_snapshot_word_matches(index, actual, *expected)
        } else {
            actual == *expected
        };
        if !matches {
            // SAFETY: the caller holds the live register guard across this call,
            // so `pci` remains a valid `struct nv_rs_pci` token; the notes only
            // log through the device and retain nothing.
            unsafe {
                nv_rs_bringup_note(pci, 0x4c47_02b0, index as u32);
                nv_rs_bringup_note(pci, 0x4c47_02b1, actual);
                nv_rs_bringup_note(pci, 0x4c47_02b2, *expected);
            }
            return Err(INVALID_STATE);
        }
        if actual != *expected {
            // SAFETY: the live register guard keeps `pci` valid for this call;
            // the note only logs through the device and retains nothing.
            unsafe { nv_rs_bringup_note(pci, 0x4c47_02b3, 1) };
        }
    }
    Ok(())
}

unsafe extern "C" {
    fn nv_rs_os_sleep_us(microseconds: u32);
    fn nv_rs_gp10x_mclk_p0() -> u32;
    fn nv_rs_gp10x_mclk_p0_gen() -> u32;
    fn nv_rs_gp10x_mclk_latch_log(pci: *mut core::ffi::c_void);
    fn nv_rs_gp10x_fan_pmu() -> u32;
    fn nv_rs_fan_dry_run_log(
        pci: *mut c_void,
        pci_id: u32,
        pwm_cfg0: u32,
        therm_ref: u32,
        class_id: u8,
        surface_offset: u32,
        data: *const u8,
        len: usize,
    );
    fn nv_rs_fan_curve_effective_log(
        pci: *mut c_void,
        dry_run: bool,
        info: *const gp10x_fan::FanCurveInfo,
    );
    fn nv_rs_gp10x_thermal_trip_c() -> u32;
    fn nv_rs_gp10x_boost3() -> u32;
    fn nv_rs_gp10x_boost3_assume_mw() -> u32;
    fn nv_rs_gp10x_boost3_inject_fault() -> u32;
    fn nv_rs_gp10x_boost3_consume_inject_fault(observed: u32) -> bool;
    fn nv_rs_gp10x_boost3_sm_offset_invalid_log(
        pci: *mut c_void,
        from_map: bool,
        bad_mhz: u32,
        max_mhz: u32,
    );
    fn nv_rs_gp10x_boost3_power_invalid_log(
        pci: *mut c_void,
        bad_mw: u32,
        min_mw: u32,
        max_mw: u32,
        fallback_mw: u32,
    );
    fn nv_rs_gp10x_boost3_power_unmet_log(
        pci: *mut c_void,
        limit_mw: u32,
        draw_mw: u32,
        gpc_mhz: u32,
        volt_mv: u32,
    );
    fn nv_rs_gp10x_thermal_target_invalid_log(
        pci: *mut c_void,
        from_map: bool,
        bad_c: u32,
        min_c: u32,
        vbios_c: u32,
    );
    fn nv_rs_gp10x_thermal_target_applied_log(pci: *mut c_void, eff_c: u32, vbios_c: u32);
    fn nv_rs_gp10x_boost3_max_mv_invalid_log(
        pci: *mut c_void,
        from_map: bool,
        bad_mv: u32,
        min_mv: u32,
        max_mv: u32,
    );
    fn nv_rs_gp10x_boost3_max_mv_applied_log(
        pci: *mut c_void,
        cap_mv: u32,
        top_gpc_mhz: u32,
        top_volt_mv: u32,
    );
    fn nv_rs_runtime_set_fast_tick(pci: *mut c_void, fast: bool);
    fn nv_rs_runtime_set_wake_tick(pci: *mut c_void, wake: bool);
    fn nv_rs_idle_pstate() -> bool;
    fn nv_rs_idle_pstate_delay_s() -> u32;
    fn nv_rs_idle_pcie_gen() -> bool;
    fn nv_rs_pci_gpu_id(pci: *mut c_void) -> u32;
    fn nv_rs_os_busy_us(microseconds: u32);
}

/// `(note, register)` pairs of the error-only MCLK restore fault snapshot.
static MCLK_RESTORE_FAULT_REGISTERS: [(u32, u32); 9] = [
    (0x4c47_01e1, 0x0040_0700),
    (0x4c47_01e2, 0x0040_0100),
    (0x4c47_01e3, 0x0040_0110),
    (0x4c47_01e4, 0x0000_2100),
    (0x4c47_01e5, 0x0000_259c),
    (0x4c47_01e6, 0x0010_0e60),
    (0x4c47_01e7, 0x0010_a100),
    (0x4c47_01e8, 0x0010_a04c),
    (0x4c47_01e9, 0x0010_a008),
];

const GATING_REGISTERS: [u32; 4] = [
    pmu_ls_start::GATING_FIRST[0].0,
    pmu_ls_start::GATING_FIRST[1].0,
    pmu_ls_start::GATING_FIRST[2].0,
    pmu_ls_start::GATING_SECOND.0,
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum StartError {
    Init(i32),
    Stop(i32),
}

pub(super) fn errno(status: NvStatus) -> i32 {
    match status {
        pmu_ls_start::TIMEOUT => -110,
        NvStatus::NOT_SUPPORTED => -95,
        NvStatus::INVALID_ARGUMENT => -22,
        NvStatus::INSUFFICIENT_RESOURCES => -12,
        _ => -5,
    }
}

fn prepare(
    aperture: &mut Aperture<'_>,
    framebuffer: Framebuffer,
    saved_gating: &mut [u32; GATING_REGISTERS.len()],
) -> Result<ImageBuffer, StartError> {
    if Framebuffer::place(framebuffer.instance, framebuffer.end) != Ok(framebuffer) {
        return Err(StartError::Init(-22));
    }

    let mut tables =
        ImageBuffer::allocate(gp107_pmu_init::INSTANCE_BYTES as usize).map_err(StartError::Init)?;
    instance_image(
        framebuffer.instance,
        framebuffer.surface,
        gp107_pmu_init::SURFACE_VA,
        gp107_pmu_init::SURFACE_BYTES as usize,
        0,
        tables.bytes_mut(),
    )
    .map_err(StartError::Init)?;
    // NVIDIA's _nv052304rm programs an inclusive 0x23ff_ffff limit on GP107
    // for the PMU instance. The shared image builder uses the GR VA limit.
    nv_rs_core::le::idx::copy(
        &mut tables.bytes_mut()[0x208..0x210],
        &pmu_bar2::VA_LIMIT.to_le_bytes(),
    );

    // Remove any previous framebuffer contents, including the INIT slot, before
    // a Falcon can use this instance. The caller already saved these pages.
    for address in (framebuffer.instance..framebuffer.end).step_by(4) {
        aperture.write(address, 0).map_err(StartError::Init)?;
    }
    for (register, value) in GATING_REGISTERS.into_iter().zip(saved_gating) {
        *value = super::read_pri_status(aperture.guard, register).map_err(StartError::Init)?;
    }
    Ok(tables)
}

fn inputs(framebuffer: Framebuffer) -> pmu_ls_start::Inputs {
    pmu_ls_start::Inputs {
        instance_address: framebuffer.instance,
        surface_address: framebuffer.surface,
        surface_bytes: gp107_pmu_init::SURFACE_BYTES,
        buffer: false,
        boot_vector: BOOT_VECTOR,
        os_version: OS_WORD,
        gpu_90c: false,
        gpu_916: false,
        gpu_6d59: false,
        argument_cb0: 0,
        // GP107's PMU+2f8 returns immediately and the GCX child with
        // GPU+998 clear has no access. The GV100 prefix reads scratch here.
        gcx: false,
        // NVIDIA's GP107 driver reapplies both PMU gating tables after the CPU start.
        lpwr_gating: true,
        second_surface: false,
    }
}

pub(super) fn read_vin_fuses(
    guard: &mut LockedGpuRegisters,
    gp102: bool,
) -> Result<gp107_clock_vin::Fuses, i32> {
    Ok(gp107_clock_vin::Fuses {
        // nvgpu@1ae0167 hw_fuse_gp106.h:139-258 (fuse_vin_cal_*_r).
        revision: guard.read(0x2164c)?,
        gpc0: guard.read(0x21650)?,
        gpc1: guard.read(0x21654)?,
        gpc2: if gp102 { guard.read(0x21658)? } else { 0 },
        gpc3: if gp102 { guard.read(0x2165c)? } else { 0 },
        gpc4: if gp102 { guard.read(0x21660)? } else { 0 },
        gpc5: if gp102 { guard.read(0x21664)? } else { 0 },
        shared: guard.read(0x21668)?,
        sram: guard.read(0x2166c)?,
    })
}

pub(super) struct BoardGroups {
    gp102: bool,
    voltage: ImageBuffer,
    clock: ClockBoard,
}

struct ClockBoard {
    groups: ImageBuffer,
    rom: ImageBuffer,
}

struct ClockTables<'a> {
    fll: &'a [u8],
    points: &'a [u8],
    rom: &'a [u8],
}

pub(super) struct RuntimeClock {
    storage: ImageBuffer,
}

struct RuntimeClockData {
    hardware: ClockHardware,
    boost: gp107_boost::State,
    owners: KernelVec<Option<BoostOwner>>,
}

struct BoostOwner {
    client: u32,
    handle: u32,
    state: gp107_boost::Owner,
}

struct ClockHardware {
    gp102: bool,
    fll: ImageBuffer,
    rom: Option<ImageBuffer>,
    vid: gp107_voltage::ThermalVid,
    baseline: OperatingPoint,
    peak: OperatingPoint,
    current: OperatingPoint,
    highest_target: u32,
    voltage_changed: bool,
    clock_changed: bool,
    raised: bool,
    fll_restore_accepted: bool,
    voltage_restore_accepted: bool,
    rollback_retries: u8,
    packet: ImageBuffer,
    seq_buf: Option<ImageBuffer>,
    mclk_gen: gp10x_mclk_p0::MclkGenState,
    mclk_init_done: bool,
    mclk_p0_active: bool,
    mclk_restore_failed: bool,
    mclk_active_subp0: u8,
    /// Set immediately before the first FBPA/FBIO/SEQ write of an MCLK operation.
    mclk_touched: bool,
    mclk_scope_checked: bool,
    mclk_supported: bool,
    thermal_guard: gp10x_mclk_p0::ThermalGuard,
    thermal_last_sample_ns: u64,
    boost_tick_last_ns: u64,
    boost3: Option<Boost3Box>,
    idle_park: gp10x_idle_park::IdleParkGovernor,
    /// Lowest P8 core point below the boot baseline, from the VBIOS P8 state's
    /// minimum clocks and the evaluated V/F rail for the parked video clock.
    deep_idle_point: Option<OperatingPoint>,
    /// The same P8-min point with the video domain at its P8 nominal clock:
    /// the FLL-only fallback when the video client request is not accepted.
    deep_idle_fallback: Option<OperatingPoint>,
    /// P8 video clock client targets; `None` when the VBIOS P8 state does not
    /// lower the video clock below its nominal.
    video_client: Option<gp107_clock_transition::ParkedVideoClient>,
    /// The park's video client clock is currently applied.
    video_lowered: bool,
    /// The stock P8 host-divider point: the FLL-only fallback clocks with the
    /// non-FLL divider parked and the stock 650 mV rail. `None` when the board
    /// disables the step or its stock rail fails the V/F guard. The guard
    /// evaluates the video domain at its nominal clock because the divider's
    /// physical routing (internal domain 8) to the video V/F program (domain 7)
    /// is not established; on the GTX 1080 Ti that refuses the 650 mV point.
    deep_idle_divider: Option<OperatingPoint>,
    /// The non-FLL host clock divider (`0x137270`) is at its parked value.
    host_divider_parked: bool,
    /// Core FLL is at a verified deep idle point (`deep_idle_point`,
    /// `deep_idle_fallback` or `deep_idle_divider`); `baseline` still holds the
    /// boot point.
    deep_idle: bool,
    /// The applied park used the FLL-only fallback with the video clock at
    /// nominal, even when `video_client` remains configured for a later park.
    deep_idle_video_nominal: bool,
    /// The verified deep park left the logic rail below the boot baseline and
    /// still owns that rail; cleared when a wake raises the rail to the boosted
    /// point or the baseline restore completes.
    deep_rail_lowered: bool,
    /// A descending FLL request may have left the clocks below the boot
    /// baseline: the next baseline restore uses the ascending order until a
    /// verified baseline request clears this upward-recovery obligation.
    upward_restore_pending: bool,
    /// Boosted point to resume when waking from the idle P8 park.
    park_resume: Option<OperatingPoint>,
    /// The one-shot deep-idle domain clocks and P8 bounds note has been logged.
    deep_idle_notes_logged: bool,
    /// PCIe link speed to restore when leaving the idle park. Stock's P8 transition
    /// steps the OBJBIF link down to Gen1; the forced or boot speed is saved here.
    saved_idle_pcie_gen: Option<nv_rs_core::gpu::pcie_bif::PcieSpeed>,
}

struct Boost3Box {
    storage: ImageBuffer,
}

impl Boost3Box {
    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn new(
        cfg: gp10x_boost3::Boost3VbiosConfig,
        vrel_uv: u32,
        rated_point: OperatingPoint,
        ladder: ImageBuffer,
        vf_status: ImageBuffer,
        vfe_get_buf: ImageBuffer,
        pmgr_status: ImageBuffer,
        pwr_mon_status: ImageBuffer,
        assume_power_mw: u32,
        surface_only: bool,
        last_refresh_ns: u64,
        last_logged_khz: u32,
    ) -> Result<Self, NvStatus> {
        let storage = ImageBuffer::allocate(core::mem::size_of::<Boost3State>())
            .map_err(|_| NvStatus::INSUFFICIENT_RESOURCES)?;
        let ptr = storage.ptr.as_ptr().cast::<Boost3State>();
        // SAFETY: `ladder` is an `ImageBuffer` owned by the caller and valid for
        // this call; the cast target is aligned to the allocation's alignment and
        // only this shared reference is taken before it is moved into the box.
        let init_rated_idx =
            unsafe { (&*ladder.ptr.as_ptr().cast::<gp10x_boost3::Boost3Ladder>()).rated_idx() };
        let mut init_gov = gp10x_boost3::Boost3Governor::new();
        init_gov.reset_at(init_rated_idx);
        // SAFETY: `storage` is a fresh, exclusively owned kernel allocation large
        // and aligned enough for `Boost3State` (the allocator provides maximum
        // alignment); every field is initialized in place below before any typed
        // reference is created, so no uninitialized field is ever read or dropped.
        unsafe {
            core::ptr::addr_of_mut!((*ptr).cfg).write(cfg);
            core::ptr::addr_of_mut!((*ptr).vrel_uv).write(vrel_uv);
            core::ptr::addr_of_mut!((*ptr).rated_point).write(rated_point);
            core::ptr::addr_of_mut!((*ptr).gov).write(init_gov);
            core::ptr::addr_of_mut!((*ptr).ladder).write(ladder);
            core::ptr::addr_of_mut!((*ptr).vf_status).write(vf_status);
            core::ptr::addr_of_mut!((*ptr).vfe_get_buf).write(vfe_get_buf);
            core::ptr::addr_of_mut!((*ptr).pmgr_status).write(pmgr_status);
            core::ptr::addr_of_mut!((*ptr).pwr_mon_status).write(pwr_mon_status);
            core::ptr::addr_of_mut!((*ptr).assume_power_mw).write(assume_power_mw);
            core::ptr::addr_of_mut!((*ptr).surface_only).write(surface_only);
            core::ptr::addr_of_mut!((*ptr).pmgr_load_status).write(0);
            core::ptr::addr_of_mut!((*ptr).last_power_path).write(0);
            core::ptr::addr_of_mut!((*ptr).last_power_mask).write(0);
            core::ptr::addr_of_mut!((*ptr).last_step_ns).write(0);
            core::ptr::addr_of_mut!((*ptr).last_refresh_ns).write(last_refresh_ns);
            core::ptr::addr_of_mut!((*ptr).last_refresh_attempt_ns).write(last_refresh_ns);
            core::ptr::addr_of_mut!((*ptr).curve_refresh_failed).write(false);
            core::ptr::addr_of_mut!((*ptr).last_logged_khz).write(last_logged_khz);
            core::ptr::addr_of_mut!((*ptr).fast_tick_on).write(false);
            core::ptr::addr_of_mut!((*ptr).faulted).write(false);
            core::ptr::addr_of_mut!((*ptr).retire_requested).write(false);
            core::ptr::addr_of_mut!((*ptr).inject_transition_56).write(false);
            core::ptr::addr_of_mut!((*ptr).last_invalid_power_limit_mw).write(0);
            core::ptr::addr_of_mut!((*ptr).last_unmet_power_limit_mw).write(0);
            core::ptr::addr_of_mut!((*ptr).last_thermal_map_warn_gen).write(0);
            core::ptr::addr_of_mut!((*ptr).last_invalid_thermal_target_c).write(0);
            core::ptr::addr_of_mut!((*ptr).last_applied_thermal_target_c).write(0);
            core::ptr::addr_of_mut!((*ptr).last_volt_map_warn_gen).write(0);
            core::ptr::addr_of_mut!((*ptr).last_invalid_max_mv).write(0);
            core::ptr::addr_of_mut!((*ptr).last_applied_max_mv).write(0);
        }
        Ok(Self { storage })
    }
}

impl core::ops::Deref for Boost3Box {
    type Target = Boost3State;
    fn deref(&self) -> &Self::Target {
        // SAFETY: `Boost3Box::new` initialized the allocation in place and this
        // shared reference borrows the owner for its lifetime.
        unsafe { &*self.storage.ptr.as_ptr().cast::<Boost3State>() }
    }
}

impl core::ops::DerefMut for Boost3Box {
    fn deref_mut(&mut self) -> &mut Self::Target {
        // SAFETY: the allocation is initialized as above and `&mut self` gives
        // exclusive access for the returned reference's lifetime.
        unsafe { &mut *self.storage.ptr.as_ptr().cast::<Boost3State>() }
    }
}

impl Drop for Boost3Box {
    fn drop(&mut self) {
        // SAFETY: the allocation holds a fully initialized `Boost3State` owned
        // exclusively by this `Boost3Box`; it is dropped once before the backing
        // `ImageBuffer` is freed by field-drop order.
        unsafe {
            core::ptr::drop_in_place(self.storage.ptr.as_ptr().cast::<Boost3State>());
        }
    }
}

/// Takes a one-shot fault-injection mode: true only if the parameter still held `mode`
/// and this call cleared it. A mode written in between is left for the next tick.
fn consume_inject_fault(mode: gp10x_boost3::Boost3InjectFault) -> bool {
    // SAFETY: the C helper is a lock-free `cmpxchg` on the module's fault-
    // injection parameter; it takes no pointer or lock and is sound in any
    // context.
    unsafe { nv_rs_gp10x_boost3_consume_inject_fault(mode as u32) }
}

/// The idle power sample taken while Boost 3.0 was set up, published once the runtime
/// clock that will clear it again exists.
struct Boost3FirstSample {
    power_mw: u32,
    power_cap_mw: u32,
    /// `power_mw` is the assumed governor input (`gp10x_boost3=2`), not a measurement.
    assume_power: bool,
    /// Acquisition time of the startup power sample.
    acquired_ns: Option<u64>,
}

/// Telemetry publication selected for one Boost 3.0 sample.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Boost3LivePublish {
    /// Measured board power: rail, power, cap and clock.
    PowerVolt {
        volt_uv: Option<u32>,
        power_mw: u32,
        power_cap_mw: u32,
        gpc_mhz: Option<u32>,
    },
    /// Assumed power or a transition: rail, cap and clock only.
    TransitionVolt {
        /// `None` withholds an unverified rail, which clears hwmon's voltage
        /// sample at once instead of leaving the previous one valid.
        volt_uv: Option<u32>,
        power_cap_mw: u32,
        gpc_mhz: Option<u32>,
    },
}

/// Withheld-rail selection for a pending rollback: the hardware rail is not
/// known to match the published point, so the voltage sample is cleared at
/// once without touching power, cap or clock.
const fn boost3_withheld_rail() -> Boost3LivePublish {
    Boost3LivePublish::TransitionVolt {
        volt_uv: None,
        power_cap_mw: 0,
        gpc_mhz: None,
    }
}

/// Routes a Boost 3.0 sample: in assume-power mode (`gp10x_boost3=2`) the fabricated
/// governor input is not board-power telemetry, so rail, cap and clock publish without
/// a power sample.
fn boost3_live_publish(
    assume_power: bool,
    volt_uv: Option<u32>,
    power_mw: u32,
    power_cap_mw: u32,
    gpc_mhz: Option<u32>,
) -> Boost3LivePublish {
    if assume_power {
        Boost3LivePublish::TransitionVolt {
            volt_uv,
            power_cap_mw,
            gpc_mhz,
        }
    } else {
        Boost3LivePublish::PowerVolt {
            volt_uv,
            power_mw,
            power_cap_mw,
            gpc_mhz,
        }
    }
}

/// Publication selection for a completed Boost 3.0 transition. A pre-transition
/// power sample (`Some`) keeps its own timestamp and does not republish board
/// power; `None` publishes zero power, which is the registered invalid sample.
fn boost3_transition_publish(
    power_mw: Option<u32>,
    volt_uv: Option<u32>,
    power_cap_mw: u32,
    gpc_mhz: Option<u32>,
) -> Boost3LivePublish {
    boost3_preserve_power_selection(power_mw.is_some(), volt_uv, power_cap_mw, gpc_mhz)
}

/// Publication selection for a fail-closed step-down that did not complete. A
/// pre-step-down measured sample (`Some`) or assume-power mode keeps its own
/// timestamp and power state; without a sample the power is invalidated with zero.
fn boost3_failed_step_down_publish(
    power_mw: Option<u32>,
    assume_power: bool,
    volt_uv: Option<u32>,
    power_cap_mw: u32,
    gpc_mhz: Option<u32>,
) -> Boost3LivePublish {
    boost3_preserve_power_selection(
        power_mw.is_some() || assume_power,
        volt_uv,
        power_cap_mw,
        gpc_mhz,
    )
}

/// Keep the current power sample (or assume-power mode) and publish only the rail,
/// cap and clock; otherwise publish the registered zero invalid power sample.
fn boost3_preserve_power_selection(
    preserve_power: bool,
    volt_uv: Option<u32>,
    power_cap_mw: u32,
    gpc_mhz: Option<u32>,
) -> Boost3LivePublish {
    if preserve_power {
        Boost3LivePublish::TransitionVolt {
            volt_uv,
            power_cap_mw,
            gpc_mhz,
        }
    } else {
        Boost3LivePublish::PowerVolt {
            volt_uv,
            power_mw: 0,
            power_cap_mw,
            gpc_mhz,
        }
    }
}

/// Publication for a completed idle wake: the restored rail and core clock,
/// preserving the existing power sample and effective cap.
const fn boost3_wake_publish(target: OperatingPoint, power_cap_mw: u32) -> Boost3LivePublish {
    Boost3LivePublish::TransitionVolt {
        volt_uv: Some(target.rail.target_uv),
        power_cap_mw,
        gpc_mhz: Some(target.clocks.gpc_khz / 2000),
    }
}

/// Publication for the early returns of `service_boost3` (a latched MCLK or
/// thermal guard, a failed transport, a faulted or absent Boost 3.0 state) and
/// the periodic tick's MCLK-latch return: a pending rollback still withholds
/// the rail before any of them return, so hwmon does not keep the pre-rollback
/// sample until the age bound.
const fn boost3_pending_rollback_publish(pending_rollback: bool) -> Option<Boost3LivePublish> {
    if pending_rollback {
        Some(boost3_withheld_rail())
    } else {
        None
    }
}

/// Outcome of the periodic tick check before the demand policy. A GP102
/// periodic tick with the MCLK failure latched returns without any clock or
/// rail transition, but a pending rollback still invalidates the unverified
/// rail so hwmon cannot keep the pre-rollback voltage sample.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MclkLatchTick {
    /// Not a periodic tick at the MCLK latch: continue to the demand policy.
    NotLatched,
    /// Return before the demand policy; `rail_publish` is the withheld-rail
    /// selection when a rollback is pending.
    Return {
        rail_publish: Option<Boost3LivePublish>,
    },
}

/// Whether a no-demand tick exits early at the latched MCLK failure, and the
/// rail invalidation it applies first. The latch prohibits every clock and
/// rail transition, but a pending rollback still withholds the unverified rail
/// so hwmon cannot keep the pre-rollback sample.
const fn mclk_latched_tick(
    periodic_tick: bool,
    gp102: bool,
    mclk_restore_failed: bool,
    pending_rollback: bool,
) -> MclkLatchTick {
    if periodic_tick && gp102 && mclk_restore_failed {
        MclkLatchTick::Return {
            rail_publish: boost3_pending_rollback_publish(pending_rollback),
        }
    } else {
        MclkLatchTick::NotLatched
    }
}

/// Arguments for the restore path's power sample: in assume-power mode the
/// fabricated value is not published as measured power.
fn boost3_restore_publish_args(
    assume_power_mw: u32,
    baseline: OperatingPoint,
    power_mw: u32,
    power_cap_mw: u32,
) -> (bool, Option<u32>, u32, u32, Option<u32>) {
    (
        assume_power_mw != 0,
        Some(baseline.rail.target_uv),
        power_mw,
        power_cap_mw,
        Some(baseline.clocks.gpc_khz / 2000),
    )
}

/// Arguments for an idle Boost 3.0 power sample: publish the verified active
/// rail (`current`), which is the parked point while deep idle, not the boot
/// baseline. While a rollback is pending (`has_pending_rollback()`) the
/// hardware rail is not known to match `current`, so the rail is withheld and
/// power, cap and clock still publish.
fn boost3_idle_publish_args(
    current: OperatingPoint,
    pending_rollback: bool,
    assume_power_mw: u32,
    power_mw: u32,
    power_cap_mw: u32,
) -> (bool, Option<u32>, u32, u32, Option<u32>) {
    (
        assume_power_mw != 0,
        (!pending_rollback).then_some(current.rail.target_uv),
        power_mw,
        power_cap_mw,
        None,
    )
}

/// Publication selected for one idle Boost 3.0 tick.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Boost3IdlePublish {
    /// No fresh sample and no pending rollback: keep the previous reading.
    Keep,
    /// Publish this selection.
    Publish(Boost3LivePublish),
}

/// Chooses the idle-tick publication. A pending rollback withholds the rail on
/// every tick: a fresh sample still publishes power, cap and clock without the
/// rail, while a rate-limited or failed sample (`None`) publishes only the
/// withheld rail (`volt_uv` set to `None`) with power, cap and clock
/// unchanged.
fn boost3_idle_publish(
    current: OperatingPoint,
    pending_rollback: bool,
    assume_power_mw: u32,
    fresh_sample: Option<(u32, u32)>,
) -> Boost3IdlePublish {
    match fresh_sample {
        Some((power_mw, power_cap_mw)) => {
            let (assume_power, volt_uv, power_mw, cap_mw, gpc_mhz) = boost3_idle_publish_args(
                current,
                pending_rollback,
                assume_power_mw,
                power_mw,
                power_cap_mw,
            );
            Boost3IdlePublish::Publish(boost3_live_publish(
                assume_power,
                volt_uv,
                power_mw,
                cap_mw,
                gpc_mhz,
            ))
        }
        None if pending_rollback => Boost3IdlePublish::Publish(boost3_withheld_rail()),
        None => Boost3IdlePublish::Keep,
    }
}

/// Publishes a Boost 3.0 sample. In assume-power mode (`gp10x_boost3=2`) the fabricated
/// governor input is not board-power telemetry: publish rail, cap and clock only and keep
/// hwmon/NVML power invalid instead.
fn publish_boost3_live(
    pci: *mut core::ffi::c_void,
    assume_power: bool,
    volt_uv: Option<u32>,
    power_mw: u32,
    power_cap_mw: u32,
    gpc_mhz: Option<u32>,
) {
    publish_boost3_live_selection(
        pci,
        boost3_live_publish(assume_power, volt_uv, power_mw, power_cap_mw, gpc_mhz),
    );
}

#[inline(never)]
fn publish_boost3_live_selection(pci: *mut core::ffi::c_void, selection: Boost3LivePublish) {
    match selection {
        Boost3LivePublish::TransitionVolt {
            volt_uv,
            power_cap_mw,
            gpc_mhz,
        } => crate::rmapi_node::gp10x_publish_transition_volt(pci, volt_uv, power_cap_mw, gpc_mhz),
        Boost3LivePublish::PowerVolt {
            volt_uv,
            power_mw,
            power_cap_mw,
            gpc_mhz,
        } => crate::rmapi_node::gp10x_publish_power_volt(
            pci,
            volt_uv,
            power_mw,
            power_cap_mw,
            gpc_mhz,
            None,
        ),
    }
}

/// Buffers and first board-power sample produced by PMGR setup or assume-power mode.
struct Boost3PowerSetup {
    pmgr_status: ImageBuffer,
    pwr_mon_status: ImageBuffer,
    idle_power_mw: u32,
    idle_power_acquired_ns: u64,
    sample_path: u32,
    /// Nonzero only in `Boost3Mode::AssumePower`.
    assume_power_mw: u32,
}

/// Whether a curve rebuild is due: a successful curve refreshes on the periodic
/// interval, while a failed rebuild retries at the bounded failure interval so its
/// failing PMU requests are not issued on every eligible governor tick.
fn curve_refresh_due(
    now: u64,
    last_refresh_ns: u64,
    last_refresh_attempt_ns: u64,
    curve_refresh_failed: bool,
) -> bool {
    if curve_refresh_failed {
        now.wrapping_sub(last_refresh_attempt_ns) >= gp10x_boost3::BOOST3_CURVE_RETRY_NS
    } else {
        now.wrapping_sub(last_refresh_ns) >= gp10x_boost3::BOOST3_CURVE_REFRESH_NS
    }
}

struct Boost3State {
    cfg: gp10x_boost3::Boost3VbiosConfig,
    vrel_uv: u32,
    rated_point: OperatingPoint,
    gov: gp10x_boost3::Boost3Governor,
    ladder: ImageBuffer,
    vf_status: ImageBuffer,
    vfe_get_buf: ImageBuffer,
    pmgr_status: ImageBuffer,
    pwr_mon_status: ImageBuffer,
    assume_power_mw: u32,
    /// Firmware rejected the PMGR fn `0x08` power query; sample the class `0x28`
    /// super-surface directly from now on instead of retrying fn `0x08` every tick.
    surface_only: bool,
    /// `PMGR_LOAD` firmware status; `0` once acknowledged (the only state that samples).
    pmgr_load_status: u32,
    /// Last logged sample route/mask; the `0x4c47_0280..0284` burst logs on change only.
    last_power_path: u32,
    last_power_mask: u32,
    last_step_ns: u64,
    /// Last successful V/F curve rebuild; a failed rebuild never advances it.
    last_refresh_ns: u64,
    /// Last refresh attempt (success or failure) for the bounded failure retry.
    last_refresh_attempt_ns: u64,
    /// The last curve rebuild failed: recovery stays restricted until a rebuild succeeds.
    curve_refresh_failed: bool,
    last_logged_khz: u32,
    fast_tick_on: bool,
    faulted: bool,
    /// A fail-closed step-down could not be confirmed; see `FailClosedOutcome::unconfirmed`.
    retire_requested: bool,
    inject_transition_56: bool,
    last_invalid_power_limit_mw: u32,
    last_unmet_power_limit_mw: u32,
    last_thermal_map_warn_gen: u32,
    last_invalid_thermal_target_c: u32,
    last_applied_thermal_target_c: u32,
    last_volt_map_warn_gen: u32,
    last_invalid_max_mv: u32,
    last_applied_max_mv: u32,
}

impl Boost3State {
    fn ladder(&self) -> &gp10x_boost3::Boost3Ladder {
        // SAFETY: `ladder` is a live `ImageBuffer` owned by this state; the cast
        // target was initialized before the state was created and is not modified
        // while the shared borrow exists.
        unsafe {
            &*self
                .ladder
                .ptr
                .as_ptr()
                .cast::<gp10x_boost3::Boost3Ladder>()
        }
    }

    fn rated_point(&self) -> OperatingPoint {
        self.ladder().rated_point().unwrap_or(self.rated_point)
    }

    fn curve_refresh_due(&self, now: u64) -> bool {
        curve_refresh_due(
            now,
            self.last_refresh_ns,
            self.last_refresh_attempt_ns,
            self.curve_refresh_failed,
        )
    }

    #[inline(never)]
    fn effective_power_limit_mw(&mut self, io: &PmuIo<'_, '_>) -> u32 {
        let pci = io.aperture.guard.pci_token();
        let stored_mw = crate::rmapi_node::gp10x_stored_power_limit_mw(pci);
        match gp10x_boost3::resolve_power_limit_mw(
            self.cfg.min_power_mw,
            self.cfg.rated_power_mw,
            self.cfg.max_power_mw,
            stored_mw,
        ) {
            Ok(mw) => {
                self.last_invalid_power_limit_mw = 0;
                mw
            }
            Err(bad_mw) => {
                if self.last_invalid_power_limit_mw != bad_mw {
                    self.last_invalid_power_limit_mw = bad_mw;
                    io.note(0x4c47_0277, bad_mw);
                    // SAFETY: the live register guard keeps `pci` valid for this
                    // call; the helper only logs through the device and retains
                    // nothing.
                    unsafe {
                        nv_rs_gp10x_boost3_power_invalid_log(
                            pci,
                            bad_mw,
                            self.cfg.min_power_mw,
                            self.cfg.max_power_mw,
                            self.cfg.rated_power_mw,
                        );
                    }
                }
                self.cfg.rated_power_mw
            }
        }
    }

    #[inline(never)]
    fn effective_thermal_target_c(&mut self, io: &PmuIo<'_, '_>) -> u32 {
        let pci = io.aperture.guard.pci_token();
        let vbios_c = self.cfg.thermal_target_c;
        let Some((raw_c, from_map)) = crate::adapter_start::effective_gp10x_thermal_target_c_raw(
            pci,
            &mut self.last_thermal_map_warn_gen,
        ) else {
            self.last_applied_thermal_target_c = 0;
            return vbios_c;
        };
        match gp10x_boost3::resolve_thermal_target_c(vbios_c, raw_c) {
            Ok(eff_c) => {
                self.last_invalid_thermal_target_c = 0;
                if raw_c != 0 {
                    if self.last_applied_thermal_target_c != eff_c {
                        self.last_applied_thermal_target_c = eff_c;
                        io.note(0x4c47_027b, eff_c);
                        // SAFETY: the live register guard keeps `pci` valid for
                        // this call; the helper only logs through the device.
                        unsafe { nv_rs_gp10x_thermal_target_applied_log(pci, eff_c, vbios_c) };
                    }
                } else {
                    self.last_applied_thermal_target_c = 0;
                }
                eff_c
            }
            Err(_) => {
                self.last_applied_thermal_target_c = 0;
                if self.last_invalid_thermal_target_c != raw_c {
                    self.last_invalid_thermal_target_c = raw_c;
                    io.note(0x4c47_027a, raw_c);
                    // SAFETY: the live register guard keeps `pci` valid for this
                    // call; the helper only logs through the device.
                    unsafe {
                        nv_rs_gp10x_thermal_target_invalid_log(
                            pci,
                            from_map,
                            raw_c,
                            gp10x_boost3::MIN_USER_THERMAL_TARGET_C,
                            vbios_c,
                        );
                    }
                }
                vbios_c
            }
        }
    }

    /// Logs the board-power sample route, channel mask, total and per-channel raw
    /// values once per `(path, mask)` change: `nv_rs_bringup_note` is one `dev_info`.
    ///
    /// `0x4c47_0280` = `(pmgr_load_status << 8) | path`, `0x4c47_0281` =
    /// `(mask << 24) | total_mw` (the mask needs bits above a 250 W total), and
    /// `0x4c47_0282 + ch` = `((volt_uv / 1000) << 16) | curr_ma` per active channel.
    fn note_pmgr_sample_once(
        &mut self,
        io: &PmuIo<'_, '_>,
        path: u32,
        total_mw: u32,
        with_channels: bool,
    ) {
        let mask = self.cfg.ina3221.channel_mask();
        if self.last_power_path == path && self.last_power_mask == mask {
            return;
        }
        self.last_power_path = path;
        self.last_power_mask = mask;
        io.note(0x4c47_0280, (self.pmgr_load_status << 8) | path);
        io.note(0x4c47_0281, (mask << 24) | total_mw);
        if !with_channels {
            return;
        }
        let Ok(rpc) = <&[u8; pmu_pmgr::RPC_SIZE_PWR_MONITOR_GET_STATUS]>::try_from(
            self.pwr_mon_status.bytes(),
        ) else {
            return;
        };
        for ch in 0..3 {
            if self.cfg.ina3221.shunt_mohm[ch] == 0 {
                continue;
            }
            if let Some(r) = pmu_pmgr::parse_pwr_channel_status(rpc, ch) {
                io.note(
                    0x4c47_0282 + ch as u32,
                    ((r.volt_avg_uv / 1000).min(0xffff) << 16) | (r.curr_avg_ma & 0xffff),
                );
            }
        }
    }

    #[inline(never)]
    fn effective_voltage_cap_uv(&mut self, io: &PmuIo<'_, '_>) -> u32 {
        let pci = io.aperture.guard.pci_token();
        let stock_uv = self.vrel_uv.min(gp10x_boost3::MAX_BOOST3_VOLTAGE_UV);
        let Some((raw_mv, from_map)) = crate::adapter_start::effective_gp10x_boost3_max_mv_raw(
            pci,
            &mut self.last_volt_map_warn_gen,
        ) else {
            self.last_applied_max_mv = 0;
            return stock_uv;
        };
        // Against the live rated voltage, which the curve refresh moves with temperature: a
        // ceiling the rated point has risen above is not enforced (the governor never goes
        // below rated), so it must be reported as invalid rather than as applied.
        let rated = self.rated_point();
        let rated_uv = rated.rail.target_uv;
        match gp10x_boost3::resolve_voltage_cap_uv(self.vrel_uv, rated_uv, raw_mv) {
            Ok(eff_uv) => {
                self.last_invalid_max_mv = 0;
                if raw_mv != 0 {
                    if self.last_applied_max_mv != raw_mv {
                        self.last_applied_max_mv = raw_mv;
                        let cap_idx = self.ladder().cap_index_for_voltage(eff_uv);
                        let top = self.ladder().get(cap_idx).unwrap_or(rated);
                        io.note(0x4c47_027d, eff_uv);
                        // SAFETY: the live register guard keeps `pci` valid for
                        // this call; the helper only logs through the device.
                        unsafe {
                            nv_rs_gp10x_boost3_max_mv_applied_log(
                                pci,
                                raw_mv,
                                top.clocks.gpc_khz / 2000,
                                top.rail.target_uv / 1000,
                            );
                        }
                    }
                } else {
                    self.last_applied_max_mv = 0;
                }
                eff_uv
            }
            Err(_) => {
                self.last_applied_max_mv = 0;
                if self.last_invalid_max_mv != raw_mv {
                    self.last_invalid_max_mv = raw_mv;
                    io.note(0x4c47_027c, raw_mv);
                    // SAFETY: the live register guard keeps `pci` valid for this
                    // call; the helper only logs through the device.
                    unsafe {
                        nv_rs_gp10x_boost3_max_mv_invalid_log(
                            pci,
                            from_map,
                            raw_mv,
                            rated_uv.div_ceil(1000),
                            gp10x_boost3::MAX_BOOST3_VOLTAGE_MV,
                        );
                    }
                }
                stock_uv
            }
        }
    }
}

struct ClockGroup {
    class: u8,
    offset: u32,
    bytes: usize,
    scratch: usize,
}

const CLOCK_GROUPS: [ClockGroup; 6] = [
    ClockGroup {
        class: 1,
        offset: 0x079d30,
        bytes: gp107_clock_domains::GROUP_BYTES,
        scratch: 0x190,
    },
    ClockGroup {
        class: 2,
        offset: 0x07f3f0,
        bytes: gp107_clock_programs::GROUP_BYTES,
        scratch: 0xb0,
    },
    ClockGroup {
        class: 3,
        offset: 0x079500,
        bytes: gp107_clock_vin::GROUP_BYTES,
        scratch: 0x40,
    },
    ClockGroup {
        class: 4,
        offset: 0x07ebc0,
        bytes: gp107_clock_fll::GROUP_BYTES,
        scratch: 0x40,
    },
    ClockGroup {
        class: 5,
        offset: 0x08a370,
        bytes: gp107_clock_points::GROUP_BYTES,
        scratch: 0x110,
    },
    ClockGroup {
        class: 6,
        offset: 0x07cfa0,
        bytes: gp107_clock_control::GROUP_BYTES,
        scratch: 0xe0,
    },
];

const VFE_GROUPS: [ClockGroup; 2] = [
    ClockGroup {
        class: 0x19,
        offset: 0x1a23b0,
        bytes: gp107_clock_vfe::VARIABLE_GROUP_BYTES,
        scratch: 0x1e0,
    },
    ClockGroup {
        class: 0x1a,
        offset: 0x15a2a0,
        bytes: gp107_clock_vfe::EQUATION_GROUP_BYTES,
        scratch: 0x110,
    },
];

const THERMAL_GROUPS: [ClockGroup; 2] = [
    ClockGroup {
        class: 0x22,
        offset: 0x03c4b0,
        bytes: gp107_clock_thermal::DEVICE_GROUP_BYTES,
        scratch: 0x20,
    },
    ClockGroup {
        class: 0x23,
        offset: 0x0394b0,
        bytes: gp107_clock_thermal::CHANNEL_GROUP_BYTES,
        scratch: 0x30,
    },
];

impl BoardGroups {
    fn from_image(
        image: ImageBuffer,
        fuses: &gp107_clock_vin::Fuses,
        gp102: bool,
        boost3_delta_khz: i32,
        disabled_gpcs: u32,
    ) -> Result<Self, i32> {
        let mut voltage = ImageBuffer::allocate(gp107_voltage::GROUP_BYTES)?;
        gp107_voltage::serialize_groups(image.bytes(), voltage.bytes_mut()).map_err(errno)?;
        let clock = ClockBoard {
            groups: Self::make_clock_groups(image.bytes(), fuses, boost3_delta_khz, disabled_gpcs)?,
            rom: image,
        };
        Ok(Self {
            voltage,
            clock,
            gp102,
        })
    }

    pub(super) fn is_gp102(&self) -> bool {
        self.gp102
    }

    /// Read the board's own legacy image from ACPI before locking its BAR.
    #[inline(never)]
    pub(super) unsafe fn from_board_rom(
        pci: *mut c_void,
        fuses: &gp107_clock_vin::Fuses,
        gp102: bool,
        disabled_gpcs: u32,
    ) -> Result<Self, i32> {
        // SAFETY: this unsafe function's caller guarantees `pci` is a live
        // `struct nv_rs_pci` token for the duration of the call; the ROM reader
        // only queries it and copies into freshly owned buffers.
        unsafe {
            let image = Self::acquire_board_rom(pci)?;
            let mut voltage = ImageBuffer::allocate(gp107_voltage::GROUP_BYTES)?;
            gp107_voltage::serialize_groups(image.bytes(), voltage.bytes_mut()).map_err(errno)?;
            gp107_voltage::ThermalVid::from_groups(voltage.bytes()).map_err(errno)?;
            let clock = ClockBoard {
                groups: Self::make_clock_groups(image.bytes(), fuses, 0, disabled_gpcs)?,
                rom: image,
            };
            Ok(Self {
                voltage,
                clock,
                gp102,
            })
        }
    }

    /// Read the board VBIOS from BAR0 PROM (0x300000..0x340000) and assemble its
    /// runtime image (skipping UEFI 0x03) when ACPI `_ROM` is unavailable.
    #[inline(never)]
    pub(super) fn from_prom(
        guard: &mut LockedGpuRegisters,
        fuses: &gp107_clock_vin::Fuses,
        disabled_gpcs: u32,
    ) -> Result<Self, i32> {
        let mut raw = ImageBuffer::allocate(PROM_BYTES)?;
        for (index, chunk) in raw.bytes_mut().chunks_exact_mut(4).enumerate() {
            let word = guard.read(PROM_BASE + (index as u32) * 4)?;
            nv_rs_core::le::idx::put_u32_opaque(chunk, 0, word);
        }
        let mut assembled = ImageBuffer::allocate(PROM_BYTES)?;
        let len = gp107_voltage::assemble_prom_image(raw.bytes(), assembled.bytes_mut())
            .map_err(errno)?;
        drop(raw);
        let mut image = ImageBuffer::allocate(len)?;
        nv_rs_core::le::idx::copy(image.bytes_mut(), &assembled.bytes()[..len]);
        drop(assembled);
        // SAFETY: `nv_rs_gp10x_boost3` reads the module parameter with
        // `READ_ONCE` and takes no pointers, locks, or preconditions.
        let boost3_delta_khz =
            if gp10x_boost3::Boost3Mode::from_param(unsafe { nv_rs_gp10x_boost3() }).is_enabled() {
                let boot0 = guard.read(0x0000_0000)?;
                let pci_id = guard.read(gp10x_mclk_p0::PCI_CONFIG_MIRROR)?;
                gp10x_boost3::Boost3VbiosConfig::from_rom(image.bytes(), boot0, pci_id)
                    .map_or(0, |cfg| cfg.factory_delta_khz)
            } else {
                0
            };
        Self::from_image(image, fuses, true, boost3_delta_khz, disabled_gpcs)
    }

    unsafe fn acquire_board_rom(pci: *mut c_void) -> Result<ImageBuffer, i32> {
        // SAFETY: the caller guarantees `pci` is a live `struct nv_rs_pci`
        // token for the duration of the call; `device`, `acpi`, and `copied`
        // are valid stack out-parameters, every `ImageBuffer` passed to the C
        // shims is writable for its full length, and the shims copy into those
        // buffers without retaining any pointer after return.
        unsafe {
            unsafe extern "C" {
                fn nv_rs_board_rom_source(
                    pci: *mut c_void,
                    device: *mut u16,
                    acpi: *mut bool,
                ) -> i32;
                fn nv_rs_board_pci_rom(
                    pci: *mut c_void,
                    dst: *mut u8,
                    capacity: usize,
                    copied: *mut usize,
                ) -> i32;
            }
            let mut device = 0;
            let mut acpi = false;
            let rc = nv_rs_board_rom_source(pci, &mut device, &mut acpi);
            if rc != 0 {
                return Err(rc);
            }
            if acpi {
                let mut header = ImageBuffer::allocate(PAGE as usize)?;
                Self::read_rom(pci, 0, header.bytes_mut())?;
                let size = Self::board_rom_size(header.bytes(), device)?;
                let mut image = ImageBuffer::allocate(size)?;
                for (index, page) in image.bytes_mut().chunks_mut(PAGE as usize).enumerate() {
                    Self::read_rom(pci, index as u32 * PAGE as u32, page)?;
                }
                if Self::board_rom_size(image.bytes(), device)? != size {
                    return Err(-22);
                }
                Ok(image)
            } else {
                let capacity = nv_rs_core::gpu::rom_acpi::CAPACITY;
                let mut image = ImageBuffer::allocate(capacity)?;
                let mut copied = 0;
                let rc =
                    nv_rs_board_pci_rom(pci, image.bytes_mut().as_mut_ptr(), capacity, &mut copied);
                if rc != 0 {
                    return Err(rc);
                }
                let bytes = image.bytes().get(..copied).ok_or(-22)?;
                let size = Self::board_rom_size(bytes, device)?;
                if size > copied {
                    return Err(-22);
                }
                image.size = size;
                Ok(image)
            }
        }
    }

    fn board_rom_size(header: &[u8], device: u16) -> Result<usize, i32> {
        let magic = header.get(..2).ok_or(-22)?;
        if !nv_rs_core::le::idx::eq(magic, &[0x55, 0xaa]) {
            return Err(-22);
        }
        let offset = header.get(0x18..0x1a).ok_or(-22)?;
        let offset = usize::from(u16::from_le_bytes([offset[0], offset[1]]));
        let pcir = header.get(offset..offset + 0x18).ok_or(-22)?;
        if !nv_rs_core::le::idx::eq(&pcir[..6], b"PCIR\xde\x10")
            || u16::from_le_bytes([pcir[6], pcir[7]]) != device
            || pcir[0x14] != 0
        {
            return Err(-95);
        }
        let size = usize::from(u16::from_le_bytes([pcir[0x10], pcir[0x11]])) * 512;
        if !(PAGE as usize..=nv_rs_core::gpu::rom_acpi::CAPACITY).contains(&size)
            || offset + 0x18 > size
        {
            return Err(-22);
        }
        Ok(size)
    }

    #[inline(never)]
    fn make_clock_groups(
        rom: &[u8],
        fuses: &gp107_clock_vin::Fuses,
        boost3_delta_khz: i32,
        disabled_gpcs: u32,
    ) -> Result<ImageBuffer, i32> {
        let domains = gp107_clock_domains::ClockDomains::from_rom(rom).map_err(errno)?;
        let programs = gp107_clock_programs::ClockPrograms::from_rom(rom).map_err(errno)?;
        let vfe_bytes = VFE_GROUPS.iter().map(|group| group.bytes).sum();
        let thermal_bytes = THERMAL_GROUPS.iter().map(|group| group.bytes).sum();
        let clock_bytes: usize = CLOCK_GROUPS.iter().map(|group| group.bytes).sum();
        let mut groups = ImageBuffer::allocate(vfe_bytes + thermal_bytes + clock_bytes)?;
        let (vfe, rest) = groups.bytes_mut().split_at_mut(vfe_bytes);
        let (thermal, mut rest) = rest.split_at_mut(thermal_bytes);
        Self::make_vfe_groups(rom, &programs, vfe)?;
        Self::make_thermal_groups(rom, thermal)?;
        for group in &CLOCK_GROUPS {
            let (payload, tail) = rest.split_at_mut(group.bytes);
            rest = tail;
            match group.class {
                1 => domains.serialize_group_with_gpc_delta(payload, boost3_delta_khz),
                2 => programs.serialize_group(&domains, gp107_clock_fll::LUT_POINTS, payload),
                3 => gp107_clock_vin::serialize_group(rom, fuses, payload),
                4 => {
                    gp107_clock_fll::serialize_group(rom, &domains, payload).map_err(errno)?;
                    for (domain, id) in FLL_READBACK {
                        if !gp107_clock_fll::controller_present(id, disabled_gpcs) {
                            continue;
                        }
                        gp107_clock_fll::frequency_scale(payload, domain, Some(id))
                            .map_err(errno)?;
                    }
                    Ok(())
                }
                5 => gp107_clock_points::serialize_group(&programs, &domains, payload),
                6 => gp107_clock_control::serialize_group(rom, &domains, payload),
                _ => Err(INVALID_STATE),
            }
            .map_err(errno)?;
        }
        Ok(groups)
    }

    #[inline(never)]
    fn make_vfe_groups(
        rom: &[u8],
        programs: &gp107_clock_programs::ClockPrograms<'_>,
        groups: &mut [u8],
    ) -> Result<(), i32> {
        let vfe = gp107_clock_vfe::ClockVfe::from_rom(rom).map_err(errno)?;
        programs.validate_vfe(&vfe).map_err(errno)?;
        let (variables, equations) = groups.split_at_mut(gp107_clock_vfe::VARIABLE_GROUP_BYTES);
        // Variable dependencies walk the complete equation graph, rejecting
        // missing or unsupported branch targets before any group is submitted.
        vfe.serialize_variables(variables).map_err(errno)?;
        vfe.serialize_equations(equations).map_err(errno)
    }

    #[inline(never)]
    fn make_thermal_groups(rom: &[u8], groups: &mut [u8]) -> Result<(), i32> {
        let thermal = gp107_clock_thermal::ClockThermal::from_rom(rom).map_err(errno)?;
        let (devices, channels) = groups.split_at_mut(gp107_clock_thermal::DEVICE_GROUP_BYTES);
        thermal.serialize_devices(devices).map_err(errno)?;
        thermal.serialize_channels(channels).map_err(errno)
    }

    unsafe fn read_rom(pci: *mut c_void, offset: u32, bytes: &mut [u8]) -> Result<(), i32> {
        // SAFETY: the caller guarantees `pci` is a live `struct nv_rs_pci`
        // token and passes an exclusively borrowed writable slice as `bytes`;
        // its exact length is passed to `nv_rs_rom_acpi_read`, which copies at
        // most that many bytes into the slice and retains no pointer.
        unsafe {
            unsafe extern "C" {
                fn nv_rs_rom_acpi_read(
                    pci: *mut c_void,
                    offset: u32,
                    bytes: u32,
                    destination: *mut c_void,
                    status: *mut u32,
                ) -> i32;
            }
            let mut result = IO_ERROR.0;
            let error = nv_rs_rom_acpi_read(
                pci,
                offset,
                bytes.len() as u32,
                bytes.as_mut_ptr().cast(),
                &mut result,
            );
            if error != 0 {
                return Err(error);
            }
            if result == NvStatus::OK.0 {
                Ok(())
            } else {
                Err(errno(NvStatus(result)))
            }
        }
    }

    #[inline(never)]
    fn try_load_fan(
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
        rom: &[u8],
        dry_run: bool,
        fan_loaded: &mut bool,
    ) -> Result<bool, NvStatus> {
        let pci_id = io.register(gp10x_mclk_p0::PCI_CONFIG_MIRROR)?;
        let pwm_cfg0 = io.register(gp10x_fan::PWM_CONFIG_REG)?;
        let therm_ref = io.register(gp10x_fan::THERM_REF_REG)?;
        let mut tables = match gp10x_fan::FanTables::from_rom(rom, pci_id, pwm_cfg0, therm_ref) {
            Ok(tables) => tables,
            Err(reason) => {
                io.note(0x4c47_0220, reason as u32);
                return Ok(false);
            }
        };
        let pci = io.aperture.guard.pci_token();
        let applied_curve = match crate::adapter_start::effective_gp10x_fan_curve(pci) {
            // Refused for a VBIOS policy with a knot above the fit horizon: the VBIOS curve
            // is uploaded and reported as such.
            Ok(Some(curve)) if !tables.apply_custom_curve(&curve) => {
                io.note(0x4c47_0234, 0);
                None
            }
            Ok(Some(curve)) => {
                let eff = tables.effective_curve();
                let tj_mid_c = ((eff.tj_mid_24_8 + 128) >> 8).clamp(0, 255) as u32;
                let mid_pct = eff.eval_pwm_pct(tj_mid_c as u8);
                io.note(
                    0x4c47_0228,
                    (u32::from(eff.pwm_min_pct) << 16) | (tj_mid_c << 8) | u32::from(mid_pct),
                );
                Some(curve)
            }
            Ok(None) => None,
            Err((err, from_map)) => {
                io.note(0x4c47_0227, (err as u32) | if from_map { 0x100 } else { 0 });
                None
            }
        };
        let mut info = gp10x_fan::FanCurveInfo::zeroed();
        tables
            .effective_curve()
            .fill_summary_info(applied_curve.as_ref(), &mut info);
        let info = &info;
        io.log_fan_curve_effective(dry_run, info);

        let mut cooler = ImageBuffer::allocate(gp10x_fan::COOLER_GROUP_BYTES)
            .map_err(|_| NvStatus::INSUFFICIENT_RESOURCES)?;
        let mut policy = ImageBuffer::allocate(gp10x_fan::POLICY_GROUP_BYTES)
            .map_err(|_| NvStatus::INSUFFICIENT_RESOURCES)?;
        tables.serialize_cooler(cooler.bytes_mut())?;
        tables.serialize_policy(policy.bytes_mut())?;

        if dry_run {
            io.log_fan_dry_run(
                pci_id,
                pwm_cfg0,
                therm_ref,
                gp10x_fan::CLASS_COOLER,
                gp10x_fan::COOLER_SURFACE_OFFSET,
                cooler.bytes(),
            );
            io.log_fan_dry_run(
                pci_id,
                pwm_cfg0,
                therm_ref,
                gp10x_fan::CLASS_POLICY,
                gp10x_fan::POLICY_SURFACE_OFFSET,
                policy.bytes(),
            );
            return Ok(false);
        }

        if let Err(status) = Self::upload_group(
            io,
            transport,
            gp10x_fan::UNIT_FAN,
            gp10x_fan::CLASS_COOLER,
            gp10x_fan::COOLER_SURFACE_OFFSET,
            gp10x_fan::COOLER_SCRATCH_BYTES,
            cooler.bytes(),
            0x4c47_0221,
        ) {
            return if transport.has_failed() {
                Err(status)
            } else {
                Ok(false)
            };
        }
        if let Err(status) = Self::upload_group(
            io,
            transport,
            gp10x_fan::UNIT_FAN,
            gp10x_fan::CLASS_POLICY,
            gp10x_fan::POLICY_SURFACE_OFFSET,
            gp10x_fan::POLICY_SCRATCH_BYTES,
            policy.bytes(),
            0x4c47_0222,
        ) {
            return if transport.has_failed() {
                Err(status)
            } else {
                Ok(false)
            };
        }
        let outcome = transport.execute_gp10x_fan_load(io, true);
        let executed = outcome.status;
        if let Ok(status) = executed {
            io.note(0x4c47_0223, status.0);
        }
        // A submitted LOAD whose reply retired before `execute_on` failed (IRQ
        // clear) leaves no transport failure flag. Record it before returning
        // so `release_fan` unloads the policy or stop resets the Falcon.
        // The hwmon summary is published only for an acknowledged OK reply.
        let mut accounting = gp10x_fan::FanLoadAccounting {
            fan_loaded: *fan_loaded,
            reset_on_stop: false,
        };
        let publish = accounting.after_load(
            executed,
            outcome.published,
            transport.last_execute_unanswered(),
            transport.has_failed(),
            outcome.irregular,
        );
        *fan_loaded = accounting.fan_loaded;
        if let Ok(true) = publish {
            crate::rmapi_node::gp10x_publish_fan_curve(pci, Some(info));
        }
        publish
    }

    /// Unloads the fan policy. The hwmon summary is cleared only once the PMU has
    /// acknowledged the unload: until then the uploaded curve may still be running.
    fn unload_fan(
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
    ) -> (Result<(), NvStatus>, bool) {
        let outcome = transport.execute_gp10x_fan_load(io, false);
        let irregular = outcome.irregular;
        let status = match outcome.status {
            Ok(status) => status,
            Err(status) => return (Err(status), irregular),
        };
        io.note(0x4c47_0224, status.0);
        if status != NvStatus::OK {
            return (Err(status), irregular);
        }
        if !irregular {
            crate::rmapi_node::gp10x_publish_fan_curve(io.aperture.guard.pci_token(), None);
        }
        (Ok(()), irregular)
    }

    fn note_fan_pwm(io: &mut PmuIo<'_, '_>, note_div: u32, note_duty: u32) {
        if let Ok(div) = io.register(gp10x_fan::PWM_CONFIG_REG) {
            io.note(note_div, div);
        }
        if let Ok(duty) = io.register(0x10_eb14) {
            io.note(note_duty, duty);
        }
    }

    #[inline(never)]
    fn load_tables(
        &self,
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
        fan_loaded: &mut bool,
    ) -> Result<ClockTables<'_>, NvStatus> {
        let clock = &self.clock;
        let mut rest = clock.groups.bytes();
        for (index, group) in VFE_GROUPS.iter().enumerate() {
            let (payload, tail) = rest.split_at(group.bytes);
            rest = tail;
            Self::upload_group(
                io,
                transport,
                0x13,
                group.class,
                group.offset,
                group.scratch,
                payload,
                0x4c47_0197 + index as u32,
            )?;
        }
        self.load_voltage(io, transport)?;
        for (index, group) in THERMAL_GROUPS.iter().enumerate() {
            let (payload, tail) = rest.split_at(group.bytes);
            rest = tail;
            Self::upload_group(
                io,
                transport,
                0x14,
                group.class,
                group.offset,
                group.scratch,
                payload,
                0x4c47_019f + index as u32,
            )?;
        }
        // SAFETY: `nv_rs_gp10x_fan_pmu` reads the module parameter with
        // `READ_ONCE` and takes no pointers, locks, or preconditions.
        let fan_mode = if self.gp102 {
            gp10x_fan::FanPmuMode::from_param(unsafe { nv_rs_gp10x_fan_pmu() })
        } else {
            gp10x_fan::FanPmuMode::Off
        };
        if fan_mode != gp10x_fan::FanPmuMode::Off {
            // `try_load_fan` updates `fan_loaded` from its accounting: a
            // published LOAD timeout keeps ownership even though it returns
            // `Ok(false)` without publishing the hwmon summary.
            let _ = Self::try_load_fan(
                io,
                transport,
                clock.rom.bytes(),
                fan_mode == gp10x_fan::FanPmuMode::DryRun,
                fan_loaded,
            )?;
        }
        let mut fll = None;
        let mut vf_points = None;
        for group in &CLOCK_GROUPS {
            let (payload, tail) = rest.split_at(group.bytes);
            rest = tail;
            Self::upload_group(
                io,
                transport,
                0x0d,
                group.class,
                group.offset,
                group.scratch,
                payload,
                0x4c47_0190 + u32::from(group.class),
            )?;
            if group.class == 5 {
                Self::load_vin(io, transport)?;
                if self.gp102
                    // SAFETY: `nv_rs_gp10x_boost3` reads the module parameter
                    // with `READ_ONCE` and takes no pointers, locks, or preconditions.
                    && gp10x_boost3::Boost3Mode::from_param(unsafe { nv_rs_gp10x_boost3() })
                        .is_enabled()
                {
                    let boot0 = io.register(0x0000_0000)?;
                    let pci_id = io.register(gp10x_mclk_p0::PCI_CONFIG_MIRROR)?;
                    if gp10x_boost3::gp102_boost3_in_scope(boot0, pci_id) {
                        Self::load_fll(io, transport)?;
                    }
                }
            }
            match group.class {
                4 => fll = Some(payload),
                5 => vf_points = Some(payload),
                _ => {}
            }
        }
        Ok(ClockTables {
            fll: fll.ok_or(INVALID_STATE)?,
            points: vf_points.ok_or(INVALID_STATE)?,
            rom: clock.rom.bytes(),
        })
    }

    #[inline(never)]
    fn note_operating_point(
        io: &PmuIo<'_, '_>,
        rom: &[u8],
        fll: &[u8],
        status: &[u8],
    ) -> Result<OperatingPoint, NvStatus> {
        let point = gp107_clock_transition::boost_operating_point(rom, fll, status)?;
        io.note(0x4c47_01a1, point.clocks.gpc_khz);
        io.note(0x4c47_01a2, point.clocks.xbar_khz);
        io.note(0x4c47_01a3, point.clocks.sys_khz);
        io.note(0x4c47_01a4, point.rail.target_uv);
        io.note(0x4c47_01a5, point.rail.minimum_uv);
        Ok(point)
    }

    fn load_vin(
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
    ) -> Result<(), NvStatus> {
        // GP107's observed CLK_LOAD subtype 2 turns on its VIN devices
        // before PERF starts evaluating the voltage-frequency curve.
        let mut request = [0u8; 0x20];
        request[1] = 0x0d;
        request[2] = 0x0a;
        request[0x10] = 2;
        request[0x14] = 0x18;
        let status = transport.execute(io, &mut request)?;
        io.note(0x4c47_01a9, status.0);
        if status == NvStatus::OK {
            Ok(())
        } else {
            Err(status)
        }
    }

    fn set_fll_requests(
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
        fll: &[u8],
        point: OperatingPoint,
        ascending: bool,
        packet: &mut [u8; gp107_clock_transition::REQUEST_BYTES],
    ) -> Result<(), NvStatus> {
        if let Err(status) = Self::request_fll(io, transport, point, ascending, packet) {
            io.note(
                0x4c47_026c,
                (1u32 << 24) | (u32::from(packet[5]) << 16) | (status.0 & 0xffff),
            );
            return Err(status);
        }
        Self::verify_fll(io, fll, point.clocks, true)
    }

    /// Raises and verifies the GP102 logic rail at the baseline before an ascending
    /// baseline FLL request from a deep park (voltage before frequency). The FLL
    /// readback stays in `lower_gp102_rail`, after the clocks are back at the baseline.
    #[inline(never)]
    fn raise_baseline_rail(
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
        vid: &gp107_voltage::ThermalVid,
        baseline: LogicRail,
        packet_buf: &mut ImageBuffer,
        gp102: bool,
    ) -> Result<(), NvStatus> {
        let packet: &mut [u8; gp107_clock_transition::REQUEST_BYTES] = packet_buf
            .bytes_mut()
            .try_into()
            .map_err(|_| INVALID_STATE)?;
        let mut voltage_set = false;
        let duty = Self::set_verified_voltage(
            io,
            transport,
            vid,
            baseline,
            packet,
            &mut voltage_set,
            gp102,
        )?;
        io.note(0x4c47_01a8, duty);
        Ok(())
    }

    /// Lowers the GP102 logic rail to the baseline, the last step of a restore. The FLLs are
    /// read back at the baseline clocks first, also when this call did not restore them
    /// (an earlier attempt did, or the raise failed before its FLL request), as the GP107
    /// restore does: the rail never drops under clocks that are not shown to be at baseline.
    #[inline(never)]
    fn lower_gp102_rail(
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
        fll: &[u8],
        vid: &gp107_voltage::ThermalVid,
        baseline: OperatingPoint,
        packet_buf: &mut ImageBuffer,
    ) -> Result<(), NvStatus> {
        Self::verify_fll(io, fll, baseline.clocks, true)
            .inspect_err(|status| io.note(0x4c47_01b9, status.0))?;
        let packet: &mut [u8; gp107_clock_transition::REQUEST_BYTES] = packet_buf
            .bytes_mut()
            .try_into()
            .map_err(|_| INVALID_STATE)?;
        // The caller's flags already track the rail; this request keeps its own record.
        let mut voltage_set = false;
        let duty = Self::set_verified_voltage(
            io,
            transport,
            vid,
            baseline.rail,
            packet,
            &mut voltage_set,
            true,
        )?;
        io.note(0x4c47_01a8, duty);
        Ok(())
    }

    fn load_fll(
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
    ) -> Result<(), NvStatus> {
        // Stock GP102 CLK_LOAD subtype 4 loads FLL LUTs right after VIN load (mmiotrace L800878).
        let mut request = gp10x_boost3::build_clk_load_fll_rpc();
        let status = transport.execute(io, &mut request)?;
        io.note(0x4c47_0266, status.0);
        if status == NvStatus::OK {
            Ok(())
        } else {
            Err(status)
        }
    }

    #[inline(never)]
    fn request_fll(
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
        point: OperatingPoint,
        ascending: bool,
        packet: &mut [u8; gp107_clock_transition::REQUEST_BYTES],
    ) -> Result<(), NvStatus> {
        point
            .clocks
            .clock_request(point.rail, ascending, packet)
            .inspect_err(|status| io.note(0x4c47_01c6, status.0))?;
        let status = transport
            .execute(io, packet)
            .inspect_err(|status| io.note(0x4c47_01b8, status.0))?;
        if !ascending && status != NvStatus::OK {
            io.note(0x4c47_01c7, status.0);
        }
        if status == NvStatus::OK {
            Ok(())
        } else {
            Err(status)
        }
    }

    #[inline(never)]
    fn verify_fll(
        io: &mut PmuIo<'_, '_>,
        fll: &[u8],
        expected: FllClocks,
        gp102: bool,
    ) -> Result<(), NvStatus> {
        let start = io.clock.monotonic_ns();
        loop {
            let observed = Self::read_fll_requests(io, fll, gp102);
            if observed == Ok(expected) {
                return Ok(());
            }
            if io.clock.monotonic_ns().wrapping_sub(start) >= DEADLINE_NS {
                if gp102 {
                    io.note(
                        0x4c47_026c,
                        (4u32 << 24) | (pmu_ls_start::TIMEOUT.0 & 0xffff),
                    );
                }
                return match observed {
                    Ok(clocks) => {
                        io.note(0x4c47_01c0, expected.gpc_khz);
                        io.note(0x4c47_01c1, clocks.gpc_khz);
                        io.note(0x4c47_01c2, expected.xbar_khz);
                        io.note(0x4c47_01c3, clocks.xbar_khz);
                        io.note(0x4c47_01c4, expected.sys_khz);
                        io.note(0x4c47_01c5, clocks.sys_khz);
                        Err(pmu_ls_start::TIMEOUT)
                    }
                    Err(status) => Err(status),
                };
            }
            // SAFETY: `verify_fll` runs from the PMU runtime service in
            // sleepable process/kthread context, never from an IRQ or atomic
            // section; `nv_rs_os_schedule_tick` only yields the current task
            // for one tick.
            unsafe { nv_rs_os_schedule_tick() };
        }
    }

    #[inline(never)]
    fn read_fll_requests(
        io: &mut PmuIo<'_, '_>,
        fll: &[u8],
        gp102: bool,
    ) -> Result<FllClocks, NvStatus> {
        let read_with_scale = |io: &mut PmuIo<'_, '_>, scale: gp107_clock_fll::FllScale, base| {
            let control = super::read_pri_status(io.aperture.guard, base).map_err(|_| IO_ERROR)?;
            let request =
                super::read_pri_status(io.aperture.guard, base + 0x58).map_err(|_| IO_ERROR)?;
            let coefficient = ((request >> 4) & 0x1ff) as u16;
            let required = if gp102 { 1 } else { FLL_LOCK_ENABLED };
            if control & required != required
                || coefficient == 0
                || !matches!((request >> 2) & 3, 1 | 3)
            {
                return Err(INVALID_STATE);
            }
            scale
                .coefficient_mhz(coefficient)
                .checked_mul(1000)
                .ok_or(INVALID_STATE)
        };
        let disabled_gpcs =
            super::read_pri_status(io.aperture.guard, gp107_clock_fll::GPC_DISABLE_FUSE)
                .map_err(|_| IO_ERROR)?;
        let mut gpc_khz = None;
        for &(domain, id, base) in &FLL_CONTROLLERS[..6] {
            if !fll_controller_active(gp102, id, disabled_gpcs) {
                continue;
            }
            let scale = gp107_clock_fll::frequency_scale(fll, domain, Some(id))?;
            let khz = read_with_scale(io, scale, base)?;
            if gpc_khz.is_some_and(|prev| prev != khz) {
                return Err(INVALID_STATE);
            }
            gpc_khz = Some(khz);
        }
        let gpc_khz = gpc_khz.ok_or(INVALID_STATE)?;
        let xbar_scale = gp107_clock_fll::frequency_scale(fll, XBAR2CLK, Some(2))?;
        let xbar_khz = read_with_scale(io, xbar_scale, FLL_CONTROLLERS[6].2)?;
        let sys_scale = gp107_clock_fll::frequency_scale(fll, SYS2CLK, Some(0))?;
        Ok(FllClocks {
            gpc_khz,
            xbar_khz,
            sys_khz: read_with_scale(io, sys_scale, FLL_CONTROLLERS[7].2)?,
        })
    }

    #[inline(never)]
    fn set_verified_voltage(
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
        vid: &gp107_voltage::ThermalVid,
        rail: LogicRail,
        packet: &mut [u8; gp107_clock_transition::REQUEST_BYTES],
        voltage_changed: &mut bool,
        gp102: bool,
    ) -> Result<u32, NvStatus> {
        let duty = vid.expected_duty(rail.target_uv)?;
        Self::set_logic_voltage(io, transport, rail, packet, voltage_changed, gp102)?;
        Self::verify_voltage(io, transport, vid, duty, rail.target_uv)?;
        // The latched PWM duty establishes when to start the board's analog
        // settling interval. Only then can the caller request the higher FLL.
        // SAFETY: `nv_rs_os_sleep_us` sleeps for an integer microsecond count and
        // holds no pointer or lock contract; the VID settle interval is bounded.
        unsafe { nv_rs_os_sleep_us(vid.settle_us()) };
        Ok(duty)
    }

    #[inline(never)]
    fn verify_voltage(
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
        vid: &gp107_voltage::ThermalVid,
        duty: u32,
        target_uv: u32,
    ) -> Result<(), NvStatus> {
        Self::wait_for_vid(io, vid, duty, target_uv)?;
        if Self::read_logic_voltage(io, transport)? != target_uv {
            return Err(INVALID_STATE);
        }
        Ok(())
    }

    #[inline(never)]
    fn set_logic_voltage(
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
        rail: LogicRail,
        packet: &mut [u8; gp107_clock_transition::REQUEST_BYTES],
        voltage_changed: &mut bool,
        gp102: bool,
    ) -> Result<(), NvStatus> {
        for (step, action) in [(2u32, VoltageAction::Validate), (3u32, VoltageAction::Set)] {
            rail.voltage_request(action, packet)?;
            if matches!(action, VoltageAction::Set) {
                // A lost reply cannot prove that the firmware left the rail unchanged.
                *voltage_changed = true;
            }
            let status = transport
                .execute(io, packet)
                .inspect_err(|status| io.note(0x4c47_01ca, status.0))?;
            if status != NvStatus::OK {
                if gp102 {
                    io.note(
                        0x4c47_026c,
                        (step << 24) | (u32::from(packet[5]) << 16) | (status.0 & 0xffff),
                    );
                }
                return Err(status);
            }
        }
        Ok(())
    }

    fn read_logic_voltage(
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
    ) -> Result<u32, NvStatus> {
        let mut request = pmu_volt::build_volt_rail_get_voltage_rpc(0);
        let status = transport
            .execute(io, &mut request)
            .inspect_err(|status| io.note(0x4c47_01cb, status.0))?;
        if status != NvStatus::OK {
            return Err(status);
        }
        Ok(pmu_volt::parse_volt_rail_get_voltage_reply(&request))
    }

    fn read_vid(
        io: &mut PmuIo<'_, '_>,
        vid: &gp107_voltage::ThermalVid,
    ) -> Result<(u32, u32), NvStatus> {
        let period = io.register(gp107_voltage::VID_PERIOD_REGISTER)?;
        let duty = io.register(gp107_voltage::VID_DUTY_REGISTER)?;
        vid.readback(period, duty)
    }

    fn wait_for_vid(
        io: &mut PmuIo<'_, '_>,
        vid: &gp107_voltage::ThermalVid,
        duty: u32,
        uv: u32,
    ) -> Result<(), NvStatus> {
        let start = io.clock.monotonic_ns();
        loop {
            match Self::read_vid(io, vid) {
                Ok(observed) if observed == (duty, uv) => return Ok(()),
                Err(IO_ERROR) => return Err(IO_ERROR),
                // The PWM trigger can remain set while a new duty is latching.
                _ => {}
            }
            if io.clock.monotonic_ns().wrapping_sub(start) >= DEADLINE_NS {
                return Err(pmu_ls_start::TIMEOUT);
            }
            // SAFETY: the voltage wait runs from the PMU runtime service in
            // sleepable process/kthread context, never from an IRQ or atomic
            // section; `nv_rs_os_schedule_tick` yields one tick.
            unsafe { nv_rs_os_schedule_tick() };
        }
    }

    fn set_vfe_active(
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
        enabled: bool,
    ) -> Result<(), NvStatus> {
        // _nv050799rm uses the legacy PERF VFE load RPC. The Falcon runs
        // 0x26e39 synchronously on enable to refresh the initial VF curve.
        let mut request = [0u8; 0x14];
        request[1] = 0x13;
        request[2] = 2;
        request[0x10] = u8::from(enabled);
        let result = transport.execute(io, &mut request);
        let observed = match result {
            Ok(status) | Err(status) => status,
        };
        io.note(if enabled { 0x4c47_0199 } else { 0x4c47_019c }, observed.0);
        let status = result?;
        if status == NvStatus::OK {
            Ok(())
        } else {
            Err(status)
        }
    }

    #[inline(never)]
    fn read_clock_curve(
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
        surface: &mut [u8],
    ) -> Result<(), NvStatus> {
        Self::read_clock_curve_ex(io, transport, surface, true)
    }

    fn read_clock_curve_ex(
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
        surface: &mut [u8],
        verbose: bool,
    ) -> Result<(), NvStatus> {
        use pmu_fbq::{Io, Queue};
        const OFFSET: u32 = 0x0b8c50;
        let count = u16::from_le_bytes([surface[4], surface[5]]);
        if count == 0 {
            return Err(INVALID_STATE);
        }
        io.surface_write(OFFSET, surface)?;
        // _nv012207rm selects copy-out for the separate class 05 status
        // surface. The request header carries the SET group's object mask.
        let mut request = pmu_volt::build_volt_boardobjgrp_set_rpc(5);
        request[1] = 0x0d;
        request[0x11] = 1;
        let status = transport.execute_with_scratch(io, Queue::Low, &mut request, 0x110)?;
        if verbose || status != NvStatus::OK {
            io.note(0x4c47_019a, status.0);
        }
        if status != NvStatus::OK {
            return Err(status);
        }
        // Read only the populated header + `count` records instead of the full
        // 2048-slot window: the board carries ~92 points of 0xa0 bytes, and
        // reading the whole 0x50110-byte window through BAR2 with the RM lock
        // held blocks every client for 50-63 ms once a second.
        const HEADER_BYTES: usize = 0x110;
        const RECORD_BYTES: usize = 0xa0;
        let read_bytes = HEADER_BYTES + usize::from(count) * RECORD_BYTES;
        if read_bytes > surface.len() {
            return Err(INVALID_STATE);
        }
        io.surface_read(OFFSET, &mut surface[..read_bytes])?;
        for index in 0..usize::from(count) {
            gp107_clock_points::evaluated_point(surface, index)?;
        }
        if verbose {
            io.note(0x4c47_019b, u32::from(count));
            let first = gp107_clock_points::evaluated_point(surface, 0)?;
            io.note(0x4c47_019d, u32::from(first.frequency_mhz));
            io.note(0x4c47_019e, first.voltage_uv);
        }
        Ok(())
    }

    #[inline(never)]
    fn upload_group(
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
        unit: u8,
        class: u8,
        offset: u32,
        scratch: usize,
        group: &[u8],
        note: u32,
    ) -> Result<(), NvStatus> {
        use pmu_fbq::{Io, Queue};
        io.surface_write(offset, group)?;
        // All Pascal board-object units use the _nv012207rm envelope.
        let mut request = pmu_volt::build_volt_boardobjgrp_set_rpc(class);
        request[1] = unit;
        let status = transport.execute_with_scratch(io, Queue::Low, &mut request, scratch)?;
        io.note(note, status.0);
        if status == NvStatus::OK {
            Ok(())
        } else {
            Err(status)
        }
    }

    #[inline(never)]
    fn load_voltage(
        &self,
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
    ) -> Result<(), NvStatus> {
        let mut bytes = self.voltage.bytes();
        // GP107's _nv060941rm, _nv060968rm and _nv060945rm submit these
        // three group commands and their scratch sizes before VOLT_LOAD.
        for (index, (class, offset, size, scratch)) in [
            (0x13, 0x1e4b50, gp107_voltage::DEVICE_GROUP_BYTES, 0x40),
            (0x12, 0x1e5770, gp107_voltage::RAIL_GROUP_BYTES, 0x50),
            (0x14, 0x1e5360, gp107_voltage::POLICY_GROUP_BYTES, 0x20),
        ]
        .into_iter()
        .enumerate()
        {
            let (group, rest) = bytes.split_at(size);
            bytes = rest;
            Self::upload_group(
                io,
                transport,
                0x0e,
                class,
                offset,
                scratch,
                group,
                0x4c47_018b + index as u32,
            )?;
        }
        let mut load = pmu_volt::build_volt_load_rpc();
        let result = transport.execute(io, &mut load);
        let observed = match result {
            Ok(status) | Err(status) => status,
        };
        io.note(0x4c47_018e, observed.0);
        let status = result?;
        if status != NvStatus::OK {
            return Err(status);
        }
        let read = Self::read_logic_voltage(io, transport);
        io.note(
            0x4c47_018f,
            read.as_ref().err().map_or(0, |status| status.0),
        );
        let uv = read?;
        io.note(0x4c47_0190, uv);
        if uv == 0 {
            Err(INVALID_STATE)
        } else {
            Ok(())
        }
    }
}

pub(super) struct Session {
    framebuffer: Framebuffer,
    transport: pmu_fbq::Transport,
    gating: [u32; GATING_REGISTERS.len()],
    reset_on_stop: bool,
    bootstrap_only: bool,
    fan_loaded: bool,
    pmgr: gp10x_boost3::PmgrOwnership,
}

pub(super) struct SessionStorage(ImageBuffer);

impl SessionStorage {
    #[inline(never)]
    pub(super) fn allocate(framebuffer: Framebuffer) -> Result<Self, i32> {
        let storage = ImageBuffer::allocate(core::mem::size_of::<Session>())?;
        let session = core::mem::ManuallyDrop::new(Session::new(framebuffer));
        // SAFETY: `storage` is a fresh, exclusively owned allocation aligned and
        // sized for `Session`; `session` is a ManuallyDrop source, so the copy
        // moves ownership into the allocation exactly once and the source is not
        // dropped.
        unsafe {
            unsafe extern "C" {
                fn nv_rs_copy_owned(destination: *mut c_void, source: *const c_void, bytes: usize);
            }
            nv_rs_copy_owned(
                storage.ptr.as_ptr().cast(),
                (&*session as *const Session).cast(),
                core::mem::size_of::<Session>(),
            );
        }
        Ok(Self(storage))
    }

    pub(super) fn get(&mut self) -> &mut Session {
        // SAFETY: `allocate` initialized the `Session` in the exclusive storage;
        // `&mut self` guarantees no other reference exists for this borrow.
        unsafe { &mut *self.0.ptr.cast::<Session>().as_ptr() }
    }
}

impl Drop for SessionStorage {
    fn drop(&mut self) {
        // SAFETY: the storage holds one initialized `Session`; dropping it here
        // runs its destructor once before `ImageBuffer` frees the memory.
        unsafe { core::ptr::drop_in_place(self.get()) };
    }
}

impl Session {
    pub(super) fn new(framebuffer: Framebuffer) -> Self {
        Self {
            framebuffer,
            transport: pmu_fbq::Transport::for_gp107(),
            gating: [0; GATING_REGISTERS.len()],
            reset_on_stop: false,
            bootstrap_only: false,
            fan_loaded: false,
            pmgr: gp10x_boost3::PmgrOwnership::Unloaded,
        }
    }

    fn transport_unhealthy(&self) -> bool {
        self.transport.has_failed() || self.transport.has_unretired_reply()
    }

    #[inline(never)]
    pub(super) fn start(
        &mut self,
        aperture: &mut Aperture<'_>,
        bootstrap_only: bool,
    ) -> Result<(), StartError> {
        self.bootstrap_only = bootstrap_only;
        let tables = prepare(aperture, self.framebuffer, &mut self.gating)?;
        let mut io = PmuIo {
            aperture,
            framebuffer: self.framebuffer,
            tables: tables.bytes(),
            saved_gating: self.gating,
            bootstrap_only: self.bootstrap_only,
            clock: LinuxClock,
            quiet_transition: false,
        };
        let result = gp107_pmu_init::start(
            &mut io,
            &inputs(self.framebuffer),
            &mut self.transport,
            // SAFETY: the session start path runs in sleepable process
            // context, never from an IRQ or atomic section;
            // `nv_rs_os_schedule_tick` only yields the current task for one tick.
            || unsafe { nv_rs_os_schedule_tick() },
        );
        let result = match &result {
            Ok(receipt) => {
                io.note(0x4c47_00d1, u32::from(receipt.falcon_value));
                io.register_acr_region(&mut self.transport)
                    .and_then(|()| io.bootstrap_sec2(&mut self.transport))
            }
            Err(error) => Err(*error),
        };
        match result {
            Ok(()) => Ok(()),
            Err(error) => {
                io.note(0x4c47_00d2, error.0);
                io.stop(&mut self.transport, false).map_err(|status| {
                    io.note(0x4c47_00d3, status.0);
                    StartError::Stop(errno(status))
                })?;
                self.transport.shut_down();
                Err(StartError::Init(errno(error)))
            }
        }
    }

    #[inline(never)]
    pub(super) fn start_runtime_clock(
        &mut self,
        aperture: &mut Aperture<'_>,
        board: &BoardGroups,
    ) -> Result<RuntimeClock, StartError> {
        let mut io = PmuIo {
            aperture,
            framebuffer: self.framebuffer,
            tables: &[],
            saved_gating: self.gating,
            bootstrap_only: self.bootstrap_only,
            clock: LinuxClock,
            quiet_transition: false,
        };
        let baseline = read_clock_state(io.aperture.guard, board.is_gp102())
            .map_err(|status| StartError::Init(errno(status)))?;
        let mut vfe_touched = false;
        let result = self.configure_runtime_clock(&mut io, board, &mut vfe_touched);
        match result {
            Ok(clock) => Ok(clock),
            Err(error) => {
                // A policy the PMU did not release stays recorded; `stop` finishes the job.
                self.release_fan(&mut io);
                if self.pmgr.requires_falcon_reset() {
                    self.reset_on_stop = true;
                }
                let cleanup = if vfe_touched && !self.transport.has_failed() {
                    BoardGroups::set_vfe_active(&mut io, &mut self.transport, false)
                } else {
                    Ok(())
                };
                if self.transport_unhealthy() {
                    // The signed transaction checks the saved operating point
                    // after the Falcon is reset and before allowing fallback.
                    self.reset_on_stop = true;
                    io.note(0x4c47_01b5, error as u32);
                    return Err(StartError::Init(error));
                }
                let cleanup =
                    cleanup.and_then(|()| verify_clock_state(io.aperture.guard, &baseline));
                if let Err(status) = cleanup {
                    io.note(0x4c47_01b6, status.0);
                    // Reset the Falcon and let the outer transaction verify its
                    // original clock baseline before releasing the reservation.
                    self.reset_on_stop = true;
                }
                io.note(0x4c47_01b5, error as u32);
                Err(StartError::Init(error))
            }
        }
    }

    #[inline(never)]
    fn configure_runtime_clock(
        &mut self,
        io: &mut PmuIo<'_, '_>,
        board: &BoardGroups,
        vfe_touched: &mut bool,
    ) -> Result<RuntimeClock, i32> {
        let tables = board
            .load_tables(io, &mut self.transport, &mut self.fan_loaded)
            .map_err(errno)?;
        let mut status = ImageBuffer::allocate(gp107_clock_points::STATUS_BYTES)?;
        gp107_clock_points::serialize_status(tables.points, status.bytes_mut()).map_err(errno)?;
        *vfe_touched = true;
        BoardGroups::set_vfe_active(io, &mut self.transport, true).map_err(errno)?;
        self.apply_runtime_clock(io, board, &tables, status)
            .map_err(errno)
    }

    #[inline(never)]
    fn init_pmgr_power(
        &mut self,
        io: &mut PmuIo<'_, '_>,
        ina: gp10x_boost3::Ina3221Config,
    ) -> Result<Boost3PowerSetup, NvStatus> {
        // Upload PMGR I2C_DEVICE (0x2a), PWR_DEVICE (0x27), PWR_CHANNEL (0x28), then PMGR_LOAD.
        // Required on GP102 because NV_PMGR_I2C2_PRIV_LEVEL_MASK (0xd7a8=0xcf) locks I2C port 2
        // writes to the signed LS PMU falcon.
        let mut i2c_buf = ImageBuffer::allocate(gp10x_boost3::PMGR_I2C_DEVICE_BYTES)
            .map_err(|_| NvStatus::INSUFFICIENT_RESOURCES)?;
        gp10x_boost3::serialize_pmgr_i2c_device_group(ina, i2c_buf.bytes_mut())?;
        BoardGroups::upload_group(
            io,
            &mut self.transport,
            gp10x_boost3::UNIT_PMGR,
            gp10x_boost3::PMGR_CLASS_I2C_DEVICE,
            gp10x_boost3::PMGR_I2C_DEVICE_OFFSET,
            gp10x_boost3::PMGR_I2C_DEVICE_SCRATCH,
            i2c_buf.bytes(),
            0x4c47_0270,
        )?;
        drop(i2c_buf);

        let mut pdev_buf = ImageBuffer::allocate(gp10x_boost3::PMGR_PWR_DEVICE_BYTES)
            .map_err(|_| NvStatus::INSUFFICIENT_RESOURCES)?;
        gp10x_boost3::serialize_pmgr_pwr_device_group(ina, pdev_buf.bytes_mut())?;
        BoardGroups::upload_group(
            io,
            &mut self.transport,
            gp10x_boost3::UNIT_PMGR,
            gp10x_boost3::PMGR_CLASS_PWR_DEVICE,
            gp10x_boost3::PMGR_PWR_DEVICE_OFFSET,
            gp10x_boost3::PMGR_PWR_DEVICE_SCRATCH,
            pdev_buf.bytes(),
            0x4c47_0271,
        )?;
        drop(pdev_buf);

        let mut pch_buf = ImageBuffer::allocate(gp10x_boost3::PMGR_PWR_CHANNEL_BYTES)
            .map_err(|_| NvStatus::INSUFFICIENT_RESOURCES)?;
        gp10x_boost3::serialize_pmgr_pwr_channel_group(ina, pch_buf.bytes_mut())?;
        BoardGroups::upload_group(
            io,
            &mut self.transport,
            gp10x_boost3::UNIT_PMGR,
            gp10x_boost3::PMGR_CLASS_PWR_CHANNEL,
            gp10x_boost3::PMGR_PWR_CHANNEL_OFFSET,
            gp10x_boost3::PMGR_PWR_CHANNEL_SCRATCH,
            pch_buf.bytes(),
            0x4c47_0272,
        )?;
        drop(pch_buf);

        // Before PMGR_LOAD: nothing that can fail without a PMU reply may sit between the
        // load and the code that unloads again.
        let mut status_buf = ImageBuffer::allocate(gp10x_boost3::PMGR_PWR_CHANNEL_STATUS_BYTES)
            .map_err(|_| NvStatus::INSUFFICIENT_RESOURCES)?;
        let mut pwr_mon_buf = ImageBuffer::allocate(pmu_pmgr::RPC_SIZE_PWR_MONITOR_GET_STATUS)
            .map_err(|_| NvStatus::INSUFFICIENT_RESOURCES)?;
        let mut load = gp10x_boost3::build_pmgr_load_rpc();
        let outcome = self.transport.execute_outcome(io, &mut load);
        let load_res = outcome.status;
        if let Ok(status) = load_res {
            io.note(0x4c47_0273, status.0);
        }
        let published = outcome.published;
        // A published LOAD that timed out unanswered, or whose reply frame
        // failed MSGQ framing, may still complete in firmware: keep PMGR
        // ownership so teardown unloads it or resets the Falcon instead of
        // skipping PMGR_UNLOAD.
        let unanswered = self.transport.last_execute_unanswered();
        let unhealthy = self.transport_unhealthy();
        self.pmgr.record_load(
            load_res,
            published,
            unanswered,
            unhealthy,
            outcome.irregular,
        )?;

        let acquired_ns = io.clock.monotonic_ns();
        let queried = Self::query_pmgr_power_mw(
            io,
            &mut self.transport,
            ina,
            &mut pwr_mon_buf,
            &mut status_buf,
            false,
            false,
            None,
        );
        let (idle_power_mw, sample_path) = match queried {
            Ok((Some(mw), path)) => (mw, path),
            Ok((None, _)) => {
                let unload_err = self.release_pmgr(io).err().unwrap_or(INVALID_STATE);
                return Err(unload_err);
            }
            Err(err) => {
                let unload_err = self.release_pmgr(io).err().unwrap_or(err);
                return Err(unload_err);
            }
        };
        Ok(Boost3PowerSetup {
            pmgr_status: status_buf,
            pwr_mon_status: pwr_mon_buf,
            idle_power_mw,
            idle_power_acquired_ns: acquired_ns,
            sample_path,
            assume_power_mw: 0,
        })
    }

    /// Asks the PMU to release an active `PMGR` instance (and its INA3221 polling). Only an
    /// acknowledged `PMGR_UNLOAD` clears `pmgr`. A rejected unload, or a transport that cannot
    /// carry one, keeps ownership recorded and sets `reset_on_stop` so `stop()` resets the
    /// Falcon instead of detaching from a PMU that may still run PMGR.
    fn release_pmgr(&mut self, io: &mut PmuIo<'_, '_>) -> Result<(), NvStatus> {
        if !self.pmgr.is_owned() {
            return Ok(());
        }
        let (attempt, irregular) = if self.transport.has_failed() {
            (Err(INVALID_STATE), false)
        } else {
            let outcome = Self::unload_pmgr_power(io, &mut self.transport);
            let attempt = match outcome.status {
                Ok(status) if status == NvStatus::OK => Ok(()),
                Ok(status) => Err(status),
                Err(status) => Err(status),
            };
            (attempt, outcome.irregular)
        };
        let result = self.pmgr.record_unload(attempt, irregular);
        if result.is_err() {
            self.reset_on_stop = true;
        }
        result
    }

    #[inline(never)]
    fn unload_pmgr_power(
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
    ) -> pmu_fbq::ExecuteOutcome {
        let mut unload = gp10x_boost3::build_pmgr_unload_rpc();
        let outcome = transport.execute_outcome(io, &mut unload);
        if let Ok(status) = outcome.status {
            io.note(0x4c47_0275, status.0);
        }
        outcome
    }

    /// Reads one board-power sample. Tries the stock `PMGR` fn `0x08`
    /// (`PWR_MONITOR_GET_STATUS`) first and falls back to the class `0x28` super-surface
    /// `GET_STATUS` query only when firmware rejects fn `0x08` (a non-OK status, never a
    /// timeout: a timeout poisons the transport). `surface_only` skips the rejected query
    /// on later ticks. Returns the total and the route taken.
    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn query_pmgr_power_mw(
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
        ina: gp10x_boost3::Ina3221Config,
        pwr_mon_buf: &mut ImageBuffer,
        status_buf: &mut ImageBuffer,
        surface_only: bool,
        allow_inject: bool,
        inject_56_out: Option<&mut bool>,
    ) -> Result<(Option<u32>, u32), NvStatus> {
        if allow_inject {
            // SAFETY: `nv_rs_gp10x_boost3_inject_fault` reads the module
            // parameter with `READ_ONCE` and takes no pointers, locks, or
            // preconditions.
            let mode = gp10x_boost3::Boost3InjectFault::from_param(unsafe {
                nv_rs_gp10x_boost3_inject_fault()
            });
            match mode {
                gp10x_boost3::Boost3InjectFault::PowerRpcOnce if consume_inject_fault(mode) => {
                    io.note(0x4c47_0274, pmu_fbq::GENERIC.0);
                    io.note(0x4c47_0276, 0xfe);
                    return Err(pmu_fbq::GENERIC);
                }
                gp10x_boost3::Boost3InjectFault::PowerRpcRepeat => {
                    io.note(0x4c47_0274, pmu_fbq::GENERIC.0);
                    io.note(0x4c47_0276, 0xfd);
                    return Err(pmu_fbq::GENERIC);
                }
                gp10x_boost3::Boost3InjectFault::PowerImplausible => {
                    return Ok((None, PMGR_POWER_PATH_PWR_MONITOR_STATUS));
                }
                gp10x_boost3::Boost3InjectFault::PowerRpcAndTransitionNotSupportedOnce
                    if consume_inject_fault(mode) =>
                {
                    if let Some(flag) = inject_56_out {
                        *flag = true;
                    }
                    io.note(0x4c47_0274, pmu_fbq::GENERIC.0);
                    io.note(0x4c47_0276, 0xfc);
                    return Err(pmu_fbq::GENERIC);
                }
                _ => {}
            }
        }
        if !surface_only {
            let rpc: &mut [u8; pmu_pmgr::RPC_SIZE_PWR_MONITOR_GET_STATUS] = pwr_mon_buf
                .bytes_mut()
                .try_into()
                .map_err(|_| INVALID_STATE)?;
            pmu_pmgr::init_pwr_monitor_status_rpc(rpc, ina.channel_mask());
            match transport.execute(io, rpc) {
                Ok(status) if status == NvStatus::OK => {
                    return Ok((
                        gp10x_boost3::parse_pwr_monitor_status_mw(&ina, rpc),
                        PMGR_POWER_PATH_PWR_MONITOR_STATUS,
                    ));
                }
                Ok(status) => {
                    io.note(0x4c47_0274, status.0);
                    io.note(0x4c47_0276, u32::from(rpc[5]) | (u32::from(rpc[4]) << 8));
                }
                Err(error) => return Err(error),
            }
        }
        Self::query_pmgr_power_supersurface(io, transport, ina, status_buf)
            .map(|mw| (mw, PMGR_POWER_PATH_CHANNEL_STATUS))
    }

    /// The class `0x28` super-surface `GET_STATUS` board-power query kept for cards whose
    /// reference trace uses it; tried only when the stock fn `0x08` RPC is rejected.
    #[inline(never)]
    fn query_pmgr_power_supersurface(
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
        ina: gp10x_boost3::Ina3221Config,
        status_buf: &mut ImageBuffer,
    ) -> Result<Option<u32>, NvStatus> {
        use pmu_fbq::{Io, Queue};
        gp10x_boost3::init_pmgr_channel_status_request(ina, status_buf.bytes_mut())?;
        io.surface_write(
            gp10x_boost3::PMGR_PWR_CHANNEL_STATUS_OFFSET,
            status_buf.bytes(),
        )?;
        let mut request =
            pmu_volt::build_volt_boardobjgrp_set_rpc(gp10x_boost3::PMGR_CLASS_PWR_CHANNEL);
        request[1] = gp10x_boost3::UNIT_PMGR;
        request[0x11] = 1; // GET_STATUS (copy-out)
        let status = transport.execute_with_scratch(
            io,
            Queue::Low,
            &mut request,
            gp10x_boost3::PMGR_PWR_CHANNEL_STATUS_SCRATCH,
        )?;
        if status != NvStatus::OK {
            io.note(0x4c47_0274, status.0);
            io.note(
                0x4c47_0276,
                u32::from(request[5]) | (u32::from(request[4]) << 8),
            );
            return Err(status);
        }
        io.surface_read(
            gp10x_boost3::PMGR_PWR_CHANNEL_STATUS_OFFSET,
            status_buf.bytes_mut(),
        )?;
        Ok(gp10x_boost3::parse_pmgr_channel_status_mw(
            ina,
            status_buf.bytes(),
        ))
    }

    #[inline(never)]
    fn try_init_boost3(
        &mut self,
        io: &mut PmuIo<'_, '_>,
        tables: &ClockTables<'_>,
        status: ImageBuffer,
        rated_peak: OperatingPoint,
    ) -> Result<Option<(Boost3Box, Boost3FirstSample)>, NvStatus> {
        // SAFETY: `nv_rs_gp10x_boost3` reads the module parameter with
        // `READ_ONCE` and takes no pointers, locks, or preconditions.
        let mode = gp10x_boost3::Boost3Mode::from_param(unsafe { nv_rs_gp10x_boost3() });
        if !mode.is_enabled() {
            return Ok(None);
        }
        let boot0 = io.register(0x0000_0000)?;
        let pci_id = io.register(gp10x_mclk_p0::PCI_CONFIG_MIRROR)?;
        let cfg = match gp10x_boost3::Boost3VbiosConfig::from_rom(tables.rom, boot0, pci_id) {
            Ok(cfg) => cfg,
            Err(reason) => {
                io.note(0x4c47_0260, reason as u32);
                return Ok(None);
            }
        };
        if cfg.factory_oc_malformed {
            let diag = gp10x_boost3::vbios_table_diag(tables.rom);
            io.note(0x4c47_0286, diag.factory_oc_ptr);
            io.note(0x4c47_0287, diag.factory_oc_header);
            io.note(0x4c47_0288, diag.factory_oc_entry0_lo);
            io.note(0x4c47_0289, diag.factory_oc_entry0_hi);
        }
        let pci = io.aperture.guard.pci_token();
        let mut sm_offset_map_warn_gen = 0u32;
        let (offset_raw, from_map) =
            crate::adapter_start::effective_gp10x_boost3_sm_offset_mhz_raw(
                pci,
                &mut sm_offset_map_warn_gen,
            )
            .unwrap_or((0, false));
        let sm_offset_mhz = match gp10x_boost3::resolve_sm_offset_mhz(offset_raw) {
            Ok(mhz) => mhz,
            Err(bad_mhz) => {
                // SAFETY: `pci` comes from the live `LockedGpuRegisters` guard
                // held across this call, so the token stays valid; the helper
                // only logs through the device and retains nothing.
                unsafe {
                    nv_rs_gp10x_boost3_sm_offset_invalid_log(
                        pci,
                        from_map,
                        bad_mhz,
                        gp10x_boost3::MAX_BOOST3_SM_OFFSET_MHZ,
                    );
                }
                0
            }
        };
        let cfg = gp10x_boost3::Boost3VbiosConfig {
            sm_offset_mhz,
            ..cfg
        };
        if offset_raw != 0 {
            io.note(0x4c47_028a, offset_raw);
            io.note(0x4c47_028b, cfg.gpc2_delta_khz() as u32);
        }
        let power = if mode == gp10x_boost3::Boost3Mode::AssumePower {
            // Workaround (`gp10x_boost3=2`): no PMGR ownership and no INA3221 sample at all.
            // The governor sees a constant assumed board power, so nothing protects the board
            // from drawing more than `gp10x_boost3_assume_mw`.
            // SAFETY: `nv_rs_gp10x_boost3_assume_mw` reads the module
            // parameter with `READ_ONCE` and takes no pointers, locks, or
            // preconditions.
            let raw = unsafe { nv_rs_gp10x_boost3_assume_mw() };
            let assume_power_mw = gp10x_boost3::resolve_assume_power_mw(
                cfg.min_power_mw,
                cfg.rated_power_mw,
                cfg.max_power_mw,
                raw,
            );
            io.note(0x4c47_0285, assume_power_mw);
            Boost3PowerSetup {
                pmgr_status: ImageBuffer::allocate(gp10x_boost3::PMGR_PWR_CHANNEL_STATUS_BYTES)
                    .map_err(|_| NvStatus::INSUFFICIENT_RESOURCES)?,
                pwr_mon_status: ImageBuffer::allocate(pmu_pmgr::RPC_SIZE_PWR_MONITOR_GET_STATUS)
                    .map_err(|_| NvStatus::INSUFFICIENT_RESOURCES)?,
                idle_power_mw: assume_power_mw,
                idle_power_acquired_ns: 0,
                sample_path: 0,
                assume_power_mw,
            }
        } else {
            match self.init_pmgr_power(io, cfg.ina3221) {
                Ok(power) => power,
                Err(err) => {
                    io.note(
                        0x4c47_0260,
                        gp10x_boost3::Boost3Refusal::Ina3221LiveProbe as u32,
                    );
                    self.pmgr
                        .resolve_setup_fallback(self.transport_unhealthy(), err)?;
                    return Ok(None);
                }
            }
        };
        io.note(0x4c47_0261, power.idle_power_mw);
        // PMGR is owned from here on: every exit without a Boost3Box releases it or fails setup.
        let ready = Self::init_boost3_with_pmgr(
            io,
            &mut self.transport,
            tables,
            status,
            rated_peak,
            cfg,
            power,
        );
        match ready {
            Ok(Some(pair)) => Ok(Some(pair)),
            Ok(None) => {
                let unload_err = self.release_pmgr(io).err().unwrap_or(INVALID_STATE);
                self.pmgr
                    .resolve_setup_fallback(self.transport_unhealthy(), unload_err)?;
                Ok(None)
            }
            Err(err) => {
                let _ = self.release_pmgr(io);
                Err(err)
            }
        }
    }

    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn init_boost3_with_pmgr(
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
        tables: &ClockTables<'_>,
        status: ImageBuffer,
        rated_peak: OperatingPoint,
        cfg: gp10x_boost3::Boost3VbiosConfig,
        power: Boost3PowerSetup,
    ) -> Result<Option<(Boost3Box, Boost3FirstSample)>, NvStatus> {
        let mut vfe_set_buf = ImageBuffer::allocate(gp10x_boost3::VFE_MONITOR_SET_BYTES)
            .map_err(|_| NvStatus::INSUFFICIENT_RESOURCES)?;
        let set_arr: &mut [u8; gp10x_boost3::VFE_MONITOR_SET_BYTES] = vfe_set_buf
            .bytes_mut()
            .try_into()
            .map_err(|_| INVALID_STATE)?;
        gp10x_boost3::init_vfe_monitor_set_rpc(set_arr, cfg.rel_vfe_idx);
        let set_status = transport.execute(io, set_arr)?;
        if set_status != NvStatus::OK {
            io.note(
                0x4c47_0260,
                gp10x_boost3::Boost3Refusal::PmuVfeMonitor as u32,
            );
            return if transport.has_failed() {
                Err(set_status)
            } else {
                Ok(None)
            };
        }
        drop(vfe_set_buf);

        let mut vfe_get_buf = ImageBuffer::allocate(gp10x_boost3::VFE_MONITOR_GET_BYTES)
            .map_err(|_| NvStatus::INSUFFICIENT_RESOURCES)?;
        let vrel_uv = match Self::query_vfe_vrel_uv(io, transport, &mut vfe_get_buf) {
            Ok(Some(uv)) => uv,
            Ok(None) => {
                io.note(
                    0x4c47_0260,
                    gp10x_boost3::Boost3Refusal::PmuVfeMonitor as u32,
                );
                return Ok(None);
            }
            Err(err) => {
                io.note(
                    0x4c47_0260,
                    gp10x_boost3::Boost3Refusal::PmuVfeMonitor as u32,
                );
                return if transport.has_failed() {
                    Err(err)
                } else {
                    Ok(None)
                };
            }
        };
        io.note(0x4c47_0262, vrel_uv);

        let ladder_buf = ImageBuffer::allocate(core::mem::size_of::<gp10x_boost3::Boost3Ladder>())
            .map_err(|_| NvStatus::INSUFFICIENT_RESOURCES)?;
        // SAFETY: `ladder_buf` is a fresh, exclusively owned allocation aligned
        // and sized for `Boost3Ladder`; the mutable reference covers only this
        // initialization call and is not held across the move into `Boost3Box`.
        let ladder = unsafe { &mut *ladder_buf.ptr.as_ptr().cast::<gp10x_boost3::Boost3Ladder>() };
        let count = match ladder.populate_from_curve(
            tables.rom,
            tables.fll,
            status.bytes(),
            rated_peak,
            cfg.gpc2_delta_khz(),
            vrel_uv,
        ) {
            Ok(n) if n > ladder.rated_idx() + 1 => n,
            _ => {
                io.note(0x4c47_0260, gp10x_boost3::Boost3Refusal::LadderBuild as u32);
                return Ok(None);
            }
        };
        io.note(0x4c47_0263, count as u32);
        if let Some(top) = ladder.get(count - 1) {
            io.note(0x4c47_0264, top.clocks.gpc_khz);
            io.note(0x4c47_0265, top.rail.target_uv);
        }
        let pci = io.aperture.guard.pci_token();
        let stored_pl = crate::rmapi_node::gp10x_stored_power_limit_mw(pci);
        let init_power_cap_mw = match gp10x_boost3::resolve_power_limit_mw(
            cfg.min_power_mw,
            cfg.rated_power_mw,
            cfg.max_power_mw,
            stored_pl,
        ) {
            Ok(mw) => mw,
            Err(bad_mw) => {
                io.note(0x4c47_0277, bad_mw);
                // SAFETY: `pci` comes from the live register guard held by
                // `io`; the helper only logs through the device and retains
                // nothing.
                unsafe {
                    nv_rs_gp10x_boost3_power_invalid_log(
                        pci,
                        bad_mw,
                        cfg.min_power_mw,
                        cfg.max_power_mw,
                        cfg.rated_power_mw,
                    );
                }
                cfg.rated_power_mw
            }
        };
        let mut b3_box = Boost3Box::new(
            cfg,
            vrel_uv,
            rated_peak,
            ladder_buf,
            status,
            vfe_get_buf,
            power.pmgr_status,
            power.pwr_mon_status,
            power.assume_power_mw,
            power.sample_path == PMGR_POWER_PATH_CHANNEL_STATUS,
            io.clock.monotonic_ns(),
            rated_peak.clocks.gpc_khz,
        )?;
        let _ = b3_box.effective_thermal_target_c(io);
        let _ = b3_box.effective_voltage_cap_uv(io);
        if power.sample_path != 0 {
            b3_box.note_pmgr_sample_once(
                io,
                power.sample_path,
                power.idle_power_mw,
                power.sample_path == PMGR_POWER_PATH_PWR_MONITOR_STATUS,
            );
        }
        let first_sample = Boost3FirstSample {
            power_mw: power.idle_power_mw,
            power_cap_mw: init_power_cap_mw,
            assume_power: power.assume_power_mw != 0,
            acquired_ns: (power.assume_power_mw == 0).then_some(power.idle_power_acquired_ns),
        };
        Ok(Some((b3_box, first_sample)))
    }

    #[inline(never)]
    fn query_vfe_vrel_uv(
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
        vfe_get_buf: &mut ImageBuffer,
    ) -> Result<Option<u32>, NvStatus> {
        let get_arr: &mut [u8; gp10x_boost3::VFE_MONITOR_GET_BYTES] = vfe_get_buf
            .bytes_mut()
            .try_into()
            .map_err(|_| INVALID_STATE)?;
        gp10x_boost3::init_vfe_monitor_get_rpc(get_arr);
        let status = transport.execute(io, get_arr)?;
        if status != NvStatus::OK {
            return Err(status);
        }
        Ok(gp10x_boost3::parse_vfe_monitor_get_uv(get_arr))
    }

    #[inline(never)]
    fn apply_runtime_clock(
        &mut self,
        io: &mut PmuIo<'_, '_>,
        board: &BoardGroups,
        tables: &ClockTables<'_>,
        mut status: ImageBuffer,
    ) -> Result<RuntimeClock, NvStatus> {
        BoardGroups::read_clock_curve(io, &mut self.transport, status.bytes_mut())?;
        let point = BoardGroups::note_operating_point(io, tables.rom, tables.fll, status.bytes())?;
        let vid = gp107_voltage::ThermalVid::from_groups(board.voltage.bytes())?;
        vid.expected_duty(point.rail.target_uv)?;
        let (duty, initial_uv) = BoardGroups::read_vid(io, &vid)?;
        let initial = BoardGroups::read_fll_requests(io, tables.fll, board.gp102)?;
        // GP102 boots in P8 at 0.700 V below the P0 MCLK/video VFE floor (observed on GP102 only).
        if initial_uv != BoardGroups::read_logic_voltage(io, &mut self.transport)?
            || (!board.is_gp102() && initial_uv < point.rail.minimum_uv)
            || initial_uv >= point.rail.target_uv
            || initial.gpc_khz >= point.clocks.gpc_khz
            || initial.xbar_khz > point.clocks.xbar_khz
            || initial.sys_khz > point.clocks.sys_khz
        {
            return Err(INVALID_STATE);
        }
        let baseline = OperatingPoint {
            clocks: initial,
            rail: LogicRail {
                target_uv: initial_uv,
                minimum_uv: initial_uv,
            },
        };
        if vid.expected_duty(initial_uv)? != duty {
            return Err(INVALID_STATE);
        }
        let (vid_period, vid_base_uv, vid_scale_uv) = vid.calibration();
        let levels = gp107_clock_pstate::ClockPstates::from_rom(tables.rom)?;
        let deep_idle_point = if board.is_gp102() {
            match gp107_clock_transition::p8_min_operating_point(
                tables.rom,
                tables.fll,
                baseline,
                status.bytes(),
            ) {
                Ok(point) => {
                    if let Some(point) = point {
                        io.note(0x4c47_02d3, point.rail.target_uv);
                        io.note(0x4c47_02d4, point.rail.minimum_uv);
                    }
                    point
                }
                Err(status) => {
                    io.note(0x4c47_02c5, status.0);
                    None
                }
            }
        } else {
            None
        };
        let video_client = if board.is_gp102() {
            match gp107_clock_transition::p8_video_client(tables.rom) {
                Ok(client) => client,
                Err(status) => {
                    io.note(0x4c47_02e5, status.0);
                    None
                }
            }
        } else {
            None
        };
        let deep_idle_fallback = if board.is_gp102() {
            match gp107_clock_transition::p8_fallback_operating_point(
                tables.rom,
                tables.fll,
                baseline,
                status.bytes(),
            ) {
                Ok(point) => point,
                Err(_) => None,
            }
        } else {
            None
        };
        let deep_idle_divider = if board.is_gp102() {
            match gp107_clock_transition::p8_host_divider_operating_point(
                tables.rom,
                tables.fll,
                baseline,
                status.bytes(),
            ) {
                Ok(point) => point,
                Err(status) => {
                    io.note(0x4c47_02e8, status.0);
                    None
                }
            }
        } else {
            None
        };
        let thermal_hard_latched = board.gp102 && io.aperture.guard.gp10x_thermal_hard_latched();
        let (boost3, first_sample) = if board.gp102 {
            self.try_init_boost3(io, tables, status, point)?.unzip()
        } else {
            (None, None)
        };
        let retained_idle_pcie_gen = io.aperture.guard.retained_idle_pcie_gen();
        let mut clock = RuntimeClock::allocate(
            tables.fll,
            tables.rom,
            vid,
            baseline,
            point,
            levels.highest_target(),
            board.gp102,
            thermal_hard_latched,
            boost3,
            deep_idle_point,
            deep_idle_fallback,
            deep_idle_divider,
            video_client,
            retained_idle_pcie_gen,
        );
        if let Ok(clock) = clock.as_mut() {
            if board.is_gp102() && retained_idle_pcie_gen.is_some() {
                clock.data().hardware.restore_pcie_gen(io);
            }
        }
        if clock.is_err() {
            // The Boost3 state went down with the failed allocation; release PMGR if owned.
            let _ = self.release_pmgr(io);
        }
        if board.gp102 {
            let pci = io.aperture.guard.pci_token();
            if clock.is_ok() {
                crate::rmapi_node::gp10x_publish_vid_calibration(
                    pci,
                    vid_period,
                    vid_base_uv,
                    vid_scale_uv,
                );
                // Only now does a runtime clock own the sample and clear it when it stops.
                if let Some(sample) = first_sample {
                    if sample.assume_power {
                        publish_boost3_live(
                            pci,
                            true,
                            Some(initial_uv),
                            sample.power_mw,
                            sample.power_cap_mw,
                            None,
                        );
                    } else {
                        crate::rmapi_node::gp10x_publish_power_volt(
                            pci,
                            Some(initial_uv),
                            sample.power_mw,
                            sample.power_cap_mw,
                            None,
                            sample.acquired_ns,
                        );
                    }
                }
            } else {
                crate::rmapi_node::gp10x_clear_vid_calibration(pci);
            }
        }
        clock
    }

    #[inline(never)]
    pub(super) fn stop_runtime_clock(
        &mut self,
        aperture: &mut Aperture<'_>,
        clock: &mut RuntimeClock,
    ) -> Result<(), i32> {
        let mut io = PmuIo {
            aperture,
            framebuffer: self.framebuffer,
            tables: &[],
            saved_gating: self.gating,
            bootstrap_only: self.bootstrap_only,
            clock: LinuxClock,
            quiet_transition: false,
        };
        if !clock.data().hardware.gp102 {
            let hardware = &mut clock.data().hardware;
            if let Err(status) = hardware.restore_with_retries(&mut io, &mut self.transport) {
                if !self.transport.has_failed() && !self.transport.has_unretired_reply() {
                    return Err(errno(status));
                }
                // A lost reply may follow a completed transition. Confirm the
                // FLL requests and regulator without issuing another PMU command.
                hardware.verify_baseline_readback(&mut io).map_err(errno)?;
                self.reset_on_stop = true;
                return Ok(());
            }
            if BoardGroups::set_vfe_active(&mut io, &mut self.transport, false).is_err() {
                // The clock and regulator rollback succeeded. Disable VFE by
                // resetting the Falcon if firmware rejects or loses the request.
                self.reset_on_stop = true;
            }
            return Ok(());
        }
        let hardware = &mut clock.data().hardware;
        let latched_before = hardware.mclk_restore_failed;
        let restored = hardware.restore(&mut io, &mut self.transport);
        let pci = io.aperture.guard.pci_token();
        hardware.cancel_idle_park(pci);
        hardware.report_new_mclk_latch(pci, latched_before);
        crate::rmapi_node::gp10x_publish_power_volt(pci, Some(0), 0, 0, None, None);
        crate::rmapi_node::gp10x_clear_vid_calibration(pci);
        let _ = self.release_pmgr(&mut io);
        let restored = if hardware.mclk_restore_failed {
            // Nothing after this lowers the rail: without a last resort the next owner of
            // the GPU inherits boost voltage and possibly DRAM at P0.
            let outcome =
                hardware.teardown_last_resort(&mut io, &mut self.transport, latched_before);
            io.note(0x4c47_01f0, outcome.note());
            if outcome != gp10x_mclk_p0::TeardownOutcome::Restored {
                // DRAM is not shown at P8: leave VFE running with the clocks and the rail.
                return restored.and(Err(INVALID_STATE)).map_err(errno);
            }
            // The last-resort path restores only the baseline FLLs and rail:
            // put the nominal video client clock back now that the rail
            // supports it.
            hardware
                .restore_video_client(&mut io, &mut self.transport)
                .map_err(errno)?;
            // A latched MCLK failure can reject the ordinary restore before it
            // reaches the nominal non-FLL host divider. Put it back now that the
            // baseline rail is supported; a failed restore stays an error.
            hardware.restore_host_divider(&mut io).map_err(errno)?;
            Ok(())
        } else {
            restored
        };
        // A nominal video restore that is refused or unconfirmed keeps the
        // obligation: the baseline readback and the Falcon reset do not restore
        // the video clock controller, so teardown cannot report success.
        if hardware.video_lowered {
            return gp102_teardown_restore_result(restored, hardware.video_lowered).map_err(errno);
        }
        // The readback fallback inside finish_gp102_teardown does not restore
        // the host divider, and neither does the Falcon reset. Confirm and
        // settle the baseline rail first (voltage before frequency), then
        // restore and verify the nominal divider. A failed PMU transport keeps
        // the same obligation: BAR0 baseline readback verifies the baseline
        // FLLs/VID/MCLK without a PMU command before the direct divider write;
        // any failure keeps host_divider_parked set and returns an error.
        match gp102_teardown_divider_restore(
            hardware.host_divider_parked,
            self.transport.has_failed(),
        ) {
            Gp102TeardownDividerRestore::None => {}
            Gp102TeardownDividerRestore::WithTransport => {
                let baseline = hardware.baseline.rail;
                let duty = hardware
                    .vid
                    .expected_duty(baseline.target_uv)
                    .map_err(errno)?;
                BoardGroups::verify_voltage(
                    &mut io,
                    &mut self.transport,
                    &hardware.vid,
                    duty,
                    baseline.target_uv,
                )
                .map_err(errno)?;
                // SAFETY: same call shape as settle_after_rail elsewhere.
                unsafe { nv_rs_os_sleep_us(hardware.vid.settle_us()) };
                hardware.restore_host_divider(&mut io).map_err(errno)?;
            }
            Gp102TeardownDividerRestore::ReadbackThenRestore => {
                hardware.verify_baseline_readback(&mut io).map_err(errno)?;
                // SAFETY: same call shape as settle_after_rail elsewhere.
                unsafe { nv_rs_os_sleep_us(hardware.vid.settle_us()) };
                hardware.restore_host_divider(&mut io).map_err(errno)?;
            }
        }
        // Fail closed if the divider still owes its nominal restore: neither
        // the baseline readback nor the Falcon reset restores it, so a clean
        // teardown cannot drop that obligation for the next owner.
        if hardware.host_divider_parked {
            return Err(errno(INVALID_STATE));
        }
        let mut ctx = (&mut io, &mut self.transport, &*hardware);
        let stop = gp10x_mclk_p0::finish_gp102_teardown(
            &mut ctx,
            restored,
            |(_, transport, _)| gp10x_mclk_p0::TransportStatus {
                failed: transport.has_failed(),
                unretired_reply: transport.has_unretired_reply(),
            },
            |(io, transport, _)| BoardGroups::set_vfe_active(io, transport, false),
            |(io, _, hardware)| hardware.verify_baseline_readback(io),
        )
        .map_err(errno)?;
        if stop == gp10x_mclk_p0::TeardownStop::ResetOnStop {
            self.reset_on_stop = true;
        }
        Ok(())
    }

    pub(super) fn failed_at_default_clocks(&self, clock: &mut RuntimeClock) -> bool {
        let hardware = &clock.data().hardware;
        gp10x_mclk_p0::failed_at_default_clocks(gp10x_mclk_p0::DefaultClockState {
            transport_failed: self.transport.has_failed(),
            clock_changed: hardware.clock_changed,
            voltage_changed: hardware.voltage_changed,
            mclk_p0_active: hardware.mclk_p0_active,
            mclk_restore_failed: hardware.mclk_restore_failed,
            deep_idle: hardware.deep_idle,
            upward_restore_pending: hardware.upward_restore_pending,
            video_lowered: hardware.video_lowered,
            host_divider_parked: hardware.host_divider_parked,
        })
    }

    /// Returns true when a pending core clock/rail rollback cannot be retried
    /// (poisoned PMU queue or exhausted rollback retries). A latched MCLK failure
    /// alone does not retire the runtime; a latch that coincides with a poisoned
    /// PMU queue (or exhausted rollback retries) and a pending rollback is retired
    /// by the worker like any other unrecoverable rollback.
    pub(super) fn rollback_requires_retirement(&self, clock: &mut RuntimeClock) -> bool {
        let hardware = &clock.data().hardware;
        (hardware.has_pending_rollback() && !hardware.can_retry_rollback(&self.transport))
            // A thermal trip the tick could not act on: only teardown may still lower anything.
            || hardware.thermal_guard.retirement_requested()
            // A Boost 3.0 step-down to rated that could not be confirmed, likewise.
            || hardware.boost3.as_ref().is_some_and(|b3| b3.retire_requested)
    }

    #[inline(never)]
    pub(super) fn service_runtime_clock(
        &mut self,
        aperture: &mut Aperture<'_>,
        clock: &mut RuntimeClock,
        request: Option<[u32; 5]>,
    ) -> Result<(), NvStatus> {
        let latched_before = clock.data().hardware.mclk_restore_failed;
        let result = self.service_runtime_clock_inner(aperture, clock, request);
        clock
            .data()
            .hardware
            .report_new_mclk_latch(aperture.guard.pci_token(), latched_before);
        result
    }

    #[inline(never)]
    fn service_runtime_clock_inner(
        &mut self,
        aperture: &mut Aperture<'_>,
        clock: &mut RuntimeClock,
        request: Option<[u32; 5]>,
    ) -> Result<(), NvStatus> {
        let clock = clock.data();
        let mut io = PmuIo {
            aperture,
            framebuffer: self.framebuffer,
            tables: &[],
            saved_gating: self.gating,
            bootstrap_only: self.bootstrap_only,
            clock: LinuxClock,
            quiet_transition: false,
        };
        // Before the latch return below: a latched MCLK failure idles every transition, but
        // the temperature guard has to keep sampling through it.
        if clock.hardware.gp102 {
            clock
                .hardware
                .service_thermal_guard(&mut io, &mut self.transport);
        }
        if let MclkLatchTick::Return { rail_publish } = mclk_latched_tick(
            request.is_none(),
            clock.hardware.gp102,
            clock.hardware.mclk_restore_failed,
            clock.hardware.has_pending_rollback(),
        ) {
            if let Some(selection) = rail_publish {
                publish_boost3_live_selection(io.aperture.guard.pci_token(), selection);
            }
            return Ok(());
        }
        if request.is_none() && clock.hardware.has_pending_rollback() {
            let mut ops = PmuPendingRollbackTick {
                hardware: &mut clock.hardware,
                io: &mut io,
                transport: &mut self.transport,
            };
            return service_pending_rollback_tick(&mut ops);
        }
        let mut policy = RuntimeClockPolicy {
            io: &mut io,
            transport: &mut self.transport,
            hardware: &mut clock.hardware,
        };
        if let Some([client, handle, flags, duration, destroy]) = request {
            if policy.hardware.gp102 && (destroy != 0 || flags == gp107_boost::CLEAR_CUDA)
                // SAFETY: `nv_rs_gp10x_mclk_p0` reads the module parameter
                // with `READ_ONCE` and takes no pointers, locks, or preconditions.
                && unsafe { nv_rs_gp10x_mclk_p0() } != 0
            {
                policy.io.note(0x4c47_0201, destroy);
                policy.io.note(0x4c47_0202, client);
                policy.io.note(0x4c47_0203, handle);
                policy.io.note(0x4c47_0204, flags);
            }
            let existing = clock.owners.iter().position(|slot| {
                slot.as_ref()
                    .is_some_and(|owner| owner.client == client && owner.handle == handle)
            });
            let index = match existing {
                Some(index) => index,
                None if (flags, duration)
                    == (gp107_boost::ACQUIRE_CUDA, gp107_boost::PERMANENT) =>
                {
                    let owner = Some(BoostOwner {
                        client,
                        handle,
                        state: gp107_boost::Owner::default(),
                    });
                    if let Some(index) = clock.owners.iter().position(Option::is_none) {
                        clock.owners.as_mut_slice()[index] = owner;
                        index
                    } else {
                        clock
                            .owners
                            .push(owner)
                            .ok_or(NvStatus::INSUFFICIENT_RESOURCES)?
                    }
                }
                None => {
                    return clock.boost.control(
                        &mut gp107_boost::Owner::default(),
                        &mut policy,
                        flags,
                        duration,
                    );
                }
            };
            let slot = &mut clock.owners.as_mut_slice()[index];
            let owner = &mut slot.as_mut().ok_or(INVALID_STATE)?.state;
            let result = clock.boost.control(owner, &mut policy, flags, duration);
            if owner.is_empty() {
                *slot = None;
            }
            result
        } else {
            if policy.hardware.gp102 {
                policy
                    .hardware
                    .service_idle_park(policy.io, policy.transport);
            }
            policy.hardware.service_boost3(policy.io, policy.transport);
            let fast_tick = policy.hardware.boost3_fast_tick();
            let now = if policy.hardware.gp102 {
                policy.io.clock.monotonic_ns()
            } else {
                0
            };
            let run_boost_tick = if !policy.hardware.gp102 && !fast_tick {
                policy.hardware.boost_tick_last_ns = now;
                true
            } else if policy.hardware.boost_tick_last_ns == 0
                || now.wrapping_sub(policy.hardware.boost_tick_last_ns) >= 950_000_000
            {
                policy.hardware.boost_tick_last_ns = now;
                true
            } else {
                false
            };
            let tick_res = if run_boost_tick {
                clock.boost.tick(&mut policy).map(|_| ())
            } else {
                Ok(())
            };
            let all_idle = clock.owners.iter().all(|slot| slot.is_none())
                && !clock.hardware.raised
                && !clock.hardware.clock_changed
                && !clock.hardware.voltage_changed;
            if clock.hardware.gp102 && all_idle {
                // SAFETY: `nv_rs_gp10x_mclk_p0_gen` reads the module
                // parameter's generation with an atomic load and takes no
                // pointers, locks, or preconditions.
                let mclk_gen = unsafe { nv_rs_gp10x_mclk_p0_gen() };
                if clock.hardware.mclk_gen.is_pending(mclk_gen) {
                    // SAFETY: `nv_rs_gp10x_mclk_p0` reads the module parameter
                    // with `READ_ONCE` and takes no pointers, locks, or preconditions.
                    let mode = unsafe { nv_rs_gp10x_mclk_p0() };
                    let result = clock
                        .hardware
                        .service_mclk_p0(&mut io, &mut self.transport, mode);
                    let _ = clock.hardware.mclk_gen.record_attempt(
                        mclk_gen,
                        gp10x_mclk_p0::MclkGenAttempt {
                            result,
                            touched: clock.hardware.mclk_touched,
                            mclk_restore_failed: clock.hardware.mclk_restore_failed,
                            transport_failed: self.transport.has_failed(),
                        },
                    );
                }
            }
            tick_res
        }
    }

    #[inline(never)]
    pub(super) fn start_graphics(&mut self, aperture: &mut Aperture<'_>) -> Result<(), i32> {
        if !self.transport.region_sent() {
            return Err(-5);
        }
        let mut io = PmuIo {
            aperture,
            framebuffer: self.framebuffer,
            tables: &[],
            saved_gating: self.gating,
            bootstrap_only: self.bootstrap_only,
            clock: LinuxClock,
            quiet_transition: false,
        };
        for (index, falcon) in [pmu_fbq::FALCON_FECS, pmu_fbq::FALCON_GPCCS]
            .into_iter()
            .enumerate()
        {
            let mut request = pmu_fbq::bootstrap_request(falcon, true);
            let status = self
                .transport
                .execute(&mut io, &mut request)
                .map_err(errno)?;
            io.note(0x4c47_0189 + index as u32, status.0);
            if status != NvStatus::OK {
                return Err(errno(status));
            }
        }
        Ok(())
    }

    /// Asks the PMU to release an uploaded fan policy. Only an acknowledged unload clears
    /// `fan_loaded` (and, in `unload_fan`, the hwmon summary). A rejected unload, or a
    /// transport that cannot carry one, is recorded (note 0x4c470233) and makes the stop
    /// reset the Falcon instead of detaching from a PMU that may still run the policy.
    fn release_fan(&mut self, io: &mut PmuIo<'_, '_>) {
        let mut accounting = gp10x_fan::FanLoadAccounting {
            fan_loaded: self.fan_loaded,
            reset_on_stop: self.reset_on_stop,
        };
        if !accounting.fan_loaded {
            return;
        }
        let (released, irregular) = if self.transport.has_failed() {
            (Err(INVALID_STATE), false)
        } else {
            BoardGroups::unload_fan(io, &mut self.transport)
        };
        if let Err(status) = accounting.after_release(released, irregular) {
            io.note(0x4c47_0233, status.0);
        }
        self.fan_loaded = accounting.fan_loaded;
        self.reset_on_stop = accounting.reset_on_stop;
    }

    #[inline(never)]
    pub(super) fn stop(&mut self, aperture: &mut Aperture<'_>) -> Result<bool, i32> {
        let mut io = PmuIo {
            aperture,
            framebuffer: self.framebuffer,
            tables: &[],
            saved_gating: self.gating,
            bootstrap_only: self.bootstrap_only,
            clock: LinuxClock,
            quiet_transition: false,
        };
        let was_fan_loaded = self.fan_loaded;
        if was_fan_loaded {
            BoardGroups::note_fan_pwm(&mut io, 0x4c47_0225, 0x4c47_0226);
            self.release_fan(&mut io);
            BoardGroups::note_fan_pwm(&mut io, 0x4c47_022b, 0x4c47_022c);
        }
        let _ = self.release_pmgr(&mut io);
        // On failure the session is kept and a retried stop finds `fan_loaded` / `pmgr`
        // still set for anything that was never released, and tries the unload again.
        let reset = self.reset_on_stop || self.pmgr.requires_falcon_reset();
        let detached = io.stop(&mut self.transport, reset).map_err(|status| {
            io.note(0x4c47_00d3, status.0);
            errno(status)
        })?;
        if self.fan_loaded {
            // The unload was not acknowledged, but the PMU that ran the policy is now reset.
            crate::rmapi_node::gp10x_publish_fan_curve(io.aperture.guard.pci_token(), None);
            self.fan_loaded = false;
        }
        self.pmgr.record_stop_completed(reset);
        if was_fan_loaded {
            BoardGroups::note_fan_pwm(&mut io, 0x4c47_0231, 0x4c47_0232);
        }
        self.transport.shut_down();
        Ok(detached)
    }
}

impl RuntimeClock {
    pub(super) fn destroy(
        &mut self,
        client: u32,
        handle: u32,
        pci: *mut c_void,
    ) -> Result<(), NvStatus> {
        let clock = self.data();
        // SAFETY: `nv_rs_gp10x_mclk_p0` reads the module parameter with
        // `READ_ONCE` and takes no pointers, locks, or preconditions.
        if clock.hardware.gp102 && unsafe { nv_rs_gp10x_mclk_p0() } != 0 {
            // SAFETY: the caller passes `pci` from a live GPU lease and keeps
            // it valid for this call; the notes only log through the device
            // and retain nothing.
            unsafe {
                nv_rs_bringup_note(pci, 0x4c47_0201, 1);
                nv_rs_bringup_note(pci, 0x4c47_0202, client);
                nv_rs_bringup_note(pci, 0x4c47_0203, handle);
                nv_rs_bringup_note(pci, 0x4c47_0204, 0);
            }
        }

        let existing = clock.owners.iter().position(|slot| {
            slot.as_ref()
                .is_some_and(|owner| owner.client == client && owner.handle == handle)
        });
        if let Some(index) = existing {
            let slot = &mut clock.owners.as_mut_slice()[index];
            clock
                .boost
                .destroy(&mut slot.as_mut().ok_or(INVALID_STATE)?.state)?;
            *slot = None;
        }
        Ok(())
    }

    pub(super) fn has_pending_rollback(&mut self) -> bool {
        self.data().hardware.has_pending_rollback()
    }

    #[inline(never)]
    fn allocate(
        fll: &[u8],
        rom: &[u8],
        vid: gp107_voltage::ThermalVid,
        baseline: OperatingPoint,
        peak: OperatingPoint,
        highest_target: u32,
        gp102: bool,
        thermal_hard_latched: bool,
        boost3: Option<Boost3Box>,
        deep_idle_point: Option<OperatingPoint>,
        deep_idle_fallback: Option<OperatingPoint>,
        deep_idle_divider: Option<OperatingPoint>,
        video_client: Option<gp107_clock_transition::ParkedVideoClient>,
        retained_idle_pcie_gen: Option<nv_rs_core::gpu::pcie_bif::PcieSpeed>,
    ) -> Result<Self, NvStatus> {
        let allocation =
            |bytes| ImageBuffer::allocate(bytes).map_err(|_| NvStatus::INSUFFICIENT_RESOURCES);
        let packet = allocation(gp107_clock_transition::REQUEST_BYTES)?;
        let seq_buf = if gp102 {
            Some(allocation(gp10x_mclk_p0::SEQ_MAX_BYTES)?)
        } else {
            None
        };
        let mut fll_group = allocation(fll.len())?;
        for (byte, source) in fll_group.bytes_mut().iter_mut().zip(fll) {
            *byte = core::hint::black_box(*source);
        }
        let rom_image = if boost3.is_some() {
            let mut image = allocation(rom.len())?;
            nv_rs_core::le::idx::copy(image.bytes_mut(), rom);
            Some(image)
        } else {
            None
        };
        let storage = allocation(core::mem::size_of::<RuntimeClockData>())?;
        let data = storage.ptr.as_ptr().cast::<RuntimeClockData>();
        // The zeroed kernel allocation provides the alignment of all fields.
        // Initialize in place to avoid copying the aggregate in kernel code.
        // SAFETY: `storage` is a fresh, exclusively owned `ImageBuffer` allocated
        // by the kernel page allocator, so it is non-null, sufficiently aligned
        // and large enough for `RuntimeClockData`. Every field is initialized in
        // place once below (no field is read or dropped before this write), the
        // allocation is not aliased while initialized, and later typed access goes
        // only through `RuntimeClock::data` for as long as the owner lives; `Drop`
        // runs the destructor once before freeing the buffer.
        unsafe {
            let hardware = core::ptr::addr_of_mut!((*data).hardware);
            core::ptr::addr_of_mut!((*hardware).gp102).write(gp102);
            core::ptr::addr_of_mut!((*hardware).fll).write(fll_group);
            core::ptr::addr_of_mut!((*hardware).rom).write(rom_image);
            core::ptr::addr_of_mut!((*hardware).vid).write(vid);
            core::ptr::addr_of_mut!((*hardware).baseline).write(baseline);
            core::ptr::addr_of_mut!((*hardware).peak).write(peak);
            core::ptr::addr_of_mut!((*hardware).current).write(baseline);
            core::ptr::addr_of_mut!((*hardware).highest_target).write(highest_target);
            core::ptr::addr_of_mut!((*hardware).voltage_changed).write(false);
            core::ptr::addr_of_mut!((*hardware).clock_changed).write(false);
            core::ptr::addr_of_mut!((*hardware).raised).write(false);
            core::ptr::addr_of_mut!((*hardware).fll_restore_accepted).write(false);
            core::ptr::addr_of_mut!((*hardware).voltage_restore_accepted).write(false);
            core::ptr::addr_of_mut!((*hardware).rollback_retries).write(0);
            core::ptr::addr_of_mut!((*hardware).packet).write(packet);
            core::ptr::addr_of_mut!((*hardware).seq_buf).write(seq_buf);
            core::ptr::addr_of_mut!((*hardware).mclk_gen).write(if gp102 {
                // Generation before mode: the setter stores mode, smp_wmb, then bumps gen.
                gp10x_mclk_p0::sample_initial_mclk_gen(
                    // SAFETY: `nv_rs_gp10x_mclk_p0_gen` reads the module
                    // parameter's generation with an atomic load and takes no
                    // pointers, locks, or preconditions.
                    || unsafe { nv_rs_gp10x_mclk_p0_gen() },
                    // SAFETY: `nv_rs_gp10x_mclk_p0` reads the module parameter
                    // with `READ_ONCE` and takes no pointers, locks, or preconditions.
                    || unsafe { nv_rs_gp10x_mclk_p0() },
                )
            } else {
                gp10x_mclk_p0::MclkGenState::new(0, 0)
            });
            core::ptr::addr_of_mut!((*hardware).mclk_init_done).write(false);
            core::ptr::addr_of_mut!((*hardware).mclk_p0_active).write(false);
            core::ptr::addr_of_mut!((*hardware).mclk_restore_failed).write(false);
            core::ptr::addr_of_mut!((*hardware).mclk_active_subp0).write(0);
            core::ptr::addr_of_mut!((*hardware).mclk_touched).write(false);
            core::ptr::addr_of_mut!((*hardware).mclk_scope_checked).write(false);
            core::ptr::addr_of_mut!((*hardware).mclk_supported).write(false);
            core::ptr::addr_of_mut!((*hardware).thermal_guard).write(
                gp10x_mclk_p0::ThermalGuard::from_persisted_latch(thermal_hard_latched),
            );
            core::ptr::addr_of_mut!((*hardware).thermal_last_sample_ns).write(0);
            core::ptr::addr_of_mut!((*hardware).boost_tick_last_ns).write(0);
            core::ptr::addr_of_mut!((*hardware).boost3).write(boost3);
            core::ptr::addr_of_mut!((*hardware).idle_park)
                .write(gp10x_idle_park::IdleParkGovernor::new());
            core::ptr::addr_of_mut!((*hardware).deep_idle_point).write(deep_idle_point);
            core::ptr::addr_of_mut!((*hardware).deep_idle_fallback).write(deep_idle_fallback);
            core::ptr::addr_of_mut!((*hardware).video_client).write(video_client);
            core::ptr::addr_of_mut!((*hardware).video_lowered).write(false);
            core::ptr::addr_of_mut!((*hardware).deep_idle_divider).write(deep_idle_divider);
            core::ptr::addr_of_mut!((*hardware).host_divider_parked).write(false);
            core::ptr::addr_of_mut!((*hardware).deep_idle).write(false);
            core::ptr::addr_of_mut!((*hardware).deep_idle_video_nominal).write(false);
            core::ptr::addr_of_mut!((*hardware).deep_rail_lowered).write(false);
            core::ptr::addr_of_mut!((*hardware).upward_restore_pending).write(false);
            core::ptr::addr_of_mut!((*hardware).park_resume).write(None);
            core::ptr::addr_of_mut!((*hardware).deep_idle_notes_logged).write(false);
            core::ptr::addr_of_mut!((*hardware).saved_idle_pcie_gen).write(retained_idle_pcie_gen);
            core::ptr::addr_of_mut!((*data).boost).write(gp107_boost::State::default());
            core::ptr::addr_of_mut!((*data).owners).write(KernelVec::new());
        }
        Ok(Self { storage })
    }

    fn data(&mut self) -> &mut RuntimeClockData {
        // SAFETY: `RuntimeClock::allocate` initialized the allocation in place;
        // `&mut self` gives exclusive access for the returned borrow.
        unsafe { &mut *self.storage.ptr.as_ptr().cast::<RuntimeClockData>() }
    }
}

impl Drop for RuntimeClock {
    fn drop(&mut self) {
        let data = self.data();
        data.owners.clear_and_free();
        // SAFETY: the allocation holds one initialized `RuntimeClockData` owned
        // by this `RuntimeClock`; it is dropped exactly once here before the
        // backing `ImageBuffer` releases the memory.
        unsafe { core::ptr::drop_in_place(data) }
    }
}

/// Outcome of a failed host-divider park transaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DividerParkFailure {
    /// The nominal divider is restored and verified. `rail_restored` is true
    /// when the transaction moved the rail and the rollback returned it to the
    /// verified baseline; false when the transaction never moved the rail.
    Clean {
        status: NvStatus,
        rail_restored: bool,
    },
    /// Restoration could not be confirmed. The caller must set the recovery
    /// flags and report the error instead of treating the fallback as active.
    /// `rail_verified` is true when the baseline rail was restored and
    /// verified before the nominal divider restore failed; false when the
    /// hardware rail is unknown or still at the FLL point's verified rail.
    Unconfirmed {
        status: NvStatus,
        rail_verified: bool,
    },
}

/// Outcome of the host-divider park transaction after the FLL point is
/// verified.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DividerParkResult {
    /// The parked divider and stock rail are applied and verified.
    Parked(OperatingPoint),
    /// The divider rolled back cleanly; `rail_restored` is true when the
    /// rollback moved the rail back to the verified baseline.
    RolledBack { rail_restored: bool },
    /// The rollback could not be confirmed; `rail_verified` carries whether
    /// the hardware holds the verified baseline rail.
    Unconfirmed {
        status: NvStatus,
        rail_verified: bool,
    },
    /// No divider point or request packet: the FLL point stays active.
    Unavailable,
}

/// Active point after a host-divider rollback: the baseline rail with the
/// FLL-only clocks when the rollback left the rail at the verified baseline,
/// else the applied FLL point (its verified rail was never moved).
fn divider_rollback_point(
    fll_point: OperatingPoint,
    baseline: LogicRail,
    rail_verified: bool,
) -> OperatingPoint {
    if rail_verified {
        OperatingPoint {
            clocks: fll_point.clocks,
            rail: baseline,
        }
    } else {
        fll_point
    }
}

/// The lower-rail obligation after a completed deep-park transaction: `Some` with
/// whether the verified active rail stays below the boot baseline, or `None` when an
/// unconfirmed divider rollback leaves the hardware rail unverified and the earlier
/// recorded obligation must be preserved.
const fn deep_rail_lowered_after_outcome(
    current_rail: LogicRail,
    baseline: LogicRail,
    outcome: DividerParkResult,
) -> Option<bool> {
    if matches!(
        outcome,
        DividerParkResult::Unconfirmed {
            rail_verified: false,
            ..
        }
    ) {
        None
    } else {
        Some(current_rail.target_uv < baseline.target_uv)
    }
}

/// Whether the live evaluated deep-idle floor exceeds the currently applied
/// rail (or no live point fits under the boot rail).
const fn deep_idle_floor_exceeds_rail(target: Option<OperatingPoint>, applied_uv: u32) -> bool {
    match target {
        Some(point) => point.rail.target_uv > applied_uv,
        None => true,
    }
}

/// Deep-idle state applied around the host-divider transaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DeepIdleRecord {
    deep_idle: bool,
    current: OperatingPoint,
    clock_changed: bool,
    voltage_changed: bool,
}

impl DeepIdleRecord {
    fn new(hardware: &ClockHardware) -> Self {
        Self {
            deep_idle: hardware.deep_idle,
            current: hardware.current,
            clock_changed: hardware.clock_changed,
            voltage_changed: hardware.voltage_changed,
        }
    }

    fn apply(self, hardware: &mut ClockHardware) {
        hardware.deep_idle = self.deep_idle;
        hardware.current = self.current;
        hardware.clock_changed = self.clock_changed;
        hardware.voltage_changed = self.voltage_changed;
    }

    /// Records the verified FLL point as the applied deep-idle state before the
    /// host-divider transaction. An unconfirmed divider rollback then keeps
    /// `deep_idle` set (so restore and teardown request the baseline FLLs in
    /// the ascending order) together with the recovery flags.
    fn begin_divider(&mut self, fll_point: OperatingPoint) {
        self.deep_idle = true;
        self.current = fll_point;
    }

    /// Applies the host-divider outcome and returns the active point. A clean
    /// rollback keeps the FLL clocks with the baseline rail when the rollback
    /// moved the rail; an unconfirmed rollback keeps `deep_idle` and the
    /// recovery flags set, records the baseline rail only when the rollback
    /// verified it, and otherwise leaves the FLL point recorded.
    fn finish_divider(
        &mut self,
        fll_point: OperatingPoint,
        baseline: LogicRail,
        outcome: DividerParkResult,
    ) -> Result<OperatingPoint, NvStatus> {
        match outcome {
            DividerParkResult::Parked(point) => {
                self.current = point;
                Ok(point)
            }
            DividerParkResult::RolledBack { rail_restored } => {
                let active = divider_rollback_point(fll_point, baseline, rail_restored);
                self.current = active;
                Ok(active)
            }
            DividerParkResult::Unconfirmed {
                status,
                rail_verified,
            } => {
                self.current = divider_rollback_point(fll_point, baseline, rail_verified);
                self.clock_changed = true;
                self.voltage_changed = true;
                Err(status)
            }
            DividerParkResult::Unavailable => {
                self.current = fll_point;
                Ok(fll_point)
            }
        }
    }
}

/// Runtime recovery state after the deep-idle transition failed and the
/// terminal baseline restore was attempted. The parked video clock stays
/// recorded whenever its compensating restore did not succeed, so wake and
/// teardown restore the nominal clock; a failed baseline FLL/rail recovery
/// keeps both recovery flags set.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FailedParkState {
    video_lowered: bool,
    clock_changed: bool,
    voltage_changed: bool,
    upward_restore_pending: bool,
    deep_rail_lowered: bool,
}

impl FailedParkState {
    const fn terminal(video_moved: bool, baseline_recovered: bool, rail_lowered: bool) -> Self {
        Self {
            video_lowered: video_moved,
            clock_changed: !baseline_recovered,
            voltage_changed: !baseline_recovered,
            upward_restore_pending: !baseline_recovered,
            deep_rail_lowered: !baseline_recovered && rail_lowered,
        }
    }

    fn apply(self, hardware: &mut ClockHardware) {
        hardware.video_lowered = self.video_lowered;
        hardware.clock_changed = self.clock_changed;
        hardware.voltage_changed = self.voltage_changed;
        hardware.upward_restore_pending = self.upward_restore_pending;
        hardware.deep_rail_lowered = self.deep_rail_lowered;
    }
}

/// Whether `restore_gp102` raises the baseline rail before the delegated MCLK
/// and clock restore. The early voltage-before-frequency raise applies to an
/// unlatched restore from a park that left the rail below the baseline: either
/// a parked host divider or a verified lower-rail FLL-only park. A latched MCLK
/// failure makes the delegated restore reject with INVALID_STATE before touching
/// hardware, so the latch's prohibition on rail transitions wins.
const fn early_baseline_rail_restore(
    restoring_from_deep: bool,
    host_divider_parked: bool,
    deep_rail_lowered: bool,
    mclk_restore_failed: bool,
) -> bool {
    restoring_from_deep && (host_divider_parked || deep_rail_lowered) && !mclk_restore_failed
}

/// Whether the baseline FLL restore must use the ascending order: the FLLs are
/// at a verified deep-idle point below the baseline, or a descending request
/// left them below it without a verified baseline recovery. `deep_idle` is
/// recorded before the host-divider transaction, so an unconfirmed divider
/// rollback still restores ascending.
const fn restore_fll_ascending(deep_idle: bool, upward_restore_pending: bool) -> bool {
    deep_idle || upward_restore_pending
}

/// Whether the terminal failed-park recovery raises and verifies the baseline
/// rail before its ascending baseline FLL request. A latched MCLK failure
/// forbids rail transitions.
const fn terminal_rail_before_baseline_fll(rail_changed: bool, mclk_restore_failed: bool) -> bool {
    rail_changed && !mclk_restore_failed
}

/// Whether the FLL-only fallback must request and verify its rail. A fallback
/// below the baseline changes the rail; a failed first attempt that carried a
/// lower rail can already have lowered the hardware rail even when the
/// fallback rail equals the boot baseline.
const fn deep_park_fallback_requires_rail(
    fallback_rail_changed: bool,
    first_rail_changed: bool,
) -> bool {
    fallback_rail_changed || first_rail_changed
}

/// Applies one PCIe link-speed restore attempt. Clears the saved target only
/// after a settled successful readback at or above it; every error keeps the
/// saved target for a later retry.
fn update_saved_pcie_gen(
    saved: &mut Option<nv_rs_core::gpu::pcie_bif::PcieSpeed>,
    result: Result<
        (
            nv_rs_core::gpu::pcie_bif::PcieSpeed,
            nv_rs_core::gpu::pcie_bif::PcieSpeed,
        ),
        Option<nv_rs_core::gpu::pcie_bif::PcieSpeed>,
    >,
) -> Option<nv_rs_core::gpu::pcie_bif::PcieSpeed> {
    let original = (*saved)?;
    match result {
        Ok((_, after)) if after >= original => {
            *saved = None;
            Some(after)
        }
        _ => None,
    }
}

/// Result of the bounded idle PCIe link-speed restore attempts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PcieRestoreOutcome {
    /// The link reached the saved target and the local target was cleared.
    Restored(nv_rs_core::gpu::pcie_bif::PcieSpeed),
    /// All three attempts failed: the saved target remains and must be kept on
    /// the per-GPU state so the next open or removal retries it.
    Pending(nv_rs_core::gpu::pcie_bif::PcieSpeed),
}

/// Runs the three bounded PCIe restore attempts for `saved`, clearing it only
/// on a settled successful readback at or above the target. An exhausted
/// attempt count reports the still-pending target instead of dropping it.
fn restore_saved_pcie_gen(
    saved: &mut Option<nv_rs_core::gpu::pcie_bif::PcieSpeed>,
    mut step: impl FnMut(
        nv_rs_core::gpu::pcie_bif::PcieSpeed,
    ) -> Result<
        (
            nv_rs_core::gpu::pcie_bif::PcieSpeed,
            nv_rs_core::gpu::pcie_bif::PcieSpeed,
        ),
        Option<nv_rs_core::gpu::pcie_bif::PcieSpeed>,
    >,
    mut delay_us: impl FnMut(u32),
) -> Option<PcieRestoreOutcome> {
    let original = (*saved)?;
    for attempt in 0..3u32 {
        if attempt > 0 {
            delay_us(10_000);
        }
        if let Some(after) = update_saved_pcie_gen(saved, step(original)) {
            return Some(PcieRestoreOutcome::Restored(after));
        }
    }
    Some(PcieRestoreOutcome::Pending(original))
}

/// Clears the deep-idle restore direction once a wake has verified the boosted
/// FLLs above the baseline. The retained flags describe a below-baseline FLL
/// state; keeping them would make a failed wake (a latched MCLK failure followed
/// by a rejected ordinary restore) raise the baseline rail before restoring the
/// boosted FLLs in last-resort teardown.
fn clear_deep_park_after_verified_boost(deep_idle: &mut bool, upward_restore_pending: &mut bool) {
    *deep_idle = false;
    *upward_restore_pending = false;
}

/// Clears the pending voltage-restore flag after a deep-park attempt verified
/// its rail request (its own lower rail, or the baseline rail after an earlier
/// attempt may have moved it). The verified park owns the rail restore on wake
/// (`restore_gp102` forces both restore flags from `deep_idle`). A baseline-rail
/// park that issued no rail request leaves the flag unchanged.
fn clear_verified_deep_park_voltage(voltage_changed: &mut bool, rail_changed: bool) {
    if rail_changed {
        *voltage_changed = false;
    }
}

/// True when the park lowered the video client clock and no deep-idle park
/// still owns it: the restore path must put the nominal video clock back.
const fn pending_video_restore(video_lowered: bool, deep_idle: bool) -> bool {
    video_lowered && !deep_idle
}

/// Result of the GP102 clock and rail restore entering the teardown
/// decision. A pending video restore keeps the obligation: neither the
/// baseline readback nor the Falcon reset restores the video clock
/// controller, so the teardown reports the failure instead of a clean stop.
fn gp102_teardown_restore_result(
    restored: Result<(), NvStatus>,
    video_lowered: bool,
) -> Result<(), NvStatus> {
    if video_lowered {
        Err(restored.err().unwrap_or(INVALID_STATE))
    } else {
        restored
    }
}

/// How GP102 teardown confirms the baseline rail before restoring the nominal
/// non-FLL host divider. With a healthy PMU transport the existing live
/// voltage check is used; when the transport has failed, the BAR0 baseline
/// readback (FLL requests, VID, safe P8 MCLK) confirms the same baseline
/// without issuing a PMU command, so the divider is still restored and
/// verified instead of being lost across the Falcon reset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Gp102TeardownDividerRestore {
    None,
    WithTransport,
    ReadbackThenRestore,
}

const fn gp102_teardown_divider_restore(
    host_divider_parked: bool,
    transport_failed: bool,
) -> Gp102TeardownDividerRestore {
    if !host_divider_parked {
        Gp102TeardownDividerRestore::None
    } else if transport_failed {
        Gp102TeardownDividerRestore::ReadbackThenRestore
    } else {
        Gp102TeardownDividerRestore::WithTransport
    }
}

/// True when the host divider is parked and no deep-idle park still owns it:
/// the wake, raise or restore path must put the nominal divider back.
const fn pending_divider_restore(host_divider_parked: bool, deep_idle: bool) -> bool {
    host_divider_parked && !deep_idle
}

/// Whether an unraised runtime still has a clock, rail, video or host-divider
/// change left to restore. A deep-idle park keeps its lowered video clock and
/// parked divider on purpose until wake restores them, so only a video or
/// divider restore pending outside the park counts.
const fn rollback_pending(
    raised: bool,
    clock_changed: bool,
    voltage_changed: bool,
    video_restore_pending: bool,
    divider_restore_pending: bool,
) -> bool {
    !raised
        && (clock_changed || voltage_changed || video_restore_pending || divider_restore_pending)
}

/// Bounded retry policy for a pending rollback: a poisoned transport or an
/// exhausted retry budget (`LIVE_ROLLBACK_RETRIES`) retires the runtime.
const fn rollback_can_retry(transport_failed: bool, retries: u8) -> bool {
    !transport_failed && retries < LIVE_ROLLBACK_RETRIES
}

/// Whether a restore attempt that left a clock or rail restore pending (a
/// changed core clock or rail, the lowered video client clock, or the parked
/// host divider) keeps the 20 ms wake tick active so the runtime worker
/// retries the bounded restore instead of leaving the clock parked until a
/// boost demand or teardown. The caller passes `has_pending_rollback()`, so a
/// raised point whose restore failed for another reason still drops the tick:
/// the pending-rollback tick only runs while `has_pending_rollback()` holds.
const fn restore_keeps_wake_tick(result_failed: bool, restore_pending: bool) -> bool {
    result_failed && restore_pending
}

/// Transfers a verified deep park into the pending-rollback flags when its
/// wake owner is cancelled. The park lowered the FLLs, rail, video clock and
/// host divider without setting the recovery flags; cancelling the scheduled
/// restore leaves the worker's bounded retry/retirement path to restore them.
fn transfer_cancelled_deep_park(
    deep_idle: bool,
    clock_changed: &mut bool,
    voltage_changed: &mut bool,
) {
    if deep_idle {
        *clock_changed = true;
        *voltage_changed = true;
    }
}

trait DividerIo {
    fn read_divider(&mut self) -> Result<u32, NvStatus>;
    fn write_divider(&mut self, value: u32) -> Result<(), NvStatus>;
    fn note(&mut self, stage: u32, value: u32);
}

trait HostDividerOps: DividerIo {
    fn set_voltage(&mut self, rail: LogicRail, changed: &mut bool) -> Result<(), NvStatus>;
    fn verify_voltage(&mut self, target_uv: u32) -> Result<(), NvStatus>;
    fn settle_after_rail(&mut self, rail: LogicRail);
}

impl DividerIo for PmuIo<'_, '_> {
    fn read_divider(&mut self) -> Result<u32, NvStatus> {
        self.register(gp107_clock_transition::P8_HOST_DIVIDER_REGISTER)
    }

    fn write_divider(&mut self, value: u32) -> Result<(), NvStatus> {
        self.write_register(gp107_clock_transition::P8_HOST_DIVIDER_REGISTER, value)
    }

    fn note(&mut self, stage: u32, value: u32) {
        PmuIo::note(self, stage, value);
    }
}

/// Restores and verifies the nominal non-FLL host divider after a park. The
/// parked flag clears only after the write and readback confirm the nominal
/// value; a failed restore stays pending and is reported.
fn restore_host_divider(ops: &mut impl DividerIo, parked: &mut bool) -> Result<(), NvStatus> {
    use gp107_clock_transition::P8_HOST_DIVIDER_NOMINAL;
    if !*parked {
        return Ok(());
    }
    let result = ops.write_divider(P8_HOST_DIVIDER_NOMINAL).and_then(|()| {
        if ops.read_divider()? == P8_HOST_DIVIDER_NOMINAL {
            Ok(())
        } else {
            Err(INVALID_STATE)
        }
    });
    match result {
        Ok(()) => {
            *parked = false;
            ops.note(0x4c47_02e9, P8_HOST_DIVIDER_NOMINAL);
            Ok(())
        }
        Err(status) => {
            ops.note(0x4c47_02e8, status.0);
            Err(status)
        }
    }
}

/// Applies the parked divider and stock rail, rolling back on any failure.
/// The divider change is recorded in `parked` before the first write, and the
/// nominal divider is restored only after the baseline rail is verified.
fn run_park_host_divider(
    ops: &mut impl HostDividerOps,
    baseline: LogicRail,
    point: OperatingPoint,
    parked: &mut bool,
) -> Result<(), DividerParkFailure> {
    use gp107_clock_transition::{P8_HOST_DIVIDER_NOMINAL, P8_HOST_DIVIDER_PARKED};
    let mut touched = false;
    let mut rail_moved = false;
    let applied: Result<(), NvStatus> = (|| {
        if ops.read_divider()? != P8_HOST_DIVIDER_NOMINAL {
            return Err(INVALID_STATE);
        }
        touched = true;
        *parked = true;
        ops.write_divider(P8_HOST_DIVIDER_PARKED)?;
        if ops.read_divider()? != P8_HOST_DIVIDER_PARKED {
            return Err(INVALID_STATE);
        }
        ops.note(0x4c47_02e6, P8_HOST_DIVIDER_PARKED);
        ops.set_voltage(point.rail, &mut rail_moved)?;
        ops.verify_voltage(point.rail.target_uv)
    })();
    if applied.is_ok() {
        ops.note(0x4c47_02e7, point.rail.target_uv);
        return Ok(());
    }
    let status = applied.err().unwrap_or(INVALID_STATE);
    if !touched {
        return Err(DividerParkFailure::Clean {
            status,
            rail_restored: false,
        });
    }
    // Voltage before frequency: restore and verify the baseline rail first.
    // When the transaction never moved the rail, the verified FLL rail is
    // still active and the nominal divider may be restored safely.
    let rail_safe = !rail_moved || {
        let mut restore_moved = false;
        ops.set_voltage(baseline, &mut restore_moved).is_ok()
            && ops.verify_voltage(baseline.target_uv).is_ok()
    };
    if !rail_safe {
        // Leave the divider parked: a faster non-FLL clock under an
        // unverified rail is unsafe; wake and teardown retry the restore.
        return Err(DividerParkFailure::Unconfirmed {
            status,
            rail_verified: false,
        });
    }
    // The baseline rail may have just been raised back: let it settle before
    // restoring the faster non-FLL divider.
    ops.settle_after_rail(baseline);
    let nominal_restored = ops.write_divider(P8_HOST_DIVIDER_NOMINAL).is_ok()
        && ops
            .read_divider()
            .is_ok_and(|value| value == P8_HOST_DIVIDER_NOMINAL);
    if nominal_restored {
        *parked = false;
        Err(DividerParkFailure::Clean {
            status,
            rail_restored: rail_moved,
        })
    } else {
        Err(DividerParkFailure::Unconfirmed {
            status,
            // The baseline rail is verified only when the transaction moved
            // the rail and the restore above confirmed it.
            rail_verified: rail_moved,
        })
    }
}

struct PmuDividerOps<'a, 'b, 'c> {
    io: &'a mut PmuIo<'b, 'c>,
    transport: &'a mut pmu_fbq::Transport,
    vid: &'a gp107_voltage::ThermalVid,
    packet: &'a mut [u8; gp107_clock_transition::REQUEST_BYTES],
}

impl DividerIo for PmuDividerOps<'_, '_, '_> {
    fn read_divider(&mut self) -> Result<u32, NvStatus> {
        self.io.read_divider()
    }

    fn write_divider(&mut self, value: u32) -> Result<(), NvStatus> {
        self.io.write_divider(value)
    }

    fn note(&mut self, stage: u32, value: u32) {
        self.io.note(stage, value);
    }
}

impl HostDividerOps for PmuDividerOps<'_, '_, '_> {
    fn set_voltage(&mut self, rail: LogicRail, changed: &mut bool) -> Result<(), NvStatus> {
        BoardGroups::set_logic_voltage(self.io, self.transport, rail, self.packet, changed, true)
    }

    fn verify_voltage(&mut self, target_uv: u32) -> Result<(), NvStatus> {
        let duty = self.vid.expected_duty(target_uv)?;
        BoardGroups::verify_voltage(self.io, self.transport, self.vid, duty, target_uv)
    }

    fn settle_after_rail(&mut self, _rail: LogicRail) {
        // SAFETY: `nv_rs_os_sleep_us` sleeps for an integer microsecond count and
        // holds no pointer or lock contract; the VID settle interval is bounded.
        unsafe { nv_rs_os_sleep_us(self.vid.settle_us()) };
    }
}

/// Outcome of a posted CLK `0x0d` fn `0x0c` video-client clock update.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VideoClientOutcome {
    /// The posted sequence retired with firmware status zero: the clock move
    /// is confirmed.
    Applied,
    /// The posted sequence retired with a non-zero firmware status: firmware
    /// refused the request and the clock did not move.
    Refused(NvStatus),
    /// The request was posted but its completion was not confirmed (the rail
    /// read failed or the matching sequence's reply was not observed), so the
    /// clock may have moved.
    Unconfirmed(NvStatus),
}

impl VideoClientOutcome {
    /// Whether the posted request leaves the video clock possibly lowered:
    /// an applied or unconfirmed move keeps the restore obligation, and only
    /// a confirmed refusal means the clock stayed in place.
    const fn clock_may_have_moved(self) -> bool {
        !matches!(self, Self::Refused(_))
    }

    /// Status that aborts the descending park step, or `None` when the
    /// request was confirmed applied.
    const fn abort_status(self) -> Option<NvStatus> {
        match self {
            Self::Applied => None,
            Self::Refused(status) | Self::Unconfirmed(status) => Some(status),
        }
    }

    /// The applied outcome as `Result`, keeping a refusal or an unconfirmed
    /// completion as an error so the caller retains its restore obligation.
    const fn applied(self) -> Result<(), NvStatus> {
        match self {
            Self::Applied => Ok(()),
            Self::Refused(status) | Self::Unconfirmed(status) => Err(status),
        }
    }
}

/// Whether a successful FLL-only fallback may retire the video-client park
/// configuration: only when the posted video request was confirmed refused.
/// An applied or unconfirmed move keeps the video client and its restore
/// obligation for wake and teardown.
const fn fallback_clears_video_client(video_requested: bool, video_moved: bool) -> bool {
    video_requested && !video_moved
}

/// Outcome of a posted video-client request from its follow-up rail read and
/// the retired status of that exact sequence. A reply from any other sequence
/// is not this request's completion, so only the matching sequence can
/// confirm (`Some(0)`) or refuse (`Some(non-zero)`) the clock move.
fn video_client_outcome(
    rail_read: Result<u32, NvStatus>,
    sequence_reply: Option<u8>,
) -> VideoClientOutcome {
    if let Err(status) = rail_read {
        return VideoClientOutcome::Unconfirmed(status);
    }
    match sequence_reply {
        Some(0) => VideoClientOutcome::Applied,
        Some(reply) => VideoClientOutcome::Refused(pmu_reply::firmware_status(reply)),
        None => VideoClientOutcome::Unconfirmed(INVALID_STATE),
    }
}

/// Outcome of restoring the nominal video clock after a failed deep-idle
/// transition.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FailedParkVideoRestore {
    /// The nominal video clock was restored (or was never moved).
    Restored,
    /// The baseline rail could not be restored, so the nominal video clock
    /// was not requested.
    RailFailed,
    /// The baseline rail is back but the video client refused the nominal
    /// clock request.
    VideoFailed(NvStatus),
}

trait FailedParkVideoOps {
    fn restore_baseline_rail(&mut self) -> Result<(), NvStatus>;
    fn restore_video(&mut self) -> Result<(), NvStatus>;
}

/// Restores the nominal video clock after the descending park transition
/// failed. The failed descending CLK_0b request may have applied the lower
/// rail, so the baseline rail is restored and verified before the faster
/// nominal video clock is requested (voltage before frequency); the nominal
/// clock is not requested when the rail restore fails.
fn restore_video_after_failed_park(
    ops: &mut impl FailedParkVideoOps,
    rail_changed: bool,
) -> FailedParkVideoRestore {
    if rail_changed {
        if ops.restore_baseline_rail().is_err() {
            return FailedParkVideoRestore::RailFailed;
        }
    }
    match ops.restore_video() {
        Ok(()) => FailedParkVideoRestore::Restored,
        Err(status) => FailedParkVideoRestore::VideoFailed(status),
    }
}

struct PmuVideoRestoreOps<'a, 'b, 'c> {
    io: &'a mut PmuIo<'b, 'c>,
    transport: &'a mut pmu_fbq::Transport,
    vid: &'a gp107_voltage::ThermalVid,
    packet: &'a mut ImageBuffer,
    baseline: LogicRail,
    gp102: bool,
    client: gp107_clock_transition::ParkedVideoClient,
}

impl FailedParkVideoOps for PmuVideoRestoreOps<'_, '_, '_> {
    fn restore_baseline_rail(&mut self) -> Result<(), NvStatus> {
        let packet: &mut [u8; gp107_clock_transition::REQUEST_BYTES] = self
            .packet
            .bytes_mut()
            .try_into()
            .map_err(|_| INVALID_STATE)?;
        let mut voltage_set = false;
        BoardGroups::set_verified_voltage(
            self.io,
            self.transport,
            self.vid,
            self.baseline,
            packet,
            &mut voltage_set,
            self.gp102,
        )
        .map(|_| ())
        .inspect_err(|status| self.io.note(0x4c47_01bb, status.0))
    }

    fn restore_video(&mut self) -> Result<(), NvStatus> {
        ClockHardware::set_video_client(self.io, self.transport, self.client, true, 0)?.applied()
    }
}

/// Side effects of one periodic no-demand tick while a core clock/rail
/// rollback is pending: the idle Boost 3.0 sample still runs (power, cap and
/// clock, with the unverified rail withheld) before the rollback is retried.
trait PendingRollbackTickOps {
    fn publish_idle(&mut self);
    fn retry_rollback(&mut self) -> Result<(), NvStatus>;
}

fn service_pending_rollback_tick(ops: &mut impl PendingRollbackTickOps) -> Result<(), NvStatus> {
    ops.publish_idle();
    ops.retry_rollback()
}

struct PmuPendingRollbackTick<'a, 'b, 'c> {
    hardware: &'a mut ClockHardware,
    io: &'a mut PmuIo<'b, 'c>,
    transport: &'a mut pmu_fbq::Transport,
}

impl PendingRollbackTickOps for PmuPendingRollbackTick<'_, '_, '_> {
    fn publish_idle(&mut self) {
        self.hardware.service_boost3(self.io, self.transport);
    }

    fn retry_rollback(&mut self) -> Result<(), NvStatus> {
        self.hardware.retry_rollback(self.io, self.transport)
    }
}

impl ClockHardware {
    /// Reports the MCLK failure latch at error level the one time it is set. A latched
    /// MCLK failure alone does not retire the runtime — it keeps serving at the retained
    /// clocks and rail, and without this only bring-up notes would record that boost is
    /// refused and the memory clock is unverified. A latch that coincides with a poisoned
    /// PMU queue (or exhausted rollback retries) and a pending rollback is retired by the
    /// worker like any other unrecoverable rollback.
    fn report_new_mclk_latch(&self, pci: *mut core::ffi::c_void, latched_before: bool) {
        if self.mclk_restore_failed && !latched_before {
            // SAFETY: every caller passes a `pci` token held live by its
            // register guard or lease for this call; the helper only logs
            // through the device and retains nothing.
            unsafe { nv_rs_gp10x_mclk_latch_log(pci) };
        }
    }

    fn at_baseline(&self) -> bool {
        !self.raised
            && !self.clock_changed
            && !self.voltage_changed
            && !self.mclk_p0_active
            && !self.mclk_restore_failed
    }

    /// True when a boost demand left work to roll back: a raised point, a saved wake
    /// point or any pending clock/voltage/MCLK change. A baseline or no-owner deep
    /// park has none of these and must not be reset by the periodic no-demand tick.
    fn boost_demand_was_applied(&self) -> bool {
        self.raised
            || self.park_resume.is_some()
            || self.clock_changed
            || self.voltage_changed
            || self.mclk_p0_active
            || self.mclk_restore_failed
    }

    fn rated_point(&self) -> OperatingPoint {
        gp10x_boost3::select_rated_operating_point(
            self.peak,
            self.boost3
                .as_deref()
                .map(|b3| (b3.ladder(), b3.rated_point)),
        )
    }

    /// Whether the GP102 idle park may run: Boost 3.0 present, hardware healthy, and
    /// the thermal/MCLK/rollback latches clear.
    fn idle_park_allowed(&self, transport_failed: bool) -> bool {
        self.gp102
            && self.boost3.is_some()
            && !transport_failed
            && !self.mclk_restore_failed
            && !self.thermal_guard.is_latched()
            && !self.has_pending_rollback()
            && !self
                .boost3
                .as_ref()
                .is_some_and(|b3| b3.faulted || b3.retire_requested)
    }

    fn set_live_pstate_flag(pci: *mut c_void, low_power: bool) {
        #[cfg(not(nv_rs_edu_guest))]
        {
            // SAFETY: every caller passes a live `pci` token from its
            // register guard or lease; the helper only reads the device's BDF
            // and retains nothing.
            let gpu_id = unsafe { nv_rs_pci_gpu_id(pci) };
            crate::rmapi_node::set_live_clock_state(gpu_id, low_power, 0);
        }
        #[cfg(nv_rs_edu_guest)]
        let _ = (pci, low_power);
    }

    fn cancel_idle_park(&mut self, pci: *mut c_void) {
        transfer_cancelled_deep_park(
            self.deep_idle,
            &mut self.clock_changed,
            &mut self.voltage_changed,
        );
        self.park_resume = None;
        // SAFETY: every caller passes `pci` from the live `LockedGpuRegisters`
        // guard it holds across this call, so the pointer to the GPU's
        // `struct nv_rs_pci` stays valid; the FFI only looks the runtime owner
        // up by that pointer and updates its wake-tick flag synchronously
        // without retaining the pointer.
        unsafe { nv_rs_runtime_set_wake_tick(pci, false) };
        Self::set_live_pstate_flag(pci, false);
        self.idle_park.reset();
    }

    /// Steps the PCIe link down to Gen1 when the GPU enters the idle park, as stock's
    /// P8 transition does through `_nv043038rm(a0, Lpwr, pstate, 2)` (`OBJBIF`
    /// per-P-state link configuration). The previous link speed is saved for the wake,
    /// owner release and teardown paths. Best effort: a failed retrain leaves the link
    /// where it is and the park continues.
    #[cfg(not(nv_rs_edu_guest))]
    fn park_pcie_gen(&mut self, io: &mut PmuIo<'_, '_>) {
        use nv_rs_core::gpu::pcie_bif::PcieSpeed;
        // SAFETY: `nv_rs_idle_pcie_gen` reads the module parameter with
        // `READ_ONCE` and takes no pointers, locks, or preconditions.
        if self.saved_idle_pcie_gen.is_some() || !unsafe { nv_rs_idle_pcie_gen() } {
            return;
        }
        let (reserved, pending) = io.aperture.guard.reserve_gp102_idle_recovery_slot();
        if !reserved {
            return;
        }
        if let Some(target) = pending {
            // The probe could not read UUIDs, so this reservation adopted a
            // waiting durable target. Transfer it to the per-GPU and runtime
            // state before refusing another downshift, which would overwrite
            // the pre-park speed.
            io.aperture.guard.retain_idle_pcie_gen(target);
            self.saved_idle_pcie_gen = Some(target);
            return;
        }
        match crate::pmu_bringup::step_idle_pcie_speed(
            io.aperture.guard,
            PcieSpeed::Gen1,
            true,
            true,
        ) {
            Ok((before, after)) if before > after => {
                self.saved_idle_pcie_gen = Some(before);
                io.note(
                    0x4c47_02cc,
                    (u32::from(before as u8) << 8) | u32::from(after as u8),
                );
            }
            Err(Some(prior)) if prior > PcieSpeed::Gen1 => {
                // The retrain may have completed at Gen1 despite a read or poll error:
                // retain the prior speed so wake and teardown restore it.
                self.saved_idle_pcie_gen = Some(prior);
                io.note(0x4c47_02cc, (u32::from(prior as u8) << 8) | 1);
            }
            _ => {}
        }
    }

    /// Restores the PCIe link speed saved by [`Self::park_pcie_gen`] before clocks or
    /// the rail move. Keeps the saved speed on every error and clears it only after
    /// a settled successful readback at or above the saved target, so a later wake,
    /// owner release or teardown retries an unconfirmed restore. When all three
    /// attempts fail, the target is also retained on the per-GPU state: the runtime
    /// clock owner is dropped at teardown, and the next open or device removal then
    /// retries the restore instead of losing the speed.
    #[cfg(not(nv_rs_edu_guest))]
    fn restore_pcie_gen(&mut self, io: &mut PmuIo<'_, '_>) {
        let Some(original) = self.saved_idle_pcie_gen else {
            return;
        };
        match restore_saved_pcie_gen(
            &mut self.saved_idle_pcie_gen,
            |speed| crate::pmu_bringup::step_idle_pcie_speed(io.aperture.guard, speed, false, true),
            // SAFETY: `nv_rs_os_busy_us` is a bounded busy-wait helper
            // (`udelay`) with no pointer or lock contract.
            |us| unsafe { nv_rs_os_busy_us(us) },
        ) {
            Some(PcieRestoreOutcome::Restored(after)) => {
                io.aperture.guard.clear_retained_idle_pcie_gen();
                io.note(
                    0x4c47_02cd,
                    (u32::from(original as u8) << 8) | u32::from(after as u8),
                );
            }
            Some(PcieRestoreOutcome::Pending(target)) => {
                io.aperture.guard.retain_idle_pcie_gen(target);
            }
            None => {}
        }
    }

    #[cfg(nv_rs_edu_guest)]
    fn park_pcie_gen(&mut self, _io: &mut PmuIo<'_, '_>) {}

    #[cfg(nv_rs_edu_guest)]
    fn restore_pcie_gen(&mut self, _io: &mut PmuIo<'_, '_>) {}

    /// Samples GPU activity for the idle park from the context, graphics status and
    /// indexed `NV_PFIFO_ENGINE_STATUS` words (the graphics engine plus the other
    /// runnable engines, so copy-only work is not missed). The RM activity epoch is
    /// not used: an idle GPU with no resident context still services telemetry
    /// polls, and those must not keep it out of the P8 park. `None` means the sample
    /// is unreadable and must be treated as active.
    fn sample_idle_activity(&mut self, io: &mut PmuIo<'_, '_>) -> Option<bool> {
        let pmc = io.register(gp10x_idle_park::PMC_ENABLE_REG).ok();
        let ctx = io
            .register(gp10x_idle_park::GRAPHICS_CURRENT_CONTEXT_REG)
            .ok();
        let gr = io.register(gp10x_idle_park::GRAPHICS_STATUS_REG).ok();
        let eng = io.register(gp10x_idle_park::ENGINE_STATUS_REG).ok();
        let others = (1..gp10x_idle_park::ENGINE_STATUS_COUNT).map(|tag| {
            let offset = gp10x_idle_park::ENGINE_STATUS_REG
                + tag as u32 * gp10x_idle_park::ENGINE_STATUS_STRIDE;
            io.register(offset).ok()
        });
        gp10x_idle_park::decode_register_activity(pmc, ctx, gr, eng, others)
    }

    /// Boosted point a parked GPU wakes to: the saved point rounded to the live ladder
    /// and clamped by the voltage ceiling, or rated when the governor is latched.
    fn idle_wake_point(&mut self, io: &mut PmuIo<'_, '_>) -> OperatingPoint {
        let Some(b3) = self.boost3.as_mut() else {
            return self.rated_point();
        };
        let rated = b3.rated_point();
        if b3.faulted || b3.gov.is_latched() {
            return rated;
        }
        let saved = self.park_resume.unwrap_or(self.current);
        let cap_uv = b3.effective_voltage_cap_uv(io);
        let point = b3.ladder().select_wake_point(saved, cap_uv);
        if point.clocks.gpc_khz < rated.clocks.gpc_khz {
            rated
        } else {
            point
        }
    }

    /// Sends one CLK `0x0d` fn `0x0c` client clock update (`_nv020897rm`) for
    /// the parked video domain and waits for its reply through the next
    /// synchronous PMU request (a read-only rail getter), checking the
    /// firmware status.  `restore` selects the P8 nominal clock instead of the
    /// P8 minimum; `transition` is the caller flag byte at +0x18.
    ///
    /// The request is posted asynchronously; only the retired reply of that
    /// exact sequence confirms (`Applied`) or refuses (`Refused`) the clock
    /// move. A reply from any other sequence, or a failed rail read after the
    /// post, leaves the outcome `Unconfirmed` so the caller keeps the restore
    /// obligation. An outer `Err` means the request was not posted.
    #[inline(never)]
    fn set_video_client(
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
        client: gp107_clock_transition::ParkedVideoClient,
        restore: bool,
        transition: u8,
    ) -> Result<VideoClientOutcome, NvStatus> {
        let mut request = [0u8; gp107_clock_transition::CLOCK_CLIENT_REQUEST_BYTES];
        let khz = if restore {
            client.restore_khz
        } else {
            client.target_khz
        };
        if restore {
            client.restore_request(transition, &mut request)?;
        } else {
            client.park_request(transition, &mut request)?;
        }
        let status = transport.execute(io, &mut request)?;
        if status != NvStatus::OK {
            io.note(0x4c47_02e2, (status.0 << 16) | (khz / 1000));
            return Err(status);
        }
        let sequence = transport.last_published_sequence();
        let rail = BoardGroups::read_logic_voltage(io, transport);
        let reply = match (&rail, sequence) {
            (Ok(_), Some(sequence)) => transport.retired_async_status(sequence),
            _ => None,
        };
        io.note(
            0x4c47_02e2,
            (u32::from(reply.unwrap_or(0xff)) << 16) | (khz / 1000),
        );
        Ok(video_client_outcome(rail, reply))
    }

    fn selected_deep_idle_point(&self) -> Option<OperatingPoint> {
        // The FLL-only fallback and the host-divider point share the P8-minimum
        // clocks; when the video-client guard refuses its point the park still
        // runs with the fallback (or the divider clocks at the boot rail).
        if self.deep_idle_video_nominal && self.deep_idle_fallback.is_some() {
            return self.deep_idle_fallback;
        }
        self.deep_idle_point
            .or(self.deep_idle_fallback)
            .or(self.deep_idle_divider.map(|divider| OperatingPoint {
                clocks: divider.clocks,
                rail: self.baseline.rail,
            }))
    }

    /// Re-reads the live temperature-compensated V/F curve and recomputes the
    /// parked targets. `false` means no live curve was read and the cached
    /// below-baseline rail cannot be trusted.
    fn refresh_deep_idle_curve(
        &mut self,
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
    ) -> bool {
        let usable = self
            .boost3
            .as_ref()
            .is_some_and(|b3| !b3.faulted && !b3.gov.is_latched());
        if !usable {
            return false;
        }
        let now = io.clock.monotonic_ns();
        self.refresh_boost3_curve(io, transport, now).is_ok()
    }

    fn parked_rail_below_live_floor(&self) -> bool {
        deep_idle_floor_exceeds_rail(self.selected_deep_idle_point(), self.current.rail.target_uv)
    }

    /// Steps the core FLL down from the restored P8 baseline to `deep_idle_point`
    /// (the VBIOS P8 minimum clocks at the V/F-curve rail for those clocks) in one
    /// descending CLK_0b request, as stock does: the request carries the lower rail
    /// with the lower clocks. Returns the active deep point, or `None` when no lower
    /// point is configured.
    ///
    /// On GP102 the park first moves the non-FLL video domain to its VBIOS P8
    /// minimum with CLK `0x0d` fn `0x0c` (`_nv020897rm`); the guard then evaluates
    /// the video V/F point at that parked clock. If the video request or the lower
    /// rail is refused, the video clock is restored and the FLL-only fallback point
    /// (video at the P8 nominal) is entered. A posted video request whose completion
    /// is unconfirmed keeps the video client and the restore obligation so wake and
    /// teardown still restore the nominal clock; only a confirmed refusal lets the
    /// fallback retire the video-client configuration.
    ///
    /// The FLL-only target rail is the maximum evaluated V/F point voltage of the
    /// parked domains (GPC at the P8-min clock, MCLK at 405 MHz, video at 405 MHz or
    /// 1080 MHz), never the GPC-only 450 mV floor (requesting that at 278/1088/1088
    /// MHz hung the GP102 with a PCIe completion timeout and PMU error 0x40 on
    /// 2026-12-20) and never above the boot baseline rail. The stock P8
    /// host-divider step then applies the stock-measured 650 mV rail when that rail
    /// is between the evaluated V/F floor and the boot rail. The guard evaluates the
    /// video domain at its nominal clock (the divider's video routing is not
    /// established), so the GTX 1080 Ti's video 1080 MHz point equals the boot rail
    /// and the stock 650 mV step is refused there; the deep park keeps the boot rail.
    #[inline(never)]
    fn enter_deep_idle(
        &mut self,
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
    ) -> Result<Option<OperatingPoint>, NvStatus> {
        if self.deep_idle {
            return Ok(Some(self.current));
        }
        if self.raised || self.has_pending_rollback() || self.mclk_p0_active {
            return Err(INVALID_STATE);
        }
        // The parked-domain V/F floor is temperature-compensated (PERF VFE
        // group 0x13/0x19 carries a TEMPERATURE variable) and the signed PMU
        // does not enforce the floor: requesting 450 mV below it hung the GP102
        // on 2026-12-20. Re-read the live curve before selecting a below-baseline
        // rail; without it, keep the boot baseline rail.
        let live_curve = self.refresh_deep_idle_curve(io, transport);
        let baseline = self.baseline;
        let mut target = match self.selected_deep_idle_point() {
            Some(point) => point,
            None => return Ok(None),
        };
        if !live_curve && target.rail.target_uv < baseline.rail.target_uv {
            target.rail = baseline.rail;
        }
        if target.rail.target_uv > baseline.rail.target_uv
            || target.rail.minimum_uv == 0
            || target.rail.minimum_uv > target.rail.target_uv
        {
            return Err(INVALID_STATE);
        }
        if target.clocks == baseline.clocks {
            return Ok(None);
        }
        let gp102 = self.gp102;
        let fll = self.fll.bytes();
        let rail_changed = target.rail != baseline.rail;
        let video = if self.deep_idle_point.is_some() && !self.deep_idle_video_nominal {
            self.video_client
        } else {
            None
        };
        let mut fallback_point = self.deep_idle_fallback.or_else(|| {
            self.deep_idle_divider.map(|divider| OperatingPoint {
                clocks: divider.clocks,
                rail: self.baseline.rail,
            })
        });
        if !live_curve
            && let Some(fallback) = fallback_point.as_mut()
            && fallback.rail.target_uv < baseline.rail.target_uv
        {
            fallback.rail = baseline.rail;
        }
        let mut video_moved = false;
        let mut video_confirmed_refused = false;
        let step = (|| {
            if let Some(client) = video {
                let outcome = Self::set_video_client(io, transport, client, false, 1)?;
                video_moved = outcome.clock_may_have_moved();
                if outcome.abort_status().is_some() && !video_moved {
                    // A posted clock that the firmware refused and that did not
                    // move is a confirmed refusal; track it separately from the
                    // restore obligation below.
                    video_confirmed_refused = true;
                }
                if let Some(status) = outcome.abort_status() {
                    return Err(status);
                }
            }
            let packet: &mut [u8; gp107_clock_transition::REQUEST_BYTES] = self
                .packet
                .bytes_mut()
                .try_into()
                .map_err(|_| INVALID_STATE)?;
            // Retain the upward-recovery obligation before the descending request:
            // only a verified baseline restore clears it.
            self.upward_restore_pending = true;
            if rail_changed && target.rail.target_uv < baseline.rail.target_uv {
                // The descending CLK request carries the lower rail record too, so
                // record a possible below-baseline rail before it is posted: failed
                // recovery must keep the obligation until a sufficient voltage is
                // verified.
                self.deep_rail_lowered = true;
            }
            BoardGroups::request_fll(io, transport, target, false, packet)?;
            BoardGroups::verify_fll(io, fll, target.clocks, gp102)?;
            if rail_changed {
                BoardGroups::set_logic_voltage(
                    io,
                    transport,
                    target.rail,
                    packet,
                    &mut self.voltage_changed,
                    gp102,
                )?;
            }
            if rail_changed {
                let duty = self.vid.expected_duty(target.rail.target_uv)?;
                BoardGroups::verify_voltage(io, transport, &self.vid, duty, target.rail.target_uv)?;
            }
            Ok(())
        })();
        match step {
            Ok(()) => {
                clear_verified_deep_park_voltage(&mut self.voltage_changed, rail_changed);
                self.deep_idle_video_nominal = false;
                self.video_lowered = video.is_some();
                // The lower FLL clocks are verified: record the applied
                // deep-idle state before the host-divider transaction so an
                // unconfirmed divider rollback still restores the baseline in
                // the ascending order and keeps the recovery flags.
                let mut record = DeepIdleRecord::new(self);
                record.begin_divider(target);
                record.apply(self);
                let outcome = if self.video_client.is_none() {
                    self.try_park_host_divider(io, transport, live_curve)
                } else {
                    DividerParkResult::Unavailable
                };
                let active = record.finish_divider(target, self.baseline.rail, outcome);
                record.apply(self);
                if let Some(lowered) =
                    deep_rail_lowered_after_outcome(self.current.rail, self.baseline.rail, outcome)
                {
                    self.deep_rail_lowered = lowered;
                }
                Ok(Some(active?))
            }
            Err(status) => {
                if video_moved {
                    if let Some(client) = video {
                        let outcome = {
                            let mut ops = PmuVideoRestoreOps {
                                io: &mut *io,
                                transport: &mut *transport,
                                vid: &self.vid,
                                packet: &mut self.packet,
                                baseline: baseline.rail,
                                gp102: self.gp102,
                                client,
                            };
                            restore_video_after_failed_park(&mut ops, rail_changed)
                        };
                        match outcome {
                            FailedParkVideoRestore::Restored => video_moved = false,
                            FailedParkVideoRestore::RailFailed => {}
                            FailedParkVideoRestore::VideoFailed(restore_status) => {
                                io.note(0x4c47_02e3, restore_status.0);
                            }
                        }
                    }
                }
                // Retry with the FLL-only fallback point (video at P8 nominal) so a
                // refused video client leaves the previous deep park intact.
                if let Some(fallback) = fallback_point {
                    let fallback_rail_changed = fallback.rail != baseline.rail;
                    // A failed first attempt can have lowered the hardware rail
                    // before its readback failed; the fallback rail must be
                    // requested and verified even when it equals the boot
                    // baseline, or the baseline rail is recorded from FLL
                    // verification alone while the rail stays lower.
                    let verify_fallback_rail =
                        deep_park_fallback_requires_rail(fallback_rail_changed, rail_changed);
                    let packet: &mut [u8; gp107_clock_transition::REQUEST_BYTES] = self
                        .packet
                        .bytes_mut()
                        .try_into()
                        .map_err(|_| INVALID_STATE)?;
                    let retried: Result<(), NvStatus> = (|| {
                        self.upward_restore_pending = true;
                        if verify_fallback_rail && fallback.rail.target_uv < baseline.rail.target_uv
                        {
                            self.deep_rail_lowered = true;
                        }
                        BoardGroups::request_fll(io, transport, fallback, false, packet)?;
                        BoardGroups::verify_fll(io, fll, fallback.clocks, gp102)?;
                        if verify_fallback_rail {
                            BoardGroups::set_logic_voltage(
                                io,
                                transport,
                                fallback.rail,
                                packet,
                                &mut self.voltage_changed,
                                gp102,
                            )?;
                        }
                        if verify_fallback_rail {
                            let duty = self.vid.expected_duty(fallback.rail.target_uv)?;
                            BoardGroups::verify_voltage(
                                io,
                                transport,
                                &self.vid,
                                duty,
                                fallback.rail.target_uv,
                            )?;
                        }
                        Ok(())
                    })();
                    if retried.is_ok() {
                        clear_verified_deep_park_voltage(
                            &mut self.voltage_changed,
                            verify_fallback_rail,
                        );
                        self.deep_idle_video_nominal = true;
                        io.note(0x4c47_02e4, fallback.rail.target_uv);
                        if video.is_some() && video_confirmed_refused {
                            // The video client is not in use at a lowered clock:
                            // the signed PMU refused the request (NOT_SUPPORTED
                            // on 580.178.04), or the nominal clock was confirmed
                            // restored. Keep the FLL-only point as the deep target
                            // so later parks skip the video client.
                            self.deep_idle_point = Some(fallback);
                            self.video_client = None;
                        }
                        self.video_lowered = video_moved;
                        let mut record = DeepIdleRecord::new(self);
                        record.begin_divider(fallback);
                        record.apply(self);
                        let outcome = self.try_park_host_divider(io, transport, live_curve);
                        let active = record.finish_divider(fallback, self.baseline.rail, outcome);
                        record.apply(self);
                        if let Some(lowered) = deep_rail_lowered_after_outcome(
                            self.current.rail,
                            self.baseline.rail,
                            outcome,
                        ) {
                            self.deep_rail_lowered = lowered;
                        }
                        return Ok(Some(active?));
                    }
                }
                // The descending request or its fallback may have applied clocks
                // and/or a lower rail before its readback failed: return to the
                // verified boot baseline and report the failure. Clocks rise back
                // to the baseline, so the baseline request uses the ascending order.
                let rail_uncertain = self.deep_rail_lowered;
                let rail_ready = if terminal_rail_before_baseline_fll(
                    rail_uncertain,
                    self.mclk_restore_failed,
                ) {
                    BoardGroups::raise_baseline_rail(
                        io,
                        transport,
                        &self.vid,
                        baseline.rail,
                        &mut self.packet,
                        self.gp102,
                    )
                    .is_ok()
                } else {
                    !rail_uncertain
                };
                let packet: &mut [u8; gp107_clock_transition::REQUEST_BYTES] = self
                    .packet
                    .bytes_mut()
                    .try_into()
                    .map_err(|_| INVALID_STATE)?;
                let fallback = if rail_ready {
                    BoardGroups::set_fll_requests(io, transport, fll, baseline, true, packet)
                } else {
                    Err(INVALID_STATE)
                };
                let rail_verified = !rail_uncertain
                    || match self.vid.expected_duty(baseline.rail.target_uv) {
                        Ok(duty) => BoardGroups::verify_voltage(
                            io,
                            transport,
                            &self.vid,
                            duty,
                            baseline.rail.target_uv,
                        )
                        .is_ok(),
                        Err(_) => false,
                    };
                let keep_lower_rail = self.deep_rail_lowered && !rail_verified;
                FailedParkState::terminal(
                    video_moved,
                    fallback.is_ok() && rail_verified,
                    keep_lower_rail,
                )
                .apply(self);
                Err(status)
            }
        }
    }

    /// Applies the stock P8 non-FLL host-divider step and rail once the FLL-only
    /// point is verified. Stock's P8 state has `0x8710_0006` in
    /// [`gp107_clock_transition::P8_HOST_DIVIDER_REGISTER`] (the nominal value is
    /// `0x8710_0003`) and a 650.0 mV rail. The step only runs when the V/F guard
    /// accepts the stock rail with the video domain at its nominal clock; on the
    /// GTX 1080 Ti that rail is below the video 1080 MHz point, so the step is
    /// refused. The signed runtime's own video clock
    /// client is not supported, so this pair is the reproducible P8 lowering.
    /// Both writes are readback-verified. On failure the baseline rail is
    /// restored and verified first (voltage before frequency), and the nominal
    /// divider is restored only after that; an unconfirmed rollback is reported
    /// as [`DividerParkFailure::Unconfirmed`].
    #[inline(never)]
    fn park_host_divider(
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
        vid: &gp107_voltage::ThermalVid,
        baseline: LogicRail,
        point: OperatingPoint,
        packet: &mut [u8; gp107_clock_transition::REQUEST_BYTES],
        parked: &mut bool,
    ) -> Result<(), DividerParkFailure> {
        let mut ops = PmuDividerOps {
            io,
            transport,
            vid,
            packet,
        };
        run_park_host_divider(&mut ops, baseline, point, parked)
    }

    /// Runs the stock P8 divider/rail step when the board's V/F guard accepted it
    /// and the PMU video clock client is not in use. Returns the parked point, the
    /// clean-rollback outcome carrying whether the baseline rail was restored, the
    /// unconfirmed outcome carrying the status and whether the baseline rail was
    /// verified, or `Unavailable` when no divider point or request packet exists.
    #[inline(never)]
    fn try_park_host_divider(
        &mut self,
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
        live_curve_ok: bool,
    ) -> DividerParkResult {
        if !live_curve_ok {
            return DividerParkResult::Unavailable;
        }
        let Some(point) = self.deep_idle_divider else {
            return DividerParkResult::Unavailable;
        };
        if point.rail.target_uv < self.baseline.rail.target_uv {
            // Record the possible below-baseline rail before the divider step's
            // VOLT SET; an unconfirmed rollback preserves this obligation.
            self.deep_rail_lowered = true;
        }
        let packet: &mut [u8; gp107_clock_transition::REQUEST_BYTES] =
            match self.packet.bytes_mut().try_into() {
                Ok(packet) => packet,
                Err(_) => return DividerParkResult::Unavailable,
            };
        match Self::park_host_divider(
            io,
            transport,
            &self.vid,
            self.baseline.rail,
            point,
            packet,
            &mut self.host_divider_parked,
        ) {
            Ok(()) => DividerParkResult::Parked(point),
            Err(DividerParkFailure::Clean {
                status,
                rail_restored,
            }) => {
                io.note(0x4c47_02e8, status.0);
                DividerParkResult::RolledBack { rail_restored }
            }
            Err(DividerParkFailure::Unconfirmed {
                status,
                rail_verified,
            }) => {
                io.note(0x4c47_02e8, status.0);
                DividerParkResult::Unconfirmed {
                    status,
                    rail_verified,
                }
            }
        }
    }

    /// Logs, once per runtime start after the first verified deep park, the live
    /// NAFLL status words of every domain the park does not program and the VBIOS P8
    /// bounds of the two P8-bounded domains its three-domain CLK_0b request does not
    /// carry (HAL domain 4 and video domain 7).
    ///
    /// Notes: `0x4c4702c6`..`0x4c4702c9` are the GPC2CLK (`0x132a58`), XBAR2CLK
    /// (`0x136458`), SYS2CLK (`0x136e58`) and NVDCLK (`0x136658`) NAFLL words (ndiv
    /// in bits 12:4, 1x clock = ndiv * 405 MHz / 32); `0x4c4702ca` and `0x4c4702cb`
    /// are the P8 `(min_mhz << 16) | max_mhz` of domain 4 and domain 7.
    fn log_deep_idle_domains(&mut self, io: &mut PmuIo<'_, '_>) {
        for (code, register) in [
            (0x4c47_02c6, 0x13_2a58),
            (0x4c47_02c7, 0x13_6458),
            (0x4c47_02c8, 0x13_6e58),
            (0x4c47_02c9, 0x13_6658),
        ] {
            let word = io.register(register).unwrap_or(0);
            io.note(code, word);
        }
        let rom = match self.rom.as_ref() {
            Some(rom) => rom.bytes(),
            None => return,
        };
        for (code, domain) in [(0x4c47_02ca, 4usize), (0x4c47_02cb, 7)] {
            if let Ok((min, max)) = gp107_clock_transition::p8_domain_bounds(rom, domain) {
                io.note(code, (u32::from(min) << 16) | u32::from(max));
            }
        }
    }

    fn publish_deep_idle_point(&mut self, io: &PmuIo<'_, '_>, target: OperatingPoint) {
        let pci = io.aperture.guard.pci_token();
        let cap_mw = self
            .boost3
            .as_mut()
            .map_or(0, |b3| b3.effective_power_limit_mw(io));
        crate::rmapi_node::gp10x_publish_transition_volt(
            pci,
            Some(target.rail.target_uv),
            cap_mw,
            Some(target.clocks.gpc_khz / 2000),
        );
    }

    #[inline(never)]
    fn park_for_idle(&mut self, io: &mut PmuIo<'_, '_>, transport: &mut pmu_fbq::Transport) {
        let pci = io.aperture.guard.pci_token();
        // A boosted runtime restores its P8 baseline first and saves the boosted point
        // for the wake; an idle GPU without a boost owner is already at the baseline.
        let resume = if self.raised {
            let resume = self.current;
            match self.restore(io, transport) {
                Ok(()) => Some(resume),
                Err(status) => {
                    io.note(0x4c47_02c2, status.0);
                    self.park_resume = None;
                    self.idle_park.abort_transition();
                    Self::set_live_pstate_flag(pci, false);
                    return;
                }
            }
        } else {
            None
        };
        self.park_resume = resume;
        match self.enter_deep_idle(io, transport) {
            Ok(Some(target)) => {
                io.note(0x4c47_02c4, target.clocks.gpc_khz);
                self.publish_deep_idle_point(io, target);
                if !self.deep_idle_notes_logged {
                    self.deep_idle_notes_logged = true;
                    io.note(0x4c47_02d5, target.rail.target_uv);
                    self.log_deep_idle_domains(io);
                }
            }
            Ok(None) => {}
            Err(status) => io.note(0x4c47_02c5, status.0),
        }
        self.park_pcie_gen(io);
        Self::set_live_pstate_flag(pci, true);
        io.note(
            0x4c47_02c0,
            resume.map_or(self.baseline.clocks.gpc_khz, |point| point.clocks.gpc_khz),
        );
        // SAFETY: `pci` comes from the live register guard held by `io`; the
        // helper looks the runtime owner up by that pointer and updates its
        // wake-tick flag synchronously without retaining it.
        unsafe { nv_rs_runtime_set_wake_tick(pci, true) };
    }

    #[inline(never)]
    fn wake_from_idle(
        &mut self,
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
    ) -> Result<(), NvStatus> {
        let pci = io.aperture.guard.pci_token();
        // SAFETY: `pci` comes from the live register guard held by `io`; the
        // helper looks the runtime owner up by that pointer and updates its
        // wake-tick flag synchronously without retaining it.
        unsafe { nv_rs_runtime_set_wake_tick(pci, false) };
        self.restore_pcie_gen(io);
        // A park with a saved boosted point wakes straight back to that ladder point;
        // a no-owner park was entered from the P8 baseline, so wake restores the
        // baseline and stays there until a boost demand raises it.
        let boosted = self.park_resume;
        // The saved boosted point predates any temperature drift during the park:
        // refresh the ladder before selecting the wake target so the V/F floor
        // is current. A refresh failure keeps the saved point (verified per step).
        if boosted.is_some()
            && self
                .boost3
                .as_ref()
                .is_some_and(|b3| !b3.faulted && !b3.gov.is_latched())
        {
            let now = io.clock.monotonic_ns();
            let _ = self.refresh_boost3_curve(io, transport, now);
        }
        let target = boosted.map_or(self.baseline, |_| self.idle_wake_point(io));
        // The verbose per-transition bring-up notes cost ~6 ms each on the
        // serial console; suppress them for this wake so the rail and MCLK
        // complete quickly. The 02c1/02c2 result note is still printed.
        io.quiet_transition = true;
        let result = if boosted.is_some() {
            self.raise_to(io, transport, target, true)
        } else if self.raised {
            // A boost demand already woke the GPU; keep its raised point.
            Ok(())
        } else {
            self.restore(io, transport)
        };
        io.quiet_transition = false;
        match result {
            Ok(()) => {
                self.park_resume = None;
                self.idle_park.reset();
                Self::set_live_pstate_flag(pci, false);
                io.note(0x4c47_02c1, target.clocks.gpc_khz);
                let eff_power_cap_mw = self
                    .boost3
                    .as_mut()
                    .map_or(0, |b3| b3.effective_power_limit_mw(io));
                publish_boost3_live_selection(pci, boost3_wake_publish(target, eff_power_cap_mw));
            }
            Err(status) => {
                io.note(0x4c47_02c2, status.0);
                if self.deep_idle {
                    // Hardware may still sit at the deep-idle point: keep the
                    // parked state and saved wake target until a retry succeeds.
                    Self::set_live_pstate_flag(pci, true);
                    // `wake_from_idle` cleared the wake tick before the transition.
                    // A failed wake that found nothing to roll back (e.g. the
                    // VID read failed before the first write) must re-enable it,
                    // or the parked GPU is only revisited on the 1000 ms tick
                    // instead of the 20 ms wake tick.
                    // SAFETY: `pci` comes from `io.aperture.guard.pci_token()`
                    // above, borrowed for this call; the FFI only looks the
                    // runtime owner up by that pointer and updates its wake-tick
                    // flag synchronously without retaining it.
                    unsafe { nv_rs_runtime_set_wake_tick(pci, true) };
                    self.idle_park.retain_parked_after_failed_wake();
                } else {
                    self.park_resume = None;
                    Self::set_live_pstate_flag(pci, false);
                    self.idle_park.abort_transition();
                }
            }
        }
        result
    }

    /// Advises the idle park once per runtime tick (request=None). It samples GPU
    /// activity and parks at the verified P8 baseline and then at the VBIOS P8
    /// minimum clocks after `idle_pstate_delay_s` of quiet samples, with or without
    /// a held CUDA boost owner (stock idles a GPU with no open CUDA context at the
    /// same P8 clocks); the saved boosted point is kept only when the park was
    /// entered from a raised state.
    #[inline(never)]
    fn service_idle_park(&mut self, io: &mut PmuIo<'_, '_>, transport: &mut pmu_fbq::Transport) {
        if !self.gp102 || self.boost3.is_none() {
            return;
        }
        let pci = io.aperture.guard.pci_token();
        if !self.idle_park_allowed(transport.has_failed()) {
            self.restore_pcie_gen(io);
            self.cancel_idle_park(pci);
            return;
        }
        // SAFETY: `nv_rs_idle_pstate` reads the module parameter with
        // `READ_ONCE` and takes no pointers, locks, or preconditions.
        let enabled = unsafe { nv_rs_idle_pstate() };
        // SAFETY: `nv_rs_idle_pstate_delay_s` reads the module parameter with
        // `READ_ONCE` and takes no pointers, locks, or preconditions.
        let delay_s = unsafe { nv_rs_idle_pstate_delay_s() };
        let now = io.clock.monotonic_ns();
        let previous_sample_ns = self.idle_park.last_sample_ns();
        let active = match self.sample_idle_activity(io) {
            Some(active) => active,
            // An unknown sample is activity: an unreadable register must never park a
            // busy GPU or keep a parked one down.
            None => true,
        };
        match self.idle_park.tick(now, enabled, delay_s, active) {
            gp10x_idle_park::IdleParkAction::None => {
                if self.idle_park.is_parked() && self.deep_idle {
                    let due = self.boost3.as_ref().is_some_and(|b3| {
                        !b3.faulted && !b3.gov.is_latched() && b3.curve_refresh_due(now)
                    });
                    if due
                        && (!self.refresh_deep_idle_curve(io, transport)
                            || self.parked_rail_below_live_floor())
                    {
                        let _ = self.wake_from_idle(io, transport);
                    }
                }
            }
            gp10x_idle_park::IdleParkAction::Park => self.park_for_idle(io, transport),
            gp10x_idle_park::IdleParkAction::Wake => {
                let gap_ms = previous_sample_ns
                    .map_or(0, |prev| now.wrapping_sub(prev) / 1_000_000)
                    .min(0x00ff_ffff) as u32;
                io.note(0x4c47_02c3, gap_ms << 8);
                let _ = self.wake_from_idle(io, transport);
            }
        }
    }

    fn raise(
        &mut self,
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
    ) -> Result<(), gp107_boost::DemandError> {
        if self.mclk_restore_failed || self.thermal_guard.is_latched() {
            if self.idle_park.is_parked() || self.park_resume.is_some() {
                let pci = io.aperture.guard.pci_token();
                self.restore_pcie_gen(io);
                self.cancel_idle_park(pci);
            }
            return Err(gp107_boost::latched_demand_error(
                INVALID_STATE,
                self.thermal_guard.is_latched(),
                self.at_baseline(),
            ));
        }
        if self.idle_park.is_parked() {
            io.note(0x4c47_02c3, 1);
            if self.park_resume.is_some() {
                return self
                    .wake_from_idle(io, transport)
                    .map_err(gp107_boost::DemandError::Unverified);
            }
            // A no-owner park only wakes to the baseline; a boost demand then raises
            // from that baseline to the rated point.
            self.wake_from_idle(io, transport)
                .map_err(gp107_boost::DemandError::Unverified)?;
        }
        // Idle service returns before the periodic curve refresh, so an acquire
        // refreshes the ladder before selecting its rated target rather than
        // requesting a stale temperature/voltage point.
        if !self.raised
            && self
                .boost3
                .as_ref()
                .is_some_and(|b3| !b3.faulted && !b3.gov.is_latched())
        {
            let now = io.clock.monotonic_ns();
            self.refresh_boost3_curve(io, transport, now)
                .map_err(gp107_boost::DemandError::Unverified)?;
        }
        let target = self.rated_point();
        self.raise_to(io, transport, target, false)
            .map_err(gp107_boost::DemandError::Unverified)
    }

    fn raise_to(
        &mut self,
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
        target: OperatingPoint,
        wake: bool,
    ) -> Result<(), NvStatus> {
        if self.raised {
            return Ok(());
        }
        if self.has_pending_rollback() && !self.can_retry_rollback(transport) {
            return Err(gp107_boost::RESET_REQUIRED);
        }
        if self.at_baseline() {
            // Already at the verified boot point: skip the restore's PMGR sample so a
            // wake does not spend a firmware round trip before the rail starts raising.
            if let Some(b3) = self.boost3.as_mut() {
                b3.fast_tick_on = false;
                b3.inject_transition_56 = false;
                b3.last_unmet_power_limit_mw = 0;
            }
        } else {
            self.restore(io, transport)?;
        }
        // Decide the MCLK scope from register reads alone, before the rail or any clock moves:
        // a board outside the observed scope boosts its core clocks and leaves DRAM at P8.
        // SAFETY: `nv_rs_gp10x_mclk_p0` reads the module parameter with
        // `READ_ONCE` and takes no pointers, locks, or preconditions.
        let mclk_p0 = self.gp102
            && unsafe { nv_rs_gp10x_mclk_p0() } == 3
            && !self.thermal_guard.p0_denied()
            && self.mclk_in_scope(io)?;
        let packet: &mut [u8; gp107_clock_transition::REQUEST_BYTES] = self
            .packet
            .bytes_mut()
            .try_into()
            .map_err(|_| INVALID_STATE)?;
        let (duty, actual_uv) = BoardGroups::read_vid(io, &self.vid)?;
        let clocks = BoardGroups::read_fll_requests(io, self.fll.bytes(), self.gp102)?;
        if self.vid.expected_duty(actual_uv)? != duty
            || actual_uv != BoardGroups::read_logic_voltage(io, transport)?
            || (!self.gp102 && actual_uv < target.rail.minimum_uv)
            || actual_uv >= target.rail.target_uv
            || clocks.gpc_khz >= target.clocks.gpc_khz
            || clocks.xbar_khz > target.clocks.xbar_khz
            || clocks.sys_khz > target.clocks.sys_khz
        {
            return Err(INVALID_STATE);
        }
        // A wake from deep idle reads the P8-minimum clocks; keep the boot baseline
        // so restore and teardown still return to the pre-PMU snapshot.
        if !self.deep_idle {
            self.baseline = OperatingPoint {
                clocks,
                rail: LogicRail {
                    target_uv: actual_uv,
                    minimum_uv: actual_uv,
                },
            };
        }
        io.note(0x4c47_01a6, duty);
        let video_lowered = self.video_lowered;
        let video_client = self.video_client;
        let result = (|| {
            let raised = BoardGroups::set_verified_voltage(
                io,
                transport,
                &self.vid,
                target.rail,
                packet,
                &mut self.voltage_changed,
                self.gp102,
            )?;
            io.note(0x4c47_01a7, raised);
            io.note(0x4c47_01aa, 1);
            // The boosted rail is applied: a partially completed boosted wake
            // must not let restore_gp102 lower it back to the baseline.
            self.deep_rail_lowered = false;
            if self.host_divider_parked {
                // The rail is above the park's value: the faster non-FLL clock
                // can come back before the FLLs rise.
                restore_host_divider(io, &mut self.host_divider_parked)?;
            }
            if video_lowered {
                if let Some(client) = video_client {
                    Self::set_video_client(io, transport, client, true, 0)?.applied()?;
                }
                self.video_lowered = false;
            }
            self.clock_changed = true;
            BoardGroups::request_fll(io, transport, target, true, packet)?;
            BoardGroups::verify_fll(io, self.fll.bytes(), target.clocks, self.gp102)?;
            Ok(())
        })();
        if let Err(error) = result {
            // An exhausted rollback belongs to the runtime, even when the
            // first acquire failed and the caller owns no boost reference.
            let rollback = self.restore_with_retries(io, transport);
            return Err(gp107_boost::failed_acquire_status(error, rollback));
        }
        // The boosted FLLs are verified above the baseline: the deep park is over.
        // Clear its retained restore direction before the MCLK operation so a
        // latched MCLK failure and a rejected ordinary restore cannot make the
        // last-resort teardown raise the baseline rail under the boosted FLLs.
        clear_deep_park_after_verified_boost(&mut self.deep_idle, &mut self.upward_restore_pending);
        self.deep_idle_video_nominal = false;
        self.deep_rail_lowered = false;
        if mclk_p0 {
            // An untouched failure leaves `mclk_restore_failed` clear, so this restore
            // lowers the core clocks and the rail again; a touched one refuses to, and the
            // boost point is then retained with no owner: that is `RESET_REQUIRED`, not an
            // ordinary rejection. A latched MCLK failure alone does not retire the runtime
            // (and skips periodic rollback retries); a latch that coincides with a poisoned
            // PMU queue (or exhausted rollback retries) and this pending rollback is retired
            // by the worker like any other unrecoverable rollback.
            if let Err(error) = self.raise_mclk_p0(io, transport) {
                let rollback = self.restore(io, transport);
                return Err(gp107_boost::failed_acquire_status(error, rollback));
            }
        }
        self.raised = true;
        self.current = target;
        if let Some(b3) = self.boost3.as_mut() {
            if !b3.faulted {
                let rated_idx = b3.ladder().rated_idx();
                let ladder_rated = b3.ladder().rated_point().unwrap_or(target);
                let wake_idx = if wake {
                    Some(b3.ladder().index_at_or_below(target.clocks.gpc_khz))
                } else {
                    None
                };
                b3.rated_point = ladder_rated;
                b3.last_logged_khz = target.clocks.gpc_khz;
                let fresh_tick = if wake {
                    b3.gov.on_wake_at(rated_idx)
                } else {
                    b3.gov.on_raise_at(rated_idx)
                };
                if fresh_tick {
                    if let Some(idx) = wake_idx {
                        b3.gov.rebase(idx);
                    }
                    b3.inject_transition_56 = false;
                    b3.last_unmet_power_limit_mw = 0;
                    b3.last_step_ns = 0;
                    // A wake refreshes the ladder on its first boost tick so a changed
                    // temperature or voltage ceiling applies immediately. Only a real
                    // refresh advances a non-wake refresh time.
                    if wake {
                        b3.last_refresh_ns = 0;
                        b3.last_refresh_attempt_ns = 0;
                    }
                    b3.fast_tick_on = true;
                    // SAFETY: `io` holds the live register guard whose
                    // `pci_token()` is valid for this call; the helper looks the
                    // runtime owner up by that pointer and updates its fast-tick
                    // flag synchronously without retaining it.
                    unsafe { nv_rs_runtime_set_fast_tick(io.aperture.guard.pci_token(), true) };
                } else {
                    b3.fast_tick_on = false;
                }
            }
        }
        io.note(0x4c47_01b3, target.clocks.gpc_khz);
        Ok(())
    }

    fn has_pending_video_restore(&self) -> bool {
        pending_video_restore(self.video_lowered, self.deep_idle)
    }

    fn has_pending_divider_restore(&self) -> bool {
        pending_divider_restore(self.host_divider_parked, self.deep_idle)
    }

    fn has_pending_rollback(&self) -> bool {
        rollback_pending(
            self.raised,
            self.clock_changed,
            self.voltage_changed,
            self.has_pending_video_restore(),
            self.has_pending_divider_restore(),
        )
    }

    fn can_retry_rollback(&self, transport: &pmu_fbq::Transport) -> bool {
        rollback_can_retry(transport.has_failed(), self.rollback_retries)
    }

    #[inline(never)]
    fn restore_with_retries(
        &mut self,
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
    ) -> Result<(), NvStatus> {
        let mut restored = self.restore(io, transport);
        while restored.is_err() && self.can_retry_rollback(transport) {
            restored = self.retry_rollback(io, transport);
        }
        restored
    }

    #[inline(never)]
    fn retry_rollback(
        &mut self,
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
    ) -> Result<(), NvStatus> {
        if !self.can_retry_rollback(transport) {
            return Err(INVALID_STATE);
        }
        self.rollback_retries += 1;
        io.note(0x4c47_01bd, u32::from(self.rollback_retries));
        self.restore(io, transport)
    }

    #[inline(never)]
    fn restore(
        &mut self,
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
    ) -> Result<(), NvStatus> {
        if self.gp102 {
            let result = gp107_boost::settle_retry_budget(
                self.restore_gp102(io, transport),
                &mut self.rollback_retries,
            );
            if restore_keeps_wake_tick(result.is_err(), self.has_pending_rollback()) {
                // Keep the 20 ms wake tick active while a parked clock restore
                // is left pending: the next ticks retry the bounded rollback
                // instead of leaving the video clock or host divider parked.
                // SAFETY: `io` is borrowed for this call and its
                // `aperture.guard` holds the GPU's retained lease and
                // register-operation lock, so the `pci_token()` pointer to the
                // live `struct nv_rs_pci` stays valid for the whole call;
                // `nv_rs_runtime_set_wake_tick` only looks the owner up by that
                // pointer and updates its wake-tick flag synchronously without
                // retaining it.
                unsafe { nv_rs_runtime_set_wake_tick(io.aperture.guard.pci_token(), true) };
            }
            return result;
        }
        if !self.voltage_changed && !self.clock_changed {
            return Ok(());
        }
        self.raised = false;
        if transport.has_failed() {
            io.note(0x4c47_01be, INVALID_STATE.0);
            return Err(INVALID_STATE);
        }
        let packet: &mut [u8; gp107_clock_transition::REQUEST_BYTES] = self
            .packet
            .bytes_mut()
            .try_into()
            .map_err(|_| INVALID_STATE)?;
        let fll_needed_restore = self.clock_changed;
        if fll_needed_restore {
            if !self.fll_restore_accepted {
                BoardGroups::request_fll(io, transport, self.baseline, false, packet)?;
                self.fll_restore_accepted = true;
            }
            BoardGroups::verify_fll(io, self.fll.bytes(), self.baseline.clocks, self.gp102)
                .inspect_err(|status| io.note(0x4c47_01b9, status.0))?;
            self.clock_changed = false;
            self.fll_restore_accepted = false;
            io.note(0x4c47_01ae, 1);
        }
        if self.voltage_changed {
            // A previous restore attempt may have reached the FLL baseline
            // before failing to lower the rail. Verify it is still there.
            if !fll_needed_restore {
                BoardGroups::verify_fll(io, self.fll.bytes(), self.baseline.clocks, self.gp102)
                    .inspect_err(|status| io.note(0x4c47_01b9, status.0))?;
            }
            let target = self.baseline.rail.target_uv;
            let duty = self.vid.expected_duty(target)?;
            if !self.voltage_restore_accepted {
                BoardGroups::set_logic_voltage(
                    io,
                    transport,
                    self.baseline.rail,
                    packet,
                    &mut self.voltage_changed,
                    false,
                )
                .inspect_err(|status| io.note(0x4c47_01ba, status.0))?;
                self.voltage_restore_accepted = true;
            }
            BoardGroups::verify_voltage(io, transport, &self.vid, duty, target)
                .inspect_err(|status| io.note(0x4c47_01bb, status.0))?;
            self.voltage_changed = false;
            self.voltage_restore_accepted = false;
            io.note(0x4c47_01a8, duty);
        }
        gp107_boost::settle_retry_budget(Ok(()), &mut self.rollback_retries)
    }
}

impl ClockHardware {
    fn restore_host_divider(&mut self, io: &mut PmuIo<'_, '_>) -> Result<(), NvStatus> {
        restore_host_divider(io, &mut self.host_divider_parked)
    }

    /// Restores the nominal video client clock after the baseline FLLs and rail
    /// are back. `video_lowered` is cleared only when firmware confirms the exact
    /// posted restore sequence (`Applied`); a refusal or an unconfirmed reply
    /// keeps the restore obligation for the caller.
    fn restore_video_client(
        &mut self,
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
    ) -> Result<(), NvStatus> {
        if !self.video_lowered {
            return Ok(());
        }
        let Some(client) = self.video_client else {
            self.video_lowered = false;
            return Ok(());
        };
        match Self::set_video_client(io, transport, client, true, 0)
            .and_then(VideoClientOutcome::applied)
        {
            Ok(()) => {
                self.video_lowered = false;
                Ok(())
            }
            Err(status) => {
                io.note(0x4c47_02e3, status.0);
                Err(status)
            }
        }
    }

    fn restore_gp102(
        &mut self,
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
    ) -> Result<(), NvStatus> {
        let pci = io.aperture.guard.pci_token();
        self.restore_pcie_gen(io);
        // SAFETY: `pci` comes from the live register guard held by `io`; both
        // helpers look the runtime owner up by that pointer and update their
        // fast-tick/wake-tick flags synchronously without retaining it.
        unsafe {
            nv_rs_runtime_set_fast_tick(pci, false);
            nv_rs_runtime_set_wake_tick(pci, false);
        }
        Self::set_live_pstate_flag(pci, false);
        if let Some(b3) = self.boost3.as_mut() {
            b3.fast_tick_on = false;
            b3.inject_transition_56 = false;
            b3.last_unmet_power_limit_mw = 0;
        }
        // A parked deep-idle FLL and rail are below the baseline snapshot: force both
        // restore steps so the boot clocks and rail come back before the baseline
        // readback. The baseline clocks are above the deep-idle clocks, so the
        // baseline CLK_0b request uses the ascending order.
        let restoring_from_deep =
            restore_fll_ascending(self.deep_idle, self.upward_restore_pending);
        if restoring_from_deep {
            self.clock_changed = true;
            self.voltage_changed = true;
        }
        // Voltage before frequency: when the stock P8 host-divider step was accepted
        // it left the rail at 650.0 mV, below the boot baseline. The baseline CLK_0b
        // request's ascending order only orders the host clock domains, so raise and
        // settle the rail first; the baseline FLL request then cannot run under the
        // parked rail. (The GTX 1080 Ti refuses that step, so its park is at baseline.)
        if early_baseline_rail_restore(
            restoring_from_deep,
            self.host_divider_parked,
            self.deep_rail_lowered,
            self.mclk_restore_failed,
        ) {
            BoardGroups::raise_baseline_rail(
                io,
                transport,
                &self.vid,
                self.baseline.rail,
                &mut self.packet,
                self.gp102,
            )?;
        }
        let transport_failed = transport.has_failed();
        let mclk_p0_active = self.mclk_p0_active;
        let fll = self.fll.bytes();
        let vid = &self.vid;
        let baseline = self.baseline;
        let active_subp0 = self.mclk_active_subp0;
        let seq_buf = self.seq_buf.as_mut().ok_or(INVALID_STATE)?;
        let packet_buf = &mut self.packet;
        let mclk_active_flag = &mut self.mclk_p0_active;
        let pci = io.aperture.guard.pci_token();
        let mut ctx = (io, transport, seq_buf, packet_buf, mclk_active_flag);
        let res = gp10x_mclk_p0::restore_mclk_clock_and_voltage(
            &mut ctx,
            transport_failed,
            gp10x_mclk_p0::RestoreFlags {
                mclk_restore_failed: &mut self.mclk_restore_failed,
                mclk_p0_active,
                clock_changed: &mut self.clock_changed,
                voltage_changed: &mut self.voltage_changed,
                raised: &mut self.raised,
            },
            |(io, transport, seq_buf, _, mclk_active_flag)| {
                Self::restore_mclk_p8_inner(io, transport, seq_buf, active_subp0, mclk_active_flag)
            },
            |(io, transport, _, packet_buf, _)| {
                let packet: &mut [u8; gp107_clock_transition::REQUEST_BYTES] = packet_buf
                    .bytes_mut()
                    .try_into()
                    .map_err(|_| INVALID_STATE)?;
                BoardGroups::set_fll_requests(
                    io,
                    transport,
                    fll,
                    baseline,
                    restoring_from_deep,
                    packet,
                )?;
                io.note(0x4c47_01ae, 1);
                Ok(())
            },
            |(io, transport, _, packet_buf, _)| {
                BoardGroups::lower_gp102_rail(io, transport, fll, vid, baseline, packet_buf)
            },
        );
        if res.is_ok() {
            let (io_ref, transport_ref, _, _, _) = ctx;
            // The FLL and rail are back at the baseline: the deep-idle park no
            // longer owns the lowered video clock, so a failed video restore
            // below leaves a pending video rollback for the worker to retry.
            self.current = self.baseline;
            self.deep_idle = false;
            self.deep_idle_video_nominal = false;
            self.deep_rail_lowered = false;
            self.upward_restore_pending = false;
            self.restore_video_client(io_ref, transport_ref)?;
            if self.host_divider_parked {
                // The baseline rail and clocks are back: restore the nominal
                // non-FLL divider after them (voltage before frequency).
                restore_host_divider(io_ref, &mut self.host_divider_parked)?;
            }
            if let Some(b3) = self.boost3.as_mut() {
                let b3: &mut Boost3State = b3;
                let sample = if b3.assume_power_mw != 0 {
                    Ok((Some(b3.assume_power_mw), 0))
                } else if !transport_ref.has_failed() {
                    Session::query_pmgr_power_mw(
                        io_ref,
                        transport_ref,
                        b3.cfg.ina3221,
                        &mut b3.pwr_mon_status,
                        &mut b3.pmgr_status,
                        b3.surface_only,
                        false,
                        None,
                    )
                } else {
                    Err(INVALID_STATE)
                };
                let eff_cap_mw = b3.effective_power_limit_mw(io_ref);
                match sample {
                    Ok((Some(mw), path)) => {
                        if path != 0 {
                            b3.surface_only = path == PMGR_POWER_PATH_CHANNEL_STATUS;
                            b3.note_pmgr_sample_once(
                                io_ref,
                                path,
                                mw,
                                path == PMGR_POWER_PATH_PWR_MONITOR_STATUS,
                            );
                        }
                        let (assume_power, volt_uv, power_mw, cap_mw, gpc_mhz) =
                            boost3_restore_publish_args(
                                b3.assume_power_mw,
                                self.baseline,
                                mw,
                                eff_cap_mw,
                            );
                        publish_boost3_live(pci, assume_power, volt_uv, power_mw, cap_mw, gpc_mhz);
                    }
                    // No sample now: keep the previous power reading, publish rail/clock only.
                    _ => crate::rmapi_node::gp10x_publish_transition_volt(
                        pci,
                        Some(self.baseline.rail.target_uv),
                        eff_cap_mw,
                        Some(self.baseline.clocks.gpc_khz / 2000),
                    ),
                }
            }
        }
        res
    }

    fn boost3_fast_tick(&self) -> bool {
        self.boost3.as_ref().is_some_and(|b3| b3.fast_tick_on)
    }

    fn clear_boost3_session_latch(&mut self) {
        if let Some(b3) = self.boost3.as_mut() {
            let rated_idx = b3.ladder().rated_idx();
            b3.gov.reset_at(rated_idx);
        }
    }

    fn boost3_above_rated(&self) -> bool {
        self.raised && gp10x_boost3::above_rated(self.current, self.rated_point())
    }

    #[inline(never)]
    fn transition_operating_point(
        &mut self,
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
        target: OperatingPoint,
    ) -> Result<(), NvStatus> {
        if target.rail.target_uv > gp10x_boost3::MAX_BOOST3_VOLTAGE_UV
            || target.rail.minimum_uv == 0
            || target.rail.target_uv < target.rail.minimum_uv
            || target.clocks.gpc_khz == 0
            || target.clocks.gpc_khz > u32::from(gp10x_boost3::MAX_BOOST3_GPC2_MHZ) * 1000
        {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        if target == self.current {
            return Ok(());
        }
        // A failure after the first request leaves the point unverified, not unchanged.
        let mut current = self.current;
        let mut ctx = (&mut *self, io, transport);
        let applied = gp10x_boost3::track_transition(
            &mut ctx,
            &mut current,
            target,
            |(hw, io, transport), cur, target| hw.apply_operating_point(io, transport, cur, target),
        );
        self.current = current;
        applied
    }

    #[inline(never)]
    fn apply_operating_point(
        &mut self,
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
        cur: OperatingPoint,
        target: OperatingPoint,
    ) -> Result<(), NvStatus> {
        let packet: &mut [u8; gp107_clock_transition::REQUEST_BYTES] = self
            .packet
            .bytes_mut()
            .try_into()
            .map_err(|_| INVALID_STATE)?;
        if target.rail.target_uv > cur.rail.target_uv {
            // Raising: voltage first, then clocks (ascending).
            let mut voltage_set = false;
            let _ = BoardGroups::set_verified_voltage(
                io,
                transport,
                &self.vid,
                target.rail,
                packet,
                &mut voltage_set,
                true,
            )?;
            BoardGroups::set_fll_requests(io, transport, self.fll.bytes(), target, true, packet)?;
        } else if target.rail.target_uv < cur.rail.target_uv {
            // Lowering: clocks first (descending), then voltage.
            BoardGroups::set_fll_requests(io, transport, self.fll.bytes(), target, false, packet)?;
            let mut voltage_set = false;
            let _ = BoardGroups::set_verified_voltage(
                io,
                transport,
                &self.vid,
                target.rail,
                packet,
                &mut voltage_set,
                true,
            )?;
        } else {
            let ascending = target.clocks.gpc_khz >= cur.clocks.gpc_khz;
            BoardGroups::set_fll_requests(
                io,
                transport,
                self.fll.bytes(),
                target,
                ascending,
                packet,
            )?;
        }
        Ok(())
    }

    #[inline(never)]
    fn emit_boost3_transition(
        &mut self,
        io: &PmuIo<'_, '_>,
        point: OperatingPoint,
        power_mw: Option<u32>,
        force_note: bool,
    ) {
        let eff_power_cap_mw = if let Some(b3) = self.boost3.as_mut() {
            if force_note || point.clocks.gpc_khz != b3.last_logged_khz {
                b3.last_logged_khz = point.clocks.gpc_khz;
                io.note(0x4c47_0268, point.clocks.gpc_khz);
                io.note(0x4c47_0269, point.rail.target_uv);
                io.note(0x4c47_026a, power_mw.unwrap_or(0));
            }
            b3.effective_power_limit_mw(io)
        } else {
            0
        };
        let pci = io.aperture.guard.pci_token();
        let gpc_mhz = Some(point.clocks.gpc_khz / 2000);
        publish_boost3_live_selection(
            pci,
            boost3_transition_publish(
                power_mw,
                Some(point.rail.target_uv),
                eff_power_cap_mw,
                gpc_mhz,
            ),
        );
    }

    #[inline(never)]
    fn fail_closed_step_down(
        &mut self,
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
        rated: OperatingPoint,
        power_mw: Option<u32>,
        rail_unverified: bool,
        power_already_published: bool,
    ) -> Result<(), NvStatus> {
        let pci = io.aperture.guard.pci_token();
        let eff_power_cap_mw = self
            .boost3
            .as_mut()
            .map_or(0, |b3| b3.effective_power_limit_mw(io));
        let assume_power = self
            .boost3
            .as_ref()
            .is_some_and(|b3| b3.assume_power_mw != 0);
        if !self.raised {
            publish_boost3_live(
                pci,
                assume_power,
                Some(self.current.rail.target_uv),
                power_mw.unwrap_or(0),
                eff_power_cap_mw,
                None,
            );
            return Ok(());
        }
        let curve_unverified = self
            .boost3
            .as_ref()
            .is_some_and(|b3| b3.curve_refresh_failed);
        if curve_unverified && !transport.has_failed() {
            // The cached rated rail came from the last verified V/F curve. With
            // that curve unverified, temperature may have raised the live V/F
            // requirement above it, so recover to the verified boot baseline
            // instead of lowering the rail to the cached rated point. A
            // successful restore clears `raised` and leaves `curve_refresh_failed`
            // set, so boosting stays disabled until a fresh curve rebuild succeeds.
            let restored = self.restore(io, transport);
            if let Err(status) = restored {
                io.note(0x4c47_026f, status.0);
                if let Some(b3) = self.boost3.as_mut().filter(|b3| !b3.retire_requested) {
                    b3.retire_requested = true;
                    io.note(0x4c47_027e, self.current.clocks.gpc_khz);
                }
            }
            return restored;
        }
        // The step-down can outlive the sample. Record it now; completion publishes
        // the rail without stamping this reading again. A failed transition leaves
        // the cached rail unverified, so withhold it instead of publishing it as a
        // measured sample.
        if rail_unverified && power_already_published {
            // The rail is unverified: invalidate voltage with a transition-only
            // update while keeping the already-published power sample's stamp.
            publish_boost3_live_selection(
                pci,
                boost3_failed_step_down_publish(
                    power_mw,
                    assume_power,
                    None,
                    eff_power_cap_mw,
                    None,
                ),
            );
        } else if let Some(mw) = power_mw.filter(|_| !power_already_published) {
            let volt_uv = (!rail_unverified).then_some(self.current.rail.target_uv);
            publish_boost3_live(pci, assume_power, volt_uv, mw, eff_power_cap_mw, None);
        }
        let mut current = self.current;
        // An unverified cached rail may name a point above the rail the failed
        // descent actually left. When the cached rail is below rated, raise and
        // verify the rated rail before any recovery clock request (voltage up is
        // safe at boosted clocks); when it is at or above rated, the descending
        // steps below keep clocks-before-voltage ordering.
        if rail_unverified && current.rail.target_uv < rated.rail.target_uv {
            if let Ok(packet) = self.packet.bytes_mut().try_into() {
                let packet: &mut [u8; gp107_clock_transition::REQUEST_BYTES] = packet;
                if BoardGroups::set_verified_voltage(
                    io, transport, &self.vid, rated.rail, packet, &mut false, true,
                )
                .is_ok()
                {
                    // The rated rail is now verified on hardware: record it in
                    // both copies so later voltage comparisons stay accurate.
                    self.current.rail = rated.rail;
                    current.rail = rated.rail;
                }
            }
        }
        let mut ctx = (self, io, transport);
        let outcome = gp10x_boost3::execute_fail_closed_step_down(
            &mut ctx,
            &mut current,
            rated,
            |(_, _, transport)| transport.has_failed(),
            |(hw, io, transport), target| {
                let inject_56 = hw.boost3.as_mut().is_some_and(|b3| {
                    let armed = b3.inject_transition_56;
                    b3.inject_transition_56 = false;
                    armed
                });
                if inject_56 {
                    io.note(
                        0x4c47_026c,
                        (1u32 << 24) | (0xfeu32 << 16) | NvStatus::NOT_SUPPORTED.0,
                    );
                    return Err(NvStatus::NOT_SUPPORTED);
                }
                hw.transition_operating_point(io, transport, target)
            },
            |(hw, io, transport), clocks_at_cur_rail| {
                let packet: &mut [u8; gp107_clock_transition::REQUEST_BYTES] = hw
                    .packet
                    .bytes_mut()
                    .try_into()
                    .map_err(|_| INVALID_STATE)?;
                BoardGroups::set_fll_requests(
                    io,
                    transport,
                    hw.fll.bytes(),
                    clocks_at_cur_rail,
                    false,
                    packet,
                )
            },
            |(hw, io, transport), rated_rail| {
                let packet: &mut [u8; gp107_clock_transition::REQUEST_BYTES] = hw
                    .packet
                    .bytes_mut()
                    .try_into()
                    .map_err(|_| INVALID_STATE)?;
                BoardGroups::set_verified_voltage(
                    io, transport, &hw.vid, rated_rail, packet, &mut false, true,
                )
                .map(|_| ())
            },
            |(hw, io, transport)| {
                let result = hw.restore(io, transport);
                match result {
                    Ok(()) => Ok(()),
                    Err(status) => {
                        // The clock step can clear `clock_changed` before the
                        // voltage step fails; report the verified baseline clocks.
                        let clocks = if !hw.clock_changed {
                            Some(hw.baseline.clocks)
                        } else {
                            None
                        };
                        Err((status, clocks))
                    }
                }
            },
        );
        let (hw, io, transport) = ctx;
        let confirmed = outcome.unconfirmed().map_or(Ok(()), Err);
        if confirmed.is_err() {
            if let Some(b3) = hw.boost3.as_mut().filter(|b3| !b3.retire_requested) {
                b3.retire_requested = true;
                io.note(0x4c47_027e, hw.current.clocks.gpc_khz);
            }
        }
        match outcome {
            gp10x_boost3::FailClosedOutcome::AlreadyAtRated => {
                // A transition failure can leave the cached rail and clock
                // unverified even when the unverified point is not above the
                // rated point; withhold them instead of publishing them as
                // measured samples.
                let volt_uv = (!rail_unverified).then_some(hw.current.rail.target_uv);
                // The pre-step-down publish above already stamped power_mw;
                // re-publishing it here would restamp the sample after the
                // rated-voltage step, so publish volt/cap/clock only.
                publish_boost3_live_selection(
                    pci,
                    boost3_failed_step_down_publish(
                        power_mw,
                        assume_power,
                        volt_uv,
                        eff_power_cap_mw,
                        (!rail_unverified).then_some(hw.current.clocks.gpc_khz / 2000),
                    ),
                );
            }
            gp10x_boost3::FailClosedOutcome::SteppedToRated => {
                hw.current = current;
                hw.emit_boost3_transition(io, current, power_mw, true);
            }
            gp10x_boost3::FailClosedOutcome::SteppedToRatedTwoPhase(err) => {
                io.note(0x4c47_026f, err.0);
                io.note(0x4c47_026b, 6u32 << 16 | 1);
                hw.current = current;
                if let Some(b3) = hw.boost3.as_mut() {
                    let rated_idx = b3.ladder().rated_idx();
                    b3.gov.record_transition_failure_at(rated_idx);
                    b3.fast_tick_on = false;
                }
                // SAFETY: `pci` comes from the live register guard held by
                // `io`; the helper looks the runtime owner up by that pointer
                // and updates its fast-tick flag synchronously without retaining it.
                unsafe { nv_rs_runtime_set_fast_tick(pci, false) };
                hw.emit_boost3_transition(io, current, power_mw, true);
            }
            gp10x_boost3::FailClosedOutcome::RestoredToBaseline(err) => {
                io.note(0x4c47_026f, err.0);
                io.note(0x4c47_026b, 6u32 << 16 | 2);
                if let Some(b3) = hw.boost3.as_mut() {
                    let rated_idx = b3.ladder().rated_idx();
                    b3.gov.record_transition_failure_at(rated_idx);
                    b3.fast_tick_on = false;
                }
                // SAFETY: `pci` comes from the live register guard held by
                // `io`; the helper looks the runtime owner up by that pointer
                // and updates its fast-tick flag synchronously without retaining it.
                unsafe { nv_rs_runtime_set_fast_tick(pci, false) };
            }
            gp10x_boost3::FailClosedOutcome::Failed {
                err,
                clocks_lowered,
                final_clocks,
            } => {
                if clocks_lowered && hw.current != hw.baseline {
                    // Publish the final verified FLL outcome, not the
                    // intermediate (rated) clock the caller asked for. When the
                    // baseline restore committed its own state, hw.current is
                    // already the baseline point and must not be overwritten.
                    if let Some(fc) = final_clocks {
                        hw.current.clocks = fc;
                    } else {
                        hw.current.clocks = current.clocks;
                    }
                }
                io.note(0x4c47_026f, err.0);
                if let Some(b3) = hw.boost3.as_mut() {
                    let rated_idx = b3.ladder().rated_idx();
                    b3.gov.record_transition_failure_at(rated_idx);
                    b3.fast_tick_on = false;
                    if transport.has_failed() {
                        b3.faulted = true;
                    }
                }
                // SAFETY: `pci` comes from the live register guard held by
                // `io`; the helper looks the runtime owner up by that pointer
                // and updates its fast-tick flag synchronously without retaining it.
                unsafe { nv_rs_runtime_set_fast_tick(pci, false) };
                let volt_uv = if transport.has_failed() || rail_unverified {
                    0
                } else {
                    hw.current.rail.target_uv
                };
                // A failed transition leaves the cached clock unverified:
                // withhold it (and the rail) unless a readback confirmed it.
                let gpc_mhz = if transport.has_failed() {
                    Some(0)
                } else if rail_unverified {
                    None
                } else {
                    Some(hw.current.clocks.gpc_khz / 2000)
                };
                publish_boost3_live_selection(
                    pci,
                    boost3_failed_step_down_publish(
                        power_mw,
                        assume_power,
                        Some(volt_uv),
                        eff_power_cap_mw,
                        gpc_mhz,
                    ),
                );
            }
        }
        confirmed
    }

    #[inline(never)]
    fn step_down_boost3_to_rated(
        &mut self,
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
    ) -> Result<(), NvStatus> {
        let rated = self.rated_point();
        if let Some(b3) = self.boost3.as_mut() {
            let rated_idx = b3.ladder().rated_idx();
            b3.gov.rebase(rated_idx);
        }
        if self.raised {
            return self.fail_closed_step_down(io, transport, rated, None, false, false);
        }
        Ok(())
    }

    #[inline(never)]
    fn refresh_boost3_curve(
        &mut self,
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
        now: u64,
    ) -> Result<(), NvStatus> {
        let rom = self.rom.as_ref().ok_or(INVALID_STATE)?.bytes();
        let fll = self.fll.bytes();
        let vid = &self.vid;
        let peak_gpc_khz = self.peak.clocks.gpc_khz;
        let running_khz = self.current.clocks.gpc_khz;
        let baseline = self.baseline;
        let gp102 = self.gp102;
        let video_client_active = self.video_client.is_some();
        let Some(b3) = self.boost3.as_mut() else {
            return Ok(());
        };
        b3.last_refresh_attempt_ns = now;
        let vrel = match Session::query_vfe_vrel_uv(io, transport, &mut b3.vfe_get_buf) {
            Ok(Some(uv)) => uv,
            Ok(None) => {
                b3.curve_refresh_failed = true;
                return Err(INVALID_STATE);
            }
            Err(err) => {
                b3.curve_refresh_failed = true;
                return Err(err);
            }
        };
        b3.vrel_uv = vrel;
        if let Err(err) =
            BoardGroups::read_clock_curve_ex(io, transport, b3.vf_status.bytes_mut(), false)
        {
            b3.curve_refresh_failed = true;
            return Err(err);
        }
        let b3: &mut Boost3State = b3;
        let vf_bytes = b3.vf_status.bytes();
        // Refresh rated_point from live temperature-compensated VF curve so warm re-acquires
        // and step-downs never request a stale cold-boot voltage below the live VF floor;
        // `self.peak` remains a frequency bound only. An unusable live rated point fails the
        // refresh and leaves the previous rated point as last-known state.
        let live_rated = gp107_clock_transition::boost_operating_point(rom, fll, vf_bytes).ok();
        let rated_point =
            match gp10x_boost3::select_refreshed_rated_point(live_rated, peak_gpc_khz, |uv| {
                vid.expected_duty(uv).is_ok()
            }) {
                Ok(point) => point,
                Err(err) => {
                    b3.curve_refresh_failed = true;
                    return Err(err);
                }
            };
        // Refresh the parked P8 targets from the same live V/F curve so a warm V/F floor
        // cannot rise above a cached cold-boot deep-idle rail.
        let live_deep_idle_point = gp102
            .then(|| {
                gp107_clock_transition::p8_min_operating_point(rom, fll, baseline, vf_bytes)
                    .ok()
                    .flatten()
            })
            .flatten();
        let live_deep_idle_fallback = gp102
            .then(|| {
                gp107_clock_transition::p8_fallback_operating_point(rom, fll, baseline, vf_bytes)
                    .ok()
                    .flatten()
            })
            .flatten();
        let live_deep_idle_divider = gp102
            .then(|| {
                gp107_clock_transition::p8_host_divider_operating_point(
                    rom, fll, baseline, vf_bytes,
                )
                .ok()
                .flatten()
            })
            .flatten();
        let delta = b3.cfg.gpc2_delta_khz();
        // SAFETY: `b3.ladder` is the live, initialized `Boost3Ladder` owned by
        // the `Boost3Box`; the box is used exclusively in this tick path.
        let ladder = unsafe { &mut *b3.ladder.ptr.as_ptr().cast::<gp10x_boost3::Boost3Ladder>() };
        if let Err(err) = ladder.populate_from_curve(rom, fll, vf_bytes, rated_point, delta, vrel) {
            b3.curve_refresh_failed = true;
            return Err(err);
        }
        b3.rated_point = rated_point;
        // The rebuild can move every index: put the governor back on the running point.
        b3.gov.rebase(ladder.index_at_or_below(running_khz));
        if gp102 {
            self.deep_idle_fallback = live_deep_idle_fallback;
            self.deep_idle_divider = live_deep_idle_divider;
            if video_client_active && !self.deep_idle_video_nominal {
                self.deep_idle_point = live_deep_idle_point;
            } else if self.deep_idle_point.is_some() {
                self.deep_idle_point = live_deep_idle_fallback;
            }
        }
        b3.last_refresh_ns = now;
        b3.curve_refresh_failed = false;
        Ok(())
    }

    /// The PMU transport died during a governor tick. Above rated, the step-down cannot be
    /// issued: it fails and requests retirement. At or below rated nothing needs lowering.
    #[inline(never)]
    fn boost3_transport_lost(
        &mut self,
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
        eff_power_limit_mw: u32,
    ) {
        let pci = io.aperture.guard.pci_token();
        let rated = self.rated_point();
        let _ = self.fail_closed_step_down(io, transport, rated, None, false, false);
        if let Some(b3) = self.boost3.as_mut() {
            b3.faulted = true;
            b3.fast_tick_on = false;
        }
        // SAFETY: `pci` comes from the live register guard held by `io`; the
        // helper looks the runtime owner up by that pointer and updates its
        // fast-tick flag synchronously without retaining it.
        unsafe { nv_rs_runtime_set_fast_tick(pci, false) };
        crate::rmapi_node::gp10x_publish_power_volt(
            pci,
            Some(0),
            0,
            eff_power_limit_mw,
            Some(0),
            None,
        );
        io.note(0x4c47_026f, INVALID_STATE.0);
    }

    #[inline(never)]
    fn service_boost3(&mut self, io: &mut PmuIo<'_, '_>, transport: &mut pmu_fbq::Transport) {
        if let Some(selection) = boost3_pending_rollback_publish(self.has_pending_rollback()) {
            publish_boost3_live_selection(io.aperture.guard.pci_token(), selection);
        }
        if self.mclk_restore_failed || self.thermal_guard.is_latched() {
            return;
        }
        let Some((cfg, last_step_ns, faulted, latched, rated)) = self.boost3.as_ref().map(|b3| {
            (
                b3.cfg,
                b3.last_step_ns,
                b3.faulted,
                b3.gov.is_latched(),
                b3.rated_point(),
            )
        }) else {
            return;
        };
        if transport.has_failed() {
            // Whatever killed the transport, nothing on the tick can lower an above-rated
            // point any more: the step-down reports that and asks for retirement.
            if self.raised && gp10x_boost3::above_rated(self.current, rated) {
                let _ = self.fail_closed_step_down(io, transport, rated, None, false, false);
            }
            return;
        }
        if faulted {
            return;
        }
        let pci = io.aperture.guard.pci_token();
        let now = io.clock.monotonic_ns();
        if !self.raised {
            // Keep hwmon power1_average live at 1 Hz while idle. A failed sample keeps the
            // previous one (aged out by POWER_SAMPLE_MAX_AGE_NS) instead of publishing 0.
            // The active rail is the parked point while deep idle, not the boot baseline:
            // publishing the baseline here would overwrite hwmon's parked voltage on every
            // idle power sample. A pending rollback withholds the rail on every tick: a
            // rate-limited or failed sample still invalidates it before returning so hwmon
            // cannot keep the pre-rollback voltage.
            let pending_rollback = self.has_pending_rollback();
            let rate_limited = last_step_ns != 0
                && now.wrapping_sub(last_step_ns) < gp10x_boost3::BOOST3_CURVE_REFRESH_NS;
            let fresh_sample = if rate_limited {
                None
            } else if let Some(b3) = self.boost3.as_mut() {
                let b3: &mut Boost3State = b3;
                b3.last_step_ns = now;
                let sample = if b3.assume_power_mw != 0 {
                    Ok((Some(b3.assume_power_mw), 0))
                } else {
                    Session::query_pmgr_power_mw(
                        io,
                        transport,
                        cfg.ina3221,
                        &mut b3.pwr_mon_status,
                        &mut b3.pmgr_status,
                        b3.surface_only,
                        false,
                        None,
                    )
                };
                match sample {
                    Ok((Some(mw), path)) => {
                        if path != 0 {
                            b3.surface_only = path == PMGR_POWER_PATH_CHANNEL_STATUS;
                            b3.note_pmgr_sample_once(
                                io,
                                path,
                                mw,
                                path == PMGR_POWER_PATH_PWR_MONITOR_STATUS,
                            );
                        }
                        Some((mw, b3.effective_power_limit_mw(io)))
                    }
                    _ => None,
                }
            } else {
                None
            };
            let assume_power_mw = self.boost3.as_ref().map_or(0, |b3| b3.assume_power_mw);
            if let Boost3IdlePublish::Publish(selection) = boost3_idle_publish(
                self.current,
                pending_rollback,
                assume_power_mw,
                fresh_sample,
            ) {
                publish_boost3_live_selection(pci, selection);
            }
            return;
        }
        if latched {
            // Context is latched at rated after repeated failures; ensure clocks are never boosted.
            if gp10x_boost3::above_rated(self.current, rated) {
                let _ = self.fail_closed_step_down(io, transport, rated, None, false, false);
            }
            return;
        }
        if last_step_ns != 0
            && now.wrapping_sub(last_step_ns) < gp10x_boost3::BOOST3_TICK_INTERVAL_NS
        {
            return;
        }
        if let Some(b3) = self.boost3.as_mut() {
            b3.last_step_ns = now;
        }

        // Test-only one-shot transition 0x56 fault injection (mode 4).
        let inject =
            // SAFETY: `nv_rs_gp10x_boost3_inject_fault` reads the module
            // parameter with `READ_ONCE` and takes no pointers, locks, or
            // preconditions.
            gp10x_boost3::Boost3InjectFault::from_param(unsafe { nv_rs_gp10x_boost3_inject_fault() });
        if inject == gp10x_boost3::Boost3InjectFault::TransitionNotSupportedOnce
            && consume_inject_fault(inject)
        {
            io.note(0x4c47_026f, NvStatus::NOT_SUPPORTED.0);
            if let Some(b3) = self.boost3.as_mut() {
                let rated_idx = b3.ladder().rated_idx();
                b3.gov.record_transition_failure_at(rated_idx);
                b3.fast_tick_on = false;
            }
            // SAFETY: `pci` comes from the live register guard held by `io`;
            // the helper looks the runtime owner up by that pointer and updates
            // its fast-tick flag synchronously without retaining it.
            unsafe { nv_rs_runtime_set_fast_tick(pci, false) };
            let _ = self.fail_closed_step_down(io, transport, rated, None, false, false);
            return;
        }

        let temp_c = io
            .register(gp10x_mclk_p0::GP100_THERM_SENSOR_REG)
            .ok()
            .and_then(gp10x_mclk_p0::decode_gp100_temp_c);
        let mut fault = if temp_c.is_none() {
            gp10x_boost3::Boost3FaultKind::TempUnavailable
        } else {
            gp10x_boost3::Boost3FaultKind::None
        };
        let mut power_acquired_ns = None;
        let power_mw = if let Some(b3) = self.boost3.as_mut() {
            let b3: &mut Boost3State = b3;
            if b3.assume_power_mw != 0 {
                Some(b3.assume_power_mw)
            } else {
                match Session::query_pmgr_power_mw(
                    io,
                    transport,
                    cfg.ina3221,
                    &mut b3.pwr_mon_status,
                    &mut b3.pmgr_status,
                    b3.surface_only,
                    true,
                    Some(&mut b3.inject_transition_56),
                ) {
                    Ok((Some(mw), path)) => {
                        // Keep the sample's acquisition time across the
                        // optional curve refresh below.
                        power_acquired_ns = Some(io.clock.monotonic_ns());
                        if path != 0 {
                            b3.surface_only = path == PMGR_POWER_PATH_CHANNEL_STATUS;
                            b3.note_pmgr_sample_once(
                                io,
                                path,
                                mw,
                                path == PMGR_POWER_PATH_PWR_MONITOR_STATUS,
                            );
                        }
                        Some(mw)
                    }
                    Ok((None, _)) => {
                        fault = gp10x_boost3::Boost3FaultKind::PowerImplausible;
                        None
                    }
                    Err(_) => {
                        fault = gp10x_boost3::Boost3FaultKind::PowerRpcError;
                        None
                    }
                }
            }
        } else {
            None
        };
        let eff_power_limit_mw = match self.boost3.as_mut() {
            Some(b3) => b3.effective_power_limit_mw(io),
            None => return,
        };
        if transport.has_failed() {
            self.boost3_transport_lost(io, transport, eff_power_limit_mw);
            return;
        }

        let refresh_due = self
            .boost3
            .as_ref()
            .is_some_and(|b3| b3.curve_refresh_due(now));
        if fault == gp10x_boost3::Boost3FaultKind::None && refresh_due {
            if self.refresh_boost3_curve(io, transport, now).is_err() {
                fault = gp10x_boost3::Boost3FaultKind::CurveRefreshError;
            }
            if transport.has_failed() {
                self.boost3_transport_lost(io, transport, eff_power_limit_mw);
                return;
            }
        }

        let (outcome, target, live_rated, floor_point, consec, sess, log_unmet) = {
            let Some(b3) = self.boost3.as_mut() else {
                return;
            };
            let eff_thermal_target_c = b3.effective_thermal_target_c(io);
            let eff_voltage_cap_uv = b3.effective_voltage_cap_uv(io);
            let len = b3.ladder().len();
            let rated_idx = b3.ladder().rated_idx();
            let floor_idx = gp10x_boost3::effective_floor_idx(
                rated_idx,
                b3.cfg.rated_power_mw,
                eff_power_limit_mw,
                b3.cfg.thermal_target_c,
                eff_thermal_target_c,
            );
            let cap_idx = b3.ladder().cap_index_for_voltage(eff_voltage_cap_uv);
            if b3.curve_refresh_failed {
                // A failed rebuild leaves the ladder stale: keep the governor's
                // recovery restriction until a later rebuild succeeds.
                b3.gov.hold_recovery();
            }
            let outcome = b3.gov.step_with_floor(
                temp_c,
                power_mw,
                fault,
                len,
                rated_idx,
                floor_idx,
                cap_idx,
                eff_power_limit_mw,
                eff_thermal_target_c,
                self.thermal_guard.p0_denied(),
            );
            let log_unmet = if outcome.power_limit_unmet {
                if outcome.power_limit_unmet_entered
                    || b3.last_unmet_power_limit_mw != eff_power_limit_mw
                {
                    b3.last_unmet_power_limit_mw = eff_power_limit_mw;
                    true
                } else {
                    false
                }
            } else {
                b3.last_unmet_power_limit_mw = 0;
                false
            };
            let rated_point = b3.rated_point();
            let target = b3.ladder().get(outcome.target_idx).unwrap_or(rated_point);
            let floor_point = b3.ladder().get(floor_idx).unwrap_or(rated_point);
            (
                outcome,
                target,
                rated_point,
                floor_point,
                b3.gov.consecutive_failures(),
                b3.gov.session_failures(),
                log_unmet,
            )
        };

        if outcome.fail_closed {
            io.note(0x4c47_026b, ((fault as u32) << 16) | (consec & 0xffff));
            if outcome.newly_latched {
                io.note(0x4c47_026b, (5u32 << 16) | (sess & 0xffff));
                if let Some(b3) = self.boost3.as_mut() {
                    b3.fast_tick_on = false;
                }
                // SAFETY: `pci` comes from the live register guard held by
                // `io`; the helper looks the runtime owner up by that pointer
                // and updates its fast-tick flag synchronously without retaining it.
                unsafe { nv_rs_runtime_set_fast_tick(pci, false) };
            }
            let _ = self.fail_closed_step_down(io, transport, live_rated, power_mw, false, false);
            return;
        }

        if outcome.recovered {
            io.note(0x4c47_026b, (7u32 << 16) | (sess & 0xffff));
        }

        if log_unmet {
            let draw_mw = power_mw.unwrap_or(0);
            io.note(0x4c47_0278, eff_power_limit_mw);
            io.note(0x4c47_0279, draw_mw);
            // SAFETY: `pci` comes from the live register guard held by `io`;
            // the helper only logs through the device and retains nothing.
            unsafe {
                nv_rs_gp10x_boost3_power_unmet_log(
                    pci,
                    eff_power_limit_mw,
                    draw_mw,
                    floor_point.clocks.gpc_khz / 2000,
                    floor_point.rail.target_uv / 1000,
                );
            }
        }

        // Publish a fresh VID decode, not the requested rail: `None` when the
        // read fails invalidates in0_input explicitly; power and clock still publish.
        let measured_uv = BoardGroups::read_vid(io, &self.vid).ok().map(|(_, uv)| uv);
        let tick = gp107_voltage::steady_tick_publish(measured_uv, power_mw.unwrap_or(0), None);
        let assume_power = self
            .boost3
            .as_ref()
            .is_some_and(|b3| b3.assume_power_mw != 0);
        if assume_power {
            publish_boost3_live(
                pci,
                true,
                tick.volt_uv,
                tick.power_mw,
                eff_power_limit_mw,
                tick.gpc_mhz,
            );
        } else {
            crate::rmapi_node::gp10x_publish_power_volt(
                pci,
                tick.volt_uv,
                tick.power_mw,
                eff_power_limit_mw,
                tick.gpc_mhz,
                power_acquired_ns,
            );
        }

        if target != self.current {
            if let Err(err) = self.transition_operating_point(io, transport, target) {
                io.note(0x4c47_026f, err.0);
                if let Some(b3) = self.boost3.as_mut() {
                    let rated_idx = b3.ladder().rated_idx();
                    b3.gov.record_transition_failure_at(rated_idx);
                    b3.fast_tick_on = false;
                }
                // SAFETY: `pci` comes from the live register guard held by
                // `io`; the helper looks the runtime owner up by that pointer
                // and updates its fast-tick flag synchronously without retaining it.
                unsafe { nv_rs_runtime_set_fast_tick(pci, false) };
                let _ = self.fail_closed_step_down(io, transport, live_rated, power_mw, true, true);
                return;
            }
            self.emit_boost3_transition(io, target, power_mw, false);
        }
    }
}

impl ClockHardware {
    /// Teardown with `mclk_restore_failed` latched; see `gp10x_mclk_p0::teardown_last_resort`.
    ///
    /// The P0 -> P8 scripts are replayed only when DRAM was left at P0 by a failure that
    /// predates this teardown: `restore()` has just run them if the latch is new, and a
    /// latch without `mclk_p0_active` means SEQ2 never completed, a state SEQ3 was never
    /// observed from. `mclk_p0_active` also stays set when a restore failed after SEQ3
    /// (DRAM at P5 or P8), so the replay additionally needs the clock registers to read
    /// P0. In every case the rail moves only on a positive P8 readback.
    #[inline(never)]
    fn teardown_last_resort(
        &mut self,
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
        latched_before: bool,
    ) -> gp10x_mclk_p0::TeardownOutcome {
        let transport_failed = transport.has_failed();
        let unretired_request = transport.has_cancelled_request();
        let retry_mclk = latched_before && self.mclk_p0_active;
        let restoring_from_deep =
            restore_fll_ascending(self.deep_idle, self.upward_restore_pending);
        let fll = self.fll.bytes();
        let vid = &self.vid;
        let baseline = self.baseline;
        let active_subp0 = self.mclk_active_subp0;
        let Some(seq_buf) = self.seq_buf.as_mut() else {
            return gp10x_mclk_p0::TeardownOutcome::MclkRestoreFailed(INVALID_STATE);
        };
        let packet_buf = &mut self.packet;
        let mclk_active_flag = &mut self.mclk_p0_active;
        let mut ctx = (io, transport, seq_buf, packet_buf, mclk_active_flag);
        gp10x_mclk_p0::teardown_last_resort(
            &mut ctx,
            gp10x_mclk_p0::TeardownFlags {
                transport_failed,
                unretired_request,
                retry_mclk,
                restore_rail_before_clock: restoring_from_deep,
                clock_changed: &mut self.clock_changed,
                voltage_changed: &mut self.voltage_changed,
            },
            |(io, _, _, _, _)| {
                let (Ok(mux_f0), Ok(ref_coeff), Ok(ref_sdm), Ok(dram_coeff)) = (
                    io.register(0x0013_73f0),
                    io.register(0x0013_2024),
                    io.register(0x0013_2034),
                    io.register(0x0013_2004),
                ) else {
                    return false;
                };
                io.note(0x4c47_01f3, mux_f0);
                io.note(0x4c47_01f4, dram_coeff);
                gp10x_mclk_p0::mclk_reads_p0(mux_f0, ref_coeff, ref_sdm, dram_coeff)
            },
            |(io, transport, seq_buf, _, mclk_active_flag)| {
                Self::restore_mclk_p8_inner(io, transport, seq_buf, active_subp0, mclk_active_flag)
            },
            |(io, _, _, _, _)| Self::read_mclk_p8_status(io, true).is_ok(),
            |(io, transport, _, packet_buf, _)| {
                BoardGroups::raise_baseline_rail(
                    io,
                    transport,
                    vid,
                    baseline.rail,
                    packet_buf,
                    true,
                )
            },
            |(io, transport, _, packet_buf, _)| {
                let packet: &mut [u8; gp107_clock_transition::REQUEST_BYTES] = packet_buf
                    .bytes_mut()
                    .try_into()
                    .map_err(|_| INVALID_STATE)?;
                BoardGroups::set_fll_requests(
                    io,
                    transport,
                    fll,
                    baseline,
                    restoring_from_deep,
                    packet,
                )?;
                io.note(0x4c47_01ae, 1);
                Ok(())
            },
            |(io, transport, _, packet_buf, _)| {
                BoardGroups::lower_gp102_rail(io, transport, fll, vid, baseline, packet_buf)
            },
        )
    }

    #[inline(never)]
    fn read_mclk_p8_status(io: &mut PmuIo<'_, '_>, record_notes: bool) -> Result<(), NvStatus> {
        let mux_f0 = io.register(0x0013_73f0)?;
        let ref_coeff = io.register(0x0013_2024)?;
        let ref_sdm = io.register(0x0013_2034)?;
        if record_notes {
            io.note(0x4c47_01f1, mux_f0);
            io.note(0x4c47_01f2, ref_coeff);
        }
        if gp10x_mclk_p0::mclk_reads_p8(mux_f0, ref_coeff, ref_sdm) {
            Ok(())
        } else {
            Err(INVALID_STATE)
        }
    }

    /// Confirms saved FLL requests, regulator VID, and (on GP102) safe P8 MCLK by BAR0
    /// readback without issuing any PMU command. The video client clock has no BAR0
    /// readback, and the Falcon reset does not restore it, so teardown confirms its
    /// nominal restore through the posted CLK 0x0d sequence instead.
    #[inline(never)]
    fn verify_baseline_readback(&self, io: &mut PmuIo<'_, '_>) -> Result<(), NvStatus> {
        BoardGroups::verify_fll(io, self.fll.bytes(), self.baseline.clocks, self.gp102)?;
        let uv = self.baseline.rail.target_uv;
        let duty = self.vid.expected_duty(uv)?;
        if BoardGroups::read_vid(io, &self.vid)? != (duty, uv) {
            return Err(INVALID_STATE);
        }
        if self.gp102 {
            Self::read_mclk_p8_status(io, false)?;
        }
        Ok(())
    }

    #[inline(never)]
    fn read_mclk_counter_khz(io: &mut PmuIo<'_, '_>) -> Result<u32, NvStatus> {
        // nvgpu gp106/clk_gp106.c@1ae0167:146-225 (dramdiv4_rec_clk1 * 4)
        const CFG: u32 = 0x0013_2128;
        const CNT: u32 = 0x0013_212c;
        let save = io.register(CFG)?;
        let raw: Result<u32, NvStatus> = (|| {
            io.write_register(CFG, 0x0100_0000)?;
            let _ = io.register(CFG)?;
            for _ in 0..50 {
                // SAFETY: `nv_rs_os_busy_us` is a bounded busy-wait helper
                // (`udelay`) with no pointer or lock contract.
                unsafe { nv_rs_os_busy_us(20) };
                if io.register(CNT)? == 0 {
                    break;
                }
            }
            io.write_register(CFG, 0x3011_6978)?;
            let _ = io.register(CFG)?;
            // SAFETY: `nv_rs_os_busy_us` is a bounded busy-wait helper
            // (`udelay`) with no pointer or lock contract.
            unsafe { nv_rs_os_busy_us(1200) };
            io.register(CNT)
        })();
        // The saved configuration goes back on every exit, a failed sample included. A
        // restore that cannot be written, or that reads back a different word, is noted
        // and nothing more: the sample stands and a diagnostic never fails or latches
        // the transition it describes.
        let _ = io.write_register(CFG, 0x0100_0000);
        let _ = io.register(CFG);
        match io.write_register(CFG, save).and_then(|()| io.register(CFG)) {
            Err(status) => io.note(0x4c47_01f5, status.0),
            Ok(readback) => {
                if let Some(noted) = gp10x_mclk_p0::mclk_counter_cfg_mismatch(save, readback) {
                    io.note(0x4c47_01f5, noted);
                }
            }
        }
        Ok(raw?.saturating_mul(4))
    }

    /// Diagnostic only: a snapshot that cannot be read is noted and never fails, aborts
    /// or latches the MCLK transition it describes. It is not read-only: the frequency
    /// sample arms the `0x132128` counter and puts its configuration back.
    #[inline(never)]
    fn log_mclk_snapshot(io: &mut PmuIo<'_, '_>, tag: u32) {
        io.note(0x4c47_01d0, tag);
        if let Err(err) = Self::read_mclk_snapshot(io) {
            io.note(0x4c47_01ee, err.0);
        }
    }

    #[inline(never)]
    fn read_mclk_snapshot(io: &mut PmuIo<'_, '_>) -> Result<(), NvStatus> {
        let cnt = Self::read_mclk_counter_khz(io)?;
        io.note(0x4c47_01d1, cnt);
        let r24 = io.register(0x0013_2024)?;
        let r00 = io.register(0x0013_2000)?;
        let r04 = io.register(0x0013_2004)?;
        let f0 = io.register(0x0013_73f0)?;
        let f4 = io.register(0x0013_73f4)?;
        let r90 = io.register(0x0013_7390)?;
        let d638 = io.register(0x0000_d638)?;
        io.note(0x4c47_01d2, r24);
        io.note(0x4c47_01d4, r00);
        io.note(0x4c47_01d5, r04);
        io.note(0x4c47_01d6, (f0 & 0xffff) | ((f4 & 0xffff) << 16));
        io.note(0x4c47_01d7, r90);
        io.note(0x4c47_01d8, d638);
        let mut st_pack = 0u32;
        for fbp in 0..gp10x_mclk_p0::FBP_COUNT {
            let st = io.register(0x0090_0974 + (fbp as u32) * gp10x_mclk_p0::FBP_STRIDE)?;
            st_pack |= (st & 0xf) << (fbp * 4);
        }
        io.note(0x4c47_01ea, st_pack);
        Ok(())
    }

    #[inline(never)]
    fn log_mclk_restore_fault(io: &mut PmuIo<'_, '_>) {
        io.note(0x4c47_01e0, 0xdead);
        for &(note, reg) in &MCLK_RESTORE_FAULT_REGISTERS {
            if let Ok(v) = io.register(reg) {
                io.note(note, v);
            }
        }
        let mut st_pack = 0u32;
        for fbp in 0..gp10x_mclk_p0::FBP_COUNT {
            if let Ok(st) = io.register(0x0090_0974 + (fbp as u32) * gp10x_mclk_p0::FBP_STRIDE) {
                st_pack |= (st & 0xf) << (fbp * 4);
            }
        }
        io.note(0x4c47_01ea, st_pack);
    }

    /// Scope guard of the MCLK switch: reads only. The RAM strap is read from
    /// `0x10ebb0 & 0x1f` where stock GP10x `_nv060177rm` reads it; the raw word is
    /// noted as `0x4c47_02ea`. A failed read of any of the seven probe words is
    /// `IO_ERROR` and is not cached; a readable layout outside the traced scope is
    /// `NOT_SUPPORTED`. Host tests cover `gp10x_mclk_p0::mclk_probe_scope`.
    #[inline(never)]
    fn verify_gp102_scope(io: &mut PmuIo<'_, '_>) -> Result<u8, NvStatus> {
        let strap = io.register(gp10x_mclk_p0::RAM_STRAP_REGISTER)?;
        io.note(0x4c47_02ea, strap);
        let probe = gp10x_mclk_p0::ScopeProbe {
            boot0: io.register(0x0000_0000)?,
            pci_id: io.register(gp10x_mclk_p0::PCI_CONFIG_MIRROR)?,
            strap,
            fbp_count: io.register(0x0002_2438)?,
            fuse_subp0: io.register(0x0002_1c00)?,
            fuse_fbpa: io.register(gp10x_mclk_p0::FUSE_OPT_FBPA)?,
            fuse_fbp: io.register(gp10x_mclk_p0::FUSE_OPT_FBP)?,
        };
        match gp10x_mclk_p0::mclk_probe_scope(&probe) {
            Err(_) => {
                // Not a refusal of the board: the caller propagates it and asks again later.
                if let Some(word) = probe.failed_word() {
                    io.note(0x4c47_01ef, word);
                }
                Err(IO_ERROR)
            }
            Ok(None) => {
                // The refused identity, so a log shows which term of the guard said no.
                io.note(0x4c47_01eb, probe.pci_id);
                io.note(
                    0x4c47_01ec,
                    (probe.boot0 >> 20) | ((probe.strap & gp10x_mclk_p0::RAM_STRAP_MASK) << 14),
                );
                // The full fuse words the FBP layout was decoded from.
                io.note(0x4c47_01ed, probe.fuse_subp0);
                io.note(0x4c47_02a1, probe.fuse_fbpa);
                io.note(0x4c47_02a2, probe.fuse_fbp);
                // Which rule said no (`gp10x_mclk_p0::ScopeRefusal`): identity, unknown fuse
                // bits, a device with no accept rule, or a layout its rule does not name.
                if let Err(reason) = gp10x_mclk_p0::gp102_scope(&probe) {
                    io.note(0x4c47_02a3, reason as u32);
                }
                Err(NvStatus::NOT_SUPPORTED)
            }
            Ok(Some(active_subp0)) => {
                io.note(
                    0x4c47_01d3,
                    u32::from(active_subp0) | ((probe.fuse_subp0 & 0xff) << 8),
                );
                Ok(active_subp0)
            }
        }
    }

    #[inline(never)]
    fn write_seq_words_in(
        seq_buf: &mut ImageBuffer,
        build: impl FnOnce(&mut [u32]) -> Option<usize>,
    ) -> Result<usize, NvStatus> {
        let bytes = seq_buf.bytes_mut();
        let words_cap = bytes.len() / 4;
        if !bytes.as_ptr().cast::<u32>().is_aligned() {
            return Err(INVALID_STATE);
        }
        // SAFETY: the pointer is aligned for u32 (checked above; ImageBuffer is a page-aligned
        // kernel allocation), `words_cap * 4` bytes lie inside the exclusively borrowed buffer,
        // and every bit pattern is a valid u32.
        let words =
            unsafe { core::slice::from_raw_parts_mut(bytes.as_mut_ptr().cast::<u32>(), words_cap) };
        build(words).ok_or(INVALID_STATE)
    }

    #[inline(never)]
    fn write_seq_words(
        &mut self,
        build: impl FnOnce(&mut [u32]) -> Option<usize>,
    ) -> Result<usize, NvStatus> {
        Self::write_seq_words_in(self.seq_buf.as_mut().ok_or(INVALID_STATE)?, build)
    }

    #[inline(never)]
    fn run_seq_words_in(
        seq_buf: &ImageBuffer,
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
        word_count: usize,
        sequence: u32,
    ) -> Result<NvStatus, NvStatus> {
        use pmu_fbq::Io;
        if transport.has_failed() {
            return Err(INVALID_STATE);
        }
        let byte_len = word_count * 4;
        if byte_len == 0 || byte_len > gp10x_mclk_p0::SEQ_MAX_BYTES {
            return Err(INVALID_STATE);
        }
        let bytes = &seq_buf.bytes()[..byte_len];
        io.surface_write(gp10x_mclk_p0::SEQ_SURFACE_OFFSET, bytes)?;
        let mut rpc = gp10x_mclk_p0::build_seq_rpc(byte_len as u32);
        io.note(0x4c47_0205, (sequence << 16) | byte_len as u32);
        let res = transport.execute_on(io, pmu_fbq::Queue::High, &mut rpc);
        io.note(
            0x4c47_0206,
            (sequence << 16) | res.unwrap_or_else(|status| status).0,
        );
        let packed = u32::from(rpc[5]) | (u32::from(rpc[4]) << 8) | ((byte_len as u32) << 16);
        io.note(0x4c47_01dc, packed);
        let status = res?;
        if status != NvStatus::OK {
            return Err(status);
        }
        Ok(status)
    }

    #[inline(never)]
    fn run_seq_words(
        &mut self,
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
        word_count: usize,
        sequence: u32,
    ) -> Result<NvStatus, NvStatus> {
        if self.mclk_restore_failed || transport.has_failed() {
            return Err(INVALID_STATE);
        }
        Self::run_seq_words_in(
            self.seq_buf.as_ref().ok_or(INVALID_STATE)?,
            io,
            transport,
            word_count,
            sequence,
        )
    }

    #[inline(never)]
    fn write_fbpa_050_all(io: &mut PmuIo<'_, '_>, high_speed: bool) -> Result<(), NvStatus> {
        for fbp in 0..gp10x_mclk_p0::FBP_COUNT {
            let reg = gp10x_mclk_p0::FBPA_050_BASE + (fbp as u32) * gp10x_mclk_p0::FBP_STRIDE;
            let cur = io.register_checked(reg)?;
            io.write_register(reg, gp10x_mclk_p0::fbpa_050_rmw(cur, high_speed))?;
        }
        Ok(())
    }

    #[inline(never)]
    fn write_pairs(io: &mut PmuIo<'_, '_>, pairs: &[(u32, u32)]) -> Result<(), NvStatus> {
        for &(reg, val) in pairs {
            io.write_register(reg, val)?;
        }
        Ok(())
    }

    /// Scope of the MCLK switch, cached after the first conclusive answer. `Ok(false)` is a
    /// board outside the observed scope; nothing has been written and nothing is latched.
    #[inline(never)]
    fn mclk_in_scope(&mut self, io: &mut PmuIo<'_, '_>) -> Result<bool, NvStatus> {
        if !self.mclk_scope_checked {
            let scope = gp10x_mclk_p0::mclk_scope_decision(Self::verify_gp102_scope(io))?;
            if let Some(active_subp0) = scope {
                self.mclk_active_subp0 = active_subp0;
            }
            self.mclk_supported = scope.is_some();
            self.mclk_scope_checked = true;
        }
        Ok(self.mclk_supported)
    }

    #[inline(never)]
    fn init_mclk_once(
        &mut self,
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
    ) -> Result<(), NvStatus> {
        if self.mclk_restore_failed || transport.has_failed() {
            return Err(INVALID_STATE);
        }
        if self.mclk_init_done {
            return Ok(());
        }
        if !self.mclk_in_scope(io)? {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        let active_subp0 = self.mclk_active_subp0;
        self.mclk_touched = true;
        // Phase A: cold-boot THERM/FBPA CG/LTC init (L445543, L445584, L445593, L445626-445627)
        // and FBIO delay/shadow bank preload (L445633-445842).
        // Evidence class: original-driver mmiotrace observation
        // (reports/original-mmiotrace-gp102-mclk-p0/mmiotrace.txt).
        Self::write_pairs(io, &gp10x_mclk_p0::FBPA_CG_INIT)?;
        Self::write_pairs(io, &gp10x_mclk_p0::FBIO_SHADOW_BANK_INIT)?;
        // Phase B: training pattern RAM + initial P8 calibration (0x137300=0x20000103 at L866647).
        // Evidence class: original-driver mmiotrace observation
        // (reports/original-mmiotrace-gp102-mclk-p0/mmiotrace.txt:865556-868371).
        Self::write_fbpa_050_all(io, false)?;
        Self::write_pairs(io, &gp10x_mclk_p0::FBPA_04XX_SAFE)?;
        for idx in 0..gp10x_mclk_p0::PATTERN_ENTRIES {
            let writes = gp10x_mclk_p0::pattern_ram_writes(idx).ok_or(INVALID_STATE)?;
            Self::write_pairs(io, &writes)?;
        }
        io.write_register(0x0013_7300, 0x2000_0103)?;
        let n1 = self.write_seq_words(|w| gp10x_mclk_p0::build_seq1_init_p8(active_subp0, w))?;
        self.run_seq_words(io, transport, n1, 1)?;
        Self::write_pairs(io, &gp10x_mclk_p0::FBPA_04XX_SAFE)?;
        Self::write_fbpa_050_all(io, false)?;
        self.mclk_init_done = true;
        Ok(())
    }

    #[inline(never)]
    fn raise_mclk_p0(
        &mut self,
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
    ) -> Result<(), NvStatus> {
        if self.mclk_restore_failed || transport.has_failed() {
            return Err(INVALID_STATE);
        }
        if self.mclk_p0_active {
            return Ok(());
        }
        self.mclk_touched = false;
        let res: Result<(), NvStatus> = (|| {
            self.init_mclk_once(io, transport)?;
            let active_subp0 = self.mclk_active_subp0;
            self.mclk_touched = true;
            // Phase C: P8 (405 MHz) -> P0 (5508 MHz) (0x132000=0x98010000 at L874408, 0x137300 at L874465).
            // Evidence class: original-driver mmiotrace observation
            // (reports/original-mmiotrace-gp102-mclk-p0/mmiotrace.txt:873062-875620).
            Self::write_fbpa_050_all(io, false)?;
            Self::write_pairs(io, &gp10x_mclk_p0::FBPA_04XX_SAFE)?;
            io.write_register(0x0013_2000, 0x9801_0000)?;
            io.write_register(0x0013_7300, 0x2000_0103)?;
            let dram_coeff = io.register_checked(0x0013_2004)?;
            let pad_b00 = io.register_checked(0x009a_0b00)?;
            let pad_b08 = io.register_checked(0x009a_0b08)?;
            let pad_b18 = io.register_checked(0x009a_0b18)?;
            let mrs14 = io.register_checked(0x009a_035c)?;
            io.note(0x4c47_01d5, dram_coeff);
            io.note(0x4c47_01d9, pad_b08);
            io.note(0x4c47_01da, pad_b18);
            let n2 = self.write_seq_words(|w| {
                gp10x_mclk_p0::build_seq2_p8_to_p0(
                    active_subp0,
                    pad_b00,
                    pad_b08,
                    pad_b18,
                    dram_coeff,
                    mrs14,
                    w,
                )
            })?;
            self.run_seq_words(io, transport, n2, 2)?;
            self.mclk_p0_active = true;
            // Verify per-FBP GDDR5X training status straight after SEQ2, before any further
            // write (0x900974 + fbp*0x4000 == 0 on active subpartitions; Evidence class:
            // original-driver mmiotrace observation L875199, ahead of the host post-writes
            // at L875609-875610).
            for fbp in 0..gp10x_mclk_p0::FBP_COUNT {
                let mask = gp10x_mclk_p0::training_status_mask(active_subp0, fbp);
                let st =
                    io.register_checked(0x0090_0974 + (fbp as u32) * gp10x_mclk_p0::FBP_STRIDE)?;
                if !gp10x_mclk_p0::training_passed(st, mask)? {
                    io.note(0x4c47_01df, 0x4000_0000 | ((fbp as u32) << 8) | (st & 0xff));
                    Self::log_mclk_snapshot(io, 0x0302);
                    return Err(INVALID_STATE);
                }
            }
            Self::write_pairs(io, &gp10x_mclk_p0::FBPA_04XX_P0)?;
            Self::write_fbpa_050_all(io, true)?;
            Self::log_mclk_snapshot(io, 0x0302);
            Ok(())
        })();
        if let Err(err) = res {
            io.note(0x4c47_01df, err.0);
        }
        // Fail closed only when DRAM state may have changed: a refusal or read error before
        // the first FBPA/FBIO/SEQ write leaves memory at P8 and the boost restorable.
        gp10x_mclk_p0::settle_mclk_operation(self.mclk_touched, &mut self.mclk_restore_failed, res)
    }

    #[inline(never)]
    fn restore_mclk_p8_inner(
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
        seq_buf: &mut ImageBuffer,
        active_subp0: u8,
        mclk_p0_active: &mut bool,
    ) -> Result<(), NvStatus> {
        if transport.has_failed() {
            return Err(INVALID_STATE);
        }
        if !*mclk_p0_active {
            return Ok(());
        }
        let res: Result<(), NvStatus> = (|| {
            // Phase D1: P0 (5508 MHz) -> P5 (810 MHz) (0x137300 at L1044177).
            // Evidence class: original-driver mmiotrace observation
            // (reports/original-mmiotrace-gp102-mclk-p0/mmiotrace.txt:1044065-1050081).
            Self::write_fbpa_050_all(io, false)?;
            Self::write_pairs(io, &gp10x_mclk_p0::FBPA_04XX_SAFE)?;
            io.write_register(0x0013_7300, 0x2000_0103)?;
            let pad_b08 = io.register_checked(0x009a_0b08)?;
            let pad_b18 = io.register_checked(0x009a_0b18)?;
            let n3 = Self::write_seq_words_in(seq_buf, |w| {
                gp10x_mclk_p0::build_seq3_p0_to_p5(active_subp0, pad_b08, pad_b18, w)
            })?;
            Self::run_seq_words_in(seq_buf, io, transport, n3, 3)?;
            Self::write_pairs(io, &gp10x_mclk_p0::FBPA_04XX_P5)?;
            Self::write_fbpa_050_all(io, true)?;
            Self::log_mclk_snapshot(io, 0x0303);

            // Phase D2: P5 (810 MHz) -> P8 (405 MHz) (0x137300 at L1083593).
            // Evidence class: original-driver mmiotrace observation
            // (reports/original-mmiotrace-gp102-mclk-p0/mmiotrace.txt:1083449-1087563).
            Self::write_fbpa_050_all(io, false)?;
            Self::write_pairs(io, &gp10x_mclk_p0::FBPA_04XX_SAFE)?;
            io.write_register(0x0013_7300, 0x2000_0103)?;
            let n4 = Self::write_seq_words_in(seq_buf, |w| {
                gp10x_mclk_p0::build_seq4_p5_to_p8(active_subp0, w)
            })?;
            Self::run_seq_words_in(seq_buf, io, transport, n4, 4)?;
            Self::write_pairs(io, &gp10x_mclk_p0::FBPA_04XX_SAFE)?;
            Self::write_fbpa_050_all(io, false)?;
            // The SEQ RPC reply alone does not establish that the PLL/training
            // waits inside SEQ3/SEQ4 completed; require the same positive P8
            // register readback the teardown path uses before reporting the
            // restore and clearing `mclk_p0_active`, so a failed transition
            // cannot let the caller lower the rail.
            Self::read_mclk_p8_status(io, false)?;
            *mclk_p0_active = false;
            Self::log_mclk_snapshot(io, 0x0304);
            Ok(())
        })();
        if let Err(err) = res {
            io.note(0x4c47_01df, err.0 | 0x8000_0000);
            Self::log_mclk_restore_fault(io);
        }
        res
    }

    #[inline(never)]
    fn restore_mclk_p8(
        &mut self,
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
    ) -> Result<(), NvStatus> {
        if self.mclk_restore_failed || transport.has_failed() {
            return Err(INVALID_STATE);
        }
        let res = Self::restore_mclk_p8_inner(
            io,
            transport,
            self.seq_buf.as_mut().ok_or(INVALID_STATE)?,
            self.mclk_active_subp0,
            &mut self.mclk_p0_active,
        );
        if res.is_err() {
            self.mclk_restore_failed = true;
        }
        res
    }

    /// Samples the die temperature once a second and acts on a trip. It keeps sampling with
    /// an MCLK failure latched or the PMU transport dead: the step-down or restore is then
    /// refused, and `ThermalGuard::settle` turns that into a retirement request.
    #[inline(never)]
    fn service_thermal_guard(
        &mut self,
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
    ) {
        // SAFETY: `nv_rs_gp10x_mclk_p0` reads the module parameter with
        // `READ_ONCE` and takes no pointers, locks, or preconditions.
        let active = unsafe { nv_rs_gp10x_mclk_p0() } != 0
            // SAFETY: `nv_rs_gp10x_boost3` reads the module parameter with
            // `READ_ONCE` and takes no pointers, locks, or preconditions.
            || unsafe { nv_rs_gp10x_boost3() } != 0
            || self.mclk_p0_active
            || self.boost3.is_some()
            || self.mclk_restore_failed
            || self.thermal_guard.p0_denied();
        if !active || self.thermal_guard.is_latched() {
            return;
        }
        let now = io.clock.monotonic_ns();
        if self.thermal_last_sample_ns != 0
            && now.wrapping_sub(self.thermal_last_sample_ns)
                < gp10x_mclk_p0::THERMAL_SAMPLE_INTERVAL_NS
        {
            return;
        }
        self.thermal_last_sample_ns = now;
        let temp_c = io
            .register(gp10x_mclk_p0::GP100_THERM_SENSOR_REG)
            .ok()
            .and_then(gp10x_mclk_p0::decode_gp100_temp_c);
        // SAFETY: `nv_rs_gp10x_thermal_trip_c` reads the module parameter with
        // `READ_ONCE` and takes no pointers, locks, or preconditions.
        let trip_override_c = unsafe { nv_rs_gp10x_thermal_trip_c() };
        let action = self.thermal_guard.sample(
            temp_c,
            self.mclk_p0_active || self.boost3_above_rated(),
            self.mclk_restore_failed,
            trip_override_c,
        );
        let acted = match action {
            gp10x_mclk_p0::ThermalAction::None => Ok(()),
            gp10x_mclk_p0::ThermalAction::StepDownMclkP8 => {
                io.note(0x4c47_0240, temp_c.unwrap_or(0));
                let stepped = self.step_down_boost3_to_rated(io, transport);
                let restored = self
                    .restore_mclk_p8(io, transport)
                    .inspect_err(|err| io.note(0x4c47_0243, err.0));
                stepped.and(restored)
            }
            gp10x_mclk_p0::ThermalAction::HardLatch => {
                io.aperture.guard.latch_gp10x_thermal_hard();
                io.note(0x4c47_0242, temp_c.unwrap_or(0xffff));
                self.restore(io, transport)
                    .inspect_err(|err| io.note(0x4c47_0244, err.0))
            }
            gp10x_mclk_p0::ThermalAction::CooldownCleared => {
                io.note(0x4c47_0241, temp_c.unwrap_or(0));
                Ok(())
            }
        };
        if self.thermal_guard.settle(action, acted, self.at_baseline()) {
            io.note(0x4c47_0245, temp_c.unwrap_or(0xffff));
        }
    }

    fn service_mclk_p0(
        &mut self,
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
        mode: u32,
    ) -> Result<(), NvStatus> {
        if self.mclk_restore_failed || self.thermal_guard.is_latched() || transport.has_failed() {
            return Err(INVALID_STATE);
        }
        self.mclk_touched = false;
        let res = match mode {
            0 => self.restore_mclk_p8(io, transport),
            1 => self.probe_mclk_seq(io, transport),
            // Gate 2 (Probe 2): FBIO shadow bank init + pattern RAM + SEQ1_init at 405 MHz.
            2 => self
                .init_mclk_once(io, transport)
                .map(|()| Self::log_mclk_snapshot(io, 0x0201)),
            // Mode 3 activates P0 automatically during CUDA boost (ClockHardware::raise).
            3 => self.mclk_in_scope(io).and_then(|supported| {
                if supported {
                    Self::log_mclk_snapshot(io, 0x0300);
                    Ok(())
                } else {
                    Err(NvStatus::NOT_SUPPORTED)
                }
            }),
            _ => Err(NvStatus::INVALID_ARGUMENT),
        };
        if let Err(err) = res {
            io.note(0x4c47_01df, err.0 | (mode << 24));
        }
        // Modes 1 and 2 write FBPA/FBIO state and run SEQ scripts: once they have, a failure
        // leaves DRAM in an unknown state and must refuse every later transition too.
        gp10x_mclk_p0::settle_mclk_operation(self.mclk_touched, &mut self.mclk_restore_failed, res)
    }

    /// Gate 1 (Probe 1): state dump + no-op/FB_STOP PMU SEQ probe. It changes no memory
    /// clock, but it is not read-only: the dump arms and restores the `0x132128` frequency
    /// counter, and the second script pauses and resumes the framebuffer.
    #[inline(never)]
    fn probe_mclk_seq(
        &mut self,
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
    ) -> Result<(), NvStatus> {
        if !self.mclk_in_scope(io)? {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        Self::log_mclk_snapshot(io, 0x0100);
        let b08 = io.register(0x009a_0b08)?;
        let b18 = io.register(0x009a_0b18)?;
        let r050 = io.register(0x0090_0050)?;
        let r9a00 = io.register(0x009a_0000)?;
        let r9a280 = io.register(0x009a_0280)?;
        io.note(0x4c47_01d9, b08);
        io.note(0x4c47_01da, b18);
        io.note(0x4c47_01db, r050);
        io.note(0x4c47_01dd, r9a00);
        io.note(0x4c47_01de, r9a280);
        let n_exit = self.write_seq_words(gp10x_mclk_p0::build_probe_exit)?;
        self.mclk_touched = true;
        self.run_seq_words(io, transport, n_exit, 16)?;
        let n_fb = self.write_seq_words(gp10x_mclk_p0::build_probe_fb_stop)?;
        self.run_seq_words(io, transport, n_fb, 17)?;
        Self::log_mclk_snapshot(io, 0x0101);
        Ok(())
    }
}

struct RuntimeClockPolicy<'a, 'io, 'regs> {
    io: &'a mut PmuIo<'io, 'regs>,
    transport: &'a mut pmu_fbq::Transport,
    hardware: &'a mut ClockHardware,
}

impl gp107_boost::Policy for RuntimeClockPolicy<'_, '_, '_> {
    fn admit_cuda(&mut self) -> Result<gp107_boost::Admission, NvStatus> {
        // The supported GP107 policy exposes one board-derived boost point.
        Ok(gp107_boost::Admission {
            cuda_selector: 0x13,
            highest_target: self.hardware.highest_target,
        })
    }

    fn acquire_cuda(&mut self, _target: u32) -> Result<(), NvStatus> {
        self.hardware
            .raise(self.io, self.transport)
            .map_err(gp107_boost::DemandError::status)
    }

    fn update_demand(
        &mut self,
        demand: gp107_boost::Demand,
    ) -> Result<(), gp107_boost::DemandError> {
        if demand.highest_target.is_some() {
            if self.hardware.idle_park.is_parked() {
                // The owner still holds boost demand but the GPU is idle-parked at the
                // P8 park; activity sampling wakes it (see `service_idle_park`).
                return Ok(());
            }
            self.hardware.raise(self.io, self.transport)
        } else if !self.hardware.boost_demand_was_applied() {
            // No owner and nothing was raised (baseline or no-owner deep park): leave
            // the idle park's accumulator alone so it can enter the deep park.
            Ok(())
        } else {
            let res = self
                .hardware
                .restore(self.io, self.transport)
                .map_err(|status| {
                    let status = if self.hardware.has_pending_rollback()
                        && !self.hardware.can_retry_rollback(self.transport)
                    {
                        gp107_boost::RESET_REQUIRED
                    } else {
                        status
                    };
                    gp107_boost::DemandError::Unverified(status)
                });
            if res.is_ok() {
                self.hardware.clear_boost3_session_latch();
                let pci = self.io.aperture.guard.pci_token();
                self.hardware.cancel_idle_park(pci);
            }
            res
        }
    }
}

struct PmuIo<'a, 'b> {
    aperture: &'a mut Aperture<'b>,
    framebuffer: Framebuffer,
    tables: &'a [u8],
    saved_gating: [u32; GATING_REGISTERS.len()],
    bootstrap_only: bool,
    clock: LinuxClock,
    /// Set during an idle-park wake so the per-step raise notes do not add
    /// serial-console latency to the latency-critical transition.
    quiet_transition: bool,
}

/// Success-path bring-up notes of a Boost 3.0 raise that are only diagnostic:
/// the wake path suppresses them (the 02c1 result note records the wake).
const fn is_verbose_raise_note(stage: u32) -> bool {
    matches!(
        stage,
        0x4c47_01a6
            | 0x4c47_01a7
            | 0x4c47_01aa
            | 0x4c47_01b3
            | 0x4c47_01d5
            | 0x4c47_01d9
            | 0x4c47_01da
            | 0x4c47_0205
            | 0x4c47_0206
            | 0x4c47_01dc
            | 0x4c47_01d0
            | 0x4c47_01d1
            | 0x4c47_01d2
            | 0x4c47_01d3
            | 0x4c47_01d4
            | 0x4c47_01d6
            | 0x4c47_01d7
            | 0x4c47_01d8
            | 0x4c47_01ea
    )
}

impl PmuIo<'_, '_> {
    fn note(&self, stage: u32, value: u32) {
        if self.quiet_transition && is_verbose_raise_note(stage) {
            return;
        }
        // SAFETY: `self.aperture.guard` holds the live register guard, so its
        // `pci_token()` is valid for this call; the helper only logs through
        // the device and retains nothing.
        unsafe { nv_rs_bringup_note(self.aperture.guard.pci_token(), stage, value) }
    }

    fn log_fan_dry_run(
        &self,
        pci_id: u32,
        pwm_cfg0: u32,
        therm_ref: u32,
        class_id: u8,
        surface_offset: u32,
        bytes: &[u8],
    ) {
        // SAFETY: `self.aperture.guard` holds the live register guard, so its
        // `pci_token()` is valid for this call; `bytes` is a valid shared slice
        // for the length passed, and the helper reads it only for this call
        // without retaining the pointer.
        unsafe {
            nv_rs_fan_dry_run_log(
                self.aperture.guard.pci_token(),
                pci_id,
                pwm_cfg0,
                therm_ref,
                class_id,
                surface_offset,
                bytes.as_ptr(),
                bytes.len(),
            );
        }
    }

    fn log_fan_curve_effective(&self, dry_run: bool, info: &gp10x_fan::FanCurveInfo) {
        // SAFETY: `self.aperture.guard` holds the live register guard, so its
        // `pci_token()` is valid for this call; `info` is a live reference
        // whose pointer the helper reads only for this call and never retains.
        unsafe {
            nv_rs_fan_curve_effective_log(
                self.aperture.guard.pci_token(),
                dry_run,
                info as *const _,
            );
        }
    }

    fn register(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.aperture.guard.read(offset).map_err(|_| IO_ERROR)
    }

    /// `register`, then refuse a PRI-error or all-ones word (`gp10x_mclk_p0::checked_sample`).
    fn register_checked(&mut self, offset: u32) -> Result<u32, NvStatus> {
        gp10x_mclk_p0::checked_sample(self.register(offset)?)
    }

    fn write_register(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.aperture
            .guard
            .write(offset, value)
            .map_err(|_| IO_ERROR)
    }

    fn now(&mut self) -> Result<u64, NvStatus> {
        Ok(self.clock.monotonic_ns())
    }

    fn timeout(&mut self, started: u64) -> Result<NvStatus, NvStatus> {
        if self.clock.monotonic_ns().wrapping_sub(started) >= DEADLINE_NS {
            Ok(pmu_ls_start::TIMEOUT)
        } else {
            Ok(NvStatus::OK)
        }
    }

    fn stop(&mut self, transport: &mut pmu_fbq::Transport, reset: bool) -> Result<bool, NvStatus> {
        let detached = transport.is_ready()
            && !transport.has_failed()
            && !reset
            && self.detach(transport).is_ok()
            && (!self.bootstrap_only
                || (!transport.has_failed() && !transport.has_unretired_reply()));
        if !detached {
            self.stop_partial_start()?;
        }
        for (register, value) in GATING_REGISTERS.into_iter().zip(self.saved_gating) {
            self.write_register(register, value)?;
            if self.register(register)? != value {
                return Err(IO_ERROR);
            }
        }
        Ok(detached)
    }

    #[inline(never)]
    fn register_acr_region(&mut self, transport: &mut pmu_fbq::Transport) -> Result<(), NvStatus> {
        // _nv016743rm registers the WPR header at region 1, offset 0
        // before its first Falcon bootstrap request.
        let status = transport.register_region(self, (1, 0))?;
        self.note(0x4c47_0185, status.0);
        if status == NvStatus::OK {
            Ok(())
        } else {
            Err(status)
        }
    }

    #[inline(never)]
    fn bootstrap_sec2(&mut self, transport: &mut pmu_fbq::Transport) -> Result<(), NvStatus> {
        // _nv016743rm uses function 2 with reset set after registering the
        // signed WPR. The ACR owner resets SEC2 during rollback.
        let mut request = pmu_fbq::bootstrap_request(pmu_fbq::FALCON_SEC2, true);
        let status = transport.execute(self, &mut request)?;
        self.note(0x4c47_0186, status.0);
        if status != NvStatus::OK {
            return Err(status);
        }
        let cpuctl = self.register(SEC2 + 0x100)?;
        let sctl = self.register(SEC2 + 0x240)?;
        self.note(0x4c47_0187, cpuctl);
        self.note(0x4c47_0188, sctl);
        if sctl & 3 != 1 {
            return Err(INVALID_STATE);
        }
        Ok(())
    }

    #[inline(never)]
    fn wait_for_ltc_slices(&mut self) -> Result<(), NvStatus> {
        use super::{read_pri_status, wait_register};
        use nv_rs_core::gpu::pmu_level::{
            LTC_BASE, LTC_BROADCAST, LTC_COMMAND, LTC_COUNT, LTC_OBJECTS, LTC_SLICES,
            LTC_SLICE_STATUS, LTC_SLICE_STRIDE, LTC_STRIDE,
        };

        let guard = &mut *self.aperture.guard;
        let count = read_pri_status(guard, LTC_COUNT).map_err(|_| IO_ERROR)? & 0x1f;
        if count == 0 || count > LTC_OBJECTS {
            return Err(INVALID_STATE);
        }
        const CLEAN: u32 = 1;
        guard
            .write(LTC_BROADCAST + LTC_COMMAND, CLEAN)
            .map_err(|_| IO_ERROR)?;
        for ltc in 0..count {
            let base = LTC_BASE + ltc * LTC_STRIDE;
            let slices = read_pri_status(guard, base + LTC_SLICES).map_err(|_| IO_ERROR)? >> 28;
            for slice in 0..slices {
                wait_register(
                    guard,
                    base + LTC_SLICE_STATUS + slice * LTC_SLICE_STRIDE,
                    |value| value & CLEAN == 0,
                )
                .map_err(|error| {
                    if error == -110 {
                        pmu_ls_start::TIMEOUT
                    } else {
                        IO_ERROR
                    }
                })?;
            }
        }
        Ok(())
    }

    #[inline(never)]
    fn detach(&mut self, transport: &mut pmu_fbq::Transport) -> Result<(), NvStatus> {
        // The session owns the framebuffer range. Leave
        // the firmware transport available until it acknowledges detach.
        self.flush_instance()?;
        // GP107 selects gp102_ltc, which uses gf100_ltc_flush in Nouveau.
        self.write_register(LTC_FLUSH, 1)?;
        super::wait_register(self.aperture.guard, LTC_FLUSH, |value| value & 3 == 0).map_err(
            |error| {
                if error == -110 {
                    pmu_ls_start::TIMEOUT
                } else {
                    IO_ERROR
                }
            },
        )?;
        self.wait_for_ltc_slices()?;
        if !pmu_unload::detach(self, transport)? {
            return Err(INVALID_STATE);
        }
        self.note(0x4c47_0182, 1);
        self.write_register(pmu_ls_start::IRQMCLR, pmu_unload::MESSAGE_INTERRUPT)?;
        // The firmware can still be retiring its last access after sending
        // the detach event. Keep its mapping until both checks settle.
        self.wait_detached_idle()?;
        let status = pmu_ls_start::unbind(
            self,
            &pmu_ls_start::UnbindInputs {
                gpu_917: false,
                gpu_918: 0,
                gpu_926: false,
                falcon_3af: false,
                mode: 1,
            },
        )?;
        if status != NvStatus::OK {
            return Err(status);
        }
        if self.register(pmu_ls_start::REG_10A050)? != 0 {
            return Err(INVALID_STATE);
        }
        if self.bootstrap_only {
            self.wait_detached_idle()?;
        }
        self.note(0x4c47_0183, 1);
        Ok(())
    }

    #[inline(never)]
    fn wait_detached_idle(&mut self) -> Result<(), NvStatus> {
        for (register, mask) in [
            (pmu_irq_service::IRQMASK, pmu_unload::MESSAGE_INTERRUPT),
            (pmu_ls_start::IDLESTATE, 0xffff),
        ] {
            super::wait_register(self.aperture.guard, register, |value| value & mask == 0)
                .map_err(|error| {
                    if error == -110 {
                        pmu_ls_start::TIMEOUT
                    } else {
                        IO_ERROR
                    }
                })?;
        }
        Ok(())
    }

    fn stop_partial_start(&mut self) -> Result<(), NvStatus> {
        // The session owns the Falcon. Mask host delivery and reset while
        // every address the Falcon could reach remains reserved.
        let masked = self.write_register(pmu_ls_start::IRQMCLR, pmu_ls_start::IRQMCLR_ALL);
        let reset = reset_falcon(self.aperture.guard, PMU).map_err(|error| {
            if error == -110 {
                pmu_ls_start::TIMEOUT
            } else {
                IO_ERROR
            }
        });
        masked.and(reset)?;
        self.write_register(pmu_ls_start::IRQMCLR, pmu_ls_start::IRQMCLR_ALL)?;
        let irq_mask = super::read_pri_status(self.aperture.guard, pmu_irq_service::IRQMASK)
            .map_err(|_| IO_ERROR)?;
        let idle = super::read_pri_status(self.aperture.guard, pmu_ls_start::IDLESTATE)
            .map_err(|_| IO_ERROR)?;
        if irq_mask & pmu_ls_start::IRQMCLR_ALL != 0 || idle & 0xffff != 0 {
            return Err(INVALID_STATE);
        }
        Ok(())
    }

    fn flush_instance(&mut self) -> Result<(), NvStatus> {
        // Drain CPU writes through PRAMIN before asking the GPU to flush its
        // bus. NVIDIA's _nv052304rm also flushes the GPU bus before binding the
        // PMU instance, so the Falcon sees the published framebuffer words.
        fence(Ordering::SeqCst);
        self.aperture
            .read(self.framebuffer.instance + 0x200)
            .map_err(|_| IO_ERROR)?;
        self.write_register(BUS_FLUSH, 1)?;
        super::wait_register(self.aperture.guard, BUS_FLUSH, |value| value & 3 == 0).map_err(
            |error| {
                if error == -110 {
                    pmu_ls_start::TIMEOUT
                } else {
                    IO_ERROR
                }
            },
        )?;
        Ok(())
    }
}

impl nv_rs_core::gpu::registers::RegisterIo for PmuIo<'_, '_> {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.register(offset)
    }

    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.write_register(offset, value)
    }
}

impl gr_level::FuseDiagnostics for PmuIo<'_, '_> {
    fn jtag_asserted(&mut self) -> Result<(), NvStatus> {
        self.note(0x4c47_00d9, 1);
        Ok(())
    }
}

impl pmu_ls_start::Io for PmuIo<'_, '_> {
    type Timeout = u64;

    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.register(offset)
    }

    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.write_register(offset, value)
    }

    fn timeout_start(&mut self) -> Result<Self::Timeout, NvStatus> {
        self.now()
    }

    fn timeout_check(&mut self, started: &mut u64, _line: u32) -> Result<NvStatus, NvStatus> {
        self.timeout(*started)
    }

    fn gpu_section(&mut self, _begin: bool) -> Result<(), NvStatus> {
        // The caller holds the register lease throughout the operation.
        Ok(())
    }

    fn feature_state(&mut self, feature: u32, engine: u32) -> Result<u32, NvStatus> {
        if engine != pmu_ls_start::PMU_ENGINE {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        // NVIDIA's GP107 driver reapplies the enabled profiles on each reset and after
        // start. The session has no persistent RM policy object.
        if matches!(
            feature,
            pmu_ls_start::FEATURE_FIRST | pmu_ls_start::FEATURE_SECOND
        ) {
            Ok(0)
        } else {
            Err(NvStatus::NOT_SUPPORTED)
        }
    }

    fn record_feature(&mut self, feature: u32, engine: u32, enabled: bool) -> Result<(), NvStatus> {
        if engine == pmu_ls_start::PMU_ENGINE
            && matches!(
                feature,
                pmu_ls_start::FEATURE_FIRST | pmu_ls_start::FEATURE_SECOND
            )
            && enabled
        {
            Ok(())
        } else {
            Err(NvStatus::NOT_SUPPORTED)
        }
    }

    fn vbios_slot_238(&mut self, _argument: u32) -> Result<u32, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }

    fn gcx_slot_30(&mut self) -> Result<NvStatus, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }

    fn page_size(&mut self, memory: pmu_ls_start::Memory) -> Result<NvStatus, NvStatus> {
        Ok(if memory == pmu_ls_start::Memory::Surface {
            NvStatus::OK
        } else {
            NvStatus::NOT_SUPPORTED
        })
    }

    fn address_space_map(
        &mut self,
        memory: pmu_ls_start::Memory,
    ) -> Result<Result<u64, NvStatus>, NvStatus> {
        if memory != pmu_ls_start::Memory::Surface {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        write_image(
            self.aperture,
            self.framebuffer.instance + PAGE,
            self.tables
                .get(PAGE as usize..(2 * PAGE) as usize)
                .ok_or(INVALID_STATE)?,
        )
        .map_err(|_| IO_ERROR)?;
        Ok(Ok(gp107_pmu_init::SURFACE_VA))
    }

    fn instance_block_init(&mut self) -> Result<NvStatus, NvStatus> {
        write_image(
            self.aperture,
            self.framebuffer.instance,
            self.tables.get(..PAGE as usize).ok_or(INVALID_STATE)?,
        )
        .map_err(|_| IO_ERROR)?;
        Ok(NvStatus::OK)
    }

    fn bus_flush(&mut self) -> Result<(), NvStatus> {
        self.flush_instance()
    }

    fn surface_store_address(&mut self, address: u64) -> Result<bool, NvStatus> {
        if address != self.framebuffer.surface {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        write_image(
            self.aperture,
            self.framebuffer.instance + 2 * PAGE,
            self.tables
                .get((2 * PAGE) as usize..)
                .filter(|bytes| !bytes.is_empty())
                .ok_or(INVALID_STATE)?,
        )
        .map_err(|_| IO_ERROR)?;
        // The Falcon was bound before these directories and PTEs were
        // installed. Flush the CPU writes and invalidate this GP100 PDB
        // before the PMU can fetch or DMA through the new mapping.
        self.flush_instance()?;
        super::invalidate_context_table(
            self.aperture.guard,
            self.framebuffer.instance + PAGE,
            false,
        )
        .map_err(|error| {
            if error == -110 {
                pmu_ls_start::TIMEOUT
            } else {
                IO_ERROR
            }
        })?;
        write_image(
            self.aperture,
            address + pmu_ls_start::SURFACE_ADDRESS_OFFSET,
            &address.to_le_bytes(),
        )
        .map_err(|_| IO_ERROR)?;
        self.flush_instance()?;
        Ok(true)
    }

    fn clock_frequency_khz(&mut self) -> Result<Result<u32, NvStatus>, NvStatus> {
        pmu_level::clock_domain_13_khz(self, false, false)
    }

    fn fuse_slot_150(&mut self) -> Result<(NvStatus, bool), NvStatus> {
        pmu_level::fuse_slot_150(self, false, false, true)
    }

    fn state_dump(&mut self) -> Result<(), NvStatus> {
        self.note(0x4c47_00da, 1);
        if self.bootstrap_only {
            Err(IO_ERROR)
        } else {
            Ok(())
        }
    }
}

impl pmu_fbq::Io for PmuIo<'_, '_> {
    type Timeout = u64;

    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.register(offset)
    }

    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.write_register(offset, value)
    }

    fn surface_read(&mut self, offset: u32, out: &mut [u8]) -> Result<(), NvStatus> {
        if offset % 4 != 0
            || out.len() % 4 != 0
            || u64::from(offset) + out.len() as u64 > u64::from(gp107_pmu_init::SURFACE_BYTES)
        {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        super::read_snapshot(
            self.aperture,
            self.framebuffer.surface + u64::from(offset),
            out,
        )
        .map_err(|_| IO_ERROR)
    }

    fn surface_write(&mut self, offset: u32, bytes: &[u8]) -> Result<(), NvStatus> {
        if offset % 4 != 0
            || bytes.len() % 4 != 0
            || u64::from(offset) + bytes.len() as u64 > u64::from(gp107_pmu_init::SURFACE_BYTES)
        {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        write_image(
            self.aperture,
            self.framebuffer.surface + u64::from(offset),
            bytes,
        )
        .map_err(|_| IO_ERROR)
    }

    fn surface_write_command(
        &mut self,
        offset: u32,
        header: &[u8; pmu_fbq::REQUEST_OFFSET as usize],
        request: &[u8],
    ) -> Result<(), NvStatus> {
        if self.bootstrap_only && !pmu_fbq::is_bootstrap_command(request) {
            return Err(IO_ERROR);
        }
        let length = header.len() + request.len();
        if length > pmu_fbq::COMMAND_ELEMENT as usize
            || request.len() % 4 != 0
            || u64::from(offset) + u64::from(pmu_fbq::COMMAND_ELEMENT)
                > u64::from(gp107_pmu_init::SURFACE_BYTES)
        {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        self.surface_write(offset, header)?;
        self.surface_write(offset + header.len() as u32, request)?;
        for remaining in (length as u32..pmu_fbq::COMMAND_ELEMENT).step_by(4) {
            let address = self.framebuffer.surface + u64::from(offset + remaining);
            self.aperture.write(address, 0).map_err(|_| IO_ERROR)?;
        }
        Ok(())
    }

    fn bus_flush(&mut self) -> Result<(), NvStatus> {
        self.flush_instance()
    }

    fn timeout_start(&mut self) -> Result<Self::Timeout, NvStatus> {
        self.now()
    }

    fn timeout_check(&mut self, started: &mut u64, line: u32) -> Result<NvStatus, NvStatus> {
        let status = self.timeout(*started)?;
        if line == pmu_fbq::REPLY_CHECK_LINE && status == NvStatus::OK {
            // SAFETY: PMU firmware-queue exchanges run in sleepable
            // process/kthread context, never from an IRQ or atomic section;
            // `nv_rs_os_schedule_tick` only yields the current task for one tick.
            unsafe { nv_rs_os_schedule_tick() };
        }
        Ok(status)
    }

    fn interrupt_pass(&mut self) -> Result<bool, NvStatus> {
        // Poll the real Falcon interrupt under the exclusive register lease.
        // pmu_irq_service tests the local destination and mask before consuming it.
        let irq = self.register(pmu_irq_service::IRQSTAT)?;
        if self.bootstrap_only && irq & pmu_irq_service::BIT_EXTERNAL_ERROR != 0 {
            return Err(IO_ERROR);
        }
        Ok(irq
            & (pmu_irq_service::BIT_MESSAGE
                | pmu_irq_service::BIT_HALT
                | pmu_irq_service::BIT_EXTERNAL_ERROR)
            != 0)
    }

    fn init_done(&mut self) -> Result<(), NvStatus> {
        let magic = self
            .aperture
            .read(self.framebuffer.surface + BUILD_MAGIC_OFFSET)
            .map_err(|_| IO_ERROR)?;
        self.note(0x4c47_00db, magic);
        Ok(())
    }

    fn gpu_section(&mut self, _begin: bool) -> Result<(), NvStatus> {
        Ok(())
    }

    fn falcon_lookup(&mut self, _falcon: u32) -> Result<Option<bool>, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }

    fn event_time(&mut self) -> Result<u32, NvStatus> {
        Ok(self.clock.monotonic_ns() as u32)
    }

    fn event(
        &mut self,
        _handler: Option<&'static pmu_events::Handler>,
        message: &[u8; pmu_fbq::MESSAGE_ELEMENT as usize],
    ) -> Result<NvStatus, NvStatus> {
        // The transport handles the detach completion. The probe owns no
        // other PMU clients and records their events without acting on them.
        self.note(
            0x4c47_0184,
            u32::from(message[5]) << 8 | u32::from(message[6]),
        );
        Ok(NvStatus::OK)
    }

    fn state_dump(&mut self, _kind: u32) -> Result<(), NvStatus> {
        Err(IO_ERROR)
    }

    fn halted(&mut self) -> Result<(), NvStatus> {
        Err(INVALID_STATE)
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use gp107_clock_transition::{FllClocks, P8_HOST_DIVIDER_NOMINAL, P8_HOST_DIVIDER_PARKED};
    use std::vec::Vec;

    #[test]
    fn fll_readback_skips_fused_off_gpc_controllers() {
        for (gp102, id, fuse, active) in [
            (false, 3, 0b00, true),
            (false, 3, 0b01, false),
            (false, 4, 0b01, true),
            (false, 4, 0b10, false),
            (false, 5, 0b00, false),
            (true, 3, 0b01, false),
            (true, 5, 0b00, true),
        ] {
            assert_eq!(
                fll_controller_active(gp102, id, fuse),
                active,
                "gp102={gp102} id={id} fuse={fuse:#b}"
            );
        }
    }

    struct MockDivider {
        register: u32,
        point_uv: u32,
        fail_initial_read: bool,
        fail_read_after_park: bool,
        fail_parked_write: bool,
        fail_point_set: bool,
        fail_point_verify: bool,
        fail_baseline_set: bool,
        fail_baseline_verify: bool,
        fail_nominal_write: bool,
        nominal_readback_parked: bool,
        events: Vec<&'static str>,
        notes: Vec<(u32, u32)>,
    }

    impl MockDivider {
        fn new(point_uv: u32) -> Self {
            Self {
                register: P8_HOST_DIVIDER_NOMINAL,
                point_uv,
                fail_initial_read: false,
                fail_read_after_park: false,
                fail_parked_write: false,
                fail_point_set: false,
                fail_point_verify: false,
                fail_baseline_set: false,
                fail_baseline_verify: false,
                fail_nominal_write: false,
                nominal_readback_parked: false,
                events: Vec::new(),
                notes: Vec::new(),
            }
        }
    }

    impl DividerIo for MockDivider {
        fn read_divider(&mut self) -> Result<u32, NvStatus> {
            self.events.push("read");
            if self.fail_initial_read {
                return Err(INVALID_STATE);
            }
            if self.register == P8_HOST_DIVIDER_PARKED && self.fail_read_after_park {
                return Err(INVALID_STATE);
            }
            Ok(self.register)
        }

        fn write_divider(&mut self, value: u32) -> Result<(), NvStatus> {
            self.events.push(if value == P8_HOST_DIVIDER_PARKED {
                "write-parked"
            } else {
                "write-nominal"
            });
            if value == P8_HOST_DIVIDER_PARKED {
                if self.fail_parked_write {
                    // The store may have reached the register before the error.
                    self.register = P8_HOST_DIVIDER_PARKED;
                    return Err(INVALID_STATE);
                }
                self.register = P8_HOST_DIVIDER_PARKED;
                return Ok(());
            }
            if self.fail_nominal_write {
                return Err(INVALID_STATE);
            }
            self.register = if self.nominal_readback_parked {
                P8_HOST_DIVIDER_PARKED
            } else {
                P8_HOST_DIVIDER_NOMINAL
            };
            Ok(())
        }

        fn note(&mut self, stage: u32, value: u32) {
            self.notes.push((stage, value));
        }
    }

    impl HostDividerOps for MockDivider {
        fn set_voltage(&mut self, rail: LogicRail, changed: &mut bool) -> Result<(), NvStatus> {
            *changed = true;
            if rail.target_uv == self.point_uv {
                self.events.push("set-point");
                if self.fail_point_set {
                    return Err(INVALID_STATE);
                }
            } else {
                self.events.push("set-baseline");
                if self.fail_baseline_set {
                    return Err(INVALID_STATE);
                }
            }
            Ok(())
        }

        fn verify_voltage(&mut self, target_uv: u32) -> Result<(), NvStatus> {
            if target_uv == self.point_uv {
                self.events.push("verify-point");
                if self.fail_point_verify {
                    return Err(INVALID_STATE);
                }
            } else {
                self.events.push("verify-baseline");
                if self.fail_baseline_verify {
                    return Err(INVALID_STATE);
                }
            }
            Ok(())
        }

        fn settle_after_rail(&mut self, _rail: LogicRail) {
            self.events.push("settle-baseline");
        }
    }

    fn points() -> (LogicRail, OperatingPoint) {
        let baseline = LogicRail {
            target_uv: 693_750,
            minimum_uv: 693_750,
        };
        let point = OperatingPoint {
            clocks: FllClocks {
                gpc_khz: 139_000,
                xbar_khz: 1_088_000,
                sys_khz: 1_088_000,
            },
            rail: LogicRail {
                target_uv: 650_000,
                minimum_uv: 650_000,
            },
        };
        (baseline, point)
    }

    #[test]
    fn divider_read_failure_after_parked_write_rolls_back() {
        let (baseline, point) = points();
        let mut mock = MockDivider::new(point.rail.target_uv);
        mock.fail_read_after_park = true;
        let mut parked = false;
        assert_eq!(
            run_park_host_divider(&mut mock, baseline, point, &mut parked),
            Err(DividerParkFailure::Clean {
                status: INVALID_STATE,
                rail_restored: false,
            })
        );
        assert!(!parked);
        assert_eq!(mock.register, P8_HOST_DIVIDER_NOMINAL);
        assert_eq!(
            mock.events,
            [
                "read",
                "write-parked",
                "read",
                "settle-baseline",
                "write-nominal",
                "read"
            ]
        );
    }

    #[test]
    fn divider_pending_change_is_recorded_before_the_first_write() {
        let (baseline, point) = points();
        let mut mock = MockDivider::new(point.rail.target_uv);
        mock.fail_parked_write = true;
        mock.fail_nominal_write = true;
        let mut parked = false;
        assert_eq!(
            run_park_host_divider(&mut mock, baseline, point, &mut parked),
            Err(DividerParkFailure::Unconfirmed {
                status: INVALID_STATE,
                rail_verified: false,
            })
        );
        assert!(parked);
        assert_eq!(mock.register, P8_HOST_DIVIDER_PARKED);
        assert!(mock.events.contains(&"write-nominal"));
    }

    #[test]
    fn divider_unconfirmed_baseline_rail_keeps_the_divider_parked() {
        let (baseline, point) = points();
        for (fail_set, fail_verify) in [(true, false), (false, true)] {
            let mut mock = MockDivider::new(point.rail.target_uv);
            mock.fail_point_verify = true;
            mock.fail_baseline_set = fail_set;
            mock.fail_baseline_verify = fail_verify;
            let mut parked = false;
            let result = run_park_host_divider(&mut mock, baseline, point, &mut parked);
            assert_eq!(
                result,
                Err(DividerParkFailure::Unconfirmed {
                    status: INVALID_STATE,
                    rail_verified: false,
                }),
                "set={fail_set} verify={fail_verify}"
            );
            assert!(parked, "the divider must stay parked");
            assert_eq!(mock.register, P8_HOST_DIVIDER_PARKED);
            assert!(
                !mock.events.contains(&"write-nominal"),
                "the nominal divider must not be restored before the baseline rail is verified"
            );
        }
    }

    #[test]
    fn divider_clean_rollback_restores_the_rail_before_the_nominal_divider() {
        let (baseline, point) = points();
        for (fail_set, fail_verify) in [(true, false), (false, true)] {
            let mut mock = MockDivider::new(point.rail.target_uv);
            mock.fail_point_set = fail_set;
            mock.fail_point_verify = fail_verify;
            let mut parked = false;
            assert_eq!(
                run_park_host_divider(&mut mock, baseline, point, &mut parked),
                Err(DividerParkFailure::Clean {
                    status: INVALID_STATE,
                    rail_restored: true,
                })
            );
            assert!(!parked);
            assert_eq!(mock.register, P8_HOST_DIVIDER_NOMINAL);
            let verify_baseline = mock
                .events
                .iter()
                .position(|event| *event == "verify-baseline")
                .expect("baseline rail verified");
            let settle_baseline = mock
                .events
                .iter()
                .position(|event| *event == "settle-baseline")
                .expect("baseline rail settled");
            let write_nominal = mock
                .events
                .iter()
                .position(|event| *event == "write-nominal")
                .expect("nominal divider restored");
            assert!(
                verify_baseline < settle_baseline && settle_baseline < write_nominal,
                "voltage, settle, then frequency: {:?}",
                mock.events
            );
            let active = divider_rollback_point(point, baseline, true);
            assert_eq!(active.clocks, point.clocks);
            assert_eq!(
                active.rail, baseline,
                "the rollback restored the baseline rail"
            );
        }
    }

    #[test]
    fn divider_nominal_restore_failure_is_unconfirmed() {
        let (baseline, point) = points();
        for (fail_write, readback_parked) in [(true, false), (false, true)] {
            let mut mock = MockDivider::new(point.rail.target_uv);
            mock.fail_point_verify = true;
            mock.fail_nominal_write = fail_write;
            mock.nominal_readback_parked = readback_parked;
            let mut parked = false;
            assert_eq!(
                run_park_host_divider(&mut mock, baseline, point, &mut parked),
                Err(DividerParkFailure::Unconfirmed {
                    status: INVALID_STATE,
                    rail_verified: true,
                })
            );
            assert!(parked);
            assert_eq!(mock.register, P8_HOST_DIVIDER_PARKED);
            assert!(
                mock.events.contains(&"verify-baseline"),
                "the baseline rail was verified before the nominal restore failed"
            );
        }
    }

    #[test]
    fn restore_host_divider_clears_the_flag_only_after_the_nominal_readback() {
        let mut mock = MockDivider::new(650_000);
        mock.register = P8_HOST_DIVIDER_PARKED;
        let mut parked = true;
        assert_eq!(restore_host_divider(&mut mock, &mut parked), Ok(()));
        assert!(!parked);
        assert_eq!(mock.register, P8_HOST_DIVIDER_NOMINAL);
        assert_eq!(
            mock.notes.last(),
            Some(&(0x4c47_02e9, P8_HOST_DIVIDER_NOMINAL))
        );

        // A failed nominal write or a parked readback keeps the flag and reports it.
        for (fail_write, readback_parked) in [(true, false), (false, true)] {
            let mut mock = MockDivider::new(650_000);
            mock.register = P8_HOST_DIVIDER_PARKED;
            let mut parked = true;
            mock.fail_nominal_write = fail_write;
            mock.nominal_readback_parked = readback_parked;
            assert_eq!(
                restore_host_divider(&mut mock, &mut parked),
                Err(INVALID_STATE)
            );
            assert!(parked);
            assert_eq!(mock.register, P8_HOST_DIVIDER_PARKED);
            assert_eq!(mock.notes.last(), Some(&(0x4c47_02e8, INVALID_STATE.0)));
        }

        // An unparked divider is not touched.
        let mut mock = MockDivider::new(650_000);
        let mut parked = false;
        assert_eq!(restore_host_divider(&mut mock, &mut parked), Ok(()));
        assert!(mock.events.is_empty());
    }

    #[test]
    fn pcie_restore_retains_the_target_after_exhausted_retries() {
        use nv_rs_core::gpu::pcie_bif::PcieSpeed;
        let mut saved = Some(PcieSpeed::Gen3);
        let mut attempts = 0u32;
        let mut delays = 0u32;
        assert_eq!(
            restore_saved_pcie_gen(
                &mut saved,
                |_| {
                    attempts += 1;
                    Err(Some(PcieSpeed::Gen3))
                },
                |_| delays += 1,
            ),
            Some(PcieRestoreOutcome::Pending(PcieSpeed::Gen3))
        );
        assert_eq!(attempts, 3);
        assert_eq!(delays, 2);
        assert_eq!(
            saved,
            Some(PcieSpeed::Gen3),
            "target stays set for the per-GPU state"
        );

        let mut saved = Some(PcieSpeed::Gen3);
        assert_eq!(
            restore_saved_pcie_gen(
                &mut saved,
                |_| Ok((PcieSpeed::Gen1, PcieSpeed::Gen3)),
                |_| panic!("no delay after success"),
            ),
            Some(PcieRestoreOutcome::Restored(PcieSpeed::Gen3))
        );
        assert_eq!(saved, None);
    }

    #[test]
    fn pcie_restore_retains_the_pending_target_on_the_per_gpu_state() {
        let source = include_str!("gp107_pmu.rs");
        let restore = source
            .split_once("fn restore_pcie_gen(&mut self, io: &mut PmuIo<'_, '_>) {")
            .expect("restore_pcie_gen")
            .1;
        let restore = &restore[..restore.find("\n    }").expect("function end")];
        assert!(restore.contains("io.aperture.guard.clear_retained_idle_pcie_gen()"));
        assert!(restore.contains("io.aperture.guard.retain_idle_pcie_gen(target)"));
        let park = source
            .split_once("fn park_pcie_gen(&mut self, io: &mut PmuIo<'_, '_>) {")
            .expect("park_pcie_gen")
            .1;
        let park = &park[..park.find("\n    }").expect("function end")];
        assert!(park.contains("io.aperture.guard.retain_idle_pcie_gen(target)"));
        assert!(park.contains("self.saved_idle_pcie_gen = Some(target)"));
        let apply = source
            .split_once("fn apply_runtime_clock(")
            .expect("apply_runtime_clock")
            .1;
        let apply = &apply[..apply.find("\n    }").expect("function end")];
        assert!(apply.contains("io.aperture.guard.retained_idle_pcie_gen()"));
        assert!(apply.contains("restore_pcie_gen(io)"));
    }

    #[test]
    fn verified_lower_rail_deep_park_clears_the_pending_voltage_restore() {
        let mut voltage_changed = true;
        clear_verified_deep_park_voltage(&mut voltage_changed, true);
        assert!(
            !voltage_changed,
            "a verified lower rail is owned by deep_idle"
        );
        let mut voltage_changed = true;
        clear_verified_deep_park_voltage(&mut voltage_changed, false);
        assert!(
            voltage_changed,
            "a baseline-rail park with no rail request keeps an earlier obligation"
        );
    }

    #[test]
    fn deep_park_success_paths_clear_verified_lower_rail_voltage_flag() {
        let source = include_str!("gp107_pmu.rs");
        let start = source.find("fn enter_deep_idle(").expect("deep idle entry");
        let body = &source[start..];
        let end = body
            .find("\n    fn park_host_divider(")
            .expect("next function");
        let body = &body[..end];
        assert_eq!(
            body.matches("clear_verified_deep_park_voltage(").count(),
            2,
            "both success paths clear the flag only through the verified lower-rail helper"
        );
    }

    #[test]
    fn clock_snapshot_reads_only_present_gpc_controllers() {
        assert!(!fll_controller_active(true, 8, 1 << 5));
        assert!(fll_controller_active(true, 7, 1 << 5));
        assert!(!fll_controller_active(false, 5, 0));
        assert!(fll_controller_active(false, 3, 0));
        assert!(!fll_controller_active(false, 4, 1 << 1));
    }

    #[test]
    fn gp102_clock_snapshot_skips_fused_off_gpc_controllers() {
        let source = include_str!("gp107_pmu.rs");
        let start = source
            .find("pub(super) fn read_clock_state(")
            .expect("snapshot function");
        let body = &source[start..];
        let end = body.find("\n}\n").expect("function end");
        let body = &body[..end];
        assert_eq!(
            body.matches("gp107_clock_fll::controller_present(id, disabled_gpcs)")
                .count(),
            2,
            "both the common and GP102 loops skip a fused-off GPC controller"
        );
    }

    #[test]
    fn deep_park_records_possible_lower_rail_before_descending_fll_request() {
        let source = include_str!("gp107_pmu.rs");
        let start = source.find("fn enter_deep_idle(").expect("deep idle entry");
        let body = &source[start..];
        let end = body
            .find("\n    fn park_host_divider(")
            .expect("next function");
        let body = &body[..end];
        assert_eq!(
            body.matches("self.deep_rail_lowered = true;").count(),
            2,
            "both park attempts record the possible lower rail before their requests"
        );
        let first = body
            .find("self.deep_rail_lowered = true;")
            .expect("main park record");
        let request = body
            .find("BoardGroups::request_fll(io, transport, target, false, packet)")
            .expect("main descending request");
        assert!(first < request, "record before the descending FLL request");
        let second = body[first + 1..]
            .find("self.deep_rail_lowered = true;")
            .map(|offset| offset + first + 1)
            .expect("fallback park record");
        let fallback = body
            .find("BoardGroups::request_fll(io, transport, fallback, false, packet)")
            .expect("fallback descending request");
        assert!(second < fallback, "record before the fallback FLL request");
    }

    #[test]
    fn deep_idle_floor_and_live_curve_refresh_guard_the_parked_rail() {
        let point = |uv| OperatingPoint {
            clocks: FllClocks {
                gpc_khz: 278_000,
                xbar_khz: 1_088_000,
                sys_khz: 1_088_000,
            },
            rail: LogicRail {
                target_uv: uv,
                minimum_uv: uv,
            },
        };
        assert!(!deep_idle_floor_exceeds_rail(Some(point(650_000)), 650_000));
        assert!(!deep_idle_floor_exceeds_rail(Some(point(625_000)), 650_000));
        assert!(deep_idle_floor_exceeds_rail(Some(point(675_000)), 650_000));
        assert!(deep_idle_floor_exceeds_rail(None, 650_000));

        let source = include_str!("gp107_pmu.rs");
        let start = source.find("fn enter_deep_idle(").expect("deep idle entry");
        let body = &source[start..];
        let end = body
            .find("\n    fn park_host_divider(")
            .expect("next function");
        let body = &body[..end];
        let refresh = body
            .find("refresh_deep_idle_curve(io, transport)")
            .expect("live curve refresh");
        let select = body
            .find("selected_deep_idle_point()")
            .expect("parked target selection");
        assert!(
            refresh < select,
            "live curve refresh precedes target selection"
        );
        assert!(
            body.contains("if !live_curve && target.rail.target_uv < baseline.rail.target_uv"),
            "an unvalidated below-baseline rail falls back to the boot rail"
        );
        let idle = source
            .find("fn service_idle_park(")
            .expect("idle park service");
        let idle = &source[idle..];
        let idle = &idle[..idle.find("\n    fn raise(").expect("next function")];
        assert!(idle.contains("parked_rail_below_live_floor()"));
        assert!(idle.contains("wake_from_idle(io, transport)"));
    }

    #[test]
    fn mclk_restore_requires_a_positive_p8_readback_before_clearing_active() {
        let source = include_str!("gp107_pmu.rs");
        let start = source
            .find("fn restore_mclk_p8_inner(")
            .expect("restore_mclk_p8_inner");
        let body = &source[start..];
        let end = body
            .find("\n    #[inline(never)]\n    fn restore_mclk_p8(")
            .expect("next function");
        let body = &body[..end];
        let seq4 = body
            .find("run_seq_words_in(seq_buf, io, transport, n4, 4)?")
            .expect("SEQ4 reply");
        let readback = body
            .find("read_mclk_p8_status(io, false)?")
            .expect("P8 readback");
        let clear = body
            .find("*mclk_p0_active = false;")
            .expect("active flag clear");
        assert!(
            seq4 < readback && readback < clear,
            "a positive P8 readback is required before the restore clears mclk_p0_active"
        );
    }

    #[test]
    fn boost3_failed_transition_step_down_keeps_the_tick_power_sample() {
        let source = include_str!("gp107_pmu.rs");
        let service = source
            .split_once("fn service_boost3(")
            .expect("service_boost3")
            .1;
        let service = &service[..service.find("\nimpl ClockHardware").expect("next")];
        assert!(
            service.contains(
                "let _ = self.fail_closed_step_down(io, transport, live_rated, power_mw, true, true);"
            ),
            "a failed transition passes the tick's measured power to the step-down"
        );
        assert!(!service.contains("live_rated, None"));
        let step = source
            .split_once("fn fail_closed_step_down(")
            .expect("step")
            .1;
        let step = &step[..step.find("fn step_down_boost3_to_rated(").expect("next")];
        assert!(
            step.contains(
                "let volt_uv = (!rail_unverified).then_some(self.current.rail.target_uv);"
            ),
            "an unverified rail after a failed transition is withheld from telemetry"
        );
        let already = step
            .split_once("FailClosedOutcome::AlreadyAtRated => {")
            .expect("AlreadyAtRated arm")
            .1;
        let already = &already[..already
            .find("FailClosedOutcome::SteppedToRated")
            .expect("next arm")];
        assert!(
            already
                .contains("let volt_uv = (!rail_unverified).then_some(hw.current.rail.target_uv);")
                && already.contains("volt_uv,"),
            "an unverified rail is also withheld from the AlreadyAtRated publication"
        );
        assert!(
            already.contains("(!rail_unverified).then_some(hw.current.clocks.gpc_khz / 2000),"),
            "an unverified rail also withholds the cached clock from AlreadyAtRated"
        );
    }

    #[test]
    fn refresh_boost3_curve_refreshes_the_deep_idle_targets() {
        let source = include_str!("gp107_pmu.rs");
        let start = source
            .find("fn refresh_boost3_curve(")
            .expect("refresh function");
        let body = &source[start..];
        let end = body
            .find("\n    /// The PMU transport died")
            .expect("next function");
        let body = &body[..end];
        for call in [
            "p8_min_operating_point",
            "p8_fallback_operating_point",
            "p8_host_divider_operating_point",
        ] {
            assert!(body.contains(call), "deep-idle target refresh calls {call}");
        }
        assert!(body.contains("self.deep_idle_fallback = live_deep_idle_fallback;"));
        assert!(body.contains("self.deep_idle_divider = live_deep_idle_divider;"));
        assert!(body.contains("self.deep_idle_point = live_deep_idle_point;"));
    }

    #[test]
    fn refresh_boost3_curve_fails_when_live_rated_point_is_unusable() {
        let source = include_str!("gp107_pmu.rs");
        let start = source
            .find("fn refresh_boost3_curve(")
            .expect("refresh function");
        let body = &source[start..];
        let end = body
            .find("\n    /// The PMU transport died")
            .expect("next function");
        let body = &body[..end];
        let select = body
            .find("select_refreshed_rated_point(")
            .expect("live rated point selection");
        let failed = body[select..]
            .find("b3.curve_refresh_failed = true;")
            .map(|offset| select + offset)
            .expect("validation failure marks the curve unverified");
        let ret = body[select..]
            .find("return Err(err);")
            .map(|offset| select + offset)
            .expect("validation failure fails the refresh");
        let populate = body
            .find("ladder.populate_from_curve(")
            .expect("ladder rebuild");
        let store = body
            .find("b3.rated_point = rated_point;")
            .expect("rated point assignment");
        let clear = body
            .find("b3.curve_refresh_failed = false;")
            .expect("verified curve marker");
        assert!(
            select < failed && failed < ret && ret < populate && populate < store && store < clear,
            "an unusable live rated point must fail before rebuilding or verifying the ladder"
        );
    }

    #[test]
    fn boost3_curve_refresh_retry_is_bounded_and_retains_recovery_until_rebuild() {
        use super::curve_refresh_due;
        assert!(!curve_refresh_due(999_999_999, 0, 0, false));
        assert!(curve_refresh_due(1_000_000_000, 0, 0, false));
        // A failed rebuild retries on the bounded failure interval, not every tick.
        assert!(!curve_refresh_due(1_199_999_999, 0, 1_000_000_000, true));
        assert!(curve_refresh_due(2_000_000_000, 0, 1_000_000_000, true));

        let source = include_str!("gp107_pmu.rs");
        let start = source
            .find("fn refresh_boost3_curve(")
            .expect("refresh function");
        let body = &source[start..];
        let end = body
            .find("\n    /// The PMU transport died")
            .expect("next function");
        let body = &body[..end];
        let vrel = body.find("Session::query_vfe_vrel_uv").expect("Vrel query");
        let curve = body
            .find("BoardGroups::read_clock_curve_ex")
            .expect("VF curve query");
        let populate = body
            .find("ladder.populate_from_curve")
            .expect("ladder rebuild");
        let success = body
            .find("b3.last_refresh_ns = now;")
            .expect("successful refresh timestamp");
        assert!(
            vrel < success && curve < success && populate < success,
            "last_refresh_ns advances only after both PMU queries and the ladder rebuild succeed"
        );
        assert!(
            !body[..vrel].contains("b3.last_refresh_ns = now;"),
            "last_refresh_ns must not advance before the PMU queries succeed"
        );
        assert!(body.contains("b3.curve_refresh_failed = true;"));
        assert!(body.contains("b3.curve_refresh_failed = false;"));

        let service = source
            .split_once("fn service_boost3(")
            .expect("service_boost3")
            .1;
        let service = &service[..service.find("\nimpl ClockHardware").expect("next")];
        assert!(service.contains("b3.curve_refresh_due(now)"));
        assert!(service.contains("b3.gov.hold_recovery();"));
        let idle = source
            .split_once("fn service_idle_park(")
            .expect("service_idle_park")
            .1;
        let idle = &idle[..idle.find("\n    fn raise(").expect("next function")];
        assert!(idle.contains("b3.curve_refresh_due(now)"));
    }

    #[test]
    fn deep_idle_rail_change_sends_volt_request_in_both_park_paths() {
        let source = include_str!("gp107_pmu.rs");
        let start = source.find("fn enter_deep_idle(").expect("deep idle entry");
        let body = &source[start..];
        let end = body
            .find("\n    fn park_host_divider(")
            .expect("next function");
        let body = &body[..end];
        assert_eq!(
            body.matches("BoardGroups::set_logic_voltage(").count(),
            2,
            "the FLL-only park and its retry must send the lower rail when it changed"
        );
        assert!(body.contains("target.rail,"));
        assert!(body.contains("fallback.rail,"));
    }

    #[test]
    fn pcie_restore_keeps_the_target_on_every_error_and_clears_on_settled_readback() {
        use nv_rs_core::gpu::pcie_bif::PcieSpeed;
        let mut saved = Some(PcieSpeed::Gen3);
        assert_eq!(
            update_saved_pcie_gen(&mut saved, Err(Some(PcieSpeed::Gen3))),
            None
        );
        assert_eq!(
            saved,
            Some(PcieSpeed::Gen3),
            "pre-operation speed is not a restore"
        );
        assert_eq!(update_saved_pcie_gen(&mut saved, Err(None)), None);
        assert_eq!(saved, Some(PcieSpeed::Gen3));
        assert_eq!(
            update_saved_pcie_gen(&mut saved, Ok((PcieSpeed::Gen1, PcieSpeed::Gen1))),
            None
        );
        assert_eq!(
            saved,
            Some(PcieSpeed::Gen3),
            "below-target readback keeps the target"
        );
        assert_eq!(
            update_saved_pcie_gen(&mut saved, Ok((PcieSpeed::Gen1, PcieSpeed::Gen3))),
            Some(PcieSpeed::Gen3)
        );
        assert_eq!(saved, None);
    }

    #[test]
    fn terminal_recovery_raises_the_rail_only_when_changed_and_not_mclk_latched() {
        assert!(terminal_rail_before_baseline_fll(true, false));
        assert!(!terminal_rail_before_baseline_fll(true, true));
        assert!(!terminal_rail_before_baseline_fll(false, false));
        assert!(!terminal_rail_before_baseline_fll(false, true));
    }

    #[test]
    fn fll_only_fallback_verifies_the_rail_after_a_lowered_first_attempt() {
        // A fallback at the boot rail still needs a rail request/readback when
        // the failed first attempt carried a lower rail and may have applied it.
        assert!(deep_park_fallback_requires_rail(false, true));
        assert!(deep_park_fallback_requires_rail(true, false));
        assert!(deep_park_fallback_requires_rail(true, true));
        assert!(!deep_park_fallback_requires_rail(false, false));
        let source = include_str!("gp107_pmu.rs");
        let start = source.find("fn enter_deep_idle(").expect("deep idle entry");
        let body = &source[start..];
        let end = body
            .find("\n    fn park_host_divider(")
            .expect("next function");
        let body = &body[..end];
        let fallback = body
            .split_once("if let Some(fallback) = fallback_point {")
            .expect("fallback arm")
            .1;
        assert_eq!(
            fallback.matches("if verify_fallback_rail {").count(),
            2,
            "the fallback requests and verifies its rail under the shared guard"
        );
        assert!(
            body.contains("let rail_uncertain = self.deep_rail_lowered;"),
            "terminal recovery treats a fallback rail change as uncertain too"
        );
    }

    #[test]
    fn divider_untouched_read_failure_is_a_clean_fallback() {
        let (baseline, point) = points();
        let mut mock = MockDivider::new(point.rail.target_uv);
        mock.fail_initial_read = true;
        let mut parked = false;
        assert_eq!(
            run_park_host_divider(&mut mock, baseline, point, &mut parked),
            Err(DividerParkFailure::Clean {
                status: INVALID_STATE,
                rail_restored: false,
            })
        );
        assert!(!parked);
        assert_eq!(mock.events, ["read"]);
        assert_eq!(
            divider_rollback_point(point, baseline, false),
            point,
            "an untouched divider leaves the applied FLL point active"
        );
    }

    #[test]
    fn clean_divider_rollback_keeps_the_baseline_rail_with_the_fll_clocks() {
        let (baseline, point) = points();
        let fallback = OperatingPoint {
            clocks: point.clocks,
            rail: LogicRail {
                target_uv: 675_000,
                minimum_uv: 650_000,
            },
        };
        let mut record = DeepIdleRecord {
            deep_idle: false,
            current: point,
            clock_changed: false,
            voltage_changed: false,
        };
        record.begin_divider(fallback);
        let active = record
            .finish_divider(
                fallback,
                baseline,
                DividerParkResult::RolledBack {
                    rail_restored: true,
                },
            )
            .expect("clean rollback");
        assert_eq!(active.clocks, fallback.clocks);
        assert_eq!(active.rail, baseline);
        assert_eq!(record.current, active);
        assert!(record.deep_idle);
        let pending_rollback = record.clock_changed || record.voltage_changed;
        assert!(!pending_rollback);
        assert_eq!(
            boost3_idle_publish_args(record.current, pending_rollback, 0, 17_000, 250_000).1,
            Some(baseline.target_uv),
            "the clean rollback publishes the baseline rail it restored"
        );

        let mut untouched = DeepIdleRecord {
            deep_idle: false,
            current: point,
            clock_changed: false,
            voltage_changed: false,
        };
        untouched.begin_divider(fallback);
        let active = untouched
            .finish_divider(
                fallback,
                baseline,
                DividerParkResult::RolledBack {
                    rail_restored: false,
                },
            )
            .expect("clean untouched fallback");
        assert_eq!(active, fallback, "the applied FLL rail is still active");
        assert_eq!(untouched.current, fallback);
    }

    #[test]
    fn unconfirmed_divider_rollback_keeps_the_ascending_restore_direction() {
        let (baseline, point) = points();
        for fll_point in [
            point,
            OperatingPoint {
                clocks: point.clocks,
                rail: LogicRail {
                    target_uv: 675_000,
                    minimum_uv: 650_000,
                },
            },
        ] {
            for rail_verified in [true, false] {
                let mut record = DeepIdleRecord {
                    deep_idle: false,
                    current: point,
                    clock_changed: false,
                    voltage_changed: false,
                };
                record.begin_divider(fll_point);
                assert!(
                    record.deep_idle,
                    "the FLL point is recorded before the divider"
                );
                assert_eq!(
                    record.finish_divider(
                        fll_point,
                        baseline,
                        DividerParkResult::Unconfirmed {
                            status: INVALID_STATE,
                            rail_verified,
                        },
                    ),
                    Err(INVALID_STATE)
                );
                assert!(
                    record.deep_idle,
                    "the applied deep-idle state stays recorded"
                );
                assert!(record.clock_changed && record.voltage_changed);
                assert_eq!(record.current.clocks, fll_point.clocks);
                if rail_verified {
                    assert_eq!(
                        record.current.rail, baseline,
                        "a verified baseline rail is recorded with the FLL clocks"
                    );
                } else {
                    assert_eq!(
                        record.current, fll_point,
                        "an unverified hardware rail keeps the FLL point recorded"
                    );
                }
                assert!(
                    restore_fll_ascending(record.deep_idle, false),
                    "the baseline FLL restore must use the ascending order"
                );
                // The recovery flags keep `has_pending_rollback()` true while
                // not raised, so the idle sample withholds the rail.
                let pending_rollback = record.clock_changed || record.voltage_changed;
                assert!(pending_rollback);
                assert_eq!(
                    boost3_idle_publish_args(record.current, pending_rollback, 0, 17_000, 250_000)
                        .1,
                    None,
                    "the idle sample must withhold the rail while a rollback is pending"
                );
            }
        }
    }

    #[test]
    fn boost3_transition_keeps_the_pre_recovery_power_sample() {
        let volt = Some(900_000);
        assert_eq!(
            boost3_transition_publish(Some(17_000), volt, 250_000, Some(139)),
            Boost3LivePublish::TransitionVolt {
                volt_uv: volt,
                power_cap_mw: 250_000,
                gpc_mhz: Some(139),
            }
        );
        assert_eq!(
            boost3_transition_publish(None, volt, 250_000, Some(139)),
            Boost3LivePublish::PowerVolt {
                volt_uv: volt,
                power_mw: 0,
                power_cap_mw: 250_000,
                gpc_mhz: Some(139),
            }
        );
    }

    #[test]
    fn boost3_failed_step_down_keeps_the_measured_power_sample() {
        let volt = Some(900_000);
        assert_eq!(
            boost3_failed_step_down_publish(Some(17_000), false, volt, 250_000, Some(139)),
            Boost3LivePublish::TransitionVolt {
                volt_uv: volt,
                power_cap_mw: 250_000,
                gpc_mhz: Some(139),
            }
        );
        assert_eq!(
            boost3_failed_step_down_publish(None, false, volt, 250_000, Some(139)),
            Boost3LivePublish::PowerVolt {
                volt_uv: volt,
                power_mw: 0,
                power_cap_mw: 250_000,
                gpc_mhz: Some(139),
            }
        );
        assert_eq!(
            boost3_failed_step_down_publish(None, true, volt, 250_000, Some(139)),
            Boost3LivePublish::TransitionVolt {
                volt_uv: volt,
                power_cap_mw: 250_000,
                gpc_mhz: Some(139),
            }
        );
        // A failed transport passes Some(0) to invalidate the clock, while an
        // unverified rail with a readable clock passes None to leave it unchanged.
        for gpc_mhz in [Some(0), None] {
            assert_eq!(
                boost3_failed_step_down_publish(Some(17_000), false, volt, 250_000, gpc_mhz),
                Boost3LivePublish::TransitionVolt {
                    volt_uv: volt,
                    power_cap_mw: 250_000,
                    gpc_mhz,
                }
            );
        }
    }

    #[test]
    fn successful_wake_publishes_the_restored_clock_and_rail() {
        let target = OperatingPoint {
            clocks: FllClocks {
                gpc_khz: 1_582_000,
                xbar_khz: 1_088_000,
                sys_khz: 1_088_000,
            },
            rail: LogicRail {
                target_uv: 900_000,
                minimum_uv: 900_000,
            },
        };
        assert_eq!(
            boost3_wake_publish(target, 250_000),
            Boost3LivePublish::TransitionVolt {
                volt_uv: Some(900_000),
                power_cap_mw: 250_000,
                gpc_mhz: Some(791),
            },
            "a successful wake publishes the restored clock and rail without restamping power"
        );
        let source = include_str!("gp107_pmu.rs");
        let start = source.find("fn wake_from_idle(").expect("wake path");
        let body = &source[start..];
        let body = &body[..body
            .find("\n    /// Advises the idle park")
            .expect("next function")];
        let success = body.split_once("Ok(()) => {").expect("success arm").1;
        let success = &success[..success.find("Err(status) => {").expect("error arm")];
        assert!(
            success.contains("boost3_wake_publish(target, eff_power_cap_mw)"),
            "the successful wake publishes the restored point"
        );
        assert!(
            success.contains("publish_boost3_live_selection(pci,"),
            "the wake uses the live selection publisher"
        );
    }

    #[test]
    fn failed_curve_refresh_fail_closed_recovers_to_baseline_without_boosting() {
        let source = include_str!("gp107_pmu.rs");
        let start = source
            .find("fn fail_closed_step_down(")
            .expect("step-down");
        let body = &source[start..];
        let body = &body[..body.find("fn step_down_boost3_to_rated(").expect("next function")];
        let check = body
            .find("b3.curve_refresh_failed")
            .expect("curve verification check");
        let restore = body
            .find("let restored = self.restore(io, transport);")
            .expect("baseline recovery");
        let execute = body
            .find("gp10x_boost3::execute_fail_closed_step_down(")
            .expect("rated step-down");
        assert!(
            check < restore && restore < execute,
            "an unverified curve recovers to baseline before any rated step-down"
        );
        assert!(
            body[check..restore].contains("!transport.has_failed()"),
            "a dead transport still reports the unconfirmed step-down"
        );
        assert!(
            body[restore..execute].contains("b3.retire_requested = true;"),
            "an unconfirmed baseline recovery requests retirement"
        );
        let service = source
            .split_once("fn service_boost3(")
            .expect("service_boost3")
            .1;
        let service = &service[..service.find("\nimpl ClockHardware").expect("next")];
        assert!(
            service.contains("b3.gov.hold_recovery();"),
            "a failed curve keeps the governor recovery restriction"
        );
        let refresh = source
            .split_once("fn refresh_boost3_curve(")
            .expect("refresh_boost3_curve")
            .1;
        let refresh = &refresh[..refresh.find("\n    /// The PMU transport died").expect("next")];
        assert!(
            refresh.contains("b3.curve_refresh_failed = false;"),
            "only a successful curve rebuild clears the unverified state"
        );
    }

    #[test]
    fn restore_assume_power_uses_transition_telemetry() {
        let baseline = OperatingPoint {
            clocks: FllClocks {
                gpc_khz: 139_000,
                xbar_khz: 1_088_000,
                sys_khz: 1_088_000,
            },
            rail: LogicRail {
                target_uv: 693_750,
                minimum_uv: 693_750,
            },
        };
        let (assume, volt, power, cap, gpc) =
            boost3_restore_publish_args(17_000, baseline, 17_000, 250_000);
        assert!(assume);
        assert_eq!(volt, Some(693_750));
        assert_eq!(gpc, Some(69));
        assert_eq!(
            boost3_live_publish(assume, volt, power, cap, gpc),
            Boost3LivePublish::TransitionVolt {
                volt_uv: Some(693_750),
                power_cap_mw: 250_000,
                gpc_mhz: Some(69),
            }
        );
        let (assume, volt, power, cap, gpc) =
            boost3_restore_publish_args(0, baseline, 42_000, 250_000);
        assert!(!assume);
        assert_eq!(
            boost3_live_publish(assume, volt, power, cap, gpc),
            Boost3LivePublish::PowerVolt {
                volt_uv: Some(693_750),
                power_mw: 42_000,
                power_cap_mw: 250_000,
                gpc_mhz: Some(69),
            }
        );
    }

    #[test]
    fn idle_power_sample_publishes_the_active_parked_rail() {
        let current = OperatingPoint {
            clocks: FllClocks {
                gpc_khz: 139_000,
                xbar_khz: 1_088_000,
                sys_khz: 1_088_000,
            },
            rail: LogicRail {
                target_uv: 650_000,
                minimum_uv: 650_000,
            },
        };
        let (assume, volt, power, cap, gpc) =
            boost3_idle_publish_args(current, false, 0, 17_000, 250_000);
        assert!(!assume);
        assert_eq!(volt, Some(650_000));
        assert_eq!(gpc, None);
        assert_eq!(
            boost3_live_publish(assume, volt, power, cap, gpc),
            Boost3LivePublish::PowerVolt {
                volt_uv: Some(650_000),
                power_mw: 17_000,
                power_cap_mw: 250_000,
                gpc_mhz: None,
            }
        );
        let (assume, volt, power, cap, gpc) =
            boost3_idle_publish_args(current, false, 17_000, 17_000, 250_000);
        assert!(assume);
        assert_eq!(
            boost3_live_publish(assume, volt, power, cap, gpc),
            Boost3LivePublish::TransitionVolt {
                volt_uv: Some(650_000),
                power_cap_mw: 250_000,
                gpc_mhz: None,
            }
        );
        let (assume, volt, power, cap, gpc) =
            boost3_idle_publish_args(current, true, 0, 17_000, 250_000);
        assert!(!assume);
        assert_eq!(volt, None);
        assert_eq!(
            boost3_live_publish(assume, volt, power, cap, gpc),
            Boost3LivePublish::PowerVolt {
                volt_uv: None,
                power_mw: 17_000,
                power_cap_mw: 250_000,
                gpc_mhz: None,
            }
        );
        let (assume, volt, power, cap, gpc) =
            boost3_idle_publish_args(current, true, 17_000, 17_000, 250_000);
        assert!(assume);
        assert_eq!(volt, None);
        assert_eq!(
            boost3_live_publish(assume, volt, power, cap, gpc),
            Boost3LivePublish::TransitionVolt {
                volt_uv: None,
                power_cap_mw: 250_000,
                gpc_mhz: None,
            },
            "a withheld rail clears the hwmon voltage sample without publishing the assumed power"
        );
    }

    #[test]
    fn mclk_latched_periodic_tick_withholds_pending_rollback_rail() {
        assert_eq!(
            mclk_latched_tick(true, true, true, true),
            MclkLatchTick::Return {
                rail_publish: Some(boost3_withheld_rail()),
            },
            "the periodic MCLK-latch return withholds a pending rollback's rail"
        );
        assert_eq!(
            mclk_latched_tick(true, true, true, false),
            MclkLatchTick::Return { rail_publish: None },
            "a steady MCLK latch without a pending rollback publishes nothing"
        );
        assert_eq!(
            mclk_latched_tick(true, true, false, true),
            MclkLatchTick::NotLatched,
            "an unlatched periodic tick runs the pending-rollback path"
        );
        assert_eq!(
            mclk_latched_tick(false, true, true, true),
            MclkLatchTick::NotLatched,
            "a demand tick still runs the policy with the MCLK latch set"
        );
        assert_eq!(
            mclk_latched_tick(true, false, true, true),
            MclkLatchTick::NotLatched,
            "the MCLK-latch early return is GP102 only"
        );
    }

    #[test]
    fn pending_rollback_idle_tick_withholds_the_rail_before_early_exits() {
        let current = OperatingPoint {
            clocks: FllClocks {
                gpc_khz: 139_000,
                xbar_khz: 1_088_000,
                sys_khz: 1_088_000,
            },
            rail: LogicRail {
                target_uv: 650_000,
                minimum_uv: 650_000,
            },
        };
        assert_eq!(
            boost3_idle_publish(current, true, 0, Some((17_000, 250_000))),
            Boost3IdlePublish::Publish(Boost3LivePublish::PowerVolt {
                volt_uv: None,
                power_mw: 17_000,
                power_cap_mw: 250_000,
                gpc_mhz: None,
            }),
            "the sampled path keeps publishing power and cap with the rail withheld"
        );
        assert_eq!(
            boost3_idle_publish(current, true, 17_000, Some((17_000, 250_000))),
            Boost3IdlePublish::Publish(Boost3LivePublish::TransitionVolt {
                volt_uv: None,
                power_cap_mw: 250_000,
                gpc_mhz: None,
            }),
            "assume-power publishes the cap with the rail withheld"
        );
        for assume_power_mw in [0, 17_000] {
            assert_eq!(
                boost3_idle_publish(current, true, assume_power_mw, None),
                Boost3IdlePublish::Publish(Boost3LivePublish::TransitionVolt {
                    volt_uv: None,
                    power_cap_mw: 0,
                    gpc_mhz: None,
                }),
                "the rate-limited and failed-sample exits withhold the rail immediately"
            );
        }
        assert_eq!(
            boost3_idle_publish(current, false, 0, None),
            Boost3IdlePublish::Keep,
            "without a pending rollback a failed sample keeps the previous reading"
        );
        assert_eq!(
            boost3_pending_rollback_publish(true),
            Some(Boost3LivePublish::TransitionVolt {
                volt_uv: None,
                power_cap_mw: 0,
                gpc_mhz: None,
            }),
            "the latched, failed-transport, faulted and absent-boost3 early returns withhold the rail"
        );
        assert_eq!(
            boost3_pending_rollback_publish(false),
            None,
            "without a pending rollback the early returns leave the previous reading"
        );
    }

    struct MockFailedParkVideo {
        events: Vec<&'static str>,
        rail_result: Result<(), NvStatus>,
        video_result: Result<(), NvStatus>,
    }

    impl FailedParkVideoOps for MockFailedParkVideo {
        fn restore_baseline_rail(&mut self) -> Result<(), NvStatus> {
            self.events.push("restore-rail");
            self.rail_result
        }

        fn restore_video(&mut self) -> Result<(), NvStatus> {
            self.events.push("restore-video");
            self.video_result
        }
    }

    #[test]
    fn failed_park_restores_the_baseline_rail_before_the_nominal_video_clock() {
        let mut ops = MockFailedParkVideo {
            events: Vec::new(),
            rail_result: Ok(()),
            video_result: Ok(()),
        };
        assert_eq!(
            restore_video_after_failed_park(&mut ops, true),
            FailedParkVideoRestore::Restored
        );
        assert_eq!(
            ops.events,
            ["restore-rail", "restore-video"],
            "voltage before frequency: the baseline rail is restored before the nominal video clock"
        );

        let mut ops = MockFailedParkVideo {
            events: Vec::new(),
            rail_result: Err(INVALID_STATE),
            video_result: Ok(()),
        };
        assert_eq!(
            restore_video_after_failed_park(&mut ops, true),
            FailedParkVideoRestore::RailFailed
        );
        assert_eq!(
            ops.events,
            ["restore-rail"],
            "a failed baseline rail restore withholds the nominal video clock request"
        );

        let mut ops = MockFailedParkVideo {
            events: Vec::new(),
            rail_result: Ok(()),
            video_result: Err(INVALID_STATE),
        };
        assert_eq!(
            restore_video_after_failed_park(&mut ops, false),
            FailedParkVideoRestore::VideoFailed(INVALID_STATE)
        );
        assert_eq!(
            ops.events,
            ["restore-video"],
            "an unchanged rail already supports the nominal video clock"
        );
    }

    #[test]
    fn early_baseline_rail_restore_covers_lower_rail_parks_and_the_mclk_latch() {
        assert!(
            early_baseline_rail_restore(true, true, false, false),
            "an unlatched divider park still raises the baseline rail before the FLLs"
        );
        assert!(
            early_baseline_rail_restore(true, false, true, false),
            "a verified lower-rail FLL-only park raises the baseline rail before the FLLs"
        );
        assert!(
            !early_baseline_rail_restore(true, true, false, true),
            "a latched MCLK failure leaves the delegated restore to reject without a rail transition"
        );
        assert!(
            !early_baseline_rail_restore(true, false, true, true),
            "a latched MCLK failure also skips the lower-rail FLL-only raise"
        );
        assert!(!early_baseline_rail_restore(false, true, false, false));
        assert!(!early_baseline_rail_restore(false, false, true, false));
        assert!(!early_baseline_rail_restore(true, false, false, false));
        let source = include_str!("gp107_pmu.rs");
        let restore = source
            .split_once("fn restore_gp102(")
            .and_then(|(_, rest)| rest.split_once("\n    fn "))
            .map(|(rest, _)| rest)
            .expect("restore_gp102 body");
        assert!(
            restore.contains("self.deep_rail_lowered,"),
            "restore_gp102 passes the verified lower-rail park to the early raise"
        );
        assert!(
            restore.contains("self.deep_rail_lowered = false;"),
            "a completed baseline restore clears the lower-rail park marker"
        );
        let raised = source
            .split_once("fn raise_to(")
            .and_then(|(_, rest)| rest.split_once("\n    fn "))
            .map(|(rest, _)| rest)
            .expect("raise_to body");
        assert!(
            raised.contains("self.deep_rail_lowered = false;"),
            "raising the boosted rail clears the lower-rail park protection"
        );
    }

    #[test]
    fn verified_boost_wake_does_not_restore_the_deep_park_direction() {
        // Wake from a verified deep park: the boosted rail and FLLs are verified,
        // then the MCLK operation fails after touching DRAM and the ordinary
        // restore rejects on the MCLK latch before restoring those FLLs.
        let mut deep_idle = true;
        let mut upward_restore_pending = true;
        let mut clock_changed = true;
        let mut voltage_changed = true;
        let mut raised = false;
        let mut mclk_restore_failed = true;
        clear_deep_park_after_verified_boost(&mut deep_idle, &mut upward_restore_pending);
        assert!(!deep_idle && !upward_restore_pending);
        assert!(
            !restore_fll_ascending(deep_idle, upward_restore_pending),
            "the verified boosted FLLs restore to the baseline descending"
        );
        let mut events = [""; 6];
        let mut n = 0usize;
        let restored = gp10x_mclk_p0::restore_mclk_clock_and_voltage(
            &mut (&mut events, &mut n),
            false,
            gp10x_mclk_p0::RestoreFlags {
                mclk_restore_failed: &mut mclk_restore_failed,
                mclk_p0_active: false,
                clock_changed: &mut clock_changed,
                voltage_changed: &mut voltage_changed,
                raised: &mut raised,
            },
            |(ev, len)| {
                ev[**len] = "mclk";
                **len += 1;
                Ok(())
            },
            |(ev, len)| {
                ev[**len] = "clock";
                **len += 1;
                Ok(())
            },
            |(ev, len)| {
                ev[**len] = "voltage";
                **len += 1;
                Ok(())
            },
        );
        assert_eq!(restored, Err(INVALID_STATE));
        assert_eq!(
            n, 0,
            "the ordinary restore rejects before the boosted FLLs move"
        );
        assert!(clock_changed && voltage_changed && mclk_restore_failed);

        // Last-resort teardown must not raise (lower) the baseline rail while
        // the FLLs are still boosted: the rail follows the baseline FLL restore.
        let mut events = [""; 6];
        let mut n = 0usize;
        let outcome = gp10x_mclk_p0::teardown_last_resort(
            &mut (&mut events, &mut n),
            gp10x_mclk_p0::TeardownFlags {
                transport_failed: false,
                unretired_request: false,
                retry_mclk: false,
                restore_rail_before_clock: restore_fll_ascending(deep_idle, upward_restore_pending),
                clock_changed: &mut clock_changed,
                voltage_changed: &mut voltage_changed,
            },
            |_| false,
            |_| Ok(()),
            |(ev, len)| {
                ev[**len] = "readback";
                **len += 1;
                true
            },
            |(ev, len)| {
                ev[**len] = "rail";
                **len += 1;
                Ok(())
            },
            |(ev, len)| {
                ev[**len] = "core";
                **len += 1;
                Ok(())
            },
            |(ev, len)| {
                ev[**len] = "voltage";
                **len += 1;
                Ok(())
            },
        );
        assert_eq!(outcome, gp10x_mclk_p0::TeardownOutcome::Restored);
        assert_eq!(
            &events[..n],
            &["readback", "core", "voltage"],
            "no baseline rail transition before the boosted FLLs come down"
        );
        assert!(!clock_changed && !voltage_changed);

        // A genuine below-baseline park keeps the deep direction: the baseline
        // rail is raised and verified before the ascending baseline FLL request.
        let mut clock_changed = true;
        let mut voltage_changed = true;
        let mut events = [""; 6];
        let mut n = 0usize;
        let outcome = gp10x_mclk_p0::teardown_last_resort(
            &mut (&mut events, &mut n),
            gp10x_mclk_p0::TeardownFlags {
                transport_failed: false,
                unretired_request: false,
                retry_mclk: false,
                restore_rail_before_clock: restore_fll_ascending(true, true),
                clock_changed: &mut clock_changed,
                voltage_changed: &mut voltage_changed,
            },
            |_| false,
            |_| Ok(()),
            |(ev, len)| {
                ev[**len] = "readback";
                **len += 1;
                true
            },
            |(ev, len)| {
                ev[**len] = "rail";
                **len += 1;
                Ok(())
            },
            |(ev, len)| {
                ev[**len] = "core";
                **len += 1;
                Ok(())
            },
            |(ev, len)| {
                ev[**len] = "voltage";
                **len += 1;
                Ok(())
            },
        );
        assert_eq!(outcome, gp10x_mclk_p0::TeardownOutcome::Restored);
        assert_eq!(&events[..n], &["readback", "rail", "core", "voltage"]);
        assert!(!clock_changed && !voltage_changed);
    }

    #[test]
    fn failed_park_terminal_state_keeps_the_video_flag_for_wake_and_teardown() {
        for video_moved in [false, true] {
            for baseline_recovered in [false, true] {
                for rail_lowered in [false, true] {
                    let state =
                        FailedParkState::terminal(video_moved, baseline_recovered, rail_lowered);
                    assert_eq!(
                        state.video_lowered, video_moved,
                        "wake and teardown restore a video clock left parked by the failed park"
                    );
                    assert_eq!(state.clock_changed, !baseline_recovered);
                    assert_eq!(state.voltage_changed, !baseline_recovered);
                    assert_eq!(state.upward_restore_pending, !baseline_recovered);
                    assert_eq!(
                        state.deep_rail_lowered,
                        rail_lowered && !baseline_recovered,
                        "an unrecovered lower-rail park keeps the rail obligation for retry"
                    );
                    assert_eq!(
                        restore_fll_ascending(false, state.upward_restore_pending),
                        !baseline_recovered,
                        "an unrecovered failed park keeps the upward baseline restore order"
                    );
                    assert_eq!(
                        early_baseline_rail_restore(true, false, state.deep_rail_lowered, false),
                        state.deep_rail_lowered,
                        "the retry settles the baseline rail before higher baseline FLL clocks"
                    );
                }
            }
        }
        // A normal boost-to-baseline restore keeps the descending order.
        assert!(!restore_fll_ascending(false, false));
        assert!(restore_fll_ascending(true, false));
        assert!(restore_fll_ascending(false, true));
    }

    #[test]
    fn unconfirmed_divider_rollback_preserves_the_recorded_lower_rail_obligation() {
        let baseline = LogicRail {
            target_uv: 693_750,
            minimum_uv: 693_750,
        };
        let lowered = LogicRail {
            target_uv: 650_000,
            minimum_uv: 650_000,
        };
        let point = OperatingPoint {
            clocks: FllClocks {
                gpc_khz: 139_000,
                xbar_khz: 405_000,
                sys_khz: 405_000,
            },
            rail: lowered,
        };
        assert_eq!(
            deep_rail_lowered_after_outcome(lowered, baseline, DividerParkResult::Parked(point),),
            Some(true)
        );
        assert_eq!(
            deep_rail_lowered_after_outcome(
                baseline,
                baseline,
                DividerParkResult::RolledBack {
                    rail_restored: true,
                },
            ),
            Some(false)
        );
        assert_eq!(
            deep_rail_lowered_after_outcome(
                baseline,
                baseline,
                DividerParkResult::Unconfirmed {
                    status: INVALID_STATE,
                    rail_verified: true,
                },
            ),
            Some(false)
        );
        assert_eq!(
            deep_rail_lowered_after_outcome(
                lowered,
                baseline,
                DividerParkResult::Unconfirmed {
                    status: INVALID_STATE,
                    rail_verified: false,
                },
            ),
            None,
            "an unverified divider rollback keeps the earlier lower-rail obligation"
        );
    }

    #[test]
    fn video_client_outcome_requires_the_matching_sequence_status() {
        // Only the matching sequence's retired reply can confirm or refuse the
        // posted clock move; a missing reply or a failed rail read is
        // unconfirmed even when another sequence's completion advanced the
        // transport counters.
        assert_eq!(
            video_client_outcome(Ok(693_750), Some(0)),
            VideoClientOutcome::Applied
        );
        assert_eq!(
            video_client_outcome(Ok(693_750), Some(1)),
            VideoClientOutcome::Refused(NvStatus::NOT_SUPPORTED)
        );
        assert_eq!(
            video_client_outcome(Ok(693_750), None),
            VideoClientOutcome::Unconfirmed(INVALID_STATE)
        );
        assert_eq!(
            video_client_outcome(Err(NvStatus(0x997)), Some(0)),
            VideoClientOutcome::Unconfirmed(NvStatus(0x997)),
            "a failed rail read leaves the posted request unconfirmed"
        );
        assert_eq!(
            video_client_outcome(Err(NvStatus(0x997)), None),
            VideoClientOutcome::Unconfirmed(NvStatus(0x997))
        );
    }

    #[test]
    fn video_client_outcome_keeps_the_move_obligation_unless_refused() {
        let applied = video_client_outcome(Ok(0), Some(0));
        let refused = video_client_outcome(Ok(0), Some(1));
        let unconfirmed = video_client_outcome(Ok(0), None);

        assert!(applied.clock_may_have_moved());
        assert_eq!(applied.abort_status(), None);
        assert_eq!(applied.applied(), Ok(()));

        assert!(!refused.clock_may_have_moved());
        assert_eq!(refused.abort_status(), Some(NvStatus::NOT_SUPPORTED));
        assert_eq!(refused.applied(), Err(NvStatus::NOT_SUPPORTED));

        assert!(
            unconfirmed.clock_may_have_moved(),
            "an unconfirmed posted request may have moved the video clock"
        );
        assert_eq!(unconfirmed.abort_status(), Some(INVALID_STATE));
        assert_eq!(unconfirmed.applied(), Err(INVALID_STATE));

        // Only a confirmed refusal lets the FLL-only fallback retire the
        // video-client configuration; an applied or unconfirmed move keeps
        // the video client and the restore obligation for wake and teardown.
        for (outcome, clears, moved) in [
            (applied, false, true),
            (refused, true, false),
            (unconfirmed, false, true),
        ] {
            let video_moved = outcome.clock_may_have_moved();
            assert_eq!(video_moved, moved);
            assert_eq!(fallback_clears_video_client(true, video_moved), clears);
            let state = FailedParkState::terminal(video_moved, true, false);
            assert_eq!(state.video_lowered, moved);
            assert!(!state.deep_rail_lowered);
        }
    }

    #[test]
    fn video_only_rollback_pending_drives_bounded_retry_and_retirement() {
        // After a failed wake restored the FLL and rail but not the nominal
        // video clock, only the parked video flag is left.
        let video_pending = pending_video_restore(true, false);
        assert!(video_pending);
        assert!(rollback_pending(false, false, false, video_pending, false));
        assert!(restore_keeps_wake_tick(true, video_pending));
        assert!(!restore_keeps_wake_tick(false, video_pending));
        assert!(!restore_keeps_wake_tick(true, false));

        // A lower clock or rail change is still a pending rollback on its own.
        assert!(rollback_pending(false, true, false, false, false));
        assert!(rollback_pending(false, false, true, false, false));
        // An intentional deep-idle park keeps its lowered video clock without
        // a pending rollback, and a raised point is not a rollback.
        assert!(!pending_video_restore(true, true));
        assert!(!rollback_pending(
            false,
            false,
            false,
            pending_video_restore(true, true),
            false
        ));
        assert!(!rollback_pending(true, false, false, video_pending, false));

        // Each failed retry spends one bounded attempt; retirement follows when
        // the budget is exhausted while the video restore is still pending.
        let mut retries = 0u8;
        let mut attempts = 0u8;
        while rollback_pending(false, false, false, video_pending, false)
            && rollback_can_retry(false, retries)
        {
            retries += 1;
            attempts += 1;
            assert!(gp107_boost::settle_retry_budget(Err(INVALID_STATE), &mut retries).is_err());
        }
        assert_eq!(attempts, LIVE_ROLLBACK_RETRIES);
        assert_eq!(retries, LIVE_ROLLBACK_RETRIES);
        assert!(!rollback_can_retry(false, retries));
        assert!(rollback_pending(false, false, false, video_pending, false));
        // A successful restore clears the retry budget, and a poisoned
        // transport retires immediately even with retries left.
        assert!(gp107_boost::settle_retry_budget(Ok(()), &mut retries).is_ok());
        assert_eq!(retries, 0);
        assert!(!rollback_can_retry(true, 0));
    }

    #[test]
    fn gp102_teardown_restores_a_parked_divider_after_failed_transport_readback() {
        assert_eq!(
            gp102_teardown_divider_restore(false, false),
            Gp102TeardownDividerRestore::None
        );
        assert_eq!(
            gp102_teardown_divider_restore(false, true),
            Gp102TeardownDividerRestore::None
        );
        assert_eq!(
            gp102_teardown_divider_restore(true, false),
            Gp102TeardownDividerRestore::WithTransport
        );
        assert_eq!(
            gp102_teardown_divider_restore(true, true),
            Gp102TeardownDividerRestore::ReadbackThenRestore,
            "a parked divider is restored through BAR0 readback even when the PMU transport failed"
        );
        let source = include_str!("gp107_pmu.rs");
        let stop = source
            .split_once("pub(super) fn stop_runtime_clock(")
            .expect("stop_runtime_clock")
            .1;
        let stop = &stop[..stop
            .find("\n    pub(super) fn failed_at_default_clocks")
            .expect("next fn")];
        assert!(stop.contains("gp102_teardown_divider_restore("));
        assert!(stop.contains("Gp102TeardownDividerRestore::ReadbackThenRestore"));
        assert!(stop.contains("hardware.verify_baseline_readback(&mut io)"));
        assert!(stop.contains("hardware.restore_host_divider(&mut io)"));
        assert!(
            stop.contains("if hardware.host_divider_parked {\n            return Err(errno(INVALID_STATE));\n        }"),
            "a still-parked divider must fail closed before finish_gp102_teardown can accept readback"
        );
        assert!(
            !stop.contains("host_divider_parked && !self.transport.has_failed()"),
            "the failed-transport path must not skip the divider obligation"
        );
    }

    #[test]
    fn gp102_teardown_refuses_a_pending_video_restore() {
        // A refused or unconfirmed nominal video restore keeps the obligation
        // and propagates the restore failure instead of a clean teardown.
        assert_eq!(
            gp102_teardown_restore_result(Err(NvStatus(0x65)), true),
            Err(NvStatus(0x65))
        );
        assert_eq!(
            gp102_teardown_restore_result(Ok(()), true),
            Err(INVALID_STATE),
            "a parked video clock cannot report a clean restore"
        );
        assert_eq!(
            gp102_teardown_restore_result(Err(INVALID_STATE), false),
            Err(INVALID_STATE)
        );
        assert_eq!(gp102_teardown_restore_result(Ok(()), false), Ok(()));

        // The baseline-readback and conditional-reset branch still applies to
        // an unretired transport reply when no video restore is pending.
        let unretired = gp10x_mclk_p0::TransportStatus {
            failed: false,
            unretired_reply: true,
        };
        assert!(unretired.unusable());
        let mut events = [""; 2];
        let mut count = 0usize;
        let stop = gp10x_mclk_p0::finish_gp102_teardown(
            &mut (&mut events, &mut count),
            Err(INVALID_STATE),
            |_| unretired,
            |(events, count)| {
                events[**count] = "vfe";
                **count += 1;
                Err(INVALID_STATE)
            },
            |(events, count)| {
                events[**count] = "readback";
                **count += 1;
                Ok(())
            },
        );
        assert_eq!(stop, Ok(gp10x_mclk_p0::TeardownStop::ResetOnStop));
        assert_eq!(&events[..count], &["readback"]);

        let healthy = gp10x_mclk_p0::TransportStatus::default();
        assert!(!healthy.unusable());
        let mut count = 0usize;
        let stop = gp10x_mclk_p0::finish_gp102_teardown(
            &mut (&mut events, &mut count),
            Err(INVALID_STATE),
            |_| healthy,
            |(events, count)| {
                events[**count] = "vfe";
                **count += 1;
                Ok(())
            },
            |(events, count)| {
                events[**count] = "readback";
                **count += 1;
                Ok(())
            },
        );
        assert_eq!(stop, Err(INVALID_STATE));
        assert_eq!(count, 0);
    }

    #[test]
    fn divider_only_rollback_pending_drives_bounded_retry_and_retirement() {
        // After a wake restored the FLL and rail but failed to put the nominal
        // host divider back, only the parked divider flag is left.
        let divider_pending = pending_divider_restore(true, false);
        assert!(divider_pending);
        assert!(rollback_pending(
            false,
            false,
            false,
            false,
            divider_pending
        ));
        assert!(restore_keeps_wake_tick(true, divider_pending));
        assert!(!restore_keeps_wake_tick(false, divider_pending));
        assert!(!restore_keeps_wake_tick(true, false));

        // An intentional deep-idle park keeps its parked divider without a
        // pending rollback, an unparked divider is not pending, and a raised
        // point is not a rollback.
        assert!(!pending_divider_restore(true, true));
        assert!(!pending_divider_restore(false, false));
        assert!(!rollback_pending(
            false,
            false,
            false,
            false,
            pending_divider_restore(true, true)
        ));
        assert!(!rollback_pending(
            true,
            false,
            false,
            false,
            divider_pending
        ));

        // Each failed retry spends one bounded attempt; retirement follows when
        // the budget is exhausted while the divider restore is still pending.
        let mut retries = 0u8;
        let mut attempts = 0u8;
        while rollback_pending(false, false, false, false, divider_pending)
            && rollback_can_retry(false, retries)
        {
            retries += 1;
            attempts += 1;
            assert!(gp107_boost::settle_retry_budget(Err(INVALID_STATE), &mut retries).is_err());
        }
        assert_eq!(attempts, LIVE_ROLLBACK_RETRIES);
        assert_eq!(retries, LIVE_ROLLBACK_RETRIES);
        assert!(!rollback_can_retry(false, retries));
        assert!(rollback_pending(
            false,
            false,
            false,
            false,
            divider_pending
        ));
        // A poisoned transport retires immediately instead of leaving the
        // parked divider unverified.
        assert!(!rollback_can_retry(true, 0));
        assert!(
            rollback_pending(false, false, false, false, divider_pending)
                && !rollback_can_retry(true, 0)
        );
    }

    #[test]
    fn final_owner_release_with_p0_mclk_and_poisoned_transport_requests_retirement() {
        let mut mclk_restore_failed = false;
        let mut clock_changed = true;
        let mut voltage_changed = true;
        let mut raised = true;
        let mut calls = 0u32;
        let restored = gp10x_mclk_p0::restore_mclk_clock_and_voltage(
            &mut calls,
            true,
            gp10x_mclk_p0::RestoreFlags {
                mclk_restore_failed: &mut mclk_restore_failed,
                mclk_p0_active: true,
                clock_changed: &mut clock_changed,
                voltage_changed: &mut voltage_changed,
                raised: &mut raised,
            },
            |calls| {
                *calls += 1;
                Ok(())
            },
            |calls| {
                *calls += 1;
                Ok(())
            },
            |calls| {
                *calls += 1;
                Ok(())
            },
        );
        assert_eq!(restored, Err(INVALID_STATE));
        assert_eq!(calls, 0, "the poisoned transport runs no restore callback");
        assert!(mclk_restore_failed, "the P0 MCLK failure is latched");
        assert!(!raised, "the released operating point is no longer raised");
        assert!(clock_changed && voltage_changed);
        let pending = rollback_pending(raised, clock_changed, voltage_changed, false, false);
        assert!(pending && !rollback_can_retry(true, 0));

        let source = include_str!("gp107_pmu.rs");
        let retire = source
            .split_once("pub(super) fn rollback_requires_retirement(")
            .expect("rollback_requires_retirement")
            .1;
        let retire = &retire[..retire
            .find("\n    #[inline(never)]\n    pub(super) fn service_runtime_clock(")
            .expect("next method")];
        assert!(
            retire.contains(
                "hardware.has_pending_rollback() && !hardware.can_retry_rollback(&self.transport)"
            ),
            "the worker retires this pending non-retryable rollback"
        );
        let control = include_str!("gp107_firmware.rs");
        assert!(
            control.contains("self.session.rollback_requires_retirement(self.clock)"),
            "the worker asks the session when retirement is required"
        );
        let worker = include_str!("adapter_start.rs");
        assert!(worker.contains("if clock.service_requires_retirement() {"));
        assert!(worker.contains("nv_rs_runtime_stop_from_worker(pci);"));
    }

    #[test]
    fn failed_clock_or_rail_restore_keeps_the_wake_tick() {
        // A failed core-clock or voltage restore leaves the changed flags set,
        // so `has_pending_rollback()` (the caller's tick argument) stays true
        // and the 20 ms wake tick keeps driving the bounded rollback retries
        // instead of dropping to the slow tick.
        let clock_pending = rollback_pending(false, true, false, false, false);
        let voltage_pending = rollback_pending(false, false, true, false, false);
        assert!(clock_pending && voltage_pending);
        assert!(restore_keeps_wake_tick(true, clock_pending));
        assert!(restore_keeps_wake_tick(true, voltage_pending));
        assert!(!restore_keeps_wake_tick(false, clock_pending));
        assert!(!restore_keeps_wake_tick(false, voltage_pending));
        assert!(!restore_keeps_wake_tick(true, false));
        // A raised point is not a rollback until the restore unraises it: while
        // raised, `has_pending_rollback()` is false and the pending-rollback
        // tick does not run, so the fast tick drops as it did before.
        assert!(!rollback_pending(true, true, true, true, true));
        assert!(!restore_keeps_wake_tick(
            true,
            rollback_pending(true, true, false, false, false)
        ));
    }

    #[test]
    fn cancelled_deep_park_transfers_to_pending_rollback() {
        // Cancelling the wake owner of a verified deep park gives up the
        // scheduled restore, so the parked FLL and rail become a pending
        // rollback even though the park itself set no recovery flags.
        let mut clock_changed = false;
        let mut voltage_changed = false;
        transfer_cancelled_deep_park(true, &mut clock_changed, &mut voltage_changed);
        assert!(clock_changed && voltage_changed);
        let video_pending = pending_video_restore(true, true);
        let divider_pending = pending_divider_restore(true, true);
        assert!(!video_pending && !divider_pending);
        assert!(rollback_pending(
            false,
            clock_changed,
            voltage_changed,
            video_pending,
            divider_pending
        ));
        // A dead transport retires the runtime instead of cancelling the wake
        // owner with no recovery scheduled.
        assert!(
            rollback_pending(
                false,
                clock_changed,
                voltage_changed,
                video_pending,
                divider_pending
            ) && !rollback_can_retry(true, 0)
        );

        // Cancelling a park that never lowered the point leaves no rollback.
        let mut clock_changed = false;
        let mut voltage_changed = false;
        transfer_cancelled_deep_park(false, &mut clock_changed, &mut voltage_changed);
        assert!(!clock_changed && !voltage_changed);
        assert!(!rollback_pending(
            false,
            clock_changed,
            voltage_changed,
            pending_video_restore(false, false),
            pending_divider_restore(false, false)
        ));
    }

    struct MockPendingRollbackTick {
        events: Vec<&'static str>,
        published: Option<Boost3LivePublish>,
        retry_status: NvStatus,
    }

    impl PendingRollbackTickOps for MockPendingRollbackTick {
        fn publish_idle(&mut self) {
            self.events.push("publish-idle");
            let current = OperatingPoint {
                clocks: FllClocks {
                    gpc_khz: 139_000,
                    xbar_khz: 1_088_000,
                    sys_khz: 1_088_000,
                },
                rail: LogicRail {
                    target_uv: 650_000,
                    minimum_uv: 650_000,
                },
            };
            let Boost3IdlePublish::Publish(selection) =
                boost3_idle_publish(current, true, 0, Some((17_000, 250_000)))
            else {
                panic!("a pending rollback with a fresh sample publishes");
            };
            self.published = Some(selection);
        }

        fn retry_rollback(&mut self) -> Result<(), NvStatus> {
            self.events.push("retry-rollback");
            if self.retry_status == NvStatus::OK {
                Ok(())
            } else {
                Err(self.retry_status)
            }
        }
    }

    #[test]
    fn pending_rollback_tick_keeps_the_idle_publish_running() {
        let mut tick = MockPendingRollbackTick {
            events: Vec::new(),
            published: None,
            retry_status: INVALID_STATE,
        };
        assert_eq!(service_pending_rollback_tick(&mut tick), Err(INVALID_STATE));
        assert_eq!(
            tick.events,
            ["publish-idle", "retry-rollback"],
            "the idle sample runs before the pending rollback retry returns"
        );
        assert_eq!(
            tick.published,
            Some(Boost3LivePublish::PowerVolt {
                volt_uv: None,
                power_mw: 17_000,
                power_cap_mw: 250_000,
                gpc_mhz: None,
            }),
            "power and cap publish with the unverified rail withheld"
        );
    }
}
