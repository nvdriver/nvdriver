//! Unit tests for Voltage Descriptor Table 5.0 parsing and regulator rounding.

extern crate std;

use super::*;
use crate::gpu::rom_bit::BitTokenId;
use std::{cell::Cell, rc::Rc, vec, vec::Vec};

const BIT_AT: usize = 0x100;
const PERF_AT: usize = 0x200;
const TABLE_AT: usize = 0x400;
const IMAGE_BYTES: u32 = 0x10_0000;
const PRI_FAULT: u32 = 0xbadf_5040;

struct VdtRom {
    bytes: Vec<u8>,
}

impl VdtRom {
    fn new(perf_size: u16, table_ptr: u32) -> Self {
        let mut rom = Self {
            bytes: vec![0; 0x800],
        };
        rom.put(BIT_AT, b"\xff\xb8BIT\0\x00\x01\x0c\x06\x01");
        rom.put(BIT_AT + 0x0c, &[b'P', 2]);
        rom.put16(BIT_AT + 0x0e, perf_size);
        rom.put16(BIT_AT + 0x10, PERF_AT as u16);
        let sum = rom.bytes[BIT_AT..BIT_AT + 0x0c]
            .iter()
            .fold(0u8, |acc, &b| acc.wrapping_add(b));
        rom.bytes[BIT_AT + 0x0b] = 0u8.wrapping_sub(sum);
        rom.put32(PERF_AT + BIT_P_SLOT as usize, table_ptr);
        rom
    }

    fn with_table(header_size: u8, entry_size: u8, count: u8, mode: u8) -> Self {
        let mut rom = Self::new(0x10, TABLE_AT as u32);
        rom.put(TABLE_AT, &[0x50, header_size, entry_size, count, mode]);
        rom
    }

    fn put(&mut self, at: usize, src: &[u8]) {
        self.bytes[at..at + src.len()].copy_from_slice(src);
    }

    fn put16(&mut self, at: usize, value: u16) {
        self.put(at, &value.to_le_bytes());
    }

    fn put32(&mut self, at: usize, value: u32) {
        self.put(at, &value.to_le_bytes());
    }

    fn put_volt_fields(&mut self, min: u32, max: u32, base: u32, scale: u32) {
        self.put32(TABLE_AT + 10, min);
        self.put32(TABLE_AT + 14, max);
        self.put32(TABLE_AT + 18, base);
        self.put32(TABLE_AT + 22, scale);
    }

    fn put_pwm(&mut self, hz_word: u32, min: u32, max: u32, base: u32, scale: u32) {
        self.put32(TABLE_AT + 6, hz_word);
        self.put_volt_fields(min, max, base, scale);
    }

    fn put_gpio(&mut self, mask: u8, set: u8, min: u32, max: u32, base: u32, scale: u32) {
        self.put(TABLE_AT + 6, &[mask, set]);
        self.put_volt_fields(min, max, base, scale);
    }

    fn image(&self) -> VbiosImage<impl FnMut(u32) -> Option<u32> + '_> {
        VbiosImage::open(|at| crate::le::get::u32(&self.bytes, at as usize), true).unwrap()
    }

    fn open_table(&self) -> (VbiosImage<impl FnMut(u32) -> Option<u32> + '_>, Table) {
        let mut image = self.image();
        let perf = image.token(BitTokenId::Perf, 2..=2, 4).unwrap();
        let table = vdt50(&mut image, &perf).unwrap();
        (image, table)
    }

    fn table(&self) -> Table {
        self.open_table().1
    }

    fn pwm(&self) -> Result<VbiosVoltPwmV50, VbiosError> {
        let (mut image, table) = self.open_table();
        vdt50_pwm(&mut image, table)
    }

    fn mode(&self) -> Result<u8, VbiosError> {
        let (mut image, table) = self.open_table();
        vdt50_mode(&mut image, table)
    }

    fn round_up(&self, uv: u32) -> Result<u32, VbiosError> {
        let (mut image, table) = self.open_table();
        vdt50_round_up(&mut image, table, uv)
    }

    fn image_with_nth_override(
        &self,
        bad_addr: u32,
        fail_on: usize,
        replacement: Option<u32>,
    ) -> (
        VbiosImage<impl FnMut(u32) -> Option<u32> + '_>,
        Rc<Cell<usize>>,
    ) {
        let hits = Rc::new(Cell::new(0usize));
        let counter = Rc::clone(&hits);
        let image = VbiosImage::open(
            move |at| {
                if at == bad_addr {
                    let n = counter.get() + 1;
                    counter.set(n);
                    if n >= fail_on {
                        return replacement;
                    }
                }
                crate::le::get::u32(&self.bytes, at as usize)
            },
            true,
        )
        .unwrap();
        (image, hits)
    }
}

fn volt22(uv: i32) -> u32 {
    (uv as u32) & 0x003f_ffff
}

fn open_mapped_image<'a>(
    rom: &'a VdtRom,
    start: u32,
    mapped: &[u8],
) -> VbiosImage<impl FnMut(u32) -> Option<u32> + 'a> {
    let bytes = &rom.bytes;
    let mapped = mapped.to_vec();
    VbiosImage::open(
        move |at| {
            if at >= start & !3 {
                let mut word = 0u32;
                for i in 0..4u32 {
                    let addr = (at & !3) + i;
                    let idx = addr.checked_sub(start).map(|d| d as usize);
                    let b = idx.and_then(|d| mapped.get(d)).copied().unwrap_or(0);
                    word |= u32::from(b) << (i * 8);
                }
                Some(word)
            } else {
                crate::le::get::u32(bytes, at as usize)
            }
        },
        true,
    )
    .unwrap()
}

#[test]
fn vdt50_accepts_minimum_and_extended_headers() {
    let rom = VdtRom::with_table(26, 0, 5, 0x03);
    let mut image = rom.image();
    let perf = image.token(BitTokenId::Perf, 2..=2, 4).unwrap();
    assert_eq!(
        vdt50(&mut image, &perf),
        Ok(Table {
            at: TABLE_AT as u32,
            version: 0x50,
            header_size: 26,
            entry_size: 0,
            count: 5,
            sub_size: 0,
            sub_count: 0,
            tail: 0,
        })
    );

    let rom = VdtRom::with_table(29, 4, 8, 0x00);
    let mut image = rom.image();
    let perf = image.token(BitTokenId::Perf, 2..=2, 4).unwrap();
    let table = vdt50(&mut image, &perf).unwrap();
    assert_eq!(table.form(), [29, 4, 8, 0, 0]);
}

#[test]
fn vdt50_rejects_missing_slot_bad_version_short_header_and_bounds() {
    // BIT 'P' token shorter than slot 0x0c + 4, with a nonzero pointer in slot 0x0c and a valid
    // header at TABLE_AT so length rejection is isolated from null-pointer rejection.
    let mut rom = VdtRom::new(0x0f, TABLE_AT as u32);
    rom.put(TABLE_AT, &[0x50, 26, 0, 0, 0x03]);
    let mut image = rom.image();
    let perf = image.token(BitTokenId::Perf, 2..=2, 4).unwrap();
    assert_eq!(vdt50(&mut image, &perf), Err(VbiosError::Absent));

    // Null pointer in BIT 'P' slot 0x0c.
    let rom = VdtRom::new(0x10, 0);
    let mut image = rom.image();
    let perf = image.token(BitTokenId::Perf, 2..=2, 4).unwrap();
    assert_eq!(vdt50(&mut image, &perf), Err(VbiosError::Absent));

    // Pointer outside the 1 MiB image.
    let rom = VdtRom::new(0x10, IMAGE_BYTES);
    let mut image = rom.image();
    let perf = image.token(BitTokenId::Perf, 2..=2, 4).unwrap();
    assert_eq!(vdt50(&mut image, &perf), Err(VbiosError::Bounds));

    // Wrong version bytes.
    for version in [0x00, 0x40, 0x51] {
        let mut rom = VdtRom::with_table(26, 0, 0, 0x03);
        rom.bytes[TABLE_AT] = version;
        let mut image = rom.image();
        let perf = image.token(BitTokenId::Perf, 2..=2, 4).unwrap();
        assert_eq!(
            vdt50(&mut image, &perf),
            Err(VbiosError::Version),
            "version {version:#x}"
        );
    }

    // Header size strictly smaller than 26.
    let rom = VdtRom::with_table(25, 0, 0, 0x03);
    let mut image = rom.image();
    let perf = image.token(BitTokenId::Perf, 2..=2, 4).unwrap();
    assert_eq!(vdt50(&mut image, &perf), Err(VbiosError::Version));

    // Header leaves the 1 MiB image by one byte.
    let rom = VdtRom::new(0x10, IMAGE_BYTES - 25);
    let mut image = open_mapped_image(&rom, IMAGE_BYTES - 25, &[0x50, 26, 0, 0]);
    let perf = image.token(BitTokenId::Perf, 2..=2, 4).unwrap();
    assert_eq!(vdt50(&mut image, &perf), Err(VbiosError::Bounds));

    // Read error and PRI fault on table header word.
    let rom = VdtRom::with_table(26, 0, 0, 0x03);
    for bad in [None, Some(PRI_FAULT)] {
        let (mut image, hits) = rom.image_with_nth_override(TABLE_AT as u32, 1, bad);
        let perf = image.token(BitTokenId::Perf, 2..=2, 4).unwrap();
        assert_eq!(vdt50(&mut image, &perf), Err(VbiosError::Unread));
        assert_eq!(hits.get(), 1);
    }
}

#[test]
fn vdt50_mode_masks_upper_nibble_and_propagates_read_errors() {
    for raw in [0x00u8, 0xf0, 0xf1, 0xa2, 0x53, 0xc4, 0xff] {
        let rom = VdtRom::with_table(26, 0, 0, raw);
        assert_eq!(rom.mode(), Ok(raw & 0x0f), "{raw:#x}");
    }

    let rom = VdtRom::with_table(26, 0, 0, 0x03);
    let table = rom.table();
    for bad in [None, Some(PRI_FAULT)] {
        let (mut image, hits) = rom.image_with_nth_override((TABLE_AT + 4) as u32, 1, bad);
        assert_eq!(vdt50_mode(&mut image, table), Err(VbiosError::Unread));
        assert_eq!(hits.get(), 1);
    }
}

#[test]
fn vdt50_pwm_masks_fields_sign_extends_and_checks_bounds() {
    // Exact lower/upper voltage limits, upper-bit masking on min/max, and upper-byte
    // stripping on base/offset_scale (byte 21 holds the PWM stride in packed tables).
    let mut rom = VdtRom::with_table(26, 0, 0, 0x03);
    rom.put_pwm(
        1_125_000,
        0xffe0_0000 | 400_000,
        0xffe0_0000 | 1_600_000,
        0xab00_0000 | volt22(-100_000),
        0xcd00_0000 | volt22(-500_000),
    );
    assert_eq!(
        rom.pwm(),
        Ok(VbiosVoltPwmV50 {
            min_uv: 400_000,
            max_uv: 1_600_000,
            base_uv: -100_000,
            offset_scale_uv: -500_000,
        })
    );

    // Equal min and max are accepted; sign_extend_volt_22 keeps bit 22 when bit 21 is 0
    // (stock `_nv000251rm` behavior).
    rom.put_pwm(0, 900_000, 900_000, 0x0040_0000, 0x001f_ffff);
    assert_eq!(
        rom.pwm(),
        Ok(VbiosVoltPwmV50 {
            min_uv: 900_000,
            max_uv: 900_000,
            base_uv: 4_194_304,
            offset_scale_uv: 2_097_151,
        })
    );

    // Minimum signed 22-bit base and scale.
    rom.put_pwm(0, 400_000, 1_600_000, 0x0020_0000, 0x0020_0000);
    assert_eq!(
        rom.pwm(),
        Ok(VbiosVoltPwmV50 {
            min_uv: 400_000,
            max_uv: 1_600_000,
            base_uv: -2_097_152,
            offset_scale_uv: -2_097_152,
        })
    );

    // Boundary rejections.
    for (name, min, max, scale) in [
        ("min below 400mV", 399_999, 1_200_000, 600_000),
        ("max above 1600mV", 600_000, 1_600_001, 600_000),
        ("min above max", 900_001, 900_000, 600_000),
        ("zero scale", 600_000, 1_200_000, 0),
        ("zero scale with high byte", 600_000, 1_200_000, 0xff00_0000),
    ] {
        rom.put_pwm(1_125_000, min, max, 600_000, scale);
        assert_eq!(rom.pwm(), Err(VbiosError::Bounds), "{name}");
    }

    // Read error / PRI fault on the word holding the last byte of each dword read by vdt50_pwm.
    rom.put_pwm(1_125_000, 600_000, 1_200_000, 600_000, 600_000);
    let table = rom.table();
    for off in [10u32, 14, 18, 22] {
        let last_word = (TABLE_AT as u32 + off + 3) & !3;
        for bad in [None, Some(PRI_FAULT)] {
            let (mut image, hits) = rom.image_with_nth_override(last_word, 1, bad);
            assert_eq!(
                vdt50_pwm(&mut image, table),
                Err(VbiosError::Unread),
                "off +{off}"
            );
            assert_eq!(hits.get(), 1, "off +{off} word {last_word:#x}");
        }
    }
}

#[test]
fn vdt50_round_up_dispatches_mode_nibble_and_rejects_unknown_modes() {
    for raw in [0x01u8, 0xf1, 0x04, 0x0f, 0xff] {
        let rom = VdtRom::with_table(26, 0, 0, raw);
        let (mut image, table) = rom.open_table();
        assert_eq!(
            vdt50_round_up(&mut image, table, 800_000),
            Err(VbiosError::Version),
            "mode {raw:#x}"
        );
    }

    // Upper nibble set still dispatches to mode 0.
    let mut rom = VdtRom::with_table(26, 4, 1, 0xf0);
    rom.put32(TABLE_AT + 26, (1 << 31) | 850_000);
    let (mut image, table) = rom.open_table();
    assert_eq!(vdt50_round_up(&mut image, table, 800_000), Ok(850_000));
}

#[test]
fn vdt50_round_up_mode0_respects_entry_size_masks_bounds_and_errors() {
    // entry_size < 4 is refused.
    for entry_size in [0u8, 3] {
        let rom = VdtRom::with_table(26, entry_size, 1, 0x00);
        let (mut image, table) = rom.open_table();
        assert_eq!(
            vdt50_round_up(&mut image, table, 800_000),
            Err(VbiosError::Version)
        );
    }

    // entry_size > 4 uses actual stride, ignores unused/zero entries, and masks bits 30:21.
    let mut rom = VdtRom::with_table(26, 6, 4, 0x00);
    let words = [
        (1 << 31) | (0x3ff << 21) | 925_000,
        (1 << 31) | 0x0020_0000, // low 21 bits == 0 -> ignored
        700_000,                 // bit 31 == 0 -> ignored
        (1 << 31) | 850_000,
    ];
    for (i, word) in words.into_iter().enumerate() {
        rom.put32(TABLE_AT + 26 + 6 * i, word);
    }
    for (uv, expected) in [
        (0, 850_000),
        (850_000, 850_000),
        (850_001, 925_000),
        (1_000_000, 925_000),
    ] {
        let (mut image, table) = rom.open_table();
        assert_eq!(vdt50_round_up(&mut image, table, uv), Ok(expected), "{uv}");
    }

    // Rows leaving the 1 MiB image are rejected by Table::whole().
    let rom = VdtRom::new(0x10, IMAGE_BYTES - 28);
    let mut image = open_mapped_image(&rom, IMAGE_BYTES - 28, &[0x50, 26, 4, 1, 0]);
    let perf = image.token(BitTokenId::Perf, 2..=2, 4).unwrap();
    let table = vdt50(&mut image, &perf).unwrap();
    assert_eq!(
        vdt50_round_up(&mut image, table, 800_000),
        Err(VbiosError::Bounds)
    );

    // Read error on the second row overrides both Ok and Absent results.
    // A 28-byte header aligns row 0 (0x41c) and row 1 (0x420) in separate words.
    let mut rom = VdtRom::with_table(28, 4, 2, 0x00);
    rom.put32(TABLE_AT + 28, (1 << 31) | 850_000);
    rom.put32(TABLE_AT + 32, (1 << 31) | 900_000);
    let table = rom.table();
    let second_row = (TABLE_AT + 32) as u32;
    for bad in [None, Some(PRI_FAULT)] {
        let (mut image, hits) = rom.image_with_nth_override(second_row, 1, bad);
        assert_eq!(
            vdt50_round_up(&mut image, table, 800_000),
            Err(VbiosError::Unread)
        );
        assert_eq!(hits.get(), 1);
    }
    rom.put32(TABLE_AT + 28, 0);
    let (mut image, hits) = rom.image_with_nth_override(second_row, 1, Some(PRI_FAULT));
    assert_eq!(
        vdt50_round_up(&mut image, table, 800_000),
        Err(VbiosError::Unread)
    );
    assert_eq!(hits.get(), 1);
}

#[test]
fn vdt50_round_up_mode2_gpio_edges_and_errors() {
    // MSB-only mask (0x80) has a contiguous 1-bit run; VIDs are 0 and 128.
    let mut rom = VdtRom::with_table(26, 0, 0, 0x52);
    rom.put_gpio(0x80, 0x01, 600_000, 1_240_000, 595_000, 5_000);
    for (uv, expected) in [(0, 600_000), (600_001, 1_240_000), (u32::MAX, 1_240_000)] {
        let (mut image, table) = rom.open_table();
        assert_eq!(vdt50_round_up(&mut image, table, uv), Ok(expected), "{uv}");
    }

    // Stock keeps the low byte of (limit - base) / step: quotient -1 wraps to VID 255.
    rom.put_gpio(0xff, 0x00, 990_000, 990_000, 1_000_000, 10_000);
    assert_eq!(rom.round_up(0), Ok(3_550_000));

    // Strictly negative computed endpoint is rejected (quotient 1000 wraps to 232 -> -768 mV).
    rom.put_gpio(0xff, 0x00, 0, 0, volt22(-1_000_000), 1_000);
    assert_eq!(rom.round_up(0), Err(VbiosError::Bounds));

    // Read errors on GPIO fields: +6 shares word 0x404 with mode byte +4 (read #1),
    // so fail on read #2; for the 32-bit fields (+10..+22), fail on the word holding the last byte.
    rom.put_gpio(0x1f, 0x00, 825_000, 1_212_500, 1_212_500, volt22(-12_500));
    let table = rom.table();
    for (off, target_word, fail_on) in [
        (6u32, (TABLE_AT as u32 + 6) & !3, 2usize),
        (10, (TABLE_AT as u32 + 13) & !3, 1),
        (14, (TABLE_AT as u32 + 17) & !3, 1),
        (18, (TABLE_AT as u32 + 21) & !3, 1),
        (22, (TABLE_AT as u32 + 25) & !3, 1),
    ] {
        let (mut image, hits) = rom.image_with_nth_override(target_word, fail_on, Some(PRI_FAULT));
        assert_eq!(
            vdt50_round_up(&mut image, table, 900_000),
            Err(VbiosError::Unread),
            "off +{off}"
        );
        assert_eq!(hits.get(), fail_on, "off +{off} word {target_word:#x}");
    }
}

#[test]
fn vdt50_round_up_mode3_pwm_frequency_mask_period_and_stride_edges() {
    // Upper byte of hz word is masked off; period == 4095 (PWM_MAX_PERIOD) is allowed.
    let mut rom = VdtRom::with_table(26, 0, 0, 0xa3);
    rom.put_pwm(0xff00_0000 | 26_368, 600_000, 1_009_500, 600_000, 409_500);
    for (uv, expected) in [
        (600_001, 600_100),
        (1_009_401, 1_009_500),
        (1_009_500, 1_009_500),
    ] {
        let (mut image, table) = rom.open_table();
        assert_eq!(vdt50_round_up(&mut image, table, uv), Ok(expected), "{uv}");
    }

    // Stride larger than 1 still includes full duty (4095).
    rom.bytes[TABLE_AT + 21] = 200;
    assert_eq!(rom.round_up(1_000_001), Ok(1_009_500));

    // hz = 26_367 gives period = 4096 (> PWM_MAX_PERIOD = 4095) -> Bounds.
    // hz = 0xff00_0000 masks to 0 -> Bounds.
    for (name, hz_word) in [("period 4096", 26_367), ("masked zero hz", 0xff00_0000)] {
        rom.put_pwm(hz_word, 600_000, 1_200_000, 600_000, 600_000);
        assert_eq!(rom.round_up(800_000), Err(VbiosError::Bounds), "{name}");
    }

    // Max 24-bit hz (0x00ff_ffff) gives period = 6 (100 mV steps exact).
    rom.put_pwm(0x00ff_ffff, 600_000, 1_200_000, 600_000, 600_000);
    for (uv, expected) in [(600_001, 700_000), (1_100_001, 1_200_000)] {
        assert_eq!(rom.round_up(uv), Ok(expected), "{uv}");
    }

    // Invalid vdt50_pwm fields propagate through mode 3.
    rom.put_pwm(1_125_000, 399_999, 1_200_000, 600_000, 600_000);
    assert_eq!(rom.round_up(800_000), Err(VbiosError::Bounds));

    // Stride larger than period keeps duty 0 and full duty (period = 6, stride = 255).
    rom.put_pwm(0x00ff_ffff, 600_000, 1_200_000, 600_000, 600_000);
    rom.bytes[TABLE_AT + 21] = 255;
    for (uv, expected) in [(0, 600_000), (600_001, 1_200_000)] {
        assert_eq!(rom.round_up(uv), Ok(expected), "{uv}");
    }

    // Read error on hz word (+6, read #2 of 0x404 after vdt50_mode) and stride byte (+21,
    // read #5 of 0x414 after base_uv bytes 20..21 and offset_scale_uv bytes 22..23).
    rom.put_pwm(1_125_000, 600_000, 1_200_000, 600_000, 600_000);
    let table = rom.table();
    for (off, fail_on) in [(6u32, 2usize), (21, 5)] {
        let aligned = (TABLE_AT as u32 + off) & !3;
        let (mut image, hits) = rom.image_with_nth_override(aligned, fail_on, Some(PRI_FAULT));
        assert_eq!(
            vdt50_round_up(&mut image, table, 800_000),
            Err(VbiosError::Unread),
            "off +{off}"
        );
        assert_eq!(hits.get(), fail_on, "off +{off} word {aligned:#x}");
    }
}
