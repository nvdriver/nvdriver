extern crate std;

use super::*;
use std::format;
use std::println;
use std::vec;
use std::vec::Vec;

// ------------------------------------------------------------------ synthetic P100 VBIOS

const BIT: usize = 0x40;
const PERF: usize = 0x100;
const DCB: usize = 0x200;
const VIRT: usize = 0x2a0;
const VFIELD_FIELDS: usize = 0x2400;
const VFIELD_REGS: usize = 0x2440;
const CCB: usize = 0x230;
const EXT: usize = 0x280;
const PSTATE: usize = 0x300;
const VPSTATE: usize = 0x400;
const VFE: usize = 0x600;
const THERM_DEVICES: usize = 0x1000;
const THERM_CHANNELS: usize = 0x1040;
const VOLT: usize = 0x1800;
const SENSOR: usize = 0x1900;
const POLICY: usize = 0x1b00;
const POLICY_REL: usize = 0x1d00;
const POLICY_EMPTY: usize = 0x1d40;
const TOPOLOGY: usize = 0x1e00;
const EQUATION: usize = 0x2000;

const PSTATE_ROWS: usize = 3;
const PSTATE_ROW: usize = 63;
const VPSTATE_ROWS: usize = 10;
const VPSTATE_HEADER: usize = 0x10;
const VPSTATE_ROW: usize = 41;
const VFE_VARS: usize = 8;
const VFE_EQU_LEAD: usize = 78;
const VFE_EQUATIONS: usize = 80;

fn w16(bytes: &mut [u8], at: usize, value: u16) {
    bytes[at..at + 2].copy_from_slice(&value.to_le_bytes());
}

fn w32(bytes: &mut [u8], at: usize, value: u32) {
    bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
}

fn u16_at(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes(bytes[at..at + 2].try_into().unwrap())
}

fn u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap())
}

/// A synthetic P100-shaped image: valid BIT 'P' v2, DCB 4.1/external devices 4.0 and
/// the nine encoder tables in the shapes described in the module documentation. All
/// bytes are hand-made, none come from a real card.
struct Image {
    rom: Vec<u8>,
}

impl Image {
    fn new() -> Self {
        let mut image = Self {
            rom: vec![0u8; 0x4000],
        };
        image.build();
        image
    }

    fn put(&mut self, at: usize, bytes: &[u8]) {
        self.rom[at..at + bytes.len()].copy_from_slice(bytes);
    }

    fn slot(&mut self, slot: usize, at: usize) {
        w32(&mut self.rom, PERF + slot, at as u32);
    }

    fn build(&mut self) {
        self.put(BIT, &[0xff, 0xb8, b'B', b'I', b'T', 0, 0, 1, 12, 6, 2, 0]);
        self.put(
            BIT + 12,
            &[b'P', 2, 0x9c, 0, (PERF & 0xff) as u8, (PERF >> 8) as u8],
        );
        self.put(
            BIT + 18,
            &[b'V', 1, 4, 0, (VIRT & 0xff) as u8, (VIRT >> 8) as u8],
        );
        let sum = self.rom[BIT..BIT + 11]
            .iter()
            .fold(0u8, |sum, &byte| sum.wrapping_add(byte));
        self.rom[BIT + 11] = 0u8.wrapping_sub(sum);

        // Legacy DCB pointer at image +0x36; DCB 4.1 with its signature; CCB 4.1 and
        // external devices 4.0 pointers.
        w16(&mut self.rom, 0x36, DCB as u16);
        self.put(DCB, &[0x41, 35, 0, 0, 0, 0, 0xcb, 0xbd, 0xdc, 0x4e]);
        w16(&mut self.rom, DCB + 4, CCB as u16);
        w16(&mut self.rom, DCB + 18, EXT as u16);
        self.put(CCB, &[0x41, 6, 15, 4, 0x02, 0x01]);
        for i in 0..15usize {
            let port = if i < 10 { i as u32 } else { 0x1f };
            w32(&mut self.rom, CCB + 6 + 4 * i, port);
        }
        // External devices v4.0: two INA3221s on the primary bus and an unrelated type.
        self.put(EXT, &[0x40, 5, 3, 4, 0]);
        self.put(EXT + 5, &[0x4e, 0x80, 0x00, 0x00]);
        self.put(EXT + 9, &[0x4e, 0x82, 0x00, 0x00]);
        self.put(EXT + 13, &[0x44, 0x40, 0x00, 0x00]);

        self.build_pstate();
        self.build_vpstate();
        self.build_vfe();
        self.build_vfield();
        self.build_thermal();
        self.build_volt();
        self.build_sensor();
        self.build_policy();
        self.build_topology();
        self.build_equation();

        for (slot, at) in [
            (0x00, PSTATE),
            (0x14, THERM_DEVICES),
            (0x20, VFE),
            (0x28, SENSOR),
            (0x2c, POLICY),
            (0x38, VPSTATE),
            (0x3c, TOPOLOGY),
            (0x40, EQUATION),
            (0x44, POLICY_EMPTY),
            (0x48, THERM_CHANNELS),
            (0x4c, POLICY_REL),
            (0x6c, VOLT),
        ] {
            self.slot(slot, at);
        }
    }

    fn build_pstate(&mut self) {
        let mut table = vec![0u8; PSTATE_HEADER_BYTES + PSTATE_ROWS * PSTATE_ROW];
        table[..10].copy_from_slice(&[0x50, 10, 3, PSTATE_ROWS as u8, 6, 10, 0, 15, 0, 1]);
        table[10] = 0xff;
        let row = 10 + PSTATE_ROW;
        table[row] = 15;
        table[row + 1] = 2;
        table[row + 2] = 1;
        for d in 0..DOMAIN_COUNT {
            let at = row + 3 + d * 6;
            let nominal = 1000 + d as u16;
            let limits = (500 + d as u32) | ((2000 + d as u32) << 14);
            w16(&mut table, at, nominal);
            w32(&mut table, at + 2, limits);
        }
        table[10 + 2 * PSTATE_ROW] = 0xff;
        self.put(PSTATE, &table);
    }

    fn build_vpstate(&mut self) {
        let mut table = vec![0u8; VPSTATE_HEADER + VPSTATE_ROWS * VPSTATE_ROW];
        table[..VPSTATE_HEADER].copy_from_slice(&[
            0x20,
            VPSTATE_HEADER as u8,
            1,
            VPSTATE_ROWS as u8,
            4,
            10,
            0,
            2,
            1,
            0xff,
            0xff,
            3,
            0xff,
            0xff,
            0xff,
            0xff,
        ]);
        for i in 0..7usize {
            let row = VPSTATE_HEADER + i * VPSTATE_ROW;
            table[row] = 15;
            for d in 0..10usize {
                let f = 0x100 + d as u32;
                let lo = 0x80 + d as u32;
                w32(&mut table, row + 1 + 4 * d, f | (lo << 14));
            }
        }
        for i in 7..VPSTATE_ROWS {
            table[VPSTATE_HEADER + i * VPSTATE_ROW] = 0xff;
        }
        self.put(VPSTATE, &table);
    }

    fn build_vfe(&mut self) {
        let header = VFE_HEADER_BYTES;
        let vars = header + VFE_VARS * VFE_VARIABLE_BYTES;
        let mut table = vec![0u8; vars + VFE_EQUATIONS * VFE_EQUATION_BYTES];
        table[..7].copy_from_slice(&[
            0x30,
            VFE_HEADER_BYTES as u8,
            VFE_VARIABLE_BYTES as u8,
            VFE_VARS as u8,
            VFE_EQUATION_BYTES as u8,
            VFE_EQUATIONS as u8,
            0x20,
        ]);
        let var = |i: usize| header + i * VFE_VARIABLE_BYTES;
        let fill = |table: &mut [u8], at: usize, n: usize, base: u8| {
            for j in 0..n {
                table[at + j] = base.wrapping_add(j as u8);
            }
        };
        // 0: voltage; 1: temperature; 2..5: fuses; 6..7: products.
        table[var(0)] = VAR_VOLTAGE;
        fill(&mut table, var(0) + 1, 8, 0x10);
        table[var(1)] = VAR_SENSED_TEMP;
        fill(&mut table, var(1) + 1, 8, 0x20);
        table[var(1) + 9] = 0;
        table[var(1) + 10] = 2;
        table[var(1) + 11] = 3;
        for (i, a, b, flags, raw, scale, offset) in [
            (
                2usize,
                0x07u8,
                0x08u8,
                2u8,
                0xfffe_1234u32,
                0x1000u32,
                -100i32,
            ),
            (3, 0x09, 0x0a, 1, 0x2345, 0x2000, 100),
            (4, 0x0e, 0x0f, 0, 0x3456, 0x3000, 0),
            (5, 0x0b, 0x07, 2, 0x4567, 0x4000, 0),
        ] {
            let at = var(i);
            table[at] = VAR_SENSED_FUSE;
            fill(&mut table, at + 1, 8, 0x30 + i as u8);
            table[at + 9] = a;
            table[at + 10] = b;
            table[at + 11] = 4 + i as u8;
            table[at + 12] = flags;
            w32(&mut table, at + 13, raw);
            w32(&mut table, at + 17, scale);
            w32(&mut table, at + 21, offset as u32);
        }
        table[var(6)] = VAR_PRODUCT;
        fill(&mut table, var(6) + 1, 8, 0x50);
        table[var(6) + 9] = 0;
        table[var(6) + 10] = 2;
        table[var(7)] = VAR_PRODUCT;
        fill(&mut table, var(7) + 1, 8, 0x60);
        table[var(7) + 9] = 1;
        table[var(7) + 10] = 6;

        let equ = |i: usize| vars + i * VFE_EQUATION_BYTES;
        for i in 0..VFE_EQUATIONS {
            let at = equ(i);
            if i >= VFE_EQU_LEAD {
                // Trailing disabled entries keep the table's declared count.
                table[at] = EQU_DISABLED;
                table[at + 1] = 0xff;
                table[at + 2] = 0xff;
                continue;
            }
            table[at] = EQU_QUADRATIC;
            table[at + 1] = 4;
            table[at + 2] = 0xff;
            fill(&mut table, at + 3, 8, 0x70);
            fill(&mut table, at + 11, 12, 0x80);
            table[at + 23] = 1;
        }
        // eq0 reads variable 2; eq1 chains into eq2; eq2 reads variable 3.
        table[equ(0) + 1] = 2;
        table[equ(1) + 1] = 0;
        table[equ(1) + 2] = 2;
        table[equ(2) + 1] = 3;
        // eq3 MINMAX branches on eq0/eq1; eq4 COMPARE reads variable 1 and branches 0/2.
        table[equ(3)] = EQU_MINMAX;
        table[equ(3) + 1] = 0;
        table[equ(3) + 2] = 0xff;
        table[equ(3) + 11] = 0;
        table[equ(3) + 12] = 1;
        table[equ(3) + 13] = 1;
        table[equ(3) + 23] = 2;
        table[equ(4)] = EQU_COMPARE;
        table[equ(4) + 1] = 1;
        table[equ(4) + 2] = 0xff;
        table[equ(4) + 11..equ(4) + 15].copy_from_slice(&[0x44, 0x55, 0x66, 0x77]);
        table[equ(4) + 15] = 0;
        table[equ(4) + 16] = 2;
        table[equ(4) + 17] = 1;
        table[equ(4) + 23] = 3;
        // eq5 is an unsent type-4 (QUADRATIC_FXP) entry in the leading count.
        table[equ(5)] = EQU_QUADRATIC_FXP;
        table[equ(5) + 1] = 2;
        table[equ(5) + 23] = 4;
        // Equations at indices 67..71 exercise dependency bits past 64 and chains.
        table[equ(67) + 1] = 2;
        table[equ(68)] = EQU_MINMAX;
        table[equ(68) + 1] = 0;
        table[equ(68) + 11] = 67;
        table[equ(68) + 12] = 0;
        table[equ(69) + 1] = 2;
        table[equ(70)] = EQU_COMPARE;
        table[equ(70) + 1] = 2;
        table[equ(70) + 15] = 0;
        table[equ(70) + 16] = 1;
        table[equ(70) + 17] = 1;
        table[equ(71) + 1] = 1;
        table[equ(71) + 2] = 0;
        self.put(VFE, &table);
    }

    fn build_vfield(&mut self) {
        self.put(
            VIRT,
            &[
                (VFIELD_FIELDS & 0xff) as u8,
                (VFIELD_FIELDS >> 8) as u8,
                (VFIELD_REGS & 0xff) as u8,
                (VFIELD_REGS >> 8) as u8,
            ],
        );
        self.put(VFIELD_FIELDS, &[0x10, 3, FUSE.len() as u8]);
        self.put(VFIELD_REGS, &[0x10, 13, FUSE.len() as u8]);
        for (i, &(id, word, register)) in FUSE.iter().enumerate() {
            let width = (word >> 8) & 0xff;
            let start = word & 0x1f;
            let stop = start + width - 1;
            let desc = ((i as u16) << 10) | ((stop as u16) << 5) | start as u16;
            self.put(
                VFIELD_FIELDS + 3 + 3 * i,
                &[id, desc as u8, (desc >> 8) as u8],
            );
            let r = VFIELD_REGS + 3 + 13 * i;
            self.rom[r] = 0x30;
            w32(&mut self.rom, r + 1, register);
        }
    }

    fn build_thermal(&mut self) {
        // Thermal 1.x: one GPU device and two channels; header bytes 4..9 name
        // channel 0 (GPU average/max and power-supply primary) or 0xff.
        self.put(THERM_DEVICES, &[0x10, 4, 3, 1, 1, 0, 0]);
        self.put(
            THERM_CHANNELS,
            &[
                0x10, 9, 5, 2, 0, 1, 0xff, 0xff, 0, 1, 0, 0, 0, 0, 1, 0, 1, 1, 1,
            ],
        );
    }

    fn build_volt(&mut self) {
        let mut table = vec![0u8; 4 + 2 * 24];
        table[..4].copy_from_slice(&[0x10, 4, 24, 2]);
        table[4] = 1;
        w32(&mut table, 4 + 12, 1_200_000);
        self.put(VOLT, &table);
    }

    fn build_sensor(&mut self) {
        let mut table = vec![0u8; 8 + 2 * 21];
        table[..4].copy_from_slice(&[0x20, 8, 21, 2]);
        let entry = |i: usize| 8 + 21 * i;
        for (i, shunts) in [[0x0200u16, 0x0200, 0x0200], [0x0100, 0x0100, 0x0066]]
            .into_iter()
            .enumerate()
        {
            let e = entry(i);
            table[e] = 1;
            table[e + 1] = i as u8;
            table[e + 2] = 1;
            for (c, shunt) in shunts.into_iter().enumerate() {
                w16(&mut table, e + 5 + 2 * c, shunt);
            }
            w16(&mut table, e + 11, 0x7407);
            w16(&mut table, e + 13, 0x1234 + i as u16);
            table[e + 15] = 0xff; // no GPIO event
        }
        self.put(SENSOR, &table);
    }

    fn build_policy(&mut self) {
        let mut table = vec![0u8; 0x20 + 3 * 42];
        table[..4].copy_from_slice(&[0x30, 0x20, 42, 3]);
        table[4..8].copy_from_slice(&[1, 2, 3, 4]);
        table[9] = 0x07;
        table[0x0a] = 0; // tgpPolicyIdx: row 0
        table[0x1e] = 0x55;
        let row = |i: usize| 0x20 + 42 * i;
        for (i, ty, channel, min, rated, max, sample, secondary) in [
            (
                0usize, 0x0au8, 2u8, 100_000u32, 250_000u32, 250_000u32, 10u8, 0u8,
            ),
            (1, 0x04, 1, 50_000, 150_000, 150_000, 5, 0),
            (2, 0x0a, 3, 120_000, 300_000, 300_000, 20, 1),
        ] {
            let r = row(i);
            table[r] = ty;
            table[r + 1] = channel;
            w32(&mut table, r + 2, min);
            w32(&mut table, r + 6, rated);
            w32(&mut table, r + 10, max);
            table[r + 15] = 0x10 + i as u8;
            table[r + 16] = 0x20 + i as u8;
            table[r + 18] = 0x30 + i as u8;
            table[r + 21] = 0x40 + i as u8;
            table[r + 34] = secondary;
            table[r + 41] = sample;
        }
        self.put(POLICY, &table);

        let mut rel = vec![0u8; 4 + 2 * 3];
        rel[..4].copy_from_slice(&[0x30, 4, 3, 2]);
        rel[4] = 1;
        w16(&mut rel, 5, 0x0200);
        rel[7] = 0;
        w16(&mut rel, 8, 0x0100);
        self.put(POLICY_REL, &rel);
        self.put(POLICY_EMPTY, &[0x20, 0, 0, 1]);
    }

    fn build_topology(&mut self) {
        let mut table = vec![0u8; 6 + 8 * 22 + 2 * 6];
        table[..6].copy_from_slice(&[0x20, 6, 22, 8, 6, 2]);
        let row = |i: usize| 6 + 22 * i;
        for i in 0..8usize {
            let r = row(i);
            match i {
                0 => {
                    table[r] = 2;
                    table[r + 1] = 1;
                    w16(&mut table, r + 6, 0x1234);
                    table[r + 14] = 1;
                    table[r + 15] = 1;
                }
                1..=5 => {
                    table[r] = 1;
                    table[r + 1] = (i + 1) as u8;
                    w16(&mut table, r + 6, 0x1234 + i as u16);
                    table[r + 14] = 0;
                    table[r + 15] = (i % 3) as u8;
                }
                6 => {
                    table[r] = 2;
                    table[r + 1] = 7;
                    w16(&mut table, r + 6, 0x5678);
                    table[r + 14] = 0;
                    table[r + 15] = 0;
                }
                _ => {}
            }
        }
        let rel = 6 + 8 * 22;
        table[rel] = 1;
        table[rel + 1] = 3;
        w32(&mut table, rel + 2, 0x1000);
        table[rel + 6] = 1;
        table[rel + 7] = 6;
        w32(&mut table, rel + 8, 0xffff_f000);
        self.put(TOPOLOGY, &table);
    }

    fn build_equation(&mut self) {
        let mut table = vec![0u8; 0x10 + 4 * 0x30];
        table[..4].copy_from_slice(&[0x20, 0x10, 0x30, 4]);
        let row = |i: usize| 0x10 + 0x30 * i;
        let e = row(0);
        table[e] = 0x05;
        table[e + 1..e + 5].copy_from_slice(&[0x11, 0x22, 0x33, 0x44]);
        for j in 5..25 {
            table[e + j] = 0x50 + j as u8;
        }
        let e = row(1);
        table[e] = 0x06;
        table[e + 5..e + 9].copy_from_slice(&[0x61, 0x62, 0x63, 0x64]);
        let e = row(2);
        table[e] = 0x07;
        table[e + 5..e + 13].copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
        w16(&mut table, e + 13, 0x7788);
        w16(&mut table, e + 15, 0x99aa);
        w32(&mut table, e + 17, 0x1122_3344);
        self.put(EQUATION, &table);
    }

    fn vbios(&self) -> Vbios<'_> {
        Vbios::new(&self.rom, BIT as u32, self.rom.len() as u32, 0).expect("BIT 'P' v2 found")
    }

    fn emit(&self, index: usize) -> Option<Vec<u8>> {
        let vb = self.vbios();
        let mut buf = vec![0u8; GROUPS[index].region as usize];
        emit(&vb, index, &mut |at, byte| buf[at as usize] = byte)?;
        Some(buf)
    }

    fn emit_ok(&self, index: usize) -> Vec<u8> {
        self.emit(index).expect("group builds")
    }
}

// ------------------------------------------------------------------ descriptors and requests

#[test]
fn groups_and_requests_match_the_recorded_stock_layout() {
    let stock = [
        (0x1c, 0x1d_1130, 0x8410),
        (0x1b, 0x1c_0200, 0x1_0f30),
        (0x19, 0x1a_23b0, 0x1_de50),
        (0x1a, 0x15_a2a0, 0x4_8110),
        (0x2a, 0x01_b6e0, 0x210),
        (0x26, 0x01_b0d0, 0x610),
        (0x27, 0x01_32b0, 0x7e20),
        (0x28, 0x02_03b0, 0x3240),
        (0x29, 0x01_bcf0, 0x46c0),
    ];
    for (g, &(class, surface, region)) in GROUPS.iter().zip(&stock) {
        assert_eq!((g.class, g.surface, g.region), (class, surface, region));
    }
    assert_eq!(
        COPY_OUT,
        Group {
            class: 0x28,
            surface: 0x3_8690,
            region: 0xe20,
        }
    );
    assert_eq!(COPY_OUT_CMD, 9);
    assert_eq!(REQUEST_MAX, 0x434);

    // [O] stock's ten requests (nine SETs and the PWR_DEVICE copy-out).
    let requests: [(usize, u8, u8, u8); 10] = [
        (0x434, 0x13, 0x1c, 0),
        (0x124, 0x13, 0x1b, 0),
        (0x1f4, 0x13, 0x19, 0),
        (0x124, 0x13, 0x1a, 0),
        (0x24, 0x18, 0x2a, 0),
        (0x44, 0x18, 0x26, 0),
        (0x404, 0x18, 0x27, 0),
        (0x164, 0x18, 0x28, 0),
        (0x1f4, 0x18, 0x29, 0),
        (0x74, 0x18, 0x28, 1),
    ];
    for (cmd, &(len, unit, class, copy_out)) in requests.iter().enumerate() {
        assert_eq!(request_len(cmd), Some(len), "cmd {cmd}");
        assert!(len <= REQUEST_MAX);
        for i in 0..len {
            let want = match i {
                1 => unit,
                4 => 0x1b,
                0x10 => class,
                0x11 => copy_out,
                _ => 0,
            };
            assert_eq!(request_byte(cmd, i), want, "cmd {cmd} byte {i:#x}");
        }
    }
    assert_eq!(request_len(10), None);
    assert_eq!(request_byte(10, 0), 0);
    assert_eq!(request_byte(10, 0x10), 0);
}

#[test]
fn copy_out_byte_matches_the_recorded_stock_span() {
    let mut nonzero = Vec::new();
    for i in 0..COPY_OUT.region as usize {
        let byte = copy_out_byte(0x83, 7, i);
        if byte != 0 {
            nonzero.push((i, byte));
        }
    }
    assert_eq!(
        nonzero,
        vec![
            (0, 0x01),
            (1, 0xff),
            (2, 0x28),
            (4, 0x08),
            (8, 0x83),
            (0xc10, 0x01),
            (0xc11, 0xff),
            (0xc12, 0xff),
            (0xc14, 0x07),
        ]
    );
    assert_eq!(pwr_device_slots(0x83), 8);
    assert_eq!(pwr_device_slots(0x83ff), 16);
    assert_eq!(pwr_device_slots(0x1), 1);
    assert_eq!(pwr_device_slots(0x8000_0000), 32);
    assert_eq!(pwr_device_slots(0), 0);
    assert_eq!(copy_out_byte(0x83ff, 7, 4), 16);
    // Mask and count bytes above the low byte come from the full values.
    assert_eq!(copy_out_byte(0x8000_0001, 0x0102, 11), 0x80);
    assert_eq!(copy_out_byte(0, 0x0102, 0xc14), 0x02);
    assert_eq!(copy_out_byte(0, 0x0102, 0xc15), 0x01);
}

// ------------------------------------------------------------------ VBIOS view

#[test]
fn vbios_new_requires_a_validated_perf_token_and_remaps_expansion() {
    let mut rom = vec![0u8; 0x200];
    rom[..12].copy_from_slice(&[0xff, 0xb8, b'B', b'I', b'T', 0, 0, 1, 12, 6, 1, 0]);
    rom[12..18].copy_from_slice(&[b'P', 2, 0x74, 0, 0x40, 0]);
    let sum = rom[..11].iter().fold(0u8, |s, &b| s.wrapping_add(b));
    rom[11] = 0u8.wrapping_sub(sum);
    // base = 0x80, expansion = 0x10: 0x90 -> 0xa0, 0x80 stays 0x80.
    w32(&mut rom, 0x40, 0x90);
    w32(&mut rom, 0x44, 0x80);
    w32(&mut rom, 0x48, 0x7f);
    rom[0xa0] = 0x42;
    let vb = Vbios::new(&rom, 0, 0x80, 0x10).unwrap();
    assert_eq!(vb.table(0), Some(0xa0));
    assert_eq!(vb.table(4), Some(0x80));
    assert_eq!(vb.table(8), Some(0x7f));
    assert_eq!(vb.table(0x71), None); // slot past the declared 0x74-byte token
    assert_eq!(vb.table(0x70), None); // null pointer

    // A bad checksum, signature, token version or short token is refused.
    let mut bad = rom.clone();
    bad[11] ^= 1;
    assert!(Vbios::new(&bad, 0, 0x80, 0x10).is_none());
    let mut bad = rom.clone();
    bad[0] = 0;
    assert!(Vbios::new(&bad, 0, 0x80, 0x10).is_none());
    let mut bad = rom.clone();
    bad[13] = 1;
    assert!(Vbios::new(&bad, 0, 0x80, 0x10).is_none());
    let mut bad = rom.clone();
    bad[14] = 0x73;
    let sum = bad[..11].iter().fold(0u8, |s, &b| s.wrapping_add(b));
    bad[11] = 0u8.wrapping_sub(sum);
    assert!(Vbios::new(&bad, 0, 0x80, 0x10).is_none());
    assert!(Vbios::new(&[], 0, 0, 0).is_none());
}

// ------------------------------------------------------------------ PERF groups

#[test]
fn pstate_group_matches_the_recorded_layout() {
    let image = Image::new();
    let buf = image.emit_ok(0);
    assert_eq!(buf.len(), 0x8410);
    assert_eq!(u32_at(&buf, 0), 0x001c_0401);
    assert_eq!(u32_at(&buf, 4), 3);
    assert_eq!(u32_at(&buf, 8), 0x2); // only source row 1 is present
    assert_eq!(buf[0x0c], 10);
    assert_eq!(buf[0x0d], 1);
    assert_eq!(buf[0x0e], 2);

    // Row 0 is absent, so its 0x420-byte record stays zero.
    assert!(buf[0x10..0x30].iter().all(|&b| b == 0));
    let e = 0x10 + 0x420;
    assert_eq!(u32_at(&buf, e), 3);
    assert_eq!(u32_at(&buf, e + 4), 1); // row byte 2
    assert_eq!(u32_at(&buf, e + 8), 0x480);
    assert_eq!(u32_at(&buf, e + 0x0c), 1);
    for d in 0..DOMAIN_COUNT {
        let k = if d + 1 < DOMAIN_COUNT { 1000 } else { 1 };
        assert_eq!(
            u32_at(&buf, e + 0x14 + d * 12),
            (1000 + d as u32) * k,
            "domain {d} nominal"
        );
        assert_eq!(
            u32_at(&buf, e + 0x18 + d * 12),
            (500 + d as u32) * k,
            "domain {d} min"
        );
        assert_eq!(
            u32_at(&buf, e + 0x1c + d * 12),
            (2000 + d as u32) * k,
            "domain {d} max"
        );
    }
    // Row 2 is absent; its record is untouched.
    assert!(buf[0x10 + 2 * 0x420..0x10 + 2 * 0x420 + 0x30]
        .iter()
        .all(|&b| b == 0));
}

#[test]
fn vpstate_group_preserves_sparse_indices_and_named_header_bytes() {
    let image = Image::new();
    let buf = image.emit_ok(1);
    assert_eq!(u32_at(&buf, 0), 0x001b_0302);
    assert_eq!(u32_at(&buf, 4), 7);
    assert_eq!((buf[8], buf[9]), (0x7f, 0));
    let expected = [
        1, 0, 2, 0, 0x28, 0x28, 0x28, 0x28, 0x28, 0, 0x28, 0x28, 0x28, 0x28, 0x28, 3,
    ];
    assert_eq!(&buf[0x28..0x38], &expected);
    assert_eq!(buf[0x38], VPSTATE_ROWS as u8);
    let e = 0x40;
    assert_eq!(u32_at(&buf, e), 3);
    assert_eq!(u32_at(&buf, e + 8), 0x3ff);
    for d in 0..10usize {
        let f = 0x100 + d as u32;
        let lo = 0x80 + d as u32;
        assert_eq!(u32_at(&buf, e + 0x0c + d * 8), lo << 16 | f);
        assert_eq!(u32_at(&buf, e + 0x10 + d * 8), f << 16 | f);
    }
    // Absent rows 7..9 have no records.
    for i in 7..10usize {
        let e = 0x40 + i * 0x110;
        assert!(buf[e..e + 0x20].iter().all(|&b| b == 0));
    }

    // A hole in the source rows keeps its mask bit at the source index.
    let mut sparse = Image::new();
    sparse.rom[VPSTATE + VPSTATE_HEADER + VPSTATE_ROW] = 0xff;
    let buf = sparse.emit_ok(1);
    assert_eq!(u32_at(&buf, 4), 7);
    assert_eq!((buf[8], buf[9]), (0x7d, 0));
}

#[test]
fn vfe_var_group_encodes_types_dependencies_and_fuses() {
    let image = Image::new();
    let buf = image.emit_ok(2);
    assert_eq!(u32_at(&buf, 0), 0x0019_ff02);
    assert_eq!(u32_at(&buf, 4), VFE_VARS as u32);
    assert_eq!(buf[8], 0xff);
    assert_eq!(buf[0x28], 0x20);

    // Variable 0, voltage: dependent variables are 0, its product 6 and product 7.
    let e0 = 0x30;
    assert_eq!(u32_at(&buf, e0), 9);
    assert_eq!(
        &buf[e0 + 4..e0 + 0x0c],
        &[0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17]
    );
    assert_eq!(u16_at(&buf, e0 + 0x0c), 0xC1);
    // Equations reading variable 0 through the chains: eq1 (direct) and eq3 (via eq1).
    assert_eq!(u64_at(&buf, e0 + 0x2c), 0x0a);
    assert_eq!(u64_at(&buf, e0 + 0x34), 0x40);

    // Variable 1, temperature.
    let e1 = 0x30 + 0x1e0;
    assert_eq!(u32_at(&buf, e1), 8);
    assert_eq!(buf[e1 + 0x13c], 0);
    assert_eq!(u32_at(&buf, e1 + 0x140), 2 << 5);
    assert_eq!(u32_at(&buf, e1 + 0x144), 3 << 5);
    assert_eq!(u32_at(&buf, e1 + 0x14c), 0x9600);

    // Variable 2, fuse ids 0x07/0x08 with the signed flag and a negative offset.
    let e2 = 0x30 + 2 * 0x1e0;
    assert_eq!(u32_at(&buf, e2), 7);
    assert_eq!(u32_at(&buf, e2 + 0x148), 0xfffe_1234);
    assert_eq!(buf[e2 + 0x151], 0);
    assert_eq!(u32_at(&buf, e2 + 0x158), -100i32 as u32);
    assert_eq!(buf[e2 + 0x14d], 6);
    assert_eq!(
        (buf[e2 + 0x144], buf[e2 + 0x14c], buf[e2 + 0x14f]),
        (1, 1, 1)
    );
    assert_eq!(u32_at(&buf, e2 + 0x154), 0x1000);
    assert_eq!((buf[e2 + 0x15c], buf[e2 + 0x15d]), (0x07, 0x08));
    assert_eq!(u32_at(&buf, e2 + 0x160), 1);
    assert_eq!(u32_at(&buf, e2 + 0x164), 1);
    assert_eq!(u32_at(&buf, e2 + 0x168), 0x0c00);
    assert_eq!(u32_at(&buf, e2 + 0x16c), 0x214a8);
    assert_eq!(u32_at(&buf, e2 + 0x1a0), 1);
    assert_eq!(u32_at(&buf, e2 + 0x1a4), 1);
    assert_eq!(u32_at(&buf, e2 + 0x1a8), 0x0300);
    assert_eq!(u32_at(&buf, e2 + 0x1ac), 0x214a0);
    // Dependencies past 64 bits: eq0, 3, 4, 67..70 set; 67..70 are in the high word.
    assert_eq!(u16_at(&buf, e2 + 0x0c), 0xC4);
    assert_eq!(u64_at(&buf, e2 + 0x2c), 0x19);
    assert_eq!(u64_at(&buf, e2 + 0x34), 0x78);

    // Variable 3 is unsigned with the use-default flag; its fuse ids are 0x09/0x0a.
    let e3 = 0x30 + 3 * 0x1e0;
    assert_eq!((buf[e3 + 0x144], buf[e3 + 0x14c]), (0, 0));
    assert_eq!(buf[e3 + 0x151], 1);
    assert_eq!(u32_at(&buf, e3 + 0x158), 100);
    assert_eq!(u32_at(&buf, e3 + 0x168), 0x0c00);
    assert_eq!(u32_at(&buf, e3 + 0x16c), 0x212d4);
    assert_eq!(u32_at(&buf, e3 + 0x1a8), 0x0300);
    assert_eq!(u32_at(&buf, e3 + 0x1ac), 0x214a4);

    // Variable 4 exercises the shared register 0x216ec with its width/shift words.
    let e4 = 0x30 + 4 * 0x1e0;
    assert_eq!(u32_at(&buf, e4 + 0x168), 0x0300);
    assert_eq!(u32_at(&buf, e4 + 0x16c), 0x216ec);
    assert_eq!(u32_at(&buf, e4 + 0x1a8), 0x0504);
    assert_eq!(u32_at(&buf, e4 + 0x1ac), 0x216ec);

    // Variable 5 uses fuse id 0x0b.
    let e5 = 0x30 + 5 * 0x1e0;
    assert_eq!(u32_at(&buf, e5 + 0x168), 0x2000);
    assert_eq!(u32_at(&buf, e5 + 0x16c), 0x212ac);

    // Variables 6 and 7 are products: no dependency/equation masks are written.
    let e6 = 0x30 + 6 * 0x1e0;
    assert_eq!(u32_at(&buf, e6), 2);
    assert_eq!((buf[e6 + 0x130], buf[e6 + 0x131]), (0, 2));
    assert_eq!(u16_at(&buf, e6 + 0x0c), 0);
    assert_eq!(u64_at(&buf, e6 + 0x2c), 0);
    let e7 = 0x30 + 7 * 0x1e0;
    assert_eq!((buf[e7 + 0x130], buf[e7 + 0x131]), (1, 6));
}

fn u64_at(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap())
}

#[test]
fn vfe_var_dependencies_follow_minmax_and_compare_chains() {
    let equ = |i: usize| {
        VFE + VFE_HEADER_BYTES + VFE_VARS * VFE_VARIABLE_BYTES + i * VFE_EQUATION_BYTES
    };
    let e3 = 0x30 + 3 * 0x1e0;
    let buf = Image::new().emit_ok(2);
    assert_eq!(u64_at(&buf, e3 + 0x2c), 0x1c);
    assert_eq!(u64_at(&buf, e3 + 0x34), 0x40);

    // eq74 branches on eq73, which reads variable 3 only through its `next`, eq2.
    for (ty, first, second) in [(EQU_MINMAX, 11, 12), (EQU_COMPARE, 15, 16)] {
        let mut image = Image::new();
        image.rom[equ(73)] = ty;
        image.rom[equ(73) + 2] = 2;
        image.rom[equ(73) + first] = 6;
        image.rom[equ(73) + second] = 6;
        image.rom[equ(74)] = EQU_MINMAX;
        image.rom[equ(74) + 11] = 73;
        image.rom[equ(74) + 12] = 6;
        let buf = image.emit_ok(2);
        assert_eq!(u64_at(&buf, e3 + 0x2c), 0x1c, "type {ty}");
        assert_eq!(u64_at(&buf, e3 + 0x34), 0x440, "type {ty}");
    }
}

#[test]
fn vfe_equ_group_encodes_records_and_skips_quadratic_fxp() {
    let image = Image::new();
    let buf = image.emit_ok(3);
    assert_eq!(u32_at(&buf, 0), 0x001a_ff05);
    assert_eq!(u32_at(&buf, 4), VFE_EQU_LEAD as u32);
    // Presence mask: eq5 (FXP) and trailing eq78/79 are clear.
    assert_eq!(buf[8], 0xdf);
    for byte in &buf[9..17] {
        assert_eq!(*byte, 0xff);
    }
    assert_eq!(buf[17], 0x3f);
    assert!(buf[18..24].iter().all(|&b| b == 0));

    let e0 = 0x110;
    assert_eq!(u32_at(&buf, e0), 3);
    assert_eq!(u16_at(&buf, e0 + 4), 2);
    assert_eq!(u16_at(&buf, e0 + 6), 0xffff);
    assert_eq!(buf[e0 + 8], 1);
    assert_eq!(
        &buf[e0 + 0x0c..e0 + 0x14],
        &[0x70, 0x71, 0x72, 0x73, 0x74, 0x75, 0x76, 0x77]
    );
    assert_eq!(
        &buf[e0 + 0x18..e0 + 0x24],
        &[0x80, 0x81, 0x82, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88, 0x89, 0x8a, 0x8b]
    );

    // eq1 links to eq2 with the next index instead of 0xffff.
    let e1 = 0x110 + 0x90;
    assert_eq!(u16_at(&buf, e1 + 6), 2);

    let e3 = 0x110 + 3 * 0x90;
    assert_eq!(u32_at(&buf, e3), 2);
    assert_eq!(buf[e3 + 0x18], 1);
    assert_eq!(u16_at(&buf, e3 + 0x1a), 0);
    assert_eq!(u16_at(&buf, e3 + 0x1c), 1);

    let e4 = 0x110 + 4 * 0x90;
    assert_eq!(u32_at(&buf, e4), 1);
    assert_eq!(buf[e4 + 0x18], 1);
    assert_eq!(u16_at(&buf, e4 + 0x1a), 0);
    assert_eq!(u16_at(&buf, e4 + 0x1c), 2);
    assert_eq!(&buf[e4 + 0x20..e4 + 0x24], &[0x44, 0x55, 0x66, 0x77]);

    // eq5 is counted in the header count but writes no record.
    let e5 = 0x110 + 5 * 0x90;
    assert!(buf[e5..e5 + 0x20].iter().all(|&b| b == 0));
    // Trailing disabled entries have no records either.
    let e78 = 0x110 + 78 * 0x90;
    assert!(buf[e78..e78 + 0x20].iter().all(|&b| b == 0));
}

// ------------------------------------------------------------------ PMGR groups

#[test]
fn i2c_dev_group_counts_slots_and_fills_only_pmu_devices() {
    let image = Image::new();
    let buf = image.emit_ok(4);
    assert_eq!(u32_at(&buf, 0), 0x002a_ff01);
    assert_eq!(u16_at(&buf, 4), 3);
    assert_eq!(u16_at(&buf, 6), 2);
    assert_eq!(u32_at(&buf, 8), 0x3);
    let e0 = 0x10;
    assert_eq!(u32_at(&buf, e0), 0x4e);
    assert_eq!(buf[e0 + 5], 0);
    assert_eq!(u16_at(&buf, e0 + 6), 0x80);
    assert_eq!(u32_at(&buf, e0 + 8), 0x628);
    assert_eq!(u32_at(&buf, e0 + 0x0c), 2);
    let e1 = 0x20;
    assert_eq!(u32_at(&buf, e1), 0x4e);
    assert_eq!(buf[e1 + 5], 1);
    assert_eq!(u16_at(&buf, e1 + 6), 0x82);
    assert_eq!(u32_at(&buf, e1 + 8), 0x628);
    assert_eq!(u32_at(&buf, e1 + 0x0c), 2);
    // Row 2 (type 0x44) occupies slot 2 in the count but stays empty with its mask bit clear.
    assert!(buf[0x30..0x40].iter().all(|&b| b == 0));

    // The port follows the external-device bus selector through the CCB 4.1 defaults.
    let mut secondary = Image::new();
    secondary.rom[EXT + 5 + 2] = 0x10;
    secondary.rom[EXT + 9 + 2] = 0x10;
    let buf = secondary.emit_ok(4);
    assert_eq!(u32_at(&buf, e0 + 0x0c), 1);
    assert_eq!(u32_at(&buf, e1 + 0x0c), 1);

    // An INA3221-like 0x45 entry is filled too, with its slot and mask bit.
    let mut ac = Image::new();
    ac.rom[EXT + 13] = 0x45;
    let buf = ac.emit_ok(4);
    assert_eq!(u32_at(&buf, 8), 0x7);
    assert_eq!(u32_at(&buf, 0x30), 0x45);
    assert_eq!(u16_at(&buf, 0x36), 0x40);

    // A 0xff hole keeps later rows at their original slot index and span.
    let mut hole = Image::new();
    hole.rom[EXT + 5] = 0xff;
    let buf = hole.emit_ok(4);
    assert_eq!(u16_at(&buf, 4), 3);
    assert_eq!(u32_at(&buf, 8), 0x2);
    assert!(buf[0x10..0x20].iter().all(|&b| b == 0));
    assert_eq!(u32_at(&buf, 0x20), 0x4e);
    assert_eq!(buf[0x20 + 5], 1);
    assert_eq!(u16_at(&buf, 0x20 + 6), 0x82);
    assert_eq!(u32_at(&buf, 0x20 + 0x0c), 2);

    // An absent tail row leaves the span at the highest present index + 1.
    let mut tail = Image::new();
    tail.rom[EXT + 13] = 0xff;
    let buf = tail.emit_ok(4);
    assert_eq!(u16_at(&buf, 4), 2);
    assert_eq!(u32_at(&buf, 8), 0x3);

    // The E32 device-slot range is 32 rows; a present row 32 refuses the group.
    let mut wide = Image::new();
    let ext = 0x3000usize;
    w16(&mut wide.rom, DCB + 18, ext as u16);
    wide.rom[ext..ext + 4].copy_from_slice(&[0x40, 5, 33, 4]);
    for i in 0..33usize {
        wide.rom[ext + 5 + 4 * i] = if i == 32 { 0x4e } else { 0xff };
    }
    assert_none(&wide, 4);
}

#[test]
fn i2c_dev_group_derives_config_from_ccb_speed() {
    // Primary CCB entry 2 is port 2; speed code 0 is 100 kHz, not 400 kHz.
    let image = Image::new();
    let buf = image.emit_ok(4);
    assert_eq!(u32_at(&buf, 0x10 + 8), 0x628);

    for (speed, config) in [
        (0u32, 0x628),
        (2, 0x828),
        (3, 0xc28),
        (4, 0xc28),
        (8, 0xa28),
    ] {
        let mut image = Image::new();
        w32(&mut image.rom, CCB + 6 + 4 * 2, (speed << 28) | 2);
        let buf = image.emit_ok(4);
        assert_eq!(u32_at(&buf, 0x10 + 8), config, "speed code {speed}");
    }
}

#[test]
fn pwr_equation_group_uses_the_voltage_device_max() {
    let image = Image::new();
    let buf = image.emit_ok(5);
    assert_eq!(u32_at(&buf, 0), 0x0026_ff01);
    assert_eq!(u16_at(&buf, 4), 3);
    assert_eq!(u16_at(&buf, 6), 0);
    assert_eq!(u32_at(&buf, 8), 0x7);
    let e0 = 0x10;
    assert_eq!(u32_at(&buf, e0), 4);
    assert_eq!(&buf[e0 + 6..e0 + 10], &[0x11, 0x22, 0x33, 0x44]);
    assert_eq!(
        &buf[e0 + 0x0c..e0 + 0x20],
        &(0x55..0x69).collect::<Vec<u8>>()[..]
    );
    let e1 = 0x10 + 0x30;
    assert_eq!(u32_at(&buf, e1), 5);
    assert_eq!(&buf[e1 + 8..e1 + 0x0c], &[0x61, 0x62, 0x63, 0x64]);
    let e2 = 0x10 + 2 * 0x30;
    assert_eq!(u32_at(&buf, e2), 6);
    assert_eq!(&buf[e2 + 8..e2 + 0x10], &[1, 2, 3, 4, 5, 6, 7, 8]);
    assert_eq!(u32_at(&buf, e2 + 0x10), 0x7788);
    assert_eq!(u32_at(&buf, e2 + 0x14), 0x99aa);
    assert_eq!(u32_at(&buf, e2 + 0x18), 0x1122_3344);
    assert_eq!(u32_at(&buf, e2 + 0x1c), 1_200_000);
    // Type-0 row 3 is skipped.
    assert!(buf[0x10 + 3 * 0x30..0x10 + 3 * 0x30 + 0x30]
        .iter()
        .all(|&b| b == 0));
}

#[test]
fn pwr_sensor_group_encodes_ina3221_rows() {
    let image = Image::new();
    let buf = image.emit_ok(6);
    assert_eq!(u32_at(&buf, 0), 0x0027_ff01);
    assert_eq!(u16_at(&buf, 4), 2);
    assert_eq!(u16_at(&buf, 6), 0);
    assert_eq!(u32_at(&buf, 8), 0x3);
    assert_eq!(u32_at(&buf, 0x0c), 1);
    assert_eq!(u32_at(&buf, 0x10), 108_000);

    for (i, shunts) in [
        (0usize, [0x0200u16, 0x0200, 0x0200]),
        (1, [0x0100, 0x0100, 0x0066]),
    ] {
        let e = 0x20 + i * 0x3f0;
        assert_eq!(u32_at(&buf, e), 0x4e);
        assert_eq!(u32_at(&buf, e + 4), 0x1000);
        assert_eq!(buf[e + 0x0c], i as u8);
        for (c, shunt) in shunts.into_iter().enumerate() {
            assert_eq!(u16_at(&buf, e + 0x0e + 4 * c), 1);
            assert_eq!(u16_at(&buf, e + 0x10 + 4 * c), shunt);
        }
        assert_eq!(u16_at(&buf, e + 0x1a), 0x7407);
        assert_eq!(u16_at(&buf, e + 0x1c), 0x1234 + i as u16);
        assert_eq!(u16_at(&buf, e + 0x24), 0x1000);
        assert_eq!(u16_at(&buf, e + 0x26), 0);
    }
    // No third row is emitted.
    let e2 = 0x20 + 2 * 0x3f0;
    assert!(buf[e2..e2 + 0x34].iter().all(|&b| b == 0));
}

#[test]
fn pwr_sensor_encodes_shunt_format_and_calibration() {
    // Descriptor byte 2 bit 0 selects the shunt format for all three channels.
    let mut flag0 = Image::new();
    flag0.rom[SENSOR + 8 + 2] = 0xfe;
    let buf = flag0.emit_ok(6);
    for c in 0..3usize {
        assert_eq!(u16_at(&buf, 0x20 + 0x0e + 4 * c), 0);
    }

    // Descriptor +13 lands at +0x1c when the descriptor is at least 17 bytes.
    let mut extended = Image::new();
    w16(&mut extended.rom, SENSOR + 8 + 13, 0xcafe);
    let buf = extended.emit_ok(6);
    assert_eq!(u16_at(&buf, 0x20 + 0x1c), 0xcafe);

    // Descriptor +17 scale and +19 offset land at +0x24 and +0x26.
    let mut cal = Image::new();
    w16(&mut cal.rom, SENSOR + 8 + 17, 0x1800);
    w16(&mut cal.rom, SENSOR + 8 + 19, 0x20);
    let buf = cal.emit_ok(6);
    assert_eq!(u16_at(&buf, 0x20 + 0x24), 0x1800);
    assert_eq!(u16_at(&buf, 0x20 + 0x26), 0x20);

    // A zero source scale falls back to unity while preserving the offset.
    let mut zero = Image::new();
    w16(&mut zero.rom, SENSOR + 8 + 17, 0);
    w16(&mut zero.rom, SENSOR + 8 + 19, 0x20);
    let buf = zero.emit_ok(6);
    assert_eq!(u16_at(&buf, 0x20 + 0x24), 0x1000);
    assert_eq!(u16_at(&buf, 0x20 + 0x26), 0x20);

    // A 13-byte descriptor keeps unity scale and zero offset.
    let mut short = Image::new();
    short.rom[SENSOR + 2] = 13;
    for i in 0..2usize {
        let e = SENSOR + 8 + 13 * i;
        short.rom[e..e + 13].fill(0);
        short.rom[e] = 1;
        short.rom[e + 1] = i as u8;
        short.rom[e + 2] = 1;
        w16(&mut short.rom, e + 5, 0x0200);
        w16(&mut short.rom, e + 7, 0x0200);
        w16(&mut short.rom, e + 9, 0x0200);
        w16(&mut short.rom, e + 11, 0x7407);
    }
    let buf = short.emit_ok(6);
    assert_eq!(u16_at(&buf, 0x20 + 0x1c), 0);
    assert_eq!(u16_at(&buf, 0x20 + 0x24), 0x1000);
    assert_eq!(u16_at(&buf, 0x20 + 0x26), 0);
}

#[test]
fn pwr_device_group_and_copy_out_share_the_table_shape() {
    let image = Image::new();
    let buf = image.emit_ok(7);
    assert_eq!(u32_at(&buf, 0), 0x0028_ff01);
    assert_eq!(u16_at(&buf, 4), 7);
    assert_eq!(u16_at(&buf, 6), 0);
    assert_eq!(u32_at(&buf, 8), 0x7f);
    assert_eq!(u32_at(&buf, 0x0c), 2);
    assert_eq!(u16_at(&buf, 0x12), 100);
    assert_eq!(u32_at(&buf, 0x14), 1);
    assert_eq!(u32_at(&buf, 0x18), 0x3e);
    assert_eq!(u32_at(&buf, 0x1c), 0x7f);
    assert!(buf[0x20..0x25].iter().all(|&b| b == 0xff));

    let slot = |i: usize| 0x30 + i * 0x150;
    assert_eq!(u32_at(&buf, slot(0)), 1);
    assert_eq!(u32_at(&buf, slot(0) + 4), 1);
    assert_eq!(u32_at(&buf, slot(0) + 0x0c), 0x1000);
    assert_eq!(u32_at(&buf, slot(0) + 0x18), 0x1234);
    assert_eq!(buf[slot(0) + 0x30], 1);
    assert_eq!(buf[slot(0) + 0x31], 1);
    // Channel 0 depends on relationship entry 1 -> channel 6, which depends on channel 3.
    assert_eq!(u32_at(&buf, slot(0) + 0x20), 0x48);
    assert_eq!(u32_at(&buf, slot(1)), 3);
    assert_eq!(u32_at(&buf, slot(1) + 0x0c), 0x1000);
    assert_eq!(u32_at(&buf, slot(1) + 0x18), 0x1235);
    assert_eq!(u32_at(&buf, slot(1) + 0x20), 0);
    assert_eq!(u32_at(&buf, slot(6)), 1);
    assert_eq!(u32_at(&buf, slot(6) + 0x20), 0x08);

    let sub = 0x30 + 32 * 0x150;
    assert_eq!(u32_at(&buf, sub), 0x00ff_ff01);
    assert_eq!(u16_at(&buf, sub + 4), 2);
    assert_eq!(u32_at(&buf, sub + 8), 0x3);
    for (j, ch, weight) in [(0usize, 3u32, 0x1000u32), (1, 6, 0xffff_f000)] {
        let r = sub + 0x10 + j * 0x40;
        assert_eq!(u32_at(&buf, r + 4), ch);
        assert_eq!(u32_at(&buf, r + 8), weight);
    }

    let vb = image.vbios();
    assert_eq!(pwr_device_status_shape(&vb), Some((0x7f, 2)));

    // Without a trailing relationship section the sub-group falls back to the type-2
    // input pairs; a collision clears it instead of overwriting a slot.
    let mut no_rel = Image::new();
    no_rel.rom[TOPOLOGY + 4] = 0;
    no_rel.rom[TOPOLOGY + 5] = 0;
    let buf = no_rel.emit_ok(7);
    let sub = 0x30 + 32 * 0x150;
    assert_eq!(u16_at(&buf, sub + 4), 2);
    assert_eq!(u32_at(&buf, sub + 8), 0x3);
    // Both fallback relationship slots reference channel 1, so both summation
    // channels depend on channel 1 only (no self or unrelated dependency).
    assert_eq!(u32_at(&buf, slot(0) + 0x20), 0x2);
    assert_eq!(u32_at(&buf, slot(6) + 0x20), 0x2);
    assert_eq!(pwr_device_status_shape(&no_rel.vbios()), Some((0x7f, 2)));

    // A fallback pair with two distinct relationship slots has no emitted channel
    // for the second slot, so the topology is refused by the SET and status shape.
    let mut unsupported = Image::new();
    unsupported.rom[TOPOLOGY + 4] = 0;
    unsupported.rom[TOPOLOGY + 5] = 0;
    unsupported.rom[TOPOLOGY + 6 + 14] = 0;
    unsupported.rom[TOPOLOGY + 6 + 15] = 1;
    unsupported.rom[TOPOLOGY + 6 + 6 * 22 + 14] = 2;
    unsupported.rom[TOPOLOGY + 6 + 6 * 22 + 15] = 3;
    assert_none(&unsupported, 7);
    assert!(pwr_device_status_shape(&unsupported.vbios()).is_none());

    // A collision clears the fallback subgroup, leaving the retained summation
    // ranges unresolved; both the SET and the status shape refuse the topology.
    let mut collide = Image::new();
    collide.rom[TOPOLOGY + 4] = 0;
    collide.rom[TOPOLOGY + 5] = 0;
    collide.rom[TOPOLOGY + 6 + 6 * 22 + 14] = 1;
    collide.rom[TOPOLOGY + 6 + 6 * 22 + 15] = 1;
    assert_none(&collide, 7);
    assert!(pwr_device_status_shape(&collide.vbios()).is_none());
}

#[test]
fn pwr_policy_group_and_tgp_limits_match_the_recorded_header() {
    let image = Image::new();
    let buf = image.emit_ok(8);
    assert_eq!(u32_at(&buf, 0), 0x0029_ff01);
    assert_eq!(u16_at(&buf, 4), 16);
    assert_eq!(u16_at(&buf, 6), 0);
    assert_eq!(u32_at(&buf, 8), 0x7);
    assert_eq!(buf[0x0c], 0x30);
    assert_eq!((buf[0x0d], buf[0x0e]), (1, 1));
    assert_eq!(buf[0x10], 0x55);
    assert_eq!(buf[0x12], 0);
    assert_eq!(buf[0x15], 0x07);
    assert_eq!(&buf[0x24..0x28], &[1, 2, 3, 4]);
    assert_eq!(u32_at(&buf, 0x28), 0x5);
    assert_eq!(u32_at(&buf, 0x2c), 0x1);
    assert_eq!(u32_at(&buf, 0x30), 0x4);
    assert_eq!(u32_at(&buf, 0x34), 0x2);
    assert_eq!((buf[0x4c], buf[0x58], buf[0x88]), (0xff, 1, 0xff));

    let e0 = 0xa0;
    assert_eq!(u32_at(&buf, e0), 0x0b);
    assert_eq!(buf[e0 + 4], 2);
    assert_eq!(buf[e0 + 5], 3);
    assert_eq!(buf[e0 + 7], 10);
    assert_eq!(u32_at(&buf, e0 + 8), 100_000);
    assert_eq!(u32_at(&buf, e0 + 0x0c), 250_000);
    assert_eq!(u32_at(&buf, e0 + 0x10), 250_000);
    assert_eq!(u32_at(&buf, e0 + 0x14), 0xffff_ffff);
    assert_eq!(u32_at(&buf, e0 + 0x1c), 0x100);
    assert_eq!(u32_at(&buf, e0 + 0x20), 250_000);
    assert_eq!(u32_at(&buf, e0 + 0x24), 250_000);
    assert_eq!(u32_at(&buf, e0 + 0x28), 0xfe);
    assert_eq!(u32_at(&buf, e0 + 0x2c), 250_000);
    assert_eq!(u32_at(&buf, e0 + 0x68), 0x100);
    assert_eq!(u32_at(&buf, e0 + 0x6c), 0xffff_ffff);
    assert_eq!(u32_at(&buf, e0 + 0x74), 0xfe);
    assert_eq!(u32_at(&buf, e0 + 0x78), 0xffff_ffff);
    assert_eq!(buf[e0 + 0xd2], 0x40);
    assert_eq!(buf[e0 + 0xd5], 0x30);
    assert_eq!(buf[e0 + 0xd7], 0x10);
    assert_eq!(u16_at(&buf, e0 + 0xd8), 0x0020);
    assert_eq!(u32_at(&buf, e0 + 0xe4), 0x94);
    assert_eq!(u16_at(&buf, e0 + 0xe8), 1);
    assert_eq!(u16_at(&buf, e0 + 0xea), 0xffff);

    let e1 = 0xa0 + 0x1e0;
    assert_eq!(u32_at(&buf, e1), 3);
    assert_eq!(buf[e1 + 4], 1);
    assert_eq!(buf[e1 + 5], 1);
    assert_eq!(buf[e1 + 7], 5);
    assert_eq!(u32_at(&buf, e1 + 8), 50_000);
    assert_eq!(u32_at(&buf, e1 + 0x0c), 150_000);
    assert_eq!(u32_at(&buf, e1 + 0x10), 150_000);
    assert_eq!(buf[e1 + 0xc9], 1);
    assert_eq!(buf[e1 + 0xca], 0x21);

    let sub = 0xa0 + 32 * 0x1e0;
    assert_eq!(u32_at(&buf, sub), 0x00ff_ff01);
    assert_eq!(u16_at(&buf, sub + 4), 2);
    assert_eq!(u32_at(&buf, sub + 8), 0x3);
    assert_eq!(u32_at(&buf, sub + 0x10 + 4), 1);
    assert_eq!(u32_at(&buf, sub + 0x10 + 8), 0x2000);
    assert_eq!(u32_at(&buf, sub + 0x10 + 0x30 + 4), 0);
    assert_eq!(u32_at(&buf, sub + 0x10 + 0x30 + 8), 0x1000);
    let sub2 = sub + 0x10 + 32 * 0x30;
    assert_eq!(u32_at(&buf, sub2), 0x00ff_ff01);
    assert_eq!(u16_at(&buf, sub2 + 4), 1);

    let vb = image.vbios();
    assert_eq!(
        pwr_policy_tgp_limits(&vb),
        Some((100_000, 250_000, 250_000))
    );
}

// ------------------------------------------------------------------ refusals

#[track_caller]
fn assert_none(image: &Image, index: usize) {
    let vb = image.vbios();
    let mut buf = vec![0u8; GROUPS[index].region as usize];
    assert!(
        emit(&vb, index, &mut |at, b| buf[at as usize] = b).is_none(),
        "group {index} was not refused"
    );
}

#[test]
fn version_and_shape_refusals_per_group() {
    // Group index out of range.
    let image = Image::new();
    let vb = image.vbios();
    assert!(emit(&vb, GROUPS.len(), &mut |_, _| {}).is_none());

    // Every table's unsupported version is refused before a group is encoded.
    for (index, at) in [
        (0usize, PSTATE),
        (1, VPSTATE),
        (2, VFE),
        (3, VFE),
        (5, VOLT),
        (6, SENSOR),
        (7, TOPOLOGY),
        (8, POLICY),
    ] {
        let mut bad = Image::new();
        bad.rom[at] = 0x7f;
        assert_none(&bad, index);
    }
    // DCB 4.1, CCB 4.1 and external devices 4.0 versions/shapes.
    let mut bad = Image::new();
    bad.rom[DCB] = 0x40;
    assert_none(&bad, 4);
    assert_none(&bad, 6);
    let mut bad = Image::new();
    bad.rom[EXT] = 0x41;
    assert_none(&bad, 4);
    assert_none(&bad, 6);
    for (at, value) in [
        (CCB, 0x40u8),
        (CCB + 1, 5),
        (CCB + 3, 5),
        (CCB + 4, 15),
        (CCB + 4, 0x12), // selector past the 15 port entries, not masked to entry 2
    ] {
        let mut bad = Image::new();
        bad.rom[at] = value;
        assert_none(&bad, 4);
    }

    // P-state header/count/shape refusals.
    for (at, value) in [
        (PSTATE + 1, 9u8),
        (PSTATE + 2, 4),
        (PSTATE + 3, 0),
        (PSTATE + 3, MAX_PSTATES as u8 + 1),
        (PSTATE + 4, 5),
        (PSTATE + 5, 9),
        (PSTATE + 7, 14), // initial level not present
    ] {
        let mut bad = Image::new();
        bad.rom[at] = value;
        assert_none(&bad, 0);
    }
    let mut bad = Image::new();
    let row = PSTATE + 10 + PSTATE_ROW;
    w16(&mut bad.rom, row + 3, 3000); // min > nominal
    assert_none(&bad, 0);
    let mut bad = Image::new();
    bad.rom[PSTATE + 10 + 2 * PSTATE_ROW] = 15; // duplicate level
    assert_none(&bad, 0);

    // Base-clock / VPSTATE header/count/shape refusals.
    for (at, value) in [
        (VPSTATE + 1, 0x14u8),
        (VPSTATE + 2, 2),
        (VPSTATE + 3, 0),
        (VPSTATE + 3, MAX_VPSTATES as u8 + 1),
        (VPSTATE + 4, 5),
        (VPSTATE + 5, 9),
        (VPSTATE + 6, 10), // names an absent row
    ] {
        let mut bad = Image::new();
        bad.rom[at] = value;
        assert_none(&bad, 1);
    }
    let mut bad = Image::new();
    bad.rom[VPSTATE + VPSTATE_HEADER] = 14; // row 0 names an absent P-state level
    assert_none(&bad, 1);

    // VFE header/count/size refusals.
    for (at, value) in [
        (VFE + 1, 6u8),
        (VFE + 2, 0x18),
        (VFE + 3, 0),
        (VFE + 3, MAX_VFE_VARIABLES as u8 + 1),
        (VFE + 4, 0x17),
        (VFE + 5, 0),
    ] {
        let mut bad = Image::new();
        bad.rom[at] = value;
        assert_none(&bad, 2);
        assert_none(&bad, 3);
    }

    // Voltage-device 1.x shape used by pwr_equation.
    for (at, value) in [
        (VOLT + 1, 5u8),
        (VOLT + 2, 23),
        (VOLT + 3, 0),
        (VOLT + 4 + 15, 1), // reserved byte of the maximum voltage
    ] {
        let mut bad = Image::new();
        bad.rom[at] = value;
        assert_none(&bad, 5);
    }

    // Power sensors 2.0 shape.
    for (at, value) in [
        (SENSOR + 1, 3u8),
        (SENSOR + 2, 12),
        (SENSOR + 3, 0),
        (SENSOR + 3, 33),
    ] {
        let mut bad = Image::new();
        bad.rom[at] = value;
        assert_none(&bad, 6);
    }
    let mut bad = Image::new();
    bad.rom[SENSOR + 8] = 0x03; // unknown sensor row type
    assert_none(&bad, 6);
    let mut bad = Image::new();
    bad.rom[SENSOR + 8 + 1] = 3; // external device index past the table
    assert_none(&bad, 6);

    // Thermal 1.x shape used to validate VFE sensed-temperature references.
    for (at, value) in [
        (THERM_DEVICES, 0x11u8),
        (THERM_DEVICES + 1, 5),
        (THERM_DEVICES + 2, 2),
        (THERM_DEVICES + 3, 0),
        (THERM_DEVICES + 4, 2), // unknown thermal device class
        (THERM_CHANNELS, 0x11),
        (THERM_CHANNELS + 1, 8),
        (THERM_CHANNELS + 2, 4),
        (THERM_CHANNELS + 3, 0),
        (THERM_CHANNELS + 4, 2),  // header names an absent channel
        (THERM_CHANNELS + 9, 2),  // unknown thermal channel class
        (THERM_CHANNELS + 10, 1), // channel names an absent device
    ] {
        let mut bad = Image::new();
        bad.rom[at] = value;
        assert_none(&bad, 2);
        assert_none(&bad, 3);
    }

    // Power topology / PWR_DEVICE 2.0 shape.
    for (at, value) in [
        (TOPOLOGY + 1, 3u8),
        (TOPOLOGY + 2, 15),
        (TOPOLOGY + 3, 0),
        (TOPOLOGY + 3, 33),
        (TOPOLOGY + 4, 5), // relationship stride below 6 with entries present
    ] {
        let mut bad = Image::new();
        bad.rom[at] = value;
        assert_none(&bad, 7);
    }
    let mut bad = Image::new();
    bad.rom[TOPOLOGY + 6 + 8 * 22] = 2; // unknown relationship type
    assert_none(&bad, 7);

    // Power equation entry shape.
    for (at, value) in [(EQUATION + 1, 3u8), (EQUATION + 2, 24), (EQUATION + 3, 33)] {
        let mut bad = Image::new();
        bad.rom[at] = value;
        assert_none(&bad, 5);
    }
    let mut bad = Image::new();
    bad.rom[EQUATION + 0x10] = 0x08; // unknown equation entry type
    assert_none(&bad, 5);

    // Power policy 3.x shape and relationship table.
    for (at, value) in [
        (POLICY + 1, 0x1eu8),
        (POLICY + 2, 41),
        (POLICY + 3, 33),
        (POLICY_REL + 2, 2u8),
        (POLICY_REL + 1, 0u8), // relationship header shorter than its four dimension bytes
    ] {
        let mut bad = Image::new();
        bad.rom[at] = value;
        assert_none(&bad, 8);
    }
    let mut bad = Image::new();
    bad.rom[POLICY_REL + 3] = 33;
    assert_none(&bad, 8);

    // Null/missing table slots are refused by every group that reads them.
    for (slot, groups) in [
        (0x00usize, &[0usize][..]),
        (0x14, &[2, 3][..]),
        (0x20, &[2, 3][..]),
        (0x28, &[6, 7][..]),
        (0x2c, &[8][..]),
        (0x38, &[1][..]),
        (0x3c, &[7][..]),
        (0x40, &[5][..]),
        (0x44, &[8][..]),
        (0x48, &[2, 3][..]),
        (0x4c, &[8][..]),
        (0x6c, &[5][..]),
    ] {
        let mut bad = Image::new();
        w32(&mut bad.rom, PERF + slot, 0);
        for &index in groups {
            assert_none(&bad, index);
        }
    }

    // Truncating the ROM inside a table is refused without a panic.
    for (end, index) in [
        (PSTATE + 100, 0usize),
        (VPSTATE + 100, 1),
        (VFE + 100, 2),
        (VFE + 100, 3),
        (EXT + 10, 4),
        (VOLT + 10, 5),
        (SENSOR + 40, 6),
        (TOPOLOGY + 50, 7),
        (POLICY + 90, 8),
    ] {
        let mut bad = Image::new();
        bad.rom.truncate(end);
        if let Some(vb) = Vbios::new(&bad.rom, BIT as u32, bad.rom.len() as u32, 0) {
            let mut buf = vec![0u8; GROUPS[index].region as usize];
            assert!(
                emit(&vb, index, &mut |at, b| buf[at as usize] = b).is_none(),
                "truncated at {end:#x} must refuse group {index}"
            );
        }
        // For cuts before the BIT/P token extent the VBIOS view itself is refused; the
        // remaining encoder calls must still not panic.
        if let Some(vb) = Vbios::new(&bad.rom, BIT as u32, bad.rom.len() as u32, 0) {
            for (group, g) in GROUPS.iter().enumerate() {
                let mut buf = vec![0u8; g.region as usize];
                let _ = emit(&vb, group, &mut |at, b| buf[at as usize] = b);
            }
        }
    }
}

#[test]
fn vfe_refuses_sparse_unknown_and_oversized_tables() {
    let base = Image::new();
    let vars = VFE_HEADER_BYTES + VFE_VARS * VFE_VARIABLE_BYTES;

    // A type-0 variable in the middle is an unsupported sparse table.
    let mut bad = base.rom.clone();
    bad[VFE + VFE_HEADER_BYTES] = EQU_DISABLED;
    let vb = Vbios::new(&bad, BIT as u32, bad.len() as u32, 0).unwrap();
    assert!(emit(&vb, 2, &mut |_, _| {}).is_none());

    // A non-zero equation after a disabled one is sparse and refused.
    let mut bad = base.rom.clone();
    bad[VFE + vars + 24] = EQU_DISABLED;
    let vb = Vbios::new(&bad, BIT as u32, bad.len() as u32, 0).unwrap();
    assert!(emit(&vb, 2, &mut |_, _| {}).is_none());
    assert!(emit(&vb, 3, &mut |_, _| {}).is_none());

    // Unknown variable and equation types refuse both VFE groups.
    let mut bad = base.rom.clone();
    bad[VFE + VFE_HEADER_BYTES] = 6;
    let vb = Vbios::new(&bad, BIT as u32, bad.len() as u32, 0).unwrap();
    assert!(emit(&vb, 2, &mut |_, _| {}).is_none());
    assert!(emit(&vb, 3, &mut |_, _| {}).is_none());
    let mut bad = base.rom.clone();
    bad[VFE + vars] = 5;
    let vb = Vbios::new(&bad, BIT as u32, bad.len() as u32, 0).unwrap();
    assert!(emit(&vb, 2, &mut |_, _| {}).is_none());
    assert!(emit(&vb, 3, &mut |_, _| {}).is_none());

    // An unknown fuse field refuses both VFE groups.
    let mut bad = base.rom.clone();
    bad[VFE + VFE_HEADER_BYTES + 2 * VFE_VARIABLE_BYTES + 9] = 0x99;
    let vb = Vbios::new(&bad, BIT as u32, bad.len() as u32, 0).unwrap();
    assert!(emit(&vb, 2, &mut |_, _| {}).is_none());
    assert!(emit(&vb, 3, &mut |_, _| {}).is_none());

    // Fuse flags outside bits 0-1 refuse both VFE groups; supported flags encode.
    for flags in [4u8, 0x80] {
        let mut bad = base.rom.clone();
        bad[VFE + VFE_HEADER_BYTES + 2 * VFE_VARIABLE_BYTES + 12] = flags;
        let vb = Vbios::new(&bad, BIT as u32, bad.len() as u32, 0).unwrap();
        assert!(emit(&vb, 2, &mut |_, _| {}).is_none());
        assert!(emit(&vb, 3, &mut |_, _| {}).is_none());
    }
    let mut supported = base.rom.clone();
    supported[VFE + VFE_HEADER_BYTES + 2 * VFE_VARIABLE_BYTES + 12] = 3;
    let vb = Vbios::new(&supported, BIT as u32, supported.len() as u32, 0).unwrap();
    assert!(emit(&vb, 2, &mut |_, _| {}).is_some());
    assert!(emit(&vb, 3, &mut |_, _| {}).is_some());

    // More than 128 leading equations exceeds the 128-bit dependency masks.
    let mut bad = base.rom.clone();
    let equ_count = 129usize;
    bad[VFE + 5] = equ_count as u8;
    for i in VFE_EQU_LEAD..equ_count {
        let at = VFE + vars + i * VFE_EQUATION_BYTES;
        bad[at] = EQU_QUADRATIC;
        bad[at + 1] = 0;
        bad[at + 2] = 0xff;
        bad[at + 23] = 1;
    }
    let vb = Vbios::new(&bad, BIT as u32, bad.len() as u32, 0).unwrap();
    assert!(emit(&vb, 2, &mut |_, _| {}).is_none());
    assert!(emit(&vb, 3, &mut |_, _| {}).is_none());
}

#[test]
fn vfe_refuses_rom_vfield_descriptor_mismatches() {
    let base = Image::new();

    // The ROM VFIELD descriptor must agree with the fixed fuse descriptor.
    let mut bad = base.rom.clone();
    let field = VFIELD_FIELDS + 3;
    assert_eq!(bad[field], 0x07);
    w16(&mut bad, field + 1, 9 << 5); // bit range stop 11 -> 9
    let vb = Vbios::new(&bad, BIT as u32, bad.len() as u32, 0).unwrap();
    assert!(emit(&vb, 2, &mut |_, _| {}).is_none());
    assert!(emit(&vb, 3, &mut |_, _| {}).is_none());
    let mut bad = base.rom.clone();
    w32(&mut bad, VFIELD_REGS + 3 + 1, 0x214a0); // register changed
    let vb = Vbios::new(&bad, BIT as u32, bad.len() as u32, 0).unwrap();
    assert!(emit(&vb, 2, &mut |_, _| {}).is_none());
    assert!(emit(&vb, 3, &mut |_, _| {}).is_none());

    // Missing, malformed or mismatched VFIELD tables refuse both VFE groups.
    for (at, value) in [
        (VFIELD_FIELDS, 0x11u8),
        (VFIELD_FIELDS + 1, 4),
        (VFIELD_FIELDS + 2, 0),
        (VFIELD_FIELDS + 3, 0x99),
        (VFIELD_FIELDS + 6, 0x07), // duplicate field id
        (VFIELD_REGS, 0x11),
        (VFIELD_REGS + 1, 14),
        (VFIELD_REGS + 2, 0),
        (VFIELD_REGS + 3, 0x00), // not REG/DWORD
    ] {
        let mut bad = base.rom.clone();
        bad[at] = value;
        let vb = Vbios::new(&bad, BIT as u32, bad.len() as u32, 0).unwrap();
        assert!(emit(&vb, 2, &mut |_, _| {}).is_none(), "offset {at:#x}");
        assert!(emit(&vb, 3, &mut |_, _| {}).is_none(), "offset {at:#x}");
    }
    let mut bad = base.rom.clone();
    w16(&mut bad, VIRT, 0); // null VFIELD table pointer
    let vb = Vbios::new(&bad, BIT as u32, bad.len() as u32, 0).unwrap();
    assert!(emit(&vb, 2, &mut |_, _| {}).is_none());
    assert!(emit(&vb, 3, &mut |_, _| {}).is_none());

    // Other groups do not read the VFIELD tables.
    let mut bad = base.rom.clone();
    bad[VFIELD_FIELDS] = 0x11;
    let vb = Vbios::new(&bad, BIT as u32, bad.len() as u32, 0).unwrap();
    assert!(emit(&vb, 0, &mut |_, _| {}).is_some());
}

#[test]
fn vfe_refuses_invalid_variable_and_equation_references() {
    let vars = VFE_HEADER_BYTES + VFE_VARS * VFE_VARIABLE_BYTES;
    let var = |i: usize| VFE + VFE_HEADER_BYTES + i * VFE_VARIABLE_BYTES;
    let equ = |i: usize| VFE + vars + i * VFE_EQUATION_BYTES;

    // VAR_PRODUCT operands must be earlier, enabled variables.
    for (at, value) in [
        (var(6) + 9, 6u8), // self
        (var(6) + 9, 7),   // later variable
        (var(6) + 10, 8),  // past the variable table
        (var(7) + 9, 7),   // self
    ] {
        let mut bad = Image::new();
        bad.rom[at] = value;
        assert_none(&bad, 2);
        assert_none(&bad, 3);
    }

    // Sensed-temperature variables must name a present thermal channel.
    for channel in [2u8, 255] {
        let mut bad = Image::new();
        bad.rom[var(1) + 9] = channel;
        assert_none(&bad, 2);
        assert_none(&bad, 3);
    }

    // Unresolved variable, successor, branch and output-type references.
    for (at, value) in [
        (equ(0) + 1, VFE_VARS as u8),      // variable past the table
        (equ(5) + 1, VFE_VARS as u8),      // FXP variable past the table
        (equ(0) + 2, 0xfe),                // successor out of range
        (equ(0) + 2, VFE_EQU_LEAD as u8),  // successor names a disabled entry
        (equ(3) + 11, VFE_EQU_LEAD as u8), // MINMAX branch disabled
        (equ(3) + 12, 0xff),               // MINMAX branch unset
        (equ(4) + 15, VFE_EQU_LEAD as u8), // COMPARE branch disabled
        (equ(4) + 16, 0xff),               // COMPARE branch unset
        (equ(0) + 23, 5),                  // output type past the GP100 range
        (equ(0) + 2, 5),                   // successor names an omitted FXP entry
        (equ(3) + 11, 5),                  // MINMAX branch names an omitted FXP entry
        (equ(4) + 16, 5),                  // COMPARE branch names an omitted FXP entry
    ] {
        let mut bad = Image::new();
        bad.rom[at] = value;
        assert_none(&bad, 2);
        assert_none(&bad, 3);
    }

    // A cycle between equations is refused.
    let mut cycle = Image::new();
    cycle.rom[equ(0) + 2] = 1;
    cycle.rom[equ(1) + 2] = 0;
    assert_none(&cycle, 2);
    assert_none(&cycle, 3);
}

#[test]
fn pwr_device_refuses_invalid_channels_and_summation_ranges() {
    let rel = TOPOLOGY + 6 + 8 * 22;

    // Relationship channels must name a channel present in the PWR_DEVICE mask.
    for ch in [7u8, 32] {
        let mut bad = Image::new();
        bad.rom[rel + 1] = ch;
        assert_none(&bad, 7);
        assert!(pwr_device_status_shape(&bad.vbios()).is_none());
    }

    // Summation ranges must be ordered and every slot present in the final mask.
    let mut bad = Image::new();
    bad.rom[TOPOLOGY + 6 + 14] = 2; // row 0: first > last
    bad.rom[TOPOLOGY + 6 + 15] = 1;
    assert_none(&bad, 7);
    assert!(pwr_device_status_shape(&bad.vbios()).is_none());

    let mut bad = Image::new();
    bad.rom[TOPOLOGY + 6 + 14] = 0; // row 0: range 0..=2, slot 2 absent
    bad.rom[TOPOLOGY + 6 + 15] = 2;
    assert_none(&bad, 7);
    assert!(pwr_device_status_shape(&bad.vbios()).is_none());

    // The range check also applies to the fallback subgroup.
    let mut bad = Image::new();
    bad.rom[TOPOLOGY + 4] = 0;
    bad.rom[TOPOLOGY + 5] = 0;
    bad.rom[TOPOLOGY + 6 + 14] = 0; // row 0: range 0..=3, slot 2 absent
    bad.rom[TOPOLOGY + 6 + 15] = 3;
    bad.rom[TOPOLOGY + 6 + 6 * 22 + 14] = 1;
    bad.rom[TOPOLOGY + 6 + 6 * 22 + 15] = 1;
    assert_none(&bad, 7);
    assert!(pwr_device_status_shape(&bad.vbios()).is_none());

    // The fallback relationship channel (1) must be in the device mask.
    let mut bad = Image::new();
    bad.rom[TOPOLOGY + 4] = 0;
    bad.rom[TOPOLOGY + 5] = 0;
    bad.rom[TOPOLOGY + 6 + 22] = 0; // row 1 is no longer a channel
    assert_none(&bad, 7);
    assert!(pwr_device_status_shape(&bad.vbios()).is_none());

    // Slots past the 32-bit mask are refused with and without a relationship table.
    for rel_table in [true, false] {
        for (first, last) in [(32u8, 32u8), (255, 255), (0, 32), (0, 255)] {
            let mut bad = Image::new();
            if !rel_table {
                bad.rom[TOPOLOGY + 4] = 0;
                bad.rom[TOPOLOGY + 5] = 0;
            }
            bad.rom[TOPOLOGY + 6 + 14] = first;
            bad.rom[TOPOLOGY + 6 + 15] = last;
            assert_none(&bad, 7);
            assert!(pwr_device_status_shape(&bad.vbios()).is_none());
        }
    }
}

#[test]
fn pwr_devices_refuses_invalid_physical_sensor_references() {
    // Physical channel 1's sensor byte +14 must name an enabled PWR_SENSOR row.
    let physical = TOPOLOGY + 6 + 22;
    for index in [2u8, 255] {
        let mut bad = Image::new();
        bad.rom[physical + 14] = index;
        assert_none(&bad, 7);
        assert!(pwr_device_status_shape(&bad.vbios()).is_none());
    }

    // A disabled sensor row (type 0) is refused.
    let mut bad = Image::new();
    bad.rom[SENSOR + 8] = 0;
    assert_none(&bad, 7);
    assert!(pwr_device_status_shape(&bad.vbios()).is_none());

    // An absent or malformed sensor table is refused for a topology with a
    // physical sensor.
    let mut bad = Image::new();
    w32(&mut bad.rom, PERF + 0x28, 0);
    assert_none(&bad, 7);
    assert!(pwr_device_status_shape(&bad.vbios()).is_none());
    let mut bad = Image::new();
    bad.rom[SENSOR] = 0x7f;
    assert_none(&bad, 7);
    assert!(pwr_device_status_shape(&bad.vbios()).is_none());

    // A topology without physical channels does not require the sensor table.
    let mut none = Image::new();
    for i in 0..8usize {
        none.rom[TOPOLOGY + 6 + 22 * i] = 0;
    }
    none.rom[TOPOLOGY + 4] = 0;
    none.rom[TOPOLOGY + 5] = 0;
    w32(&mut none.rom, PERF + 0x28, 0);
    let buf = none.emit_ok(7);
    assert_eq!(u32_at(&buf, 8), 0);
    assert_eq!(pwr_device_status_shape(&none.vbios()), Some((0, 0)));
}

#[test]
fn pwr_sensor_refuses_unsupported_external_device_types() {
    // External row 0 changed to an unsupported type (0x44).
    let mut bad = Image::new();
    bad.rom[EXT + 5] = 0x44;
    assert_none(&bad, 6);

    // Sensor row 0 points at the present but unsupported external row 2 (0x44).
    let mut bad = Image::new();
    bad.rom[SENSOR + 8 + 1] = 2;
    assert_none(&bad, 6);

    // An external device index at the E32 slot limit is refused even when the
    // DCB table has that row.
    let mut wide = Image::new();
    let ext = 0x3000usize;
    w16(&mut wide.rom, DCB + 18, ext as u16);
    wide.rom[ext..ext + 4].copy_from_slice(&[0x40, 5, 33, 4]);
    for i in 0..33usize {
        wide.rom[ext + 5 + 4 * i] = if i == 32 { 0x4e } else { 0xff };
    }
    wide.rom[SENSOR + 8 + 1] = 32;
    wide.rom[SENSOR + 8 + 21] = 0; // row 1 absent so only row 0 is checked
    assert_none(&wide, 6);

    // A supported external device type (0x45) still encodes its PMU class.
    let mut supported = Image::new();
    supported.rom[EXT + 5] = 0x45;
    let buf = supported.emit_ok(6);
    assert_eq!(u32_at(&buf, 0x20), 0x45);
    assert_eq!(buf[0x20 + 0x0c], 0);
}

#[test]
fn pwr_sensor_refuses_ina3221_gpio_event_selectors() {
    // Raw selector 0 is logical GPIO function 1, not an unset selector.
    for selector in [0u8, 1] {
        let mut bad = Image::new();
        bad.rom[SENSOR + 8 + 15] = selector;
        assert_none(&bad, 6);

        // Only the INA3221 (0x4e) has the event selector.
        bad.rom[EXT + 5] = 0x45;
        assert!(bad.emit(6).is_some());
    }

    // A selector without a logical function leaves the event mask zero.
    for selector in [0x13u8, 0xff] {
        let mut none = Image::new();
        none.rom[SENSOR + 8 + 15] = selector;
        let buf = none.emit_ok(6);
        assert_eq!(u32_at(&buf, 0x20 + 0x20), 0);
    }
}

#[test]
fn pwr_sensor_refuses_unestablished_internal_sensor_rows() {
    // Type 0x02 rows are refused because the class byte at descriptor +1 is
    // not established by GP100 stock evidence.
    for class in [0x5au8, 0x09, 0xff] {
        let mut bad = Image::new();
        bad.rom[SENSOR + 8] = 0x02;
        bad.rom[SENSOR + 8 + 1] = class;
        assert_none(&bad, 6);
    }
}

#[test]
fn pwr_policy_refuses_unknown_types_and_skips_only_empty_entries() {
    let row = |i: usize| POLICY + 0x20 + 42 * i;

    // Unknown non-empty entry types refuse the group and the TGP limits.
    for (at, value) in [(row(0), 0x05u8), (row(1), 0x05), (row(2), 0x01)] {
        let mut bad = Image::new();
        bad.rom[at] = value;
        assert_none(&bad, 8);
        assert!(pwr_policy_tgp_limits(&bad.vbios()).is_none());
    }

    // Established empty types are skipped and do not contribute to any mask.
    for ty in [0x00u8, 0x07] {
        let mut empty = Image::new();
        empty.rom[row(2)] = ty;
        let buf = empty.emit_ok(8);
        assert_eq!(u32_at(&buf, 8), 0x3);
        assert_eq!(u32_at(&buf, 0x28), 0x1);
        assert_eq!(u32_at(&buf, 0x2c), 0x1);
        assert_eq!(u32_at(&buf, 0x30), 0);
        assert_eq!(u32_at(&buf, 0x34), 0x2);

        // tgpPolicyIdx naming the empty row yields no TGP limits.
        empty.rom[POLICY + 0x0a] = 2;
        assert!(pwr_policy_tgp_limits(&empty.vbios()).is_none());
    }
}

#[test]
fn pwr_policy_rejects_empty_subgroup_count_above_capacity() {
    let mut bad = Image::new();
    bad.rom[POLICY_EMPTY + 3] = 33;
    assert_none(&bad, 8);

    // The count-only subgroup representation accepts the full 32-slot capacity.
    let mut full = Image::new();
    full.rom[POLICY_EMPTY + 3] = 32;
    let buf = full.emit_ok(8);
    let sub2 = 0xa0 + 32 * 0x1e0 + 0x10 + 32 * 0x30;
    assert_eq!(u16_at(&buf, sub2 + 4), 32);
}

#[test]
fn pwr_equation_header_counts_the_slot_span_of_a_sparse_table() {
    // Row 0 disabled: populated rows 1 and 2 span slots 0..3, so the header says 3.
    let mut image = Image::new();
    image.rom[EQUATION + 0x10] = 0;
    let buf = image.emit_ok(5);
    assert_eq!(u16_at(&buf, 4), 3);
    assert_eq!(u32_at(&buf, 8), 0x6);
}

#[test]
fn pwr_policy_refuses_populated_rows_past_the_sixteen_slots() {
    // A 17-row table whose row 16 is empty emits; populating row 16 is refused.
    let policy = 0x3000usize;
    let mut image = Image::new();
    w32(&mut image.rom, PERF + PWR_POLICY_TABLE, policy as u32);
    image.rom[policy..policy + 4].copy_from_slice(&[0x30, 0x20, 42, 17]);
    image.rom[policy + 0x0a] = 0xff;
    let row = |i: usize| policy + 0x20 + 42 * i;
    assert!(image.emit(8).is_some());
    image.rom[row(16)] = 0x04;
    image.rom[row(16) + 1] = 1;
    assert_none(&image, 8);
}

#[test]
fn pwr_policy_checks_channel_and_tgp_selector_against_the_emitted_sets() {
    let row = |i: usize| POLICY + 0x20 + 42 * i;

    // A policy channel must be in the PWR_DEVICE mask (0x7f here).
    let mut bad = Image::new();
    bad.rom[row(0) + 1] = 7;
    assert_none(&bad, 8);

    // tgpPolicyIdx names an emitted policy: not a missing row, not an empty row.
    let mut bad = Image::new();
    bad.rom[POLICY + 0x0a] = 3;
    assert_none(&bad, 8);
    let mut empty = Image::new();
    empty.rom[row(2)] = 0x00;
    empty.rom[POLICY + 0x0a] = 2;
    assert_none(&empty, 8);

    // An unset selector is accepted.
    let mut unset = Image::new();
    unset.rom[POLICY + 0x0a] = 0xff;
    assert!(unset.emit(8).is_some());
}

#[test]
fn pwr_device_refuses_channel_classes_other_than_empty_physical_and_summation() {
    // Only type 0 is an empty row; channel types 0x03, 0x10 and 0x11 are refused.
    // 0x10 has nonzero mode bits with a zero class nibble and must not be dropped.
    for ty in [0x03u8, 0x10, 0x11] {
        let mut bad = Image::new();
        bad.rom[TOPOLOGY + 6 + 22 * 7] = ty;
        assert_none(&bad, 7);
        assert!(pwr_device_status_shape(&bad.vbios()).is_none());
    }

    // Control: a class nibble 0 row is empty and does not block the topology.
    let mut empty = Image::new();
    empty.rom[TOPOLOGY + 6 + 22 * 7] = 0x00;
    assert!(empty.emit(7).is_some());
}

#[test]
fn pwr_device_poll_mask_keeps_channels_past_slot_eight() {
    // Nine physical channels on INA3221 sensor 0 (device type 0x4e): slot 8 stays polled.
    let topology = 0x3000usize;
    let mut image = Image::new();
    w32(&mut image.rom, PERF + 0x3c, topology as u32);
    image.rom[topology..topology + 6].copy_from_slice(&[0x20, 6, 22, 9, 6, 0]);
    for i in 0..9usize {
        let r = topology + 6 + 22 * i;
        image.rom[r] = 0x01;
        image.rom[r + 1] = i as u8;
        w16(&mut image.rom, r + 6, 0x1234);
    }
    let buf = image.emit_ok(7);
    assert_eq!(u32_at(&buf, 8), 0x1ff);
    assert_eq!(u32_at(&buf, 0x18), 0x1ff);
    assert_eq!(u32_at(&buf, 0x1c), 0x1ff);
}

// ------------------------------------------------------------------ bounded writes on junk input

/// Mutates the fixture's table bytes and checks every encoder either refuses or writes
/// only inside its declared region, never panicking on an overflowing offset or shift.
#[test]
fn writes_stay_in_region_on_mutated_roms() {
    let base = Image::new();
    let mut written = [0usize; GROUPS.len()];
    let mut x = 0x9e37_79b9_7f4a_7c15u64;
    for seed in 1..=500u64 {
        x ^= seed;
        let mut rom = base.rom.clone();
        let mut rnd = || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        for _ in 0..8 {
            let at = 0x200 + (rnd() as usize % (rom.len() - 0x200));
            rom[at] = (rnd() >> 8) as u8;
        }
        let Some(vb) = Vbios::new(&rom, BIT as u32, rom.len() as u32, 0) else {
            continue;
        };
        for (i, g) in GROUPS.iter().enumerate() {
            let mut n = 0usize;
            let _ = emit(&vb, i, &mut |at, _| {
                assert!(
                    at < g.region,
                    "class {:02x} wrote {at:#x} outside {:#x}",
                    g.class,
                    g.region
                );
                n += 1;
            });
            written[i] += n;
        }
        if let Some((mask, count)) = pwr_device_status_shape(&vb) {
            for i in 0..COPY_OUT.region as usize {
                let _ = copy_out_byte(mask, count, i);
            }
        }
    }
    for (i, g) in GROUPS.iter().enumerate() {
        assert!(written[i] > 0, "class {:02x} never wrote a byte", g.class);
    }
}

// ------------------------------------------------------------------ real P100 fixtures (optional)

fn read_real_rom(card: &str) -> Option<Vec<u8>> {
    read_real_rom_in(std::env::var_os("HOME").as_deref(), card)
}

fn read_real_rom_in(home: Option<&std::ffi::OsStr>, card: &str) -> Option<Vec<u8>> {
    let home = home?;
    let path = std::path::PathBuf::from(home).join(format!("nvdriver-test/vbios/gp100-{card}.rom"));
    let rom = match std::fs::read(&path) {
        Ok(rom) => rom,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return None,
        Err(err) => panic!("{card}: read {}: {err}", path.display()),
    };
    assert!(
        rom.len() >= 0x10000 && rom[..2] == [0x55, 0xaa],
        "{card}: not a ROM image"
    );
    Some(rom)
}

#[test]
fn real_rom_fixture_lookup_returns_none_without_home() {
    assert!(read_real_rom_in(None, "0a").is_none());
}

/// Groups that emit from the reference P100 VBIOS 86.00.41.00.06.
/// The remaining three PERF/PMGR groups use P100 VBIOS entry types these
/// encoders do not establish yet and must refuse (fail closed):
/// class 0x26 power equations (entry type 3), class 0x27 power sensors
/// (internal sensor type 2), class 0x29 power policies (entry types
/// 0x01/0x10/0x15/0x2a). Extending them needs a recorded PMU super-surface
/// or stock serializer evidence for each entry type.
const REAL_ROM_EMITS: [u8; 6] = [0x1c, 0x1b, 0x19, 0x1a, 0x2a, 0x28];
const REAL_ROM_REFUSES: [u8; 3] = [0x26, 0x27, 0x29];

fn check_real_rom(card: &str, rom: &[u8]) {
    let bit = super::super::rom_bit::locate_validated(rom).expect("validated BIT header") as u32;
    let vb = Vbios::new(rom, bit, 0, 0).unwrap_or_else(|| panic!("{card}: no P v2 token"));
    for &class in &REAL_ROM_EMITS {
        let index = GROUPS
            .iter()
            .position(|group| group.class == class)
            .unwrap_or_else(|| panic!("{card}: class {class:02x} not in GROUPS"));
        let group = GROUPS[index];
        let mut buf = vec![0u8; group.region as usize];
        assert!(
            emit(&vb, index, &mut |at, byte| buf[at as usize] = byte).is_some(),
            "{card}: class {class:02x} refused"
        );
        assert!(
            buf.iter().any(|&byte| byte != 0),
            "{card}: class {class:02x} empty"
        );
    }
    for &class in &REAL_ROM_REFUSES {
        let index = GROUPS
            .iter()
            .position(|group| group.class == class)
            .unwrap_or_else(|| panic!("{card}: class {class:02x} not in GROUPS"));
        assert!(
            emit(&vb, index, &mut |_, _| {}).is_none(),
            "{card}: class {class:02x} must stay refused until its P100 entry types are proven"
        );
    }
    assert!(pwr_device_status_shape(&vb).is_some(), "{card}");
    // The hard-coded fuse map matches the VFIELD tables the master GP100 parser reads.
    let image = super::super::gp100_vbios_tables::Gp100Rom::new(rom)
        .unwrap_or_else(|err| panic!("{card}: GP100 BIT: {err:?}"));
    let tables = super::super::gp100_vbios_tables::Gp100Tables::from_rom(&image)
        .unwrap_or_else(|err| panic!("{card}: GP100 tables: {err:?}"));
    let mut checked = 0;
    for &(id, word, register) in &FUSE {
        let Some((register_index, lo, hi)) = tables.vfe.field(id) else {
            continue;
        };
        let expected_word = (u32::from(hi - lo + 1) << 8) | u32::from(lo);
        let expected_register = tables
            .vfe
            .field_register(register_index)
            .unwrap_or_else(|| panic!("{card}: field {id:#04x} register missing"));
        assert_eq!(
            (expected_word, expected_register),
            (word, register),
            "{card}: fuse {id:#04x}"
        );
        checked += 1;
    }
    // The reference P100 VBIOS exposes five of the seven mapped ids; 0x0e/0x0f
    // belong to other fuse-variable tables.
    assert!(checked >= 5, "{card}: only {checked} fuse fields matched");
    println!(
        "{card}: {} GP100 PMU groups emit, {} stay refused, fuse descriptors match the real VBIOS",
        REAL_ROM_EMITS.len(),
        REAL_ROM_REFUSES.len()
    );
}

#[test]
fn real_p100_roms_emit_all_groups_when_fixture_present() {
    for card in ["0a", "09"] {
        match read_real_rom(card) {
            Some(rom) => check_real_rom(card, &rom),
            None => println!(
                "skipped: gp100_pmu_tables_real_rom_{card}: \
                 $HOME/nvdriver-test/vbios/gp100-{card}.rom not found"
            ),
        }
    }
}

/// Compare one first-SET byte with the post-ninth-SET stock surface, normalizing
/// only the mutation the stock sequence establishes: unset named-vpstate slots
/// (+0x28..+0x38 in class 0x1b) are 0x28 in the first SET and 0xff later.
fn oracle_byte_matches(group: &Group, offset: usize, ours: u8, stock: u8) -> bool {
    ours == stock
        || (group.class == 0x1b && (0x28..0x38).contains(&offset) && ours == 0x28 && stock == 0xff)
}

#[test]
fn p100_oracle_normalizes_only_the_established_post_set_vpstate_mutation() {
    let vpstate = &GROUPS[1];
    assert!(oracle_byte_matches(vpstate, 0x28, 0x28, 0xff));
    assert!(!oracle_byte_matches(vpstate, 0x28, 0x28, 0x29));
    assert!(!oracle_byte_matches(vpstate, 0x27, 0x28, 0xff));
    assert!(!oracle_byte_matches(&GROUPS[0], 0x28, 0x28, 0xff));
}

/// Optional oracle comparison: `NV_RS_P100_VBIOS=<prom.bin>` and
/// `NV_RS_P100_SURF=<surface.bin>` (stock super-surface after the ninth SET). The
/// legacy image is 0xf400 bytes and the extended image starts at 0x2d500 (#2277).
/// The emitted bytes are NVIDIA's first SET; only the established post-SET
/// mutation above is normalized. `REAL_ROM_REFUSES` groups must refuse and have no
/// bytes to compare.
#[test]
fn real_p100_oracle_matches_when_fixture_present() {
    let (Ok(rom_path), Ok(surf_path)) = (
        std::env::var("NV_RS_P100_VBIOS"),
        std::env::var("NV_RS_P100_SURF"),
    ) else {
        return;
    };
    let rom = std::fs::read(rom_path).unwrap();
    let surf = std::fs::read(surf_path).unwrap();
    let bit = super::super::rom_bit::locate_validated(&rom).expect("validated BIT header") as u32;
    let vb = Vbios::new(&rom, bit, 0xf400, 0x2d500 - 0xf400).expect("BIT 'P' v2 found");
    let mut differ = 0;
    for (index, group) in GROUPS.iter().enumerate() {
        let mut buf = vec![0u8; group.region as usize];
        let ok = emit(&vb, index, &mut |at, byte| buf[at as usize] = byte).is_some();
        if REAL_ROM_REFUSES.contains(&group.class) {
            assert!(!ok, "class {:02x} must stay refused", group.class);
            continue;
        }
        let stock = &surf[group.surface as usize..group.surface as usize + buf.len()];
        let diff = buf
            .iter()
            .zip(stock)
            .enumerate()
            .filter(|&(offset, (ours, stock))| !oracle_byte_matches(group, offset, *ours, *stock))
            .count();
        println!(
            "P100 class {:02x}: emit={} differ {diff} (stock nz {})",
            group.class,
            ok,
            stock.iter().filter(|&&byte| byte != 0).count()
        );
        assert!(ok, "class {:02x} refused", group.class);
        differ += diff;
    }
    assert_eq!(differ, 0);
}
