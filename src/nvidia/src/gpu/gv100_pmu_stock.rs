//! GV100 PMU voltage/frequency bring-up in the original driver's order.
//!
//! Evidence class [O]: everything in this file was observed on Tesla
//! V100-SXM2-32GB cards (VBIOS 88.00.80.00.01) running the original driver,
//! by reading the PMU command queues and BOARDOBJGRP regions of the PMU
//! surface read-only through BAR2 (`tools/gv100_pmu_seed.py`,
//! `tools/gv100_pmu_trace.py`). Nothing here is derived from another GPU
//! generation.
//!
//! What the original does, and what this module reproduces:
//!
//! 1. Twenty-two BOARDOBJGRP SET commands in a fixed order (PERF, PMGR, VOLT,
//!    THERM, CLK). The request carries only unit, class and length; the group
//!    itself is read by the PMU from the surface. The groups are specific to
//!    the card (VBIOS tables plus fused ADC calibration), so they are not
//!    built here: they come from a per-card seed captured from the original
//!    driver on that same card (`Seed`).
//! 2. Interleaved load commands (VOLT load, THERM, CLK ADC load, effective
//!    average load, PERF load).
//! 3. For every operating-point change: frequency controller off, VOLT sanity
//!    check, clock inject (four NAFLL domains plus the rail list), VOLT set,
//!    frequency controller on, PERF notification. The rail voltage for a
//!    target frequency is the lowest point of the PMU's own evaluated V/F
//!    curve (CLK class 5 status) that reaches it; the curve moves with die
//!    temperature, so the choice is re-evaluated periodically.
//!
//! A seed is only ever valid for the card it was captured on. `Seed::parse`
//! checks structure and checksum; the caller must compare the fuse fingerprint
//! with the live registers before any upload (`Seed::fingerprint`).

pub const UNIT_CLK: u8 = 0x0d;
pub const UNIT_VOLT: u8 = 0x0e;
pub const UNIT_PERF: u8 = 0x13;
pub const UNIT_THERM: u8 = 0x14;
pub const UNIT_PMGR: u8 = 0x18;

/// Request header bytes: `[1]` unit, `[2]` function, `[4]` status preset.
pub const HEADER_BYTES: usize = 0x10;
pub const STATUS_PRESET: u8 = 0x1b;
/// The runtime VFE re-init posts a fixed 0x14-byte group header: header
/// plus class at 0x10. The group data is read from its surface (the INIT
/// inline post / seed fills it). The INIT client itself requires the
/// `Group::request` inline form; W8 showed 0x14 is rejected there.
pub const GROUP_POST_BYTES: usize = 0x14;
/// Largest group buffer of the script (PERF class 0x1c read-back).
pub const REQUEST_MAX: usize = 0x434;
pub const RAIL_LIST_BYTES: usize = 0xd8;
pub const INJECT_BYTES: usize = 0xd8;
pub const NOTIFY_BYTES: usize = 0xd4;
pub const LIMITS_BYTES: usize = 0x54;
pub const LOAD_BYTES: usize = 0x20;

/// One BOARDOBJGRP the original sets: owning unit, class, where the group
/// starts in the PMU surface, how many bytes of the surface belong to it and
/// the INIT client's inline request/buffer length. The runtime VFE re-init
/// uses the fixed `GROUP_POST_BYTES` header instead.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Group {
    pub unit: u8,
    pub class: u8,
    pub surface: u32,
    pub window: u32,
    pub request: u16,
}

const fn group(unit: u8, class: u8, surface: u32, window: u32, request: u16) -> Group {
    Group {
        unit,
        class,
        surface,
        window,
        request,
    }
}

/// In the original's order.
pub const GROUPS: [Group; 22] = [
    group(UNIT_PERF, 0x1c, 0x1d_1130, 0x8410, 0x434),
    group(UNIT_PERF, 0x1b, 0x1c_0200, 0x1_0f30, 0x124),
    group(UNIT_PERF, 0x19, 0x1a_23b0, 0x1_de50, 0x1f4),
    group(UNIT_PERF, 0x1a, 0x15_a2a0, 0x4_8110, 0x124),
    group(UNIT_PMGR, 0x2a, 0x01_b6e0, 0x210, 0x24),
    group(UNIT_PMGR, 0x26, 0x01_b0d0, 0x610, 0x44),
    group(UNIT_PMGR, 0x27, 0x01_32b0, 0x7e20, 0x404),
    group(UNIT_PMGR, 0x28, 0x02_03b0, 0x3240, 0x164),
    group(UNIT_PMGR, 0x29, 0x01_bcf0, 0x46c0, 0x1f4),
    group(UNIT_VOLT, 0x13, 0x1e_4b50, 0x810, 0x54),
    group(UNIT_VOLT, 0x12, 0x1e_5770, 0xa20, 0x64),
    group(UNIT_VOLT, 0x14, 0x1e_5360, 0x410, 0x34),
    group(UNIT_THERM, 0x25, 0x03_c8c0, 0x220, 0x34),
    group(UNIT_THERM, 0x22, 0x03_c4b0, 0x410, 0x34),
    group(UNIT_THERM, 0x23, 0x03_94b0, 0x3000, 0x164),
    group(UNIT_THERM, 0x24, 0x03_cae0, 0x1250, 0xa4),
    group(UNIT_CLK, 0x01, 0x07_9d30, 0x3270, 0x1a4),
    group(UNIT_CLK, 0x02, 0x07_f3f0, 0xaf80, 0xc4),
    group(UNIT_CLK, 0x03, 0x07_9500, 0x830, 0x54),
    group(UNIT_CLK, 0x04, 0x07_ebc0, 0x830, 0x54),
    group(UNIT_CLK, 0x05, 0x08_a370, 0x1190, 0x124),
    group(UNIT_CLK, 0x06, 0x07_cfa0, 0x1c20, 0xf4),
];

/// Raw client groups the origin writes at a literal super-surface offset
/// before the unit-0x0c SET. They are not V/F seed groups: the V/F parser
/// expects `[type, 0xff/rev, class, 0]`, while these are boardobj data.
pub struct ClientGroup {
    pub surface: u32,
    pub bytes: &'static [u8],
}

pub const CLIENT_GROUPS: [ClientGroup; 2] = [
    // `_nv059935rm`: unit 0x0c, class 0, 0x410 bytes, surface 0x43a60
    // (`_nv017931rm` stores the stack arg 0x43a60 at cmd+4).
    ClientGroup {
        surface: 0x43a60,
        bytes: include_bytes!("client-43a60.bin"),
    },
    // InfoROM data at surface 0x3ba60, inside the THERM class-0x23 window.
    ClientGroup {
        surface: 0x3ba60,
        bytes: include_bytes!("client-3ba60.bin"),
    },
];

/// CLK class 5 status (the evaluated V/F curve): header the PMU reads before
/// it writes the entries, entry stride and count.
pub const VF_STATUS: u32 = 0x0b_8c50;
pub const VF_STATUS_HEADER: u32 = 0x110;
/// The part of that header the driver writes: type, class, count and mask.
pub const VF_STATUS_SEED: u32 = 0x20;
pub const VF_STATUS_STRIDE: u32 = 0xa0;
pub const VF_POINTS: u32 = 132;
/// Bytes of one status entry that carry type, time, frequency and voltage.
pub const VF_ENTRY_BYTES: usize = 0x14;
pub const VF_CLASS: u8 = 0x05;

/// One step of the original's start sequence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// `GROUPS[index]` SET.
    Group(usize),
    /// A function request: unit, function, length, and the non-zero bytes
    /// after the header as (offset, value).
    Function(u8, u8, u16, &'static [(u8, u8)]),
}

/// Sequence numbers 0x01..0x26 of the original, without the commands of other
/// units interleaved there (I2C/InfoROM 0x0c, 0x04, 0x06, PERFMON 0x11) and
/// without the two PMGR function requests, which do not set up V/F state.
/// Then sequence numbers 0x28..0x2a: the monitored equations and the two reads.
pub const START: [Step; 34] = [
    Step::Group(0),
    Step::Group(1),
    Step::Group(2),
    Step::Group(3),
    Step::Group(4),
    Step::Group(5),
    Step::Group(6),
    Step::Group(7),
    Step::Group(8),
    Step::Group(9),
    Step::Group(10),
    Step::Group(11),
    Step::Function(UNIT_VOLT, 0x03, 0x10, &[]),
    // Post 20 in the captured stock stream: VOLT func 4 (rail GET, payload
    // 0x18) sits between the LOAD and THERM func 6. The client loop's
    // class-0x24 node waits on command 21 (this GET); omitting it left the
    // class-0x24 group released too early and the INIT table unpublished.
    Step::Function(UNIT_VOLT, 0x04, 0x18, &[]),
    Step::Function(UNIT_THERM, 0x06, 0x1c, &[]),
    Step::Function(
        UNIT_THERM,
        0x03,
        0x14,
        &[(0x10, 0x6c), (0x11, 0x18), (0x12, 0x04)],
    ),
    Step::Group(12),
    Step::Group(13),
    Step::Group(14),
    Step::Group(15),
    Step::Function(UNIT_THERM, 0x0a, 0x14, &[(0x10, 0x01)]),
    Step::Function(UNIT_THERM, 0x04, 0x14, &[(0x10, 0x01)]),
    Step::Group(16),
    Step::Group(17),
    Step::Group(18),
    Step::Group(19),
    Step::Group(20),
    Step::Function(UNIT_CLK, 0x0a, 0x20, &[(0x10, 0x02), (0x14, 0x18)]),
    Step::Function(UNIT_CLK, 0x0a, 0x20, &[(0x10, 0x04), (0x14, 0x04)]),
    Step::Group(21),
    Step::Function(UNIT_PERF, 0x02, 0x14, &[(0x10, 0x01)]),
    // The three voltage equations the limits read returns (mask 7): the rail's
    // reliability ceiling, its minimum and its over-voltage limit. The PMU
    // exits in the limits handler when this set was not defined first.
    Step::Function(
        UNIT_PERF,
        0x0d,
        0x214,
        &[
            (0x10, 0x07),
            (0x17, 0x02),
            (0x34, 0x03),
            (0x37, 0x02),
            (0x54, 0x02),
            (0x57, 0x02),
        ],
    ),
    // The two reads the original makes before its first change; their replies
    // are the inputs of `VfSelect` and `Limits`.
    Step::Function(UNIT_PERF, 0x0e, LIMITS_BYTES as u16, &[(0x50, 0x07)]),
    Step::Function(UNIT_CLK, 0x00, 0x124, &[(0x10, VF_CLASS), (0x11, 0x01)]),
];

fn header(out: &mut [u8], unit: u8, function: u8) -> bool {
    if out.len() < HEADER_BYTES {
        return false;
    }
    // Byte stores the compiler must not turn into a memset call (kernel object).
    let zero = core::hint::black_box(0u8);
    for byte in out.iter_mut() {
        *byte = core::hint::black_box(zero);
    }
    out[1] = unit;
    out[2] = function;
    out[4] = STATUS_PRESET;
    true
}

fn put32(out: &mut [u8], offset: usize, value: u32) {
    out[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

fn get32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ])
}

/// Fill `out` with a step's request and return its length.
pub fn step_request(step: Step, out: &mut [u8]) -> Option<usize> {
    match step {
        Step::Group(index) => {
            let g = GROUPS.get(index)?;
            let len = usize::from(g.request);
            let out = out.get_mut(..len)?;
            if !header(out, g.unit, 0) {
                return None;
            }
            out[0x10] = g.class;
            Some(len)
        }
        Step::Function(unit, function, len, bytes) => {
            let len = usize::from(len);
            let out = out.get_mut(..len)?;
            if !header(out, unit, function) {
                return None;
            }
            for &(offset, value) in bytes {
                *out.get_mut(usize::from(offset))? = value;
            }
            Some(len)
        }
    }
}

/// The runtime VFE re-init form: a `Group` is the fixed 0x14-byte header
/// (unit, function 0, status preset, class at 0x10) and the PMU reads the
/// group data from its surface. Functions are unchanged.
pub fn step_request_runtime(step: Step, out: &mut [u8]) -> Option<usize> {
    match step {
        Step::Group(index) => {
            let g = GROUPS.get(index)?;
            let len = GROUP_POST_BYTES;
            let out = out.get_mut(..len)?;
            if !header(out, g.unit, 0) {
                return None;
            }
            out[0x10] = g.class;
            Some(len)
        }
        other => step_request(other, out),
    }
}

/// CLK load, frequency controller feature: `on` is the original's action 2
/// after a change, off its action 0 before one. Mask 4 is the controller the
/// original toggles on this board.
pub fn controller_request(out: &mut [u8], on: bool) -> Option<usize> {
    let out = out.get_mut(..LOAD_BYTES)?;
    if !header(out, UNIT_CLK, 0x0a) {
        return None;
    }
    out[0x10] = 0x03;
    out[0x14] = if on { 0x02 } else { 0x00 };
    out[0x1c] = 0x04;
    Some(LOAD_BYTES)
}

/// VOLT sanity check (function 5) or set (function 2) for the single LOGIC
/// rail: client 1, one rail, index 0, target and noise-unaware minimum; the
/// seven unused rail slots carry index 0xff.
pub fn rail_request(out: &mut [u8], set: bool, voltage_uv: u32, floor_uv: u32) -> Option<usize> {
    let out = out.get_mut(..RAIL_LIST_BYTES)?;
    if !header(out, UNIT_VOLT, if set { 0x02 } else { 0x05 }) {
        return None;
    }
    out[0x10] = 1;
    out[0x14] = 1;
    put32(out, 0x1c, voltage_uv);
    put32(out, 0x20, floor_uv);
    let mut slot = 0x30;
    while slot < RAIL_LIST_BYTES {
        out[slot] = 0xff;
        slot += 0x18;
    }
    Some(RAIL_LIST_BYTES)
}

pub const DOMAIN_GPC: u32 = 0x0000_0001;
/// The three NAFLL domains that follow the GPC clock, with the percentage of
/// the selected V/F point's frequency the original gives each.
pub const FOLLOWERS: [(u32, u32); 3] = [(0x0000_0002, 95), (0x0000_0004, 93), (0x0010_0000, 90)];
/// NAFLL frequency step and the lowest frequency the original requests for a
/// follower.
pub const NAFLL_STEP_KHZ: u32 = 7_500;
pub const FOLLOWER_FLOOR_KHZ: u32 = 555_000;

/// The operating point of one change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Change {
    pub voltage_uv: u32,
    pub floor_uv: u32,
    /// GPC first, then `FOLLOWERS` order.
    pub clocks_khz: [u32; 4],
}

/// Clock inject (CLK function 0xb): four domains, then the rail list.
pub fn inject_request(out: &mut [u8], change: &Change) -> Option<usize> {
    let out = out.get_mut(..INJECT_BYTES)?;
    if !header(out, UNIT_CLK, 0x0b) {
        return None;
    }
    out[0x10] = 4;
    put32(out, 0x14, DOMAIN_GPC);
    put32(out, 0x18, change.clocks_khz[0]);
    for (index, &(domain, _)) in FOLLOWERS.iter().enumerate() {
        let at = 0x20 + index * 0xc;
        put32(out, at, domain);
        put32(out, at + 4, change.clocks_khz[index + 1]);
    }
    out[0xa4] = 1;
    put32(out, 0xac, change.voltage_uv);
    put32(out, 0xb0, change.floor_uv);
    Some(INJECT_BYTES)
}

/// The fixed (PLL) domains of the PERF notification as the original reports
/// them on this board: memory clock, then 540, 540 and 810 MHz.
pub const NOTIFY_FIXED_KHZ: [u32; 4] = [877_000, 540_000, 540_000, 810_000];

/// PERF function 0xa after a change: eight domain frequencies.
pub fn notify_request(out: &mut [u8], change: &Change) -> Option<usize> {
    let out = out.get_mut(..NOTIFY_BYTES)?;
    if !header(out, UNIT_PERF, 0x0a) {
        return None;
    }
    out[0] = 0x03;
    let c = change.clocks_khz;
    let f = NOTIFY_FIXED_KHZ;
    for (slot, khz) in [c[0], c[1], f[0], c[2], f[1], c[3], f[2], f[3]]
        .into_iter()
        .enumerate()
    {
        put32(out, 0x14 + slot * 0xc, khz);
    }
    out[0x74] = 0x03;
    Some(NOTIFY_BYTES)
}

/// Reply of PERF function 0xe.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// Highest LOGIC rail voltage the PMU's reliability equation allows now.
    pub ceiling_uv: u32,
    pub minimum_uv: u32,
}

pub fn parse_limits(reply: &[u8]) -> Option<Limits> {
    if reply.len() < LIMITS_BYTES {
        return None;
    }
    let limits = Limits {
        ceiling_uv: get32(reply, 0x10),
        minimum_uv: get32(reply, 0x14),
    };
    // The observed ceiling is 1,068,750 uV; anything outside the device's own
    // 300..1300 mV range is not a reply.
    ((800_000..=1_300_000).contains(&limits.ceiling_uv)
        && (300_000..limits.ceiling_uv).contains(&limits.minimum_uv))
    .then_some(limits)
}

/// Streaming selection over the 132 CLK class 5 status entries, so the curve
/// never has to sit on a kernel stack.
#[derive(Clone, Copy, Debug)]
pub struct VfSelect {
    target_mhz: u32,
    ceiling_uv: u32,
    seen: u32,
    order: bool,
    last_uv: u32,
    last_mhz: u32,
    best: Option<(u32, u32)>,
    top: Option<(u32, u32)>,
    fixed_uv: u32,
}

/// Why a curve was not usable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CurveError {
    /// Not 128 NAFLL points on the 6.25 mV grid in rising order.
    Shape,
    /// No point at or below the voltage ceiling reaches any frequency.
    Empty,
}

pub const NAFLL_POINTS: u32 = 128;
pub const GRID_BASE_UV: u32 = 450_000;
pub const GRID_STEP_UV: u32 = 6_250;
const KIND_NAFLL: u32 = 3;
const KIND_FIXED: u32 = 2;

impl VfSelect {
    pub fn new(target_khz: u32, ceiling_uv: u32) -> Self {
        Self {
            target_mhz: target_khz / 1000,
            ceiling_uv,
            seen: 0,
            order: true,
            last_uv: 0,
            last_mhz: 0,
            best: None,
            top: None,
            fixed_uv: 0,
        }
    }

    /// Feed entry `index` (the first `VF_ENTRY_BYTES` of its status record).
    pub fn feed(&mut self, index: u32, entry: &[u8]) {
        if entry.len() < VF_ENTRY_BYTES {
            self.order = false;
            return;
        }
        let kind = get32(entry, 0);
        let mhz = get32(entry, 0xc);
        let uv = get32(entry, 0x10);
        if index < NAFLL_POINTS {
            let expected = GRID_BASE_UV + index * GRID_STEP_UV;
            // The curve is non-decreasing in frequency along the grid.
            if kind != KIND_NAFLL
                || uv != expected
                || mhz < self.last_mhz
                || mhz == 0
                || mhz > 2_000
            {
                self.order = false;
            }
            self.last_uv = uv;
            self.last_mhz = mhz;
            self.seen += 1;
            if uv <= self.ceiling_uv {
                self.top = Some((uv, mhz));
                if self.best.is_none() && mhz >= self.target_mhz {
                    self.best = Some((uv, mhz));
                }
            }
        } else if kind == KIND_FIXED && (mhz == 877 || mhz == 810) {
            // The two fixed domains that run at their table frequency.
            if !(300_000..=1_300_000).contains(&uv) {
                self.order = false;
            }
            self.fixed_uv = self.fixed_uv.max(uv);
        }
    }

    /// The change for the target, or for the highest frequency the ceiling
    /// allows when the target is out of reach.
    pub fn finish(&self) -> Result<Change, CurveError> {
        if !self.order || self.seen != NAFLL_POINTS || self.fixed_uv == 0 {
            return Err(CurveError::Shape);
        }
        let (uv, point_mhz, gpc_khz) = match (self.best, self.top) {
            (Some((uv, mhz)), _) => (uv, mhz, self.target_mhz * 1000),
            (None, Some((uv, mhz))) => (uv, mhz, grid_khz(mhz)),
            (None, None) => return Err(CurveError::Empty),
        };
        // A low target (idle) still needs the rail the fixed domains need.
        let uv = uv.max(self.fixed_uv);
        let point_khz = grid_khz(point_mhz);
        let mut clocks_khz = [gpc_khz / NAFLL_STEP_KHZ * NAFLL_STEP_KHZ; 4];
        for (index, &(_, percent)) in FOLLOWERS.iter().enumerate() {
            let steps = u64::from(point_khz) * u64::from(percent) / 100 / u64::from(NAFLL_STEP_KHZ);
            let khz = (steps as u32 * NAFLL_STEP_KHZ) / 1000 * 1000;
            clocks_khz[index + 1] = khz.max(FOLLOWER_FLOOR_KHZ);
        }
        Ok(Change {
            voltage_uv: uv,
            floor_uv: self.fixed_uv,
            clocks_khz,
        })
    }
}

/// The status reports whole MHz of a 7.5 MHz grid frequency.
fn grid_khz(mhz: u32) -> u32 {
    (mhz * 1000 + NAFLL_STEP_KHZ / 2) / NAFLL_STEP_KHZ * NAFLL_STEP_KHZ
}

/// LOGIC rail voltage of a PWM duty at period 160 (300 mV base, 1 V range).
pub fn duty_uv(period: u32, duty: u32) -> Option<u32> {
    (period == 160 && duty <= 160).then(|| 300_000 + duty * GRID_STEP_UV)
}

/// Whether a rail read back after a change is the one that was asked for.
/// The PMU's frequency controller trims the rail around the request by a few
/// grid steps in either direction: one step below was read back twice within
/// a day on two cards, right after a change every command of which the PMU
/// had accepted.
pub fn rail_follows(requested_uv: u32, rail_uv: u32) -> bool {
    let slack = 4 * GRID_STEP_UV;
    rail_uv >= requested_uv.saturating_sub(slack) && rail_uv <= requested_uv.saturating_add(slack)
}

/// When a newly planned operating point replaces the applied one.
///
/// The curve moves with die temperature, and a card that sits between two
/// grid points is planned onto one and then the other from one evaluation to
/// the next: at the voltage ceiling that was a rail and clock change every
/// second. A plan is followed once it has been the plan `settle` evaluations
/// in a row. A point the operator asked for is followed at once.
#[derive(Clone, Copy, Debug, Default)]
pub struct Settle {
    pending: Option<Change>,
    seen: u32,
}

impl Settle {
    pub const fn new() -> Self {
        Self {
            pending: None,
            seen: 0,
        }
    }

    /// `true` when `planned` is to be applied now.
    pub fn follow(&mut self, applied: &Change, planned: &Change, settle: u32, asked: bool) -> bool {
        if planned == applied {
            *self = Self::new();
            return false;
        }
        if asked {
            *self = Self::new();
            return true;
        }
        if self.pending.as_ref() == Some(planned) {
            self.seen = self.seen.saturating_add(1);
        } else {
            self.pending = Some(*planned);
            self.seen = 1;
        }
        if self.seen >= settle.max(1) {
            *self = Self::new();
            true
        } else {
            false
        }
    }
}

pub const SEED_MAGIC: [u8; 8] = *b"NVRSPSD1";
pub const SEED_VERSION: u32 = 1;
const SEED_HEADER: usize = 28;
pub const FINGERPRINT_MAX: usize = 16;
const REGION_MAX: usize = 96;

/// The fuse registers a seed is bound to: the seven ADC calibration words the
/// original turns into CLK class 3, and the two that select the NAFLL grid.
pub const FINGERPRINT_REGISTERS: [u32; 9] = [
    0x02_1650, 0x02_1654, 0x02_1658, 0x02_165c, 0x02_1660, 0x02_1664, 0x02_1668, 0x02_162c,
    0x02_164c,
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SeedError {
    Truncated,
    Magic,
    Version,
    Checksum,
    Table,
    /// A region is not inside a group window, or regions overlap.
    Region,
    /// A group of `GROUPS` has no header in the seed.
    Missing(u8),
}

/// A validated seed. Layout, little endian: magic, version, size, FNV-1a of
/// everything after the checksum word, fingerprint count, region count,
/// fingerprint pairs (register, value), region pairs (surface offset, bytes),
/// then the region bytes back to back, each padded to four bytes.
#[derive(Clone, Copy, Debug)]
pub struct Seed<'a> {
    bytes: &'a [u8],
    fingerprints: usize,
    regions: usize,
    data: usize,
}

pub fn fnv1a(bytes: &[u8]) -> u32 {
    let mut hash = 0x811c_9dc5u32;
    for &byte in bytes {
        hash = (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193);
    }
    hash
}

fn window(offset: u32, len: u32) -> Option<usize> {
    let end = offset.checked_add(len)?;
    if offset >= VF_STATUS && end <= VF_STATUS + VF_STATUS_SEED {
        return Some(GROUPS.len());
    }
    GROUPS
        .iter()
        .position(|g| offset >= g.surface && end <= g.surface + g.window)
}

impl<'a> Seed<'a> {
    pub fn parse(bytes: &'a [u8]) -> Result<Self, SeedError> {
        if bytes.len() < SEED_HEADER {
            return Err(SeedError::Truncated);
        }
        for (index, &expected) in SEED_MAGIC.iter().enumerate() {
            if core::hint::black_box(bytes[index]) != expected {
                return Err(SeedError::Magic);
            }
        }
        if get32(bytes, 8) != SEED_VERSION {
            return Err(SeedError::Version);
        }
        if get32(bytes, 12) as usize != bytes.len() {
            return Err(SeedError::Truncated);
        }
        if get32(bytes, 16) != fnv1a(&bytes[20..]) {
            return Err(SeedError::Checksum);
        }
        let fingerprints = get32(bytes, 20) as usize;
        let regions = get32(bytes, 24) as usize;
        if fingerprints != FINGERPRINT_REGISTERS.len() || regions == 0 || regions > REGION_MAX {
            return Err(SeedError::Table);
        }
        let data = SEED_HEADER + fingerprints * 8 + regions * 8;
        if data > bytes.len() {
            return Err(SeedError::Truncated);
        }
        let seed = Self {
            bytes,
            fingerprints,
            regions,
            data,
        };
        for (index, &register) in FINGERPRINT_REGISTERS.iter().enumerate() {
            if get32(bytes, SEED_HEADER + index * 8) != register {
                return Err(SeedError::Table);
            }
        }
        let mut at = data;
        let mut previous_end = 0u32;
        let mut present = 0u32;
        for index in 0..regions {
            let (offset, len) = seed.region_entry(index);
            if len == 0 || offset & 3 != 0 || offset < previous_end {
                return Err(SeedError::Region);
            }
            let group = window(offset, len).ok_or(SeedError::Region)?;
            let padded = (len as usize + 3) & !3;
            let end = at.checked_add(padded).ok_or(SeedError::Truncated)?;
            if end > bytes.len() {
                return Err(SeedError::Truncated);
            }
            // The first region of a group starts at its header: type, 0xff or a
            // revision, class, zero.
            let starts = if group < GROUPS.len() {
                GROUPS[group].surface
            } else {
                VF_STATUS
            };
            let class = if group < GROUPS.len() {
                GROUPS[group].class
            } else {
                VF_CLASS
            };
            if offset == starts {
                if len < 4 || bytes[at + 2] != class || bytes[at + 3] != 0 {
                    return Err(SeedError::Region);
                }
                present |= 1 << group;
            }
            previous_end = offset + len;
            at = end;
        }
        if at != bytes.len() {
            return Err(SeedError::Truncated);
        }
        for (index, g) in GROUPS.iter().enumerate() {
            if present & (1 << index) == 0 {
                return Err(SeedError::Missing(g.class));
            }
        }
        if present & (1 << GROUPS.len()) == 0 {
            return Err(SeedError::Missing(VF_CLASS));
        }
        Ok(seed)
    }

    fn region_entry(&self, index: usize) -> (u32, u32) {
        let at = SEED_HEADER + self.fingerprints * 8 + index * 8;
        (get32(self.bytes, at), get32(self.bytes, at + 4))
    }

    pub fn regions(&self) -> usize {
        self.regions
    }

    /// Region `index`: surface offset and bytes.
    pub fn region(&self, index: usize) -> Option<(u32, &'a [u8])> {
        if index >= self.regions {
            return None;
        }
        let mut at = self.data;
        for earlier in 0..index {
            at += (self.region_entry(earlier).1 as usize + 3) & !3;
        }
        let (offset, len) = self.region_entry(index);
        Some((offset, &self.bytes[at..at + len as usize]))
    }

    /// The value the seed recorded for fingerprint register `index`.
    pub fn fingerprint(&self, index: usize) -> Option<(u32, u32)> {
        (index < self.fingerprints).then(|| {
            let at = SEED_HEADER + index * 8;
            (get32(self.bytes, at), get32(self.bytes, at + 4))
        })
    }
}

#[cfg(test)]
#[path = "gv100_pmu_stock_tests.rs"]
mod tests;

/// A stock first-open INIT client request, captured from the origin driver
/// through VFIO on this card. `request` and `scratch` are the two parts of
/// the element the origin builds; the I2C command the origin also rejects
/// (unit 0x06 function 1, status 0x56) is omitted.
#[derive(Clone, Copy, Debug)]
pub struct RawRequest {
    pub high: bool,
    pub request: &'static [u8],
    pub scratch: &'static [u8],
}

pub const INTERLEAVED: [RawRequest; 6] = [
    RawRequest {
        high: false,
        request: &[
            0x00, 0x0c, 0x00, 0x00, 0x1b, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        ],
        scratch: &[
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00,
        ],
    },
    RawRequest {
        high: false,
        request: &[
            0x00, 0x0c, 0x01, 0x00, 0x1b, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x04, 0x00, 0x00, 0xc0, 0x04, 0x00,
        ],
        scratch: &[],
    },
    RawRequest {
        high: true,
        request: &[
            0x00, 0x06, 0x20, 0x00, 0x1b, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        ],
        scratch: &[],
    },
    RawRequest {
        high: false,
        request: &[
            0x00, 0x04, 0x00, 0x00, 0x1b, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x80, 0x20, 0x04, 0x00, 0x00, 0x00, 0x00,
            0xd0, 0x19, 0x00, 0x20, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x80, 0x07,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x80, 0x07, 0x00, 0x00,
            0x00, 0x12, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        ],
        scratch: &[],
    },
    RawRequest {
        high: false,
        request: &[
            0x02, 0x11, 0x00, 0x00, 0x1b, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00,
        ],
        scratch: &[
            0x58, 0x8c, 0x02, 0x00, 0x0f, 0x00, 0x11, 0x09, 0x00, 0x01, 0x20, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x03, 0x01, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x04, 0x00, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x05, 0x01, 0x80, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x06, 0x01,
            0x10, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x07, 0x01, 0x00, 0x01,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xff, 0x00, 0x02, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xff, 0x00, 0x40, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        ],
    },
    RawRequest {
        high: false,
        request: &[
            0x00, 0x18, 0x04, 0x00, 0x1b, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x20, 0x04, 0x00, 0x5d, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x0b, 0x17, 0x00, 0x0b, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x0c, 0x00, 0x00, 0x0c, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x0b, 0x00, 0x00, 0x0e, 0x15, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00,
        ],
        scratch: &[],
    },
];

/// PERF class 0x19 load that the origin posts after PERF 2 and before the
/// equations read (unit 0x13 function 0, class 0x19, flag byte 0x11 = 1).
pub const PERF_CLASS19: &[u8] = &[
    0x00, 0x13, 0x00, 0x00, 0x1b, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x19, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00,
];
