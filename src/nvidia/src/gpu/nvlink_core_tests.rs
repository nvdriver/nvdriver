extern crate std;
use super::super::nvlink_gsp as gsp;
use super::sim::Sim;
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
        version: version::V3_1,
        domain: 0,
        bus,
        device: 0,
        pci_device_id: 0x2204_10de,
        uuid: [instance as u8 + 1; 16],
    }
}

/// Registers `gpus` GA102s with links `0..links` each, as StateLoad does.
fn library(gpus: usize, links: u8) -> Box<CoreLib> {
    let mut lib = Box::<CoreLib>::default();
    for g in 0..gpus {
        let d = lib.add_device(&gpu(g as u32, 0x10 + g as u8)).unwrap();
        for l in 0..links {
            lib.add_link(d, l, version::V3_1).unwrap();
        }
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
    assert_eq!(changed, [1, 1, 0, 0]);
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
    ]);
    assert_eq!(sim.log, want_discovery);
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
    assert_eq!(lib.get_remote_device_info(&mut sim, 1), [0; MAX_DEVICES]);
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
    assert_eq!(changed, [0; MAX_DEVICES]);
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
    assert_eq!(changed, [0; MAX_DEVICES]);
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
struct OneSim {
    sim: Sim,
    error_from: usize,
    calls: usize,
}

impl gsp::ProbeTransport for OneSim {
    fn control(&mut self, cmd: u32, params: &mut [u8]) -> Result<(u32, bool), i32> {
        self.calls += 1;
        if self.calls > self.error_from {
            return Err(-110);
        }
        Ok((self.sim.control(0, cmd, params), true))
    }
}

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
    assert_eq!(lib.get_remote_device_info(&mut t, 0), [0; MAX_DEVICES]);
    // 4 + 4 * 3 + 4 * 2 + 4 * 4 + 4: see a_single_gpu_without_a_bridge_stops_at_receiver_detect; a GA102 with no
    // bridge sent the same 44 (0x2c), 4 failed, under `ga10x_nvlink=train`
    assert_eq!((t.sent, t.failed, t.transport_error), (44, 4, None));
    // a request for another device is not sent
    assert_eq!(
        t.control(1, CMD_CORE_CALLBACK, &mut [0; CORE_CALLBACK_BYTES]),
        NV_ERR_GENERIC
    );
    assert_eq!(t.sent, 44);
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
    assert_eq!((t.sent, t.transport_error), (7, Some(-110)));
    let _ = t;
    assert_eq!((one.calls, slept), (7, 0));
}
