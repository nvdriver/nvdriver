//! Golden values by hand from stock's source (A = open-gpu-kernel-modules 580.178.04, B = 620.85.02; paths under
//! `src/nvidia/src/kernel/gpu/`: "gp100.c" = `bus/arch/pascal/kern_bus_gp100.c`, "ga100.c" =
//! `bus/arch/ampere/kern_bus_ga100.c`, "gm200.c" = `bus/arch/maxwell/kern_bus_gm200.c`, "kn_gp100.c" =
//! `nvlink/arch/pascal/kernel_nvlink_gp100.c`, "kn_ga100.c" = `nvlink/arch/ampere/kernel_nvlink_ga100.c`). The pair is
//! the simulated NV4 bridge of `nvlink_core_tests::nv4_crossed_pair_activation_golden` (GPU 0 link i to GPU 1 link
//! 3 - i), discovered and trained by the core library before each sequence.

extern crate std;
use std::{boxed::Box, format, string::String, vec, vec::Vec};

use super::super::nvlink_core::sim::{library, Sim, SimPorts};
use super::super::nvlink_core::{Routed, CMD_UPDATE_CURRENT_CONFIG, MAX_DEVICES};
use super::super::nvlink_stateload::CMD_SYNC_LINK_MASKS_AND_VBIOS_INFO as CMD_SYNC;
use super::*;

const IN_USE: u32 = status::IN_USE.0;
const GENERIC: u32 = status::GENERIC.0;

struct ResetProfile;
impl Drop for ResetProfile {
    fn drop(&mut self) {
        crate::profile::set_thread_override(None);
    }
}

/// The four controls are the sizes of 580.178.04's export table (`rmapi/control_table.rs` :745, :790, :792, :807)
/// and of 620.85.02's (`profile/v620_85_02/tables.rs` :647, :680, :681, :693); `PRE_SETUP` is the only one that
/// changed (24 to 40 B, `ctrl2080internal.h` A :4671 / B :4741).
#[test]
fn peer_controls_have_stocks_sizes() {
    let size = |abi, cmd| {
        crate::rmapi::server::control_info_in(abi, cmd)
            .unwrap()
            .param_size as usize
    };
    let want580 = [8, 24, 4, 12];
    for (cmd, want) in COMMANDS.into_iter().zip(want580) {
        assert_eq!(size(crate::rmapi::abi::Abi::R580, cmd), want, "{cmd:#x}");
        assert_eq!(param_bytes(Layout::R580, cmd), want, "{cmd:#x}");
    }
    assert_eq!(for_firmware(false), Some(Layout::R580));
    {
        let _reset = ResetProfile;
        crate::profile::set_thread_override(Some(Some(&crate::profile::v620_85_02::PROFILE)));
        for (cmd, want) in COMMANDS.into_iter().zip([8, 40, 4, 12]) {
            assert_eq!(size(crate::rmapi::abi::Abi::Gmc, cmd), want, "{cmd:#x}");
            assert_eq!(param_bytes(Layout::R620, cmd), want, "{cmd:#x}");
        }
        assert_eq!(for_firmware(true), Some(Layout::R620));
    }
    assert_eq!(MAX_PARAM_BYTES, 40);
    assert_eq!(param_bytes(Layout::R580, CMD_UPDATE_CURRENT_CONFIG), 0);
    assert_eq!(
        COMMANDS,
        [0x2080_0a21, 0x2080_0a4e, 0x2080_0a50, 0x2080_0a5f]
    );
}

/// The blocks' bytes, from the declarations (A `ctrl2080internal.h` :4265-4268, :4671-4676, :4689-4691,
/// :4743-4747; B :4741-4746 with `NV2080_CTRL_NVLINK_LINK_MASK`, `ctrl2080nvlink_common.h` B :40-43: `NvU8
/// lenMasks`, then `NvU64 masks[2]` 8-aligned). Everything stock does not set is zero (`portMemSet`).
#[test]
fn peer_control_blocks_have_stocks_layout() {
    let mut b = [0xa5u8; ENABLE_NVLINK_PEER_BYTES];
    encode_enable_nvlink_peer(0x4, true, &mut b);
    assert_eq!(b, [4, 0, 0, 0, 1, 0, 0, 0]);
    assert_eq!(decode_enable_nvlink_peer(&b), Some((4, true)));
    encode_enable_nvlink_peer(0x80, false, &mut b);
    assert_eq!(b, [0x80, 0, 0, 0, 0, 0, 0, 0]);
    assert_eq!(decode_enable_nvlink_peer(&b[..7]), None);

    let mut b = [0xa5u8; 48];
    assert_eq!(
        encode_pre_setup(Layout::R580, 3, 0xf0f, true, false, &mut b),
        Some(24)
    );
    let mut want = [0u8; 24];
    want[0] = 3; // peerId
    want[8] = 0x0f; // peerLinkMask (NvU64, 8-aligned)
    want[9] = 0x0f;
    want[16] = 1; // bEgmPeer
    assert_eq!(b[..24], want);
    assert_eq!(b[24], 0xa5);
    assert_eq!(
        decode_pre_setup(Layout::R580, &b),
        Some(PreSetup {
            peer_id: 3,
            link_mask: LinkMask([0xf0f, 0]),
            egm: true,
            nvswitch: false,
        })
    );

    let mut b = [0xa5u8; 48];
    assert_eq!(
        encode_pre_setup(Layout::R620, 3, 0xf0f, false, true, &mut b),
        Some(40)
    );
    let mut want = [0u8; 40];
    want[0] = 3; // peerId
    want[8] = 2; // peerLinkMask.lenMasks (convertBitVectorToLinkMasks, B bitvector_nvlink.c :122)
    want[16] = 0x0f; // peerLinkMask.masks[0]
    want[17] = 0x0f; // masks[1] (+24) stays 0
    want[33] = 1; // bNvswitchConn
    assert_eq!(b[..40], want);
    assert_eq!(b[40], 0xa5);
    let d = decode_pre_setup(Layout::R620, &b).unwrap();
    assert_eq!(
        (d.peer_id, d.link_mask, d.egm, d.nvswitch),
        (3, LinkMask([0xf0f, 0]), false, true)
    );
    assert_eq!(
        encode_pre_setup(Layout::R620, 0, 1, false, false, &mut b[..39]),
        None
    );
    assert_eq!(decode_pre_setup(Layout::R580, &b[..23]), None);

    let mut b = [0xa5u8; POST_SETUP_NVLINK_PEER_BYTES];
    encode_post_setup(0x2, &mut b);
    assert_eq!(b, [2, 0, 0, 0]);
    assert_eq!(decode_post_setup(&b), Some(2));

    let mut b = [0xa5u8; REMOVE_NVLINK_MAPPING_BYTES];
    encode_remove_mapping(MAPPING_TYPE_PEER, 0x1, false, &mut b);
    assert_eq!(b, [2, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0]);
    assert_eq!(decode_remove_mapping(&b), Some((2, 1, false)));
    encode_remove_mapping(MAPPING_TYPE_SYSMEM | MAPPING_TYPE_PEER, 0xff, true, &mut b);
    assert_eq!(decode_remove_mapping(&b), Some((3, 0xff, true)));
}

/// The sim as GSP-RM for the peer sequences: this module's controls are checked against the layout's size and
/// logged here; the rest go to [`Sim`]. `fail` refuses the next `(device, control)` once with a status.
struct Gsp<'a> {
    sim: &'a mut Sim,
    fail: Option<(usize, u32, u32)>,
}

impl CoreTransport for Gsp<'_> {
    fn control(&mut self, dev: usize, cmd: u32, p: &mut [u8]) -> u32 {
        if let Some((d, c, st)) = self.fail {
            if (d, c) == (dev, cmd) {
                self.fail = None;
                self.sim.log.push(format!("{dev} (refused) {cmd:#x}"));
                return st;
            }
        }
        if !COMMANDS.contains(&cmd) {
            return self.sim.control(dev, cmd, p);
        }
        let layout = self.sim.layout;
        if p.len() != param_bytes(layout, cmd) {
            self.sim
                .violations
                .push(format!("{dev}: {cmd:#x} has {} B", p.len()));
            return GENERIC;
        }
        let line = match cmd {
            CMD_ENABLE_NVLINK_PEER => {
                let (m, e) = decode_enable_nvlink_peer(p).unwrap();
                format!(
                    "{dev} ENABLE_NVLINK_PEER mask={m:#x} enable={}",
                    u8::from(e)
                )
            }
            CMD_PRE_SETUP_NVLINK_PEER => {
                let s = decode_pre_setup(layout, p).unwrap();
                if layout == Layout::R620 && p[8] != 2 {
                    self.sim
                        .violations
                        .push(format!("{dev}: lenMasks {}", p[8]));
                }
                format!(
                    "{dev} PRE_SETUP_NVLINK_PEER peer={} links={:#x} egm={} nvswitch={}",
                    s.peer_id,
                    s.link_mask.0[0],
                    u8::from(s.egm),
                    u8::from(s.nvswitch)
                )
            }
            CMD_POST_SETUP_NVLINK_PEER => {
                format!(
                    "{dev} POST_SETUP_NVLINK_PEER mask={:#x}",
                    decode_post_setup(p).unwrap()
                )
            }
            _ => {
                let (types, m, l2) = decode_remove_mapping(p).unwrap();
                format!(
                    "{dev} REMOVE_NVLINK_MAPPING types={types:#x} mask={m:#x} l2={}",
                    u8::from(l2)
                )
            }
        };
        self.sim.log.push(line);
        0
    }

    fn sleep_ms(&mut self, ms: u32) {
        self.sim.sleep_ms(ms);
    }
}

/// Two GA102s with an NV4 bridge, discovered, paired and trained by the core library (a P2P caps query), the log
/// cleared: the state an NV50_P2P construct finds.
fn paired(layout: Layout) -> (Box<CoreLib>, Sim) {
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
    assert_eq!(
        (lib.links_to_peer(0, 1), lib.links_to_peer(1, 0)),
        (0xf, 0xf)
    );
    sim.log.clear();
    (lib, sim)
}

/// `knvlinkUpdateCurrentConfig` on GPU `g` of the NV4 pair (KN A :635-723): the bridge filter's SYNC, the update,
/// the CE remap (the same lines as `nv4_crossed_pair_activation_golden`).
fn config(g: usize) -> Vec<String> {
    vec![
        format!("{g} SYNC discovered=0xf connected=0xf sensable=0xf bridged=0xf"),
        format!("{g} UPDATE_CURRENT_CONFIG"),
        format!("{g} CE_UPDATE_CLASS_DB"),
        format!("{g} CE_GET_HUB_PCE_MASK_V2"),
        format!("{g} HSHUB_GET_SYSMEM_NVLINK_MASK"),
        format!("{g} HSHUB_GET_HSHUB_ID_FOR_LINKS mask=0xf"),
        format!(
            "{g} CE_UPDATE_PCE_LCE_MAPPINGS_V2 map=2,3,4,4,4,4 grce=0x40000002,0x40000003,0xf,0xf expose=0x1f"
        ),
        format!("{g} CE_UPDATE_CLASS_DB"),
    ]
}

/// `knvlinkSetupPeerMapping_GP100` on GPU `g` for its ID `p` (kn_gp100.c :285-306).
fn setup_lines(g: usize, p: u32) -> Vec<String> {
    let mut v = vec![format!(
        "{g} PRE_SETUP_NVLINK_PEER peer={p} links=0xf egm=0 nvswitch=0"
    )];
    v.extend(config(g));
    v.push(format!("{g} POST_SETUP_NVLINK_PEER mask={:#x}", 1u32 << p));
    v
}

/// `kbusCreateP2PMappingForNvlink_GP100` for IDs `p0`/`p1` (gp100.c :383-420).
fn create_lines(p0: u32, p1: u32) -> Vec<String> {
    let mut v = vec![
        format!("0 ENABLE_NVLINK_PEER mask={:#x} enable=1", 1u32 << p0),
        format!("1 ENABLE_NVLINK_PEER mask={:#x} enable=1", 1u32 << p1),
    ];
    v.extend(setup_lines(0, p0));
    v.extend(setup_lines(1, p1));
    v
}

/// `_kbusRemoveNvlinkPeerMapping` on GPU `g` for its last use of ID `p` (gp100.c :559-608, kn_ga100.c :141-195):
/// `ENABLE_NVLINK_PEER` off, `REMOVE_NVLINK_MAPPING`, SYNC, update, SYNC, update: two config updates.
fn remove_lines(g: usize, p: u32) -> Vec<String> {
    let mut v = vec![
        format!("{g} ENABLE_NVLINK_PEER mask={:#x} enable=0", 1u32 << p),
        format!(
            "{g} REMOVE_NVLINK_MAPPING types=0x2 mask={:#x} l2=0",
            1u32 << p
        ),
        format!("{g} SYNC discovered=0xf connected=0xf sensable=0xf bridged=0xf"),
    ];
    v.extend(config(g));
    v.push(format!(
        "{g} SYNC discovered=0xf connected=0xf sensable=0xf bridged=0xf"
    ));
    v.extend(config(g));
    v
}

fn setup(lib: &mut CoreLib, sim: &mut Sim, t0: &mut PeerTable, t1: &mut PeerTable) -> PeerReport {
    let mut t = Gsp { sim, fail: None };
    setup_peer_mapping(lib, &mut t, 0, t0, 1, t1)
}

fn remove(
    lib: &mut CoreLib,
    sim: &mut Sim,
    fail: Option<(usize, u32, u32)>,
    (t0, p0): (&mut PeerTable, u32),
    (t1, p1): (&mut PeerTable, u32),
) -> (u32, Vec<usize>) {
    let mut t = Gsp { sim, fail };
    let mut flushed = Vec::new();
    let st = remove_peer_mapping(lib, &mut t, &mut |d| flushed.push(d), 0, t0, p0, 1, t1, p1);
    (st, flushed)
}

const OK_SETUP: PeerSetup = PeerSetup {
    sent: true,
    pre: 0,
    config: 0,
    post: 0,
};

/// A first NV50_P2P over the NV4 bridge: each GPU's lowest free ID, 0 and 0 (ga100.c :1124),
/// reserved (gm200.c :748-771); the masks and refcounts (gp100.c :339-357); the enables, then each GPU's pre-setup,
/// config update and post-setup, with stock's sizes in both layouts.
#[test]
fn nv4_pair_setup_golden() {
    for layout in [Layout::R580, Layout::R620] {
        let (mut lib, mut sim) = paired(layout);
        let (mut t0, mut t1) = (PeerTable::default(), PeerTable::default());
        let r = setup(&mut lib, &mut sim, &mut t0, &mut t1);
        assert_eq!(
            r,
            PeerReport {
                status: 0,
                peers: (0, 0),
                created: true,
                setup: [OK_SETUP; 2],
            }
        );
        assert_eq!(sim.log, create_lines(0, 0), "{layout:?}");
        assert!(sim.violations.is_empty(), "{:?}", sim.violations);
        for (t, remote) in [(&t0, 1usize), (&t1, 0)] {
            assert!(t.bus_peer[0].reserved);
            assert_eq!(t.bus_peer[0].ref_count, 0);
            assert!(t.bus_peer[1..].iter().all(|p| *p == BusPeer::default()));
            assert_eq!(t.nvlink_peer_mask[remote], 1);
            assert_eq!(t.nvlink_refs_per_peer[0], 1);
            assert_eq!(t.nvlink_refs_per_gpu[remote], 1);
            assert_eq!(t.peer_id(remote as u32), Some(0));
            assert_eq!(t.pcie_peer_id(remote as u32), None);
        }
    }
}

/// The last NV50_P2P's destruct (gp100.c :668-725): GPU 0 then GPU 1, each flushing itself and its peer (:532-533),
/// then the IDs unreserved; both tables end empty.
#[test]
fn nv4_pair_teardown_golden() {
    for layout in [Layout::R580, Layout::R620] {
        let (mut lib, mut sim) = paired(layout);
        let (mut t0, mut t1) = (PeerTable::default(), PeerTable::default());
        assert_eq!(setup(&mut lib, &mut sim, &mut t0, &mut t1).status, 0);
        sim.log.clear();
        let (st, flushed) = remove(&mut lib, &mut sim, None, (&mut t0, 0), (&mut t1, 0));
        assert_eq!(st, 0);
        assert_eq!(flushed, [0, 1, 1, 0]);
        let mut want = remove_lines(0, 0);
        want.extend(remove_lines(1, 0));
        assert_eq!(sim.log, want, "{layout:?}");
        assert!(sim.violations.is_empty(), "{:?}", sim.violations);
        assert_eq!(t0, PeerTable::default());
        assert_eq!(t1, PeerTable::default());
    }
}

/// A second object over the same pair takes the existing mapping (gp100.c :279-317): the same IDs, refcounts 2,
/// nothing sent. Its destruct only counts down (gp100.c :464-511, nothing freed); the last one sends the teardown.
#[test]
fn a_second_object_only_counts() {
    let (mut lib, mut sim) = paired(Layout::R580);
    let (mut t0, mut t1) = (PeerTable::default(), PeerTable::default());
    assert!(setup(&mut lib, &mut sim, &mut t0, &mut t1).created);
    sim.log.clear();
    let r = setup(&mut lib, &mut sim, &mut t0, &mut t1);
    assert_eq!((r.status, r.peers, r.created), (0, (0, 0), false));
    assert_eq!(r.setup, [PeerSetup::default(); 2]);
    assert!(sim.log.is_empty(), "{:?}", sim.log);
    assert_eq!(
        (t0.nvlink_refs_per_peer[0], t0.nvlink_refs_per_gpu[1]),
        (2, 2)
    );
    assert_eq!(
        (t1.nvlink_refs_per_peer[0], t1.nvlink_refs_per_gpu[0]),
        (2, 2)
    );

    let (st, flushed) = remove(&mut lib, &mut sim, None, (&mut t0, 0), (&mut t1, 0));
    assert_eq!((st, flushed.len()), (0, 0));
    assert!(sim.log.is_empty(), "{:?}", sim.log);
    assert!(t0.bus_peer[0].reserved && t1.bus_peer[0].reserved);
    assert_eq!((t0.nvlink_peer_mask[1], t0.nvlink_refs_per_peer[0]), (1, 1));

    let (st, _) = remove(&mut lib, &mut sim, None, (&mut t0, 0), (&mut t1, 0));
    assert_eq!(st, 0);
    let mut want = remove_lines(0, 0);
    want.extend(remove_lines(1, 0));
    assert_eq!(sim.log, want);
    assert_eq!((t0, t1), (PeerTable::default(), PeerTable::default()));
}

/// Free and reuse: create and destroy the mapping three times; the same IDs and the same controls each time.
#[test]
fn freed_ids_are_reused() {
    let (mut lib, mut sim) = paired(Layout::R620);
    let (mut t0, mut t1) = (PeerTable::default(), PeerTable::default());
    let mut want = create_lines(0, 0);
    want.extend(remove_lines(0, 0));
    want.extend(remove_lines(1, 0));
    for _ in 0..3 {
        sim.log.clear();
        let r = setup(&mut lib, &mut sim, &mut t0, &mut t1);
        assert_eq!((r.status, r.peers), (0, (0, 0)));
        let (st, _) = remove(&mut lib, &mut sim, None, (&mut t0, 0), (&mut t1, 0));
        assert_eq!(st, 0);
        assert_eq!(sim.log, want);
    }
    assert!(sim.violations.is_empty(), "{:?}", sim.violations);
}

/// The ID is chosen per direction (gp100.c :241, :257): GPU 0 has a PCIe-mailbox peer (to a third GPU, instance 2)
/// on ID 0, so it takes 1; GPU 1 still takes 0. Each GPU's controls carry its own ID.
#[test]
fn each_direction_takes_its_own_lowest_free_id() {
    let (mut lib, mut sim) = paired(Layout::R580);
    let (mut t0, mut t1, mut t2) = (
        PeerTable::default(),
        PeerTable::default(),
        PeerTable::default(),
    );
    assert_eq!(
        pcie_create_mapping(&mut t0, 0, &mut t2, 2),
        Ok((0, 0, true))
    );
    let r = setup(&mut lib, &mut sim, &mut t0, &mut t1);
    assert_eq!((r.status, r.peers, r.created), (0, (1, 0), true));
    assert_eq!(sim.log, create_lines(1, 0));
    assert_eq!(t0.peer_id(1), Some(1));
    assert_eq!(t0.peer_id(2), Some(0), "the PCIe peer keeps its ID");
    assert!(t0.bus_peer[1].reserved && !t0.bus_peer[0].reserved);
    assert_eq!(t0.bus_peer[0].ref_count, 1);

    sim.log.clear();
    let (st, _) = remove(&mut lib, &mut sim, None, (&mut t0, 1), (&mut t1, 0));
    assert_eq!(st, 0);
    let mut want = remove_lines(0, 1);
    want.extend(remove_lines(1, 0));
    assert_eq!(sim.log, want);
    assert!(!t0.bus_peer[1].reserved);
    assert_eq!(t0.pcie_peer_id(2), Some(0));
    // and the mailbox's slot now goes back
    assert_eq!(pcie_remove_mapping(&mut t0, 0, 0, &mut t2, 2, 0), Ok(true));
    assert_eq!(t0, PeerTable::default());
}

/// A full table (ga100.c :1124-1133): every ID of GPU 0 held by PCIe mappings, so `NV_ERR_GENERIC` before GPU 1 is
/// asked and nothing sent. With GPU 1 full instead, GPU 0's ID was already reserved when GPU 1's lookup fails
/// (gp100.c :257-262 returns without releasing it), as stock leaves it.
#[test]
fn a_full_table_refuses_and_sends_nothing() {
    let (mut lib, mut sim) = paired(Layout::R580);
    let (mut t0, mut t1) = (PeerTable::default(), PeerTable::default());
    let mut others: Vec<PeerTable> = (0..MAX_PEERS).map(|_| PeerTable::default()).collect();
    for (i, o) in others.iter_mut().enumerate() {
        let r = pcie_create_mapping(&mut t0, 0, o, 2 + i as u32).unwrap();
        assert_eq!(r, (i as u32, 0, true));
    }
    assert_eq!(t0.unused_peer_id(), None);
    let mut extra = PeerTable::default();
    assert_eq!(
        pcie_create_mapping(&mut t0, 0, &mut extra, 12),
        Err(status::INSUFFICIENT_RESOURCES.0)
    );
    let r = setup(&mut lib, &mut sim, &mut t0, &mut t1);
    assert_eq!(
        (r.status, r.peers, r.created),
        (GENERIC, (INVALID_PEER, INVALID_PEER), false)
    );
    assert!(sim.log.is_empty());
    assert_eq!(t1, PeerTable::default());

    let (mut t0, mut t1) = (PeerTable::default(), PeerTable::default());
    for (i, o) in others.iter_mut().enumerate() {
        o.clear();
        pcie_create_mapping(&mut t1, 1, o, 2 + i as u32).unwrap();
    }
    let r = setup(&mut lib, &mut sim, &mut t0, &mut t1);
    assert_eq!((r.status, r.peers), (GENERIC, (0, INVALID_PEER)));
    assert!(sim.log.is_empty());
    assert!(t0.bus_peer[0].reserved, "stock leaves GPU 0's reservation");
    assert_eq!(t0.nvlink_peer_mask, [0; MAX_INSTANCES]);
}

/// No peer link mask yet (ga100.c :1072-1078; pairing has not run) gives no ID and no reservation, so
/// `NV_ERR_INVALID_REQUEST` (gp100.c :264-267) with nothing sent; the same for a GPU not in the library (stock's GPU
/// without KernelNvlink, ga100.c :1036-1040) and loopback, which is not ported.
#[test]
fn no_id_before_pairing() {
    let mut lib = library(2, 4);
    let mut sim = Sim::new(2, 4);
    let (mut t0, mut t1) = (PeerTable::default(), PeerTable::default());
    let r = setup(&mut lib, &mut sim, &mut t0, &mut t1);
    assert_eq!(
        (r.status, r.peers),
        (status::INVALID_REQUEST.0, (INVALID_PEER, INVALID_PEER))
    );
    assert!(sim.log.is_empty());
    assert_eq!((t0, t1), (PeerTable::default(), PeerTable::default()));

    let (mut lib, mut sim) = paired(Layout::R580);
    let mut t = Gsp {
        sim: &mut sim,
        fail: None,
    };
    let r = setup_peer_mapping(&mut lib, &mut t, 0, &mut t0, 3, &mut t1);
    assert_eq!(r.status, status::INVALID_REQUEST.0);
    let r = setup_peer_mapping(&mut lib, &mut t, 0, &mut t0, 0, &mut t1);
    assert_eq!(r.status, status::NOT_SUPPORTED.0);
    assert!(sim.log.is_empty());
    assert_eq!((t0, t1), (PeerTable::default(), PeerTable::default()));
}

/// The lowest free ID skips both kinds (gm107.c :4531-4537): a PCIe slot (`refCount`) and an NVLink one
/// (`bReserved`).
#[test]
fn the_lowest_free_id_skips_both_kinds() {
    let mut t = PeerTable::default();
    assert_eq!(t.unused_peer_id(), Some(0));
    t.bus_peer[0].ref_count = 1;
    assert_eq!(t.unused_peer_id(), Some(1));
    assert_eq!(t.reserve(0b10), 0);
    assert_eq!(t.unused_peer_id(), Some(2));
    t.bus_peer[0].ref_count = 0;
    assert_eq!(t.unused_peer_id(), Some(0));
    for id in 0..MAX_PEERS as u32 {
        assert_eq!(t.reserve(1 << id), 0);
    }
    assert_eq!(t.unused_peer_id(), None);
}

/// `kbusReserveP2PPeerIds_GM200` (gm200.c :756-768) refuses an ID a PCIe mapping holds, keeping the lower IDs of the
/// mask reserved; `kbusUnreserveP2PPeerIds_GP100` (gp100.c :906-933) refuses while NVLink maps an ID, changing
/// nothing, and refuses at a PCIe-held one after clearing the lower ones. IDs past the table are not looked at.
#[test]
fn reserve_and_unreserve_follow_stocks_checks() {
    let mut t = PeerTable::default();
    t.bus_peer[2].ref_count = 1;
    assert_eq!(t.reserve(0b0111), IN_USE);
    let reserved: Vec<bool> = t.bus_peer.iter().map(|p| p.reserved).collect();
    assert_eq!(
        reserved,
        [true, true, false, false, false, false, false, false]
    );
    assert_eq!(t.reserve(1 << 9), 0);
    assert_eq!(t.reserve(0), 0);

    t.nvlink_refs_per_peer[1] = 1;
    assert_eq!(t.unreserve(0b0011), IN_USE);
    assert!(t.bus_peer[0].reserved && t.bus_peer[1].reserved);
    t.nvlink_refs_per_peer[1] = 0;
    assert_eq!(t.unreserve(0b0111), IN_USE);
    assert!(!t.bus_peer[0].reserved && !t.bus_peer[1].reserved);
    t.bus_peer[2].ref_count = 0;
    assert_eq!(t.unreserve(0b0111), 0);
    assert_eq!(t.unreserve(1 << 31), 0);
}

/// `kbusGetPeerId_GP100` (gp100.c :738-768): the lowest NVLink ID, else the PCIe one (gm107.c :4572-4591).
#[test]
fn reading_an_id_prefers_nvlink() {
    let mut t = PeerTable::default();
    assert_eq!(t.peer_id(1), None);
    t.pcie_peer_mask[1] = 0b1000;
    assert_eq!(t.peer_id(1), Some(3));
    t.nvlink_peer_mask[1] = 0b0110;
    assert_eq!(t.peer_id(1), Some(1));
    assert_eq!(t.pcie_peer_id(1), Some(3));
    assert_eq!(t.peer_id(MAX_INSTANCES as u32), None, "past the array");
}

/// An already assigned ID is returned as it is (ga100.c :1086-1091), so a PCIe mailbox's ID to the same remote is
/// what NVLink gets, unreserved; stock's GeForce GA102 never has both to one GPU. The teardown then cannot unreserve
/// it (gp100.c :922-925: `NV_ERR_IN_USE`).
#[test]
fn a_pcie_id_to_the_same_gpu_is_taken_as_it_is() {
    let (mut lib, mut sim) = paired(Layout::R580);
    let (mut t0, mut t1) = (PeerTable::default(), PeerTable::default());
    assert_eq!(
        pcie_create_mapping(&mut t0, 0, &mut t1, 1),
        Ok((0, 0, true))
    );
    assert_eq!(t0.nvlink_p2p_peer_id(1, 0xf), Ok(Some(0)));
    assert!(!t0.bus_peer[0].reserved);
    let r = setup(&mut lib, &mut sim, &mut t0, &mut t1);
    assert_eq!((r.status, r.peers, r.created), (0, (0, 0), true));
    assert_eq!(sim.log, create_lines(0, 0));
    assert!(!t0.bus_peer[0].reserved && !t1.bus_peer[0].reserved);
    let (st, _) = remove(&mut lib, &mut sim, None, (&mut t0, 0), (&mut t1, 0));
    assert_eq!(st, IN_USE);
    assert_eq!(t0.pcie_peer_id(1), Some(0));
}

/// `_kbusRemoveNvlinkPeerMapping`'s bookkeeping (gp100.c :450-511): not mapped is `NV_WARN_NOTHING_TO_DO`, a zero
/// refcount `NV_ERR_INVALID_STATE`; with two IDs to one GPU only the one whose count reaches 0 leaves the mask, and
/// the per-GPU count reaching 0 clears the whole mask (bug 6088482).
#[test]
fn removing_one_use_follows_stocks_mask_rules() {
    let mut t = PeerTable::default();
    assert_eq!(
        nvlink_remove_one(&mut t, 1, 0),
        Err(status::WARN_NOTHING_TO_DO.0)
    );
    t.nvlink_peer_mask[1] = 0b11;
    assert_eq!(
        nvlink_remove_one(&mut t, 1, 0),
        Err(status::INVALID_STATE.0)
    );
    t.nvlink_refs_per_peer = [1, 2, 0, 0, 0, 0, 0, 0];
    t.nvlink_refs_per_gpu[1] = 3;
    assert_eq!(nvlink_remove_one(&mut t, 1, 0), Ok(true));
    assert_eq!(t.nvlink_peer_mask[1], 0b10);
    assert_eq!(nvlink_remove_one(&mut t, 1, 1), Ok(false));
    assert_eq!(t.nvlink_peer_mask[1], 0b10);
    assert_eq!(nvlink_remove_one(&mut t, 1, 1), Ok(true));
    assert_eq!((t.nvlink_peer_mask[1], t.nvlink_refs_per_gpu[1]), (0, 0));
    assert_eq!(
        nvlink_remove_one(&mut t, 1, 9),
        Err(status::WARN_NOTHING_TO_DO.0)
    );

    // the per-GPU count reaching 0 first clears every ID to that GPU
    let mut t = PeerTable::default();
    t.nvlink_peer_mask[2] = 0b101;
    t.nvlink_refs_per_peer[0] = 1;
    t.nvlink_refs_per_peer[2] = 1;
    t.nvlink_refs_per_gpu[2] = 1;
    assert_eq!(nvlink_remove_one(&mut t, 2, 0), Ok(true));
    assert_eq!(t.nvlink_peer_mask[2], 0);
}

/// The PCIe side (gm200.c :430-447, :501-540, :677-725): a second mapping of a pair counts on the same IDs; frees
/// count down and the last clears the masks; wrong IDs are `NV_ERR_INVALID_ARGUMENT`, uneven counts
/// `NV_ERR_GENERIC`; NVLink-reserved IDs are skipped.
#[test]
fn pcie_mappings_count_and_free() {
    let (mut a, mut b) = (PeerTable::default(), PeerTable::default());
    a.reserve(0b1);
    assert_eq!(pcie_create_mapping(&mut a, 0, &mut b, 1), Ok((1, 0, true)));
    assert_eq!(pcie_create_mapping(&mut a, 0, &mut b, 1), Ok((1, 0, false)));
    assert_eq!((a.bus_peer[1].ref_count, b.bus_peer[0].ref_count), (2, 2));
    assert_eq!(
        (a.bus_peer[1].remote_peer_id, b.bus_peer[0].remote_peer_id),
        (0, 1)
    );
    assert_eq!((a.pcie_peer_mask[1], b.pcie_peer_mask[0]), (0b10, 0b1));
    assert_eq!(
        pcie_remove_mapping(&mut a, 0, 0, &mut b, 1, 0),
        Err(status::INVALID_ARGUMENT.0)
    );
    assert_eq!(pcie_remove_mapping(&mut a, 0, 1, &mut b, 1, 0), Ok(false));
    assert_eq!(pcie_remove_mapping(&mut a, 0, 1, &mut b, 1, 0), Ok(true));
    assert_eq!((a.pcie_peer_mask[1], b.pcie_peer_mask[0]), (0, 0));
    assert_eq!(a.unused_peer_id(), Some(1));
    assert_eq!(
        pcie_remove_mapping(&mut a, 0, 1, &mut b, 1, 0),
        Err(status::INVALID_ARGUMENT.0)
    );

    assert_eq!(pcie_create_mapping(&mut a, 0, &mut b, 1), Ok((1, 0, true)));
    b.bus_peer[0].ref_count = 2;
    assert_eq!(
        pcie_remove_mapping(&mut a, 0, 1, &mut b, 1, 0),
        Err(GENERIC)
    );
    // a far ID that does not point back (gm200.c :442-443)
    b.bus_peer[0].remote_peer_id = 5;
    assert_eq!(
        pcie_create_mapping(&mut a, 0, &mut b, 1),
        Err(status::INVALID_STATE.0)
    );
}

#[test]
fn clear_empties_a_table() {
    let mut t = PeerTable::default();
    t.reserve(0xff);
    t.bus_peer[3].ref_count = 2;
    t.bus_peer[3].remote_peer_id = 4;
    t.pcie_peer_mask[31] = 1;
    t.nvlink_peer_mask[0] = 3;
    t.nvlink_refs_per_peer[7] = 1;
    t.nvlink_refs_per_gpu[5] = 9;
    t.clear();
    assert_eq!(t, PeerTable::default());
}

/// A refused `ENABLE_NVLINK_PEER` returns its status (gp100.c :392-414): on GPU 0 with one control sent, on GPU 1
/// with two; the bookkeeping stays as stock leaves it (IDs reserved, masks set).
#[test]
fn setup_stops_where_an_enable_is_refused() {
    for (dev, sent) in [(0usize, 1usize), (1, 2)] {
        let (mut lib, mut sim) = paired(Layout::R580);
        let (mut t0, mut t1) = (PeerTable::default(), PeerTable::default());
        let mut t = Gsp {
            sim: &mut sim,
            fail: Some((dev, CMD_ENABLE_NVLINK_PEER, 0x1f)),
        };
        let r = setup_peer_mapping(&mut lib, &mut t, 0, &mut t0, 1, &mut t1);
        assert_eq!((r.status, r.peers, r.created), (0x1f, (0, 0), true));
        assert_eq!(r.setup, [PeerSetup::default(); 2]);
        assert_eq!(sim.log.len(), sent, "{:?}", sim.log);
        assert_eq!(sim.log[dev], format!("{dev} (refused) 0x20800a21"));
        assert!(t0.bus_peer[0].reserved && t1.bus_peer[0].reserved);
        assert_eq!((t0.nvlink_peer_mask[1], t1.nvlink_peer_mask[0]), (1, 1));
    }
}

/// `knvlinkSetupPeerMapping_GP100` only asserts (kn_gp100.c :291-306): a refused pre-setup or config update is
/// reported and the sequence goes on to the post-setup and the other GPU.
#[test]
fn setup_reports_but_does_not_stop_at_pre_or_post() {
    for cmd in [
        CMD_PRE_SETUP_NVLINK_PEER,
        CMD_UPDATE_CURRENT_CONFIG,
        CMD_POST_SETUP_NVLINK_PEER,
    ] {
        let (mut lib, mut sim) = paired(Layout::R620);
        let (mut t0, mut t1) = (PeerTable::default(), PeerTable::default());
        let mut t = Gsp {
            sim: &mut sim,
            fail: Some((0, cmd, 0x1f)),
        };
        let r = setup_peer_mapping(&mut lib, &mut t, 0, &mut t0, 1, &mut t1);
        assert_eq!(r.status, 0);
        let s = r.setup[0];
        let got = match cmd {
            CMD_PRE_SETUP_NVLINK_PEER => s.pre,
            CMD_UPDATE_CURRENT_CONFIG => s.config,
            _ => s.post,
        };
        assert_eq!(got, 0x1f, "{cmd:#x}");
        assert_eq!(r.setup[1], OK_SETUP);
        // the refused control's line, and with the update refused no CE remap (KN :692-696)
        let mut want = create_lines(0, 0);
        let at = want
            .iter()
            .position(|l| {
                l.starts_with(match cmd {
                    CMD_PRE_SETUP_NVLINK_PEER => "0 PRE_SETUP",
                    CMD_UPDATE_CURRENT_CONFIG => "0 UPDATE_CURRENT_CONFIG",
                    _ => "0 POST_SETUP",
                })
            })
            .unwrap();
        want[at] = format!("0 (refused) {cmd:#x}");
        if cmd == CMD_UPDATE_CURRENT_CONFIG {
            want.drain(at + 1..at + 7);
        }
        assert_eq!(sim.log, want, "{cmd:#x}");
    }
}

/// Each teardown step that returns in stock stops it (gp100.c :564-608, kn_ga100.c :158-172,
/// `NV_ASSERT_OK_OR_RETURN` :689-690): GPU 0's `ENABLE_NVLINK_PEER` off, its `REMOVE_NVLINK_MAPPING`, its first SYNC
/// (in the remove), its first config update (the remove's result), and its last update; none reaches GPU 1 or the
/// unreserve. GPU 1's own last update failing returns after both and before the unreserve.
#[test]
fn teardown_stops_where_stock_returns() {
    let removal = remove_lines(0, 0);
    // (device, control, its occurrence on that device in the teardown, lines sent until and with it)
    let cases: [(usize, u32, usize, usize); 6] = [
        (0, CMD_ENABLE_NVLINK_PEER, 0, 1),
        (0, CMD_REMOVE_NVLINK_MAPPING, 0, 2),
        (0, CMD_SYNC, 0, 3),
        (0, CMD_UPDATE_CURRENT_CONFIG, 0, 5),
        (0, CMD_UPDATE_CURRENT_CONFIG, 1, removal.len() - 6),
        (1, CMD_UPDATE_CURRENT_CONFIG, 1, 2 * removal.len() - 6),
    ];
    for (dev, cmd, nth, sent) in cases {
        let (mut lib, mut sim) = paired(Layout::R580);
        let (mut t0, mut t1) = (PeerTable::default(), PeerTable::default());
        assert_eq!(setup(&mut lib, &mut sim, &mut t0, &mut t1).status, 0);
        sim.log.clear();
        // the nth one is refused: let the earlier ones through by failing on a counter
        struct Nth<'a> {
            inner: Gsp<'a>,
            dev: usize,
            cmd: u32,
            left: usize,
        }
        impl CoreTransport for Nth<'_> {
            fn control(&mut self, d: usize, c: u32, p: &mut [u8]) -> u32 {
                if (d, c) == (self.dev, self.cmd) {
                    if self.left == 0 {
                        self.inner.fail = Some((d, c, 0x1f));
                    }
                    self.left = self.left.wrapping_sub(1);
                }
                self.inner.control(d, c, p)
            }
            fn sleep_ms(&mut self, ms: u32) {
                self.inner.sleep_ms(ms);
            }
        }
        let mut t = Nth {
            inner: Gsp {
                sim: &mut sim,
                fail: None,
            },
            dev,
            cmd,
            left: nth,
        };
        let st = remove_peer_mapping(&mut lib, &mut t, &mut |_| {}, 0, &mut t0, 0, 1, &mut t1, 0);
        assert_eq!(st, 0x1f, "{dev} {cmd:#x} {nth}");
        assert_eq!(sim.log.len(), sent, "{dev} {cmd:#x} {nth}: {:?}", sim.log);
        assert_eq!(sim.log[sent - 1], format!("{dev} (refused) {cmd:#x}"));
        // no unreserve: the IDs stay reserved; GPU 0's use is already counted down
        assert!(t0.bus_peer[0].reserved && t1.bus_peer[0].reserved);
        assert_eq!(t0.nvlink_peer_mask[1], 0);
        assert_eq!(t1.nvlink_peer_mask[0], u32::from(dev == 0));
    }
}

/// IDs that are not this pair's mapping are `NV_ERR_INVALID_STATE` with nothing sent or changed (gp100.c :682-686).
#[test]
fn teardown_of_an_unmapped_pair_is_invalid_state() {
    let (mut lib, mut sim) = paired(Layout::R580);
    let (mut t0, mut t1) = (PeerTable::default(), PeerTable::default());
    let (st, flushed) = remove(&mut lib, &mut sim, None, (&mut t0, 0), (&mut t1, 0));
    assert_eq!((st, flushed.len()), (status::INVALID_STATE.0, 0));
    assert_eq!(setup(&mut lib, &mut sim, &mut t0, &mut t1).status, 0);
    sim.log.clear();
    let before = (t0, t1);
    for (p0, p1) in [(1, 0), (0, 1), (0, 40)] {
        let (st, _) = remove(&mut lib, &mut sim, None, (&mut t0, p0), (&mut t1, p1));
        assert_eq!(st, status::INVALID_STATE.0);
    }
    assert!(sim.log.is_empty());
    assert_eq!((t0, t1), before);
}
