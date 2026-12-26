extern crate std;
use super::super::nvlink_gsp as gsp;
use super::sim::{OneSim, Sim};
use super::*;
use std::{boxed::Box, string::String, vec::Vec};

struct ResetProfile;
impl Drop for ResetProfile {
    fn drop(&mut self) {
        crate::profile::set_thread_override(None);
    }
}

/// `0x20800a24` is 64 bytes in 580.178.04's export table and in 620.85.02's.
#[test]
fn core_callback_size_matches_the_export_tables() {
    let size = |abi| {
        crate::rmapi::server::control_info_in(abi, CMD_CORE_CALLBACK)
            .unwrap()
            .param_size as usize
    };
    assert_eq!(size(crate::rmapi::abi::Abi::R580), CORE_CALLBACK_BYTES);
    let _reset = ResetProfile;
    crate::profile::set_thread_override(Some(Some(&crate::profile::v620_85_02::PROFILE)));
    assert_eq!(size(crate::rmapi::abi::Abi::Gmc), CORE_CALLBACK_BYTES);
}

fn encoded(link: u32, cb: Callback) -> [u8; CORE_CALLBACK_BYTES] {
    let mut b = [0xa5u8; CORE_CALLBACK_BYTES];
    assert_eq!(
        encode_callback(link, &cb, &mut b),
        Some(CORE_CALLBACK_BYTES)
    );
    b
}

/// The offsets are those of a C `offsetof` probe of `NV2080_CTRL_INTERNAL_NVLINK_CORE_CALLBACK_PARAMS` built from
/// A's and B's `ctrl2080internal.h`; everything stock does not set is zero (`portMemSet`).
#[test]
fn callback_requests_have_stocks_layout() {
    let b = encoded(3, Callback::set_dl(dl::PRE_HS, SYNC, (2, 6)));
    let mut want = [0u8; CORE_CALLBACK_BYTES];
    want[0] = 3; // linkId
    want[8] = cb_type::SET_DL_LINK_MODE; // callbackType.type
    want[16] = 0x0e; // setDlLinkMode.mode (NvU64)
    want[24] = 1; // bSync
    want[28] = 0x0e; // linkMode
    want[32] = 2; // linkModePreHsParams.remoteDeviceType
    want[36] = 6; // linkModePreHsParams.ipVerDlPl
    assert_eq!(b, want);

    let b = encoded(1, Callback::GetTxSublinkMode);
    let mut want = [0u8; CORE_CALLBACK_BYTES];
    want[0] = 1;
    want[8] = cb_type::GET_TX_SUBLINK_MODE;
    want[16] = 7; // sublinkMode = NVLINK_SUBLINK_STATE_TX_OFF, sublinkSubMode (20) = STABLE (KCB :1078-1081)
    assert_eq!(b, want);

    let b = encoded(
        2,
        Callback::SetRxSublinkMode {
            mode: rx::RXCAL,
            sync: false,
        },
    );
    assert_eq!(
        (b[8], b[16], b[24], b[28]),
        (cb_type::SET_RX_SUBLINK_MODE, 8, 0, 0)
    );

    let b = encoded(0, Callback::SetRxSublinkDetect { sync: true });
    assert_eq!((b[8], b[16]), (cb_type::SET_RX_SUBLINK_DETECT, 1));

    let b = encoded(
        0,
        Callback::WriteDiscoveryToken {
            ip_ver_dlpl: 6,
            token: 0x1122_3344_5566_7788,
        },
    );
    assert_eq!(b[8], cb_type::WRITE_DISCOVERY_TOKEN);
    assert_eq!(b[16..20], [6, 0, 0, 0]);
    assert_eq!(b[24..32], 0x1122_3344_5566_7788u64.to_le_bytes());

    assert!(encode_callback(0, &Callback::GetDlLinkMode, &mut [0u8; 63]).is_none());
}

/// KCB copies `mode` into `linkMode` only for OFF, PRE_HS, INITPHASE1, POST_INITNEGOTIATE and POST_INITOPTIMIZE
/// (KCB :538-669), and the PRE_HS parameters only for PRE_HS.
#[test]
fn set_dl_link_mode_follows_kcb() {
    for mode in 0..0x1d_u64 {
        let Callback::SetDlLinkMode {
            link_mode,
            pre_hs,
            sync,
            ..
        } = Callback::set_dl(mode, ASYNC, (2, 6))
        else {
            unreachable!()
        };
        let carried = [
            dl::OFF,
            dl::PRE_HS,
            dl::INITPHASE1,
            dl::POST_INITNEGOTIATE,
            dl::POST_INITOPTIMIZE,
        ];
        assert_eq!(
            link_mode,
            if carried.contains(&mode) {
                mode as u32
            } else {
                0
            },
            "{mode:#x}"
        );
        assert_eq!(
            pre_hs,
            if mode == dl::PRE_HS { (2, 6) } else { (0, 0) },
            "{mode:#x}"
        );
        assert!(!sync);
    }
}

#[test]
fn every_request_decodes_to_itself() {
    let all = [
        Callback::GetDlLinkMode,
        Callback::set_dl(dl::INITPHASE1, SYNC, (0, 0)),
        Callback::set_dl(dl::PRE_HS, ASYNC, (2, 6)),
        Callback::GetTlLinkMode,
        Callback::SetTlLinkMode {
            mode: 1,
            sync: true,
        },
        Callback::GetTxSublinkMode,
        Callback::SetTxSublinkMode {
            mode: tx::DATA_READY,
            sync: true,
        },
        Callback::GetRxSublinkMode,
        Callback::SetRxSublinkMode {
            mode: rx::INIT_TERM,
            sync: false,
        },
        Callback::GetRxSublinkDetect,
        Callback::SetRxSublinkDetect { sync: true },
        Callback::WriteDiscoveryToken {
            ip_ver_dlpl: 6,
            token: 9,
        },
        Callback::ReadDiscoveryToken { ip_ver_dlpl: 6 },
        Callback::TrainingComplete,
        Callback::GetUphyLoad,
    ];
    for cb in all {
        assert_eq!(decode_callback(&encoded(5, cb)), Some((5, cb)));
    }
    let mut bad = encoded(0, Callback::GetDlLinkMode);
    bad[8] = 0x0e;
    assert_eq!(decode_callback(&bad), None);
}

#[test]
fn post_initnegotiate_answer_decodes() {
    let mut b = [0u8; CORE_CALLBACK_BYTES];
    b[32] = 1;
    b[40..48].copy_from_slice(&0x1111u64.to_le_bytes());
    b[48..52].copy_from_slice(&2u32.to_le_bytes());
    b[52..56].copy_from_slice(&3u32.to_le_bytes());
    b[56..64].copy_from_slice(&0x2222u64.to_le_bytes());
    let p = decode_post_initnegotiate(&b);
    assert_eq!(
        p,
        PostInitNegotiate {
            config_good: true,
            remote_sid: 0x1111,
            remote_device_type: 2,
            remote_link_id: 3,
            local_sid: 0x2222
        }
    );
}

#[test]
fn the_initoptimize_bound_is_ten_seconds_of_polls() {
    assert_eq!(INITOPTIMIZE_MAX_POLLS, 11);
}

fn gpu(instance: u32, bus: u8) -> DeviceId {
    DeviceId {
        instance,
        gpu_id: u32::from(bus) << 8,
        version: version::V3_1,
        domain: 0,
        bus,
        device: 0,
        pci_device_id: 0x2204_10de,
        uuid: [instance as u8 + 1; 16],
    }
}

/// Registers `gpus` GA102s with links `0..links` each, as StateLoad does, with the masks StateLoad leaves
/// (`nvlink_stateload` step 11: every link discovered and bridge-sensable, none connected or bridged).
fn library(gpus: usize, links: u8) -> Box<CoreLib> {
    let mut lib = Box::<CoreLib>::default();
    for g in 0..gpus {
        let d = lib.add_device(&gpu(g as u32, 0x10 + g as u8)).unwrap();
        for l in 0..links {
            lib.add_link(d, l, version::V3_1).unwrap();
        }
        let all = LinkMask([(1u64 << links) - 1, 0]);
        lib.devices[d].masks = SyncIn {
            discovered: all,
            bridge_sensable: all,
            ..SyncIn::default()
        };
    }
    lib
}

fn lines(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| String::from(*s)).collect()
}

/// The whole stock sequence for one bridged link pair (GPU 0 link 0 to GPU 1 link 0): discovery from GPU 0 brings
/// both ends from OFF to SWCFG and pairs them by SID; training from GPU 0 takes them to ACTIVE. Each line is one
/// `0x20800a24` (`GPU:link request`) or control, in stock's order; the citations are where stock sends it.
#[test]
fn one_link_pair_golden_sequence() {
    let mut lib = library(2, 1);
    let mut sim = Sim::new(2, 1);
    sim.wire(0, 0, 1, 0);
    sim.optimize_polls = 2;
    sim.hs_delay = 2;

    let changed = lib.get_remote_device_info(&mut sim, 0);
    assert_eq!(
        changed,
        Discovery {
            status: 0,
            changed: [1, 1, 0, 0]
        }
    );
    let want_discovery = lines(&[
        // _nvlink_core_all_links_initialized (nvlink_discovery.c :299-376)
        "0:0 GET_DL",
        "1:0 GET_DL",
        // nvlink_core_initphase1 (nvlink_initialize.c :635-726), SYNC from KT :83
        // a link in RESET has no TX/RX mode read (:655-668)
        "0:0 GET_TL",
        "0:0 GET_DL",
        "0:0 SET_DL INITPHASE1 sync",
        "1:0 GET_TL",
        "1:0 GET_DL",
        "1:0 SET_DL INITPHASE1 sync",
        // nvlink_core_rx_init_term (:770-840)
        "0:0 GET_DL",
        "0:0 SET_RX INIT_TERM sync",
        "1:0 GET_DL",
        "1:0 SET_RX INIT_TERM sync",
        // nvlink_core_set_rx_detect, serial on 3.x (:884-983)
        "0:0 GET_DL",
        "0:0 SET_RXDET sync",
        "0:0 GET_DL",
        "0:0 GET_RXDET",
        "1:0 GET_DL",
        "1:0 SET_RXDET sync",
        "1:0 GET_DL",
        "1:0 GET_RXDET",
        // nvlink_core_enable_common_mode (:1149-1220)
        "0:0 GET_DL",
        "0:0 SET_TX COMMON_MODE sync",
        "1:0 GET_DL",
        "1:0 SET_TX COMMON_MODE sync",
        // nvlink_core_calibrate_links (:1265-1330)
        "0:0 GET_DL",
        "0:0 SET_RX RXCAL sync",
        "1:0 GET_DL",
        "1:0 SET_RX RXCAL sync",
        // nvlink_core_disable_common_mode (:1375-1445)
        "0:0 GET_DL",
        "0:0 SET_TX COMMON_MODE_DISABLE sync",
        "1:0 GET_DL",
        "1:0 SET_TX COMMON_MODE_DISABLE sync",
        // nvlink_core_enable_data (:1490-1557)
        "0:0 GET_DL",
        "0:0 SET_TX DATA_READY sync",
        "1:0 GET_DL",
        "1:0 SET_TX DATA_READY sync",
        // SAFE (:211-264)
        "0:0 GET_DL",
        "0:0 SET_DL SAFE sync",
        "1:0 GET_DL",
        "1:0 SET_DL SAFE sync",
        // nvlink_core_wait_for_link_init (:1722-1821)
        "0:0 GET_DL",
        "1:0 GET_DL",
        // nvlink_core_initnegotiate (:1602-1712)
        "0:0 GET_DL",
        "0:0 SET_DL INITNEGOTIATE sync",
        "1:0 GET_DL",
        "1:0 SET_DL INITNEGOTIATE sync",
        "sleep 1",
        "0:0 GET_DL",
        "0:0 SET_DL POST_INITNEGOTIATE sync",
        "1:0 GET_DL",
        "1:0 SET_DL POST_INITNEGOTIATE sync",
        // _nvlink_core_discover_topology: SIDs match, no token (nvlink_discovery.c :173-247)
        "0:0 GET_DL",
        // knvlinkCoreGetRemoteDeviceInfo: the link is connected now (KT :226-257, KN :1617-1660)
        "0 UPDATE_LINK_CONNECTION link=0 connected remote=11:0 type=2 sid=0x5100000000000002 pci=0x220410de lanes=0xf",
        // _knvlinkActivateDiscoveredP2pConn (KT :1735-1793; KN :1029-1070)
        "0 UPDATE_PEER_LINK_MASK inst=1 mask=0x1",
        "1 UPDATE_LINK_CONNECTION link=0 connected remote=10:0 type=2 sid=0x5100000000000001 pci=0x220410de lanes=0xf",
        "1 UPDATE_PEER_LINK_MASK inst=0 mask=0x1",
        // knvlinkUpdateCurrentConfig on GPU 0, then on its peer (KT :1646-1662, :2475-2508; KN :635-723): the
        // bridge filter's SYNC with the link passed receiver detect (kernel_nvlink_tu102.c :48-81), then the CE
        // remap (KN :700-714, nvlink_ce): the one link takes hub-0 PCE 2 for LCE 4 (nvlink_ce_tests)
        "0 SYNC discovered=0x1 connected=0x1 sensable=0x1 bridged=0x1",
        "0 UPDATE_CURRENT_CONFIG",
        "0 CE_UPDATE_CLASS_DB",
        "0 CE_GET_HUB_PCE_MASK_V2",
        "0 HSHUB_GET_SYSMEM_NVLINK_MASK",
        "0 HSHUB_GET_HSHUB_ID_FOR_LINKS mask=0x1",
        "0 CE_UPDATE_PCE_LCE_MAPPINGS_V2 map=2,3,4,f,f,f grce=0x40000002,0x40000003,0xf,0xf expose=0x1f",
        "0 CE_UPDATE_CLASS_DB",
        "1 SYNC discovered=0x1 connected=0x1 sensable=0x1 bridged=0x1",
        "1 UPDATE_CURRENT_CONFIG",
        "1 CE_UPDATE_CLASS_DB",
        "1 CE_GET_HUB_PCE_MASK_V2",
        "1 HSHUB_GET_SYSMEM_NVLINK_MASK",
        "1 HSHUB_GET_HSHUB_ID_FOR_LINKS mask=0x1",
        "1 CE_UPDATE_PCE_LCE_MAPPINGS_V2 map=2,3,4,f,f,f grce=0x40000002,0x40000003,0xf,0xf expose=0x1f",
        "1 CE_UPDATE_CLASS_DB",
    ]);
    assert_eq!(sim.log, want_discovery);
    assert_eq!(lib.links_to_peer(0, 1), 1);
    assert_eq!(lib.links_to_peer(1, 0), 1);
    assert!(sim.violations.is_empty(), "{:?}", sim.violations);
    let e00 = End { dev: 0, link: 0 };
    let e10 = End { dev: 1, link: 0 };
    assert_eq!(lib.conn_of(e00), Some((e00, e10)));
    assert_eq!(lib.connected_endpoints, 2);
    // KT :232-246 and the activation of the far end (KT :1762-1774, :1805-1829)
    let r = lib.link(e00).remote;
    assert!(r.connected && r.bus == 0x11 && r.link_number == 0 && r.device_type == DEVICE_TYPE_GPU);
    assert_eq!(
        (r.chip_sid, r.ip_ver_dlpl, r.uuid),
        (sim.sid[1], 6, [2; 16])
    );
    let r = lib.link(e10).remote;
    assert!(r.connected && r.bus == 0x10 && r.link_number == 0);
    assert_eq!(
        (r.chip_sid, r.ip_ver_dlpl, r.uuid),
        (sim.sid[0], 6, [1; 16])
    );
    assert!(lib.link(e00).master && !lib.link(e10).master);
    assert_eq!(
        (
            lib.device(0).disconnected_links,
            lib.device(1).disconnected_links
        ),
        (0, 0)
    );
    assert!(lib.link(e00).in_l0 && lib.link(e10).in_l0);

    // GPU 1's own discovery finds nothing left to do: no link of it is disconnected any more
    sim.log.clear();
    assert_eq!(
        lib.get_remote_device_info(&mut sim, 1),
        Discovery::default()
    );
    assert!(sim.log.is_empty(), "{:?}", sim.log);

    let report = lib.train_p2p_links_to_active(&mut sim, Layout::R580, 0, 1);
    let want_training = lines(&[
        // knvlinkTrainP2pLinksToActive (KT :681-702)
        "0 ARE_LINKS_TRAINED 0x1 active_only=true",
        // nvlink_core_check_intranode_conn_state(HS) (nvlink_conn_mgmt.c :387-416): end0 not HS, then neither is
        "0:0 GET_DL",
        "0:0 GET_DL",
        "1:0 GET_DL",
        // ... (SAFE) (:345-385): both SAFE, sublinks not OFF (end0 TX is SAFE), all four sublinks SAFE
        "0:0 GET_DL",
        "1:0 GET_DL",
        "0:0 GET_TX",
        "0:0 GET_TX",
        "1:0 GET_TX",
        "0:0 GET_RX",
        "1:0 GET_RX",
        // _ALT (nvlink_training.c :1026-1178), ASYNC from KT :764
        "0:0 GET_DL",
        "0:0 SET_DL INITOPTIMIZE",
        "1:0 SET_DL INITOPTIMIZE",
        "0:0 SET_DL POST_INITOPTIMIZE",
        "sleep 1000",
        "0:0 SET_DL POST_INITOPTIMIZE",
        "1:0 SET_DL POST_INITOPTIMIZE",
        "sleep 1000",
        "1:0 SET_DL POST_INITOPTIMIZE",
        "0:0 SET_DL PRE_HS",
        "1:0 SET_DL PRE_HS",
        "0:0 SET_DL HS",
        "1:0 GET_DL",
        "sleep 1",
        "1:0 GET_DL",
        "0:0 TRAINING_COMPLETE",
        "1:0 TRAINING_COMPLETE",
        "0:0 SET_TX POST_HS",
        "1:0 SET_TX POST_HS",
        "0:0 SET_DL TRAFFIC_SETUP",
        "1:0 SET_DL TRAFFIC_SETUP",
        "0:0 SET_DL ENABLE_PM",
        "1:0 SET_DL ENABLE_PM",
        // KT :768-787
        "0 ARE_LINKS_TRAINED 0x1 active_only=true",
    ]);
    assert_eq!(sim.log, want_training);
    assert!(sim.violations.is_empty(), "{:?}", sim.violations);
    assert_eq!(
        report,
        TrainReport {
            status: 0,
            trained: 1,
            active: 1,
            skipped: false
        }
    );

    // a second request finds the link active and stops after one ARE_LINKS_TRAINED (KT :705-729)
    sim.log.clear();
    let again = lib.train_p2p_links_to_active(&mut sim, Layout::R580, 0, 1);
    assert_eq!(
        sim.log,
        lines(&["0 ARE_LINKS_TRAINED 0x1 active_only=true"])
    );
    assert!(again.skipped && again.status == 0);
}

/// The PRE_HS request carries the far end's device type and DLPL version (KCB :552-555), exchanged at activation.
#[test]
fn pre_hs_carries_the_far_ends_dlpl() {
    let mut lib = library(2, 1);
    let mut sim = Sim::new(2, 1);
    sim.wire(0, 0, 1, 0);
    sim.gpus[1][0].ip_ver_dlpl = 0x0003_0001;
    lib.devices[1].links[0].ip_ver_dlpl = 0x0003_0001;
    lib.get_remote_device_info(&mut sim, 0);
    assert_eq!(
        lib.link(End { dev: 0, link: 0 }).remote.ip_ver_dlpl,
        0x0003_0001
    );
    assert_eq!(lib.link(End { dev: 1, link: 0 }).remote.ip_ver_dlpl, 6);
    let r = lib.train_p2p_links_to_active(&mut sim, Layout::R580, 0, 1);
    assert_eq!(r.status, 0);
    assert!(sim.violations.is_empty(), "{:?}", sim.violations);
}

/// Two GA102s with an NV4 bridge, crossed (link i to link 3 - i): every link pairs with the right far end and
/// trains; with 620's layout of ARE_LINKS_TRAINED too.
#[test]
fn four_crossed_links_pair_and_train() {
    for layout in [Layout::R580, Layout::R620] {
        let mut lib = library(2, 4);
        let mut sim = Sim::new(2, 4);
        sim.layout = layout;
        for dev in lib.devices.iter_mut().take(2) {
            dev.r620 = layout == Layout::R620;
        }
        for i in 0..4 {
            sim.wire(0, i, 1, 3 - i);
        }
        lib.get_remote_device_info(&mut sim, 0);
        for i in 0..4u8 {
            let e = End { dev: 0, link: i };
            assert_eq!(
                lib.conn_of(e),
                Some((
                    e,
                    End {
                        dev: 1,
                        link: 3 - i
                    }
                ))
            );
            assert!(lib.connected_to(e, 1));
            assert!(lib.connected_to(
                End {
                    dev: 1,
                    link: 3 - i
                },
                0
            ));
        }
        let r = lib.train_p2p_links_to_active(&mut sim, layout, 0, 1);
        assert_eq!(
            r,
            TrainReport {
                status: 0,
                trained: 0xf,
                active: 0xf,
                skipped: false
            }
        );
        assert!(sim.violations.is_empty(), "{:?}", sim.violations);
        // the reverse direction finds everything active
        let back = lib.train_p2p_links_to_active(&mut sim, layout, 1, 0);
        assert!(back.skipped && back.active == 0xf);
    }
}

/// What `GET_NVLINK_STATUS` reads of a link after discovery (`common_nvlinkapi.c` A :940-959): its receiver-detect
/// lanes, its SID when registered, and its far end when connected (another GPU: no loopback).
#[test]
fn status_reads_each_links_discovered_far_end() {
    let mut lib = library(2, 4);
    let mut sim = Sim::new(2, 4);
    for i in 0..4 {
        sim.wire(0, i, 1, 3 - i);
    }
    lib.get_remote_device_info(&mut sim, 0);
    for i in 0..4usize {
        let l = lib.link(End {
            dev: 0,
            link: i as u8,
        });
        let c = lib.status_link(0, i).unwrap();
        assert_ne!(l.local_sid, 0);
        assert_ne!(l.lane_rxdet_status_mask, 0);
        assert_eq!(
            (c.local_sid, c.lane_rxdet_status_mask),
            (Some(l.local_sid), l.lane_rxdet_status_mask)
        );
        let r = c.remote.unwrap();
        assert_eq!(
            (
                r.link_number,
                r.bus,
                r.device_type,
                r.pci_device_id,
                r.chip_sid,
                r.loopback_supported
            ),
            (
                (3 - i) as u8,
                0x11,
                2,
                0x2204_10de,
                l.remote.chip_sid,
                false
            )
        );
    }
    // a GPU without a bridge: no far end; a link not registered has no SID
    let mut one = library(1, 4);
    let mut sim = Sim::new(1, 4);
    one.get_remote_device_info(&mut sim, 0);
    assert_eq!(one.status_link(0, 0).unwrap().remote, None);
    assert_eq!(one.status_link(0, 5).unwrap().local_sid, None);
    assert_eq!(one.status_link(0, MAX_LINKS), None);
}

/// Without SIDs from MINION the core library writes the AN0 token on each link and reads every link (:192-227);
/// a match marks INITNEGOTIATE passed on both ends so ALT still trains (:238-243).
#[test]
fn token_discovery_without_sids() {
    let mut lib = library(2, 2);
    let mut sim = Sim::new(2, 2);
    sim.sids = false;
    sim.wire(0, 0, 1, 1);
    sim.wire(0, 1, 1, 0);
    lib.get_remote_device_info(&mut sim, 0);
    let tokens = sim
        .log
        .iter()
        .filter(|l| l.ends_with("WRITE_TOKEN"))
        .count();
    let reads = sim.log.iter().filter(|l| l.ends_with("READ_TOKEN")).count();
    // link 0:0 reads 0:0, 0:1, 1:0, 1:1 and finds it on 1:1; 0:1 reads 0:0, 0:1, 1:0 and finds it there
    assert_eq!((tokens, reads), (2, 7));
    assert_eq!(
        lib.conn_of(End { dev: 0, link: 0 }),
        Some((End { dev: 0, link: 0 }, End { dev: 1, link: 1 }))
    );
    assert_eq!(
        lib.conn_of(End { dev: 0, link: 1 }),
        Some((End { dev: 0, link: 1 }, End { dev: 1, link: 0 }))
    );
    assert!(lib.link(End { dev: 1, link: 0 }).initnegotiate_config_good);
    let r = lib.train_p2p_links_to_active(&mut sim, Layout::R580, 0, 1);
    assert_eq!(r.active, 3);
    assert!(sim.violations.is_empty(), "{:?}", sim.violations);
}

/// One GA102 without a bridge: the links get INITPHASE1, RX termination and receiver detect, which fails on every
/// link, and nothing after (what stock does at the first CE-caps or `GET_NVLINK_STATUS` query).
#[test]
fn a_single_gpu_without_a_bridge_stops_at_receiver_detect() {
    let mut lib = library(1, 4);
    let mut sim = Sim::new(1, 4);
    let changed = lib.get_remote_device_info(&mut sim, 0);
    assert_eq!(changed, Discovery::default());
    assert!(sim.violations.is_empty(), "{:?}", sim.violations);
    let mut want = Vec::new();
    // all_links_initialized
    for l in 0..4 {
        want.push(std::format!("0:{l} GET_DL"));
    }
    for l in 0..4 {
        // a link in RESET has no TX/RX mode read (nvlink_initialize.c :655-668)
        for s in ["GET_TL", "GET_DL", "SET_DL INITPHASE1 sync"] {
            want.push(std::format!("0:{l} {s}"));
        }
    }
    for l in 0..4 {
        want.push(std::format!("0:{l} GET_DL"));
        want.push(std::format!("0:{l} SET_RX INIT_TERM sync"));
    }
    for l in 0..4 {
        for s in ["GET_DL", "SET_RXDET sync", "GET_DL", "GET_RXDET"] {
            want.push(std::format!("0:{l} {s}"));
        }
    }
    // no link passed receiver detect: no common mode, SAFE, polls or INITNEGOTIATE; wait_for_link_init still reads
    // each link once (OFF: "failing status is expected")
    for l in 0..4 {
        want.push(std::format!("0:{l} GET_DL"));
    }
    want.push(String::from("sleep 1"));
    assert_eq!(sim.log, want);
    for l in 0..4 {
        let k = lib.link(End { dev: 0, link: l });
        assert!(!k.rx_detected && !k.remote.connected && k.lane_rxdet_status_mask == 0);
    }
    assert_eq!(lib.device(0).disconnected_links, 0xf);
    // training has nothing connected: the Ampere early-out returns before any control (KT :656-679)
    sim.log.clear();
    let r = lib.train_p2p_links_to_active(&mut sim, Layout::R580, 0, 0);
    assert!(r.skipped && sim.log.is_empty());
}

/// A second discovery call with nothing new registered sends nothing (`bNewEndpoints` is false, :72).
#[test]
fn discovery_runs_once_per_registration() {
    let mut lib = library(1, 4);
    let mut sim = Sim::new(1, 4);
    lib.get_remote_device_info(&mut sim, 0);
    sim.log.clear();
    lib.get_remote_device_info(&mut sim, 0);
    assert!(sim.log.is_empty(), "{:?}", sim.log);
}

/// The simulated bridge refuses steps out of stock's order, so a sequence that skipped one would be caught.
#[test]
fn the_bridge_refuses_out_of_order_steps() {
    let mut sim = Sim::new(2, 1);
    sim.wire(0, 0, 1, 0);
    let mut b = [0u8; CORE_CALLBACK_BYTES];
    for cb in [
        Callback::set_dl(dl::SAFE, SYNC, (0, 0)),
        Callback::SetRxSublinkDetect { sync: true },
        Callback::SetTxSublinkMode {
            mode: tx::COMMON_MODE,
            sync: true,
        },
        Callback::set_dl(dl::INITOPTIMIZE, ASYNC, (0, 0)),
        Callback::set_dl(dl::HS, ASYNC, (0, 0)),
        Callback::TrainingComplete,
        Callback::SetDlLinkMode {
            mode: dl::INITPHASE1,
            sync: true,
            link_mode: 0,
            pre_hs: (0, 0),
        },
    ] {
        encode_callback(0, &cb, &mut b).unwrap();
        assert_eq!(
            sim.control(0, CMD_CORE_CALLBACK, &mut b),
            NV_ERR_INVALID_STATE,
            "{cb:?}"
        );
    }
    assert_eq!(sim.violations.len(), 7);
}

/// A link that never reaches ACTIVE: the poll for HS on the far end runs out after 7000 reads a millisecond apart
/// (NVLINK_TRANSITION_HS_TIMEOUT), and the second ARE_LINKS_TRAINED makes KT answer NV_ERR_INVALID_STATE (:789-811).
#[test]
fn a_link_that_stays_in_safe_fails_training() {
    let mut lib = library(2, 1);
    let mut sim = Sim::new(2, 1);
    sim.wire(0, 0, 1, 0);
    lib.get_remote_device_info(&mut sim, 0);
    sim.hs_delay = u32::MAX;
    sim.log.clear();
    let r = lib.train_p2p_links_to_active(&mut sim, Layout::R580, 0, 1);
    assert_eq!(
        r,
        TrainReport {
            status: NV_ERR_INVALID_STATE,
            trained: 1,
            active: 0,
            skipped: false
        }
    );
    let polls = sim.log.iter().filter(|l| *l == "1:0 GET_DL").count();
    // the HS check and the SAFE check read it once each, the poll once before its loop and 6999 times in it
    assert_eq!(polls, 1 + 1 + 1 + 6999);
}

/// With no connection left to train, `nvlink_lib_train_links_from_swcfg_to_active` returns the last state check's
/// status (`nvlink_kern_training_entry.c` A :281-299, :315-359): `NV_ERR_INVALID_STATE` for an HS/SAFE pair, success
/// once both ends are HS.
#[test]
fn nothing_left_to_train_returns_the_last_state_check() {
    let mut lib = library(2, 1);
    let mut sim = Sim::new(2, 1);
    sim.wire(0, 0, 1, 0);
    lib.get_remote_device_info(&mut sim, 0);
    sim.hs_delay = u32::MAX;
    lib.train_p2p_links_to_active(&mut sim, Layout::R580, 0, 1);
    let links = [End { dev: 0, link: 0 }];
    assert_eq!((sim.gpus[0][0].dl, sim.gpus[1][0].dl), (dl::HS, dl::SAFE));
    assert_eq!(
        lib.train_links_from_swcfg_to_active(&mut sim, &links, ASYNC),
        NV_ERR_INVALID_STATE
    );
    sim.gpus[1][0].dl = dl::HS;
    assert_eq!(
        lib.train_links_from_swcfg_to_active(&mut sim, &links, ASYNC),
        0
    );
}

/// POST_INITOPTIMIZE that never says done is sent INITOPTIMIZE_MAX_POLLS times (stock divergence SD-302).
#[test]
fn post_initoptimize_poll_is_bounded() {
    let mut lib = library(2, 1);
    let mut sim = Sim::new(2, 1);
    sim.wire(0, 0, 1, 0);
    lib.get_remote_device_info(&mut sim, 0);
    sim.optimize_polls = u32::MAX;
    let r = lib.train_p2p_links_to_active(&mut sim, Layout::R580, 0, 1);
    let polls = sim
        .log
        .iter()
        .filter(|l| *l == "0:0 SET_DL POST_INITOPTIMIZE")
        .count();
    assert_eq!(polls as u32, INITOPTIMIZE_MAX_POLLS);
    assert_eq!(r.status, NV_ERR_INVALID_STATE);
}

/// A transport that dies stops answering; every later request fails and the library ends without a connection.
#[test]
fn a_dead_transport_leaves_the_links_disconnected() {
    let mut lib = library(2, 1);
    let mut sim = Sim::new(2, 1);
    sim.wire(0, 0, 1, 0);
    sim.dead_from = Some(20);
    let changed = lib.get_remote_device_info(&mut sim, 0);
    assert_eq!(changed, Discovery::default());
    assert_eq!(lib.conn_count, 0);
    assert!(sim.violations.is_empty(), "{:?}", sim.violations);
}

/// A failed receiver-detect read keeps the link out of the rest of the sequence, and its far end with it.
#[test]
fn a_failed_rxdet_read_drops_the_link() {
    let mut lib = library(2, 2);
    let mut sim = Sim::new(2, 2);
    sim.wire(0, 0, 1, 0);
    sim.wire(0, 1, 1, 1);
    // the 0:0 GET_RXDET is control 4 + 4 * 3 + 4 * 2 + 3 = 27 (all_links_initialized, initphase1 of links in
    // RESET, init_term, then GET_DL, SET_RXDET, GET_DL)
    sim.fail_at = Some((27, NV_ERR_GENERIC));
    lib.get_remote_device_info(&mut sim, 0);
    assert_eq!(sim.log[27], "0:0 GET_RXDET");
    assert!(!lib.link(End { dev: 0, link: 0 }).rx_detected);
    assert_eq!(lib.conn_of(End { dev: 0, link: 0 }), None);
    assert!(lib.conn_of(End { dev: 0, link: 1 }).is_some());
    // 1:0 still detected its receiver and asked for SAFE, which needs both ends: it never gets there
    assert_eq!(lib.conn_of(End { dev: 1, link: 0 }), None);
    let r = lib.train_p2p_links_to_active(&mut sim, Layout::R580, 0, 1);
    assert_eq!((r.status, r.trained, r.active), (0, 2, 2));
}

#[test]
fn registration_refuses_what_is_not_ported() {
    let mut lib = Box::<CoreLib>::default();
    let mut id = gpu(0, 1);
    id.version = version::V4_0;
    assert_eq!(lib.add_device(&id), Err(RegisterError::Version));
    id.version = version::V3_0;
    let d = lib.add_device(&id).unwrap();
    assert_eq!(lib.add_link(d, 0, 5), Ok(End { dev: 0, link: 0 }));
    assert_eq!(lib.add_link(d, 0, 5), Err(RegisterError::Invalid));
    assert_eq!(
        lib.add_link(d, MAX_LINKS as u8, 5),
        Err(RegisterError::Invalid)
    );
    assert_eq!(lib.add_link(1, 0, 5), Err(RegisterError::Invalid));
    for i in 1..MAX_DEVICES {
        lib.add_device(&gpu(i as u32, 2 + i as u8)).unwrap();
    }
    assert_eq!(lib.add_device(&gpu(9, 9)), Err(RegisterError::Full));
}

/// GSP-RM of one simulated GPU behind the probe transport, with a transport error from the n-th control on.
fn kept_state() -> super::super::nvlink_gsp_ctrl::KernelNvlinkLite {
    let mut s = super::super::nvlink_gsp_ctrl::KernelNvlinkLite::ABSENT;
    s.present = true;
    s.ip_ver_nvlink = version::V3_1;
    s.enabled = gsp::LinkMask([0xf, 0]);
    s.ip_ver_dlpl = [6; MAX_LINKS];
    s.pci_device_id = 0x2204_10de;
    s
}

/// `ga10x_nvlink=train` on one GPU: StateLoad's registration from the kept state, then the discovery stock runs at
/// the first CE-caps or `GET_NVLINK_STATUS` query; on a GA102 without a bridge every link stops at receiver detect.
#[test]
fn one_gpu_registration_and_discovery() {
    let mut lib = Box::<CoreLib>::default();
    let id = DeviceId::from_gpu_id(0x0001_4100, version::V3_1, 0x2204_10de);
    assert_eq!((id.domain, id.bus, id.device), (1, 0x41, 0));
    assert_eq!(register_gpu(&mut lib, &kept_state(), &id), Ok(0));
    assert_eq!(
        (
            lib.device(0).count,
            lib.device(0).enabled_links,
            lib.registered_endpoints
        ),
        (4, 0xf, 4)
    );
    assert_eq!(lib.link(End { dev: 0, link: 3 }).ip_ver_dlpl, 6);
    let mut one = OneSim {
        sim: Sim::new(1, 4),
        error_from: usize::MAX,
        calls: 0,
    };
    let mut slept = 0;
    let mut t = OneGpu::new(&mut one, |ms| slept += ms);
    assert_eq!(lib.get_remote_device_info(&mut t, 0), Discovery::default());
    // 4 + 4 * 3 + 4 * 2 + 4 * 4 + 4: see a_single_gpu_without_a_bridge_stops_at_receiver_detect; a GA102 with no
    // bridge sent the same 44 (0x2c), 4 failed, under `ga10x_nvlink=train`
    assert_eq!((t.sent(), t.failed(), t.transport_error()), (44, 4, None));
    // a request for another device is not sent
    assert_eq!(
        t.control(1, CMD_CORE_CALLBACK, &mut [0; CORE_CALLBACK_BYTES]),
        NV_ERR_GENERIC
    );
    assert_eq!(t.sent(), 44);
    let _ = t;
    assert_eq!(slept, 1);
}

/// The first transport error ends the conversation: nothing more is sent and nothing slept.
#[test]
fn one_gpu_stops_at_the_first_transport_error() {
    let mut lib = Box::<CoreLib>::default();
    register_gpu(
        &mut lib,
        &kept_state(),
        &DeviceId::from_gpu_id(0x100, version::V3_1, 0),
    )
    .unwrap();
    let mut one = OneSim {
        sim: Sim::new(1, 4),
        error_from: 6,
        calls: 0,
    };
    let mut slept = 0;
    let mut t = OneGpu::new(&mut one, |ms| slept += ms);
    lib.get_remote_device_info(&mut t, 0);
    assert_eq!((t.sent(), t.transport_error()), (7, Some(-110)));
    let _ = t;
    assert_eq!((one.calls, slept), (7, 0));
}

// --- the per-node library: activation, P2P caps, several GPUs, unload (S5) -------------------------------------------

use super::sim::SimPorts;

/// The sim's lines that are not a core-library request or a sleep: the activation RPCs, SYNC, `ARE_LINKS_TRAINED`,
/// transport errors.
fn rpcs(log: &[String]) -> Vec<String> {
    log.iter()
        .filter(|l| {
            let first = l.split(' ').next().unwrap_or("");
            !first.contains(':') && first != "sleep"
        })
        .cloned()
        .collect()
}

/// A GPU instance at or past `NV_MAX_DEVICES` cannot index `peerLinkMasks`.
#[test]
fn registration_refuses_an_instance_past_the_peer_masks() {
    let mut lib = Box::<CoreLib>::default();
    assert_eq!(
        lib.add_device(&gpu(MAX_INSTANCES as u32, 1)),
        Err(RegisterError::Invalid)
    );
    assert_eq!(lib.add_device(&gpu(31, 1)), Ok(0));
}

/// The activation RPCs' blocks: offsets from A's and B's declarations (identical), sizes from both export tables.
#[test]
fn activation_rpcs_have_stocks_layout_and_sizes() {
    let size = |abi, cmd| {
        crate::rmapi::server::control_info_in(abi, cmd)
            .unwrap()
            .param_size as usize
    };
    for cmd in LIBRARY_COMMANDS {
        assert_eq!(
            size(crate::rmapi::abi::Abi::R580, cmd),
            library_param_bytes(Layout::R580, cmd),
            "{cmd:#x}"
        );
    }
    assert_eq!(for_firmware(false), Some(Layout::R580));
    {
        let _reset = ResetProfile;
        crate::profile::set_thread_override(Some(Some(&crate::profile::v620_85_02::PROFILE)));
        for cmd in LIBRARY_COMMANDS {
            assert_eq!(
                size(crate::rmapi::abi::Abi::Gmc, cmd),
                library_param_bytes(Layout::R620, cmd),
                "{cmd:#x}"
            );
        }
        assert_eq!(for_firmware(true), Some(Layout::R620));
    }
    let mut l = Link {
        lane_rxdet_status_mask: 0xf,
        ..Link::default()
    };
    l.remote = RemoteEndInfo {
        connected: true,
        domain: 0x0102_0304,
        bus: 0x41,
        device: 2,
        function: 3,
        pci_device_id: 0x2204_10de,
        device_type: DEVICE_TYPE_GPU,
        link_number: 3,
        chip_sid: 0x1122_3344_5566_7788,
        ..RemoteEndInfo::default()
    };
    let mut b = [0xa5u8; UPDATE_LINK_CONNECTION_BYTES];
    encode_link_connection(1, &l, &mut b);
    let mut want = [0u8; UPDATE_LINK_CONNECTION_BYTES];
    want[0] = 2; // remoteDeviceType
    want[8..16].copy_from_slice(&0x1122_3344_5566_7788u64.to_le_bytes()); // remoteChipSid
    want[16] = 1; // linkId
    want[20] = 0xf; // laneRxdetStatusMask
    want[24] = 3; // remoteLinkNumber
    want[28..32].copy_from_slice(&0x2204_10deu32.to_le_bytes()); // remotePciDeviceId
    want[32..36].copy_from_slice(&0x0102_0304u32.to_le_bytes()); // remoteDomain
    want[36..40].copy_from_slice(&[0x41, 2, 3, 1]); // remoteBus, remoteDevice, remoteFunction, bConnected
    assert_eq!(b, want);
    let mut b = [0xa5u8; UPDATE_PEER_LINK_MASK_BYTES];
    encode_peer_link_mask(5, 0xc, &mut b);
    let mut want = [0u8; UPDATE_PEER_LINK_MASK_BYTES];
    want[0] = 5; // gpuInst
    want[8] = 0xc; // peerLinkMask
    assert_eq!(b, want);
}

/// Two GA102s with an NV4 bridge, crossed, both layouts: a P2P-caps query (`p2p_caps.c` :170-260) from GPU 0 runs
/// discovery, the activation RPCs of every link in stock's order, `UPDATE_CURRENT_CONFIG` on both GPUs, the
/// connection check (no second discovery: GPU 1 counts four links back) and the training.
#[test]
fn nv4_crossed_pair_activation_golden() {
    for layout in [Layout::R580, Layout::R620] {
        let mut lib = library(2, 4);
        let mut sim = Sim::new(2, 4);
        sim.layout = layout;
        for dev in lib.devices.iter_mut().take(2) {
            dev.r620 = layout == Layout::R620;
        }
        for i in 0..4 {
            sim.wire(0, i, 1, 3 - i);
        }
        let mut t = Routed::new(SimPorts::new(&mut sim), 0b11);
        assert!(lib.p2p_caps_over_nvlink(&mut t, layout, &[Some(0), Some(1)]));
        assert_eq!(t.transport_error, [None; MAX_DEVICES]);
        let _ = t;
        assert!(sim.violations.is_empty(), "{:?}", sim.violations);
        let ulc = |g: usize, link: usize, bus: u8, far: usize| {
            std::format!(
                "{g} UPDATE_LINK_CONNECTION link={link} connected remote={bus:02x}:{far} type=2 sid={:#x} pci=0x220410de lanes=0xf",
                0x5100_0000_0000_0001u64 + u64::from(bus - 0x10)
            )
        };
        let mut want = Vec::new();
        // KT :226-257: each of GPU 0's links, in link order
        for i in 0..4 {
            want.push(ulc(0, i, 0x11, 3 - i));
        }
        // KT :1589-1643, :1735-1793: per link, the mask on GPU 0, the far end's record on GPU 1, its mask
        for i in 0..4usize {
            want.push(std::format!(
                "0 UPDATE_PEER_LINK_MASK inst=1 mask={:#x}",
                (1u64 << (i + 1)) - 1
            ));
            want.push(ulc(1, 3 - i, 0x10, i));
            want.push(std::format!(
                "1 UPDATE_PEER_LINK_MASK inst=0 mask={:#x}",
                0xfu64 & !((1u64 << (3 - i)) - 1)
            ));
        }
        // knvlinkUpdateCurrentConfig on each (KN :635-723) with its CE remap (KN :700-714, kernel_ce.c :708-823):
        // all four links on hub 0 take PCEs 2, 5, 3, 4 for LCE 4 (nvlink_ce_tests)
        for g in 0..2 {
            want.push(std::format!(
                "{g} SYNC discovered=0xf connected=0xf sensable=0xf bridged=0xf"
            ));
            want.push(std::format!("{g} UPDATE_CURRENT_CONFIG"));
            want.push(std::format!("{g} CE_UPDATE_CLASS_DB"));
            want.push(std::format!("{g} CE_GET_HUB_PCE_MASK_V2"));
            want.push(std::format!("{g} HSHUB_GET_SYSMEM_NVLINK_MASK"));
            want.push(std::format!("{g} HSHUB_GET_HSHUB_ID_FOR_LINKS mask=0xf"));
            want.push(std::format!(
                "{g} CE_UPDATE_PCE_LCE_MAPPINGS_V2 map=2,3,4,4,4,4 grce=0x40000002,0x40000003,0xf,0xf expose=0x1f"
            ));
            want.push(std::format!("{g} CE_UPDATE_CLASS_DB"));
        }
        // knvlinkTrainP2pLinksToActive (KT :681-787)
        want.push(String::from("0 ARE_LINKS_TRAINED 0xf active_only=true"));
        want.push(String::from("0 ARE_LINKS_TRAINED 0xf active_only=true"));
        assert_eq!(rpcs(&sim.log), want, "{layout:?}");
        assert_eq!(
            (lib.links_to_peer(0, 1), lib.links_to_peer(1, 0)),
            (0xf, 0xf)
        );
        for i in 0..4u8 {
            assert!(lib.link(End { dev: 0, link: i }).master);
            assert!(
                !lib.link(End {
                    dev: 1,
                    link: 3 - i
                })
                .master
            );
        }
    }
}

/// Four GA102s in one library, two bridged pairs (0-1, 2-3), each GPU with its own GSP-RM: the first discovery
/// brings every registered link of all four GPUs up and pairs both connections; each pair is activated by its own
/// query; a query between GPUs of different pairs finds no link, sends nothing more and trains nothing.
#[test]
fn four_gpus_share_one_library() {
    let mut lib = library(4, 1);
    let mut sim = Sim::new(4, 1);
    sim.wire(0, 0, 1, 0);
    sim.wire(2, 0, 3, 0);
    let mut t = Routed::new(SimPorts::new(&mut sim), 0b1111);
    assert!(lib.p2p_caps_over_nvlink(&mut t, Layout::R580, &[Some(0), Some(1)]));
    assert!(t.sent.iter().all(|&n| n > 0), "{:?}", t.sent);
    let log = t.ports.sim.log.clone();
    for g in 0..4 {
        assert!(
            log.contains(&std::format!("{g}:0 SET_DL INITPHASE1 sync")),
            "{g}"
        );
    }
    assert!(!rpcs(&log)
        .iter()
        .any(|l| l.starts_with('2') || l.starts_with('3')));
    assert_eq!(lib.conn_count, 2);
    assert_eq!(lib.device(2).disconnected_links, 1);

    t.ports.sim.log.clear();
    assert!(lib.p2p_caps_over_nvlink(&mut t, Layout::R580, &[Some(2), Some(3)]));
    // nothing new registered: no core-library request before the activation (`bNewEndpoints`, :72)
    assert_eq!(
        rpcs(&t.ports.sim.log)[..4],
        lines(&[
            "2 UPDATE_LINK_CONNECTION link=0 connected remote=13:0 type=2 sid=0x5100000000000004 pci=0x220410de lanes=0xf",
            "2 UPDATE_PEER_LINK_MASK inst=3 mask=0x1",
            "3 UPDATE_LINK_CONNECTION link=0 connected remote=12:0 type=2 sid=0x5100000000000003 pci=0x220410de lanes=0xf",
            "3 UPDATE_PEER_LINK_MASK inst=2 mask=0x1",
        ])
    );
    assert_eq!(t.ports.sim.log[0], "2 UPDATE_LINK_CONNECTION link=0 connected remote=13:0 type=2 sid=0x5100000000000004 pci=0x220410de lanes=0xf");

    t.ports.sim.log.clear();
    assert!(!lib.p2p_caps_over_nvlink(&mut t, Layout::R580, &[Some(0), Some(2)]));
    assert!(t.ports.sim.log.is_empty(), "{:?}", t.ports.sim.log);
    assert_eq!(
        lib.p2p_connection_status(&mut t, 0, 2),
        NV_ERR_NOT_SUPPORTED
    );
    // a GPU without KernelNvlink
    assert!(!lib.p2p_caps_over_nvlink(&mut t, Layout::R580, &[Some(0), None]));
    assert_eq!(t.transport_error, [None; MAX_DEVICES]);
    let _ = t;
    assert!(sim.violations.is_empty(), "{:?}", sim.violations);
}

/// One GPU of a trained pair unloads: stock's StatePostUnload and purge (KS :973-1060) send only the peer's
/// `UPDATE_PEER_LINK_MASK` 0 (KCL :540-552); the peer's link is disconnected again, the library keeps no trace of the
/// GPU, and the peer's next discovery tells its GSP-RM the link is gone and sends nothing else. A GPU registered
/// later takes the free slot.
#[test]
fn unloading_one_gpu_of_a_pair() {
    let mut lib = library(2, 1);
    let mut sim = Sim::new(2, 1);
    sim.wire(0, 0, 1, 0);
    assert!(lib.p2p_caps_over_nvlink(&mut sim, Layout::R580, &[Some(0), Some(1)]));
    assert_eq!(
        (
            lib.registered_endpoints,
            lib.connected_endpoints,
            lib.not_connected_endpoints
        ),
        (2, 2, 0)
    );

    sim.log.clear();
    assert_eq!(lib.remove_gpu(&mut sim, 1), 0);
    assert_eq!(sim.log, lines(&["0 UPDATE_PEER_LINK_MASK inst=1 mask=0x0"]));
    assert_eq!(lib.count, 1);
    assert_eq!(lib.registered().collect::<Vec<_>>(), [0]);
    assert!(!lib.device(1).registered && lib.device(1).count == 0);
    assert_eq!(lib.device(1).peer_link_masks, [0; MAX_INSTANCES]);
    assert_eq!(
        (
            lib.registered_endpoints,
            lib.connected_endpoints,
            lib.not_connected_endpoints
        ),
        (1, 0, 1)
    );
    assert_eq!((lib.conn_count, lib.device(0).disconnected_links), (0, 1));
    assert_eq!(lib.device(0).peer_link_masks[1], 0);
    let mut all = [End::default(); MAX_CONNS];
    assert_eq!(lib.all_links(&mut all), 1);

    sim.log.clear();
    let r = lib.get_remote_device_info(&mut sim, 0);
    assert_eq!(
        r,
        Discovery {
            status: 0,
            changed: [1, 0, 0, 0]
        }
    );
    assert_eq!(
        sim.log,
        lines(&["0 UPDATE_LINK_CONNECTION link=0 disconnected lanes=0xf"])
    );
    assert!(!lib.link(End { dev: 0, link: 0 }).remote.connected);
    sim.log.clear();
    assert!(!lib.p2p_caps_over_nvlink(&mut sim, Layout::R580, &[Some(0), None]));
    assert!(sim.log.is_empty(), "{:?}", sim.log);
    assert!(sim.violations.is_empty(), "{:?}", sim.violations);

    // removing it again, or a slot never used, does nothing
    assert_eq!(lib.remove_gpu(&mut sim, 1), 0);
    assert_eq!(lib.remove_gpu(&mut sim, 3), 0);
    assert!(sim.log.is_empty());
    assert_eq!(lib.add_device(&gpu(1, 0x11)), Ok(1));
    assert_eq!(lib.registered().collect::<Vec<_>>(), [0, 1]);
}

/// A transport error on one GPU ends that GPU's conversation only: GPU 1's GSP-RM stops answering at its
/// `UPDATE_LINK_CONNECTION` (its 26th request, after the 25 of discovery); the activation fails with it (KT
/// :1779-1783), so no configuration update and no training follow, and GPU 0 is still reached afterwards.
#[test]
fn a_transport_error_on_one_gpu_only() {
    let mut lib = library(2, 1);
    let mut sim = Sim::new(2, 1);
    sim.wire(0, 0, 1, 0);
    let mut ports = SimPorts::new(&mut sim);
    ports.error_from[1] = 25;
    let mut t = Routed::new(ports, 0b11);
    assert!(!lib.p2p_caps_over_nvlink(&mut t, Layout::R580, &[Some(0), Some(1)]));
    assert_eq!(t.transport_error, [None, Some(-110), None, None]);
    assert_eq!(t.sent[1], 26);
    assert_eq!(
        rpcs(&t.ports.sim.log),
        lines(&[
            "0 UPDATE_LINK_CONNECTION link=0 connected remote=11:0 type=2 sid=0x5100000000000002 pci=0x220410de lanes=0xf",
            "0 UPDATE_PEER_LINK_MASK inst=1 mask=0x1",
            "1 (transport error) 0x20800a82",
        ])
    );
    // GPU 1 is not reached again; GPU 0 is
    t.ports.sim.log.clear();
    let sent0 = t.sent[0];
    assert_eq!(lib.update_current_config(&mut t, 1), NV_ERR_GENERIC);
    assert_eq!(lib.update_current_config(&mut t, 0), 0);
    assert_eq!(
        t.ports.sim.log,
        lines(&[
            "0 SYNC discovered=0x1 connected=0x1 sensable=0x1 bridged=0x1",
            "0 UPDATE_CURRENT_CONFIG",
            "0 CE_UPDATE_CLASS_DB",
            "0 CE_GET_HUB_PCE_MASK_V2",
            "0 HSHUB_GET_SYSMEM_NVLINK_MASK",
            "0 HSHUB_GET_HSHUB_ID_FOR_LINKS mask=0x1",
            "0 CE_UPDATE_PCE_LCE_MAPPINGS_V2 map=2,3,4,f,f,f grce=0x40000002,0x40000003,0xf,0xf expose=0x1f",
            "0 CE_UPDATE_CLASS_DB",
        ])
    );
    assert_eq!((t.sent[0], t.sent[1]), (sent0 + 8, 26));
    let _ = t;
    assert!(sim.violations.is_empty(), "{:?}", sim.violations);
}

/// A transport error inside the CE remap: the transport refuses that GPU's later requests, so the remap's query
/// failures are passed over as stock passes over a failed query (kernel_ce_ga100.c :478-488), the map is not sent
/// and its failure is the result (kernel_ce.c :806-811); a spent budget sends nothing at all.
#[test]
fn a_transport_error_in_the_ce_remap_ends_it() {
    let mut lib = library(2, 1);
    let mut sim = Sim::new(2, 1);
    sim.wire(0, 0, 1, 0);
    let mut t = Routed::new(SimPorts::new(&mut sim), 0b11);
    assert!(lib.p2p_caps_over_nvlink(&mut t, Layout::R580, &[Some(0), Some(1)]));
    assert_eq!(lib.devices[0].ce.status, 0);
    assert!(lib.devices[0].ce.sent);
    assert_eq!(lib.devices[0].ce.map & 0xff_ffff, 0xfff432);
    // SYNC, UPDATE_CURRENT_CONFIG, CE_UPDATE_CLASS_DB answered; CE_GET_HUB_PCE_MASK_V2 is the transport error
    t.ports.error_from[0] = t.ports.calls[0] + 3;
    t.ports.sim.log.clear();
    assert_eq!(lib.update_current_config(&mut t, 0), NV_ERR_GENERIC);
    assert_eq!(
        t.ports.sim.log,
        lines(&[
            "0 SYNC discovered=0x1 connected=0x1 sensable=0x1 bridged=0x1",
            "0 UPDATE_CURRENT_CONFIG",
            "0 CE_UPDATE_CLASS_DB",
            "0 (transport error) 0x20802a0e",
        ])
    );
    assert_eq!(t.transport_error[0], Some(-110));
    assert!(!lib.devices[0].ce.sent);
    // the largest map stays cached (kernel_ce_ga100.c :338-367)
    assert_eq!(lib.devices[0].ce_max.expose, 0x1f);
    t.ports.sim.log.clear();
    t.ports.spent[1] = true;
    assert_eq!(lib.update_current_config(&mut t, 1), NV_ERR_GENERIC);
    assert!(t.ports.sim.log.is_empty());
    assert_eq!(t.transport_error[1], Some(0));
    let _ = t;
    assert!(sim.violations.is_empty(), "{:?}", sim.violations);
}

/// A GPU whose unanswered-request budget is spent is never sent a request; the other GPU's discovery runs alone
/// (its link finds no far end), so the query reports no NVLink P2P and trains nothing.
#[test]
fn a_spent_budget_on_one_gpu_only() {
    let mut lib = library(2, 1);
    let mut sim = Sim::new(2, 1);
    sim.wire(0, 0, 1, 0);
    let mut ports = SimPorts::new(&mut sim);
    ports.spent[1] = true;
    let mut t = Routed::new(ports, 0b11);
    assert!(!lib.p2p_caps_over_nvlink(&mut t, Layout::R580, &[Some(0), Some(1)]));
    assert_eq!(t.transport_error, [None, Some(0), None, None]);
    assert_eq!((t.sent[1], t.ports.calls[1]), (0, 0));
    assert!(t.sent[0] > 0);
    assert!(
        t.ports.sim.log.iter().all(|l| !l.starts_with('1')),
        "{:?}",
        t.ports.sim.log
    );
    assert!(rpcs(&t.ports.sim.log).is_empty(), "{:?}", t.ports.sim.log);
    let _ = t;
    assert!(sim.violations.is_empty(), "{:?}", sim.violations);
}

/// One GA102 without a bridge through the per-node transport: a P2P-caps query for it alone (loopback, `p2p_caps.c`
/// :204) runs the discovery, which sends the same 44 requests as before (4 failed, receiver detect), finds no link to
/// itself and trains nothing: nothing is sent after the 44.
#[test]
fn a_single_gpu_sends_the_same_44_requests() {
    let mut lib = Box::<CoreLib>::default();
    let loaded = Loaded {
        masks: SyncIn {
            discovered: LinkMask([0xf, 0]),
            bridge_sensable: LinkMask([0xf, 0]),
            ..SyncIn::default()
        },
        initialized_links: 0,
    };
    let mut id = DeviceId::from_gpu_id(0x0001_4100, version::V3_1, 0x2204_10de);
    id.uuid = [7; 16];
    assert_eq!(
        register_loaded(&mut lib, &kept_state(), &id, &loaded),
        Ok(0)
    );
    assert_eq!(
        (
            lib.device(0).gpu_id,
            lib.device(0).uuid,
            lib.device(0).masks
        ),
        (0x0001_4100, [7; 16], loaded.masks)
    );
    assert!(lib.new_endpoints && lib.registered_endpoints == 4);
    let mut sim = Sim::new(1, 4);
    let mut t = Routed::new(SimPorts::new(&mut sim), 0b1);
    assert!(!lib.p2p_caps_over_nvlink(&mut t, Layout::R580, &[Some(0)]));
    assert_eq!(
        (t.sent[0], t.failed[0], t.transport_error[0]),
        (44, 4, None)
    );
    assert!(rpcs(&t.ports.sim.log).is_empty(), "{:?}", t.ports.sim.log);
    // a second query sends nothing
    t.ports.sim.log.clear();
    assert!(!lib.p2p_caps_over_nvlink(&mut t, Layout::R580, &[Some(0)]));
    assert_eq!(t.sent[0], 44);
    let _ = t;
    assert!(sim.violations.is_empty(), "{:?}", sim.violations);
}

/// Unregistering a device takes each of its links out (`nvlink_lib_unregister_device`): an unconnected link takes one
/// from `notConnectedEndpoints`, wrapping as stock's `NvU32` does; the slot is free and clean for the next GPU.
#[test]
fn unregistering_a_device_leaves_a_clean_slot() {
    let mut lib = library(2, 2);
    lib.devices[1].peer_link_masks[0] = 3;
    lib.devices[1].initialized_links = 3;
    lib.unregister_device(1);
    assert_eq!((lib.count, lib.registered_endpoints), (1, 2));
    assert_eq!(lib.not_connected_endpoints, 0u32.wrapping_sub(2));
    let d = lib.device(1);
    assert!(!d.registered && d.count == 0 && d.enabled_links == 0 && d.initialized_links == 0);
    assert_eq!(d.peer_link_masks, [0; MAX_INSTANCES]);
    assert!(d.links.iter().all(|l| !l.registered && !l.remote.connected));
    assert_eq!(lib.add_device(&gpu(4, 0x14)), Ok(1));
    assert_eq!(lib.add_link(1, 0, 6).map(|e| lib.link(e).token), Ok(5));
}

/// `GET_NVLINK_CAPS` (`common_nvlinkapi.c` A :234-347) runs the bridge filter (A :271) before it reports
/// `SLI_BRIDGE` (A :116-118): before discovery no link has passed receiver detect, so it sends a SYNC with no bridged
/// link and reports none; after a discovery that detected the bridge it sends the bridged links and reports
/// `SLI_BRIDGE`, and the filtered masks stay in the device for the next CAPS and STATUS, as in stock's KernelNvlink.
/// A GPU without a bridge stays unbridged.
#[test]
fn caps_report_the_bridge_once_discovery_detected_it() {
    let mut lib = library(2, 4);
    let mut sim = Sim::new(2, 4);
    for i in 0..4 {
        sim.wire(0, i, 1, i);
    }
    let all = LinkMask([0xf, 0]);
    let mut state = ctrl::KernelNvlinkLite::ABSENT;
    (state.present, state.nvlink_enabled) = (true, true);
    state.ip_ver_nvlink = version::V3_1;
    (state.discovered, state.enabled, state.bridge_sensable) = (all, all, all);
    let caps = |lib: &mut CoreLib, sim: &mut Sim| {
        let mut out = [0u8; 48];
        assert_eq!(lib.get_nvlink_caps(sim, 0, state, &mut out), Some(()));
        out
    };
    let out = caps(&mut lib, &mut sim);
    assert_eq!((out[0], out[1]), (0x9f, 0x15));
    assert_eq!(
        sim.log.last().unwrap(),
        "0 SYNC discovered=0xf connected=0x0 sensable=0xf bridged=0x0"
    );
    lib.get_remote_device_info(&mut sim, 0);
    let out = caps(&mut lib, &mut sim);
    assert_eq!((out[0], out[1]), (0xdf, 0x15));
    assert_eq!(
        sim.log.last().unwrap(),
        "0 SYNC discovered=0xf connected=0xf sensable=0xf bridged=0xf"
    );
    let m = lib.devices[0].masks;
    assert_eq!((m.connected, m.bridged), (all, 0xf));
    assert_eq!(lib.kernel_nvlink(0, state).bridged, 0xf);
    // another size: nothing sent
    let n = sim.log.len();
    assert_eq!(
        lib.get_nvlink_caps(&mut sim, 0, state, &mut [0u8; 40]),
        None
    );
    assert_eq!(sim.log.len(), n);

    let mut one = library(1, 4);
    let mut sim = Sim::new(1, 4);
    one.get_remote_device_info(&mut sim, 0);
    let out = caps(&mut one, &mut sim);
    assert_eq!(out[0], 0x9f);
    assert_eq!(one.devices[0].masks.bridged, 0);
}
