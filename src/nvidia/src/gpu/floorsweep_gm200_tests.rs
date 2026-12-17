use super::*;
extern crate std;
use std::vec::Vec;

struct Fake {
    gpcs: usize,
    pes: [u32; 2],
    writes: Vec<(u32, u32)>,
}

impl Io for Fake {
    fn read32(&mut self, offset: u32) -> u32 {
        let g = ((offset - GPC_UNICAST_BASE) / GPC_STRIDE) as usize;
        let local = (offset - GPC_UNICAST_BASE) % GPC_STRIDE;
        if offset < GPC_UNICAST_BASE || g >= self.gpcs {
            return 0xdead_beef;
        }
        match local {
            GPC_CONFIG => 0x0004_0004,
            0xc30 => self.pes[0],
            0xc34 => self.pes[1],
            _ => 0xdead_beef,
        }
    }
    fn write32(&mut self, offset: u32, value: u32) {
        self.writes.push((offset, value));
    }
    fn delay_us(&mut self, _microseconds: u32) {}
}

const KEYS: Keys = Keys {
    tpc_per_gpc: 4,
    pes_per_gpc: 2,
    tpc_per_pes_limit: 2,
};

fn fake(gpcs: usize) -> Fake {
    Fake {
        gpcs,
        pes: [0x3, 0xc],
        writes: Vec::new(),
    }
}

fn topo(gpcs: u8) -> Topology {
    read_topology(&mut fake(usize::from(gpcs)), gpcs, &KEYS).unwrap()
}

fn get(w: &[(u32, u32)], reg: u32) -> u32 {
    w.iter().find(|x| x.0 == reg).unwrap().1
}

#[test]
fn reads_counts_and_masked_pes() {
    let t = topo(6);
    assert_eq!(t.tpc_total(), 24);
    assert_eq!(t.total_pes(), 12);
    assert_eq!(t.pes_mask[5], [3, 0xc, 0, 0]);
    let g = t.geometry(&KEYS);
    assert_eq!(g.tpc_total(), 24);
    assert_eq!(g.ppc_tpcs[2], [2, 2, 0, 0]);
}

#[test]
fn sm_order_balances_gpcs_then_pes() {
    let mut table = SmTable::new();
    sm_order(&topo(2), &mut table).unwrap();
    let got: Vec<(u8, u8)> = table.entries[..8].iter().map(|e| (e.gpc, e.tpc)).collect();
    assert_eq!(
        got,
        [
            (0, 0),
            (1, 0),
            (0, 2),
            (1, 2),
            (0, 1),
            (1, 1),
            (0, 3),
            (1, 3)
        ]
    );
}

#[test]
fn pes_order_index_follows_the_masks() {
    let mut t = topo(1);
    t.pes_mask[0] = [0x5, 0xa, 0, 0];
    let idx: Vec<u32> = (0..4).map(|tpc| t.pes_order_index(0, tpc)).collect();
    assert_eq!(idx, [0, 2, 1, 3]);
}

#[test]
fn skip_masks_drop_lowest_bits_above_the_limit() {
    let keys = Keys {
        tpc_per_pes_limit: 1,
        ..KEYS
    };
    assert_eq!(skip_masks(&topo(2), &keys)[..3], [0x5, 0x5, 0]);
    assert_eq!(skip_masks(&topo(2), &KEYS)[0], 0);
}

#[test]
fn m40_tile_registers() {
    let mut io = fake(6);
    // The M40 (GM200) takes `_nv033212rm`'s fixed T6 table: the full 4-TPC
    // layout on 6 GPCs (the c0925e installation for chip words 0x1a..0x1c).
    let (map, off) = tile_map(&topo(6), &KEYS).unwrap();
    write_tile_map(&mut io, &map, off, 24);
    let w = &io.writes;
    assert_eq!(get(w, CRSTR_MAP_CONFIG), 0x1805);
    assert_eq!(get(w, WWDX_MAP_TABLE_CFG), 0x0818_1805);
    assert_eq!(get(w, WWDX_MAP_TABLE_CFG2), 0x1104_4110);
    assert_eq!(get(w, RSTR2D_MAP_CONFIG), 0x1805);
    for base in [CRSTR_GPC_MAP, WWDX_GPC_MAP, RSTR2D_GPC_MAP] {
        assert_eq!(get(w, base), 0x0a41_8820);
        assert_eq!(get(w, base + 16), 0x0e73_9ce7);
        assert_eq!(get(w, base + 20), 0xe7);
    }
    assert_eq!(w.len(), 22);
}

#[test]
fn two_gpc_tile_config_is_normalised() {
    let mut io = fake(2);
    // Full 2-GPC layout: `_nv033212rm`'s fixed T2 table, offset 1.
    let (map, off) = tile_map(&topo(2), &KEYS).unwrap();
    assert_eq!(off, 1);
    assert_eq!(map[..8], [0u8, 1, 1, 0, 0, 1, 1, 0]);
    write_tile_map(&mut io, &map, off, 8);
    assert_eq!(get(&io.writes, WWDX_MAP_TABLE_CFG), 0x0030_0801);
    assert_eq!(get(&io.writes, WWDX_MAP_TABLE_CFG2), 0);
}

#[test]
fn generic_builder_runs_on_a_partial_layout() {
    // GM204 never sees the fixed tables, and `_nv033212rm` falls back to the
    // generic builder for a full layout it has no table for: the deal with
    // period = max(count) (4) on counts [4,3,3,3].
    let mut t = topo(4);
    t.tpc_count = [4, 3, 3, 3, 0, 0, 0, 0];
    t.pes_mask[0] = [3, 0xc, 0, 0];
    for mask in t.pes_mask.iter_mut().take(4).skip(1) {
        *mask = [3, 4, 0, 0];
    }
    let (map, off) = tile_map(&t, &KEYS).unwrap();
    assert_eq!(off, 2, "T = 13 takes the special offset 2");
    // First 13 entries: each GPC dealt exactly its TPC count (0×4, 1..3×3);
    // here the deal reaches T exactly at a round end, so no overshoot.
    assert_eq!(map[..13], [0u8, 1, 2, 3, 0, 2, 3, 0, 1, 3, 0, 1, 2]);
    assert_eq!(map[13], 0x1f, "entries beyond tpc_total stay invalid");
}

#[test]
fn gtx_970_topology_passes_checked_topology_shape() {
    // The shape checks of `checked_topology` on the 970's floorswept GM204:
    // no PES above the 2-TPC limit, masks name TPCs 0..n-1, and the generic
    // tile map + SM order accept the layout.
    let mut t = topo(4);
    t.tpc_count = [4, 3, 3, 3, 0, 0, 0, 0];
    t.pes_mask[0] = [3, 0xc, 0, 0];
    for mask in t.pes_mask.iter_mut().take(4).skip(1) {
        *mask = [3, 4, 0, 0];
    }
    assert!(t
        .pes_mask
        .iter()
        .flatten()
        .all(|m| m.count_ones() <= u32::from(KEYS.tpc_per_pes_limit)));
    for (row, &tpcs) in t.pes_mask.iter().take(4).zip(t.tpc_count.iter()) {
        let union = row.iter().fold(0u32, |acc, &m| acc | u32::from(m));
        assert_eq!(union, (1u32 << u32::from(tpcs).min(31)) - 1);
    }
    tile_map(&t, &KEYS).unwrap();
    let mut table = SmTable::new();
    sm_order(&t, &mut table).unwrap();
    assert_eq!(usize::from(table.len), 13);
}

#[test]
fn partial_layouts_build_with_the_generic_tile_map() {
    // `_nv033211rm` (the builder Maxwell actually installs) has no full-layout
    // restriction, so the earlier table-driven refusal is gone: a floorswept
    // GPC (3 TPCs) and a 5-GPC layout both program.
    let mut t = topo(6);
    t.tpc_count[3] = 3;
    t.pes_mask[3][1] = 0x4;
    let mut io = fake(6);
    assert_eq!(floorsweep(&mut io, &t, &KEYS), NvStatus::OK);
    // PD_NUM_TPC_PER_GPC word 0 packs one nibble per GPC: 4,4,4,3,4,4.
    assert_eq!(get(&io.writes, PD_NUM_TPC_PER_GPC), 0x443_444);
    let mut io5 = fake(5);
    assert_eq!(floorsweep(&mut io5, &topo(5), &KEYS), NvStatus::OK);
}

#[test]
fn m40_floorsweep_writes() {
    let mut io = fake(6);
    assert_eq!(floorsweep(&mut io, &topo(6), &KEYS), NvStatus::OK);
    let w = &io.writes;
    assert_eq!(w[0], (0x50_4698, 0));
    assert_eq!(w[1], (0x50_0c10, 0));
    assert_eq!(w[2], (0x50_4088, 0));
    assert_eq!(get(w, PD_NUM_TPC_PER_GPC), 0x44_4444);
    assert_eq!(get(w, DS_NUM_TPC_PER_GPC), 0x44_4444);
    assert_eq!(get(w, PD_NUM_TPC_PER_GPC + 4), 0);
    assert_eq!(get(w, PD_SKIP_TABLE), 0);
    assert_eq!(get(w, PD_SKIP_MASK), 0);
    assert_eq!(get(w, CWD_FS), 0x1806);
    assert_eq!(get(w, FE_TPC_FS), 0xff_ffff);
    // Every SM ID appears once in the per-GPC words.
    let mut seen = [0u32; 24];
    for g in 0..6 {
        let v = get(w, CWD_SM_ID + 4 * g);
        for b in v.to_le_bytes() {
            seen[usize::from(b)] += 1;
        }
    }
    assert!(seen.iter().all(|&n| n == 1));
    assert_eq!(
        w.iter()
            .filter(|x| (CWD_GPC_TPC_ID..CWD_GPC_TPC_ID + 0x18).contains(&x.0))
            .count(),
        6
    );
    assert_eq!(w.last().unwrap().0, CWD_SM_ID + 20);
    // 3 writes per SM, 8 counts, 22 tile, 8 skip, 0x406500, 0x405b00,
    // 0x4041c4, 6 + 6 CWD words.
    assert_eq!(w.len(), 72 + 8 + 22 + 8 + 3 + 12);
}
