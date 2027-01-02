extern crate std;

use super::*;
use crate::gpu::gv11b_gr::FUSE_OPT_ECC_EN;
use std::vec;
use std::vec::Vec;

/// Register file that logs reads (`'r'`), writes (`'w'`) and delays (`'d'`). Reads return
/// the last write (0 by default); writes to a `stuck` register are logged but dropped.
#[derive(Clone)]
struct Mock {
    regs: Vec<(u32, u32)>,
    stuck: Vec<u32>,
    log: Vec<(char, u32, u32)>,
}

impl Mock {
    fn new() -> Self {
        Self {
            regs: Vec::new(),
            stuck: Vec::new(),
            log: Vec::new(),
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

    fn count(&self, kind: char, reg: u32) -> usize {
        self.log
            .iter()
            .filter(|e| e.0 == kind && e.1 == reg)
            .count()
    }
}

impl Io for Mock {
    fn read32(&mut self, reg: u32) -> u32 {
        let v = self.get(reg);
        self.log.push(('r', reg, v));
        v
    }

    fn write32(&mut self, reg: u32, v: u32) {
        self.log.push(('w', reg, v));
        if !self.stuck.contains(&reg) {
            self.set(reg, v);
        }
    }

    fn delay_us(&mut self, us: u32) {
        self.log.push(('d', us, 0));
    }
}

/// 1 GPC, 4 TPCs (8 SMs), 2 PES of 2 TPCs, 4 zcull banks, as `read_config` fills it.
fn config() -> Gv11bGrConfig {
    Gv11bGrConfig {
        max_gpc_count: 1,
        gpc_count: 1,
        max_tpc_per_gpc_count: 4,
        max_tpc_count: 4,
        tpc_count: 4,
        ppc_count: 2,
        gpc_tpc_count: [4],
        gpc_tpc_mask: [0xf],
        gpc_ppc_count: [2],
        gpc_zcb_count: [4],
        pes_tpc_mask: [[0x3], [0xc]],
        pes_tpc_count: [[2], [2]],
        gpc_skip_mask: [0],
        map_tiles: [0; MAX_TPCS],
        map_row_offset: 3,
        ltc_count: 2,
        blcg_enabled: true,
        ..Gv11bGrConfig::default()
    }
}

fn w(reg: u32, v: u32) -> (char, u32, u32) {
    ('w', reg, v)
}

fn r(reg: u32, v: u32) -> (char, u32, u32) {
    ('r', reg, v)
}

#[test]
fn interrupts_then_fifo_access() {
    let mut m = Mock::new();
    m.set(GR_GPFIFO_CTL, 0x2);
    assert_eq!(enable_interrupts_and_fifo_access(&mut m), NvStatus::OK);
    assert_eq!(
        m.log,
        [
            w(0x40_0100, u32::MAX),
            w(0x40_013c, u32::MAX),
            r(0x40_0500, 0x2),
            w(0x40_0500, 0x1_0003),
        ]
    );
    let mut m = Mock::new();
    m.set(GR_GPFIFO_CTL, 0x7fff_ffff);
    assert_eq!(fifo_access(&mut m, false), NvStatus::OK);
    assert_eq!(m.get(GR_GPFIFO_CTL), 0x7ffe_fffe);
    enable_interrupts(&mut m, false);
    assert_eq!(m.get(GR_INTR), 0);
    assert_eq!(m.get(GR_INTR_EN), 0);
}

#[test]
fn prepare_hw_waits_for_scrubbing_then_idle() {
    let mut m = Mock::new();
    // GPCCS DMEM scrubbing is not tested by nvgpu (IMEM bit twice).
    m.set(GR_GPCCS_DMACTL, 0x2);
    assert_eq!(prepare_hw_after_non_ctx(&mut m, &config()), NvStatus::OK);
    assert_eq!(m.log[..2], [r(0x40_910c, 0), r(0x41_a10c, 0x2)]);
    // `gm20b_gr_init_wait_idle` follows: gr_status, engine status 0, GR activity.
    assert_eq!(m.log[2], r(0x40_0700, 0));
    assert_eq!(m.count('d', 10), 0);
}

#[test]
fn mem_scrubbing_times_out_after_101_checks() {
    for (reg, v) in [
        (GR_FECS_DMACTL, 0x2),
        (GR_FECS_DMACTL, 0x4),
        (GR_GPCCS_DMACTL, 0x4),
    ] {
        let mut m = Mock::new();
        m.set(reg, v);
        assert_eq!(wait_mem_scrubbing(&mut m), TIMEOUT);
        assert_eq!(m.count('r', GR_FECS_DMACTL), 101);
        assert_eq!(m.count('r', GR_GPCCS_DMACTL), 101);
        assert_eq!(m.count('d', 10), 101);
    }
}

#[test]
fn ecc_units_follow_fuses_and_fecs_overrides() {
    // Fuse override disabled: every unit follows `opt_ecc_en`, FECS overrides ignored.
    let mut m = Mock::new();
    m.set(FUSE_OPT_ECC_EN, 1);
    m.set(FUSE_OPT_FEATURE_FUSES_OVERRIDE_DISABLE, 1);
    m.set(GR_FECS_FEATURE_OVERRIDE_ECC, 1 << 3);
    let all = EccUnits {
        sm_lrf: true,
        sm_l1_data: true,
        sm_l1_tag: true,
        sm_icache: true,
        ltc: true,
        sm_cbu: true,
    };
    assert_eq!(detect_ecc_units(&mut m), Ok(all));
    assert_eq!(
        m.log,
        [
            r(0x2_1228, 1),
            r(0x2_13f0, 1),
            r(0x40_9658, 1 << 3),
            r(0x40_965c, 0)
        ]
    );

    // Overrides: LRF forced off, L1 data forced on, CBU forced on, icache needs both
    // override bits (only L0 set here, so the fuse decides), others follow the fuse.
    let mut m = Mock::new();
    m.set(
        GR_FECS_FEATURE_OVERRIDE_ECC,
        (1 << 3) | (1 << 7) | (1 << 4) | (1 << 23) | (1 << 20),
    );
    m.set(GR_FECS_FEATURE_OVERRIDE_ECC_1, (1 << 1) | 0x5);
    assert_eq!(
        detect_ecc_units(&mut m),
        Ok(EccUnits {
            sm_l1_data: true,
            sm_cbu: true,
            ..EccUnits::default()
        })
    );
    let mut m = Mock::new();
    m.set(FUSE_OPT_ECC_EN, 1);
    m.set(GR_FECS_FEATURE_OVERRIDE_ECC, 1 << 3);
    m.set(GR_FECS_FEATURE_OVERRIDE_ECC_1, 0xa | 0x1);
    // Both icache overrides set, only L0 value set: icache off.
    assert_eq!(
        detect_ecc_units(&mut m),
        Ok(EccUnits {
            sm_lrf: false,
            sm_icache: false,
            ..all
        })
    );
}

#[test]
fn ecc_scrub_writes_each_enabled_unit_and_polls_every_tpc() {
    let all = EccUnits {
        sm_lrf: true,
        sm_l1_data: true,
        sm_l1_tag: true,
        sm_icache: true,
        ltc: false,
        sm_cbu: true,
    };
    let mut m = Mock::new();
    assert_eq!(ecc_scrub_reg(&mut m, &config(), all), NvStatus::OK);
    let mut want = Vec::new();
    for (bcast, unicast, mask) in [
        (0x41_9b54, 0x50_4354, 0xff),
        (0x41_9b68, 0x50_4368, 0x3),
        (0x41_9e20, 0x50_4620, 0x33),
        (0x41_9e34, 0x50_4634, 0xf),
        (0x41_9e48, 0x50_4648, 0xf),
    ] {
        want.push(w(bcast, mask));
        for tpc in 0..4 {
            want.push(r(unicast + tpc * 0x800, 0));
        }
    }
    assert_eq!(m.log, want);

    // Only the enabled units are touched.
    let mut m = Mock::new();
    let only_tag = EccUnits {
        sm_l1_tag: true,
        ..EccUnits::default()
    };
    assert_eq!(ecc_scrub_reg(&mut m, &config(), only_tag), NvStatus::OK);
    assert_eq!(m.log[0], w(0x41_9e20, 0x33));
    assert_eq!(m.log.len(), 5);
}

#[test]
fn ecc_scrub_shares_one_retry_budget() {
    let mut m = Mock::new();
    // TPC 2 never finishes its LRF scrub.
    m.set(0x50_4354 + 2 * 0x800, 0x80);
    let lrf = EccUnits {
        sm_lrf: true,
        ..EccUnits::default()
    };
    assert_eq!(ecc_scrub_reg(&mut m, &config(), lrf), TIMEOUT);
    assert_eq!(m.count('r', 0x50_4354 + 2 * 0x800), 101);
    assert_eq!(m.count('d', 10), 100);
    assert_eq!(m.count('r', 0x50_4354 + 3 * 0x800), 0);
}

#[test]
fn zcull_floorsweep_and_bank_checks() {
    // 2 TPCs, 2 zcull banks: allowed, floorsweep -> tiles per row = 4 banks.
    let mut cfg = config();
    cfg.tpc_count = 2;
    cfg.gpc_tpc_count = [2];
    cfg.gpc_zcb_count = [2];
    cfg.map_row_offset = 1;
    let mut m = Mock::new();
    m.set(GR_GPC0_ZCULL_TOTAL_RAM_SIZE, 0xabc_0123);
    assert_eq!(zcull_init_hw(&mut m, &cfg), Ok(0x0123));
    assert_eq!(
        m.log,
        [
            w(0x41_8980, 0x10),
            r(0x50_0920, 0xabc_0123),
            w(0x50_0914, 0x104),
            w(0x50_0910, 0x2_0002),
            w(0x50_0918, 0x40_0000),
            w(0x41_bfd4, 0x40_0000),
        ]
    );
    // Fewer zcull banks than TPCs (and not the full 4): -EINVAL before any write.
    let mut cfg = config();
    cfg.gpc_zcb_count = [1];
    let mut m = Mock::new();
    assert_eq!(zcull_init_hw(&mut m, &cfg), Err(GENERIC));
    assert_eq!(m.log, [w(0x41_8980, 0x3210), r(0x50_0920, 0)]);
}

#[test]
fn zbc_rejects_oversized_tables_and_bounds_writel_loop() {
    let mut m = Mock::new();
    let colors = [GV11B_ZBC_DEFAULT_COLOR[0]; ZBC_TABLE_ENTRIES + 1];
    assert_eq!(
        zbc_load_table(&mut m, &colors, &[], &[]),
        NvStatus::INVALID_ARGUMENT
    );
    assert!(m.log.is_empty());
    let mut m = Mock::new();
    m.stuck.push(GR_GPCS_SWDX_DSS_ZBC_COLOR_RGBA[3]);
    assert_eq!(zbc_load_default_table(&mut m), TIMEOUT);
    assert_eq!(m.count('w', 0x41_80c4), MAX_POLLS as usize);
}

/// The `gr_init_setup_hw` writes before `preemption_state` for the 1-GPC/4-TPC part, ECC
/// off, every register 0 except `gr_gpc0_zcull_total_ram_size`.
fn setup_hw_prefix() -> Vec<(char, u32, u32)> {
    let mut v = vec![
        // gv11b_gr_init_gpc_mmu
        r(0x10_0c80, 0),
        w(0x41_8880, 0),
        w(0x41_8890, 0),
        w(0x41_8894, 0),
        r(0x10_0cc4, 0),
        w(0x41_88b0, 0),
        r(0x10_0cc8, 0),
        w(0x41_88b4, 0),
        r(0x10_0ccc, 0),
        w(0x41_88b8, 0),
        // gm20b_gr_init_pes_vsc_stream
        r(0x50_3018, 0),
        w(0x50_3018, 1),
        // gm20b_priv_set_timeout_settings
        w(0x12_2354, 0x800),
        w(0x12_8328, 0x800),
        // gv11b_gr_falcon_fecs_host_int_enable
        w(0x40_9c24, 0x007f_0003),
        // gv11b_gr_intr_enable_hww_exceptions
        w(0x40_4000, 0xc000_0000),
        w(0x40_4600, 0xc000_0000),
        w(0x40_6018, 0xc000_0000),
        w(0x40_8030, 0xc000_0000),
        w(0x40_5840, 0xc000_0000),
        w(0x40_5a14, 0xc000_0000),
        w(0x40_4490, 0xc000_0000),
        r(0x40_7024, 0),
        // gv11b_gr_intr_enable_gpc_exceptions
        w(0x41_9d0c, 0x16),
        w(0x41_ac94, 0x000f_c004),
        // gv11b_gr_intr_enable_exceptions(true)
        w(0x40_0134, 0x1),
        w(0x40_0130, 0x1),
        w(0x40_0138, 0x0100_01bf),
        // nvgpu_gr_zcull_init_hw: 4 tiles on GPC0 -> 0,1,2,3
        w(0x41_8980, 0x3210),
        r(0x50_0920, 0x40),
        w(0x50_0914, 0x304),
        w(0x50_0910, 0x4_0004),
        w(0x50_0918, 0x20_0000),
        w(0x41_bfd4, 0x20_0000),
    ];
    // nvgpu_gr_zbc_load_table, colors (writel_loop reads back each SWDX write).
    let colors = [
        (0x28, [0, 0, 0, 0x3f80_0000], 0xff00_0000, 0x28),
        (0x1, [0; 4], 0, 0xa8),
        (0x2, [0x3f80_0000; 4], u32::MAX, 0x80a8),
    ];
    let mut prev_fmt = 0;
    for (i, (_, ds, l2, fmt)) in colors.into_iter().enumerate() {
        let i = i as u32;
        v.push(w(0x17_e338, i + 1));
        for k in 0..4 {
            v.push(w(0x17_e33c + 4 * k, l2));
        }
        for (base, val) in [0x41_8010, 0x41_804c, 0x41_8088, 0x41_80c4]
            .into_iter()
            .zip(ds)
        {
            v.push(w(base + 4 * i, val));
            v.push(r(base + 4 * i, val));
        }
        v.push(r(0x41_8100, prev_fmt));
        v.push(w(0x41_8100, fmt));
        v.push(r(0x41_8100, fmt));
        prev_fmt = fmt;
    }
    // Depths 1.0, 0.0.
    v.extend([
        w(0x17_e338, 1),
        w(0x17_e34c, 0x3f80_0000),
        w(0x41_8110, 0x3f80_0000),
        r(0x41_814c, 0),
        w(0x41_814c, 0x1),
        w(0x17_e338, 2),
        w(0x17_e34c, 0),
        w(0x41_8114, 0),
        r(0x41_814c, 0x1),
        w(0x41_814c, 0x81),
    ]);
    // Stencils 0, 1, 0xff.
    v.extend([
        w(0x17_e338, 1),
        w(0x17_e204, 0),
        w(0x41_815c, 0),
        r(0x41_8198, 0),
        w(0x41_8198, 0x1),
        w(0x17_e338, 2),
        w(0x17_e204, 1),
        w(0x41_8160, 1),
        r(0x41_8198, 0x1),
        w(0x41_8198, 0x81),
        w(0x17_e338, 3),
        w(0x17_e204, 0xff),
        w(0x41_8164, 0xff),
        r(0x41_8198, 0x81),
        w(0x41_8198, 0x4081),
    ]);
    v
}

#[test]
fn setup_hw_follows_nvgpu_order() {
    let cfg = config();
    let mut m = Mock::new();
    m.set(GR_GPC0_ZCULL_TOTAL_RAM_SIZE, 0x40);
    let start = m.clone();
    assert_eq!(setup_hw(&mut m, &cfg, EccUnits::default()), Ok(0x40));

    let prefix = setup_hw_prefix();
    assert_eq!(m.log[..prefix.len()], prefix[..]);

    // The tail is exactly preemption_state, fs_state_init and wait_idle on the state the
    // prefix left behind.
    let mut tail = start;
    for &(kind, reg, v) in &prefix {
        if kind == 'w' {
            tail.set(reg, v);
        }
    }
    tail.log.clear();
    assert_eq!(gv11b_golden::preemption_state(&mut tail), NvStatus::OK);
    assert_eq!(gv11b_golden::fs_state_init(&mut tail, &cfg), NvStatus::OK);
    assert_eq!(gv11b_golden::wait_idle(&mut tail, 0), NvStatus::OK);
    assert!(!tail.log.is_empty());
    assert_eq!(m.log[prefix.len()..], tail.log[..]);
}

#[test]
fn setup_hw_reports_the_failing_step() {
    let cfg = config();
    // PRI fault on the FB MMU control read: step 1.
    let mut m = Mock::new();
    m.set(0x10_0c80, 0xbadf_1000);
    assert_eq!(
        setup_hw(&mut m, &cfg, EccUnits::default()),
        Err((1, TIMEOUT))
    );
    // A stuck SM LRF scrub: step 3.
    let mut m = Mock::new();
    m.set(0x50_4354, 1);
    let lrf = EccUnits {
        sm_lrf: true,
        ..EccUnits::default()
    };
    assert_eq!(setup_hw(&mut m, &cfg, lrf), Err((3, TIMEOUT)));
    // Zcull bank check: step 4.
    let mut bad = cfg;
    bad.gpc_zcb_count = [1];
    let mut m = Mock::new();
    assert_eq!(
        setup_hw(&mut m, &bad, EccUnits::default()),
        Err((4, GENERIC))
    );
}
