extern crate std;

use super::*;
use crate::rmapi::fuzz_tests::{fnv, FNV_START};
use std::vec::Vec;

fn hash_of(bytes: &[u8]) -> u64 {
    let mut hash = FNV_START;
    fnv(&mut hash, bytes);
    hash
}

fn set_of(is_member: impl Fn(u8) -> bool) -> [u64; 4] {
    let mut words = [0; 4];
    for kind in (0..=255u8).filter(|&kind| is_member(kind)) {
        words[usize::from(kind) / 64] |= 1 << (kind % 64);
    }
    words
}

/// All surface types, formats, depths, sample modes and depth formats, with the `NVOS32_ATTR2` bits that matter.
#[test]
fn a_request_gets_the_compressed_kind_of_the_closed_driver() {
    let mut kinds = Vec::new();
    for surface in 0..18 {
        for attr in 0..4 * 8 * 16 * 2 * 8 {
            let attr = (attr >> 11 & 3) << 16
                | (attr >> 8 & 7)
                | (attr >> 4 & 0xf) << 4
                | (attr >> 3 & 1) << 18
                | (attr & 7) << 19;
            for attr2 in [0, 1, 2, 3, 0x8000, 0x8001] {
                kinds.push(compressed_kind(surface, attr, attr2).unwrap_or(0));
            }
        }
    }
    assert_eq!(kinds.len(), 884_736);
    assert_eq!(kinds.iter().filter(|&&kind| kind != 0).count(), 22_770);
    assert_eq!(hash_of(&kinds), 0xb8df_fa92_a945_b103);
}

/// Of the 320 combinations of a surface type up to 19, a format and a compression, the closed driver refuses 176.
#[test]
fn the_requests_that_may_ask_for_compression() {
    let mut refused = Vec::new();
    for surface in 0..20 {
        for format in 0..4 {
            for compression in 0..4 {
                if !may_compress(surface, format, compression) {
                    refused.push((surface, format, compression));
                }
            }
        }
    }
    assert_eq!(refused.len(), 176);
    // 3 is never valid, and only colour, depth, primary and unused surfaces may have it in another format.
    assert_eq!(refused.iter().filter(|request| request.2 == 3).count(), 80);
    assert!(refused.iter().all(|&(surface, format, compression)| {
        compression == 3 || format != 2 && !matches!(surface, 0 | 1 | 8 | 13)
    }));
}

#[test]
fn the_sets_of_kinds_are_those_of_the_closed_driver() {
    assert_eq!(
        set_of(is_compressed),
        [
            0xffff_f83f_fffd_fffc,
            0xf7ff_87f8_87ff_ffbf,
            0xfff8_787f_ff87_87ff,
            0x0fff_ffff_ffff_f1f7,
        ]
    );
    assert_eq!(
        set_of(has_fast_clear),
        [
            0x3ffc_303f_ff81_f07c,
            0x0787_8780_87ff_f03c,
            0xff80_787f_f807_87fe,
            0x0ffd_fbf7_efff_f1f7,
        ]
    );
}

#[test]
fn the_kinds_without_compression_are_those_of_the_closed_driver() {
    let kinds: Vec<u8> = (0..=255).map(uncompressed).collect();
    assert_eq!(hash_of(&kinds), 0x9fb2_d9f3_dfc8_9dfb);
    // A kind that is still compressed is one that the chip does not have.
    assert!((0..=255).all(|kind| !is_compressed(uncompressed(kind)) || uncompressed(kind) == kind));
}

/// What the requests of OpenGL and Vulkan programs got from the closed driver on a GTX 1070.
#[test]
fn the_kinds_of_recorded_requests() {
    for (surface, attr, attr2, kind) in [
        (0, 0x0002_2004, 4, 0xdb),
        (0, 0x0002_2005, 4, 0xe9),
        (0, 0x0002_2006, 4, 0xf5),
        (0, 0x0002_2014, 4, 0xcc),
        (0, 0x0002_2015, 4, 0xcd),
        (0, 0x0002_2016, 4, 0xf7),
        (1, 0x0002_2001, 4, 0x2b),
        (1, 0x003a_2002, 4, 0x36),
        (1, 0x003a_2012, 4, 0x37),
        (1, 0x0022_2004, 4, 0x17),
        (1, 0x000a_2004, 4, 0x17),
        (1, 0x0016_2004, 4, 0x86),
        (1, 0x002e_2005, 4, 0xce),
        (1, 0x002e_2015, 4, 0xcf),
    ] {
        assert_eq!(
            compressed_kind(surface, attr, attr2),
            Some(kind),
            "{attr:x}"
        );
    }
    // 8 and 16 bits per sample.
    assert_eq!(compressed_kind(0, 0x0002_2001, 4), None);
    assert_eq!(compressed_kind(0, 0x0002_2002, 4), None);
}
