//! Native DisplayPort outputs of a Pascal board: which ones this driver can light, the link
//! bring-up before the Core attaches the head, the supervisor-2 clock work, and the way off.
//! The logic is `nv_rs_core::gpu::gp10x_dp_bringup`; this file gives it the board's VBIOS, the
//! BAR0 and the AUX pad.
//!
//! Every entry point runs under the RM API lock, like the rest of `evo_display`.

use crate::devinit_bringup::HeapBuf;
use crate::evo_display::{delay_us, display_note, rd32, wr32, EvoPciBar0};
use core::ffi::c_void;
use core::ptr;
use nv_rs_core::gpu::display_outputs::{BoardDisplayInfo, DisplayOutput};
use nv_rs_core::gpu::dp_link_train::TrainError;
use nv_rs_core::gpu::evo_v0205::gp10x_vpll_coeffs;
use nv_rs_core::gpu::gp10x_aux::AuxPad;
use nv_rs_core::gpu::gp10x_dp_bringup::{extinguish, light, DpScripts, HeadTransport, LightError};
use nv_rs_core::gpu::gp10x_dp_drive::{output_hashes, DpDriveLuts, DpInfoTable, DpOutput};
use nv_rs_core::gpu::gp10x_dp_script::{self, RegisterScript, ScriptTables, Target};
use nv_rs_core::gpu::gp10x_sor_bringup::{sor_power_up, G_POWER_POLL};
use nv_rs_core::gpu::gp10x_sor_dp_link::Gp10xDpLink;

/// VBIOS bytes read for the DP tables and scripts: every pointer to them is 16-bit.
const ROM_BYTES: usize = 0x1_0000;
/// The BAR0 window onto the VBIOS PROM.
const PROM: u32 = 0x30_0000;
/// DCB connector type of an internal (eDP) panel, which needs a panel power sequence.
const CONNECTOR_INTERNAL_DP: u8 = 0x47;

/// `OR_GET_INFO` / Core SOR protocols of a DP link (`NV987D_SOR_SET_CONTROL_PROTOCOL_DP_A/B`).
const PROTO_DP_A: u32 = 8;
const PROTO_DP_B: u32 = 9;

const EINVAL: i32 = -22;
const EIO: i32 = -5;
const EOPNOTSUPP: i32 = -95;

/// `true` for the Core SOR protocols of a DP link.
pub(crate) const fn is_dp_proto(proto: u32) -> bool {
    matches!(proto, PROTO_DP_A | PROTO_DP_B)
}

/// Drive levels of the output being trained; used only under the RM API lock.
static mut DP_LUTS: DpDriveLuts = DpDriveLuts::EMPTY;

/// A board VBIOS image and its BIT directory.
pub(crate) struct Rom {
    buf: HeapBuf,
    bit: u32,
}

impl Rom {
    /// Reads the VBIOS through the PROM window, like the DCB (`read_prom_dcb_board_info_into`).
    ///
    /// # Safety
    /// `pci` is a live device whose BAR0 is mapped.
    pub(crate) unsafe fn read(pci: *mut c_void) -> Option<Self> {
        let mut buf = HeapBuf::alloc(ROM_BYTES)?;
        let bytes = buf.as_mut_slice();
        let mut i = 0usize;
        while i + 4 <= bytes.len() {
            // SAFETY: the caller's `pci`; the PROM window is in BAR0 on every Pascal.
            let w = unsafe { rd32(pci, PROM + i as u32) };
            nv_rs_core::le::idx::put_u32(bytes, i, w);
            i += 4;
        }
        let bit = nv_rs_core::gpu::rom_bit::locate_validated(buf.as_slice())? as u32;
        Some(Self { buf, bit })
    }

    pub(crate) fn bytes(&self) -> &[u8] {
        self.buf.as_slice()
    }

    pub(crate) fn dp_table(&self) -> Option<DpInfoTable> {
        DpInfoTable::find(self.bytes(), self.bit).ok().flatten()
    }
}

/// One native DP output of the board, wired to a SOR and a head.
struct Output {
    entry: DisplayOutput,
    port: u32,
    pad_macro: u32,
    hashes: (u16, u16),
}

impl Output {
    fn of(board: &BoardDisplayInfo, idx: usize) -> Option<Self> {
        let entry = board.outputs.get(idx)?;
        let internal = entry.connector.is_some_and(|c| c.connector_type == CONNECTOR_INTERNAL_DP);
        if !entry.is_dp() || internal || entry.entry.or_mask == 0 {
            return None;
        }
        Some(Self {
            port: u32::from(board.aux_port_for_output(idx)?),
            pad_macro: entry.entry.or_mask.trailing_zeros(),
            hashes: output_hashes(&entry.entry),
            entry,
        })
    }

    fn link_b(&self) -> bool {
        self.entry.entry.sor_link_mask == 2
    }

    fn proto(&self) -> u8 {
        (if self.link_b() { PROTO_DP_B } else { PROTO_DP_A }) as u8
    }

    fn target(&self, head: u32, sor: u32) -> Target {
        Target { head, sor, link_b: self.link_b(), internal: false }
    }

    /// The output's DP info table record and scripts, checked for `target`.
    fn scripts(&self, rom: &Rom, target: &Target) -> Option<(DpInfoTable, DpOutput, DpScripts)> {
        let table = rom.dp_table()?;
        let (_, record) = table.find_output(rom.bytes(), self.hashes.0, self.hashes.1)?;
        let tables = ScriptTables::find(rom.bytes(), rom.bit).ok()?;
        let scripts = DpScripts::load(rom.bytes(), tables, &record).ok()?;
        scripts.check_all(rom.bytes(), target).ok()?;
        Some((table, record, scripts))
    }
}

/// The DP outputs (bit per output) whose scripts this driver knows how to run.
///
/// # Safety
/// `pci` is a live Pascal device whose BAR0 is mapped.
pub(crate) unsafe fn lightable_outputs(pci: *mut c_void, board: &BoardDisplayInfo) -> u32 {
    // SAFETY: the caller's `pci`.
    let Some(rom) = (unsafe { Rom::read(pci) }) else {
        return 0;
    };
    let mut mask = 0u32;
    let mut i = 0usize;
    while i < board.outputs.output_count() && i < 32 {
        if let Some(out) = Output::of(board, i) {
            // The checks do not depend on the head and SOR beyond their range.
            if out.scripts(&rom, &out.target(0, 0)).is_some() {
                mask |= 1 << i;
            }
        }
        i += 1;
    }
    mask
}

/// The head mode a link is brought up for.
#[derive(Clone, Copy)]
pub(crate) struct Mode {
    pub(crate) pclk_khz: u32,
    pub(crate) hactive: u32,
    pub(crate) htotal: u32,
}

/// The supervisor-2 clock work of a DP head: the VPLL and the board's clock script, which copies
/// the link's control word to the head.
pub(crate) struct ClockWork {
    rom: Rom,
    tables: ScriptTables,
    script: Option<usize>,
    target: Target,
    coeffs: (u32, u32),
}

impl ClockWork {
    /// Reads and checks everything [`ClockWork::run`] needs, so that nothing can be refused once
    /// the Core update is under way.
    ///
    /// # Safety
    /// `pci` is a live Pascal device whose BAR0 is mapped.
    pub(crate) unsafe fn prepare(
        pci: *mut c_void,
        board: &BoardDisplayInfo,
        idx: usize,
        head: u32,
        sor: u32,
        pclk_khz: u32,
    ) -> Result<Self, i32> {
        let out = Output::of(board, idx).ok_or(EOPNOTSUPP)?;
        // SAFETY: the caller's `pci`.
        let rom = unsafe { Rom::read(pci) }.ok_or(EIO)?;
        Self::from_rom(rom, &out, out.target(head, sor), pclk_khz)
    }

    fn from_rom(rom: Rom, out: &Output, target: Target, pclk_khz: u32) -> Result<Self, i32> {
        let coeffs = gp10x_vpll_coeffs(pclk_khz).ok_or(EINVAL)?;
        let tables = ScriptTables::find(rom.bytes(), rom.bit).map_err(|_| EOPNOTSUPP)?;
        let (th, mh) = out.hashes;
        let script = tables
            .clock_script(rom.bytes(), th, mh, out.proto(), pclk_khz)
            .map_err(|_| EOPNOTSUPP)?;
        if let Some(s) = script {
            gp10x_dp_script::check(rom.bytes(), &tables, s, &target, false)
                .map_err(|_| EOPNOTSUPP)?;
        }
        Ok(Self { rom, tables, script, target, coeffs })
    }

    /// Runs in supervisor 2.
    ///
    /// # Safety
    /// `pci` is the device [`ClockWork::prepare`] read, with supervisor 2 pending.
    pub(crate) unsafe fn run(&self, pci: *mut c_void) -> Result<(), i32> {
        // SAFETY: the caller's `pci`.
        unsafe { program_pascal_vpll(pci, self.target.head, self.coeffs) };
        let Some(script) = self.script else {
            return Ok(());
        };
        let mut io = EvoPciBar0 { pci };
        let mut regs = RegisterScript { regs: &mut io, delay: delay_us };
        gp10x_dp_script::run(&mut regs, self.rom.bytes(), &self.tables, script, &self.target)
            .map_err(|_| EIO)
    }
}

/// Head `head`'s pixel clock in supervisor 2, in the order of a stock 580.196.07 Quadro P400
/// trace (`[T]`): the head's interrupt words, then SDM, coefficients and the CFG2 SDM enables.
///
/// # Safety
/// `pci` is a live Pascal device whose BAR0 is mapped, with supervisor 2 pending.
pub(crate) unsafe fn program_pascal_vpll(
    pci: *mut c_void,
    head: u32,
    (coeff, sdm): (u32, u32),
) {
    let hb = head * 0x800;
    // SAFETY: the caller's `pci`; all registers are in the display block.
    unsafe {
        wr32(pci, 0x6100bc + hb, 0x0033_3f85);
        wr32(pci, 0x6100c0 + hb, rd32(pci, 0x6100c0 + hb) | 0x5);
        // 0x610044 + head, 0x62c03c + head, 0x62c064 + head and 0x62502c are NOT written: stock
        // programs mode-dependent isochronous/fetch values there (P400: 0x47/0x287/0x17 at 148.5 MHz,
        // 0x3a/0x1fe/0x15 at 135 MHz, ...). Copying the 1080p constants made 119/135/146.25 MHz
        // flicker; nouveau leaves them at their reset values.
        wr32(pci, 0xe90c, rd32(pci, 0xe90c) | 0x0800_0000);
        wr32(pci, 0x614150 + hb, sdm);
        wr32(pci, 0x614144 + hb, coeff);
        wr32(pci, 0x61414c + hb, rd32(pci, 0x61414c + hb) | 0x900);
    }
}

/// Bring-up notes, value = SOR in bits 31:28 and what is said below.
/// Trained: rate code in 7:0, lanes in 11:8, attempts in 15:12.
const NOTE_TRAINED: u32 = 0x4556_0070;
/// Not trained: the step in 27:16 ([`failure`]), a status or detail in 15:0.
const NOTE_FAILED: u32 = 0x4556_0071;
/// Link off: 1 when it was on.
const NOTE_OFF: u32 = 0x4556_0072;

/// `(step, detail, errno)` of a failed bring-up for the log.
fn failure(e: LightError) -> (u32, u32, i32) {
    match e {
        LightError::Script(_) => (1, 0, EOPNOTSUPP),
        LightError::Train(TrainError::Hw(s)) => (2, s.0 & 0xffff, EIO),
        LightError::Train(TrainError::BadCaps) => (3, 0, EIO),
        LightError::Train(TrainError::ModeTooLarge) => (4, 0, EINVAL),
        LightError::Train(_) => (5, 0, EIO),
    }
}

/// Lights the link of DP output `idx` on `sor` for `mode` on `head` and sets up the head's side
/// of it. The head must not be attached to the SOR yet; the Core update that attaches it follows.
/// Returns 0 or a negative errno, after which the link is off.
///
/// # Safety
/// `pci` is a live Pascal device whose BAR0 is mapped, and the caller holds the RM API lock.
pub(crate) unsafe fn bring_up(
    pci: *mut c_void,
    board: &BoardDisplayInfo,
    idx: usize,
    head: u32,
    sor: u32,
    mode: Mode,
) -> i32 {
    let fail = |step: u32, detail: u32, rc: i32| {
        // SAFETY: the caller's `pci`.
        unsafe { display_note(pci, NOTE_FAILED, (sor << 28) | (step << 16) | detail) };
        rc
    };
    let Some(out) = Output::of(board, idx) else {
        return fail(8, 0, EOPNOTSUPP);
    };
    let target = out.target(head, sor);
    // SAFETY: the caller's `pci`.
    let Some(rom) = (unsafe { Rom::read(pci) }) else {
        return fail(9, 0, EIO);
    };
    let Some((table, record, scripts)) = out.scripts(&rom, &target) else {
        return fail(10, 0, EOPNOTSUPP);
    };
    // Supervisor 2 will need these; refuse them here, before the Core update.
    let rom = match ClockWork::from_rom(rom, &out, target, mode.pclk_khz) {
        Ok(w) => w.rom,
        Err(e) => return fail(11, 0, e),
    };
    // SAFETY: `DP_LUTS` is used only here and in `shut_down`, under the RM API lock.
    let luts = unsafe { &mut *ptr::addr_of_mut!(DP_LUTS) };
    luts.valid = 0;
    if table.drive_luts_into(rom.bytes(), &record, luts).is_err() {
        return fail(12, 0, EOPNOTSUPP);
    }
    let mut io = EvoPciBar0 { pci };
    if let Err(e) = sor_power_up(&mut io, sor, G_POWER_POLL, delay_us) {
        return fail(13, e.0 & 0xffff, EIO);
    }
    let Ok(pad) = AuxPad::power_up(&mut io, out.port) else {
        return fail(14, 0, EIO);
    };
    let sublink = u32::from(out.link_b());
    let lit = match Gp10xDpLink::new(&mut io, sor, sublink, out.port, luts, delay_us) {
        Ok(mut link) => light(
            &mut link,
            rom.bytes(),
            &scripts,
            &target,
            out.pad_macro,
            mode.pclk_khz,
        )
        .and_then(|t| {
            let head_side =
                HeadTransport::new(&t.config, mode.pclk_khz, mode.hactive, mode.htotal)
                    .ok_or(LightError::Train(TrainError::ModeTooLarge));
            match head_side.and_then(|h| h.program(&mut link, head).map_err(LightError::from)) {
                Ok(()) => Ok(t),
                Err(e) => {
                    let _ = extinguish(&mut link, rom.bytes(), &scripts, &target, out.pad_macro);
                    Err(e)
                }
            }
        }),
        Err(s) => Err(s.into()),
    };
    pad.restore(&mut io, lit.is_ok());
    match lit {
        Ok(t) => {
            let c = &t.config;
            let what = u32::from(c.rate.bw_code())
                | (u32::from(c.lanes) << 8)
                | (u32::from(t.attempts) << 12);
            // SAFETY: the caller's `pci`.
            unsafe { display_note(pci, NOTE_TRAINED, (sor << 28) | what) };
            0
        }
        Err(e) => {
            let (step, detail, rc) = failure(e);
            fail(step, detail, rc)
        }
    }
}

/// Turns the link of DP output `idx` on `sor` off after the Core detached `head` from it.
///
/// # Safety
/// `pci` is a live Pascal device whose BAR0 is mapped, and the caller holds the RM API lock.
pub(crate) unsafe fn shut_down(
    pci: *mut c_void,
    board: &BoardDisplayInfo,
    idx: usize,
    head: u32,
    sor: u32,
) {
    let Some(out) = Output::of(board, idx) else {
        return;
    };
    let target = out.target(head, sor);
    // SAFETY: the caller's `pci`.
    let Some(rom) = (unsafe { Rom::read(pci) }) else {
        return;
    };
    let Some((_, _, scripts)) = out.scripts(&rom, &target) else {
        return;
    };
    // SAFETY: `DP_LUTS` is used only here and in `bring_up`, under the RM API lock.
    let luts = unsafe { &*ptr::addr_of!(DP_LUTS) };
    let mut io = EvoPciBar0 { pci };
    let sublink = u32::from(out.link_b());
    let Ok(pad) = AuxPad::power_up(&mut io, out.port) else {
        return;
    };
    let was_on = match Gp10xDpLink::new(&mut io, sor, sublink, out.port, luts, delay_us) {
        Ok(mut link) => extinguish(&mut link, rom.bytes(), &scripts, &target, out.pad_macro),
        Err(s) => Err(s.into()),
    };
    pad.restore(&mut io, false);
    // SAFETY: the caller's `pci`.
    unsafe {
        match was_on {
            Ok(on) => display_note(pci, NOTE_OFF, (sor << 28) | u32::from(on)),
            Err(_) => display_note(pci, NOTE_FAILED, (sor << 28) | (15 << 16)),
        }
    }
}
