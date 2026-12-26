//! A dark GP104 SOR brought up against a register model of its AUX port and a two-lane sink.
//! The scripts are made up in the shape of a GTX 1070 board's; the start values and the
//! expected end values are what a GTX 1070 read before and after stock 580.178.04 lit a two-lane
//! HBR monitor on AUX port 1, pad macro 1, link B (`[R]`).
extern crate std;
use super::*;
use crate::gpu::gp10x_aux::{AUX_BASE, AUX_STRIDE};
use crate::gpu::gp10x_dp_drive::{lut_index, DpDriveLuts};
use crate::gpu::gp10x_dp_script::tests::rom::*;
use crate::gpu::test_mmio::MockBar0;
use std::vec::Vec;

const PORT: u32 = 1;
const AUX: u32 = AUX_BASE + PORT * AUX_STRIDE;
const T: Target = Target {
    head: 3,
    sor: 0,
    link_b: true,
    internal: false,
};
const PAD_MACRO: u32 = 1;
const ROUTE: u32 = 0x61_2488;
const PAD_CAL: u32 = 0x61_c034;
/// Pad link power-down bits; this output is pad link 3, bit 25.
const PAD_POWER: u32 = 0xe808;

/// The SOR and AUX registers with a sink behind them. The sink sees a training pattern only
/// from a link that is routed, enabled, has a powered pad link and runs at the rate and lane
/// count it was told.
struct Card {
    bar: MockBar0,
    dpcd: [u8; 0x700],
    /// Highest rate code the cable carries: clock recovery fails above it.
    cable: u8,
    /// Pad calibration never finishes.
    pad_stuck: bool,
    /// AUX requests the sleeping sink leaves without an answer.
    asleep: u32,
}

impl Card {
    fn dark() -> Self {
        let mut bar = MockBar0::new();
        for (reg, v) in [
            (0x61_2300, 0x0098_7080),
            (PAD_POWER, 0x93c0_0000),
            (ROUTE - 0x80, 0x800),
            (ROUTE, 0x800),
            (0x61_c004, 1),
            (0x61_c00c, 0x0505_03f0),
            (0x61_c010, 0x0003_1000),
            (0x61_c014, 0x0084_0010),
            (PAD_CAL, 0x0001_13ff),
            (0x61_c0e8, 0x8d11_1a21),
            (0x61_6600 + 0x1800, 0x100),
            (0x61_6610 + 0x1800, 0x0800_0000),
            // Port released, pad in AUX mode.
            (AUX + 0x38, 0x0001_00fa),
        ] {
            bar.set(reg, v);
        }
        let mut dpcd = [0u8; 0x700];
        dpcd[..8].copy_from_slice(&[0x11, 0x0a, 0x82, 0x41, 0, 3, 1, 0x81]);
        Self {
            bar,
            dpcd,
            cable: 0x1e,
            pad_stuck: false,
            asleep: 0,
        }
    }

    /// The pattern on lane `lane`, if the sink can see one.
    fn pattern(&self, lane: u32) -> u32 {
        let get = |r| self.bar.get(r);
        let linkctl = get(0x61_c18c);
        let lit = get(ROUTE) & 0x1f == 0x11
            && get(PAD_POWER) & 1 << 25 == 0
            && linkctl & 1 != 0
            && linkctl >> 16 & 1 << lane != 0
            && get(0x61_c1b0) & 1 << lane != 0
            && get(0x61_2300) >> 18 & 0x1f == u32::from(self.dpcd[0x100])
            && self.dpcd[0x100] <= self.cable;
        if lit {
            get(0x61_c12c) >> (8 * lane) & 0xf
        } else {
            0
        }
    }

    fn update_status(&mut self) {
        let lanes = u32::from(self.dpcd[0x101] & 0x1f);
        self.dpcd[0x202..0x208].fill(0);
        for lane in 0..lanes {
            let told = u32::from(self.dpcd[0x102] & 0xf);
            let ok = match self.pattern(lane) {
                p if p != told => 0,
                1 => 1,
                2 | 3 => 7,
                _ => 0,
            };
            self.dpcd[0x202 + lane as usize / 2] |= ok << (4 * (lane % 2));
        }
        let all = (0..lanes).all(|l| self.dpcd[0x202 + l as usize / 2] >> (4 * (l % 2)) & 7 == 7);
        self.dpcd[0x204] = u8::from(all);
    }

    fn transact(&mut self, ctl: u32) {
        if self.asleep > 0 {
            self.asleep -= 1;
            // `[R]` AUXSTAT of the first request to a DisplayPort to VGA adapter whose link was dark.
            self.bar.set(AUX + 0x28, 0x1000_0510);
            return;
        }
        let at = self.bar.get(AUX + 0x20) as usize;
        let n = (ctl & 0xff) as usize + 1;
        let data = |i: usize| AUX + (i as u32 & !3);
        if ctl >> 12 & 0xf == 9 {
            if (0x202..0x208).contains(&at) {
                self.update_status();
            }
            for i in 0..n {
                let reg = data(i) + 0x10;
                let shift = 8 * (i % 4);
                let v =
                    self.bar.get(reg) & !(0xff << shift) | u32::from(self.dpcd[at + i]) << shift;
                self.bar.set(reg, v);
            }
        } else {
            for i in 0..n {
                self.dpcd[at + i] = (self.bar.get(data(i)) >> (8 * (i % 4))) as u8;
            }
        }
        self.bar.set(AUX + 0x28, 0x1000_0000 | n as u32);
    }
}

impl RegisterIo for Card {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        // Comparator of the pad termination search: below code 8 the answer is no.
        if offset == 0x61_2408 {
            return Ok(if self.bar.get(ROUTE) >> 8 & 0xf > 7 {
                0x80
            } else {
                0
            });
        }
        if offset == AUX + 0x28 && self.bar.get(offset) == 0 {
            return Ok(0x1000_0000);
        }
        self.bar.rd32(offset)
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.bar.wr32(offset, value)?;
        if offset == AUX + 0x24 && value & 1 << 16 != 0 {
            self.bar.set(offset, value & !(1 << 16));
            self.transact(value);
        }
        if offset == PAD_CAL && value & 1 << 31 != 0 && !self.pad_stuck {
            self.bar.set(offset, value & !(1 << 31));
        }
        Ok(())
    }
}

fn luts() -> DpDriveLuts {
    let mut t = DpDriveLuts::default();
    for vs in 0..4u8 {
        for pe in 0..(4 - vs) {
            let i = lut_index(vs, pe, 0);
            t.drive_current[i] = 0x12;
            t.tx_pu[i] = 2;
            t.valid |= 1 << i;
        }
    }
    t
}

/// The scripts of the lit output, shaped like the board's.
fn board() -> (Rom, DpScripts) {
    let mut r = Rom::new();
    r.condition(4, 0x61_2408, 0x80, 0x80);
    r.condition(0x13, SOR | PAD_CAL, 1 << 31, 0);
    let sl = SOR | LINK;
    let pads = r.script(&[
        rmw(SOR | 0x61_c144, 0x00ff_ffff, 0x3400_0000),
        rmw(SOR | 0x61_c1c4, 0x00ff_ffff, 0x3400_0000),
        rmw(SOR | 0x61_2300, 0xfcff_ffff, 0x0300_0000),
        wr(SOR | 0x61_c00c, 0x0505_0310),
        wr(SOR | 0x61_c010, 0x12f),
        wr(SOR | 0x61_c014, 0x0002_0000),
        delay(50),
        wr(SOR | 0x61_c138, 0x3800_0440),
        delay(1000),
        done(),
    ]);
    let mut term = std::vec![
        raw(&[0x52, 0x8a, 0xfd, 0x02]),
        rmw(ROUTE, !0x20, 0x20),
        rmw(ROUTE, 0xffff_f0ff, 0x800),
    ];
    for bit in [0x800u32, 0x400, 0x200, 0x100] {
        if bit != 0x800 {
            term.push(or(ROUTE, bit));
        }
        term.extend([
            delay(100),
            raw(&[0x75, 4]),
            and_not(ROUTE, bit),
            raw(&[0x72]),
        ]);
    }
    term.push(done());
    let term = r.script(&term);
    let link = r.script(&[
        rmw(SOR | 0x61_2300, 0xfffc_ffff, 0x0001_0000),
        delay(50),
        rmw(sl | 0x61_c10c, 0xffff_bffe, 0x4001),
        rmw(SOR | 0x61_c130, 0xffbf_ff00, 0x0040_00ff),
        rmw(SOR | 0x61_c1b0, 0xff3f_ff00, 0x00c0_00ff),
        rmw(SOR | PAD_CAL, 0x7fee_0fff, 0x8000_0000),
        raw(&[0x56, 0x13, 0xff]),
        rmw(SOR | 0x61_c130, 0xffff_ff0f, 0),
        rmw(SOR | 0x61_c1b0, 0xffff_ff0f, 0),
        rmw(SOR | 0x61_c12c, 0xe0e0_e0e0, 0),
        dpcd(0x102, 0xdf, 0x20),
        // A condition stock 580 does not know: its block is never run.
        raw(&[0x3a, 5, 21]),
        rmw(sl | 0x61_c140, 0xffff_fffd, 2),
        dpcd(0x10a, 0xfe, 1),
        done(),
    ]);
    let before = r.script(&[call(pads), call(term), call(link), done()]);
    let after = r.script(&[
        dpcd(0x102, 0xd0, 0),
        rmw(SOR | 0x61_c12c, 0xe0e0_e0e0, 0x1010_1010),
        done(),
    ]);
    let spread_off = r.script(&[rmw(0xea80, !2, 0), dpcd(0x107, 0xef, 0), done()]);
    let disable = r.script(&[
        rmw(SOR | 0x61_c1b0, 0xffff_fff0, 0),
        rmw(SOR | PAD_CAL, 0x7fee_ffff, 0x8011_0000),
        raw(&[0x56, 0x13, 0xff]),
        rmw(sl | 0x61_c10c, 0xffff_fffe, 0),
        wr(SOR | 0x61_c0e8, 0x8d11_1a21),
        done(),
    ]);
    let rate = |r: &mut Rom, drive: u32| {
        r.script(&[
            wr(SOR | 0x61_c0e8, 0x8d11_1a20),
            rmw(sl | 0x61_c140, 7, 0xf8),
            copy(SOR | 0x61_c140, 3, 0x1f, 0, SOR | 0x61_c0ec, !0x1f),
            copy(SOR | 0x61_c1c0, -2, 0x3e0, 0, SOR | 0x61_c0ec, !0x3e0),
            rmw(sl | 0x61_c130, 0xffff_0fff, drive),
            done(),
        ])
    };
    let (fast, slow) = (rate(&mut r, 0x4000), rate(&mut r, 0x3000));
    let rates = 0x600;
    for (i, (code, s)) in [(0x1e, fast), (0x14, fast), (0xa, slow), (6, slow)]
        .into_iter()
        .enumerate()
    {
        r.put(rates + 3 * i, &[code]);
        r.put16(rates + 3 * i + 1, s);
    }
    let record = 0x640;
    for (at, v) in [
        (RECORD_BEFORE, before),
        (RECORD_AFTER, after),
        (RECORD_RATES, rates),
        (RECORD_SPREAD_OFF, spread_off),
        (RECORD_DISABLE, disable),
    ] {
        r.put16(record + at, v);
    }
    let out = DpOutput {
        offset: record,
        type_hash: 6,
        mask_hash: 0x0f82,
        flags: 2,
        group: 0,
        version: 0x42,
    };
    let scripts = DpScripts::load(&r.bytes, r.tables(), &out).unwrap();
    (r, scripts)
}

fn light_card(card: &mut Card, r: &Rom, s: &DpScripts, pclk: u32) -> Result<Trained, LightError> {
    let luts = luts();
    let mut link = Gp10xDpLink::new(card, T.sor, 1, PORT, &luts, |_| {}).unwrap();
    light(&mut link, &r.bytes, s, &T, PAD_MACRO, pclk)
}

/// SOR registers after stock lit the link; `lanes_power` and LINKCTL of the lane count.
fn assert_lit(card: &Card, linkctl: u32, lane_power: u32) {
    for (reg, want) in [
        (ROUTE, 0x731),
        (PAD_POWER, 0x90c0_0000),
        (0x61_c00c, 0x0505_0310),
        (0x61_c010, 0x12f),
        (0x61_c014, 0x0002_0000),
        (0x61_c0e8, 0x8d11_1a20),
        (0x61_c0ec, 0x3e0),
        (0x61_c130, 0x0040_000f),
        (0x61_c144, 0x3400_0000),
        (0x61_c18c, linkctl),
        (0x61_c1b0, 0x00c0_3200 | lane_power),
        (0x61_c1c0, 0xf8),
        (0x61_c1c4, 0x3400_0000),
    ] {
        assert_eq!(card.bar.get(reg), want, "{reg:#x}");
    }
    // Bits 15:0 of the SOR clock are hardware state; the rest is the scripts' and the rate.
    assert_eq!(card.bar.get(0x61_2300) >> 16, 0x03a9);
    // The pad calibration op code stays after the op.
    assert_eq!(card.bar.get(PAD_CAL) >> 16, 0x11);
    assert_eq!(card.bar.get(0x61_c12c) & 0x1f1f_1f1f, 0x1010_1010);
}

#[test]
fn a_dark_two_lane_link_ends_in_stocks_lit_state() {
    let mut card = Card::dark();
    let (r, s) = board();
    let t = light_card(&mut card, &r, &s, 135_000).unwrap();
    assert_eq!(
        (t.config.rate, t.config.lanes, t.attempts),
        (LinkRate::Hbr, 2, 1)
    );
    assert_lit(&card, 0x0003_4001, 3);
    assert_eq!(card.bar.get(0x61_c198), 0x1212);
    assert_eq!(card.dpcd[0x100..0x103], [0xa, 0x82, 0]);
    assert_eq!(card.dpcd[0x600], 1);
    assert_eq!(card.dpcd[0x10a], 0);
}

#[test]
fn a_sink_that_went_to_sleep_with_its_link_is_lit_at_the_first_try() {
    let mut card = Card::dark();
    card.asleep = 1;
    let (r, s) = board();
    let t = light_card(&mut card, &r, &s, 135_000).unwrap();
    assert_eq!(t.attempts, 1);
    assert_lit(&card, 0x0003_4001, 3);
}

#[test]
fn a_one_lane_sink_leaves_one_lane_powered() {
    let mut card = Card::dark();
    card.dpcd[2] = 0x81;
    let (r, s) = board();
    let t = light_card(&mut card, &r, &s, 78_750).unwrap();
    assert_eq!((t.config.rate, t.config.lanes), (LinkRate::Hbr, 1));
    assert_lit(&card, 0x0001_4001, 1);
}

#[test]
fn a_sink_without_enhanced_framing_gets_none() {
    let mut card = Card::dark();
    card.dpcd[2] = 0x02;
    let (r, s) = board();
    let t = light_card(&mut card, &r, &s, 135_000).unwrap();
    assert!(!t.config.enhanced_framing);
    assert_lit(&card, 0x0003_0001, 3);
}

#[test]
fn a_bad_cable_falls_back_and_then_fails_with_the_link_off() {
    // RBR trains; the rate script of the lower rate ran.
    let mut card = Card::dark();
    card.cable = 6;
    let (r, s) = board();
    let t = light_card(&mut card, &r, &s, 65_000).unwrap();
    assert_eq!(
        (t.config.rate, t.config.lanes, t.attempts),
        (LinkRate::Rbr, 2, 2)
    );
    assert_eq!(card.bar.get(0x61_2300) >> 18 & 0x1f, 6);

    let mut card = Card::dark();
    card.cable = 0;
    let e = light_card(&mut card, &r, &s, 65_000);
    assert_eq!(e, Err(LightError::Train(TrainError::Exhausted)));
    assert_eq!(card.bar.get(0x61_c18c) & 1, 0);
    assert_eq!(card.bar.get(PAD_POWER), 0x93c0_0000);
    assert_eq!(card.bar.get(0x61_c1b0) & 0xf, 0);
    assert_eq!(card.bar.get(0x61_c0e8), 0x8d11_1a21);
}

#[test]
fn everything_refusable_is_refused_before_the_sor_is_touched() {
    let (r, s) = board();
    let sor_untouched = |card: &Card| card.bar.writes.iter().all(|(reg, _)| *reg < 0x61_0000);
    // A mode the sink cannot take: 2560x1440 at 241.5 MHz on two HBR lanes.
    let mut card = Card::dark();
    let e = light_card(&mut card, &r, &s, 241_500);
    assert_eq!(e, Err(LightError::Train(TrainError::ModeTooLarge)));
    assert!(sor_untouched(&card));
    // Stock refuses to train while this bit is set.
    let mut card = Card::dark();
    card.bar.set(0x61_c1e0, 1);
    assert_eq!(
        light_card(&mut card, &r, &s, 135_000),
        Err(NOT_SUPPORTED.into())
    );
    assert!(sor_untouched(&card));
    // An opcode nobody knows, in the script that would only run last.
    let mut card = Card::dark();
    let mut r2 = board().0;
    r2.put(s.disable, &[0x33]);
    let e = light_card(&mut card, &r2, &s, 135_000);
    assert_eq!(e, Err(LightError::Script(ScriptError::Opcode(0x33))));
    assert!(card.bar.writes.is_empty());
}

#[test]
fn a_stuck_pad_fails_the_bring_up() {
    let mut card = Card::dark();
    card.pad_stuck = true;
    let (r, s) = board();
    let e = light_card(&mut card, &r, &s, 135_000);
    assert_eq!(e, Err(LightError::Script(ScriptError::Timeout(0x13))));
}

#[test]
fn extinguish_runs_the_disable_script_on_a_lit_link_only() {
    let mut card = Card::dark();
    let (r, s) = board();
    let luts = luts();
    let off = |card: &mut Card| {
        let mut link = Gp10xDpLink::new(card, T.sor, 1, PORT, &luts, |_| {}).unwrap();
        extinguish(&mut link, &r.bytes, &s, &T, PAD_MACRO)
    };
    assert_eq!(off(&mut card), Ok(false));
    assert!(card.bar.writes.is_empty());
    light_card(&mut card, &r, &s, 135_000).unwrap();
    card.bar.set(HEAD_LINKCTL + 0x1800, 0x0003_4101);
    assert_eq!(off(&mut card), Ok(true));
    assert_eq!(card.bar.get(0x61_c18c), 0x0003_4000);
    assert_eq!(card.bar.get(PAD_POWER), 0x93c0_0000);
    // Stock's blanked head keeps the rest of its copy.
    assert_eq!(card.bar.get(HEAD_LINKCTL + 0x1800), 0x0003_4100);
    // Lighting it again works.
    light_card(&mut card, &r, &s, 135_000).unwrap();
    assert_lit(&card, 0x0003_4001, 3);
}

#[test]
fn head_transport_is_what_stock_programs() {
    let cfg = |lanes| LinkConfig {
        rate: LinkRate::Hbr,
        lanes,
        enhanced_framing: true,
        downspread: false,
    };
    let regs = |cfg: &LinkConfig, pclk, hactive, htotal| {
        let mut bar = MockBar0::new();
        bar.set(0x61_7e20, 0xfff0_0000).set(0x61_7e24, 0xffe0_0000);
        let w = HeadTransport::new(cfg, pclk, hactive, htotal).unwrap();
        struct Bar<'a>(&'a mut MockBar0);
        impl RegisterIo for Bar<'_> {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                self.0.rd32(offset)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                self.0.wr32(offset, value)
            }
        }
        w.program(&mut Bar(&mut bar), 3).unwrap();
        [0x61_7e10, 0x61_7e20, 0x61_7e24].map(|r| bar.get(r))
    };
    // 1280x1024@75 on two lanes and 1024x768@75 on one, both HBR; the upper bits stay.
    assert_eq!(
        regs(&cfg(2), 135_000, 1280, 1688),
        [0x0800_0016, 0xfff0_02fd, 0xffe0_098b]
    );
    assert_eq!(
        regs(&cfg(1), 78_750, 1024, 1312),
        [0x0800_0016, 0xfff0_038e, 0xffe0_0cf1]
    );
    // The mode does not fit.
    assert_eq!(HeadTransport::new(&cfg(1), 135_000, 1280, 1688), None);
}

#[test]
fn scripts_missing_from_the_record_are_an_error() {
    let (mut r, _) = board();
    let out = DpOutput {
        offset: 0x640,
        type_hash: 6,
        mask_hash: 0x0f82,
        flags: 2,
        group: 0,
        version: 0x42,
    };
    r.put16(0x640 + RECORD_DISABLE, 0);
    assert_eq!(
        DpScripts::load(&r.bytes, r.tables(), &out),
        Err(ScriptError::Bounds)
    );
    let all: Vec<u8> = r.bytes[..0x640].to_vec();
    assert_eq!(
        DpScripts::load(&all, r.tables(), &out),
        Err(ScriptError::Bounds)
    );
}
