use super::*;
use crate::gpu::legacy_hal::mmu_v1::{encode_tlb_invalidate_mmio, TlbInvalidateParams};
use crate::gpu::legacy_hal::MmioOp;
use crate::gpu::pmu_surface_size::super_surface;
extern crate std;
use std::{format, string::String, vec::Vec};
use Memory::{Framebuffer, System};

/// Where the recorded GTX 750 Ti has its tables.
const ROOT: u64 = 0x7fd8_1000;
const TABLE: u64 = 0x7fc4_8000;

#[test]
fn a_recorded_start_maps_the_same_pages() {
    let recorded: Vec<&str> = include_str!("pmu_space_gm107/gm107_mappings.txt")
        .lines()
        .filter(|line| !line.starts_with('#'))
        .flat_map(str::split_whitespace)
        .collect();
    let invalidate = encode_tlb_invalidate_mmio(TlbInvalidateParams {
        pdb_phys: ROOT,
        pdb_is_sysmem: false,
        all_va: true,
        all_pdb: false,
        hubtlb_only: false,
        sys_membar: false,
        ack_type: 0,
    });
    let surface = super_surface(0x18, || false).bytes;

    let mut tables = Tables::new(ROOT, TABLE, 30 + 122 + 2).unwrap();
    let (offset, entry) = tables.root_entry();
    let mut ours: Vec<String> = Vec::from([format!("d:{offset:x}:{entry:x}")]);
    for (memory, address, bytes, va) in [
        (Framebuffer, 0x7fd2_0000, 0x1_d700, 0x800_0000),
        (Framebuffer, 0x7fca_6000, surface, 0x801_e000),
        (System, 0xff5d_a000, 0x19d0, 0x809_8000),
    ] {
        let mapping = tables.map(memory, address, bytes).unwrap();
        assert_eq!(mapping.va, va);
        ours.extend(mapping.map(|(offset, entry)| format!("t:{offset:x}:{entry:x}")));
        ours.extend(invalidate.iter().filter_map(|op| match op {
            MmioOp::Write32 { reg, val } => Some(format!("r:{reg:x}:{val:x}")),
            _ => None,
        }));
    }
    assert_eq!(ours, recorded);
}

#[test]
fn the_table_is_as_small_as_the_pages_allow() {
    for (pages, table) in [
        (0, None),
        (1, Some((0x8000, PdeSize::Eighth))),
        (0x1000, Some((0x8000, PdeSize::Eighth))),
        (0x1001, Some((0x1_0000, PdeSize::Quarter))),
        (0x2001, Some((0x2_0000, PdeSize::Half))),
        (0x4001, Some((0x4_0000, PdeSize::Full))),
        (0x8000, Some((0x4_0000, PdeSize::Full))),
        (0x8001, None),
    ] {
        assert_eq!(table_for(pages), table, "{pages:x}");
    }
}

#[test]
fn the_instance_block_gets_the_root_and_the_limit() {
    let words = Tables::new(0x12_7fd8_1000, TABLE, 1)
        .unwrap()
        .instance_words();
    assert_eq!((words.word_200, words.word_204), (0x7fd8_1000, 0x12));
    assert_eq!(words.va_limit_208, 0x27ff_ffff);
}

#[test]
fn tables_that_overlap_or_do_not_fit_are_refused() {
    let end = 1 << 37;
    for (root, table, good) in [
        (TABLE + 0x8000, TABLE, true),
        (TABLE + 0x7000, TABLE, false),
        (TABLE, TABLE, false),
        (TABLE - 0x1000, TABLE, true),
        (TABLE - 0x800, TABLE, false),
        (0, TABLE, false),
        (ROOT, 0, false),
        (ROOT, TABLE + 8, false),
        (ROOT, end - 0x8000, true),
        (ROOT, end - 0x7000, false),
        (end - 0x1000, TABLE, true),
        (end, TABLE, false),
    ] {
        assert_eq!(
            Tables::new(root, table, 1).is_some(),
            good,
            "{root:x} {table:x}"
        );
    }
}

#[test]
fn mappings_that_do_not_fit_take_no_pages() {
    let mut tables = Tables::new(ROOT, TABLE, 1).unwrap();
    for (memory, address, bytes) in [
        (Framebuffer, 0x1000, 0),
        (Framebuffer, 0x1008, 0x1000),
        (Framebuffer, (1 << 37) - 0x1000, 0x1001),
        (Framebuffer, 1 << 37, 1),
        (System, (1 << 40) - 0x1000, 0x1001),
        (System, 0x1000, 0x100_0001),
        (System, 0x1000, u64::MAX),
    ] {
        assert!(
            tables.map(memory, address, bytes).is_none(),
            "{address:x} {bytes:x}"
        );
    }
    let last = tables.map(System, (1 << 40) - 0x1000, 0x1000).unwrap();
    assert_eq!((last.va, last.last()), (START, Some((0, 0x7_ffff_fff1))));
    let rest = tables.map(Framebuffer, 0x1000, 0xff_f000).unwrap();
    assert_eq!((rest.va, rest.last()), (0x800_1000, Some((0x7ff8, 0xfff1))));
    assert!(tables.map(Framebuffer, 0x1000, 1).is_none());
}
