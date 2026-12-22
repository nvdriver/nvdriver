//! Gen 663: GP104 (GTX 1070 Ti, GDDR5) signed-PMU board-object upload and
//! one-shot rated-P0 bring-up on GPU0.
//!
//! The board-object serializers and the observed P8->P0 steps live in
//! `nv_rs_core::gpu` (`gp104_mclk`, `gp10x_mclk_p0`, `gp107_*`). This module
//! is the kernel-side glue: read the board VBIOS and VIN fuses, serialize and
//! upload the VFE / voltage / thermal / clock groups through the PMU surface
//! transport, read the evaluated VF curve, then raise the logic rail and FLLs
//! to the board boost point and replay the cold GDDR5 P8->P0 sequence.
//!
//! One-shot boot diagnostic: only GPU0 (`0000:01:00.0`, BDF `0x0000_0100`)
//! runs it. Every step is logged (`0x4c49_50xx`) and any failure before the
//! first voltage/clock write leaves the boot clocks untouched.

use super::{LiveEngine, PmuTransportIo};
use core::ffi::c_void;
use nv_rs_abi::NvStatus;
use nv_rs_core::gpu::gp107_clock_transition::{OperatingPoint, VoltageAction, REQUEST_BYTES};
use nv_rs_core::gpu::{
    gp104_mclk, gp107_clock_control, gp107_clock_domains, gp107_clock_fll, gp107_clock_points,
    gp107_clock_programs, gp107_clock_thermal, gp107_clock_transition, gp107_clock_vfe,
    gp107_clock_vin, gp107_voltage, gp10x_mclk_p0, pmu_fbq, pmu_irq_service, pmu_volt,
};

unsafe extern "C" {
    fn nv_rs_bringup_note(pci: *mut c_void, code: u32, value: u32);
    fn nv_rs_os_busy_us(microseconds: u32);
    fn nv_rs_rom_buffer_alloc(bytes: usize) -> *mut c_void;
    fn nv_rs_rom_buffer_free(buffer: *mut c_void);
    fn nv_rs_rom_acpi_read(
        pci: *mut c_void,
        offset: u32,
        bytes: u32,
        destination: *mut c_void,
        status: *mut u32,
    ) -> i32;
    fn nv_rs_gp104_mclk_n2_14_mask() -> u32;
}

const NOTE: u32 = 0x4c49_5000;
const INVALID_STATE: NvStatus = NvStatus(0x40);
const IO_ERROR: NvStatus = NvStatus(0xffff);
const DEADLINE_NS: u64 = 2_000_000_000;
const PAGE: u32 = 0x1000;
const PROM_BASE: u32 = 0x30_0000;
const PROM_BYTES: usize = 0x40000;
const FLL_CONTROLLERS: [(u32, u8, u32); 8] = [
    (gp107_clock_transition::GPC2CLK, 3, 0x1e0200),
    (gp107_clock_transition::GPC2CLK, 4, 0x1e0600),
    (gp107_clock_transition::GPC2CLK, 5, 0x1e0a00),
    (gp107_clock_transition::GPC2CLK, 6, 0x1e0e00),
    (gp107_clock_transition::GPC2CLK, 7, 0x1e1200),
    (gp107_clock_transition::GPC2CLK, 8, 0x1e1600),
    (gp107_clock_transition::XBAR2CLK, 2, 0x136400),
    (gp107_clock_transition::SYS2CLK, 0, 0x136e00),
];

// Note offsets from 0x4c49_5000.
const N_START: u32 = 0x00;
const N_ROM: u32 = 0x01;
const N_VOLT_SER: u32 = 0x02;
const N_CLOCK_SER: u32 = 0x03;
const N_CPUCTL: u32 = 0x04;
const N_IRQSTAT: u32 = 0x05;
const N_MSGQ: u32 = 0x06;
const N_IRQMASK: u32 = 0x07;
const N_GPU_ID: u32 = 0x0c;
const N_VFE: u32 = 0x10; // +0..1
const N_VOLT_DEV: u32 = 0x12;
const N_VOLT_RAIL: u32 = 0x13;
const N_VOLT_POL: u32 = 0x14;
const N_VOLT_LOAD: u32 = 0x15;
const N_VOLT_GET0: u32 = 0x16;
const N_VOLT_UV0: u32 = 0x17;
const N_THERM: u32 = 0x18; // +0..1
const N_CLOCK_GRP: u32 = 0x1a; // +class-1
const N_VIN_LOAD: u32 = 0x20;
const N_VFE_ACTIVE: u32 = 0x21;
const N_CURVE_STATUS: u32 = 0x22;
const N_CURVE_COUNT: u32 = 0x23;
const N_CURVE_FREQ: u32 = 0x24;
const N_CURVE_UV: u32 = 0x25;
const N_PEAK_GPC: u32 = 0x26;
const N_PEAK_XBAR: u32 = 0x27;
const N_PEAK_SYS: u32 = 0x28;
const N_PEAK_TARGET_UV: u32 = 0x29;
const N_PEAK_MIN_UV: u32 = 0x2a;
const N_BASE_DUTY: u32 = 0x2b;
const N_BASE_VID_UV: u32 = 0x2c;
const N_BASE_LOGIC_UV: u32 = 0x2d;
const N_BASE_GPC: u32 = 0x2e;
const N_BASE_XBAR: u32 = 0x2f;
const N_BASE_SYS: u32 = 0x30;
const N_VOLT_VALIDATE: u32 = 0x31;
const N_VOLT_SET: u32 = 0x32;
const N_RAISE_DUTY: u32 = 0x33;
const N_RAISE_GET_UV: u32 = 0x34;
const N_FLL_REQUEST: u32 = 0x35;
const N_FLL_VERIFY: u32 = 0x36;
const N_RAISE_GPC: u32 = 0x37;
const N_RAISE_XBAR: u32 = 0x38;
const N_RAISE_SYS: u32 = 0x39;
const N_SCOPE: u32 = 0x3a;
const N_ENTRY: u32 = 0x3b;
const N_PRE_SNAP: u32 = 0x3c; // 5 notes
const N_POST_SNAP: u32 = 0x41; // 5 notes
const N_MCLK_STEP: u32 = 0x46;
const N_TRAINING_FAIL: u32 = 0x47;
const N_SEQ_RPC: u32 = 0x48;
const N_WRITEIF_MISS: u32 = 0x49;
// Snapshot layout relative to base: tag, counter, r24, r00, training pack.
const N_RESTORE_TOTAL: u32 = 0xa0;
const N_RESTORE_FLL_REQ: u32 = 0xa1;
const N_RESTORE_FLL_VERIFY: u32 = 0xa2;
const N_RESTORE_VOLT_VALIDATE: u32 = 0xa3;
const N_RESTORE_VOLT_SET: u32 = 0xa4;
const N_RESTORE_VID: u32 = 0xa5;
const N_RESTORE_GET_UV: u32 = 0xa6;
const N_THERM_HDR: u32 = 0x60; // 4 words before class 0x22 upload
const N_PRE_THERM_CPUCTL: u32 = 0x64;
const N_PRE_THERM_IRQSTAT: u32 = 0x65;
const N_PRE_THERM_Q: u32 = 0x66;
const N_PRE_THERM_MSGQ: u32 = 0x67;
const N_PRE_THERM_CURSOR1: u32 = 0x68;
const N_PRE_THERM_CURSOR0: u32 = 0x69;
const N_STAGE_DMEM: u32 = 0x70; // 8 words: DMEM 0x500..0x51f on failure
const N_FAIL_DMEM_CUR: u32 = 0x78; // 4 words: DMEM 0x12c0..0x12cc
const N_FAIL_GLOBALS: u32 = 0x7c; // 4 words: DMEM 0x22e8..0x22f4
const N_STAGE: u32 = 0xd0;
const N_RESULT: u32 = 0xd1;
const N_LAST_ERROR: u32 = 0xd2;
const N_FAIL_CPUCTL: u32 = 0xda;
const N_FAIL_IRQSTAT: u32 = 0xdb;
const N_FAIL_Q0: u32 = 0xdc;
const N_FAIL_Q1: u32 = 0xdd;
const N_FAIL_MSGQ: u32 = 0xde;
const N_FAIL_PC: u32 = 0xdf;
const N_FAIL_CURSOR0: u32 = 0xe0;
const N_FAIL_CURSOR1: u32 = 0xe1;
// type-4 ordering) around each voltage Validate/Set pair.
const N_PWM_PHASE: u32 = 0x50; // 1 = raise, 2 = restore
const N_PWM_PRE_PERIOD: u32 = 0x51;
const N_PWM_PRE_DUTY: u32 = 0x52;
const N_PWM_POST_PERIOD: u32 = 0x53;
const N_PWM_POST_DUTY: u32 = 0x54;
const N_PWM_WRITE_PERIOD: u32 = 0x55;
const N_PWM_WRITE_DUTY: u32 = 0x56;
const N_PWM_POLLS: u32 = 0x57;
const N_PWM_FINAL_PERIOD: u32 = 0x58;
const N_PWM_FINAL_DUTY: u32 = 0x59;
const N_PWM_RESULT: u32 = 0x5a;
const N_PWM_CPUCTL: u32 = 0x5b;
const N_PWM_IRQSTAT: u32 = 0x5c;
const N_PWM_PC: u32 = 0x5d;
const N_PWM_SET_UV: u32 = 0x80;
const N_PWM_DECODED_DUTY: u32 = 0x81;
const N_PWM_DECODED_UV: u32 = 0x82;
const N_PWM_UV_MISMATCH: u32 = 0x83;
// Gen 666: PMU-mediated PWR/FwSec firmware load diagnostics (unit 6,
// function 0x1c, image staged in the PMU super surface at +0x56e70).
const N_PWR_PAYLOAD: u32 = 0x84;
const N_PWR_SURF: u32 = 0x85;
const N_PWR_LOAD_RESULT: u32 = 0x86;
const N_PWR_STARTED: u32 = 0x87;
const N_PWR_PRE500: u32 = 0x88;
const N_PWR_PRE508: u32 = 0x89;
const N_PWR_PRE50C: u32 = 0x8a;
const N_PWR_PRE5FC: u32 = 0x8b;
const N_PWR_PRE100: u32 = 0x8c;
const N_PWR_PRE60C: u32 = 0x8d;
const N_PWR_PRE554: u32 = 0x8e;
const N_PWR_PRE5F8: u32 = 0x8f;
const N_PWR_PRE5F4: u32 = 0x90;
const N_PWR_PRE_PWM0_P: u32 = 0x91;
const N_PWR_PRE_PWM0_D: u32 = 0x92;
const N_PWR_PRE_PWM1_P: u32 = 0x93;
const N_PWR_PRE_PWM1_D: u32 = 0x94;
const N_PWR_PRE_PTH_P: u32 = 0x95;
const N_PWR_PRE_PTH_D: u32 = 0x96;
const N_PWR_PRE_EB10: u32 = 0x97;
const N_PWR_PRE_EB14: u32 = 0x98;
const N_PWR_POST500: u32 = 0x99;
const N_PWR_POST508: u32 = 0x9a;
const N_PWR_POST50C: u32 = 0x9b;
const N_PWR_POST5FC: u32 = 0x9c;
const N_PWR_POST100: u32 = 0x9d;
const N_PWR_POST60C: u32 = 0x9e;
const N_PWR_POST554: u32 = 0x9f;
const N_PWR_POST5F8: u32 = 0xa7;
const N_PWR_POST5F4: u32 = 0xa8;
const N_PWR_POST_PWM0_P: u32 = 0xa9;
const N_PWR_POST_PWM0_D: u32 = 0xaa;
const N_PWR_POST_PWM1_P: u32 = 0xab;
const N_PWR_POST_PWM1_D: u32 = 0xac;
const N_PWR_POST_PTH_P: u32 = 0xad;
const N_PWR_POST_PTH_D: u32 = 0xae;
const N_PWR_POST_EB10: u32 = 0xaf;
const N_PWR_POST_EB14: u32 = 0xb0;
const N_PWR_POST_CPUCTL: u32 = 0xb1;
const N_PWR_POST_IRQSTAT: u32 = 0xb2;
const N_PWR_POST_MSGQ: u32 = 0xb3;
const N_PWR_POST_PC: u32 = 0xb4;
const N_SET_PTH_PERIOD: u32 = 0xb5;
const N_SET_PTH_DUTY: u32 = 0xb6;
const N_SET_PWR_PERIOD: u32 = 0xb7;
const N_SET_PWR_DUTY: u32 = 0xb8;
const N_SET_PWR_500: u32 = 0xb9;
const N_SET_PWR_508: u32 = 0xba;
const N_SET_PWR_5FC: u32 = 0xbb;
const N_SET_PWR_60C: u32 = 0xbc;
const N_SET_PWR_100: u32 = 0xbd;
// Gen 667: post-request handler-effect probes and non-fatal start check.
const N_PWR_POST524: u32 = 0xbe;
const N_PWR_POST_DMEM: u32 = 0xbf;
const N_PWR_POST_DMEM_752C: u32 = 0xe2;
// Gen 669: post-FLL clock-transition diagnostics.
const N_POST_FLL_PTH_P: u32 = 0xe3;
const N_POST_FLL_PTH_D: u32 = 0xe4;
const N_POST_FLL_PWR_P: u32 = 0xe5;
const N_POST_FLL_PWR_D: u32 = 0xe6;
const N_POST_FLL_UV: u32 = 0xe7;
const N_MCLK_COEFF: u32 = 0x1f0;
// Gen 677: PMGR power board-object probe (five PMGR groups + PWR_DEVICE copy-out).
const N_PMGR_GROUP: u32 = 0x200; // +0..4: status per cmd 4..8
const N_PMGR_SHAPE_MASK: u32 = 0x205;
const N_PMGR_SHAPE_COUNT: u32 = 0x206;
const N_PMGR_BUILD_ERR: u32 = 0x207;
const N_PMGR_COPY_ST: u32 = 0x208;
const N_PMGR_REC: u32 = 0x209; // +0 total mW, +1 max slot, +2 max raw mW
const N_PMGR_SCRATCH_ERR: u32 = 0x20c;
const N_PMGR_VBIOS_ERR: u32 = 0x20d;
// Gen 690: runtime copy-out diagnostics (RPC path removed).
const N_PMGR_CH_MASK: u32 = 0x217;
const N_PMGR_CH_IDX: u32 = 0x218;
const N_PMGR_CPUCTL: u32 = 0x219;
const N_PMGR_SLOT_RAW: u32 = 0x230; // +slot: status slot +0x20 low u32 (mW)

/// Gen 690: the PWR_DEVICE copy-out status entry has a 0x10-byte group
/// header followed by 0x60-byte status slots (stride 0x60). reference
/// sums its low u32 over the active channel mask directly as mW (no fixed
/// point scaling). Slot+0x14/+0x28 are the rail voltage in uV, not power.
fn copyout_entry_power_mw(raw: u32) -> Option<u32> {
    (5_000..=350_000).contains(&raw).then_some(raw)
}

/// Parse the active slots of a completed PWR_DEVICE copy-out. Returns the
/// VBIOS-derived `pmgr+0xde0` channel mask, 0x1 on GP104), plus the max
/// contributing slot and its raw mW for diagnostics. Every active `mask` bit
/// has its raw `slot+0x20` logged at `0x230+slot`.
fn pmgr_copyout_power(
    io: &mut PmuTransportIo<'_>,
    mask: u32,
    chan_mask: u32,
    log_slots: bool,
) -> Option<(u32, u32, u32)> {
    use nv_rs_core::gpu::pmu_fbq::Io as _;
    let surface = nv_rs_core::gpu::gv100_pmu_tables::COPY_OUT.surface;
    let mut sum = 0u32;
    let mut best_slot = 0u32;
    let mut best_raw = 0u32;
    let mut slot = 0u32;
    while slot < 32 {
        if mask & (1 << slot) != 0 {
            let base = surface + 0x10 + slot * 0x60 + 0x20;
            let mut raw_bytes = [0u8; 4];
            if io.surface_read(base, &mut raw_bytes).is_err() {
                return None;
            }
            let raw = u32::from_le_bytes(raw_bytes);
            if log_slots {
                note(io.engine.pci, N_PMGR_SLOT_RAW + slot, raw);
            }
            if (chan_mask >> slot) & 1 != 0 {
                if let Some(mw) = copyout_entry_power_mw(raw) {
                    sum = sum.saturating_add(mw);
                    if mw > best_raw {
                        best_raw = mw;
                        best_slot = slot;
                    }
                }
            }
        }
        slot += 1;
    }
    (5_000..=350_000)
        .contains(&sum)
        .then_some((sum, best_slot, best_raw))
}

/// Rewrite the whole PWR_DEVICE copy-out region before a copy-out (header,
/// zeroed status slots, empty sub-group header), matching reference's
/// `pmu_write_copy_out` shape. Streams small chunks to keep stack tiny.
fn pmgr_write_copyout_headers(
    io: &mut PmuTransportIo<'_>,
    mask: u32,
    count: u16,
) -> Result<(), NvStatus> {
    use nv_rs_core::gpu::gv100_pmu_tables;
    use nv_rs_core::gpu::pmu_fbq::Io as _;
    let copy = gv100_pmu_tables::COPY_OUT;
    let total = copy.region as usize;
    let mut base = 0usize;
    while base < total {
        let mut chunk = [0u8; 0x40];
        let n = core::cmp::min(chunk.len(), total - base);
        let mut i = 0usize;
        while i < n {
            chunk[i] = core::hint::black_box(gv100_pmu_tables::copy_out_byte(
                mask, count, base + i,
            ));
            i += 1;
        }
        io.surface_write(copy.surface + base as u32, &chunk[..n])?;
        base += n;
    }
    Ok(())
}

/// Gen 690: issue one PWR_DEVICE copy-out through the live PMU transport and
/// parse the active status slots. Called at 1 Hz from the parked runtime thread.
/// The Gen 688/689 PMGR_LOAD + PWR_MONITOR_GET_STATUS RPC path is removed: it
/// returned NOT_SUPPORTED on GP104 and halted the PMU, while the copy-out path
/// (with the corrected class-0x4e shunt calibrations) keeps the PMU healthy.
pub(super) unsafe fn pmgr_power_poll(engine: &mut LiveEngine) -> Option<u32> {
    if !engine.pmgr_power_ready || engine.pmu_surface == 0 || engine.pmu_transport.is_null() {
        return None;
    }
    let (mask, count) = (engine.pmgr_power_mask, engine.pmgr_power_count);
    let chan_mask = engine.pmgr_chan_mask;
    let transport = unsafe { &mut *engine.pmu_transport };
    if !transport.is_ready() || transport.has_failed() {
        return None;
    }
    let surface = engine.pmu_surface;
    let mut io = PmuTransportIo {
        engine,
        surface,
        head_base: 0x10a4a0,
        ring_base: 0x8200,
        element: 0x800,
        suppress_head: false,
        captured_head: 0,
    };
    if pmgr_write_copyout_headers(&mut io, mask, count).is_err() {
        return None;
    }
    let len = nv_rs_core::gpu::gv100_pmu_tables::request_len(
        nv_rs_core::gpu::gv100_pmu_tables::COPY_OUT_CMD,
    )?;
    if len > 0x80 {
        return None;
    }
    let mut request = [0u8; 0x80];
    let mut i = 0usize;
    while i < len {
        request[i] = core::hint::black_box(nv_rs_core::gpu::gv100_pmu_tables::request_byte(
            nv_rs_core::gpu::gv100_pmu_tables::COPY_OUT_CMD,
            i,
        ));
        i += 1;
    }
    let status = match transport.execute_with_scratch(
        &mut io,
        pmu_fbq::Queue::Low,
        &mut request[..len],
        0,
    ) {
        Ok(status) => status,
        Err(_) => return None,
    };
    if status != NvStatus::OK {
        return None;
    }
    let (sum, _max, _) = pmgr_copyout_power(&mut io, mask, chan_mask, false)?;
    // The runtime poll repeats forever; do not emit per-poll notes (the old
    // `4c495214`/`4c495215` pair filled the kernel log ring). The sampled value
    // still reaches `update_live_telemetry` (hwmon/nvidia-smi).
    Some(sum)
}

/// period is the PTHERM period divided by four and its duty the PTHERM duty
/// divided by four. The thermal-device registers `0x20340/0x20344` are the
/// 4x-resolution view; Gen 665 showed they ignore host writes.
const PWR_VID_PERIOD_REGISTER: u32 = 0x10eb30;
const PWR_VID_DUTY_REGISTER: u32 = 0x10eb34;
const PWR_VID_PERIOD1_REGISTER: u32 = 0x10eb38;
const PWR_VID_DUTY1_REGISTER: u32 = 0x10eb3c;
const PWR_VID_ALT_PERIOD_REGISTER: u32 = 0x10eb10;
const PWR_VID_ALT_DUTY_REGISTER: u32 = 0x10eb14;
const PWR_PAYLOAD_SURFACE_OFFSET: u32 = 0x56e70;
const PWR_IMAGE_BYTES: usize = 0x8100;
const PWR_PAYLOAD_OFFSET: usize = 0x100;
const PWR_PAYLOAD_BYTES: usize = 0x8000;
const PWR_CONFIG_WORD: u32 = 0x0210_8000;

struct ClockGroup {
    class: u8,
    offset: u32,
    bytes: usize,
    scratch: usize,
}

const CLOCK_GROUPS: [ClockGroup; 6] = [
    ClockGroup { class: 1, offset: 0x079d30, bytes: gp107_clock_domains::GROUP_BYTES, scratch: 0x190 },
    ClockGroup { class: 2, offset: 0x07f3f0, bytes: gp107_clock_programs::GROUP_BYTES, scratch: 0xb0 },
    ClockGroup { class: 3, offset: 0x079500, bytes: gp107_clock_vin::GROUP_BYTES, scratch: 0x40 },
    ClockGroup { class: 4, offset: 0x07ebc0, bytes: gp107_clock_fll::GROUP_BYTES, scratch: 0x40 },
    ClockGroup { class: 5, offset: 0x08a370, bytes: gp107_clock_points::GROUP_BYTES, scratch: 0x110 },
    ClockGroup { class: 6, offset: 0x07cfa0, bytes: gp107_clock_control::GROUP_BYTES, scratch: 0xe0 },
];

const VFE_GROUPS: [ClockGroup; 2] = [
    ClockGroup { class: 0x19, offset: 0x1a23b0, bytes: gp107_clock_vfe::VARIABLE_GROUP_BYTES, scratch: 0x1e0 },
    ClockGroup { class: 0x1a, offset: 0x15a2a0, bytes: gp107_clock_vfe::EQUATION_GROUP_BYTES, scratch: 0x110 },
];

const THERMAL_GROUPS: [ClockGroup; 2] = [
    ClockGroup { class: 0x22, offset: 0x03c4b0, bytes: gp107_clock_thermal::DEVICE_GROUP_BYTES, scratch: 0x20 },
    ClockGroup { class: 0x23, offset: 0x0394b0, bytes: gp107_clock_thermal::CHANNEL_GROUP_BYTES, scratch: 0x30 },
];

struct ClockImage {
    ptr: *mut u8,
    size: usize,
}

impl ClockImage {
    fn allocate(size: usize) -> Result<Self, NvStatus> {
        if size == 0 {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        let ptr = unsafe { nv_rs_rom_buffer_alloc(size) } as *mut u8;
        if ptr.is_null() {
            Err(NvStatus::INSUFFICIENT_RESOURCES)
        } else {
            Ok(Self { ptr, size })
        }
    }
    fn bytes(&self) -> &[u8] {
        unsafe { core::slice::from_raw_parts(self.ptr, self.size) }
    }
    fn bytes_mut(&mut self) -> &mut [u8] {
        unsafe { core::slice::from_raw_parts_mut(self.ptr, self.size) }
    }
}

impl Drop for ClockImage {
    fn drop(&mut self) {
        unsafe { nv_rs_rom_buffer_free(self.ptr.cast()) };
    }
}

fn note(pci: *mut c_void, offset: u32, value: u32) {
    unsafe { nv_rs_bringup_note(pci, NOTE + offset, value) };
}

fn fail_note(io: &mut PmuTransportIo<'_>, stage: u32, status: NvStatus) -> Result<(), NvStatus> {
    let pci = io.engine.pci;
    note(pci, N_STAGE, stage);
    note(pci, N_LAST_ERROR, status.0);
    note(pci, N_RESULT, 0x8000_0000 | ((stage & 0x3f) << 16) | (status.0 & 0xffff));
    let cpuctl = io.engine.rd32_pri(0x10_a100);
    let irqstat = io.engine.rd32_pri(0x10_a008);
    let q0 = io.engine.rd32_pri(0x10_a4a0) | (io.engine.rd32_pri(0x10_a4a4) << 16);
    let q1 = io.engine.rd32_pri(0x10_a4b0) | (io.engine.rd32_pri(0x10_a4b4) << 16);
    let msgq = io.engine.rd32_pri(0x10_a4c8) | (io.engine.rd32_pri(0x10_a4cc) << 16);
    let pc = unsafe { io.engine.pmu_debug_reg(21) };
    let cursor0 = io.engine.gp104_dmem_word(0x12c4);
    let cursor1 = io.engine.gp104_dmem_word(0x12c8);
    note(pci, N_FAIL_CPUCTL, cpuctl);
    note(pci, N_FAIL_IRQSTAT, irqstat);
    note(pci, N_FAIL_Q0, q0);
    note(pci, N_FAIL_Q1, q1);
    note(pci, N_FAIL_MSGQ, msgq);
    note(pci, N_FAIL_PC, pc);
    note(pci, N_FAIL_CURSOR0, cursor0);
    note(pci, N_FAIL_CURSOR1, cursor1);
    let mut index = 0u32;
    while index < 8 {
        note(pci, N_STAGE_DMEM + index, io.engine.gp104_dmem_word(0x500 + index * 4));
        index += 1;
    }
    index = 0;
    while index < 4 {
        note(pci, N_FAIL_DMEM_CUR + index, io.engine.gp104_dmem_word(0x12c0 + index * 4));
        note(pci, N_FAIL_GLOBALS + index, io.engine.gp104_dmem_word(0x22e8 + index * 4));
        index += 1;
    }
    Err(status)
}

/// Raw BAR0 read with the PRI settle delay (matches the PR's plain guard.read).
fn reg(io: &mut PmuTransportIo<'_>, offset: u32) -> Result<u32, NvStatus> {
    Ok(io.engine.rd32_pri(u64::from(offset)))
}

/// Read that rejects the PRI dropped-read sentinels.
fn reg_checked(io: &mut PmuTransportIo<'_>, offset: u32) -> Result<u32, NvStatus> {
    let value = io.engine.rd32_pri(u64::from(offset));
    if value == u32::MAX || value & 0xfff0_0000 == 0xbad0_0000 {
        Err(IO_ERROR)
    } else {
        Ok(value)
    }
}

fn write_reg(io: &mut PmuTransportIo<'_>, offset: u32, value: u32) -> Result<(), NvStatus> {
    io.engine.wr32(u64::from(offset), value);
    Ok(())
}

fn acpi_read(io: &mut PmuTransportIo<'_>, offset: u32, bytes: &mut [u8]) -> Result<(), i32> {
    let mut result = IO_ERROR.0;
    let error = unsafe {
        nv_rs_rom_acpi_read(
            io.engine.pci,
            offset,
            bytes.len() as u32,
            bytes.as_mut_ptr().cast(),
            &mut result,
        )
    };
    if error != 0 {
        return Err(error);
    }
    if result == NvStatus::OK.0 {
        Ok(())
    } else {
        Err(-5)
    }
}

#[inline(never)]
fn read_acpi_image(io: &mut PmuTransportIo<'_>) -> Result<ClockImage, i32> {
    let mut header = ClockImage::allocate(PAGE as usize).map_err(|s| -(s.0 as i32))?;
    acpi_read(io, 0, header.bytes_mut())?;
    let header = header.bytes();
    if header[..2] != [0x55, 0xaa] {
        return Err(-22);
    }
    let offset = usize::from(u16::from_le_bytes([header[0x18], header[0x19]]));
    let pcir = header.get(offset..offset + 0x18).ok_or(-22)?;
    if pcir[..6] != *b"PCIR\xde\x10" || pcir[0x14] != 0 {
        return Err(-95);
    }
    let size = usize::from(u16::from_le_bytes([pcir[0x10], pcir[0x11]])) * 512;
    if !(PAGE as usize..=0x80000).contains(&size) {
        return Err(-22);
    }
    let mut image = ClockImage::allocate(size).map_err(|s| -(s.0 as i32))?;
    for (index, page) in image.bytes_mut().chunks_mut(PAGE as usize).enumerate() {
        acpi_read(io, index as u32 * PAGE, page)?;
    }
    Ok(image)
}

#[inline(never)]
fn read_prom_image(io: &mut PmuTransportIo<'_>) -> Result<ClockImage, NvStatus> {
    let mut raw = ClockImage::allocate(PROM_BYTES)?;
    for (index, chunk) in raw.bytes_mut().chunks_exact_mut(4).enumerate() {
        let word = reg(io, PROM_BASE + (index as u32) * 4)?;
        for (dst, src) in chunk.iter_mut().zip(word.to_le_bytes()) {
            *dst = core::hint::black_box(src);
        }
    }
    let mut assembled = ClockImage::allocate(PROM_BYTES)?;
    let len = gp107_voltage::assemble_prom_image(raw.bytes(), assembled.bytes_mut())?;
    drop(raw);
    let mut image = ClockImage::allocate(len)?;
    for (dst, &src) in image.bytes_mut().iter_mut().zip(&assembled.bytes()[..len]) {
        *dst = core::hint::black_box(src);
    }
    Ok(image)
}

fn read_rom_image(io: &mut PmuTransportIo<'_>) -> Result<ClockImage, NvStatus> {
    match read_acpi_image(io) {
        Ok(image) => {
            note(io.engine.pci, N_ROM, 1);
            Ok(image)
        }
        Err(error) => {
            note(io.engine.pci, N_ROM, 0x100 | (error as u32 & 0xff));
            match read_prom_image(io) {
                Ok(image) => {
                    note(io.engine.pci, N_ROM, 2);
                    Ok(image)
                }
                Err(status) => Err(status),
            }
        }
    }
}

#[inline(never)]
fn build_clock_groups(
    rom: &[u8],
    fuses: &gp107_clock_vin::Fuses,
) -> Result<ClockImage, NvStatus> {
    let domains = gp107_clock_domains::ClockDomains::from_rom(rom)?;
    let programs = gp107_clock_programs::ClockPrograms::from_rom(rom)?;
    let vfe_bytes: usize = VFE_GROUPS.iter().map(|g| g.bytes).sum();
    let thermal_bytes: usize = THERMAL_GROUPS.iter().map(|g| g.bytes).sum();
    let clock_bytes: usize = CLOCK_GROUPS.iter().map(|g| g.bytes).sum();
    let mut groups = ClockImage::allocate(vfe_bytes + thermal_bytes + clock_bytes)?;
    {
        let (vfe, rest) = groups.bytes_mut().split_at_mut(vfe_bytes);
        let (thermal, mut rest) = rest.split_at_mut(thermal_bytes);
        let clock_vfe = gp107_clock_vfe::ClockVfe::from_rom(rom)?;
        programs.validate_vfe(&clock_vfe)?;
        let (variables, equations) = vfe.split_at_mut(gp107_clock_vfe::VARIABLE_GROUP_BYTES);
        clock_vfe.serialize_variables(variables)?;
        clock_vfe.serialize_equations(equations)?;
        let thermal_rom = gp107_clock_thermal::ClockThermal::from_rom(rom)?;
        let (devices, channels) =
            thermal.split_at_mut(gp107_clock_thermal::DEVICE_GROUP_BYTES);
        thermal_rom.serialize_devices(devices)?;
        thermal_rom.serialize_channels(channels)?;
        for group in &CLOCK_GROUPS {
            let (payload, tail) = rest.split_at_mut(group.bytes);
            rest = tail;
            match group.class {
                1 => domains.serialize_group_with_gpc_delta(payload, 0),
                2 => programs.serialize_group(&domains, gp107_clock_fll::LUT_POINTS, payload),
                3 => gp107_clock_vin::serialize_group(rom, fuses, payload),
                4 => gp107_clock_fll::serialize_group(rom, &domains, payload),
                5 => gp107_clock_points::serialize_group(&programs, &domains, payload),
                6 => gp107_clock_control::serialize_group(rom, &domains, payload),
                _ => Err(INVALID_STATE),
            }?;
        }
    }
    Ok(groups)
}

fn clock_group<'a>(groups: &'a [u8], class: u8) -> Result<&'a [u8], NvStatus> {
    let mut at: usize = VFE_GROUPS.iter().map(|g| g.bytes).sum::<usize>();
    at += THERMAL_GROUPS.iter().map(|g| g.bytes).sum::<usize>();
    for group in &CLOCK_GROUPS {
        let end = at.checked_add(group.bytes).ok_or(INVALID_STATE)?;
        let slice = groups.get(at..end).ok_or(INVALID_STATE)?;
        if group.class == class {
            return Ok(slice);
        }
        at = end;
    }
    Err(INVALID_STATE)
}

fn upload_group(
    io: &mut PmuTransportIo<'_>,
    transport: &mut pmu_fbq::Transport,
    unit: u8,
    class: u8,
    offset: u32,
    scratch: usize,
    group: &[u8],
    note_off: u32,
) -> Result<(), NvStatus> {
    use pmu_fbq::Io as _;
    if let Err(status) = io.surface_write(offset, group) {
        note(io.engine.pci, note_off, 0x8000_0000 | status.0);
        return Err(status);
    }
    let mut request = pmu_volt::build_volt_boardobjgrp_set_rpc(class);
    request[1] = unit;
    match transport.execute_with_scratch(io, pmu_fbq::Queue::Low, &mut request, scratch) {
        Ok(status) if status == NvStatus::OK => {
            note(io.engine.pci, note_off, 0);
            Ok(())
        }
        Ok(status) => {
            note(io.engine.pci, note_off, status.0);
            Err(status)
        }
        Err(status) => {
            note(io.engine.pci, note_off, 0x8000_0000 | status.0);
            Err(NvStatus(0x8000_0000 | status.0))
        }
    }
}

fn read_logic_voltage(
    io: &mut PmuTransportIo<'_>,
    transport: &mut pmu_fbq::Transport,
) -> Result<u32, NvStatus> {
    let mut request = pmu_volt::build_volt_rail_get_voltage_rpc(0);
    let status = match transport.execute(io, &mut request) {
        Ok(status) => status,
        Err(status) => return Err(NvStatus(0x8000_0000 | status.0)),
    };
    if status != NvStatus::OK {
        return Err(status);
    }
    Ok(pmu_volt::parse_volt_rail_get_voltage_reply(&request))
}

#[inline(never)]
fn load_voltage(
    io: &mut PmuTransportIo<'_>,
    transport: &mut pmu_fbq::Transport,
    voltage: &[u8],
) -> Result<u32, NvStatus> {
    let mut bytes = voltage;
    for (class, offset, size, scratch, note_off) in [
        (0x13u8, 0x1e4b50u32, gp107_voltage::DEVICE_GROUP_BYTES, 0x40usize, N_VOLT_DEV),
        (0x12, 0x1e5770, gp107_voltage::RAIL_GROUP_BYTES, 0x50, N_VOLT_RAIL),
        (0x14, 0x1e5360, gp107_voltage::POLICY_GROUP_BYTES, 0x20, N_VOLT_POL),
    ] {
        let (group, rest) = bytes.split_at(size);
        bytes = rest;
        upload_group(io, transport, 0x0e, class, offset, scratch, group, note_off)?;
    }
    let mut load = pmu_volt::build_volt_load_rpc();
    match transport.execute(io, &mut load) {
        Ok(status) if status == NvStatus::OK => note(io.engine.pci, N_VOLT_LOAD, 0),
        Ok(status) => {
            note(io.engine.pci, N_VOLT_LOAD, status.0);
            return Err(status);
        }
        Err(status) => {
            note(io.engine.pci, N_VOLT_LOAD, 0x8000_0000 | status.0);
            return Err(NvStatus(0x8000_0000 | status.0));
        }
    }
    match read_logic_voltage(io, transport) {
        Ok(uv) => {
            note(io.engine.pci, N_VOLT_GET0, 0);
            note(io.engine.pci, N_VOLT_UV0, uv);
            if uv == 0 { Err(INVALID_STATE) } else { Ok(uv) }
        }
        Err(status) => {
            note(io.engine.pci, N_VOLT_GET0, status.0);
            Err(status)
        }
    }
}

#[inline(never)]
fn load_tables(
    io: &mut PmuTransportIo<'_>,
    transport: &mut pmu_fbq::Transport,
    voltage: &[u8],
    groups: &[u8],
) -> Result<u32, NvStatus> {
    let mut rest = groups;
    for (index, group) in VFE_GROUPS.iter().enumerate() {
        let (payload, tail) = rest.split_at(group.bytes);
        rest = tail;
        upload_group(
            io, transport, 0x13, group.class, group.offset, group.scratch,
            payload, N_VFE + index as u32,
        )?;
    }
    let uv = load_voltage(io, transport, voltage)?;
    {
        let pci = io.engine.pci;
        note(pci, N_STAGE, 0x35);
        note(pci, N_PRE_THERM_CPUCTL, io.engine.rd32_pri(0x10_a100));
        note(pci, N_PRE_THERM_IRQSTAT, io.engine.rd32_pri(0x10_a008));
        let put = io.engine.rd32_pri(0x10_a4a4);
        let tail = io.engine.rd32_pri(0x10_a4b4);
        note(pci, N_PRE_THERM_Q, put | (tail << 16));
        let head = io.engine.rd32_pri(0x10_a4c8);
        let mtail = io.engine.rd32_pri(0x10_a4cc);
        note(pci, N_PRE_THERM_MSGQ, head | (mtail << 16));
        note(pci, N_PRE_THERM_CURSOR1, io.engine.gp104_dmem_word(0x12c8));
        note(pci, N_PRE_THERM_CURSOR0, io.engine.gp104_dmem_word(0x12c4));
    }
    for (index, group) in THERMAL_GROUPS.iter().enumerate() {
        let (payload, tail) = rest.split_at(group.bytes);
        rest = tail;
        if index == 0 {
            let mut word = 0u32;
            while word < 4 {
                let at = word as usize * 4;
                let value = u32::from_le_bytes([
                    payload[at],
                    payload[at + 1],
                    payload[at + 2],
                    payload[at + 3],
                ]);
                note(io.engine.pci, N_THERM_HDR + word, value);
                word += 1;
            }
        }
        upload_group(
            io, transport, 0x14, group.class, group.offset, group.scratch,
            payload, N_THERM + index as u32,
        )?;
    }
    for group in &CLOCK_GROUPS {
        let (payload, tail) = rest.split_at(group.bytes);
        rest = tail;
        upload_group(
            io, transport, 0x0d, group.class, group.offset, group.scratch,
            payload, N_CLOCK_GRP + group.class as u32 - 1,
        )?;
        if group.class == 5 {
            let mut request = [0u8; 0x20];
            request[1] = 0x0d;
            request[2] = 0x0a;
            request[0x10] = 2;
            request[0x14] = 0x18;
            match transport.execute(io, &mut request) {
                Ok(status) if status == NvStatus::OK => note(io.engine.pci, N_VIN_LOAD, 0),
                Ok(status) => {
                    note(io.engine.pci, N_VIN_LOAD, status.0);
                    return Err(status);
                }
                Err(status) => {
                    note(io.engine.pci, N_VIN_LOAD, 0x8000_0000 | status.0);
                    return Err(NvStatus(0x8000_0000 | status.0));
                }
            }
        }
    }
    Ok(uv)
}

#[inline(never)]
fn set_vfe_active(
    io: &mut PmuTransportIo<'_>,
    transport: &mut pmu_fbq::Transport,
    enabled: bool,
) -> Result<(), NvStatus> {
    let mut request = [0u8; 0x14];
    request[1] = 0x13;
    request[2] = 2;
    request[0x10] = u8::from(enabled);
    match transport.execute(io, &mut request) {
        Ok(status) if status == NvStatus::OK => {
            note(io.engine.pci, N_VFE_ACTIVE, u32::from(enabled));
            Ok(())
        }
        Ok(status) => {
            note(io.engine.pci, N_VFE_ACTIVE, 0x8000_0000 | status.0);
            Err(status)
        }
        Err(status) => {
            note(io.engine.pci, N_VFE_ACTIVE, 0x8000_0000 | status.0);
            Err(NvStatus(0x8000_0000 | status.0))
        }
    }
}

#[inline(never)]
fn read_clock_curve(
    io: &mut PmuTransportIo<'_>,
    transport: &mut pmu_fbq::Transport,
    status_buf: &mut ClockImage,
) -> Result<(), NvStatus> {
    use pmu_fbq::Io as _;
    const OFFSET: u32 = 0x0b8c50;
    let count = u16::from_le_bytes([status_buf.bytes()[4], status_buf.bytes()[5]]);
    if count == 0 {
        note(io.engine.pci, N_CURVE_STATUS, 0xdead_0001);
        return Err(INVALID_STATE);
    }
    if let Err(status) = io.surface_write(OFFSET, status_buf.bytes()) {
        note(io.engine.pci, N_CURVE_STATUS, 0x8000_0000 | status.0);
        return Err(status);
    }
    let mut request = pmu_volt::build_volt_boardobjgrp_set_rpc(5);
    request[1] = 0x0d;
    request[0x11] = 1;
    match transport.execute_with_scratch(io, pmu_fbq::Queue::Low, &mut request, 0x110) {
        Ok(status) if status == NvStatus::OK => note(io.engine.pci, N_CURVE_STATUS, 0),
        Ok(status) => {
            note(io.engine.pci, N_CURVE_STATUS, status.0);
            return Err(status);
        }
        Err(status) => {
            note(io.engine.pci, N_CURVE_STATUS, 0x8000_0000 | status.0);
            return Err(NvStatus(0x8000_0000 | status.0));
        }
    }
    if let Err(status) = io.surface_read(OFFSET, status_buf.bytes_mut()) {
        note(io.engine.pci, N_CURVE_STATUS, 0x8000_0000 | status.0);
        return Err(status);
    }
    let mut index = 0usize;
    while index < usize::from(count) {
        gp107_clock_points::evaluated_point(status_buf.bytes(), index)?;
        index += 1;
    }
    let first = gp107_clock_points::evaluated_point(status_buf.bytes(), 0)?;
    note(io.engine.pci, N_CURVE_COUNT, u32::from(count));
    note(io.engine.pci, N_CURVE_FREQ, u32::from(first.frequency_mhz));
    note(io.engine.pci, N_CURVE_UV, first.voltage_uv);
    Ok(())
}

/// PRI-paced PWR/FwSec register read with sentinel retries.
fn pwr_reg(io: &mut PmuTransportIo<'_>, offset: u32) -> u32 {
    let mut attempt = 0u32;
    loop {
        let value = io.engine.rd32_pri(u64::from(offset));
        let sentinel = value == u32::MAX || value & 0xfff0_0000 == 0xbad0_0000;
        if !sentinel || attempt >= 4 {
            return value;
        }
        attempt += 1;
        unsafe { nv_rs_os_busy_us(5) };
    }
}

/// Gen 666: load the PWR/PDAEMON firmware through the PMU app's unit-6
/// function-0x1c handler. The handler reads the payload from the PMU super
/// surface at +0x56e70, streams it into the PWR SRAM port (`0x10e510`) and
/// starts the block via `0x10e500` bit 8 with `0x10e508 = config`.
/// `0x10eb30/0x10eb34`; Gen 665 proved the PTHERM pair `0x20340/0x20344`
/// ignores writes while this firmware is not loaded.
#[inline(never)]
fn load_pwr_firmware(
    io: &mut PmuTransportIo<'_>,
    transport: &mut pmu_fbq::Transport,
) -> Result<(), NvStatus> {
    use pmu_fbq::Io as _;
    let pci = io.engine.pci;
    let pre: [(u32, u32); 17] = [
        (0x10_e500, N_PWR_PRE500),
        (0x10_e508, N_PWR_PRE508),
        (0x10_e50c, N_PWR_PRE50C),
        (0x10_e5fc, N_PWR_PRE5FC),
        (0x10_e100, N_PWR_PRE100),
        (0x10_e60c, N_PWR_PRE60C),
        (0x10_e554, N_PWR_PRE554),
        (0x10_e5f8, N_PWR_PRE5F8),
        (0x10_e5f4, N_PWR_PRE5F4),
        (PWR_VID_PERIOD_REGISTER, N_PWR_PRE_PWM0_P),
        (PWR_VID_DUTY_REGISTER, N_PWR_PRE_PWM0_D),
        (PWR_VID_PERIOD1_REGISTER, N_PWR_PRE_PWM1_P),
        (PWR_VID_DUTY1_REGISTER, N_PWR_PRE_PWM1_D),
        (gp107_voltage::VID_PERIOD_REGISTER, N_PWR_PRE_PTH_P),
        (gp107_voltage::VID_DUTY_REGISTER, N_PWR_PRE_PTH_D),
        (PWR_VID_ALT_PERIOD_REGISTER, N_PWR_PRE_EB10),
        (PWR_VID_ALT_DUTY_REGISTER, N_PWR_PRE_EB14),
    ];
    for &(offset, note_off) in &pre {
        let value = pwr_reg(io, offset);
        note(pci, note_off, value);
    }
    let Some(image) = (unsafe { LiveEngine::gp104_pwr_payload(pci) }) else {
        note(pci, N_PWR_PAYLOAD, 0xdead_beef);
        return Err(INVALID_STATE);
    };
    let all = unsafe {
        core::slice::from_raw_parts(
            image.pointer.cast::<u8>().as_ptr(),
            PWR_IMAGE_BYTES,
        )
    };
    let payload = &all[PWR_PAYLOAD_OFFSET..PWR_PAYLOAD_OFFSET + PWR_PAYLOAD_BYTES];
    if let Err(status) = io.surface_write(PWR_PAYLOAD_SURFACE_OFFSET, payload) {
        note(pci, N_PWR_PAYLOAD, 0x8000_0000 | status.0);
        return Err(status);
    }
    note(pci, N_PWR_PAYLOAD, 0);
    let mut head = [0u8; 4];
    let surface_word = match io.surface_read(PWR_PAYLOAD_SURFACE_OFFSET, &mut head) {
        Ok(()) => u32::from_le_bytes(head),
        Err(status) => 0x8000_0000 | status.0,
    };
    note(pci, N_PWR_SURF, surface_word);
    let expected_word = u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]);
    if surface_word != expected_word {
        note(pci, N_PWR_LOAD_RESULT, 0xdead_0001);
        return Err(INVALID_STATE);
    }
    let mut request = [0u8; 0x34];
    request[0] = 0;
    request[1] = 0x06;
    request[2] = 0x1c;
    request[0x10..0x14].copy_from_slice(&0u32.to_le_bytes());
    request[0x18..0x1c].copy_from_slice(&(PWR_PAYLOAD_BYTES as u32).to_le_bytes());
    request[0x1c..0x20].copy_from_slice(&PWR_CONFIG_WORD.to_le_bytes());
    match transport.execute_on(io, pmu_fbq::Queue::Low, &mut request) {
        Ok(status) => {
            note(
                pci,
                N_PWR_LOAD_RESULT,
                (u32::from(request[5]) << 16) | (status.0 & 0xffff),
            );
            if status != NvStatus::OK {
                return Err(status);
            }
        }
        Err(status) => {
            note(pci, N_PWR_LOAD_RESULT, 0x8000_0000 | status.0);
            return Err(NvStatus(0x8000_0000 | status.0));
        }
    }
    unsafe { nv_rs_os_busy_us(20_000) };
    let post: [(u32, u32); 17] = [
        (0x10_e500, N_PWR_POST500),
        (0x10_e508, N_PWR_POST508),
        (0x10_e50c, N_PWR_POST50C),
        (0x10_e5fc, N_PWR_POST5FC),
        (0x10_e100, N_PWR_POST100),
        (0x10_e60c, N_PWR_POST60C),
        (0x10_e554, N_PWR_POST554),
        (0x10_e5f8, N_PWR_POST5F8),
        (0x10_e5f4, N_PWR_POST5F4),
        (PWR_VID_PERIOD_REGISTER, N_PWR_POST_PWM0_P),
        (PWR_VID_DUTY_REGISTER, N_PWR_POST_PWM0_D),
        (PWR_VID_PERIOD1_REGISTER, N_PWR_POST_PWM1_P),
        (PWR_VID_DUTY1_REGISTER, N_PWR_POST_PWM1_D),
        (gp107_voltage::VID_PERIOD_REGISTER, N_PWR_POST_PTH_P),
        (gp107_voltage::VID_DUTY_REGISTER, N_PWR_POST_PTH_D),
        (PWR_VID_ALT_PERIOD_REGISTER, N_PWR_POST_EB10),
        (PWR_VID_ALT_DUTY_REGISTER, N_PWR_POST_EB14),
    ];
    for &(offset, note_off) in &post {
        let value = pwr_reg(io, offset);
        note(pci, note_off, value);
    }
    let post500 = pwr_reg(io, 0x10_e500);
    let post508 = pwr_reg(io, 0x10_e508);
    note(pci, N_PWR_POST_CPUCTL, io.engine.rd32_pri(0x10_a100));
    note(pci, N_PWR_POST_IRQSTAT, io.engine.rd32_pri(0x10_a008));
    note(
        pci,
        N_PWR_POST_MSGQ,
        io.engine.rd32_pri(0x10_a4c8) | (io.engine.rd32_pri(0x10_a4cc) << 16),
    );
    note(pci, N_PWR_POST_PC, unsafe { io.engine.pmu_debug_reg(21) });
    note(pci, N_PWR_POST524, pwr_reg(io, 0x10_e524));
    note(pci, N_PWR_POST_DMEM, io.engine.gp104_dmem_word(0x742c));
    note(pci, N_PWR_POST_DMEM_752C, io.engine.gp104_dmem_word(0x752c));
    let started = (post500 & 0x100) != 0 && post508 == PWR_CONFIG_WORD;
    note(pci, N_PWR_STARTED, u32::from(started));
    // Gen 667: the PMU handler completed and wrote 0x10e524, so treat the
    // start-bit readback as diagnostic only and let VOLT_SET/PWM sampling
    // below reveal whether the PWR block is alive.
    Ok(())
}

fn read_vid(
    io: &mut PmuTransportIo<'_>,
    vid: &gp107_voltage::ThermalVid,
) -> Result<(u32, u32), NvStatus> {
    let period = reg_checked(io, gp107_voltage::VID_PERIOD_REGISTER)?;
    let duty = reg_checked(io, gp107_voltage::VID_DUTY_REGISTER)?;
    vid.readback(period, duty)
}

fn wait_for_vid(
    io: &mut PmuTransportIo<'_>,
    vid: &gp107_voltage::ThermalVid,
    duty: u32,
    uv: u32,
) -> Result<(), NvStatus> {
    let mut clock = crate::clock::LinuxClock;
    let start = clock.monotonic_ns();
    loop {
        if read_vid(io, vid) == Ok((duty, uv)) {
            return Ok(());
        }
        if clock.monotonic_ns().wrapping_sub(start) >= DEADLINE_NS {
            return Err(pmu_fbq::TIMEOUT);
        }
        unsafe { nv_rs_os_busy_us(100) };
    }
}

fn set_logic_voltage(
    io: &mut PmuTransportIo<'_>,
    transport: &mut pmu_fbq::Transport,
    rail: gp107_clock_transition::LogicRail,
    packet: &mut [u8; REQUEST_BYTES],
    validate_note: u32,
    set_note: u32,
) -> Result<(), NvStatus> {
    for (action, note_off) in [(VoltageAction::Validate, validate_note), (VoltageAction::Set, set_note)] {
        rail.voltage_request(action, packet)?;
        match transport.execute(io, packet) {
            Ok(status) if status == NvStatus::OK => note(io.engine.pci, note_off, 0),
            Ok(status) => {
                note(io.engine.pci, note_off, status.0);
                return Err(status);
            }
            Err(status) => {
                note(io.engine.pci, note_off, 0x8000_0000 | status.0);
                return Err(NvStatus(0x8000_0000 | status.0));
            }
        }
    }
    Ok(())
}

/// PRI-paced VID register read with sentinel retries.
fn pwm_read(io: &mut PmuTransportIo<'_>, offset: u32) -> Result<u32, NvStatus> {
    let mut attempt = 0u32;
    loop {
        match reg_checked(io, offset) {
            Ok(value) => return Ok(value),
            Err(_) if attempt < 4 => {
                attempt += 1;
                unsafe { nv_rs_os_busy_us(5) };
            }
            Err(status) => return Err(status),
        }
    }
}

/// Gen 665: program the PTHERM VID PWM channel directly with the reference
/// duty with the trigger bit, poll until the trigger clears). The PMU
/// `VOLT_SET` RPC returns OK without moving `0x20344` on GP104, so this is
/// the reference hardware action that actually moves the regulator.
#[inline(never)]
fn program_vid_pwm_direct(
    io: &mut PmuTransportIo<'_>,
    vid: &gp107_voltage::ThermalVid,
    duty: u32,
) -> Result<(), NvStatus> {
    let pci = io.engine.pci;
    let (period, _, _) = vid.calibration();
    let old_period = match pwm_read(io, gp107_voltage::VID_PERIOD_REGISTER) {
        Ok(value) => value,
        Err(status) => {
            note(pci, N_PWM_RESULT, 0x8000_0000 | status.0);
            return Err(status);
        }
    };
    let old_duty = match pwm_read(io, gp107_voltage::VID_DUTY_REGISTER) {
        Ok(value) => value,
        Err(status) => {
            note(pci, N_PWM_RESULT, 0x8000_0000 | status.0);
            return Err(status);
        }
    };
    let new_period = (old_period & 0xffff_f000) | (period & 0x0fff);
    let new_duty = (old_duty & 0xffff_f000) | (duty & 0x0fff);
    let write_duty = new_duty | gp107_voltage::VID_TRIGGER;
    note(pci, N_PWM_WRITE_PERIOD, new_period);
    note(pci, N_PWM_WRITE_DUTY, write_duty);
    if old_period == new_period && old_duty == new_duty {
        note(pci, N_PWM_POLLS, 0);
        note(pci, N_PWM_FINAL_PERIOD, old_period);
        note(pci, N_PWM_FINAL_DUTY, old_duty);
        note(pci, N_PWM_RESULT, 0x10);
        return vid.readback(old_period, old_duty).map(|_| ());
    }
    if old_period != new_period
        && old_duty != new_duty
        && old_duty & gp107_voltage::VID_TRIGGER != 0
    {
        note(pci, N_PWM_RESULT, 0x10005);
        return Err(NvStatus(0x10005));
    }
    write_reg(io, gp107_voltage::VID_PERIOD_REGISTER, new_period)?;
    write_reg(io, gp107_voltage::VID_DUTY_REGISTER, write_duty)?;
    let mut polls = 0u32;
    let mut final_duty = match pwm_read(io, gp107_voltage::VID_DUTY_REGISTER) {
        Ok(value) => value,
        Err(status) => {
            note(pci, N_PWM_RESULT, 0x8000_0000 | status.0);
            return Err(status);
        }
    };
    while final_duty & gp107_voltage::VID_TRIGGER != 0 {
        if polls >= 10_000 {
            note(pci, N_PWM_POLLS, 0xffff_ffff);
            note(pci, N_PWM_FINAL_DUTY, final_duty);
            note(pci, N_PWM_RESULT, 0x8000_0000 | pmu_fbq::TIMEOUT.0);
            return Err(pmu_fbq::TIMEOUT);
        }
        unsafe { nv_rs_os_busy_us(10) };
        polls += 1;
        final_duty = match pwm_read(io, gp107_voltage::VID_DUTY_REGISTER) {
            Ok(value) => value,
            Err(status) => {
                note(pci, N_PWM_RESULT, 0x8000_0000 | status.0);
                return Err(status);
            }
        };
    }
    note(pci, N_PWM_POLLS, polls);
    let final_period = match pwm_read(io, gp107_voltage::VID_PERIOD_REGISTER) {
        Ok(value) => value,
        Err(status) => {
            note(pci, N_PWM_RESULT, 0x8000_0000 | status.0);
            return Err(status);
        }
    };
    note(pci, N_PWM_FINAL_PERIOD, final_period);
    note(pci, N_PWM_FINAL_DUTY, final_duty);
    match vid.readback(final_period, final_duty) {
        Ok((decoded_duty, decoded_uv)) => {
            note(pci, N_PWM_DECODED_DUTY, decoded_duty);
            note(pci, N_PWM_DECODED_UV, decoded_uv);
            note(pci, N_PWM_RESULT, 0);
            Ok(())
        }
        Err(status) => {
            note(pci, N_PWM_RESULT, 0x8000_0000 | status.0);
            Err(status)
        }
    }
}

fn set_verified_voltage(
    io: &mut PmuTransportIo<'_>,
    transport: &mut pmu_fbq::Transport,
    vid: &gp107_voltage::ThermalVid,
    rail: gp107_clock_transition::LogicRail,
    packet: &mut [u8; REQUEST_BYTES],
    validate_note: u32,
    set_note: u32,
    vid_note: u32,
    get_note: u32,
) -> Result<u32, NvStatus> {
    let pci = io.engine.pci;
    let duty = vid.expected_duty(rail.target_uv)?;
    note(pci, N_PWM_PHASE, if validate_note == N_VOLT_VALIDATE { 1 } else { 2 });
    note(pci, N_PWM_PRE_PERIOD, pwm_read(io, gp107_voltage::VID_PERIOD_REGISTER)?);
    note(pci, N_PWM_PRE_DUTY, pwm_read(io, gp107_voltage::VID_DUTY_REGISTER)?);
    set_logic_voltage(io, transport, rail, packet, validate_note, set_note)?;
    // Sample whether the PMU RPC itself moved PWM (Gen 664 showed it does not).
    unsafe { nv_rs_os_busy_us(20_000) };
    let post_period = pwm_read(io, gp107_voltage::VID_PERIOD_REGISTER)?;
    let post_duty = pwm_read(io, gp107_voltage::VID_DUTY_REGISTER)?;
    note(pci, N_PWM_POST_PERIOD, post_period);
    note(pci, N_PWM_POST_DUTY, post_duty);
    if validate_note == N_VOLT_VALIDATE {
        // Gen 666: record the raise phase before a failure restore can
        // overwrite the shared post/restore notes.
        note(pci, N_SET_PTH_PERIOD, pwr_reg(io, gp107_voltage::VID_PERIOD_REGISTER));
        note(pci, N_SET_PTH_DUTY, pwr_reg(io, gp107_voltage::VID_DUTY_REGISTER));
        note(pci, N_SET_PWR_PERIOD, pwr_reg(io, PWR_VID_PERIOD_REGISTER));
        note(pci, N_SET_PWR_DUTY, pwr_reg(io, PWR_VID_DUTY_REGISTER));
        note(pci, N_SET_PWR_500, pwr_reg(io, 0x10_e500));
        note(pci, N_SET_PWR_508, pwr_reg(io, 0x10_e508));
        note(pci, N_SET_PWR_5FC, pwr_reg(io, 0x10_e5fc));
        note(pci, N_SET_PWR_60C, pwr_reg(io, 0x10_e60c));
        note(pci, N_SET_PWR_100, pwr_reg(io, 0x10_e100));
    }
    note(
        pci,
        N_PWM_SET_UV,
        match read_logic_voltage(io, transport) {
            Ok(uv) => uv,
            Err(status) => 0x8000_0000 | status.0,
        },
    );
    note(pci, N_PWM_CPUCTL, io.engine.rd32_pri(0x10_a100));
    note(pci, N_PWM_IRQSTAT, io.engine.rd32_pri(0x10_a008));
    note(pci, N_PWM_PC, unsafe { io.engine.pmu_debug_reg(21) });
    program_vid_pwm_direct(io, vid, duty)?;
    let uv = match wait_for_vid(io, vid, duty, rail.target_uv)
        .and_then(|()| read_logic_voltage(io, transport))
    {
        Ok(uv) => uv,
        Err(status) => {
            // Put the pre-existing PWM command back even if the PMU path is
            // unavailable; the outer restore also runs its full sequence.
            let _ = program_vid_pwm_direct(io, vid, post_duty & 0xfff);
            return Err(status);
        }
    };
    note(pci, vid_note, duty);
    note(pci, get_note, uv);
    if uv != rail.target_uv {
        // Gen 665 diagnostic: hardware PWM readback already matched the
        // requested voltage, so continue to the FLL request and record
        // the PMU's cached rail value for root cause.
        note(pci, N_PWM_UV_MISMATCH, uv);
    }
    Ok(duty)
}

#[inline(never)]
fn read_fll_requests(
    io: &mut PmuTransportIo<'_>,
    fll: &[u8],
) -> Result<gp107_clock_transition::FllClocks, NvStatus> {
    let read_with_scale = |io: &mut PmuTransportIo<'_>, scale: gp107_clock_fll::FllScale, base: u32| {
        let control = reg_checked(io, base)?;
        let request = reg_checked(io, base + 0x58)?;
        let coefficient = ((request >> 4) & 0x1ff) as u16;
        if control & 1 != 1 || coefficient == 0 || !matches!((request >> 2) & 3, 1 | 3) {
            return Err(INVALID_STATE);
        }
        scale.coefficient_mhz(coefficient).checked_mul(1000).ok_or(INVALID_STATE)
    };
    let boot0 = reg_checked(io, 0)?;
    let gp104 = gp107_clock_fll::gpc_fll_count(boot0) == 4;
    let mut gpc_khz = None;
    let mut gpc_read = 0usize;
    for &(domain, id, base) in &FLL_CONTROLLERS[..6] {
        let scale = match gp107_clock_fll::frequency_scale(fll, domain, Some(id)) {
            Ok(scale) => scale,
            Err(_) if gp104 => continue,
            Err(error) => return Err(error),
        };
        let khz = read_with_scale(io, scale, base)?;
        if gpc_khz.is_some_and(|prev| prev != khz) {
            return Err(INVALID_STATE);
        }
        gpc_khz = Some(khz);
        gpc_read += 1;
    }
    if gp104 && !gp107_clock_fll::gpc_readback_complete(boot0, gpc_read) {
        return Err(INVALID_STATE);
    }
    let gpc_khz = gpc_khz.ok_or(INVALID_STATE)?;
    let xbar_scale = gp107_clock_fll::frequency_scale(fll, gp107_clock_transition::XBAR2CLK, Some(2))?;
    let xbar_khz = read_with_scale(io, xbar_scale, FLL_CONTROLLERS[6].2)?;
    let sys_scale = gp107_clock_fll::frequency_scale(fll, gp107_clock_transition::SYS2CLK, Some(0))?;
    Ok(gp107_clock_transition::FllClocks {
        gpc_khz,
        xbar_khz,
        sys_khz: read_with_scale(io, sys_scale, FLL_CONTROLLERS[7].2)?,
    })
}

fn verify_fll(
    io: &mut PmuTransportIo<'_>,
    fll: &[u8],
    expected: gp107_clock_transition::FllClocks,
) -> Result<gp107_clock_transition::FllClocks, NvStatus> {
    let mut clock = crate::clock::LinuxClock;
    let start = clock.monotonic_ns();
    loop {
        let observed = read_fll_requests(io, fll);
        if let Ok(clocks) = observed {
            if clocks == expected {
                return Ok(clocks);
            }
        }
        if clock.monotonic_ns().wrapping_sub(start) >= DEADLINE_NS {
            return Err(pmu_fbq::TIMEOUT);
        }
        unsafe { nv_rs_os_busy_us(100) };
    }
}

fn request_fll(
    io: &mut PmuTransportIo<'_>,
    transport: &mut pmu_fbq::Transport,
    point: OperatingPoint,
    ascending: bool,
    packet: &mut [u8; REQUEST_BYTES],
    note_off: u32,
) -> Result<(), NvStatus> {
    point.clocks.clock_request(point.rail, ascending, packet)?;
    match transport.execute(io, packet) {
        Ok(status) if status == NvStatus::OK => {
            note(io.engine.pci, note_off, 0);
            Ok(())
        }
        Ok(status) => {
            note(io.engine.pci, note_off, status.0);
            Err(status)
        }
        Err(status) => {
            note(io.engine.pci, note_off, 0x8000_0000 | status.0);
            Err(NvStatus(0x8000_0000 | status.0))
        }
    }
}

fn read_mclk_counter_khz(io: &mut PmuTransportIo<'_>) -> Result<u32, NvStatus> {
    const CFG: u32 = 0x0013_2128;
    const CNT: u32 = 0x0013_212c;
    let save = reg(io, CFG)?;
    let raw: Result<u32, NvStatus> = (|| {
        write_reg(io, CFG, 0x0100_0000)?;
        let _ = reg(io, CFG)?;
        for _ in 0..50 {
            unsafe { nv_rs_os_busy_us(20) };
            if reg(io, CNT)? == 0 {
                break;
            }
        }
        write_reg(io, CFG, 0x3011_6978)?;
        let _ = reg(io, CFG)?;
        unsafe { nv_rs_os_busy_us(1200) };
        reg(io, CNT)
    })();
    let _ = write_reg(io, CFG, 0x0100_0000);
    let _ = reg(io, CFG);
    let _ = write_reg(io, CFG, save);
    let _ = reg(io, CFG);
    Ok(raw?.saturating_mul(4))
}

#[inline(never)]
fn mclk_snapshot(
    io: &mut PmuTransportIo<'_>,
    tag: u32,
    note_off: u32,
) -> Option<(u32, u32, u32)> {
    note(io.engine.pci, note_off, tag);
    let cnt = match read_mclk_counter_khz(io) {
        Ok(cnt) => cnt,
        Err(status) => {
            note(io.engine.pci, note_off + 1, 0x8000_0000 | status.0);
            return None;
        }
    };
    let r24 = match reg_checked(io, 0x0013_2024) {
        Ok(value) => value,
        Err(status) => {
            note(io.engine.pci, note_off + 1, 0x8000_0000 | status.0);
            return None;
        }
    };
    let r00 = match reg_checked(io, 0x0013_2000) {
        Ok(value) => value,
        Err(status) => {
            note(io.engine.pci, note_off + 1, 0x8000_0000 | status.0);
            return None;
        }
    };
    let mut train_pack = 0u32;
    for fbp in 0..gp104_mclk::FBP_COUNT {
        let st = reg(io, 0x0090_0974 + (fbp as u32) * gp104_mclk::FBP_STRIDE).unwrap_or(0xffff_ffff);
        train_pack |= (st & 0xf) << (fbp * 4);
    }
    note(io.engine.pci, note_off + 1, cnt);
    note(io.engine.pci, note_off + 2, r24);
    note(io.engine.pci, note_off + 3, r00);
    note(io.engine.pci, note_off + 4, train_pack);
    Some((r00, r24, cnt))
}

#[inline(never)]
fn run_seq_words(
    io: &mut PmuTransportIo<'_>,
    transport: &mut pmu_fbq::Transport,
    seq_buf: &mut ClockImage,
    script: &[u32],
    id: u32,
    drampll_coeff: u32,
) -> Result<(), NvStatus> {
    use pmu_fbq::Io as _;
    if transport.has_failed() {
        note(io.engine.pci, N_SEQ_RPC, 0xdead_0001);
        return Err(INVALID_STATE);
    }
    let byte_len = script.len() * 4;
    if byte_len == 0 || byte_len > gp10x_mclk_p0::SEQ_MAX_BYTES {
        return Err(INVALID_STATE);
    }
    {
        let bytes = seq_buf.bytes_mut();
        for (index, &raw_word) in script.iter().enumerate() {
            // Per-GPU opt-in: only the P0 DRAMPLL coefficient pair is changed.
            let word = if index > 0
                && script[index - 1] == 0x0013_2004
                && raw_word == 0x0001_0d01
            {
                drampll_coeff
            } else {
                raw_word
            };
            let at = index * 4;
            for (dst, src) in bytes[at..at + 4].iter_mut().zip(word.to_le_bytes()) {
                *dst = core::hint::black_box(src);
            }
        }
    }
    io.surface_write(gp10x_mclk_p0::SEQ_SURFACE_OFFSET, &seq_buf.bytes()[..byte_len])?;
    let mut rpc = gp10x_mclk_p0::build_seq_rpc(byte_len as u32);
    let result = transport.execute_on(io, pmu_fbq::Queue::High, &mut rpc);
    let status = match result {
        Ok(status) => status,
        Err(status) => NvStatus(0x8000_0000 | status.0),
    };
    note(io.engine.pci, N_SEQ_RPC, ((id & 0xff) << 24) | status.0);
    if status != NvStatus::OK {
        return Err(status);
    }
    Ok(())
}

#[inline(never)]
fn run_gp104_steps(
    io: &mut PmuTransportIo<'_>,
    transport: &mut pmu_fbq::Transport,
    seq_buf: &mut ClockImage,
    steps: &[gp104_mclk::Step],
    drampll_coeff: u32,
) -> Result<(), NvStatus> {
    use gp104_mclk::Step;
    for (index, step) in steps.iter().enumerate() {
        note(io.engine.pci, N_MCLK_STEP, index as u32);
        match *step {
            Step::Fbpa050(high) => {
                for fbp in 0..gp104_mclk::FBP_COUNT {
                    let reg_addr = gp104_mclk::FBPA_050_BASE + (fbp as u32) * gp104_mclk::FBP_STRIDE;
                    let cur = reg(io, reg_addr)?;
                    write_reg(io, reg_addr, gp104_mclk::fbpa_050_rmw(cur, high))?;
                }
            }
            Step::Pairs(pairs) => {
                for &(reg_addr, value) in pairs {
                    write_reg(io, reg_addr, value)?;
                }
            }
            Step::Write(reg_addr, value) => write_reg(io, reg_addr, value)?,
            Step::Seq(script, id) => run_seq_words(io, transport, seq_buf, script, id, drampll_coeff)?,
            Step::WriteIf(reg_addr, expect, value) => {
                let cur = reg(io, reg_addr)?;
                if cur == expect {
                    write_reg(io, reg_addr, value)?;
                } else {
                    note(io.engine.pci, N_WRITEIF_MISS, ((index as u32) << 16) | (cur & 0xffff));
                }
            }
            Step::TrainingPatterns => {
                for (idx, &(sel, data)) in gp104_mclk::PATTERN_A.iter().enumerate() {
                    let base = (idx as u32) << 8;
                    for &(reg_addr, value) in &[
                        (0x009a_0968u32, base),
                        (0x009a_0920, sel),
                        (0x009a_0918, data),
                        (0x009a_0920, sel | 0x100),
                        (0x009a_0918, data),
                        (0x009a_096c, base),
                        (0x009a_0924, sel),
                        (0x009a_091c, data),
                        (0x009a_0924, sel | 0x100),
                        (0x009a_091c, data),
                    ] {
                        write_reg(io, reg_addr, value)?;
                    }
                }
                for (reg_idx, reg_data) in [(0x009a_0968u32, 0x009a_0900u32), (0x009a_096c, 0x009a_0904)] {
                    for (index, &data) in gp104_mclk::PATTERN_B.iter().enumerate() {
                        write_reg(io, reg_idx, index as u32)?;
                        write_reg(io, reg_data, data)?;
                    }
                }
            }
            Step::CheckTraining => {
                for fbp in 0..gp104_mclk::FBP_COUNT {
                    let st = reg(io, 0x0090_0974 + (fbp as u32) * gp104_mclk::FBP_STRIDE)?;
                    if !gp104_mclk::training_status_ok(st) {
                        note(
                            io.engine.pci,
                            N_TRAINING_FAIL,
                            ((index as u32) << 16) | ((fbp as u32) << 8) | (st & 0xff),
                        );
                        return Err(INVALID_STATE);
                    }
                }
            }
        }
    }
    note(io.engine.pci, N_MCLK_STEP, 0xffff);
    Ok(())
}

#[inline(never)]
fn raise_mclk_p0(
    io: &mut PmuTransportIo<'_>,
    transport: &mut pmu_fbq::Transport,
    seq_buf: &mut ClockImage,
) -> Result<Option<u32>, NvStatus> {
    let probe = gp104_mclk::ScopeProbe {
        boot0: reg(io, 0x0000_0000)?,
        pci_id: reg(io, gp10x_mclk_p0::PCI_CONFIG_MIRROR)?,
        strap: reg(io, 0x0010_1000)?,
        fbp_count: reg(io, 0x0002_2438)?,
        fuse_subp0: reg(io, 0x0002_1c00)?,
    };
    let scope = gp104_mclk::gp104_gddr5_scope(&probe);
    note(
        io.engine.pci,
        N_SCOPE,
        u32::from(scope) | ((probe.fbp_count & 0xff) << 8) | (probe.pci_id & 0xffff_0000),
    );
    if !scope {
        return Ok(None);
    }
    let Some((r00, r24, cnt)) = mclk_snapshot(io, 0x0400, N_PRE_SNAP) else {
        return Ok(None);
    };
    let cold = gp104_mclk::cold_entry_state_ok(r00, r24, cnt);
    let warm = gp104_mclk::p8_entry_state_ok(r00, r24, cnt);
    let prewrite = cold && gp104_mclk::cold_prewrite_state_ok(|offset| reg(io, offset).ok());
    note(io.engine.pci, N_ENTRY, u32::from(prewrite) | (u32::from(cold) << 1) | (u32::from(warm) << 2));
    let bus = (io.engine.gpu_id >> 8) & 0xff;
    let n2_14 = bus < 32
        && (unsafe { nv_rs_gp104_mclk_n2_14_mask() } & (1u32 << bus)) != 0;
    let drampll_coeff = if n2_14 { 0x0001_0e01 } else { 0x0001_0d01 };
    note(io.engine.pci, N_MCLK_COEFF, drampll_coeff);
    let steps: &[gp104_mclk::Step] = if prewrite {
        &gp104_mclk::UP_COLD_P8_TO_P0
    } else if warm {
        &gp104_mclk::UP_P8_TO_P0
    } else {
        note(io.engine.pci, N_WRITEIF_MISS, 0x00c0_ffee);
        return Ok(None);
    };
    if let Err(status) = run_gp104_steps(io, transport, seq_buf, steps, drampll_coeff) {
        let _ = mclk_snapshot(io, 0x0402, N_POST_SNAP);
        return Err(status);
    }
    // The post-training snapshot carries the actual P0 MCLK (~3713 MHz).
    // Re-reading the PMU counter after the sequence returns an idle/gated
    // sample (~2.2-2.5 GHz), so seed telemetry from this snapshot instead.
    let post_mclk_khz = mclk_snapshot(io, 0x0402, N_POST_SNAP)
        .map(|(_, _, cnt)| cnt)
        .unwrap_or(0);
    Ok(Some(post_mclk_khz))
}

#[inline(never)]
fn phase(
    io: &mut PmuTransportIo<'_>,
    transport: &mut pmu_fbq::Transport,
) -> Result<bool, NvStatus> {
    let pci = io.engine.pci;
    note(pci, N_STAGE, 10);
    let rom = read_rom_image(io)?;
    let fuses = gp107_clock_vin::Fuses {
        revision: reg(io, 0x2164c)?,
        gpc0: reg(io, 0x21650)?,
        gpc1: reg(io, 0x21654)?,
        gpc2: reg(io, 0x21658)?,
        gpc3: reg(io, 0x2165c)?,
        gpc4: reg(io, 0x21660)?,
        gpc5: reg(io, 0x21664)?,
        shared: reg(io, 0x21668)?,
        sram: reg(io, 0x2166c)?,
    };
    let mut voltage = ClockImage::allocate(gp107_voltage::GROUP_BYTES)?;
    match gp107_voltage::serialize_groups(rom.bytes(), voltage.bytes_mut()) {
        Ok(()) => note(pci, N_VOLT_SER, 0),
        Err(status) => {
            note(pci, N_VOLT_SER, status.0);
            return Err(status);
        }
    }
    note(pci, N_STAGE, 20);
    let groups = match build_clock_groups(rom.bytes(), &fuses) {
        Ok(groups) => {
            note(pci, N_CLOCK_SER, 0);
            groups
        }
        Err(status) => {
            note(pci, N_CLOCK_SER, status.0);
            return Err(status);
        }
    };
    note(pci, N_STAGE, 30);
    let _ = load_tables(io, transport, voltage.bytes(), groups.bytes())?;
    note(pci, N_STAGE, 40);
    note(pci, N_STAGE, 41);
    if let Err(status) = load_pwr_firmware(io, transport) {
        note(pci, N_LAST_ERROR, 0xbad4_0000 | status.0);
        return Err(status);
    }
    note(pci, N_STAGE, 42);

    let fll = clock_group(groups.bytes(), 4)?;
    let points = clock_group(groups.bytes(), 5)?;
    let mut status_buf = ClockImage::allocate(gp107_clock_points::STATUS_BYTES)?;
    gp107_clock_points::serialize_status(points, status_buf.bytes_mut())?;
    set_vfe_active(io, transport, true)?;
    read_clock_curve(io, transport, &mut status_buf)?;
    note(pci, N_STAGE, 50);
    let peak = gp107_clock_transition::boost_operating_point(rom.bytes(), fll, status_buf.bytes())?;
    note(pci, N_PEAK_GPC, peak.clocks.gpc_khz);
    note(pci, N_PEAK_XBAR, peak.clocks.xbar_khz);
    note(pci, N_PEAK_SYS, peak.clocks.sys_khz);
    note(pci, N_PEAK_TARGET_UV, peak.rail.target_uv);
    note(pci, N_PEAK_MIN_UV, peak.rail.minimum_uv);

    let vid = gp107_voltage::ThermalVid::from_groups(voltage.bytes())?;
    vid.expected_duty(peak.rail.target_uv)?;
    let (duty, initial_uv) = read_vid(io, &vid)?;
    let logic_uv = read_logic_voltage(io, transport)?;
    let initial = read_fll_requests(io, fll)?;
    note(pci, N_BASE_DUTY, duty);
    note(pci, N_BASE_VID_UV, initial_uv);
    note(pci, N_BASE_LOGIC_UV, logic_uv);
    note(pci, N_BASE_GPC, initial.gpc_khz);
    note(pci, N_BASE_XBAR, initial.xbar_khz);
    note(pci, N_BASE_SYS, initial.sys_khz);
    if initial_uv != logic_uv
        || initial_uv >= peak.rail.target_uv
        || initial.gpc_khz >= peak.clocks.gpc_khz
        || initial.xbar_khz > peak.clocks.xbar_khz
        || initial.sys_khz > peak.clocks.sys_khz
        || vid.expected_duty(initial_uv)? != duty
    {
        note(pci, N_LAST_ERROR, 0xbad0_0001);
        return Err(INVALID_STATE);
    }
    let baseline = OperatingPoint {
        clocks: initial,
        rail: gp107_clock_transition::LogicRail {
            target_uv: initial_uv,
            minimum_uv: initial_uv,
        },
    };
    let mut packet_buf = ClockImage::allocate(REQUEST_BYTES)?;
    let packet: &mut [u8; REQUEST_BYTES] =
        packet_buf.bytes_mut().try_into().map_err(|_| INVALID_STATE)?;
    let mut seq_buf = ClockImage::allocate(gp10x_mclk_p0::SEQ_MAX_BYTES)?;

    note(pci, N_STAGE, 60);
    if let Err(status) = set_verified_voltage(
        io, transport, &vid, peak.rail, packet,
        N_VOLT_VALIDATE, N_VOLT_SET, N_RAISE_DUTY, N_RAISE_GET_UV,
    ) {
        note(pci, N_LAST_ERROR, 0xbad1_0000 | status.0);
        // A failure after the Set RPC may have moved the rail; put the boot
        // point back before returning (clocks are still at baseline here).
        match set_verified_voltage(
            io, transport, &vid, baseline.rail, packet,
            N_RESTORE_VOLT_VALIDATE, N_RESTORE_VOLT_SET,
            N_RESTORE_VID, N_RESTORE_GET_UV,
        ) {
            Ok(_) => note(pci, N_RESTORE_TOTAL, 0),
            Err(error) => note(pci, N_RESTORE_TOTAL, 0x3000_0000 | error.0),
        }
        return Err(status);
    }
    note(pci, N_STAGE, 70);
    let fll_result = request_fll(io, transport, peak, true, packet, N_FLL_REQUEST)
        .and_then(|()| verify_fll(io, fll, peak.clocks));
    match fll_result {
        Ok(clocks) => {
            note(pci, N_FLL_VERIFY, 0);
            note(pci, N_RAISE_GPC, clocks.gpc_khz);
            note(pci, N_RAISE_XBAR, clocks.xbar_khz);
            note(pci, N_RAISE_SYS, clocks.sys_khz);
            note(
                pci,
                N_POST_FLL_PTH_P,
                pwm_read(io, gp107_voltage::VID_PERIOD_REGISTER).unwrap_or(0xffff_ffff),
            );
            note(
                pci,
                N_POST_FLL_PTH_D,
                pwm_read(io, gp107_voltage::VID_DUTY_REGISTER).unwrap_or(0xffff_ffff),
            );
            note(pci, N_POST_FLL_PWR_P, pwr_reg(io, PWR_VID_PERIOD_REGISTER));
            note(pci, N_POST_FLL_PWR_D, pwr_reg(io, PWR_VID_DUTY_REGISTER));
            note(
                pci,
                N_POST_FLL_UV,
                match read_logic_voltage(io, transport) {
                    Ok(uv) => uv,
                    Err(status) => 0x8000_0000 | status.0,
                },
            );
        }
        Err(status) => {
            note(pci, N_FLL_VERIFY, status.0);
            note(pci, N_LAST_ERROR, 0xbad2_0000 | status.0);
            let mut restore = NvStatus::OK;
            if let Err(error) = request_fll(io, transport, baseline, false, packet, N_RESTORE_FLL_REQ) {
                restore = error;
            } else if let Err(error) = verify_fll(io, fll, baseline.clocks) {
                note(pci, N_RESTORE_FLL_VERIFY, error.0);
                restore = error;
            }
            if restore != NvStatus::OK {
                note(pci, N_RESTORE_TOTAL, 0x1000_0000 | restore.0);
            } else {
                match set_verified_voltage(
                    io, transport, &vid, baseline.rail, packet,
                    N_RESTORE_VOLT_VALIDATE, N_RESTORE_VOLT_SET,
                    N_RESTORE_VID, N_RESTORE_GET_UV,
                ) {
                    Ok(_) => note(pci, N_RESTORE_TOTAL, 0),
                    Err(error) => note(pci, N_RESTORE_TOTAL, 0x2000_0000 | error.0),
                }
            }
            return Err(status);
        }
    }

    note(pci, N_STAGE, 80);
    match raise_mclk_p0(io, transport, &mut seq_buf) {
        Ok(Some(mclk_khz)) => {
            note(pci, N_STAGE, 90);
            note(pci, N_RESULT, 2);
            #[cfg(not(nv_rs_edu_guest))]
            {
                let pci = io.engine.pci;
                unsafe {
                    crate::rmapi_node::update_live_telemetry(
                        pci,
                        mclk_khz,
                        None,
                        None,
                        Some(peak.rail.target_uv),
                    );
                }
            }
            pmgr_power_probe(io, transport, rom.bytes());
            Ok(true)
        }
        Ok(None) => {
            note(pci, N_STAGE, 90);
            note(pci, N_RESULT, 1);
            Ok(false)
        }
        Err(status) => {
            // MCLK was touched; fail closed and leave the raised rail and core.
            note(pci, N_LAST_ERROR, 0xbad3_0000 | status.0);
            note(pci, N_RESULT, 0x8000_0003);
            Err(status)
        }
    }
}

/// Gen 677 diagnostic: upload the five VBIOS-derived PMGR board-object
/// groups (I2C devices, power equations, sensors, devices, policies) and
/// issue one PWR_DEVICE copy-out. Logs every step through notes and never
/// fails clock bring-up. This follows the reference protocol ported
/// in `gv100_pmu_tables`; the already-loaded VFE groups (classes 0x19/0x1a)
/// are not re-sent with the GV100 serializers.
#[inline(never)]
fn pmgr_power_probe(
    io: &mut PmuTransportIo<'_>,
    transport: &mut pmu_fbq::Transport,
    rom: &[u8],
) {
    use nv_rs_core::gpu::{gv100_pmu_tables, rom_bit};
    use pmu_fbq::Io as _;
    let pci = io.engine.pci;
    if transport.has_failed() {
        note(pci, N_PMGR_VBIOS_ERR, 0xdead_0001);
        return;
    }
    let bit = match rom_bit::locate(rom, 0) {
        Ok(found) if found.status == NvStatus::OK => found.offset,
        Ok(found) => {
            note(pci, N_PMGR_VBIOS_ERR, 0x100 | (found.status.0 & 0xff));
            return;
        }
        Err(_) => {
            note(pci, N_PMGR_VBIOS_ERR, 0x2ff);
            return;
        }
    };
    let Some(vb) = gv100_pmu_tables::Vbios::new(rom, bit, u32::MAX, 0) else {
        note(pci, N_PMGR_VBIOS_ERR, 0x300);
        return;
    };
    let Some((mask, count)) = gv100_pmu_tables::pwr_device_status_shape(&vb) else {
        note(pci, N_PMGR_VBIOS_ERR, 0x400);
        return;
    };
    note(pci, N_PMGR_SHAPE_MASK, mask);
    note(pci, N_PMGR_SHAPE_COUNT, u32::from(count));
    let (chan_mask, chan_idx) = match gv100_pmu_tables::pwr_monitor_channel_mask(&vb) {
        Some(found) => found,
        None => {
            note(pci, N_PMGR_CH_MASK, 0xdead_0000);
            note(pci, N_PMGR_CH_IDX, 0xff);
            (0, 0xff)
        }
    };
    note(pci, N_PMGR_CH_MASK, chan_mask);
    note(pci, N_PMGR_CH_IDX, u32::from(chan_idx));
    const CMDS: [usize; 5] = [4, 5, 6, 7, 8];
    for &cmd in &CMDS {
        if gv100_pmu_tables::emit(&vb, cmd, &mut |_, _| {}).is_none() {
            note(pci, N_PMGR_BUILD_ERR, cmd as u32 + 1);
            return;
        }
    }
    let mut scratch = match ClockImage::allocate(0x7e20) {
        Ok(image) => image,
        Err(status) => {
            note(pci, N_PMGR_SCRATCH_ERR, status.0);
            return;
        }
    };
    for &cmd in &CMDS {
        let g = gv100_pmu_tables::GROUPS[cmd];
        let region = g.region as usize;
        let built = {
            let buf = scratch.bytes_mut();
            if region > buf.len() {
                None
            } else {
                for b in buf[..region].iter_mut() {
                    *b = core::hint::black_box(0);
                }
                gv100_pmu_tables::emit(&vb, cmd, &mut |off, byte| {
                    let idx = off as usize;
                    if idx < region {
                        buf[idx] = core::hint::black_box(byte);
                    }
                })
            }
        };
        if built.is_none() {
            note(pci, N_PMGR_BUILD_ERR, cmd as u32 + 1);
            return;
        }
        if let Err(status) = io.surface_write(g.surface, &scratch.bytes()[..region]) {
            note(pci, N_PMGR_GROUP + (cmd as u32 - 4), 0x8000_0000 | status.0);
            return;
        }
        let len = match gv100_pmu_tables::request_len(cmd) {
            Some(len) if len <= scratch.bytes().len() => len,
            _ => {
                note(pci, N_PMGR_GROUP + (cmd as u32 - 4), 0x8000_ffff);
                return;
            }
        };
        {
            let req = scratch.bytes_mut();
            for i in 0..len {
                req[i] = core::hint::black_box(gv100_pmu_tables::request_byte(cmd, i));
            }
        }
        let status = match transport.execute_with_scratch(
            io,
            pmu_fbq::Queue::Low,
            &mut scratch.bytes_mut()[..len],
            0,
        ) {
            Ok(status) => status.0,
            Err(status) => 0x8000_0000 | status.0,
        };
        note(pci, N_PMGR_GROUP + (cmd as u32 - 4), status);
        // A firmware status (low bit 31 clear) leaves the transport usable and
        // tells us about this group; keep probing the rest so one boot logs all
        // group statuses. Transport failures abort.
        if status & 0x8000_0000 != 0 {
            return;
        }
    }
    // PWR_DEVICE status copy-out (class 0x28, bCopyOut = 1).
    let copy = gv100_pmu_tables::COPY_OUT;
    let copy_len = copy.region as usize;
    {
        let buf = scratch.bytes_mut();
        if copy_len > buf.len() {
            note(pci, N_PMGR_COPY_ST, 0x8000_0001);
            return;
        }
        for i in 0..copy_len {
            buf[i] = core::hint::black_box(gv100_pmu_tables::copy_out_byte(mask, count, i));
        }
    }
    if let Err(status) = io.surface_write(copy.surface, &scratch.bytes()[..copy_len]) {
        note(pci, N_PMGR_COPY_ST, 0x8000_0000 | status.0);
        return;
    }
    let cmd = gv100_pmu_tables::COPY_OUT_CMD;
    let len = match gv100_pmu_tables::request_len(cmd) {
        Some(len) if len <= scratch.bytes().len() => len,
        _ => {
            note(pci, N_PMGR_COPY_ST, 0x8000_ffff);
            return;
        }
    };
    {
        let req = scratch.bytes_mut();
        for i in 0..len {
            req[i] = core::hint::black_box(gv100_pmu_tables::request_byte(cmd, i));
        }
    }
    let status = match transport.execute_with_scratch(
        io,
        pmu_fbq::Queue::Low,
        &mut scratch.bytes_mut()[..len],
        0,
    ) {
        Ok(status) => status.0,
        Err(status) => 0x8000_0000 | status.0,
    };
    note(pci, N_PMGR_COPY_ST, status);
    note(pci, N_PMGR_CPUCTL, io.engine.rd32_pri(0x10_a100));
    if status != 0 {
        return;
    }
    io.engine.pmgr_chan_mask = chan_mask;
    if let Some((mw, slot, raw)) = pmgr_copyout_power(io, mask, chan_mask, true) {
        note(pci, N_PMGR_REC, mw);
        note(pci, N_PMGR_REC + 1, slot);
        note(pci, N_PMGR_REC + 2, raw);
        io.engine.pmgr_power_mask = mask;
        io.engine.pmgr_power_count = count;
        io.engine.pmgr_power_ready = true;
    }
}

/// One-shot GPU0 clock bring-up. Caller holds the live engine during first open.
#[inline(never)]
pub(super) unsafe fn bringup_gpu0(engine: &mut LiveEngine) {
    let pci = engine.pci;
    note(pci, N_START, 1);
    note(pci, N_GPU_ID, engine.gpu_id);
    if engine.pmu_surface == 0 || engine.pmu_transport.is_null() {
        note(pci, N_RESULT, 0x8000_0001);
        return;
    }
    let transport = unsafe { &mut *engine.pmu_transport };
    if !transport.is_ready() || transport.has_failed() {
        note(pci, N_RESULT, 0x8000_0002);
        return;
    }
    transport.interrupt_entry = Some(pmu_irq_service::Gate::running(pmu_irq_service::STATE_INIT_DONE));
    let surface = engine.pmu_surface;
    let mut io = PmuTransportIo {
        engine,
        surface,
        head_base: 0x10_a4a0,
        ring_base: 0x8200,
        element: 0x800,
        suppress_head: false,
        captured_head: 0,
    };
    let cpuctl = io.engine.rd32_pri(0x10_a100);
    let irqstat = io.engine.rd32_pri(0x10_a008);
    let msgq = io.engine.rd32_pri(0x10_a4c8) | (io.engine.rd32_pri(0x10_a4cc) << 16);
    let irqmask = io.engine.rd32_pri(0x10_a018);
    note(pci, N_CPUCTL, cpuctl);
    note(pci, N_IRQSTAT, irqstat);
    note(pci, N_MSGQ, msgq);
    note(pci, N_IRQMASK, irqmask);
    let result = phase(&mut io, transport);
    match result {
        Ok(_mclk) => {
            note(io.engine.pci, N_STAGE, 100);
            let pci = io.engine.pci;
            let cpuctl = io.engine.rd32_pri(0x10_a100);
            let irqstat = io.engine.rd32_pri(0x10_a008);
            let msgq = io.engine.rd32_pri(0x10_a4c8) | (io.engine.rd32_pri(0x10_a4cc) << 16);
            note(pci, N_CPUCTL, cpuctl);
            note(pci, N_IRQSTAT, irqstat);
            note(pci, N_MSGQ, msgq);
        }
        Err(status) => {
            let _ = fail_note(&mut io, 99, status);
        }
    }
}
