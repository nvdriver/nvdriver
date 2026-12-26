//! Golden values by hand from stock's source (A = open-gpu-kernel-modules 580.178.04, `src/nvidia/src/kernel/gpu/ce/`;
//! "ga100.c" = `arch/ampere/kernel_ce_ga100.c`, "ga102.c" = `arch/ampere/kernel_ce_ga102.c`). GSP-RM's replies are
//! synthetic: FBHUB PCEs 0-1, hub-0 PCEs 2-5 (the real GA102 answer is not known, `S8b.md` §6).

extern crate std;
use std::{format, string::String, vec, vec::Vec};

use super::*;

const NONE: u32 = INVALID_LCE;

/// Scripted GSP-RM answers for [`get_mappings`], logging each query.
struct Fake {
    hubs: Option<HubMasks>,
    sysmem: Option<u32>,
    ids: Option<[u8; 32]>,
    next: Option<u8>,
    log: Vec<String>,
}

impl Fake {
    fn ga102() -> Fake {
        let mut h = HubMasks {
            fb: 0x3,
            ..HubMasks::default()
        };
        h.hub[0] = 0x3c;
        Fake {
            hubs: Some(h),
            sysmem: Some(0),
            ids: Some([0; 32]),
            next: None,
            log: Vec::new(),
        }
    }

    fn map(&mut self, peers: &[u64]) -> Mapping {
        let mut m = Mapping::invalid();
        let mut hubs = HubMasks::empty();
        get_mappings(&GA10X, peers, None, self, &mut hubs, &mut m);
        m
    }
}

impl CeQueries for Fake {
    fn hub_pce_masks(&mut self, out: &mut HubMasks) -> bool {
        self.log.push("HUB_PCE_MASK".into());
        if let Some(h) = self.hubs {
            *out = h;
        }
        self.hubs.is_some()
    }
    fn sysmem_link_mask(&mut self) -> Option<u32> {
        self.log.push("SYSMEM_MASK".into());
        self.sysmem
    }
    fn hshub_ids(&mut self, link_mask: u32) -> Option<[u8; 32]> {
        self.log.push(format!("HSHUB_ID_FOR_LINKS {link_mask:#x}"));
        self.ids
    }
    fn next_hshub(&mut self, id: u8) -> Option<u8> {
        self.log.push(format!("NEXT_HSHUB_ID {id}"));
        self.next
    }
}

fn first6(m: &Mapping) -> [u32; 6] {
    core::array::from_fn(|i| m.pce_lce[i])
}

/// GRCE 0 and 1 share LCE 2 and 3: ga100.c :528-536 (`1 << 30 | lce`, `dev_ce.h` GA102 :33-35).
const SHARED_2_3: [u32; 4] = [0x4000_0002, 0x4000_0003, NONE, NONE];

/// No peer. A (ga102.c :103-121): FBHUB PCE 0, 1 get the sysmem LCEs 2, 3 (`0x0c`, :33), expose 0x0c. B: no peer
/// assigned (ga100.c :895-898) so the default async LCE (ga100.c :913-962): LCE 4 (`0x10`, ga102.c :168-175) on the
/// two lowest hub-0 PCEs 2, 3. C (ga100.c :510-572): expose |= 0x03, GRCE 0 on PCE 0 shares LCE 2, GRCE 1 on PCE 1
/// shares LCE 3.
#[test]
fn ga102_with_no_peer_gets_lce4_on_two_hub0_pces() {
    let mut q = Fake::ga102();
    let m = q.map(&[0; 4]);
    assert_eq!(first6(&m), [2, 3, 4, 4, NONE, NONE]);
    assert_eq!(m.grce, SHARED_2_3);
    assert_eq!(m.expose, 0x1f);
    assert_eq!(q.log, ["HUB_PCE_MASK", "SYSMEM_MASK"]);
    let sent: Vec<u32> = (0..4).map(|i| m.sent_grce(i)).collect();
    assert_eq!(sent, SHARED_2_3);
    assert!((6..MAX_PCES).all(|i| m.sent_pce(&GA10X, i) == NONE));
}

/// An NV4 bridge: links 0-3 to one peer, all on hub 0 (ga100.c :817-886, `_ceGetAlgorithmPceIndex` :381-441). Link
/// 0: new hub, its lowest free PCE 2. Link 1: stride 3 (:395), PCE 5 free. Link 2: PCE 8 not on the hub, lowest free
/// 3 (:404). Link 3: PCE 6 not on the hub, lowest free 4. All four get the peer's LCE 4; no async default.
#[test]
fn ga102_nv4_peer_gets_lce4_on_all_four_hub0_pces() {
    let mut q = Fake::ga102();
    let m = q.map(&[0, 0xf, 0, 0]);
    assert_eq!(first6(&m), [2, 3, 4, 4, 4, 4]);
    assert_eq!(m.grce, SHARED_2_3);
    assert_eq!(m.expose, 0x1f);
    assert_eq!(
        q.log,
        ["HUB_PCE_MASK", "SYSMEM_MASK", "HSHUB_ID_FOR_LINKS 0xf"]
    );
}

/// A 2-link peer: link 0 PCE 2, link 1 PCE 2 + 3 = 5 (ga100.c :393-397).
#[test]
fn ga102_two_link_peer_strides_by_three() {
    let mut q = Fake::ga102();
    let m = q.map(&[0, 0x3]);
    assert_eq!(first6(&m), [2, 3, 4, NONE, NONE, 4]);
    assert_eq!(m.grce, SHARED_2_3);
    assert_eq!(m.expose, 0x1f);
}

/// Two peers on a GA102: the first takes LCE 4, the empty mask is refilled with LCE 4 again (ga100.c :803-812,
/// ga102.c :168-175), so both share it. The second peer starts its hub afresh (`prevHshubId` 0xff per peer, :826).
#[test]
fn ga102_every_peer_gets_lce4() {
    let mut q = Fake::ga102();
    let m = q.map(&[0, 0x3, 0xc]);
    assert_eq!(first6(&m), [2, 3, 4, 4, 4, 4]);
    assert_eq!(m.expose, 0x1f);
    assert_eq!(
        q.log,
        [
            "HUB_PCE_MASK",
            "SYSMEM_MASK",
            "HSHUB_ID_FOR_LINKS 0x3",
            "HSHUB_ID_FOR_LINKS 0xc"
        ]
    );
}

/// A hub with no PCE left: GSP-RM names the next hub (`NEXT_HSHUB_ID`, ga100.c :406-429). Link 0 takes hub 0's only
/// PCE 2; link 1 strides to 5, then hub 0's lowest free is none (`0xffffffff`), so hub 1 and its PCE 3.
#[test]
fn ga102_peer_moves_to_the_next_hshub_when_one_is_empty() {
    let mut q = Fake::ga102();
    q.hubs.as_mut().unwrap().hub[0] = 0x4;
    q.hubs.as_mut().unwrap().hub[1] = 0x8;
    q.next = Some(1);
    let m = q.map(&[0, 0x3]);
    assert_eq!(first6(&m), [2, 3, 4, 4, NONE, NONE]);
    assert_eq!(
        q.log,
        [
            "HUB_PCE_MASK",
            "SYSMEM_MASK",
            "HSHUB_ID_FOR_LINKS 0x3",
            "NEXT_HSHUB_ID 0"
        ]
    );
    // a refused NEXT_HSHUB_ID keeps the hub (:424-427): the link gets PCE 31 (`NVBIT32(0xffffffff)`), past the 6 sent
    let mut q = Fake::ga102();
    q.hubs.as_mut().unwrap().hub[0] = 0x4;
    let m = q.map(&[0, 0x3]);
    assert_eq!(first6(&m), [2, 3, 4, NONE, NONE, NONE]);
    assert_eq!(m.pce_lce[31], 4);
}

/// A refused `HSHUB_ID_FOR_LINKS` returns from the peer step with its status (ga100.c :835-838), which is not
/// `NV_WARN_NOTHING_TO_DO`, so no async default (:495-504); the GRCEs still run.
#[test]
fn ga102_refused_hshub_ids_skip_the_async_default() {
    let mut q = Fake::ga102();
    q.ids = None;
    let m = q.map(&[0, 0xf]);
    assert_eq!(first6(&m), [2, 3, NONE, NONE, NONE, NONE]);
    assert_eq!(m.grce, SHARED_2_3);
    assert_eq!(m.expose, 0x0f);
}

/// A refused sysmem query assigns nothing (ga102.c :94-98): the GRCEs then find no exposed LCE on PCE 0, 1 and take
/// them as LCE 0, 1, not shared (ga100.c :550-560); sent as GRCE config 0 (:300-314).
#[test]
fn ga102_refused_sysmem_query_gives_the_grces_their_own_pces() {
    let mut q = Fake::ga102();
    q.sysmem = None;
    let m = q.map(&[0; 4]);
    assert_eq!(first6(&m), [0, 1, 4, 4, NONE, NONE]);
    assert_eq!(m.grce, [NONE; 4]);
    assert_eq!(m.expose, 0x13);
    let sent: Vec<u32> = (0..4).map(|i| m.sent_grce(i)).collect();
    assert_eq!(sent, [0, 0, NONE, NONE]);
    // sysmem over NVLink is "not POR" on GA102 (:123-128): the same
    let mut q = Fake::ga102();
    q.sysmem = Some(1);
    assert_eq!(q.map(&[0; 4]).expose, 0x13);
}

/// A refused hub-mask query leaves every mask 0 (kernel_ce.c :874-883): no PCE for anyone; the default async LCE's
/// two PCEs are both `NVBIT32(0xffffffff)` = PCE 31.
#[test]
fn ga102_refused_hub_masks_assign_no_sent_pce() {
    let mut q = Fake::ga102();
    q.hubs = None;
    let m = q.map(&[0; 4]);
    assert_eq!(first6(&m), [NONE; 6]);
    assert_eq!(m.pce_lce[31], 4);
    assert_eq!(m.grce, [NONE; 4]);
    assert_eq!(m.expose, 0x1f);
}

/// Reply bits past the chip's PCEs name none (module comment): a GA102 hub-0 mask of all-ones above PCE 5.
#[test]
fn hub_masks_keep_only_the_chips_pces() {
    let mut b = [0u8; CE_HUB_PCE_V2_BYTES];
    idx::put_u32(&mut b, 0, 0xffff_ffc0 | 0x3c);
    idx::put_u32(&mut b, 4 * 31, 0xffff_ffff);
    idx::put_u32(&mut b, 0x80, 0x3);
    let mut h = HubMasks::empty();
    assert!(h.decode(&b, &GA10X));
    assert_eq!(h.hub[0], 0x3c);
    assert_eq!(h.hub[31], 0x3f);
    assert_eq!(h.fb, 0x3);
    assert!(h.decode(&b, &GA100));
    assert_eq!(h.hub[31], 0x3_ffff);
    let mut short = HubMasks::empty();
    assert!(!short.decode(&b[..0x87], &GA10X));
    assert_eq!(short, HubMasks::default());
    h.clear();
    assert_eq!(h, HubMasks::default());
}

/// `nvLinkCeAutoConfigTable_GA100` (ga100.c :69-79) never matches a topology the peer loop produces (:174-215):
/// `bSymmetric` is FALSE only after two peers with different link counts.
#[test]
fn the_ga100_table_matches_no_reachable_topology() {
    let t = Topology::of_peers(&[0; 4]);
    assert_eq!(
        t,
        Topology {
            symmetric: true,
            ..Topology::default()
        }
    );
    assert!(t.table_entry().is_none());
    let t = Topology::of_peers(&[0, 0xf, 0x3]);
    assert_eq!(
        (t.num_peers, t.max_links_per_peer, t.symmetric),
        (2, 4, false)
    );
    assert!(t.table_entry().is_none());
    let t = Topology::of_peers(&[0, 0x3, 0xc]);
    assert_eq!(
        (t.num_peers, t.max_links_per_peer, t.symmetric),
        (2, 2, true)
    );
    let row = Topology::default().table_entry().unwrap();
    assert_eq!(row.expose, 0xf);
}

/// The max-topology cache (`kceIsCurrentMaxTopology_GA100`, ga100.c :338-367; update :250-276): a map exposing fewer
/// LCEs than the cached one is replaced by the cached one; one exposing as many replaces it.
#[test]
fn the_cache_keeps_the_largest_exposure() {
    let mut cache = Mapping::default();
    let full = Fake::ga102().map(&[0; 4]);
    cache.take_if_max(&full, &GA10X);
    assert_eq!(cache.expose, 0x1f);
    assert_eq!(cache.pce_lce[..6], [2, 3, 4, 4, NONE, NONE]);
    assert_eq!(cache.pce_lce[6], 0, "PCEs past the chip's stay as cached");
    let mut q = Fake::ga102();
    q.sysmem = None;
    cache.take_if_max(&q.map(&[0; 4]), &GA10X);
    assert_eq!(cache.expose, 0x1f);
    assert_eq!(cache.pce_lce[..6], [2, 3, 4, 4, NONE, NONE]);
    cache.take_if_max(&Fake::ga102().map(&[0, 0xf]), &GA10X);
    assert_eq!(cache.pce_lce[..6], [2, 3, 4, 4, 4, 4]);
    let sent: Vec<u32> = (0..8).map(|i| cache.sent_pce(&GA10X, i)).collect();
    assert_eq!(sent, [2, 3, 4, 4, 4, 4, NONE, NONE]);
    cache.clear();
    assert_eq!(cache, Mapping::default());
}

/// `NV2080_CTRL_CE_UPDATE_PCE_LCE_MAPPINGS_V2_PARAMS` (`ctrl2080ce.h` A :380-390, B :388-398): A 32 PCEs, B 64.
#[test]
fn update_v2_has_stocks_layout_in_both_releases() {
    assert_eq!(update_v2_bytes(Layout::R580), 156);
    assert_eq!(update_v2_bytes(Layout::R620), 284);
    let m = Fake::ga102().map(&[0, 0xf]);
    for (layout, grce) in [(Layout::R580, 0x80), (Layout::R620, 0x100)] {
        let mut b = vec![0xaau8; 300];
        assert_eq!(
            encode_update_v2(layout, &GA10X, &m, &mut b),
            Some(update_v2_bytes(layout))
        );
        let pces: Vec<u32> = (0..grce / 4).map(|i| idx::u32(&b, 4 * i)).collect();
        assert_eq!(pces[..7], [2, 3, 4, 4, 4, 4, NONE]);
        assert!(pces[6..].iter().all(|&l| l == NONE));
        assert_eq!(idx::u32(&b, grce), 0x4000_0002);
        assert_eq!(idx::u32(&b, grce + 4), 0x4000_0003);
        assert_eq!(idx::u32(&b, grce + 8), NONE);
        assert_eq!(idx::u32(&b, grce + 12), NONE);
        assert_eq!(idx::u32(&b, grce + 0x10), 0x1f);
        // bUpdateNvlinkPceLce (NvBool) 1 and its padding 0, shimInstance 0 (kernel_ce.c :789-790)
        assert_eq!(idx::u32(&b, grce + 0x14), 1);
        assert_eq!(idx::u32(&b, grce + 0x18), 0);
        assert_eq!(b[update_v2_bytes(layout)], 0xaa);
        assert_eq!(encode_update_v2(layout, &GA10X, &m, &mut b[..100]), None);
    }
}

/// The controls' sizes, against both export tables (580 `rmapi/control_table.rs`, 620
/// `profile/v620_85_02/tables.rs`; both are also checked through `nvlink_core::LIBRARY_COMMANDS`).
#[test]
fn ce_controls_have_stocks_sizes() {
    for cmd in COMMANDS {
        let m = crate::rmapi::server::control_info_in(crate::rmapi::abi::Abi::R580, cmd).unwrap();
        assert_eq!(
            m.param_size as usize,
            param_bytes(Layout::R580, cmd),
            "{cmd:#x}"
        );
        assert!(param_bytes(Layout::R620, cmd) <= MAX_PARAM_BYTES);
    }
    assert_eq!(
        param_bytes(Layout::R620, CMD_CE_UPDATE_PCE_LCE_MAPPINGS_V2),
        284
    );
    assert_eq!(param_bytes(Layout::R580, 0x2080_0a78), 0);
}

/// A scripted GSP-RM for [`top_level_update`].
struct Gsp {
    hub: [u8; CE_HUB_PCE_V2_BYTES],
    fail: Option<u32>,
    log: Vec<(u32, usize)>,
    v2: Vec<u8>,
    config: Vec<u8>,
}

impl Gsp {
    fn ga102() -> Gsp {
        let mut hub = [0u8; CE_HUB_PCE_V2_BYTES];
        idx::put_u32(&mut hub, 0, 0x3c);
        idx::put_u32(&mut hub, 0x80, 0x3);
        Gsp {
            hub,
            fail: None,
            log: Vec::new(),
            v2: Vec::new(),
            config: Vec::new(),
        }
    }
    fn cmds(&self) -> Vec<u32> {
        self.log.iter().map(|&(c, _)| c).collect()
    }
}

impl CoreTransport for Gsp {
    fn control(&mut self, dev: usize, cmd: u32, p: &mut [u8]) -> u32 {
        assert_eq!(dev, 1);
        self.log.push((cmd, p.len()));
        if self.fail == Some(cmd) {
            return 0x1f;
        }
        match cmd {
            CMD_CE_UPDATE_CLASS_DB => idx::put_u32(p, 0, 0x20),
            CMD_CE_GET_HUB_PCE_MASK_V2 => {
                assert_eq!(idx::u32(p, 0x84), 0, "shimInstance");
                idx::copy(p, &self.hub);
            }
            CMD_HSHUB_GET_SYSMEM_NVLINK_MASK => idx::put_u32(p, 0, 0),
            CMD_HSHUB_GET_HSHUB_ID_FOR_LINKS => idx::zero(&mut p[4..]),
            CMD_CE_UPDATE_PCE_LCE_MAPPINGS_V2 => self.v2 = p.to_vec(),
            CMD_CE_GET_PCE_CONFIG_FOR_LCE_TYPE => {
                self.config = p.to_vec();
                // numPces, numLces, supportedPceMask, supportedLceMask, pcePerHshub
                for (i, v) in [0u32, 0, 0x40, 0, 0].into_iter().enumerate() {
                    idx::put_u32(p, 8 + 4 * i, v);
                }
            }
            _ => panic!("{cmd:#x}"),
        }
        0
    }
    fn sleep_ms(&mut self, _: u32) {}
}

fn peers(p: &[(usize, u64)]) -> [u64; MAX_INSTANCES] {
    let mut a = [0u64; MAX_INSTANCES];
    for &(i, m) in p {
        a[i] = m;
    }
    a
}

/// `kceTopLevelPceLceMappingsUpdate_IMPL` (kernel_ce.c :708-823): class DB, hub masks, sysmem, one
/// `HSHUB_ID_FOR_LINKS` per peer, the map with stock's sizes, class DB again.
#[test]
fn top_level_update_sends_stocks_controls_in_order() {
    for layout in [Layout::R580, Layout::R620] {
        let mut t = Gsp::ga102();
        let mut cache = Mapping::default();
        let mut buf = vec![0u8; MAX_PARAM_BYTES];
        let r = top_level_update(&mut t, 1, layout, &peers(&[(0, 0xf)]), &mut cache, &mut buf);
        assert_eq!(
            t.log,
            [
                (CMD_CE_UPDATE_CLASS_DB, 4),
                (CMD_CE_GET_HUB_PCE_MASK_V2, 136),
                (CMD_HSHUB_GET_SYSMEM_NVLINK_MASK, 4),
                (CMD_HSHUB_GET_HSHUB_ID_FOR_LINKS, 36),
                (CMD_CE_UPDATE_PCE_LCE_MAPPINGS_V2, update_v2_bytes(layout)),
                (CMD_CE_UPDATE_CLASS_DB, 4),
            ]
        );
        assert_eq!(
            r,
            CeReport {
                status: 0,
                stubbed: Some(0x20),
                sent: true,
                expose: 0x1f,
                map: 0xffff_ffff_ff44_4432,
            }
        );
        assert_eq!(idx::u32(&t.v2, 8), 4);
        assert_eq!(cache.expose, 0x1f);
    }
}

/// The first class-DB sync failing returns (`NV_ASSERT_OK_OR_RETURN`, kernel_ce.c :727); the map failing returns
/// before the second sync (:806-811); the second sync's status is the result (:813-821); the queries' failures are
/// not looked at.
#[test]
fn top_level_update_stops_where_stock_returns() {
    let run = |fail: u32| {
        let mut t = Gsp::ga102();
        t.fail = Some(fail);
        let mut cache = Mapping::default();
        let mut buf = vec![0u8; MAX_PARAM_BYTES];
        let r = top_level_update(&mut t, 1, Layout::R580, &peers(&[]), &mut cache, &mut buf);
        (r, t.cmds())
    };
    let (r, cmds) = run(CMD_CE_UPDATE_CLASS_DB);
    assert_eq!((r.status, r.sent, cmds.len()), (0x1f, false, 1));
    let (r, cmds) = run(CMD_CE_UPDATE_PCE_LCE_MAPPINGS_V2);
    assert_eq!((r.status, r.sent, cmds.len()), (0x1f, false, 4));
    let (r, cmds) = run(CMD_CE_GET_HUB_PCE_MASK_V2);
    assert_eq!((r.status, r.sent, cmds.len()), (0, true, 5));
    let (r, _) = run(CMD_HSHUB_GET_SYSMEM_NVLINK_MASK);
    assert_eq!((r.status, r.expose), (0, 0x13));
}

/// `kceStateLoad_GP100` (kernel_ce_gp100.c :32-96): the DECOMP PCE config query first (`lceType` 2, metadata 0, the
/// rest zeroed; 28 B in 580, 32 B in 620), then the remap with no peer: stock's boot map on a GA102 with hub 0 PCEs
/// 2-5 (LCE 4 on PCE 2 and 3), cached as the largest topology.
#[test]
fn state_load_asks_the_decomp_config_then_maps_with_no_peer() {
    for layout in [Layout::R580, Layout::R620] {
        let mut t = Gsp::ga102();
        let mut cache = Mapping::default();
        let mut buf = vec![0xa5u8; MAX_PARAM_BYTES];
        let r = state_load(&mut t, 1, layout, &mut cache, &mut buf);
        assert_eq!(
            t.log,
            [
                (CMD_CE_GET_PCE_CONFIG_FOR_LCE_TYPE, pce_config_bytes(layout)),
                (CMD_CE_UPDATE_CLASS_DB, 4),
                (CMD_CE_GET_HUB_PCE_MASK_V2, 136),
                (CMD_HSHUB_GET_SYSMEM_NVLINK_MASK, 4),
                (CMD_CE_UPDATE_PCE_LCE_MAPPINGS_V2, update_v2_bytes(layout)),
                (CMD_CE_UPDATE_CLASS_DB, 4),
            ]
        );
        let mut want = vec![0u8; pce_config_bytes(layout)];
        want[0] = 2;
        assert_eq!(t.config, want);
        assert_eq!((r.config_status, r.decomp_pce_mask), (0, 0x40));
        assert_eq!(
            r.ce,
            CeReport {
                status: 0,
                stubbed: Some(0x20),
                sent: true,
                expose: 0x1f,
                map: 0xffff_ffff_ffff_4432,
            }
        );
        assert_eq!(&first6(&cache), &[2, 3, 4, 4, NONE, NONE]);
        // the cache keeps GRCE 0 and 1 (`NV_CE_MAX_GRCE`, ga100.c :285-327)
        assert_eq!(cache.grce[..2], SHARED_2_3[..2]);
    }
}

/// A refused DECOMP query ends stock's StateLoad (`NV_ASSERT_OK_OR_RETURN`, kernel_ce_gp100.c :61-69): no remap.
#[test]
fn state_load_sends_no_remap_after_a_refused_config_query() {
    let mut t = Gsp::ga102();
    t.fail = Some(CMD_CE_GET_PCE_CONFIG_FOR_LCE_TYPE);
    let mut cache = Mapping::default();
    let mut buf = vec![0u8; MAX_PARAM_BYTES];
    let r = state_load(&mut t, 1, Layout::R620, &mut cache, &mut buf);
    assert_eq!(t.cmds(), [CMD_CE_GET_PCE_CONFIG_FOR_LCE_TYPE]);
    assert_eq!((r.config_status, r.ce), (0x1f, CeReport::default()));
    assert_eq!(cache, Mapping::default());
}

/// Both export tables give the DECOMP query's size (`control_table.rs`, 580: 28; `v620_85_02/tables.rs`: 32).
#[test]
fn pce_config_sizes_match_the_export_tables() {
    assert_eq!(
        param_bytes(Layout::R580, CMD_CE_GET_PCE_CONFIG_FOR_LCE_TYPE),
        28
    );
    assert_eq!(
        param_bytes(Layout::R620, CMD_CE_GET_PCE_CONFIG_FOR_LCE_TYPE),
        32
    );
    assert!(pce_config_bytes(Layout::R620) <= MAX_PARAM_BYTES);
}

/// `copy_from` gives an equal mapping (the kernel side's copy without `memcpy`).
#[test]
fn copy_from_copies_every_field() {
    let mut t = Gsp::ga102();
    let mut src = Mapping::default();
    let mut buf = vec![0u8; MAX_PARAM_BYTES];
    let _ = state_load(&mut t, 1, Layout::R580, &mut src, &mut buf);
    let mut dst = Mapping::invalid();
    dst.copy_from(&src);
    assert_eq!(dst, src);
}
