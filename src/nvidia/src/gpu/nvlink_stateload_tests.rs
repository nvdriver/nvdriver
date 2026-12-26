extern crate std;
use super::super::nvlink_core as core_lib;
use super::super::nvlink_core::sim::{OneSim, Sim};
use super::super::nvlink_gsp_ctrl::version;
use super::*;
use std::{boxed::Box, format, string::String, vec, vec::Vec};

const LAYOUTS: [Layout; 2] = [Layout::R580, Layout::R620];
const PCI_ID: u32 = 0x2204_10de;
const GPU_ID: u32 = 0x0001_4100;

struct ResetProfile;
impl Drop for ResetProfile {
    fn drop(&mut self) {
        crate::profile::set_thread_override(None);
    }
}

fn table_size(abi: crate::rmapi::abi::Abi, cmd: u32) -> Option<usize> {
    crate::rmapi::server::control_info_in(abi, cmd).map(|m| m.param_size as usize)
}

/// The sizes are those of the export tables: 580.178.04's `control_table.rs` and 620.85.02's profile
/// (`NV0000_CTRL_CMD_SYSTEM_SYNC_EXTERNAL_FABRIC_MGMT` is in both, 1 byte).
#[test]
fn sizes_match_the_export_tables() {
    let expect = [
        (CMD_SYNC_LINK_MASKS_AND_VBIOS_INFO, 176, 224),
        (CMD_PROCESS_INIT_DISABLED_LINKS, 32, 32),
        (CMD_PROGRAM_LINK_SPEED, 12, 12),
        (CMD_ENABLE_LINKS, 0, 0),
        (CMD_GET_SET_NVSWITCH_FABRIC_ADDR, 16, 16),
        (CMD_SYNC_EXTERNAL_FABRIC_MGMT, 1, 1),
        (CMD_PROGRAM_BUFFERREADY, 16, 16),
        (gsp::CMD_GET_NVLINK_DEVICE_INFO, 1056, 2136),
        (gsp::CMD_ARE_LINKS_TRAINED, 72, 160),
    ];
    assert_eq!(expect.len(), COMMANDS.len());
    for (cmd, a, b) in expect {
        assert!(is_stateload_command(cmd));
        assert_eq!(param_bytes(Layout::R580, cmd), a, "{cmd:#x}");
        assert_eq!(param_bytes(Layout::R620, cmd), b, "{cmd:#x}");
        assert_eq!(
            table_size(crate::rmapi::abi::Abi::R580, cmd),
            Some(a),
            "{cmd:#x}"
        );
    }
    let _reset = ResetProfile;
    crate::profile::set_thread_override(Some(Some(&crate::profile::v620_85_02::PROFILE)));
    for (cmd, _, b) in expect {
        assert_eq!(
            table_size(crate::rmapi::abi::Abi::Gmc, cmd),
            Some(b),
            "{cmd:#x}"
        );
    }
    assert!(!is_stateload_command(core_lib::CMD_CORE_CALLBACK));
    assert!(targets_client(CMD_SYNC_EXTERNAL_FABRIC_MGMT));
    assert!(!targets_client(CMD_ENABLE_LINKS));
}

/// 580 without GMCAPI, 620.x with it; 615.71.09 has a 24-byte `PROCESS_INIT_DISABLED_LINKS` and a 176-byte SYNC with
/// the other sizes of 620, so it has no layout and StateLoad sends nothing.
#[test]
fn layout_follows_the_booted_firmware() {
    assert_eq!(for_firmware(false), Some(Layout::R580));
    let _reset = ResetProfile;
    for profile in crate::profile::PROFILES {
        crate::profile::set_thread_override(Some(Some(profile)));
        let want = if profile.version.starts_with("615.") {
            None
        } else {
            Some(Layout::R620)
        };
        assert_eq!(for_firmware(true), want, "profile {}", profile.version);
        assert_eq!(for_firmware(false), Some(Layout::R580));
    }
}

/// A SYNC request at the offsets of a C `offsetof` probe of each tree's header (`ctrl2080nvlink.h` A :2286-2303, B
/// :2351-2368), written independently of the encoder.
#[test]
fn sync_request_has_stocks_layout() {
    let m = SyncIn {
        discovered: LinkMask([0x0000_0001_0000_000f, 0x5]),
        connected: LinkMask([0x0000_0002_0000_0003, 0x6]),
        bridge_sensable: LinkMask([0x0000_0004_0000_0007, 0x7]),
        bridged: 0x9,
    };
    // A: one word per mask, `lenMasks` 1, the scalars cut to their type
    let mut a = vec![0xa5u8; 176];
    assert_eq!(encode_sync(Layout::R580, &m, &mut a), Some(176));
    let mut want = vec![0u8; 176];
    let put64 = |b: &mut Vec<u8>, o: usize, v: u64| b[o..o + 8].copy_from_slice(&v.to_le_bytes());
    let put32 = |b: &mut Vec<u8>, o: usize, v: u32| b[o..o + 4].copy_from_slice(&v.to_le_bytes());
    put64(&mut want, 0, 0x0000_0001_0000_000f); // discoveredLinks
    put32(&mut want, 8, 1);
    put64(&mut want, 16, 0x0000_0001_0000_000f); // discoveredLinkMasks
    put32(&mut want, 24, 3); // connectedLinksMask (NvU32)
    put32(&mut want, 32, 1);
    put64(&mut want, 40, 0x0000_0002_0000_0003); // connectedLinks
    put64(&mut want, 48, 0x0000_0004_0000_0007); // bridgeSensableLinks
    put32(&mut want, 56, 1);
    put64(&mut want, 64, 0x0000_0004_0000_0007);
    put32(&mut want, 72, 9); // bridgedLinks
    put32(&mut want, 80, 1);
    put64(&mut want, 88, 9); // bridgedLinkMasks
    assert_eq!(a, want);
    assert_eq!(
        sync_request(Layout::R580, &a),
        Some(SyncIn {
            discovered: LinkMask([0x0000_0001_0000_000f, 0]),
            connected: LinkMask([0x0000_0002_0000_0003, 0]),
            bridge_sensable: LinkMask([0x0000_0004_0000_0007, 0]),
            bridged: 9,
        })
    );

    // B: the bit vectors whole (`lenMasks` 2), `bridgedLinkMasks` with `lenMasks` 1
    let mut b = vec![0xa5u8; 224];
    assert_eq!(encode_sync(Layout::R620, &m, &mut b), Some(224));
    let mut want = vec![0u8; 224];
    put64(&mut want, 0, 0x0000_0001_0000_000f);
    put32(&mut want, 8, 2);
    put64(&mut want, 16, 0x0000_0001_0000_000f);
    put64(&mut want, 24, 5);
    put32(&mut want, 32, 3);
    put32(&mut want, 40, 2);
    put64(&mut want, 48, 0x0000_0002_0000_0003);
    put64(&mut want, 56, 6);
    put64(&mut want, 64, 0x0000_0004_0000_0007);
    put32(&mut want, 72, 2);
    put64(&mut want, 80, 0x0000_0004_0000_0007);
    put64(&mut want, 88, 7);
    put32(&mut want, 96, 9);
    put32(&mut want, 104, 1);
    put64(&mut want, 112, 9);
    assert_eq!(b, want);
    assert_eq!(sync_request(Layout::R620, &b), Some(m));

    assert_eq!(encode_sync(Layout::R580, &m, &mut [0u8; 175]), None);
    assert_eq!(encode_sync(Layout::R620, &m, &mut [0u8; 223]), None);
}

/// A SYNC answer read as stock reads it: every word whatever `lenMasks` says; A ORs the scalars in, B ignores its
/// `NvU32 initializedLinkMasks` (KN A :1589-1604, B :1726-1744).
#[test]
fn sync_answer_is_read_as_stock_reads_it() {
    let put64 = |b: &mut Vec<u8>, o: usize, v: u64| b[o..o + 8].copy_from_slice(&v.to_le_bytes());
    let put32 = |b: &mut Vec<u8>, o: usize, v: u32| b[o..o + 4].copy_from_slice(&v.to_le_bytes());

    let mut a = vec![0u8; 176];
    put32(&mut a, 96, 0x1); // initDisabledLinksMask
    put64(&mut a, 112, 0x1_0000_0002); // initDisabledLinks (lenMasks 0: still read)
    put64(&mut a, 120, 0x10); // vbiosDisabledLinkMask
    put64(&mut a, 136, 0x20); // vbiosDisabledLinks
    put32(&mut a, 144, 0x4); // initializedLinks (NvU32)
    put64(&mut a, 160, 0x8); // initializedLinkMasks
    a[168] = 1; // bEnableTrainingAtLoad
    a[169] = 0;
    assert_eq!(
        decode_sync(Layout::R580, &a),
        Some(SyncOut {
            vbios_disabled: LinkMask([0x30, 0]),
            initialized: LinkMask([0xc, 0]),
            init_disabled: 0x3,
            training_at_load: true,
            safe_mode_at_load: false,
        })
    );

    let mut b = vec![0u8; 224];
    put32(&mut b, 128, 0x1);
    put64(&mut b, 144, 0x2);
    put64(&mut b, 152, 0x4); // links 64+ of initDisabledLinks: cut by the NvU32
    put64(&mut b, 160, 0x10);
    put64(&mut b, 176, 0x20);
    put64(&mut b, 184, 0x40);
    put64(&mut b, 200, 0x8);
    put64(&mut b, 208, 0x80);
    put32(&mut b, 216, 0x4); // initializedLinkMasks (NvU32): not read
    b[221] = 1; // bEnableSafeModeAtLoad
    assert_eq!(
        decode_sync(Layout::R620, &b),
        Some(SyncOut {
            vbios_disabled: LinkMask([0x30, 0x40]),
            initialized: LinkMask([0x8, 0x80]),
            init_disabled: 0x3,
            training_at_load: false,
            safe_mode_at_load: true,
        })
    );
    let mut r = vec![0u8; 224];
    encode_sync_reply(
        Layout::R620,
        &decode_sync(Layout::R620, &b).unwrap(),
        &mut r,
    )
    .unwrap();
    assert_eq!(decode_sync(Layout::R620, &r), decode_sync(Layout::R620, &b));
}

/// The fixed requests (`kernel_nvlink.c` A :2131-2143, `kernel_nvlink_gv100.c` A :432-441, KS A :1330-1334, KN A
/// :1390-1394).
#[test]
fn fixed_requests() {
    let mut b = [0xa5u8; 40];
    assert_eq!(encode_init_disabled(&mut b), Some(32));
    assert_eq!(b[..32], [0; 32]);
    assert_eq!(encode_link_speed(&mut b), Some(12));
    assert_eq!(b[..12], [0; 12]);
    assert_eq!(encode_bufferready(&mut b), Some(16));
    assert_eq!(b[..16], [0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    assert_eq!(encode_fabric_addr_get(&mut b), Some(16));
    assert_eq!(
        b[..16],
        [1, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff]
    );
    assert_eq!(decode_fabric_addr(&b), Some(INVALID_FABRIC_ADDR));
    let mut s = [0u8; 12];
    s[8] = 0x10;
    assert_eq!(decode_link_speed(&s), Some(0x10));
    let mut d = [0u8; 32];
    d[8] = 2; // lenMasks
    d[16] = 0x5;
    d[24] = 0x1; // the second word: B only
    assert_eq!(decode_init_disabled(Layout::R580, &d), Some(0x5));
    assert_eq!(decode_init_disabled(Layout::R620, &d), Some(0x5));
    assert_eq!(encode_init_disabled(&mut [0u8; 31]), None);
}

#[derive(Default)]
struct Notes(Vec<(&'static [u8], [u64; 4])>);

impl ProbeLog for Notes {
    fn note(&mut self, what: &'static [u8], a: u64, b: u64, c: u64, d: u64) {
        assert_eq!(what.last(), Some(&0), "NUL-terminated");
        assert!(what.starts_with(b"nvlink stateload: "));
        self.0.push((what, [a, b, c, d]));
    }
}

impl Notes {
    fn find(&self, prefix: &[u8]) -> Vec<[u64; 4]> {
        self.0
            .iter()
            .filter(|(w, _)| w.starts_with(prefix))
            .map(|(_, v)| *v)
            .collect()
    }
}

/// What discovery (`knvlinkIsPresent`) kept for a GA102.
fn discovered_state(layout: Layout) -> KernelNvlinkLite {
    let dev = gsp::DeviceInfo {
        ioctrl_mask: 1,
        discovered: LinkMask([0xf, 0]),
        ip_ver_nvlink: version::V3_1,
        max_supported_links: 12,
        ..gsp::DeviceInfo::default()
    };
    KernelNvlinkLite::after_discovery(layout, &dev, PCI_ID)
}

struct Run {
    r: Report,
    state: KernelNvlinkLite,
    lib: Box<CoreLib>,
    one: OneSim,
    notes: Notes,
}

fn run_on(sim: Sim, error_from: usize) -> Run {
    let layout = sim.layout;
    let mut one = OneSim::new(sim);
    one.error_from = error_from;
    let mut state = discovered_state(layout);
    let mut lib = Box::<CoreLib>::default();
    let mut notes = Notes::default();
    let mut scratch = vec![0u8; scratch_bytes(layout)];
    let r = run(
        layout,
        &mut state,
        &mut lib,
        GPU_ID,
        &mut one,
        &mut scratch,
        &mut notes,
    );
    assert!(one.sim.violations.is_empty(), "{:?}", one.sim.violations);
    Run {
        r,
        state,
        lib,
        one,
        notes,
    }
}

fn sim(layout: Layout, gpus: usize) -> Sim {
    let mut s = Sim::new(gpus, 4);
    s.layout = layout;
    s.enable_required = true;
    s
}

fn lines(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| String::from(*s)).collect()
}

/// StateLoad of a GA102 without a bridge, as stock's CPU-RM runs it on GSP-RM: every control in stock's order with
/// stock's parameters (the table in the module comment), the same in both layouts.
#[test]
fn golden_sequence_without_a_bridge() {
    for l in LAYOUTS {
        let mut s = sim(l, 1);
        s.link_speed = 0x10;
        let run = run_on(s, usize::MAX);
        assert_eq!(
            run.one.sim.log,
            lines(&[
                // 0. StatePreInit (KS A :319)
                "0 DEVICE_INFO",
                // 1. SYNC: discovered only (KS A :374)
                "0 SYNC discovered=0xf connected=0x0 sensable=0x0 bridged=0x0",
                // 4. KS A :436
                "0 PROCESS_INIT_DISABLED_LINKS",
                // 6. connected = discovered (KS A :447, :453)
                "0 SYNC discovered=0xf connected=0xf sensable=0x0 bridged=0x0",
                // 7. KS A :467
                "0 PROGRAM_LINK_SPEED",
                // 11. the bridge filter: no link registered yet (kernel_nvlink_tu102.c A :67-77)
                "0 SYNC discovered=0xf connected=0x0 sensable=0xf bridged=0x0",
                // 13. KS A :546
                "0 ENABLE_LINKS",
                // 14. KN A :1363-1374
                "0 ARE_LINKS_TRAINED 0xf active_only=false",
                // 15. system.c A :831-836
                "0 SYNC_EXTERNAL_FABRIC_MGMT 0",
                // 16. KS A :1330-1338
                "0 BUFFERREADY flags=0 bSysmem=1 peerLinkMask=0x0",
            ]),
            "{l:?}"
        );
        let r = run.r;
        assert!(r.completed);
        assert_eq!((r.status, r.failed_cmd, r.transport_error), (0, 0, None));
        assert_eq!((r.sent, r.failed), (10, 0));
        assert_eq!(r.link_speed, 0x10);
        assert_eq!((r.trained_answered, r.trained), (true, LinkMask::default()));
        assert_eq!((r.nvswitch_proxy, r.external_fabric_mgmt), (false, false));
        assert_eq!(r.fabric_base_addr, INVALID_FABRIC_ADDR);
        // the state stock keeps after StateLoad, which `status` presets after discovery
        let mut want = discovered_state(l);
        want.ip_ver_dlpl[..4].copy_from_slice(&[version::V3_1; 4]);
        assert_eq!(run.state, want);
        // registered: the device at step 3, its enabled links at step 12
        let d = run.lib.device(0);
        assert_eq!(
            (
                run.lib.count,
                d.count,
                d.enabled_links,
                d.disconnected_links
            ),
            (1, 4, 0xf, 0xf)
        );
        assert_eq!(
            (d.version, d.bus, d.pci_device_id, d.initialized_links),
            (version::V3_1, 0x41, PCI_ID, 0)
        );
        let notes = run.notes.find(b"nvlink stateload: done");
        assert_eq!(notes, [[1, 10, 0, 0]]);
        assert_eq!(
            run.notes.find(b"nvlink stateload: link speed"),
            [[0x10, 0, 0, 0]]
        );
        assert_eq!(run.notes.find(b"nvlink stateload: SYNC").len(), 3);
    }
}

/// The SYNC answer filters the links (KS A :76-104, :444) and its other values are kept and logged.
#[test]
fn sync_and_init_disabled_answers_filter_the_links() {
    for l in LAYOUTS {
        let mut s = sim(l, 1);
        s.sync_answer = SyncOut {
            vbios_disabled: LinkMask([0x8, 0]),
            initialized: LinkMask([0x1, 0]),
            init_disabled: 0,
            training_at_load: true,
            safe_mode_at_load: false,
        };
        s.init_disabled_answer = 0x4;
        let run = run_on(s, usize::MAX);
        let log: Vec<&str> = run.one.sim.log.iter().map(|s| s.as_str()).collect();
        assert_eq!(
            log[3],
            "0 SYNC discovered=0x3 connected=0x3 sensable=0x0 bridged=0x0"
        );
        assert_eq!(
            log[5],
            "0 SYNC discovered=0x3 connected=0x0 sensable=0x3 bridged=0x0"
        );
        assert_eq!(log[7], "0 ARE_LINKS_TRAINED 0x3 active_only=false");
        assert!(run.r.completed);
        assert_eq!(run.r.init_disabled, 0x4);
        assert!(run.r.sync.training_at_load);
        assert_eq!(
            (
                run.state.discovered,
                run.state.enabled,
                run.state.bridge_sensable
            ),
            (LinkMask([0x3, 0]), LinkMask([0x3, 0]), LinkMask([0x3, 0]))
        );
        let d = run.lib.device(0);
        assert_eq!(
            (d.count, d.enabled_links, d.initialized_links),
            (2, 0x3, 0x1)
        );
        assert_eq!(
            run.notes.find(b"nvlink stateload: SYNC")[0],
            [0x8, 0x1, 0, 1]
        );
    }
}

/// The device keeps the last SYNC's `initializedLinks` (the bridge-filter SYNC, KS A :515), not the second one's.
#[test]
fn the_device_keeps_the_last_syncs_initialized_links() {
    for l in LAYOUTS {
        let mut s = sim(l, 1);
        let last = SyncOut {
            initialized: LinkMask([0x5, 0]),
            ..SyncOut::default()
        };
        s.sync_answer_from = Some((2, last));
        let run = run_on(s, usize::MAX);
        assert!(run.r.completed);
        assert_eq!(run.one.sim.syncs, 3);
        assert_eq!(run.r.sync.initialized, LinkMask([0x5, 0]));
        assert_eq!(run.lib.device(0).initialized_links, 0x5);
    }
}

/// Links all active: stock asks for the NVSwitch fabric address, and a valid one makes the GPU an NVSwitch proxy and
/// turns external fabric management on before `0x13c` (KN A :1381-1409, KS A :568-583).
#[test]
fn all_links_active_ask_for_the_fabric_address() {
    for (addr, proxy) in [(INVALID_FABRIC_ADDR, false), (0x2000_0000_0000, true)] {
        for l in LAYOUTS {
            let mut s = sim(l, 2);
            for i in 0..4 {
                s.wire(0, i, 1, i);
                for links in s.gpus.iter_mut() {
                    links[i].dl = core_lib::dl::HS;
                    links[i].pm = true;
                }
            }
            s.fabric_addr = addr;
            let run = run_on(s, usize::MAX);
            let log = &run.one.sim.log;
            assert_eq!(log.len(), 11);
            assert_eq!(
                log[8],
                format!("0 FABRIC_ADDR bGet=1 addr={INVALID_FABRIC_ADDR:#x}")
            );
            assert_eq!(
                log[9],
                format!("0 SYNC_EXTERNAL_FABRIC_MGMT {}", u8::from(proxy))
            );
            assert_eq!(run.r.trained, LinkMask([0xf, 0]));
            assert_eq!(
                (run.r.nvswitch_proxy, run.r.fabric_base_addr),
                (proxy, addr)
            );
            assert!(run.r.completed);
        }
    }
}

/// No link left after the filters: StateLoad ends after `PROGRAM_LINK_SPEED` with `NV_OK` (KS A :478-483) and the
/// device stays registered without links.
#[test]
fn no_link_left_ends_after_the_link_speed() {
    for l in LAYOUTS {
        let mut s = sim(l, 1);
        s.init_disabled_answer = 0xf;
        let run = run_on(s, usize::MAX);
        assert_eq!(run.one.sim.log.len(), 5);
        assert_eq!(run.one.sim.log[4], "0 PROGRAM_LINK_SPEED");
        assert!(run.r.completed);
        assert!(run.state.present);
        assert!(run.state.discovered.is_empty() && run.state.enabled.is_empty());
        assert_eq!((run.lib.count, run.lib.device(0).count), (1, 0));
    }
}

/// Stock's status handling: failures that end StateLoad leave NVLink absent; the bridge filter's SYNC, the
/// links-trained query and the fabric address are not checked (module comment).
#[test]
fn failures_follow_stock() {
    // (control index, sent, completed)
    let cases = [
        (0, 1, false),  // StatePreInit device info
        (1, 2, false),  // SYNC 1
        (2, 3, false),  // PROCESS_INIT_DISABLED_LINKS
        (3, 4, false),  // SYNC 2
        (4, 5, false),  // PROGRAM_LINK_SPEED
        (5, 10, true),  // SYNC 3: not checked
        (6, 7, false),  // ENABLE_LINKS
        (7, 10, true),  // ARE_LINKS_TRAINED: not checked
        (8, 9, false),  // 0x13c
        (9, 10, false), // PROGRAM_BUFFERREADY
    ];
    for l in LAYOUTS {
        for (at, sent, completed) in cases {
            let mut s = sim(l, 1);
            s.fail_at = Some((at, 0x1f));
            let run = run_on(s, usize::MAX);
            assert_eq!(run.r.completed, completed, "{l:?} {at}");
            assert_eq!(
                (run.r.sent, run.r.failed, run.r.transport_error),
                (sent, 1, None),
                "{l:?} {at}"
            );
            assert_eq!(
                run.notes.find(b"nvlink stateload: control failed")[0][1],
                0x1f
            );
            if completed {
                assert_eq!(run.r.status, 0);
                assert!(run.state.present);
            } else {
                assert_eq!(run.r.status, 0x1f, "{l:?} {at}");
                assert_eq!(run.state, KernelNvlinkLite::ABSENT, "{l:?} {at}");
            }
        }
    }
}

/// The first transport error is the last control: nothing is sent after it and NVLink is left absent.
#[test]
fn a_transport_error_stops_stateload() {
    for l in LAYOUTS {
        for n in 0..10 {
            let run = run_on(sim(l, 1), n);
            assert_eq!(run.one.calls, n + 1, "{l:?} {n}");
            assert_eq!(run.one.sim.log.len(), n, "{l:?} {n}");
            assert_eq!(run.r.transport_error, Some(-110));
            assert_eq!(run.r.sent, n as u32 + 1);
            assert!(!run.r.completed);
            assert_eq!(run.state, KernelNvlinkLite::ABSENT);
            assert_eq!(
                run.notes.find(b"nvlink stateload: transport error").len(),
                1
            );
        }
    }
}

/// Without room for the largest block nothing is sent.
#[test]
fn nothing_is_sent_without_room() {
    for l in LAYOUTS {
        let mut one = OneSim::new(sim(l, 1));
        let mut state = discovered_state(l);
        let mut lib = Box::<CoreLib>::default();
        let mut scratch = vec![0u8; scratch_bytes(l) - 1];
        let r = run(
            l,
            &mut state,
            &mut lib,
            GPU_ID,
            &mut one,
            &mut scratch,
            &mut Notes::default(),
        );
        assert_eq!((one.calls, r.completed), (0, false));
        assert!(!state.present);
    }
}

/// `ga10x_nvlink=train`: StateLoad, then the core library's discovery on the library StateLoad registered the GPU
/// in; the simulated GSP-RM refuses a link step before `ENABLE_LINKS`. A GA102 without a bridge stops at receiver
/// detect (`nvlink_core_tests.rs` `one_gpu_registration_and_discovery`).
#[test]
fn stateload_then_core_discovery() {
    for l in LAYOUTS {
        let mut run = run_on(sim(l, 1), usize::MAX);
        assert!(run.r.completed);
        let mut slept = 0;
        let mut t = core_lib::OneGpu::new(&mut run.one, |ms| slept += ms);
        assert_eq!(
            run.lib.get_remote_device_info(&mut t, 0),
            core_lib::Discovery::default()
        );
        // the 44 (0x2c) a GA102 with no bridge sent under `ga10x_nvlink=train`
        assert_eq!((t.sent(), t.failed(), t.transport_error()), (44, 4, None));
        let _ = t;
        assert!(
            run.one.sim.violations.is_empty(),
            "{:?}",
            run.one.sim.violations
        );
        assert_eq!(slept, 1);
    }
}

/// Without StateLoad, the simulated GSP-RM refuses the first link step (what `enable_required` checks).
#[test]
fn core_discovery_without_enable_links_is_refused() {
    let mut lib = Box::<CoreLib>::default();
    let state = discovered_state(Layout::R580);
    core_lib::register_gpu(
        &mut lib,
        &state,
        &DeviceId::from_gpu_id(GPU_ID, version::V3_1, PCI_ID),
    )
    .unwrap();
    let mut one = OneSim::new(sim(Layout::R580, 1));
    let mut t = core_lib::OneGpu::new(&mut one, |_| {});
    lib.get_remote_device_info(&mut t, 0);
    let _ = t;
    assert!(!one.sim.violations.is_empty());
}
