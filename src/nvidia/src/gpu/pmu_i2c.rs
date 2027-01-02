//! PMU `RM_PMU_UNIT_I2C` (`0x01`) FBQ RPC encoding matching 580.178.04 `_nv013725rm` (`0x9b04f0`)
//! and `_nv013723rm` (`0x9afd20`).
use super::gp100_power_sensor::{
    allowed_pointer, board_mw, bus_reg, config_converts, shunt_reg, Layout, Reading,
    DIE_ID_INA3221, MFG_ID_TI, REG_CONFIG, REG_DIE_ID, REG_MFG_ID,
};
use super::pmgr_i2c::{ina3221_read_board_power_with, I2cError, Ina3221Reading};
use super::pmu_fbq::{self, Queue, Transport};
use crate::mmu::{gp106_sec2, K4};
use nv_rs_abi::NvStatus;

pub const UNIT_I2C: u8 = 0x01;
pub const FUNC_I2C_RX_QUEUE: u8 = 0x01;
pub const RPC_RX_BYTES: usize = 0x20;
pub const SCRATCH_ALIGNED_REG16_BYTES: usize = 4;
/// Offset in the PMU super-surface where `RX_QUEUE` returns read payload bytes (`_nv013725rm` `+0x1b8f0`).
pub const SURFACE_I2C_OFFSET: u32 = 0x1_b8f0;
/// I2C clock for the P100 board power sensor (the recorded stock speed).
pub const P100_I2C_SPEED_KHZ: u16 = 100;

const RX_FLAGS_BASE: u32 = 0x0f;
const FLAGS_INDEX_LEN_SHIFT: u32 = 5;
const FLAGS_FLAVOR_HW: u32 = 0x100;
const FLAGS_SPEED_100KHZ: u32 = 0x600;
const FLAGS_SPEED_200KHZ: u32 = 0x800;
const FLAGS_SPEED_300KHZ: u32 = 0xa00;
const FLAGS_SPEED_400KHZ: u32 = 0xc00;
const FLAGS_PORT_SHIFT: u32 = 12;

/// Encodes a 28-byte `RM_PMU_UNIT_I2C` `RX_QUEUE` RPC for a 16-bit big-endian device register
/// (`addr_7bit`, 1-byte `reg` index).
pub fn encode_rx_reg16(port: u32, addr_7bit: u8, reg: u8, speed_khz: u16) -> [u8; RPC_RX_BYTES] {
    let mut rpc = [0u8; RPC_RX_BYTES];
    rpc[1] = UNIT_I2C;
    rpc[2] = FUNC_I2C_RX_QUEUE;
    let addr_8bit = u16::from(addr_7bit) << 1;
    crate::le::idx::put_u16(&mut rpc, 0x10, addr_8bit);
    crate::le::idx::put_u16(&mut rpc, 0x12, 2);
    let speed_bits = if speed_khz <= 100 {
        FLAGS_SPEED_100KHZ
    } else if speed_khz <= 200 {
        FLAGS_SPEED_200KHZ
    } else if speed_khz <= 300 {
        FLAGS_SPEED_300KHZ
    } else {
        FLAGS_SPEED_400KHZ
    };
    let flags = RX_FLAGS_BASE
        | (1u32 << FLAGS_INDEX_LEN_SHIFT)
        | FLAGS_FLAVOR_HW
        | speed_bits
        | ((port & 0x1f) << FLAGS_PORT_SHIFT);
    crate::le::idx::put_u32(&mut rpc, 0x14, flags);
    rpc[0x18] = reg;
    rpc
}

/// Reads a big-endian 16-bit register over an active PMU FBQ session via `RM_PMU_UNIT_I2C`.
pub fn pmu_i2c_read_reg16_be<S: pmu_fbq::Io>(
    io: &mut S,
    transport: &mut Transport,
    port: u32,
    addr_7bit: u8,
    reg: u8,
    speed_khz: u16,
) -> Result<u16, I2cError> {
    if port >= super::pmgr_i2c::PMGR_I2C_MAX_PORTS {
        return Err(I2cError::InvalidPort);
    }
    let mut req = encode_rx_reg16(port, addr_7bit, reg, speed_khz);
    let status = transport
        .execute_with_scratch_outcome(io, Queue::Low, &mut req, SCRATCH_ALIGNED_REG16_BYTES, None)
        .status
        .map_err(|_| I2cError::BusError)?;
    if status != NvStatus::OK {
        return Err(map_pmu_status(status, req[5]));
    }
    let mut raw = [0u8; 4];
    io.surface_read(SURFACE_I2C_OFFSET, &mut raw)
        .map_err(|_| I2cError::BusError)?;
    Ok(u16::from_be_bytes([raw[0], raw[1]]))
}

fn map_pmu_status(status: NvStatus, fw_status: u8) -> I2cError {
    if status == pmu_fbq::TIMEOUT {
        I2cError::Timeout
    } else if status == NvStatus(0x14) && matches!(fw_status, 0x30 | 0x31) {
        I2cError::NoAck
    } else if status == NvStatus(0x14) && fw_status == 0x33 {
        I2cError::Timeout
    } else {
        I2cError::BusError
    }
}

/// Probes and reads a TI INA3221 through an active LS PMU (`RM_PMU_UNIT_I2C`) session.
pub fn ina3221_read_board_power_fxp8_8<S: pmu_fbq::Io>(
    io: &mut S,
    transport: &mut Transport,
    port: u32,
    addr_7bit: u8,
    shunt_fxp8_8: [u32; 3],
    speed_khz: u16,
) -> Result<Ina3221Reading, I2cError> {
    ina3221_read_board_power_with(shunt_fxp8_8, |reg| {
        pmu_i2c_read_reg16_be(io, transport, port, addr_7bit, reg, speed_khz)
    })
}

/// One P100 board power reading over `RM_PMU_UNIT_I2C`: the IDs of the sensor the two board
/// inputs use, the raw readings of the two board inputs from the VBIOS topology, and NVIDIA's
/// channel 0 total.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct P100BoardPower {
    pub mfg_id: u16,
    pub die_id: u16,
    pub inputs: [Reading; 2],
    /// Board power in mW (NVIDIA channel 0: both board inputs plus the 400 mA offset at the
    /// current-weighted bus voltage); `None` when a bus voltage is not 12 V or the total is
    /// implausible (`gp100_power_sensor::board_mw`).
    pub total_mw: Option<u32>,
}

/// Reads P100 board power through an active LS PMU (`RM_PMU_UNIT_I2C`). The sensor address,
/// port, shunts, board inputs and offset come from the VBIOS Power Sensors v2.0 / topology tables
/// (`gp100_power_sensor::parse_layout`). Both board inputs must name the same sensor; a
/// split-sensor layout is refused with [`I2cError::InvalidSample`] before any RPC so every sensor
/// whose voltage registers are read has its identity checked. Only the INA3221 registers of the
/// two board inputs are read, after the configuration register shows both inputs converting
/// (`config_converts`); unlike the 3-channel sum of [`ina3221_read_board_power_fxp8_8`] this does
/// not include the unused third input of the sensor, and it adds the topology's 400 mA offset.
///
/// Read-only: every register pointer is in [`allowed_pointer`] (the board-input registers are
/// checked before each read; the two ID registers and the configuration register are constants),
/// and nothing is written. A register reading back as `0xffff` (the INA3221 voltage words always
/// have three low zero bits) or a configuration that does not convert both inputs is rejected as
/// [`I2cError::InvalidSample`].
pub fn p100_read_board_power<S: pmu_fbq::Io>(
    io: &mut S,
    transport: &mut Transport,
    layout: &Layout,
    speed_khz: u16,
) -> Result<P100BoardPower, I2cError> {
    p100_read_board_power_with(
        &mut |port, addr_7bit, reg, speed| {
            pmu_i2c_read_reg16_be(io, transport, port, addr_7bit, reg, speed)
        },
        layout,
        speed_khz,
    )
}

/// [`p100_read_board_power`] over a caller-supplied register reader: `read` is called for each
/// of the seven read-only registers (the two IDs, the configuration preflight, then the four
/// board-input registers), in the same order.
pub fn p100_read_board_power_with<R>(
    read: &mut R,
    layout: &Layout,
    speed_khz: u16,
) -> Result<P100BoardPower, I2cError>
where
    R: FnMut(u32, u8, u8, u16) -> Result<u16, I2cError>,
{
    let port = u32::from(layout.port);
    let primary_sensor = layout.board[0].sensor;
    let primary = layout
        .sensors
        .get(usize::from(primary_sensor))
        .ok_or(I2cError::InvalidSample)?
        .addr;
    if layout.board[1].sensor != primary_sensor {
        return Err(I2cError::InvalidSample);
    }
    let mfg_id = read(port, primary, REG_MFG_ID, speed_khz)?;
    let die_id = read(port, primary, REG_DIE_ID, speed_khz)?;
    // Configuration preflight (read only): a sensor left in power-down mode keeps its last
    // conversion values, so the board inputs are read only when both are converting.
    let config = read(port, primary, REG_CONFIG, speed_khz)?;
    let mut inputs = [Reading::default(); 2];
    for (k, input) in layout.board.iter().enumerate() {
        if input.input > 2 || !config_converts(config, input.input) {
            return Err(I2cError::InvalidSample);
        }
        let sensor = layout
            .sensors
            .get(usize::from(input.sensor))
            .ok_or(I2cError::InvalidSample)?;
        let shunt = shunt_reg(input.input);
        let bus = bus_reg(input.input);
        if !allowed_pointer(shunt) || !allowed_pointer(bus) {
            return Err(I2cError::InvalidSample);
        }
        let shunt_raw = read(port, sensor.addr, shunt, speed_khz)?;
        if shunt_raw == 0xffff {
            return Err(I2cError::InvalidSample);
        }
        let bus_raw = read(port, sensor.addr, bus, speed_khz)?;
        if bus_raw == 0xffff {
            return Err(I2cError::InvalidSample);
        }
        inputs[k] = Reading { shunt_raw, bus_raw };
    }
    let total_mw = board_mw(layout, inputs);
    Ok(P100BoardPower {
        mfg_id,
        die_id,
        inputs,
        total_mw,
    })
}

/// Consecutive sensor-level failures (NACK, bad IDs, implausible reading) before polling stops.
pub const P100_MAX_SENSOR_FAILURES: u32 = 3;

/// Why [`P100PowerPoller`] stopped (`stop_reason`, [`P100Poll::Stopped`]).
pub const P100_STOP_TRANSPORT: u8 = 1;
pub const P100_STOP_TIMEOUT: u8 = 2;
pub const P100_STOP_BUS_ERROR: u8 = 3;
pub const P100_STOP_NO_ACK: u8 = 4;
pub const P100_STOP_IDENTITY: u8 = 5;
pub const P100_STOP_IMPLAUSIBLE: u8 = 6;

/// One poll's outcome.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum P100Poll {
    /// A believable board power reading: the sensor IDs, the two board-input readings and the
    /// channel-0 total.
    Reading(P100BoardPower),
    /// A sensor-level failure; the next call may try again.
    Retry,
    /// This call stopped polling (`P100_STOP_*`).
    Stopped(u8),
    /// Polling had already stopped; nothing was sent.
    AlreadyStopped,
}

/// A compact code for logs: 1 invalid port, 2 bus error, 3 no ACK, 4 timeout, 5 bus busy,
/// 6 invalid sample.
pub const fn i2c_error_code(error: I2cError) -> u32 {
    match error {
        I2cError::InvalidPort => 1,
        I2cError::BusError => 2,
        I2cError::NoAck => 3,
        I2cError::Timeout => 4,
        I2cError::BusBusy => 5,
        I2cError::InvalidSample => 6,
    }
}

/// Stateful P100 board power reader over an active LS PMU `RM_PMU_UNIT_I2C` session.
///
/// One call reads the primary sensor's two IDs, its configuration and the four board-input
/// registers (seven RPCs). A NACK, a wrong identity or an implausible reading is retried up to
/// [`P100_MAX_SENSOR_FAILURES`] times in a row; a timeout, a firmware bus error or a failed
/// transport stops polling at once, so an unsupported I2C unit or a wedged PMU never keeps a slow
/// request in the once-a-second wake.
/// `last_mw` is kept only across sensor-level retries and cleared when polling stops.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct P100PowerPoller {
    good: u32,
    failed: u32,
    consecutive: u32,
    last_mw: Option<u32>,
    last_error: Option<I2cError>,
    stopped: Option<u8>,
}

impl Default for P100PowerPoller {
    fn default() -> Self {
        Self::new()
    }
}

impl P100PowerPoller {
    pub const NEW: Self = Self {
        good: 0,
        failed: 0,
        consecutive: 0,
        last_mw: None,
        last_error: None,
        stopped: None,
    };

    pub const fn new() -> Self {
        Self::NEW
    }

    /// Last good reading (mW), kept across sensor-level retries and cleared when polling stops.
    pub const fn last_mw(&self) -> Option<u32> {
        self.last_mw
    }

    /// The I2C error of the last call, if that call got an error from the RPC.
    pub const fn last_error(&self) -> Option<I2cError> {
        self.last_error
    }

    /// `P100_STOP_*` once polling stopped.
    pub const fn stop_reason(&self) -> Option<u8> {
        self.stopped
    }

    pub const fn good(&self) -> u32 {
        self.good
    }

    pub const fn failed(&self) -> u32 {
        self.failed
    }

    pub const fn consecutive(&self) -> u32 {
        self.consecutive
    }

    fn sensor_failure(&mut self, reason: u8) -> P100Poll {
        self.failed = self.failed.saturating_add(1);
        self.consecutive = self.consecutive.saturating_add(1);
        if self.consecutive >= P100_MAX_SENSOR_FAILURES {
            self.stopped = Some(reason);
            self.last_mw = None;
            P100Poll::Stopped(reason)
        } else {
            P100Poll::Retry
        }
    }

    fn stop_now(&mut self, reason: u8) -> P100Poll {
        self.failed = self.failed.saturating_add(1);
        self.consecutive = self.consecutive.saturating_add(1);
        self.stopped = Some(reason);
        self.last_mw = None;
        P100Poll::Stopped(reason)
    }

    /// Stops polling with `reason`; a poller that had already stopped returns
    /// [`P100Poll::AlreadyStopped`] and keeps its first reason.
    pub fn stop(&mut self, reason: u8) -> P100Poll {
        if self.stopped.is_some() {
            P100Poll::AlreadyStopped
        } else {
            self.stop_now(reason)
        }
    }

    /// Reads the board power once. Does nothing after a stop.
    pub fn poll<S: pmu_fbq::Io>(
        &mut self,
        io: &mut S,
        transport: &mut Transport,
        layout: &Layout,
        speed_khz: u16,
    ) -> P100Poll {
        if self.stopped.is_some() {
            return P100Poll::AlreadyStopped;
        }
        self.last_error = None;
        if transport.has_failed() {
            return self.stop_now(P100_STOP_TRANSPORT);
        }
        self.poll_with(
            |port, addr_7bit, reg, speed| {
                pmu_i2c_read_reg16_be(io, transport, port, addr_7bit, reg, speed)
            },
            layout,
            speed_khz,
        )
    }

    /// Reads the board power once over a caller-supplied register reader. Does nothing after a
    /// stop.
    pub fn poll_with<R>(&mut self, mut read: R, layout: &Layout, speed_khz: u16) -> P100Poll
    where
        R: FnMut(u32, u8, u8, u16) -> Result<u16, I2cError>,
    {
        if self.stopped.is_some() {
            return P100Poll::AlreadyStopped;
        }
        self.last_error = None;
        match p100_read_board_power_with(&mut read, layout, speed_khz) {
            Ok(reading) => {
                if reading.mfg_id != MFG_ID_TI || reading.die_id != DIE_ID_INA3221 {
                    return self.sensor_failure(P100_STOP_IDENTITY);
                }
                match reading.total_mw {
                    Some(mw) => {
                        self.good = self.good.saturating_add(1);
                        self.consecutive = 0;
                        self.last_mw = Some(mw);
                        P100Poll::Reading(reading)
                    }
                    None => self.sensor_failure(P100_STOP_IMPLAUSIBLE),
                }
            }
            Err(error) => {
                self.last_error = Some(error);
                match error {
                    I2cError::NoAck => self.sensor_failure(P100_STOP_NO_ACK),
                    I2cError::InvalidSample => self.sensor_failure(P100_STOP_IMPLAUSIBLE),
                    I2cError::Timeout => self.stop_now(P100_STOP_TIMEOUT),
                    I2cError::BusError | I2cError::InvalidPort | I2cError::BusBusy => {
                        self.stop_now(P100_STOP_BUS_ERROR)
                    }
                }
            }
        }
    }
}

/// Size carved from the unused top `[vram_bytes - 48 MiB .. vram_bytes)` band for GP104/GP106 LS PMU I2C.
pub const CARVE_BYTES: u64 = 0x40_0000;
pub const WPR_BYTES: u64 = 0x0a_0000;
pub const SEC2_HS_OFFSET: u64 = 0x14_0000;
pub const SEC2_PT_OFFSET: u64 = 0x16_0000;
pub const PMU_SURF_OFFSET: u64 = 0x18_0000;
pub const PMU_PT_OFFSET: u64 = 0x38_8000;
pub const PMU_PT_PAGES: usize = 7;
/// 12 MiB GP104 golden-context scratch carve below [`CarveLayout::base`] inside the 48 MiB top guard.
pub const GOLDEN_CARVE_BYTES: u64 = 0xc0_0000;
pub const GOLDEN_PT_PAGES: usize = 10;
pub const GOLDEN_CTX_OFFSET: u64 = 0x01_0000;
pub const GOLDEN_CTX_MAX_BYTES: u32 = 0x20_0000;
pub const GOLDEN_BUNDLE_OFFSET: u64 = 0x21_0000;
pub const GOLDEN_BUNDLE_BYTES: u64 = 0x3000;
pub const GOLDEN_PAGEPOOL_BYTES: u64 = 0x2_0000;
pub const GOLDEN_ATTRIB_ALLOC_BYTES: u64 = 0x62_8000;

/// A physical VRAM interval `[base, base + bytes)` that must not overlap the GP104/GP106 LS PMU carve.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReservedRange {
    pub base: u64,
    pub bytes: u64,
}

/// Physical VRAM layout for the 4 MiB GP104/GP106 LS PMU / ACR carve (aligned to 2 MiB).
///
/// Stores only `base` (`8` bytes) so passing `CarveLayout` across crates stays in a single
/// register and never emits `memcpy` in the kernel object.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CarveLayout {
    pub base: u64,
}

fn range_is_clear(
    base: u64,
    bytes: u64,
    retired_pages: &[u64],
    reserved_ranges: &[ReservedRange],
) -> bool {
    let Some(end) = base.checked_add(bytes) else {
        return false;
    };
    for &page in retired_pages {
        let page_base = page & !(K4 - 1);
        let Some(page_end) = page_base.checked_add(K4) else {
            return false;
        };
        if page_base < end && page_end > base {
            return false;
        }
    }
    for range in reserved_ranges {
        if range.bytes == 0 {
            continue;
        }
        let Some(range_end) = range.base.checked_add(range.bytes) else {
            return false;
        };
        if range.base < end && range_end > base {
            return false;
        }
    }
    true
}

impl CarveLayout {
    /// Exclusive upper bound of the 4 MiB carve (`base + CARVE_BYTES`).
    pub const fn end(&self) -> u64 {
        self.base + CARVE_BYTES
    }

    pub const fn wpr_shadow(&self) -> u64 {
        self.base
    }

    pub const fn wpr_primary(&self) -> u64 {
        self.base + WPR_BYTES
    }

    pub const fn sec2_hs(&self) -> u64 {
        self.base + SEC2_HS_OFFSET
    }

    pub const fn sec2_page(&self, index: usize) -> u64 {
        debug_assert!(index < gp106_sec2::PAGES);
        self.base + SEC2_PT_OFFSET + (index as u64) * K4
    }

    pub const fn pmu_surface(&self) -> u64 {
        self.base + PMU_SURF_OFFSET
    }

    pub const fn pmu_page(&self, index: usize) -> u64 {
        debug_assert!(index < PMU_PT_PAGES);
        self.base + PMU_PT_OFFSET + (index as u64) * K4
    }

    /// Validated 12 MiB GP104 golden-context scratch carve below [`Self::base`] inside the 48 MiB top guard.
    pub fn golden_base(
        &self,
        vram_bytes: u64,
        retired_pages: &[u64],
        reserved_ranges: &[ReservedRange],
    ) -> Option<u64> {
        if self.base > vram_bytes {
            return None;
        }
        let base = self.base.checked_sub(GOLDEN_CARVE_BYTES)?;
        (base >= vram_bytes.saturating_sub(48 * 1024 * 1024)
            && range_is_clear(base, GOLDEN_CARVE_BYTES, retired_pages, reserved_ranges))
        .then_some(base)
    }

    /// Compute and validate the 4 MiB GP104/GP106 LS PMU carve inside `[vram_bytes - 48 MiB .. vram_bytes)`.
    ///
    /// Fails closed (`None`) if VRAM is too small or unprobed, if any InfoROM PBL retired 4 KiB
    /// page overlaps `[base, base + CARVE_BYTES)`, or if any caller-supplied `reserved_ranges`
    /// entry overlaps `[base, base + CARVE_BYTES)` or overflows `u64`.
    pub fn from_vram(
        probed_vram: Option<u64>,
        vram_bytes: u64,
        retired_pages: &[u64],
        reserved_ranges: &[ReservedRange],
    ) -> Option<Self> {
        let probed = probed_vram?;
        if probed < vram_bytes || vram_bytes < 512 * 1024 * 1024 {
            return None;
        }
        // Place inside the upper [vram_bytes - 48 MiB .. vram_bytes) tail reserved above the
        // RM `legacy_vram_window` cursor and below `probed`, aligned to 2 MiB (128 KiB WPR safe).
        let aligned_top = vram_bytes & !0x1f_ffff;
        let base = aligned_top.checked_sub(CARVE_BYTES)?;
        if base < vram_bytes.saturating_sub(48 * 1024 * 1024)
            || !range_is_clear(base, CARVE_BYTES, retired_pages, reserved_ranges)
        {
            return None;
        }
        Some(Self { base })
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::super::pmu_irq_service;
    use super::*;
    use std::vec;

    struct MockPmuI2c {
        surface: vec::Vec<u8>,
        hpq_head: u32,
        msgq_head: u32,
        msgq_tail: u32,
        intr: u32,
        bad_reg: Option<u8>,
        /// Optional `(msg_status_u8, req_fw_status_u8)` injected into the LPQ reply.
        fw_error: Option<(u8, u8)>,
        shunt_val: u16,
        bus_val: u16,
        /// Optional per-register reply, overriding the uniform shunt/bus values.
        custom_reply: Option<fn(u8) -> u16>,
        seen_regs: vec::Vec<u8>,
        /// The raw 0x20-byte `RX_QUEUE` request as written into the LPQ, for framing checks.
        requests: vec::Vec<[u8; RPC_RX_BYTES]>,
    }

    impl MockPmuI2c {
        fn new() -> Self {
            Self {
                surface: vec![0u8; 0x20_7a00],
                hpq_head: 0,
                msgq_head: 0,
                msgq_tail: 0,
                intr: 0,
                bad_reg: None,
                fw_error: None,
                shunt_val: 0x0fa0,
                bus_val: 0x01f4,
                custom_reply: None,
                seen_regs: vec::Vec::new(),
                requests: vec::Vec::new(),
            }
        }

        fn init_transport(&mut self) -> Transport {
            let mut init_msg = [0u8; pmu_fbq::INIT_MESSAGE_BYTES];
            init_msg[0] = pmu_fbq::UNIT_INIT;
            init_msg[6] = 0;
            init_msg[0x20..0x22].copy_from_slice(&0x0400u16.to_le_bytes());
            init_msg[0x22..0x24].copy_from_slice(&0x1000u16.to_le_bytes());
            self.surface[pmu_fbq::MSGQ_OFFSET as usize
                ..pmu_fbq::MSGQ_OFFSET as usize + pmu_fbq::INIT_MESSAGE_BYTES]
                .copy_from_slice(&init_msg);
            self.msgq_head = 1;
            let mut transport = Transport::for_pascal();
            assert_eq!(transport.receive_init(self), Ok(NvStatus::OK));
            transport
        }

        fn queue_reply(&mut self, seq: u8, reg_be: u16, msg_status: u8) {
            let val_be = reg_be.to_be_bytes();
            self.surface[SURFACE_I2C_OFFSET as usize..SURFACE_I2C_OFFSET as usize + 2]
                .copy_from_slice(&val_be);
            let mut msg = [0u8; pmu_fbq::MESSAGE_ELEMENT as usize];
            msg[0] = pmu_fbq::UNIT_INIT;
            msg[1] = 0x18;
            msg[5] = 0x0f;
            msg[6] = 0x04;
            msg[0x0a..0x0c].copy_from_slice(&0x14u16.to_le_bytes());
            msg[0x14] = seq;
            msg[0x15] = 0;
            msg[0x16] = msg_status;
            let off = pmu_fbq::MSGQ_OFFSET as usize
                + (self.msgq_head as usize) * (pmu_fbq::MESSAGE_ELEMENT as usize);
            self.surface[off..off + msg.len()].copy_from_slice(&msg);
            self.msgq_head = (self.msgq_head + 1) % pmu_fbq::ELEMENTS;
            self.intr = 0x40;
        }
    }

    impl pmu_fbq::Io for MockPmuI2c {
        type Timeout = u32;
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            Ok(match offset {
                pmu_fbq::GP10X_LPQ_HEAD => self.hpq_head,
                pmu_fbq::MSGQ_HEAD => self.msgq_head,
                pmu_fbq::MSGQ_TAIL => self.msgq_tail,
                pmu_irq_service::IRQSTAT => self.intr,
                pmu_irq_service::IRQMASK | pmu_irq_service::IRQDEST => 0x40,
                _ => 0,
            })
        }
        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            match offset {
                pmu_fbq::GP10X_LPQ_HEAD => {
                    let prev = (value + pmu_fbq::ELEMENTS - 1) % pmu_fbq::ELEMENTS;
                    let cmd_off = pmu_fbq::LPQ_OFFSET as usize
                        + (prev as usize) * (pmu_fbq::COMMAND_ELEMENT as usize);
                    let req_off = cmd_off + pmu_fbq::REQUEST_OFFSET as usize;
                    let mut request = [0u8; RPC_RX_BYTES];
                    request.copy_from_slice(&self.surface[req_off..req_off + RPC_RX_BYTES]);
                    self.requests.push(request);
                    let reg = self.surface[req_off + 0x18];
                    let seq = self.surface[cmd_off + 0x0b];
                    self.seen_regs.push(reg);
                    let ret_val = if self.bad_reg == Some(reg) {
                        0xffff
                    } else if let Some(reply) = self.custom_reply {
                        reply(reg)
                    } else {
                        match reg {
                            0xfe => super::super::pmgr_i2c::INA3221_MFG_ID_TI,
                            0xff => super::super::pmgr_i2c::INA3221_DIE_ID_3221,
                            0x01 | 0x03 | 0x05 => self.shunt_val,
                            0x02 | 0x04 | 0x06 => self.bus_val,
                            _ => 0,
                        }
                    };
                    self.hpq_head = value;
                    let (msg_status, fw_status) = self.fw_error.unwrap_or((0, 0));
                    self.surface[req_off + 5] = fw_status;
                    self.queue_reply(seq, ret_val, msg_status);
                }
                pmu_fbq::MSGQ_TAIL => self.msgq_tail = value,
                pmu_irq_service::IRQSCLR => self.intr &= !value,
                _ => {}
            }
            Ok(())
        }
        fn surface_read(&mut self, offset: u32, out: &mut [u8]) -> Result<(), NvStatus> {
            let a = offset as usize;
            out.copy_from_slice(&self.surface[a..a + out.len()]);
            Ok(())
        }
        fn surface_write(&mut self, offset: u32, bytes: &[u8]) -> Result<(), NvStatus> {
            let a = offset as usize;
            self.surface[a..a + bytes.len()].copy_from_slice(bytes);
            Ok(())
        }
        fn surface_write_command(
            &mut self,
            offset: u32,
            header: &[u8; pmu_fbq::REQUEST_OFFSET as usize],
            request: &[u8],
        ) -> Result<(), NvStatus> {
            let a = offset as usize;
            self.surface[a..a + header.len()].copy_from_slice(header);
            self.surface[a + header.len()..a + header.len() + request.len()]
                .copy_from_slice(request);
            Ok(())
        }
        fn bus_flush(&mut self) -> Result<(), NvStatus> {
            Ok(())
        }
        fn timeout_start(&mut self) -> Result<Self::Timeout, NvStatus> {
            Ok(0)
        }
        fn timeout_check(
            &mut self,
            t: &mut Self::Timeout,
            _line: u32,
        ) -> Result<NvStatus, NvStatus> {
            *t += 1;
            if *t > 100 {
                Ok(pmu_fbq::TIMEOUT)
            } else {
                Ok(NvStatus::OK)
            }
        }
        fn interrupt_pass(&mut self) -> Result<bool, NvStatus> {
            Ok(self.intr != 0)
        }
        fn init_done(&mut self) -> Result<(), NvStatus> {
            Ok(())
        }
        fn gpu_section(&mut self, _begin: bool) -> Result<(), NvStatus> {
            Ok(())
        }
        fn falcon_lookup(&mut self, _falcon: u32) -> Result<Option<bool>, NvStatus> {
            Ok(Some(false))
        }
        fn event_time(&mut self) -> Result<u32, NvStatus> {
            Ok(0)
        }
        fn event(
            &mut self,
            _handler: Option<&'static crate::gpu::pmu_events::Handler>,
            _message: &[u8; pmu_fbq::MESSAGE_ELEMENT as usize],
        ) -> Result<NvStatus, NvStatus> {
            Ok(NvStatus::OK)
        }
    }

    #[test]
    fn encodes_pmu_i2c_rx_reg16_matching_580_layout() {
        let req = encode_rx_reg16(2, 0x40, 0x02, 400);
        assert_eq!(req[0], 0x00);
        assert_eq!(req[1], UNIT_I2C);
        assert_eq!(req[2], FUNC_I2C_RX_QUEUE);
        assert_eq!(u16::from_le_bytes([req[0x10], req[0x11]]), 0x80);
        assert_eq!(u16::from_le_bytes([req[0x12], req[0x13]]), 2);
        // flags = 0x0f | (1 << 5) | 0x100 | 0xc00 | (2 << 12) = 0x2d2f
        assert_eq!(
            u32::from_le_bytes([req[0x14], req[0x15], req[0x16], req[0x17]]),
            0x0000_2d2f
        );
        assert_eq!(req[0x18], 0x02);
    }

    #[test]
    fn reads_ina3221_power_over_pascal_pmu_fbq() {
        let mut io = MockPmuI2c::new();
        let mut transport = io.init_transport();

        let reading = ina3221_read_board_power_fxp8_8(
            &mut io,
            &mut transport,
            2,
            0x40,
            [10 << 8, 10 << 8, 10 << 8],
            100,
        )
        .unwrap();
        assert_eq!(reading.mfg_id, super::super::pmgr_i2c::INA3221_MFG_ID_TI);
        assert_eq!(reading.die_id, super::super::pmgr_i2c::INA3221_DIE_ID_3221);
        assert!(reading.total_mw > 0);
    }

    #[test]
    fn maps_transport_and_firmware_errors_cleanly() {
        assert_eq!(map_pmu_status(pmu_fbq::TIMEOUT, 0x04), I2cError::Timeout);
        assert_eq!(map_pmu_status(NvStatus(0x14), 0x30), I2cError::NoAck);
        assert_eq!(map_pmu_status(NvStatus(0x14), 0x31), I2cError::NoAck);
        assert_eq!(map_pmu_status(NvStatus(0x14), 0x33), I2cError::Timeout);
        assert_eq!(map_pmu_status(NvStatus(0x14), 0x34), I2cError::BusError);
        assert_eq!(map_pmu_status(NvStatus(0x1f), 0x02), I2cError::BusError);
        assert_eq!(map_pmu_status(NvStatus(0xffff), 0xff), I2cError::BusError);

        // Exercise `pmu_i2c_read_reg16_be` end-to-end with firmware status bytes in `req[5]`.
        for (fw_status, expected) in [
            (0x30u8, I2cError::NoAck),
            (0x31, I2cError::NoAck),
            (0x33, I2cError::Timeout),
            (0x34, I2cError::BusError),
        ] {
            let mut io = MockPmuI2c::new();
            let mut transport = io.init_transport();
            io.fw_error = Some((0x14, fw_status));
            assert_eq!(
                pmu_i2c_read_reg16_be(&mut io, &mut transport, 2, 0x40, 0x02, 100),
                Err(expected),
                "fw_status=0x{fw_status:02x}"
            );
        }

        let mut init_io = MockPmuI2c::new();
        let mut transport = init_io.init_transport();

        struct FailTransport {
            read_calls: usize,
        }
        impl pmu_fbq::Io for FailTransport {
            type Timeout = ();
            fn read32(&mut self, _offset: u32) -> Result<u32, NvStatus> {
                self.read_calls += 1;
                Err(NvStatus(0xffff))
            }
            fn write32(&mut self, _offset: u32, _value: u32) -> Result<(), NvStatus> {
                Err(NvStatus(0xffff))
            }
            fn surface_read(&mut self, _offset: u32, _out: &mut [u8]) -> Result<(), NvStatus> {
                Err(NvStatus(0xffff))
            }
            fn surface_write(&mut self, _offset: u32, _bytes: &[u8]) -> Result<(), NvStatus> {
                Err(NvStatus(0xffff))
            }
            fn bus_flush(&mut self) -> Result<(), NvStatus> {
                Err(NvStatus(0xffff))
            }
            fn timeout_start(&mut self) -> Result<Self::Timeout, NvStatus> {
                Ok(())
            }
            fn timeout_check(
                &mut self,
                _t: &mut Self::Timeout,
                _line: u32,
            ) -> Result<NvStatus, NvStatus> {
                Ok(NvStatus::OK)
            }
            fn interrupt_pass(&mut self) -> Result<bool, NvStatus> {
                Err(NvStatus(0xffff))
            }
            fn init_done(&mut self) -> Result<(), NvStatus> {
                Ok(())
            }
            fn gpu_section(&mut self, _begin: bool) -> Result<(), NvStatus> {
                Ok(())
            }
            fn falcon_lookup(&mut self, _falcon: u32) -> Result<Option<bool>, NvStatus> {
                Ok(Some(false))
            }
        }
        let mut io = FailTransport { read_calls: 0 };
        assert_eq!(
            pmu_i2c_read_reg16_be(&mut io, &mut transport, 2, 0x40, 0x02, 100),
            Err(I2cError::BusError)
        );
        assert!(io.read_calls > 0);
    }

    #[test]
    fn ina3221_pmu_i2c_rejects_ffff_on_enabled_shunt_and_bus_and_skips_disabled() {
        let cases = [
            ([0x0500, 0x0500, 0], 0x01u8, &[0x05u8, 0x06u8]),
            ([0x0500, 0x0500, 0], 0x02u8, &[0x05u8, 0x06u8]),
            ([0x0500, 0x0500, 0], 0x03u8, &[0x05u8, 0x06u8]),
            ([0x0500, 0x0500, 0], 0x04u8, &[0x05u8, 0x06u8]),
            ([0x0500, 0, 0x0500], 0x05u8, &[0x03u8, 0x04u8]),
            ([0x0500, 0, 0x0500], 0x06u8, &[0x03u8, 0x04u8]),
        ];
        for (shunts, bad_reg, skipped) in cases {
            let mut io = MockPmuI2c::new();
            io.shunt_val = 0x07d0;
            io.bus_val = 0x2ee0;
            io.bad_reg = Some(bad_reg);
            let mut transport = io.init_transport();
            let err =
                ina3221_read_board_power_fxp8_8(&mut io, &mut transport, 2, 0x40, shunts, 100)
                    .unwrap_err();
            assert_eq!(err, I2cError::InvalidSample, "bad_reg=0x{bad_reg:02x}");
            for &s in skipped {
                assert!(
                    !io.seen_regs.contains(&s),
                    "disabled reg 0x{s:02x} was read"
                );
            }
        }
    }

    #[test]
    fn carve_layout_rejects_retired_pages_and_reserved_ranges() {
        let vram = 8u64 << 30;
        let layout = CarveLayout::from_vram(Some(vram), vram, &[], &[]).unwrap();
        assert_eq!(layout.base, vram - CARVE_BYTES);
        assert_eq!(layout.end(), vram);
        assert!(CarveLayout::from_vram(None, vram, &[], &[]).is_none());
        assert!(CarveLayout::from_vram(Some(256 << 20), 256 << 20, &[], &[]).is_none());

        // Retired page just below the carve is allowed; inside the carve or overflowing is rejected.
        assert!(CarveLayout::from_vram(Some(vram), vram, &[layout.base - K4], &[]).is_some());
        assert!(CarveLayout::from_vram(Some(vram), vram, &[layout.base], &[]).is_none());
        assert!(CarveLayout::from_vram(Some(vram), vram, &[layout.base + 0x1234], &[]).is_none());
        assert!(CarveLayout::from_vram(Some(vram), vram, &[layout.end() - K4], &[]).is_none());
        assert!(CarveLayout::from_vram(Some(vram), vram, &[u64::MAX], &[]).is_none());

        // Non-overlapping reserved range is allowed; overlapping or overflowing range is rejected.
        let before = ReservedRange {
            base: layout.base - 0x20_0000,
            bytes: 0x20_0000,
        };
        assert!(CarveLayout::from_vram(Some(vram), vram, &[], &[before]).is_some());
        let overlap = ReservedRange {
            base: layout.base - K4,
            bytes: 2 * K4,
        };
        assert!(CarveLayout::from_vram(Some(vram), vram, &[], &[overlap]).is_none());
        let overflow = ReservedRange {
            base: u64::MAX - 0xfff,
            bytes: 0x2000,
        };
        assert!(CarveLayout::from_vram(Some(vram), vram, &[], &[overflow]).is_none());

        // Golden scratch carve sits 12 MiB below `layout.base` inside the 48 MiB top guard.
        let gbase = layout.golden_base(vram, &[], &[]).unwrap();
        assert_eq!(gbase, layout.base - GOLDEN_CARVE_BYTES);
        assert!(layout.golden_base(layout.base - K4, &[], &[]).is_none());
        let shifted = CarveLayout {
            base: vram - 40 * 1024 * 1024,
        };
        assert!(shifted.golden_base(vram, &[], &[]).is_none());
        assert!(layout.golden_base(vram, &[gbase + 0x1000], &[]).is_none());
        assert_eq!(
            layout.golden_base(vram, &[gbase + GOLDEN_CARVE_BYTES], &[]),
            Some(gbase)
        );
        assert!(layout.golden_base(vram, &[], &[overflow]).is_none());
        assert_eq!(
            layout.golden_base(
                vram,
                &[],
                &[ReservedRange {
                    base: gbase,
                    bytes: 0
                }]
            ),
            Some(gbase)
        );
        assert!(layout
            .golden_base(
                vram,
                &[],
                &[ReservedRange {
                    base: gbase,
                    bytes: K4
                }]
            )
            .is_none());
    }

    /// Continuous shunt and bus conversion (mode 7) with inputs 0 to 2 enabled.
    const P100_CONVERTING_CONFIG: u16 = 0x7127;

    fn p100_layout() -> Layout {
        use super::super::gp100_power_sensor::{Input, Sensor};
        Layout {
            port: 2,
            sensors: [
                Sensor {
                    addr: 0x40,
                    shunt_q8: [0x200; 3],
                },
                Sensor {
                    addr: 0x41,
                    shunt_q8: [0x100, 0x100, 0x66],
                },
            ],
            board: [
                Input {
                    sensor: 0,
                    input: 0,
                },
                Input {
                    sensor: 0,
                    input: 2,
                },
            ],
            board_offset_ma: 400,
        }
    }

    fn p100_idle_reply(reg: u8) -> u16 {
        match reg {
            REG_MFG_ID => MFG_ID_TI,
            REG_DIE_ID => DIE_ID_INA3221,
            // Configuration: continuous shunt and bus conversion, inputs 0 to 2 enabled.
            REG_CONFIG => P100_CONVERTING_CONFIG,
            // Input 0: 10 shunt steps (80 raw), 1542 bus steps (12.336 V).
            0x01 => 10 << 3,
            0x02 => 1542 << 3,
            // Input 2: 108 shunt steps (864 raw), 1541 bus steps (12.328 V).
            0x05 => 108 << 3,
            0x06 => 1541 << 3,
            _ => 0,
        }
    }

    fn p100_bad_bus_reply(reg: u8) -> u16 {
        match reg {
            REG_MFG_ID => MFG_ID_TI,
            REG_DIE_ID => DIE_ID_INA3221,
            REG_CONFIG => P100_CONVERTING_CONFIG,
            0x01 | 0x05 => 10 << 3,
            0x02 => (3300 / 8) << 3,
            0x06 => 1541 << 3,
            _ => 0,
        }
    }

    fn p100_wrong_mfg_reply(reg: u8) -> u16 {
        match reg {
            REG_MFG_ID => 0x1234,
            _ => p100_idle_reply(reg),
        }
    }

    fn p100_invalid_sample_reply(reg: u8) -> u16 {
        match reg {
            REG_MFG_ID => MFG_ID_TI,
            REG_DIE_ID => DIE_ID_INA3221,
            REG_CONFIG => P100_CONVERTING_CONFIG,
            // 0xffff has the three low INA3221 voltage zero bits set: never a conversion.
            0x01 | 0x02 | 0x05 | 0x06 => 0xffff,
            _ => 0,
        }
    }

    fn ready_p100_mock() -> (MockPmuI2c, Transport) {
        let mut io = MockPmuI2c::new();
        io.custom_reply = Some(p100_idle_reply);
        let transport = io.init_transport();
        (io, transport)
    }

    #[test]
    fn p100_board_power_reads_seven_registers_with_the_580_rx_queue_framing() {
        let layout = p100_layout();
        let (mut io, mut transport) = ready_p100_mock();
        assert_eq!(P100_I2C_SPEED_KHZ, 100);
        let reading =
            p100_read_board_power(&mut io, &mut transport, &layout, P100_I2C_SPEED_KHZ).unwrap();
        assert_eq!(reading.mfg_id, MFG_ID_TI);
        assert_eq!(reading.die_id, DIE_ID_INA3221);
        assert_eq!(
            reading.inputs[0],
            Reading {
                shunt_raw: 10 << 3,
                bus_raw: 1542 << 3,
            }
        );
        assert_eq!(
            reading.inputs[1],
            Reading {
                shunt_raw: 108 << 3,
                bus_raw: 1541 << 3,
            }
        );
        let total = reading.total_mw.unwrap();
        assert!(total.abs_diff(34_025) <= 2, "{total}");
        assert_eq!(
            io.seen_regs,
            std::vec![0xfe, 0xff, 0x00, 0x01, 0x02, 0x05, 0x06]
        );
        assert_eq!(io.requests.len(), 7);
        // flags = 0x0f | (1 << 5) | 0x100 | 0x600 (100 kHz) | (2 << 12) = 0x272f
        for (&reg, request) in io.seen_regs.iter().zip(io.requests.iter()) {
            let mut expected = encode_rx_reg16(2, 0x40, reg, 100);
            // The transport presets the request status byte before publishing it.
            assert_eq!(expected[4], 0);
            expected[4] = pmu_fbq::STATUS_PRESET;
            assert_eq!(*request, expected, "reg {reg:#04x}");
            assert_eq!(request[0], 0x00);
            assert_eq!(request[1], UNIT_I2C);
            assert_eq!(request[2], FUNC_I2C_RX_QUEUE);
            assert_eq!(u16::from_le_bytes([request[0x10], request[0x11]]), 0x80);
            assert_eq!(u16::from_le_bytes([request[0x12], request[0x13]]), 2);
            assert_eq!(
                u32::from_le_bytes([request[0x14], request[0x15], request[0x16], request[0x17]]),
                0x0000_272f
            );
            assert_eq!(&request[0x0c..0x10], &[0; 4]);
            assert_eq!(request[0x18], reg);
        }
    }

    #[test]
    fn p100_board_power_refuses_a_non_12v_bus() {
        let layout = p100_layout();
        let (mut io, mut transport) = ready_p100_mock();
        io.custom_reply = Some(p100_bad_bus_reply);
        let reading = p100_read_board_power(&mut io, &mut transport, &layout, 100).unwrap();
        assert_eq!(reading.total_mw, None);
        assert_eq!(
            io.seen_regs,
            std::vec![0xfe, 0xff, 0x00, 0x01, 0x02, 0x05, 0x06]
        );
    }

    #[test]
    fn p100_board_power_follows_the_layout_sensor_address() {
        // Both inputs on the second sensor: IDs, configuration and voltage registers all come
        // from 0x82, still in the seven-RPC path.
        let mut layout = p100_layout();
        layout.board[0].sensor = 1;
        layout.board[1].sensor = 1;
        layout.sensors[1].shunt_q8[0] = 0x200;
        layout.sensors[1].shunt_q8[2] = 0x100;
        let (mut io, mut transport) = ready_p100_mock();
        let reading = p100_read_board_power(&mut io, &mut transport, &layout, 100).unwrap();
        let total = reading.total_mw.unwrap();
        assert!(total.abs_diff(60_654) <= 2, "{total}");
        assert_eq!(io.requests.len(), 7);
        assert_eq!(
            io.seen_regs,
            std::vec![0xfe, 0xff, 0x00, 0x01, 0x02, 0x05, 0x06]
        );
        for request in &io.requests {
            assert_eq!(u16::from_le_bytes([request[0x10], request[0x11]]), 0x82);
        }
    }

    #[test]
    fn p100_board_power_rejects_a_split_sensor_layout_before_any_rpc() {
        let mut layout = p100_layout();
        layout.board[1].sensor = 1;
        layout.sensors[1].shunt_q8[2] = 0x100;
        let (mut io, mut transport) = ready_p100_mock();
        assert_eq!(
            p100_read_board_power(&mut io, &mut transport, &layout, 100),
            Err(I2cError::InvalidSample)
        );
        assert!(io.requests.is_empty());
    }

    #[test]
    fn p100_board_power_rejects_ffff_and_a_bad_layout_as_invalid_sample() {
        let layout = p100_layout();
        let (mut io, mut transport) = ready_p100_mock();
        io.custom_reply = Some(p100_invalid_sample_reply);
        assert_eq!(
            p100_read_board_power(&mut io, &mut transport, &layout, 100),
            Err(I2cError::InvalidSample)
        );
        // The failed input stops the sample after its first bad register.
        assert_eq!(io.seen_regs, std::vec![0xfe, 0xff, 0x00, 0x01]);

        // A board input naming sensor 2 is refused before any RPC.
        let (mut io, mut transport) = ready_p100_mock();
        let mut bad = layout;
        bad.board[0].sensor = 2;
        assert_eq!(
            p100_read_board_power(&mut io, &mut transport, &bad, 100),
            Err(I2cError::InvalidSample)
        );
        assert!(io.requests.is_empty());
        // An input index past 2 is refused before its register address is computed.
        for input in [3u8, 255] {
            let (mut io, mut transport) = ready_p100_mock();
            let mut bad = layout;
            bad.board[0].input = input;
            assert_eq!(
                p100_read_board_power(&mut io, &mut transport, &bad, 100),
                Err(I2cError::InvalidSample),
                "input={input}"
            );
            assert_eq!(io.seen_regs, std::vec![0xfe, 0xff, 0x00]);
        }
    }

    #[test]
    fn p100_board_power_refuses_a_sensor_not_converting_before_any_board_read() {
        // Power-down mode (mode 0) keeps the last conversion values: never read them.
        let layout = p100_layout();
        let (mut io, mut transport) = ready_p100_mock();
        io.custom_reply = Some(|reg| match reg {
            REG_CONFIG => 0x7120,
            _ => p100_idle_reply(reg),
        });
        assert_eq!(
            p100_read_board_power(&mut io, &mut transport, &layout, 100),
            Err(I2cError::InvalidSample)
        );
        assert_eq!(io.seen_regs, std::vec![0xfe, 0xff, 0x00]);
    }

    #[test]
    fn p100_read_board_power_with_reads_the_seven_registers_and_stops_on_an_error() {
        let layout = p100_layout();
        let mut seen = std::vec::Vec::new();
        let reading = p100_read_board_power_with(
            &mut |port, addr, reg, speed| {
                seen.push((port, addr, reg, speed));
                Ok(p100_idle_reply(reg))
            },
            &layout,
            P100_I2C_SPEED_KHZ,
        )
        .unwrap();
        assert_eq!(reading.mfg_id, MFG_ID_TI);
        assert_eq!(reading.die_id, DIE_ID_INA3221);
        assert!(reading.total_mw.unwrap().abs_diff(34_025) <= 2);
        assert_eq!(
            seen,
            std::vec![
                (2, 0x40, 0xfe, 100),
                (2, 0x40, 0xff, 100),
                (2, 0x40, 0x00, 100),
                (2, 0x40, 0x01, 100),
                (2, 0x40, 0x02, 100),
                (2, 0x40, 0x05, 100),
                (2, 0x40, 0x06, 100),
            ]
        );

        // An error from the injected reader is returned as-is and stops the sample there.
        let mut seen = std::vec::Vec::new();
        let error = p100_read_board_power_with(
            &mut |_, _, reg, _| {
                seen.push(reg);
                if reg == 0x05 {
                    Err(I2cError::Timeout)
                } else {
                    Ok(p100_idle_reply(reg))
                }
            },
            &layout,
            P100_I2C_SPEED_KHZ,
        )
        .unwrap_err();
        assert_eq!(error, I2cError::Timeout);
        assert_eq!(seen, std::vec![0xfe, 0xff, 0x00, 0x01, 0x02, 0x05]);
    }

    #[test]
    fn p100_poller_reads_and_keeps_the_last_reading_across_a_nack() {
        let layout = p100_layout();
        let (mut io, mut transport) = ready_p100_mock();
        let mut poller = P100PowerPoller::new();
        let board = match poller.poll(&mut io, &mut transport, &layout, 100) {
            P100Poll::Reading(board) => board,
            other => panic!("{other:?}"),
        };
        let mw = board.total_mw.expect("believable reading");
        assert!(mw.abs_diff(34_025) <= 2, "{mw}");
        assert_eq!(
            (poller.good(), poller.failed(), poller.consecutive()),
            (1, 0, 0)
        );
        assert_eq!(poller.last_mw(), Some(mw));
        assert_eq!(poller.last_error(), None);
        assert_eq!(poller.stop_reason(), None);

        io.fw_error = Some((0x14, 0x30));
        assert_eq!(
            poller.poll(&mut io, &mut transport, &layout, 100),
            P100Poll::Retry
        );
        assert_eq!(poller.last_error(), Some(I2cError::NoAck));
        assert_eq!(poller.last_mw(), Some(mw));
        assert_eq!(
            (poller.good(), poller.failed(), poller.consecutive()),
            (1, 1, 1)
        );
        assert_eq!(poller.stop_reason(), None);

        io.fw_error = None;
        assert_eq!(
            poller.poll(&mut io, &mut transport, &layout, 100),
            P100Poll::Reading(board)
        );
        assert_eq!(poller.last_error(), None);
        assert_eq!(
            (poller.good(), poller.failed(), poller.consecutive()),
            (2, 1, 0)
        );
    }

    #[test]
    fn p100_poller_stops_after_three_consecutive_nacks_and_clears_the_last_reading() {
        let layout = p100_layout();
        let (mut io, mut transport) = ready_p100_mock();
        let mut poller = P100PowerPoller::new();
        let mw = match poller.poll(&mut io, &mut transport, &layout, 100) {
            P100Poll::Reading(board) => board.total_mw.expect("believable reading"),
            other => panic!("{other:?}"),
        };
        io.fw_error = Some((0x14, 0x30));
        assert_eq!(
            poller.poll(&mut io, &mut transport, &layout, 100),
            P100Poll::Retry
        );
        assert_eq!(
            poller.poll(&mut io, &mut transport, &layout, 100),
            P100Poll::Retry
        );
        assert_eq!(poller.last_mw(), Some(mw));
        assert_eq!(
            poller.poll(&mut io, &mut transport, &layout, 100),
            P100Poll::Stopped(P100_STOP_NO_ACK)
        );
        assert_eq!(poller.stop_reason(), Some(P100_STOP_NO_ACK));
        assert_eq!(
            (poller.good(), poller.failed(), poller.consecutive()),
            (1, 3, 3)
        );
        assert_eq!(poller.last_mw(), None);
        let requests = io.requests.len();
        assert_eq!(
            poller.poll(&mut io, &mut transport, &layout, 100),
            P100Poll::AlreadyStopped
        );
        assert_eq!(io.requests.len(), requests);
    }

    #[test]
    fn p100_poller_stops_at_once_on_firmware_error_or_timeout() {
        let layout = p100_layout();
        for (fw_status, stop, error) in [
            (0x33, P100_STOP_TIMEOUT, I2cError::Timeout),
            (0x15, P100_STOP_BUS_ERROR, I2cError::BusError),
            (0x34, P100_STOP_BUS_ERROR, I2cError::BusError),
        ] {
            let (mut io, mut transport) = ready_p100_mock();
            let mut poller = P100PowerPoller::new();
            assert!(matches!(
                poller.poll(&mut io, &mut transport, &layout, 100),
                P100Poll::Reading(_)
            ));
            io.fw_error = Some((0x14, fw_status));
            assert_eq!(
                poller.poll(&mut io, &mut transport, &layout, 100),
                P100Poll::Stopped(stop),
                "fw_status {fw_status:#x}"
            );
            assert_eq!(poller.last_error(), Some(error));
            assert_eq!(poller.last_mw(), None);
            assert_eq!(
                (poller.good(), poller.failed(), poller.consecutive()),
                (1, 1, 1)
            );
            assert_eq!(poller.stop_reason(), Some(stop));
            let requests = io.requests.len();
            assert_eq!(
                poller.poll(&mut io, &mut transport, &layout, 100),
                P100Poll::AlreadyStopped
            );
            assert_eq!(io.requests.len(), requests);
        }
    }

    #[test]
    fn p100_poller_rejects_a_wrong_sensor_identity_and_an_implausible_bus() {
        let layout = p100_layout();
        let (mut io, mut transport) = ready_p100_mock();
        io.custom_reply = Some(p100_wrong_mfg_reply);
        let mut poller = P100PowerPoller::new();
        assert_eq!(
            poller.poll(&mut io, &mut transport, &layout, 100),
            P100Poll::Retry
        );
        assert_eq!(
            poller.poll(&mut io, &mut transport, &layout, 100),
            P100Poll::Retry
        );
        assert_eq!(
            poller.poll(&mut io, &mut transport, &layout, 100),
            P100Poll::Stopped(P100_STOP_IDENTITY)
        );
        assert_eq!(poller.last_error(), None);
        assert_eq!(poller.last_mw(), None);
        assert_eq!(io.requests.len(), 21);

        let (mut io, mut transport) = ready_p100_mock();
        io.custom_reply = Some(p100_bad_bus_reply);
        let mut poller = P100PowerPoller::new();
        assert_eq!(
            poller.poll(&mut io, &mut transport, &layout, 100),
            P100Poll::Retry
        );
        assert_eq!(
            poller.poll(&mut io, &mut transport, &layout, 100),
            P100Poll::Retry
        );
        assert_eq!(
            poller.poll(&mut io, &mut transport, &layout, 100),
            P100Poll::Stopped(P100_STOP_IMPLAUSIBLE)
        );
        assert_eq!(poller.last_error(), None);
        assert_eq!(poller.last_mw(), None);
        assert_eq!(io.requests.len(), 21);
    }

    #[test]
    fn p100_poller_counts_invalid_samples_as_sensor_failures() {
        let layout = p100_layout();
        let (mut io, mut transport) = ready_p100_mock();
        io.custom_reply = Some(p100_invalid_sample_reply);
        let mut poller = P100PowerPoller::new();
        assert_eq!(
            poller.poll(&mut io, &mut transport, &layout, 100),
            P100Poll::Retry
        );
        assert_eq!(poller.last_error(), Some(I2cError::InvalidSample));
        assert_eq!(
            poller.poll(&mut io, &mut transport, &layout, 100),
            P100Poll::Retry
        );
        assert_eq!(
            poller.poll(&mut io, &mut transport, &layout, 100),
            P100Poll::Stopped(P100_STOP_IMPLAUSIBLE)
        );
        assert_eq!(
            (poller.good(), poller.failed(), poller.consecutive()),
            (0, 3, 3)
        );
        assert_eq!(poller.last_mw(), None);
        assert_eq!(io.requests.len(), 12);
    }

    #[test]
    fn p100_poller_stops_without_sending_when_the_transport_failed() {
        let layout = p100_layout();
        let mut io = MockPmuI2c::new();
        io.custom_reply = Some(p100_idle_reply);
        let mut init_msg = [0u8; pmu_fbq::INIT_MESSAGE_BYTES];
        init_msg[0] = pmu_fbq::UNIT_INIT;
        init_msg[0x26] = 1;
        io.surface[pmu_fbq::MSGQ_OFFSET as usize
            ..pmu_fbq::MSGQ_OFFSET as usize + pmu_fbq::INIT_MESSAGE_BYTES]
            .copy_from_slice(&init_msg);
        io.msgq_head = 1;
        let mut transport = Transport::for_pascal();
        assert_ne!(transport.receive_init(&mut io), Ok(NvStatus::OK));
        assert!(transport.has_failed());
        let mut poller = P100PowerPoller::new();
        assert_eq!(
            poller.poll(&mut io, &mut transport, &layout, 100),
            P100Poll::Stopped(P100_STOP_TRANSPORT)
        );
        assert!(io.requests.is_empty());
        assert_eq!(poller.last_error(), None);
        assert_eq!(poller.stop_reason(), Some(P100_STOP_TRANSPORT));
        assert_eq!(
            poller.poll(&mut io, &mut transport, &layout, 100),
            P100Poll::AlreadyStopped
        );
        assert!(io.requests.is_empty());
    }

    #[test]
    fn p100_poller_stop_keeps_the_first_reason_and_clears_the_last_reading() {
        let layout = p100_layout();
        let (mut io, mut transport) = ready_p100_mock();
        let mut poller = P100PowerPoller::new();
        let board = match poller.poll(&mut io, &mut transport, &layout, 100) {
            P100Poll::Reading(board) => board,
            other => panic!("{other:?}"),
        };
        assert_eq!(poller.last_mw(), board.total_mw);
        assert_eq!(
            poller.stop(P100_STOP_IMPLAUSIBLE),
            P100Poll::Stopped(P100_STOP_IMPLAUSIBLE)
        );
        assert_eq!(poller.last_mw(), None);
        assert_eq!(poller.stop_reason(), Some(P100_STOP_IMPLAUSIBLE));
        assert_eq!(
            (poller.good(), poller.failed(), poller.consecutive()),
            (1, 1, 1)
        );

        // A second stop keeps the first reason and does not count another failure.
        assert_eq!(poller.stop(P100_STOP_BUS_ERROR), P100Poll::AlreadyStopped);
        assert_eq!(poller.stop_reason(), Some(P100_STOP_IMPLAUSIBLE));
        assert_eq!(
            (poller.good(), poller.failed(), poller.consecutive()),
            (1, 1, 1)
        );
        let requests = io.requests.len();
        assert_eq!(
            poller.poll(&mut io, &mut transport, &layout, 100),
            P100Poll::AlreadyStopped
        );
        assert_eq!(io.requests.len(), requests);
    }

    #[test]
    fn p100_poller_poll_with_uses_the_injected_reader_without_a_transport() {
        let layout = p100_layout();
        let mut poller = P100PowerPoller::new();
        let poll = poller.poll_with(
            |_, _, reg, _| Ok(p100_idle_reply(reg)),
            &layout,
            P100_I2C_SPEED_KHZ,
        );
        let board = match poll {
            P100Poll::Reading(board) => board,
            other => panic!("{other:?}"),
        };
        assert_eq!(poller.last_mw(), board.total_mw);
        assert_eq!(
            (poller.good(), poller.failed(), poller.consecutive()),
            (1, 0, 0)
        );

        // A reader error is classified like the RPC error of the same kind.
        let mut calls = 0u32;
        assert_eq!(
            poller.poll_with(
                |_, _, _, _| {
                    calls += 1;
                    Err(I2cError::NoAck)
                },
                &layout,
                P100_I2C_SPEED_KHZ,
            ),
            P100Poll::Retry
        );
        assert_eq!(calls, 1);
        assert_eq!(poller.last_error(), Some(I2cError::NoAck));
        assert_eq!(poller.last_mw(), board.total_mw);

        assert_eq!(
            poller.poll_with(
                |_, _, _, _| {
                    calls += 1;
                    Err(I2cError::Timeout)
                },
                &layout,
                P100_I2C_SPEED_KHZ,
            ),
            P100Poll::Stopped(P100_STOP_TIMEOUT)
        );
        assert_eq!(calls, 2);
        assert_eq!(poller.last_mw(), None);
        assert_eq!(poller.stop_reason(), Some(P100_STOP_TIMEOUT));
        assert_eq!(
            poller.poll_with(|_, _, _, _| Ok(0), &layout, P100_I2C_SPEED_KHZ),
            P100Poll::AlreadyStopped
        );
        assert_eq!(calls, 2);
    }

    #[test]
    fn i2c_error_codes_are_distinct() {
        let codes = [
            i2c_error_code(I2cError::InvalidPort),
            i2c_error_code(I2cError::BusError),
            i2c_error_code(I2cError::NoAck),
            i2c_error_code(I2cError::Timeout),
            i2c_error_code(I2cError::BusBusy),
            i2c_error_code(I2cError::InvalidSample),
        ];
        assert_eq!(codes, [1, 2, 3, 4, 5, 6]);
    }
}
