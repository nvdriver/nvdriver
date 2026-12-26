extern crate std;

use super::*;
use crate::gpu::evo_v0205::evo_display_memory;
use crate::mmu::placement::{gp10x_compression_store, CompressionStore};
use crate::rmapi::slab::HostAlloc;
use std::vec::Vec;

/// L2 slices of a GTX 1070: 8 LTCs with 2 slices.
struct Cache {
    ltcs: u32,
    writes: Vec<(u32, u32)>,
    waits: Vec<(u32, u32)>,
    stuck: Option<u32>,
}

impl Cache {
    fn new() -> Self {
        Self {
            ltcs: 8,
            writes: Vec::new(),
            waits: Vec::new(),
            stuck: None,
        }
    }
}

impl RegisterIo for Cache {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        Ok(match offset {
            0x12_006c => self.ltcs,
            0x17_e26c => 0x100,
            0x14_0480..0x15_0480 if offset % 0x2000 == 0x480 => 0x2000_0000,
            _ => panic!("read {offset:#x}"),
        })
    }

    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.writes.push((offset, value));
        Ok(())
    }
}

impl CacheIo for Cache {
    fn wait_clear(&mut self, register: u32, mask: u32) -> Result<(), NvStatus> {
        self.waits.push((register, mask));
        if self.stuck == Some(register) {
            return Err(status::TIMEOUT);
        }
        Ok(())
    }
}

const fn memory(base: u64, bytes: u64) -> Extent {
    Extent {
        base,
        last: base + bytes - 1,
    }
}

fn tags(lines: u32) -> TagLines<HostAlloc> {
    TagLines::new(lines)
}

#[test]
fn a_clear_names_the_lines_and_waits_for_every_slice() {
    let mut cache = Cache::new();
    clear(
        &mut cache,
        Extent {
            base: 0x11,
            last: 0x50,
        },
    )
    .unwrap();
    assert_eq!(
        cache.writes,
        [(0x17_e270, 0x11), (0x17_e274, 0x50), (0x17_e26c, 0x104)]
    );
    assert_eq!(cache.waits.len(), 16);
    assert_eq!(
        cache.waits[..3],
        [(0x14_046c, 4), (0x14_066c, 4), (0x14_246c, 4)]
    );
    assert_eq!(cache.waits[15], (0x14_e66c, 4));
}

#[test]
fn a_slice_that_does_not_finish_fails_the_command() {
    let mut cache = Cache::new();
    cache.stuck = Some(0x14_246c);
    let lines = Extent { base: 1, last: 1 };
    assert_eq!(clear(&mut cache, lines), Err(status::TIMEOUT));
    assert_eq!(cache.waits.len(), 3);
    for ltcs in [0, 17] {
        let mut cache = Cache::new();
        cache.ltcs = ltcs;
        assert_eq!(run(&mut cache, CLEAN, CLEAN), Err(status::INVALID_STATE));
        assert!(cache.writes.is_empty());
    }
}

#[test]
fn the_store_of_a_gtx_1070() {
    const FB: u64 = 8 << 30;
    // The address and the lines of the closed driver.
    assert_eq!(
        gp10x_compression_store(0x221b_0008, 8, FB, 0x1_fffe_0000),
        Some(CompressionStore {
            base: 0x1_fefe_0000,
            bytes: 16 << 20,
            lines: 0x2_0000,
            word: 0x7_fbf8,
        })
    );
    // Below the display memory of this driver (stock divergence SD-285).
    let top = evo_display_memory(FB);
    let store = gp10x_compression_store(0x221b_0008, 8, FB, top).unwrap();
    assert_eq!((store.base, store.word), (0x1_fee8_0000, 0x7_fba0));
    assert_eq!(store.base + store.bytes, top);
    assert_eq!(u64::from(store.word) * 0x4000, store.base);
    // The end does not have to be aligned.
    let lower = gp10x_compression_store(0x221b_0008, 8, FB, top - 1).unwrap();
    assert_eq!(lower.base, store.base - 0x1_0000);
    assert_eq!(gp10x_compression_store(0, 8, FB, top), None);
    assert_eq!(gp10x_compression_store(0x221b_0008, 0, FB, top), None);
    assert_eq!(gp10x_compression_store(0x221b_0008, 8, FB, 0xff_ffff), None);
}

#[test]
fn an_allocation_gets_the_lowest_free_lines_in_a_row() {
    let mut tags = tags(0x21);
    let first = tags.allocate(&[memory(0x80_0000, 0x4_0000)]).unwrap();
    assert_eq!(first, Extent { base: 1, last: 4 });
    // Two pieces of memory share one run of lines.
    let second = tags
        .allocate(&[memory(0x100_0000, 0x2_0000), memory(0x200_0000, 0x1_0000)])
        .unwrap();
    assert_eq!(second, Extent { base: 5, last: 7 });
    tags.release(memory(0x80_0000, 0x4_0000));
    assert_eq!(
        tags.allocate(&[memory(0x300_0000, 0x5_0000)]),
        Some(Extent { base: 8, last: 12 })
    );
    assert_eq!(
        tags.allocate(&[memory(0x400_0000, 0x3_0000)]),
        Some(Extent { base: 1, last: 3 })
    );
    // 13 to 0x20 are left, and 4.
    assert_eq!(tags.allocate(&[memory(0x500_0000, 0x15_0000)]), None);
    assert_eq!(
        tags.allocate(&[memory(0x500_0000, 0x14_0000)]),
        Some(Extent { base: 13, last: 32 })
    );
    assert_eq!(tags.allocate(&[memory(0x600_0000, 0x2_0000)]), None);
    // All pieces of an allocation go together.
    tags.release(memory(0x100_0000, 0x2_0000));
    tags.release(memory(0x200_0000, 0x1_0000));
    assert_eq!(
        tags.allocate(&[memory(0x600_0000, 0x4_0000)]),
        Some(Extent { base: 4, last: 7 })
    );
}

#[test]
fn an_allocation_replaces_what_its_memory_had() {
    let mut tags = tags(0x100);
    tags.allocate(&[memory(0x80_0000, 0x4_0000)]).unwrap();
    // Nobody returned the lines of the memory above, and a part of it is used again.
    assert_eq!(
        tags.allocate(&[memory(0x82_0000, 0x1_0000)]),
        Some(Extent { base: 1, last: 1 })
    );
    let surface = tags
        .surface(memory(0x82_0000, 0x1_0000), 0xdb, PAGE_64K)
        .unwrap();
    assert_eq!(surface.pte_bits(0), 1 << 36);
    assert_eq!(
        tags.surface(memory(0x80_0000, 0x1_0000), 0xdb, PAGE_64K),
        Ok(Surface::plain(0xfe))
    );
}

#[test]
fn a_closed_store_hands_out_nothing_more() {
    let mut tags = tags(0x100);
    let used = memory(0x80_0000, 0x4_0000);
    tags.allocate(&[used]).unwrap();
    tags.close();
    assert_eq!(tags.allocate(&[memory(0x100_0000, 0x1_0000)]), None);
    assert!(tags.surface(used, 0xdb, PAGE_64K).unwrap().is_tagged());
}

#[test]
fn memory_that_is_not_whole_pages_gets_no_lines() {
    let mut tags = tags(0x100);
    for extents in [
        &[][..],
        &[memory(0x1000, 0x1_0000)],
        &[memory(0x1_0000, 0x1000)],
        &[memory(0x1_0000, 0x1_0000), memory(0x3_0000, 0x1_1000)],
        &[Extent {
            base: 0x1_0000,
            last: u64::MAX,
        }],
        &[Extent {
            base: 0x2_0000,
            last: 0xffff,
        }],
    ] {
        assert_eq!(tags.allocate(extents), None, "{extents:x?}");
    }
    assert_eq!(
        tags.allocate(&[memory(0, 0x1_0000)]),
        Some(Extent { base: 1, last: 1 })
    );
}

#[test]
fn only_a_whole_map_in_large_pages_shows_compressed_memory() {
    const COLOUR: u8 = 0xdb;
    let mut tags = tags(0x100);
    tags.allocate(&[memory(0x10_0000, 0x10_0000)]).unwrap();
    tags.allocate(&[memory(0x80_0000, 0x4_0000), memory(0xa0_0000, 0x4_0000)])
        .unwrap();

    let surface = tags
        .surface(memory(0x80_0000, 0x4_0000), COLOUR, PAGE_64K)
        .unwrap();
    assert!(surface.is_tagged());
    // A PTE of the closed driver with line 0x11 and kind 0xdb was 0xdb00_0110_0008_0001.
    assert_eq!(surface.pte_bits(0), 0x0000_0110_0000_0000);
    assert_eq!(surface.pte_bits(0x3_ffff), 0x14 << 36);
    assert_eq!(surface.kind, COLOUR);
    let second = tags
        .surface(memory(0xa0_0000, 0x4_0000), COLOUR, 0x20_0000)
        .unwrap();
    assert_eq!(second.pte_bits(0x1_0000), 0x16 << 36);
    // A part that starts at a page has its own lines.
    let part = tags
        .surface(memory(0x82_0000, 0x1_1000), COLOUR, PAGE_64K)
        .unwrap();
    assert_eq!(part.pte_bits(0), 0x13 << 36);

    // Memory without lines is shown without compression, and a kind without compression as it is.
    let untagged = memory(0x40_0000, 0x4_0000);
    assert_eq!(
        tags.surface(untagged, COLOUR, 0x1000),
        Ok(Surface::plain(0xfe))
    );
    assert_eq!(
        tags.surface(memory(0x80_0000, 0x1000), 0xfe, 0x1000),
        Ok(Surface::plain(0xfe))
    );
    assert_eq!(Surface::plain(0xfe).pte_bits(0x5_0000), 0);

    for (range, page) in [
        (memory(0x80_0000, 0x4_0000), 0x1000),
        (memory(0x80_1000, 0x1000), PAGE_64K),
        (memory(0x7f_0000, 0x5_0000), PAGE_64K),
        (memory(0x80_0000, 0x5_0000), PAGE_64K),
    ] {
        assert_eq!(
            tags.surface(range, COLOUR, page),
            Err(status::NOT_SUPPORTED),
            "{range:x?}"
        );
    }
}
