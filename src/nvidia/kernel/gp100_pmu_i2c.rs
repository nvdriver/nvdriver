//! GP100 (Tesla P100) board power over NVIDIA's LS PMU `RM_PMU_UNIT_I2C` (`0x01`, `RX_QUEUE`)
//! FBQ RPC, driven from the 580 PMU RTOS session (`gp100_pmu.rs`, `Rtos::i2c_power`).
//!
//! PR #2034's GP104 session (`gp104_pmu_i2c.rs`) cannot run on GP100: it boots a GP106 SEC2/ACR
//! from `gp104-runtime.fw` and a GP104 PMU loader; GP100 has no SEC2 and its PMU RTOS lives in
//! `gp100.fw` (`gp100_pmu.rs`). Here the RPC runs over the GP100 PMU RTOS's own Pascal FBQ
//! transport and surface (`Transport::execute_with_scratch` + `surface_read` at
//! `pmu_i2c::SURFACE_I2C_OFFSET = 0x1_b8f0`), once the card's built-in clock plan holds. The P100
//! VBIOS topology (`gp100_power_sensor::parse_layout_from_prom`) names the port, the two INA3221
//! addresses, the two board inputs and the 400 mA offset; `pmu_i2c::p100_read_board_power` reads
//! the IDs and four registers and computes NVIDIA channel 0.
//!
//! Opt-in (`gp100_pmu_i2c=1`, default 0): confirmed on our Tesla P100-PCIE-16GB (VBIOS
//! 86.00.41.00.06) - the GP100 580 PMU RTOS implements unit 0x01 (idle board power 55.6-57.0 W,
//! load 101-158 W, hwmon matches). A timeout, firmware bus error or failed transport stops
//! polling at once (`P100PowerPoller`), so an unsupported unit never keeps slow requests in the
//! once-a-second wake; the plan itself is not touched. Nothing here writes to the GPU bus: the
//! only I2C operations are read-register RX requests.

use core::ffi::c_void;
use nv_rs_core::gpu::gp100_power_sensor::{self, Layout};
use nv_rs_core::gpu::pmu_fbq;
use nv_rs_core::gpu::pmu_i2c::{i2c_error_code, P100Poll, P100PowerPoller};

unsafe extern "C" {
    fn nv_rs_pci_read32(pci: *mut c_void, offset: u64, value: *mut u32) -> i32;
    fn nv_rs_pci_ids(pci: *mut c_void) -> u32;
    fn nv_rs_bringup_note(pci: *mut c_void, code: u32, value: u32);
    fn nv_rs_gp100_pmu_i2c() -> u32;
    fn nv_rs_gp100_pmu_i2c_log(pci: *mut c_void, kind: u32, a: u32, b: u32, c: u32);
    fn nv_rs_rom_buffer_alloc(bytes: usize) -> *mut c_void;
    fn nv_rs_rom_buffer_free(pointer: *mut c_void);
}

const NOTE_GP100_PMU_I2C: u32 = 0x5049_1001;
const NOTE_GP100_PMU_I2C_DETAIL: u32 = 0x5049_1002;
const PMU_I2C_SPEED_KHZ: u16 = 100;
const P100_PCIE_IDS: u32 = 0x10de_15f8;

/// Reads the P100 Power Sensors v2.0 / topology tables through the BAR0 PROM window
/// (`0x30_0000 + (offset & !3)`), the same reader `gp100_power::prepare` uses. Reads only.
pub(crate) fn vbios_layout(pci: *mut c_void) -> Result<Layout, gp100_power_sensor::Refusal> {
    let mut read32 = |offset: u32| -> Option<u32> {
        let mut value = 0u32;
        let rc = unsafe { nv_rs_pci_read32(pci, 0x30_0000 + u64::from(offset & !3), &mut value) };
        (rc == 0).then_some(value)
    };
    gp100_power_sensor::parse_layout_from_prom(&mut read32)
}

fn layout_words(layout: &Layout) -> (u32, u32) {
    let [s0, s1] = layout.sensors;
    let sensors = u32::from(s0.addr) << 8 | u32::from(s1.addr);
    let board = u32::from(layout.board[0].input) << 8 | u32::from(layout.board[1].input);
    let detail = u32::from(layout.board_offset_ma) << 16 | board;
    (sensors, detail)
}

fn note_layout(pci: *mut c_void, layout: &Layout) {
    let (sensors, detail) = layout_words(layout);
    unsafe {
        nv_rs_bringup_note(
            pci,
            NOTE_GP100_PMU_I2C,
            u32::from(layout.port) << 16 | sensors,
        );
        nv_rs_bringup_note(pci, NOTE_GP100_PMU_I2C_DETAIL, detail);
        nv_rs_gp100_pmu_i2c_log(pci, 2, u32::from(layout.port), sensors, detail);
    }
}

fn note_refusal(pci: *mut c_void, refusal: gp100_power_sensor::Refusal) {
    unsafe {
        nv_rs_bringup_note(pci, NOTE_GP100_PMU_I2C, 0x8000_0000 | refusal.code());
        nv_rs_gp100_pmu_i2c_log(pci, 1, refusal.code(), 0, 0);
    }
}

/// Preflight at GP100 runtime start: parse the P100 INA3221 configuration from the VBIOS and
/// log it with the explicit refusal (no session is started here, nothing is written to the GPU).
/// Safe to call on every GP100 runtime start: VBIOS PROM reads only.
#[inline(never)]
pub(crate) fn report_preflight(pci: *mut c_void) {
    match vbios_layout(pci) {
        Ok(layout) => note_layout(pci, &layout),
        Err(refusal) => note_refusal(pci, refusal),
    }
}

/// A real P100 board power session over the active GP100 PMU FBQ transport. Created by
/// `RtosStorage::allocate` when `gp100_pmu_i2c=1` and the board's VBIOS layout fits; heap
/// allocated so the Rtos storage stays pointer-sized field by field.
pub(crate) struct Session {
    pci: *mut c_void,
    layout: Layout,
    poller: P100PowerPoller,
    noted_reading: bool,
    noted_failure: bool,
}

impl Session {
    /// Opens the session (`null` when the parameter is off, the board is not a P100 PCIe 16 GB,
    /// or the VBIOS layout is refused). Reads the VBIOS PROM only; no GPU register or PMU
    /// traffic. The caller owns the allocation (`nv_rs_rom_buffer_free`).
    #[inline(never)]
    pub(crate) fn open(pci: *mut c_void) -> *mut Session {
        let parameter = unsafe { nv_rs_gp100_pmu_i2c() };
        if parameter == 0 {
            return core::ptr::null_mut();
        }
        if parameter != 1 {
            unsafe { nv_rs_gp100_pmu_i2c_log(pci, 3, 1, parameter, 0) };
            return core::ptr::null_mut();
        }
        let ids = unsafe { nv_rs_pci_ids(pci) };
        if ids != P100_PCIE_IDS {
            unsafe { nv_rs_gp100_pmu_i2c_log(pci, 3, 2, ids, 0) };
            return core::ptr::null_mut();
        }
        let layout = match vbios_layout(pci) {
            Ok(layout) => layout,
            Err(refusal) => {
                note_refusal(pci, refusal);
                return core::ptr::null_mut();
            }
        };
        let raw = unsafe { nv_rs_rom_buffer_alloc(core::mem::size_of::<Session>()) };
        let session = raw.cast::<Session>();
        if session.is_null() {
            unsafe { nv_rs_gp100_pmu_i2c_log(pci, 3, 3, 0, 0) };
            return core::ptr::null_mut();
        }
        unsafe {
            let s = session;
            (&raw mut (*s).pci).write(pci);
            (&raw mut (*s).layout).write(layout);
            (&raw mut (*s).poller).write(P100PowerPoller::new());
            (&raw mut (*s).noted_reading).write(false);
            (&raw mut (*s).noted_failure).write(false);
        }
        note_layout(pci, &layout);
        session
    }

    /// One poll over the active PMU FBQ transport (`io` supplies the surface and registers).
    /// Returns the board power (mW) when a fresh or retained good reading exists; `None` once
    /// polling stopped or before the first reading.
    #[inline(never)]
    pub(crate) fn poll<S: pmu_fbq::Io>(
        &mut self,
        io: &mut S,
        transport: &mut pmu_fbq::Transport,
    ) -> Option<u32> {
        let outcome = self
            .poller
            .poll(io, transport, &self.layout, PMU_I2C_SPEED_KHZ);
        match outcome {
            P100Poll::Reading(mw) => {
                if !self.noted_reading {
                    self.noted_reading = true;
                    unsafe { nv_rs_gp100_pmu_i2c_log(self.pci, 6, mw, self.poller.good(), 0) };
                }
                Some(mw)
            }
            P100Poll::Retry => {
                self.note_failure();
                self.poller.last_mw()
            }
            P100Poll::Stopped(reason) => {
                self.note_failure();
                unsafe {
                    nv_rs_gp100_pmu_i2c_log(
                        self.pci,
                        5,
                        u32::from(reason),
                        self.poller.good(),
                        self.poller.failed(),
                    )
                };
                None
            }
            P100Poll::AlreadyStopped => None,
        }
    }

    fn note_failure(&mut self) {
        if self.noted_failure {
            return;
        }
        if let Some(error) = self.poller.last_error() {
            self.noted_failure = true;
            unsafe {
                nv_rs_gp100_pmu_i2c_log(
                    self.pci,
                    4,
                    i2c_error_code(error),
                    u32::from(self.layout.port),
                    self.poller.consecutive(),
                )
            };
        }
    }

    /// Last good reading, nothing sent (for the first telemetry sample and a limit move watch).
    pub(crate) fn last_mw(&self) -> Option<u32> {
        self.poller
            .last_mw()
            .filter(|_| self.poller.stop_reason().is_none())
    }
}

/// Frees a session allocation from [`Session::open`].
pub(crate) fn free(session: *mut Session) {
    if !session.is_null() {
        unsafe { nv_rs_rom_buffer_free(session.cast()) };
    }
}
