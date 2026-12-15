//! Opt-in profile for the captured TU106 board ROM and exact R620 firmware.
//!
//! R620's binary romOverride consumer patches its own RAM copy before BIT
//! reparse. It does not check length/span: this constructor admits only one
//! fully bounded four-byte value replacement, never a generic ROM patch API.
//! The caller must hash the same immutable, owned ROM passed here. Neither
//! construction nor serialization proves firmware use or physical BAR decode.

use super::bar_admission::{self, Snapshot};
use crate::le::idx;

const INVALID: i32 = -22;
pub const ROM_BYTES: usize = 0x10_0000;
pub const ROM_SHA256: [u8; 32] = [
    0x17, 0x02, 0xa9, 0x27, 0xf5, 0x82, 0xf4, 0x69, 0x4a, 0x6a, 0xf0, 0x01, 0x52, 0x04, 0x30, 0x5a,
    0x70, 0x2c, 0x2d, 0x25, 0x92, 0x20, 0x67, 0x07, 0xc3, 0xb7, 0xe2, 0x2b, 0x75, 0xa2, 0x4e, 0x3a,
];
pub const FWIMAGE_SHA256: [u8; 32] = [
    0xb5, 0xc5, 0x92, 0xfb, 0x34, 0xbb, 0x97, 0xee, 0x46, 0xf1, 0x35, 0x0c, 0x70, 0xfa, 0x97, 0x71,
    0xbf, 0x3f, 0xa5, 0xc7, 0x28, 0x35, 0xf0, 0xb4, 0x1f, 0x56, 0x0c, 0x2b, 0x8e, 0xe6, 0xd8, 0x90,
];
pub const NAME: &[u8] = b"romOverride00";
const PAYLOAD: [u8; 14] = [
    0x90, 0x06, 0x43, 0x00, 0x79, 0x48, 0xd8, 0x00, 0x00, 0x04, 0x81, 0x1b, 0x00, 0x00,
];

// Keep the bounded comparison in kernel-safe scalar code. Ordinary array
// equality lowered to an unsupported GOT-based memcmp in the native build.
// Unlike idx::eq, this retained fixed-size contract visits all 32 digest bytes
// even on mismatch; keep its accumulator instead of an early-return comparison.
fn digest_matches(actual: &[u8; 32], expected: &[u8; 32]) -> bool {
    let mut difference = 0u8;
    for i in 0..32 {
        difference |= core::hint::black_box(actual[i]) ^ expected[i];
    }
    difference == 0
}

pub fn firmware_matches(digest: &[u8; 32]) -> bool {
    digest_matches(digest, &FWIMAGE_SHA256)
}

/// All-zero storage is valid but not serializable. Only prepare creates an
/// admitted plan. Private bytes prevent caller-selected wildcard/offset/count.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Plan {
    payload: [u8; 14],
}

impl Plan {
    pub fn payload(&self) -> Result<&[u8], i32> {
        if !idx::eq(&self.payload, &PAYLOAD) {
            return Err(INVALID);
        }
        Ok(&self.payload)
    }
}

/// Pair the known PCI target with PMC rather than silently skipping a mismatch.
pub fn requested(enabled: bool, chip_id: u32, pci_identity: u32) -> Result<bool, i32> {
    if !enabled || (chip_id != 0x166 && pci_identity != 0x1f42_10de) {
        return Ok(false);
    }
    if chip_id != 0x166 || pci_identity != 0x1f42_10de {
        return Err(INVALID);
    }
    Ok(true)
}

pub fn prepare(before: &Snapshot, rom: &[u8], digest: &[u8; 32]) -> Result<Plan, i32> {
    bar_admission::validate(before)?;
    if before.resources.identity != 0x1f42_10de
        || before.resources.subsystem != 0x871d_1043
        || before.config[2] != 0x0300_00a1
        || before.resources.bars[1].bytes != 1 << 33
        || before.config[13] & 0xf80 != 0xb80
        || before.capability != 0x3fc00
        || before.control != 0xd01
        || rom.len() != ROM_BYTES
        || !digest_matches(digest, &ROM_SHA256)
    {
        return Err(INVALID);
    }
    // Exact captured PCIR, BIT header and B/I descriptors. Whole-image SHA
    // establishes uniqueness and the remaining bytes; do not scan for a similar
    // script on an unrecognized ROM. The slice checks also prove full spans.
    for (offset, expected) in [
        (0x170, &b"PCIR\xde\x10\x42\x1f"[..]),
        (0x1b0, &b"\xff\xb8BIT\x00\x00\x01\x0c\x06\x11\x46"[..]),
        (0x1c2, &b"B\x02\x25\x00\x3e\x02"[..]),
        (0x1d4, &b"I\x01\x24\x00\x83\x02"[..]),
        (0x23e, &b"\x00\x43\x06\x90\x79"[..]),
        (0x295, &b"\x20\xd8"[..]),
        (0xd843, &b"\x7a\x10\x86\x08\x00\x01\x10\x00\x00"[..]),
    ] {
        if !rom
            .get(offset..offset + expected.len())
            .is_some_and(|actual| idx::eq(actual, expected))
        {
            return Err(INVALID);
        }
    }
    // Keep the script's link bits; insert only the already-admitted override.
    // No host configuration or ROM write occurs here.
    let replacement = (0x1001u32 & !0xf80) | (before.config[13] & 0xf80);
    let mut plan = Plan { payload: PAYLOAD };
    idx::put_u32(&mut plan.payload, 10, replacement);
    plan.payload()?;
    Ok(plan)
}

#[cfg(test)]
pub(super) mod tests {
    extern crate std;
    use super::*;
    use crate::gpu::bar_admission::{Range, Resources};

    // Synthetic bytes with a supplied digest test constructor policy only.
    // The retained reference's tools/verify_bar_script.py hashes saved ROM/image
    // inputs and extracts native preparation methods; that native integration
    // and its execution are outside this portable prerequisite.
    pub(crate) fn fixture() -> (Snapshot, std::vec::Vec<u8>) {
        let bar = |start, bytes, flags| Range {
            start,
            bus: start,
            bytes,
            flags,
        };
        let before = Snapshot {
            resources: Resources {
                bars: [
                    bar(0xba00_0000, 1 << 24, 0x200),
                    bar(0x16_0000_0000, 1 << 33, 0x2200),
                    bar(0x15_0000_0000, 1 << 25, 0x2200),
                ],
                parents: [bar(0x10_0000_0000, 1 << 36, 0x2200); 2],
                domain: 0,
                bdf: 0xc00,
                identity: 0x1f42_10de,
                subsystem: 0x871d_1043,
                mapped_bar0: [0xba00_0000, 1 << 24],
            },
            config: [
                0x1f42_10de,
                2,
                0x0300_00a1,
                0x80_0010,
                0xba00_0000,
                12,
                0x16,
                12,
                0x15,
                0x871d_1043,
                0x9001_000b,
                0x0241_0001,
                0x1801,
                0xb80,
            ],
            read_mask: 0x3fff,
            rebar_offset: 0xbb0,
            rebar_header: 0x10015,
            control_offset: 0xbc0,
            capability: 0x3fc00,
            control: 0xd01,
            complete: true,
        };
        let mut rom = std::vec![0; ROM_BYTES];
        for (off, bytes) in [
            (0x170, &b"PCIR\xde\x10\x42\x1f"[..]),
            (0x1b0, &b"\xff\xb8BIT\x00\x00\x01\x0c\x06\x11\x46"[..]),
            (0x1c2, &b"B\x02\x25\x00\x3e\x02"[..]),
            (0x1d4, &b"I\x01\x24\x00\x83\x02"[..]),
            (0x23e, &b"\x00\x43\x06\x90\x79"[..]),
            (0x295, &b"\x20\xd8"[..]),
            (0xd843, &b"\x7a\x10\x86\x08\x00\x01\x10\x00\x00"[..]),
        ] {
            rom[off..off + bytes.len()].copy_from_slice(bytes);
        }
        (before, rom)
    }

    #[test]
    fn only_exact_admitted_profile_creates_nonwildcard_bounded_payload() {
        let (before, rom) = fixture();
        let original = rom.clone();
        for link in [0, 1, 0x1001] {
            let mut before = before;
            before.config[13] |= link;
            let plan = prepare(&before, &rom, &ROM_SHA256).unwrap();
            assert_eq!(plan.payload().unwrap(), &PAYLOAD);
        }
        assert_eq!(rom, original);
        assert_eq!(Plan::default().payload(), Err(INVALID));
        assert_eq!(requested(false, 0x166, 0), Ok(false));
        assert_eq!(requested(true, 0x174, 0x2489_10de), Ok(false));
        assert_eq!(requested(true, 0x166, 0x1f42_10de), Ok(true));
        assert_eq!(requested(true, 0x168, 0x1f42_10de), Err(INVALID));
        assert_eq!(requested(true, 0x166, 0x2489_10de), Err(INVALID));
    }

    #[test]
    fn scalar_helpers_preserve_exact_plan_and_original_rom_spans() {
        let (before, mut rom) = fixture();
        let plan = prepare(&before, &rom, &ROM_SHA256).unwrap();
        for byte in 0..PAYLOAD.len() {
            let mut altered = plan;
            altered.payload[byte] ^= 1;
            assert_eq!(altered.payload(), Err(INVALID), "payload byte {byte}");
        }
        // Exercise the final byte of each checked span, including the original
        // instruction value. The scalar helper must compare the entire span.
        for offset in [0x177, 0x1bb, 0x1c7, 0x1d9, 0x242, 0x296, 0xd84b] {
            rom[offset] ^= 1;
            assert_eq!(prepare(&before, &rom, &ROM_SHA256), Err(INVALID));
            rom[offset] ^= 1;
        }
        // The shared scalar store must retain all four little-endian bytes.
        assert_eq!(plan.payload().unwrap(), &PAYLOAD);
        assert_eq!(&plan.payload().unwrap()[10..], &[0x81, 0x1b, 0, 0]);
    }

    #[test]
    fn failed_admission_hash_identity_geometry_or_original_bytes_refuse() {
        let (before, mut rom) = fixture();
        for field in 0..9 {
            let mut bad = before;
            match field {
                0 => bad.complete = false,
                1 => bad.resources.identity ^= 1,
                2 => {
                    bad.resources.subsystem ^= 1;
                    bad.config[9] ^= 1;
                }
                3 => bad.config[2] ^= 1,
                4 => bad.resources.bars[1].bytes >>= 1,
                5 => bad.config[13] = 0x1001,
                6 => bad.capability = 0x1c00,
                7 => bad.control ^= 0x100,
                _ => bad.resources.mapped_bar0[0] ^= 0x100_0000,
            }
            assert_eq!(prepare(&bad, &rom, &ROM_SHA256), Err(INVALID));
        }
        let mut digest = ROM_SHA256;
        digest[31] ^= 1;
        assert_eq!(prepare(&before, &rom, &digest), Err(INVALID));
        assert_eq!(
            prepare(&before, &rom[..ROM_BYTES - 1], &ROM_SHA256),
            Err(INVALID)
        );
        for offset in [
            0x170, 0x176, 0x1b4, 0x1c3, 0x1d5, 0x242, 0x295, 0xd843, 0xd844, 0xd848,
        ] {
            rom[offset] ^= 1;
            assert_eq!(prepare(&before, &rom, &ROM_SHA256), Err(INVALID));
            rom[offset] ^= 1;
        }
    }
}
