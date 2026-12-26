//! PTE kinds of compressed video memory on Pascal (MMU format 2).
//!
//! A kind tells the L2 cache how a surface is laid out. The compressed ones also need a tag line per 64 KiB in the PTE
//! ([`crate::gpu::cbc_compbit`]); without one the same surface is mapped with its uncompressed kind.
//!
//! Every function here gives what the closed 580.178.04 driver gives on a GP104 for all inputs (the hashes in the
//! tests are of the outputs of its own instructions).

/// `NVOS32_ATTR2`: bits 1:0 at `PREFER_NO_ZBC`.
const NO_ZBC: u32 = 1;
/// `NVOS32_ATTR_FORMAT` (bits 17:16).
const BLOCK_LINEAR: u32 = 2;

/// `memmgrVerifyComprAttrs` (`_nv044132rm`): whether a request with the surface type `surface` and `NVOS32_ATTR_FORMAT`
/// `format` may have `NVOS32_ATTR_COMPR` `compression`.
pub const fn may_compress(surface: u32, format: u32, compression: u32) -> bool {
    match compression {
        0 => true,
        3 => false,
        _ => format == BLOCK_LINEAR || matches!(surface, 0 | 1 | 8 | 13),
    }
}

/// The compressed kind that `memmgrChooseKind` (`_nv043843rm`) picks for a request with the surface type `surface`,
/// `NVOS32_ATTR` and `NVOS32_ATTR2`. `None`: compression has no kind for it, and it gets the uncompressed one.
pub fn compressed_kind(surface: u32, attr: u32, attr2: u32) -> Option<u8> {
    if attr >> 16 & 3 != BLOCK_LINEAR {
        return None;
    }
    let kind = match surface {
        0 | 2 | 3 | 8 | 10 | 12 | 15 => colour_kind(attr),
        1 => depth_kind(attr, attr2),
        _ => 0,
    };
    (kind != 0).then_some(kind)
}

/// `_nv043831rm`: colour with 32, 64 and 128 bits per sample, by `NVOS32_ATTR_AA_SAMPLES`.
fn colour_kind(attr: u32) -> u8 {
    const BY_SAMPLES: [[u8; 11]; 3] = [
        [
            0xdb, 0xcc, 0x2c, 0x2c, 0, 0xe5, 0xe5, 0x2c, 0x2c, 0xe5, 0xe5,
        ],
        [
            0xe9, 0xcd, 0x2d, 0x2d, 0, 0xf3, 0xf3, 0x2d, 0x2d, 0xf3, 0xf3,
        ],
        [
            0xf5, 0xf7, 0xf9, 0xf9, 0, 0xfb, 0xfb, 0xf9, 0xf9, 0xfb, 0xfb,
        ],
    ];
    let samples = (attr >> 4 & 0xf) as usize;
    match attr & 7 {
        depth @ 4..=6 => BY_SAMPLES[depth as usize - 4]
            .get(samples)
            .copied()
            .unwrap_or(0),
        _ => 0,
    }
}

/// `_nv043836rm`: depth and stencil, by `NVOS32_ATTR_{ZS_PACKING,Z_TYPE,AA_SAMPLES}`.
fn depth_kind(attr: u32, attr2: u32) -> u8 {
    let packing = attr >> 19 & 7;
    if packing == 0 && attr & 7 == 1 {
        return 0x2b; // S8
    }
    // The kinds of a format follow each other: for 1, 2, 4 and 8 samples, and for the four modes with virtual
    // samples. 0: the format has none.
    let (plain, coverage) = match (attr >> 18 & 1, packing) {
        // Z16
        (0, 7) if attr2 & 0x8000 != 0 => (0x02, 0),
        (0, 7) => (0x36, 0),
        // Z24S8
        (0, 0) => (0x51, 0),
        (0, 3) => (0x51, 0x6f),
        // S8Z24
        (0, 1) => (0x17, 0),
        (0, 4) => (0x17, 0x3a),
        (0, 6) => (0, 0xa3),
        // ZF32 and ZF32_X24S8
        (1, 2) => (0x86, 0),
        (1, 5) => (0xce, 0xbf),
        _ => (0, 0),
    };
    let (first, step) = match attr >> 4 & 0xf {
        samples @ (0 | 1) => (plain, samples),
        2 | 3 => (plain, 2),
        5 => (plain, 3),
        7 => (coverage, 1),
        8 => (coverage, 0),
        9 => (coverage, 2),
        10 => (coverage, 3),
        _ => (0, 0),
    };
    if first == 0 {
        return 0;
    }
    // Z24S8 and S8Z24 with virtual samples have a second set without fast clears.
    let set = if matches!(first, 0x3a | 0x6f) && attr2 & 3 == NO_ZBC {
        4
    } else {
        0
    };
    first + step as u8 + set
}

/// `memmgrIsKind(COMPRESSIBLE)` (`_nv044014rm`, operation 5): a PTE of this kind has a tag line.
pub const fn is_compressed(kind: u8) -> bool {
    !matches!(
        kind,
        0x00 | 0x01
            | 0x11
            | 0x26..=0x2a
            | 0x46
            | 0x5b..=0x5e
            | 0x60..=0x62
            | 0x6b..=0x6e
            | 0x7b
            | 0x8b..=0x8e
            | 0x93..=0x96
            | 0xa7..=0xaa
            | 0xaf..=0xb2
            | 0xc3
            | 0xc9..=0xcb
            | 0xfc..=0xff
    )
}

/// `memmgrIsKind(ZBC)` (`_nv044014rm`, operation 1): a surface of this kind can be cleared through its tags alone.
pub const fn has_fast_clear(kind: u8) -> bool {
    is_compressed(kind)
        && !matches!(
            kind,
            0x07..=0x0b
                | 0x12..=0x16
                | 0x2b
                | 0x2e..=0x31
                | 0x3e..=0x41
                | 0x47..=0x4b
                | 0x63..=0x66
                | 0x73..=0x76
                | 0x7c..=0x80
                | 0x97..=0x9a
                | 0xb3..=0xb6
                | 0xdc
                | 0xe3
                | 0xea
                | 0xf1
        )
}

/// `memmgrGetUncompressedKind` (`_nv043973rm`): the kind with the same layout and no tags. A kind that the chip does
/// not have, for which the closed driver gives none, stays as it is.
pub const fn uncompressed(kind: u8) -> u8 {
    match kind {
        0x02..=0x05 | 0x07..=0x0a | 0x36..=0x39 | 0x5f => 0x01,
        0x17..=0x1a | 0x1c..=0x1f => 0x11,
        0x2b => 0x2a,
        0x4c..=0x4f | 0x51..=0x54 => 0x46,
        0x81..=0x84 | 0x86..=0x89 => 0x7b,
        0xce..=0xd1 | 0xd3..=0xd6 => 0xc3,
        0x2c | 0x2d | 0xcc | 0xcd | 0xd8 | 0xda..=0xdd | 0xdf..=0xeb | 0xed..=0xfb => 0xfe,
        // Virtual samples: three sets of four kinds for each uncompressed set.
        0x32..=0x35 | 0x67..=0x6a => kind - 0x0c,
        0x3a..=0x3d | 0x6f..=0x72 | 0x9f..=0xa2 | 0xbb..=0xbe => kind - 0x14,
        0x3e..=0x41 | 0x73..=0x76 | 0xa3..=0xa6 | 0xbf..=0xc2 => kind - 0x18,
        _ => kind,
    }
}

#[cfg(test)]
#[path = "pascal_kinds_tests.rs"]
mod tests;
