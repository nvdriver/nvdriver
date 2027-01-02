extern crate std;

use super::*;
use std::vec;
use std::vec::Vec;

/// Register file with a write log. Reads return the last write (0 by default), except:
/// `fe_pwr_mode` reads back with the request bit done, a FECS method push sets mailbox0 to
/// `bind_reply` / `save_reply`, and `gr_status` reads `gr_status` when set.
struct Mock {
    regs: Vec<(u32, u32)>,
    writes: Vec<(u32, u32)>,
    delays: u64,
    bind_reply: u32,
    save_reply: u32,
    gr_status: u32,
}

impl Mock {
    fn new() -> Self {
        Self {
            regs: Vec::new(),
            writes: Vec::new(),
            delays: 0,
            bind_reply: 0x10,
            save_reply: 0x1,
            gr_status: 0,
        }
    }

    fn set(&mut self, reg: u32, v: u32) {
        if let Some(e) = self.regs.iter_mut().find(|e| e.0 == reg) {
            e.1 = v;
        } else {
            self.regs.push((reg, v));
        }
    }

    fn get(&self, reg: u32) -> u32 {
        self.regs.iter().find(|e| e.0 == reg).map_or(0, |e| e.1)
    }

    fn gv11b_1gpc_4tpc() -> Self {
        let mut m = Self::new();
        m.set(TOP_NUM_GPCS, 1);
        m.set(PRI_RINGMASTER_ENUM_GPC, 1);
        m.set(TOP_TPC_PER_GPC, 4);
        m.set(FUSE_STATUS_OPT_TPC_GPC, 0);
        m.set(GR_GPC0_FS_GPC, 4 | (1 << 16));
        m.set(GR_GPC0_GPM_PD_PES_TPC_ID_MASK, 0x3);
        m.set(GR_GPC0_GPM_PD_PES_TPC_ID_MASK + 4, 0xc);
        m.set(PRI_RINGMASTER_ENUM_LTC, 2);
        m
    }

    fn index_of(&self, w: (u32, u32)) -> usize {
        self.writes.iter().position(|&x| x == w).unwrap()
    }
}

impl Io for Mock {
    fn read32(&mut self, reg: u32) -> u32 {
        match reg {
            GR_FE_PWR_MODE => self.get(reg) & !GR_FE_PWR_MODE_REQ_SEND,
            GR_STATUS => self.gr_status,
            _ => self.get(reg),
        }
    }

    fn write32(&mut self, reg: u32, v: u32) {
        self.writes.push((reg, v));
        self.set(reg, v);
        if reg == FECS_METHOD_PUSH {
            let reply = if v == FECS_METHOD_BIND {
                self.bind_reply
            } else {
                self.save_reply
            };
            self.set(FECS_MAILBOX0, reply);
        }
    }

    fn delay_us(&mut self, us: u32) {
        self.delays += u64::from(us);
    }
}

fn config() -> Gv11bGrConfig {
    read_config(&mut Mock::gv11b_1gpc_4tpc()).unwrap()
}

#[test]
fn reads_1gpc_4tpc_config() {
    let cfg = config();
    assert_eq!(cfg.max_gpc_count, 1);
    assert_eq!(cfg.gpc_count, 1);
    assert_eq!(cfg.max_tpc_per_gpc_count, 4);
    assert_eq!(cfg.max_tpc_count, 4);
    assert_eq!(cfg.tpc_count, 4);
    assert_eq!(cfg.ppc_count, 2);
    assert_eq!(cfg.gpc_tpc_mask, [0xf]);
    assert_eq!(cfg.gpc_ppc_count, [2]);
    assert_eq!(cfg.gpc_zcb_count, [1]);
    assert_eq!(cfg.pes_tpc_mask, [[0x3], [0xc]]);
    assert_eq!(cfg.pes_tpc_count, [[2], [2]]);
    // 2 + 2 TPCs, balanced: no skip.
    assert_eq!(cfg.gpc_skip_mask, [0]);
    // First odd prime not dividing 4.
    assert_eq!(cfg.map_row_offset, 3);
    assert_eq!(cfg.map_tiles, [0; 4]);
    assert_eq!(cfg.ltc_count, 2);
    assert!(cfg.blcg_enabled && !cfg.soc_t194_a01);
}

#[test]
fn read_config_rejects_zero_gpcs_and_oversized_parts() {
    let mut m = Mock::gv11b_1gpc_4tpc();
    m.set(PRI_RINGMASTER_ENUM_GPC, 0);
    assert_eq!(read_config(&mut m), Err(GENERIC));
    let mut m = Mock::gv11b_1gpc_4tpc();
    m.set(TOP_NUM_GPCS, 2);
    m.set(PRI_RINGMASTER_ENUM_GPC, 2);
    assert_eq!(read_config(&mut m), Err(GENERIC));
}

#[test]
fn skip_mask_picks_lowest_tpc_of_heavy_pes() {
    let mut m = Mock::gv11b_1gpc_4tpc();
    m.set(GR_GPC0_FS_GPC, 3);
    m.set(GR_GPC0_GPM_PD_PES_TPC_ID_MASK, 0x1);
    m.set(GR_GPC0_GPM_PD_PES_TPC_ID_MASK + 4, 0xc);
    // 1 + 2 = 3 TPCs: no skip.
    assert_eq!(read_config(&mut m).unwrap().gpc_skip_mask, [0]);
    m.set(GR_GPC0_GPM_PD_PES_TPC_ID_MASK, 0x7);
    m.set(GR_GPC0_GPM_PD_PES_TPC_ID_MASK + 4, 0x8);
    // 3 + 1 = 4, unequal: PES0 is heavy, lowest TPC bit 0.
    assert_eq!(read_config(&mut m).unwrap().gpc_skip_mask, [0x1]);
}

#[test]
fn global_buffer_sizes_for_1gpc_4tpc() {
    let s = global_buffer_sizes(&config());
    assert_eq!(s.bundle_cb, 0x3000);
    assert_eq!(s.pagepool, 0x2_0000);
    // (0x800 beta + 0x800 alpha) * 0x20 * 4 max TPCs.
    assert_eq!(s.attrib_cb, 0x8_0000);
}

#[test]
fn sm_id_table_orders_tpcs_by_scg_perf() {
    // Round 1: every removal scores the same, the last candidate (TPC3) wins. Round 2
    // (0,1,2 left): removing TPC2 empties PES1 and scores lower, TPC0/TPC1 tie, TPC1 wins.
    // Round 3 (0,2): tie, TPC2. Round 4: TPC0.
    let t = init_sm_id_table(&config()).unwrap();
    assert_eq!(t.tpc, [3, 1, 2, 0]);
    assert_eq!(t.gpc, [0; 4]);
    assert_eq!(t.no_of_sm(), 8);
}

#[test]
fn sm_id_table_orders_uncompacted_tpc_ids() {
    // 3 TPCs with ids 0, 2 and 3: TPC3 lies above the TPC count and is still ordered.
    let mut m = Mock::gv11b_1gpc_4tpc();
    m.set(GR_GPC0_FS_GPC, 3);
    m.set(GR_GPC0_GPM_PD_PES_TPC_ID_MASK, 0x1);
    m.set(GR_GPC0_GPM_PD_PES_TPC_ID_MASK + 4, 0xc);
    let cfg = read_config(&mut m).unwrap();
    let t = init_sm_id_table(&cfg).unwrap();
    let mut ids = [t.tpc[0], t.tpc[1], t.tpc[2]];
    ids.sort_unstable();
    assert_eq!(ids, [0, 2, 3]);
    // A TPC count above the TPCs in the masks has no order for the rest.
    let mut short = cfg;
    short.tpc_count = 4;
    assert_eq!(init_sm_id_table(&short).map(|_| ()), Err(GENERIC));
}

#[test]
fn nonpes_aware_tpc_follows_pes_order() {
    let mut cfg = config();
    for tpc in 0..4 {
        assert_eq!(nonpes_aware_tpc(&cfg, 0, tpc), Ok(tpc));
    }
    // PES0 = {1, 3}, PES1 = {0, 2}: PES0's TPCs come first.
    cfg.pes_tpc_mask = [[0xa], [0x5]];
    assert_eq!(nonpes_aware_tpc(&cfg, 0, 1), Ok(0));
    assert_eq!(nonpes_aware_tpc(&cfg, 0, 3), Ok(1));
    assert_eq!(nonpes_aware_tpc(&cfg, 0, 0), Ok(2));
    assert_eq!(nonpes_aware_tpc(&cfg, 0, 2), Ok(3));
}

fn expected_fs_state() -> Vec<(u32, u32)> {
    let mut e = vec![
        (0x0041_9bd8, 0x100),
        (0x0041_9ba4, 0x1000),
        (0x0040_0080, 0x800),
        (0x0040_8850, 2),
        (0x0040_8958, 2),
        (0x0041_9c04, 0),
    ];
    // SM numbering: global TPC i is physical TPC [3,1,2,0][i], two SMs each.
    for (global, tpc) in [(0u32, 3u32), (1, 1), (2, 2), (3, 0)] {
        for _ in 0..2 {
            e.push((0x0050_4608 + tpc * 0x800, global));
            e.push((0x0050_0c10 + 4 * tpc, global));
            e.push((0x0050_4088 + tpc * 0x800, global));
        }
    }
    for r in 0..4 {
        let v = if r == 0 { 4 } else { 0 };
        e.push((0x0040_6028 + 4 * r, v));
        e.push((0x0040_5870 + 4 * r, v));
    }
    e.extend([
        (0x0041_8bb8, 0x403),
        (0x0041_8b08, 0),
        (0x0041_bf00, 0),
        (0x0040_780c, 0),
        (0x0041_bfd0, 0x403),
        // 2 % 4, 4 % 4, 8 % 4, 16 % 4; every later power of two is 0 mod 4.
        (0x0041_bfb0, 0x2),
        (0x0041_bfb4, 0),
        (0x0041_bfb8, 0),
        (0x0041_bfbc, 0),
        (0x0041_bfc0, 0),
        (0x0040_78bc, 0x403),
    ]);
    for g in 0..8 {
        e.push((0x0040_64d0 + 4 * g, 0));
    }
    e.push((0x0040_5b00, 0x401));
    // CWD byte j = gpc << 4 | tpc of global TPC j; sm_id[0] byte (tpc & 3) = global TPC.
    e.push((0x0040_5b60, 0x0002_0103));
    e.push((0x0040_5ba0, 0x0002_0103));
    for i in 1..16 {
        e.push((0x0040_5ba0 + 4 * i, 0));
    }
    e
}

#[test]
fn fs_state_init_write_sequence() {
    let cfg = config();
    let mut m = Mock::new();
    assert_eq!(fs_state_init(&mut m, &cfg), NvStatus::OK);
    assert_eq!(m.writes, expected_fs_state());
}

#[test]
fn fs_state_a01_and_ecc_override() {
    let mut cfg = config();
    cfg.soc_t194_a01 = true;
    cfg.fecs_feature_override_ecc_val = 0x55;
    let mut m = Mock::new();
    m.set(GR_GPCS_PPCS_CBM_DEBUG, 0xff);
    m.set(GR_GPCS_SWDX_SPILL_UNIT, 0x1_0001);
    assert_eq!(fs_state_init(&mut m, &cfg), NvStatus::OK);
    assert_eq!(
        &m.writes[..7],
        &[
            (0x0041_9bd8, 0x100),
            (0x0041_bec4, 0xfc),
            (0x0040_8000, 0x200),
            (0x0041_8e9c, 0x1),
            (0x0041_9ba4, 0x1000),
            (0x0040_9658, 0x55),
            (0x0040_0080, 0x800),
        ]
    );
}

const VA: Gv11bGlobalCtxVa = Gv11bGlobalCtxVa {
    bundle_cb_va: 0x1_0010_0000,
    pagepool_va: 0x1_0020_0000,
    attrib_cb_va: 0x1_0040_0000,
};

#[test]
fn commit_global_ctx_buffers_values() {
    let cfg = config();
    let mut m = Mock::new();
    commit_global_ctx_buffers(&mut m, &cfg, &VA);
    assert_eq!(
        m.writes,
        vec![
            // Pagepool: 0x200 pages is the HW max, encoded as 0.
            (0x0040_800c, 0x0100_2000),
            (0x0040_8010, 0x8000_0000),
            (0x0041_9004, 0x0100_2000),
            (0x0041_9008, 0),
            // Bundle CB: 0x30 * 256 B; state limit min(0x3000 / 0x20, 0x302) = 0x180.
            (0x0040_8004, 0x0100_1000),
            (0x0040_8008, 0x8000_0030),
            (0x0041_8e24, 0x0100_1000),
            (0x0041_8e28, 0x8000_0030),
            (0x0040_64c8, 0x0180_0380),
            // Attribute CB at 4 KiB granularity, then TEX RM CB: 0x80000 / 128.
            (0x0041_8810, 0x8010_0400),
            (0x0041_9848, 0x1010_0400),
            (0x0041_9c2c, 0x1010_0400),
            (0x0041_9c2c, 0x1010_0400),
            (0x0041_9e00, 0x0010_0400),
            (0x0041_9e04, 0x8000_1000),
            // CB manager.
            (0x0040_5830, 0x800),
            (0x0040_585c, 0x800),
            (0x0040_64c4, 0x0200_ffff),
            // PPC0 (2 TPCs): attrib offset starts after 4 * alpha 0x800.
            (0x0050_30c0, 0x1000),
            (0x0050_30f4, 0x2000),
            (0x0050_30f0, 0x1000),
            (0x0050_30e4, 0x1000),
            (0x0050_30f8, 0),
            (0x0041_8ea0, 0x1000),
            // PPC1.
            (0x0050_32c0, 0x1000),
            (0x0050_32f4, 0x3000),
            (0x0050_32f0, 0x1000),
            (0x0050_32e4, 0x1000),
            (0x0050_32f8, 0x1000),
            (0x0041_8ea4, 0x1000),
        ]
    );
}

/// av list bytes.
fn av_list(entries: &[(u32, u32)]) -> Vec<u8> {
    let mut v = Vec::new();
    for &(a, d) in entries {
        v.extend_from_slice(&a.to_le_bytes());
        v.extend_from_slice(&d.to_le_bytes());
    }
    v
}

/// aiv list bytes (index 0x77, ignored by the loaders).
fn aiv_list(entries: &[(u32, u32)]) -> Vec<u8> {
    let mut v = Vec::new();
    for &(a, d) in entries {
        v.extend_from_slice(&a.to_le_bytes());
        v.extend_from_slice(&0x77u32.to_le_bytes());
        v.extend_from_slice(&d.to_le_bytes());
    }
    v
}

struct Lists {
    bundle: Vec<u8>,
    ctx: Vec<u8>,
    non_ctx: Vec<u8>,
    method: Vec<u8>,
    veid: Vec<u8>,
    local_compute: Vec<u8>,
}

impl Lists {
    fn new() -> Self {
        Self {
            // Second entry repeats the value: no data write.
            bundle: av_list(&[(0x1000_0010, 5), (0x1000_e100, 5), (0x20, 6)]),
            ctx: aiv_list(&[(0x0041_9000, 0xa), (0x0050_4728, 0x10)]),
            non_ctx: av_list(&[(0x0040_0500, 1)]),
            method: av_list(&[(0x30, 7), (0x31, 7), (0x32, 8)]),
            veid: av_list(&[(0x0000_e100, 1), (0x44, 2)]),
            local_compute: av_list(&[(0x0040_0600, 2)]),
        }
    }

    fn view(&self) -> Gv11bNetlistLists<'_> {
        Gv11bNetlistLists {
            sw_bundle_init: &self.bundle,
            sw_ctx_load: &self.ctx,
            sw_non_ctx_load: &self.non_ctx,
            sw_method_init: &self.method,
            sw_veid_bundle_init: &self.veid,
            sw_non_ctx_local_compute_load: &self.local_compute,
            ..Gv11bNetlistLists::default()
        }
    }
}

#[test]
fn load_non_ctx_writes_lists_in_nvgpu_order() {
    let l = Lists::new();
    let mut m = Mock::new();
    load_non_ctx(&mut m, &l.view());
    assert_eq!(m.writes, vec![(0x0040_0500, 1), (0x0040_0600, 2)]);
}

const INST: u64 = 0x8_1234_5000;
// valid | coherent sysmem (2 << 28) | phys >> 12.
const INST_WORD: u32 = 0xa081_2345;

fn run_golden(m: &mut Mock, cfg: &Gv11bGrConfig) -> GoldenOutcome {
    let l = Lists::new();
    create_golden(
        m,
        INST,
        Aperture::SystemCoherent,
        &l.view(),
        cfg,
        &VA,
        |io| {
            io.write32(0xdead_0000, 1);
            NvStatus::OK
        },
    )
}

#[test]
fn create_golden_sequence() {
    let cfg = config();
    let mut m = Mock::gv11b_1gpc_4tpc();
    m.set(GR_GPC0_TPC0_SM0_HWW_WARP_ESR_REPORT_MASK, 0x1);
    m.set(GR_GPC0_TPC0_SM0_HWW_GLOBAL_ESR_REPORT_MASK, 0x2);
    m.set(GR_DEBUG_2, 0x0800_0001);
    m.set(GR_PD_AB_DIST_CFG0, 0x1);
    let out = run_golden(&mut m, &cfg);
    assert_eq!(out.status, NvStatus::OK);
    assert_eq!(out.step, 9);
    assert_eq!(out.fecs_mailbox0, 0x1);

    let w = &m.writes;
    // init_hw_state: FE force-on, context reset pulse, FE auto, bind.
    assert_eq!(
        &w[..9],
        &[
            (0x0040_4170, 0x12),
            (0x0040_9614, 0x70),
            (0x0040_9614, 0x770),
            (0x0040_4170, 0x10),
            (0x0040_9840, 0x30),
            (0x0040_9500, INST_WORD),
            (0x0040_9504, 0x3),
            (0x0041_9000, 0xa),
            (0x0050_4728, 0x10),
        ]
    );
    // ESR masks keep the sw_ctx_load value read back from SM0.
    assert_eq!(
        &w[9..13],
        &[
            (0x0041_9eb4, 0xffff_ffff),
            (0x0041_9ea8, 0x10 | GV11B_SM_HWW_WARP_ESR_REPORT_MASK),
            (0x0041_9eac, 0x2 | GV11B_SM_HWW_GLOBAL_ESR_REPORT_MASK),
            (0x0040_0088, 0x1),
        ]
    );
    assert_eq!(GV11B_SM_HWW_WARP_ESR_REPORT_MASK, 0x04c5_eb76);
    assert_eq!(GV11B_SM_HWW_GLOBAL_ESR_REPORT_MASK, 0x174);
    assert_eq!(&w[13..63], &GV11B_BLCG_GR[..]);
    // commit_hw_state: go-idle timeout off, then the global buffers.
    assert_eq!(w[63], (0x0040_4154, 0));
    let mut c = Mock::new();
    commit_global_ctx_buffers(&mut c, &cfg, &VA);
    let n = c.writes.len();
    assert_eq!(&w[64..64 + n], &c.writes[..]);
    // Timeslice (cfg0 read back as 1).
    assert_eq!(
        &w[64 + n..69 + n],
        &[
            (0x0041_980c, 0x10),
            (0x0041_be08, 0x4),
            (0x0040_64c0, 0x8000_0001),
            (0x0041_9c00, 0x8),
            (0x0040_5800, 0x0800_0000),
        ]
    );
    let fs = expected_fs_state();
    let fs_at = 69 + n;
    assert_eq!(&w[fs_at..fs_at + fs.len()], &fs[..]);
    // Bundles under pipe-mode override.
    let b = fs_at + fs.len();
    let mut bundles = vec![
        (0x0040_0208, 0x8000_0000),
        (0x0040_0204, 5),
        (0x0040_0200, 0x1000_0010),
        (0x0040_0200, 0x1000_e100),
        (0x0040_0204, 6),
        (0x0040_0200, 0x20),
        // VEID list: GO_IDLE once, then 0x44 to every VEID.
        (0x0040_0204, 1),
        (0x0040_0200, 0xe100),
        (0x0040_0204, 2),
    ];
    for veid in 0..64u32 {
        bundles.push((0x0040_0200, 0x44 | (veid << 20)));
    }
    bundles.extend([
        (0x0040_0208, 0),
        (0x0040_4154, 0x1800),
        // Method init: data written only on change, address with the write trigger.
        (0x0040_448c, 7),
        (0x0040_4488, 0x8000_0030),
        (0x0040_4488, 0x8000_0031),
        (0x0040_448c, 8),
        (0x0040_4488, 0x8000_0032),
        (0xdead_0000, 1),
        // Golden save, then current ctx invalid.
        (0x0040_9840, 0x3),
        (0x0040_9500, INST_WORD),
        (0x0040_9504, 0x9),
        (0x0040_9b00, 0),
    ]);
    assert_eq!(&w[b..], &bundles[..]);
}

#[test]
fn create_golden_skips_blcg_when_disabled() {
    let mut cfg = config();
    cfg.blcg_enabled = false;
    let mut m = Mock::gv11b_1gpc_4tpc();
    assert_eq!(run_golden(&mut m, &cfg).step, 9);
    assert!(!m.writes.iter().any(|&w| w == GV11B_BLCG_GR[0]));
}

#[test]
fn bind_failure_stops_at_step_2() {
    let cfg = config();
    let mut m = Mock::gv11b_1gpc_4tpc();
    // ok and fail both set: the fail test wins.
    m.bind_reply = 0x30;
    let out = run_golden(&mut m, &cfg);
    assert_eq!((out.step, out.status), (2, GENERIC));
    assert_eq!(*m.writes.last().unwrap(), (0x0040_9504, 0x3));
}

#[test]
fn golden_save_failure_stops_at_step_8() {
    let cfg = config();
    let mut m = Mock::gv11b_1gpc_4tpc();
    m.save_reply = 0x2;
    let out = run_golden(&mut m, &cfg);
    assert_eq!((out.step, out.status), (8, GENERIC));
    assert!(!m.writes.contains(&(GR_CUR_CTX, 0)));
}

#[test]
fn hook_failure_stops_at_step_7() {
    let cfg = config();
    let mut m = Mock::gv11b_1gpc_4tpc();
    let l = Lists::new();
    let out = create_golden(&mut m, INST, Aperture::Video, &l.view(), &cfg, &VA, |_| {
        GENERIC
    });
    assert_eq!((out.step, out.status), (7, GENERIC));
    assert!(!m
        .writes
        .contains(&(FECS_METHOD_PUSH, FECS_METHOD_GOLDEN_SAVE)));
}

#[test]
fn fe_busy_bundle_timeout_restores_pipe_mode_and_go_idle() {
    let cfg = config();
    let mut m = Mock::gv11b_1gpc_4tpc();
    // fe_method_lower stuck: the first wait_fe_idle after a bundle times out.
    m.gr_status = 0x4;
    let out = run_golden(&mut m, &cfg);
    assert_eq!((out.step, out.status), (5, TIMEOUT));
    let n = m.writes.len();
    assert_eq!(
        &m.writes[n - 2..],
        &[(0x0040_0208, 0), (0x0040_4154, 0x1800)]
    );
    assert_eq!(m.index_of((0x0040_0200, 0x1000_0010)), n - 3);
    // 3 s budget with a 10..200 us backoff.
    assert!(m.delays >= 3_000_000 && m.delays < 3_000_200);
}

#[test]
fn veid_bundle_stops_at_the_first_failed_fe_idle_wait() {
    // FE goes busy from the first VEID write of the non-GO_IDLE veid entry (0x44).
    struct VeidStuck(Mock);
    impl Io for VeidStuck {
        fn read32(&mut self, reg: u32) -> u32 {
            self.0.read32(reg)
        }
        fn write32(&mut self, reg: u32, v: u32) {
            if reg == 0x0040_0200 && v & 0xffff == 0x44 {
                self.0.gr_status = 0x4;
            }
            self.0.write32(reg, v);
        }
        fn delay_us(&mut self, us: u32) {
            self.0.delay_us(us);
        }
    }
    let cfg = config();
    let mut s = VeidStuck(Mock::gv11b_1gpc_4tpc());
    let l = Lists::new();
    let out = create_golden(
        &mut s,
        INST,
        Aperture::SystemCoherent,
        &l.view(),
        &cfg,
        &VA,
        |_| NvStatus::OK,
    );
    assert_eq!((out.step, out.status), (5, TIMEOUT));
    // Only VEID 0 was written, one 3 s wait budget was spent, pipe mode and go-idle restored.
    let veid_writes =
        s.0.writes
            .iter()
            .filter(|w| w.0 == 0x0040_0200 && w.1 & 0xffff == 0x44);
    assert_eq!(veid_writes.count(), 1);
    assert!(s.0.delays >= 3_000_000 && s.0.delays < 3_000_200);
    let n = s.0.writes.len();
    assert_eq!(
        &s.0.writes[n - 2..],
        &[(0x0040_0208, 0), (0x0040_4154, 0x1800)]
    );
}

#[test]
fn rejected_ctx_load_write_fails_step_3() {
    struct Reject(Mock);
    impl Io for Reject {
        fn read32(&mut self, reg: u32) -> u32 {
            self.0.read32(reg)
        }
        fn write32(&mut self, reg: u32, v: u32) {
            self.0.write32(reg, v);
        }
        fn delay_us(&mut self, us: u32) {
            self.0.delay_us(us);
        }
        fn write32_checked(&mut self, reg: u32, v: u32) -> Result<(), NvStatus> {
            if reg == 0x0041_9000 {
                return Err(GENERIC);
            }
            self.0.write32(reg, v);
            Ok(())
        }
    }
    let cfg = config();
    let mut s = Reject(Mock::gv11b_1gpc_4tpc());
    let l = Lists::new();
    let out = create_golden(
        &mut s,
        INST,
        Aperture::SystemCoherent,
        &l.view(),
        &cfg,
        &VA,
        |_| NvStatus::OK,
    );
    assert_eq!((out.step, out.status), (3, GENERIC));
    // Nothing after the rejected entry: the second ctx entry is not written.
    assert!(!s.0.writes.contains(&(0x0050_4728, 0x10)));
}

#[test]
fn fe_pwr_mode_timeout_is_step_1() {
    struct Stuck(Mock);
    impl Io for Stuck {
        fn read32(&mut self, reg: u32) -> u32 {
            if reg == GR_FE_PWR_MODE {
                GR_FE_PWR_MODE_REQ_SEND
            } else {
                self.0.read32(reg)
            }
        }
        fn write32(&mut self, reg: u32, v: u32) {
            self.0.write32(reg, v);
        }
        fn delay_us(&mut self, us: u32) {
            self.0.delay_us(us);
        }
    }
    let cfg = config();
    let mut s = Stuck(Mock::gv11b_1gpc_4tpc());
    let l = Lists::new();
    let out = create_golden(&mut s, INST, Aperture::Video, &l.view(), &cfg, &VA, |_| {
        NvStatus::OK
    });
    assert_eq!((out.step, out.status), (1, TIMEOUT));
    assert_eq!(s.0.writes, vec![(0x0040_4170, 0x12)]);
    // 2000 / 10 retries.
    assert_eq!(s.0.delays, 2000);
}

#[test]
fn wait_idle_ignores_engine_without_valid_context() {
    let mut m = Mock::new();
    // Busy, but ctx_status invalid (0): idle.
    m.set(GR_ENGINE_STATUS, 1);
    assert_eq!(wait_idle(&mut m, 0), NvStatus::OK);
    // Busy with a valid context: timeout.
    m.set(FIFO_ENGINE_STATUS, 1 << 13);
    assert_eq!(wait_idle(&mut m, 0), TIMEOUT);
    // Not busy, ctxsw in progress on engine 1's status word: still busy.
    let mut m = Mock::new();
    m.set(FIFO_ENGINE_STATUS + 8, (1 << 13) | 0x8000);
    assert_eq!(wait_idle(&mut m, 1), TIMEOUT);
}
