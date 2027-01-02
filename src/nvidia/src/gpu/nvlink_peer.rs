//! NVLink peer IDs for GA10x GPUs on GSP-RM: the per-GPU peer-ID table stock's CPU-RM keeps in `KernelBus`, the
//! internal controls that set an NVLink peer up and take it down, and the two sequences stock runs when an NV50_P2P
//! (`0x503b`) object over NVLink is constructed and destroyed.
//!
//! Stock is open source for all of it (A = open-gpu-kernel-modules 580.178.04, B = 620.85.02; paths under
//! `src/nvidia/src/kernel/gpu/`, line numbers A's with B's function start where it moved). GA102 binds
//! (`generated/g_kern_bus_nvoc.c` A :776-998): `kbusCreateP2PMappingForNvlink_GP100` (`bus/arch/pascal/
//! kern_bus_gp100.c` A :198, B :196), `kbusRemoveP2PMappingForNvlink_GP100` (A :668, B :671) with
//! `_kbusRemoveNvlinkPeerMapping` (A :437, B :435), `kbusGetPeerId_GP100` (A :738, B :741),
//! `kbusUnreserveP2PPeerIds_GP100` (A :898, B :901), `kbusGetNvlinkP2PPeerId_GA100` (`bus/arch/ampere/
//! kern_bus_ga100.c` A :1013, B :750), `kbusGetUnusedPeerId_GM107` and `kbusGetPeerId_GM107` (`bus/arch/maxwell/
//! kern_bus_gm107.c` A :4523/:4572, B :4467/:4516), `kbusReserveP2PPeerIds_GM200` and the PCIe mailbox's
//! `kbusCreate/RemoveP2PMappingForMailbox_GM200` (`bus/arch/maxwell/kern_bus_gm200.c` A :748, :345, :658; B :677,
//! :309, :587), `knvlinkSetupPeerMapping_GP100` (`nvlink/arch/pascal/kernel_nvlink_gp100.c` A :253, B :253) and
//! `knvlinkRemoveMapping_GA100` (`nvlink/arch/ampere/kernel_nvlink_ga100.c` A :128, B :128). B differs from A in
//! these only by keeping link masks as bit vectors (`PRE_SETUP_NVLINK_PEER` grew to 40 B, [`pre_setup_bytes`]).
//!
//! The peer-ID rules ([`PeerTable`]):
//! - each GPU has one space of 8 IDs (`P2P_MAX_NUM_PEERS`, `generated/g_kern_bus_nvoc.h` A :162 / B :169) shared by
//!   PCIe-mailbox and NVLink peers: `busPeer[id].refCount` counts PCIe mappings, `busPeer[id].bReserved` marks an
//!   NVLink one, and a free ID has neither;
//! - an NVLink ID is the lowest free ID on that GPU, chosen per direction (each GPU picks its own), and only once
//!   the core library has a link mask to the peer (`UPDATE_PEER_LINK_MASK`, pairing); asking again for the same
//!   peer returns the ID it has;
//! - a second P2P object over the same pair only counts (`busNvlinkMappingRefcountPerPeerId`/`PerGpu`) and sends
//!   nothing; the last one's teardown sends the controls and frees the ID.
//!
//! The shared-table contract, for the kernel change that backs this with #1367's GA10x peer table:
//! 1. One [`PeerTable`] per GPU; the slot index is that GPU's peer ID, for both kinds. #1367's PCIe-mailbox path
//!    takes a slot with [`pcie_create_mapping`] (refcount) and gives it back with [`pcie_remove_mapping`]; the NVLink
//!    path only through [`setup_peer_mapping`] and [`remove_peer_mapping`] (reserved). Neither path picks an ID on
//!    its own (a "first slot with no remote" scan would hand an NVLink ID, which has no PCIe remote, to a mailbox).
//! 2. Remote GPUs are named by GPU instance (`gpuGetInstance`, the core library's `Device::instance`, below
//!    [`MAX_INSTANCES`]), not by RM GPU ID; the kernel maps its GPU IDs to instances.
//! 3. The reader of a pair's ID is [`PeerTable::peer_id`]: NVLink first, then PCIe, as stock's caps and PTE paths
//!    read it.
//! 4. Teardown goes by kind: an ID in [`PeerTable::nvlink_peer_mask`] to the remote takes the NVLink teardown, one in
//!    [`PeerTable::pcie_peer_mask`] the mailbox's.
//! 5. Every change happens under the lock that guards both GPUs' tables (the RM API node lock in #1367), with the
//!    core library's lock taken inside it, since the NVLink sequences run through [`CoreLib`].
//! 6. All-zero is an empty table. The kernel keeps it in place (it is 512 bytes) and resets it with
//!    [`PeerTable::clear`], not by assigning a new one, which would be a `memset` call.
//!
//! Not here: loopback (stock gives peer 0, or `RMP2PPeerId`'s, to a GPU's NVLink to itself), EGM peers (`bEgmPeer`
//! is always 0 on GA102), NVSwitch (peer 0 for all), forced NVLink configurations (the static
//! `peerNumberTable_GM107`), SPA mappings (counted twice), explicitly requested peer IDs (CUDA and UVM send none), vGPU offload, and the PCIe mailbox's own controls (#1367's).

use super::nvlink_core::{CoreLib, CoreTransport, MAX_INSTANCES};
use super::nvlink_gsp::{self as gsp, Layout, LinkMask};
use crate::le::idx;
use crate::rmapi::status;

/// `NV2080_CTRL_CMD_INTERNAL_NVLINK_ENABLE_NVLINK_PEER` (`ctrl2080internal.h` A :4261-4268, B :4330-4337):
/// `NvU32 peerMask` +0, `NvBool bEnable` +4; 8 B.
pub use crate::rmapi::ctrl_ext5::CMD_INTERNAL_0A21 as CMD_ENABLE_NVLINK_PEER;
pub const ENABLE_NVLINK_PEER_BYTES: usize = 8;
/// `NV2080_CTRL_CMD_INTERNAL_NVLINK_PRE_SETUP_NVLINK_PEER` (A :4669-4677, B :4739-4747): `NvU32 peerId` +0, then
/// `peerLinkMask` at +8 (A an `NvU64`; B a `NV2080_CTRL_NVLINK_LINK_MASK`, `ctrl2080nvlink_common.h` B :40:
/// `NvU8 lenMasks` +8, `NvU64 masks[2]` +16), `NvBool bEgmPeer` and `bNvswitchConn` after it; size
/// [`pre_setup_bytes`].
pub use crate::rmapi::ctrl_ext3::CMD_INTERNAL_0A4E as CMD_PRE_SETUP_NVLINK_PEER;
/// `NV2080_CTRL_CMD_INTERNAL_NVLINK_POST_SETUP_NVLINK_PEER` (A :4687-4692, B :4757-4762): `NvU32 peerMask`; 4 B.
pub use crate::rmapi::ctrl_ext5::CMD_INTERNAL_0A50 as CMD_POST_SETUP_NVLINK_PEER;
pub const POST_SETUP_NVLINK_PEER_BYTES: usize = 4;
/// `NV2080_CTRL_CMD_INTERNAL_NVLINK_REMOVE_NVLINK_MAPPING` (A :4724-4748, B :4794-4818): `NvU32 mapTypeMask` +0,
/// `NvU32 peerMask` +4, `NvBool bL2Entry` +8; 12 B.
pub use crate::rmapi::ctrl_ext5::CMD_INTERNAL_0A5F as CMD_REMOVE_NVLINK_MAPPING;
pub const REMOVE_NVLINK_MAPPING_BYTES: usize = 12;
/// `NV2080_CTRL_INTERNAL_NVLINK_REMOVE_NVLINK_MAPPING_TYPE_SYSMEM` / `_PEER` (A :4724-4725).
pub const MAPPING_TYPE_SYSMEM: u32 = 0x1;
pub const MAPPING_TYPE_PEER: u32 = 0x2;

/// The controls this module sends itself; the sequences also send the core library's SYNC, `UPDATE_CURRENT_CONFIG`
/// and the CE remap ([`super::nvlink_core::LIBRARY_COMMANDS`]).
pub const COMMANDS: [u32; 4] = [
    CMD_ENABLE_NVLINK_PEER,
    CMD_PRE_SETUP_NVLINK_PEER,
    CMD_POST_SETUP_NVLINK_PEER,
    CMD_REMOVE_NVLINK_MAPPING,
];

/// `PRE_SETUP_NVLINK_PEER`'s size: 24 B in A, 40 B in B.
pub const fn pre_setup_bytes(layout: Layout) -> usize {
    match layout {
        Layout::R580 => 24,
        Layout::R620 => 40,
    }
}

/// The size of each of [`COMMANDS`] in `layout` (0 for any other control).
pub const fn param_bytes(layout: Layout, cmd: u32) -> usize {
    match cmd {
        CMD_ENABLE_NVLINK_PEER => ENABLE_NVLINK_PEER_BYTES,
        CMD_PRE_SETUP_NVLINK_PEER => pre_setup_bytes(layout),
        CMD_POST_SETUP_NVLINK_PEER => POST_SETUP_NVLINK_PEER_BYTES,
        CMD_REMOVE_NVLINK_MAPPING => REMOVE_NVLINK_MAPPING_BYTES,
        _ => 0,
    }
}

/// The largest block of [`COMMANDS`].
pub const MAX_PARAM_BYTES: usize = pre_setup_bytes(Layout::R620);

/// The layout of the booted GSP-RM firmware when its export table gives each of [`COMMANDS`] that layout's size.
pub fn for_firmware(gmc: bool) -> Option<Layout> {
    Layout::for_firmware_of(gmc, &COMMANDS, param_bytes)
}

/// `ENABLE_NVLINK_PEER` as stock fills it (zeroed first; `kern_bus_gp100.c` A :383-385, :557-559).
pub fn encode_enable_nvlink_peer(
    peer_mask: u32,
    enable: bool,
    out: &mut [u8; ENABLE_NVLINK_PEER_BYTES],
) {
    idx::zero(out);
    idx::put_u32(out, 0, peer_mask);
    out[4] = u8::from(enable);
}

/// `(peerMask, bEnable)` of an `ENABLE_NVLINK_PEER` block.
pub fn decode_enable_nvlink_peer(b: &[u8]) -> Option<(u32, bool)> {
    let b = b.get(..ENABLE_NVLINK_PEER_BYTES)?;
    Some((idx::u32(b, 0), b[4] != 0))
}

/// `PRE_SETUP_NVLINK_PEER` as `knvlinkSetupPeerMapping_GP100` fills it (zeroed first, A :284-288): `peer_id`, the
/// links to the peer (in B through `convertBitVectorToLinkMasks`, `lenMasks` = 2, `bitvector_nvlink.c` B :122),
/// `bEgmPeer`, `bNvswitchConn`. Gives the size; `None` when `out` is short.
pub fn encode_pre_setup(
    layout: Layout,
    peer_id: u32,
    link_mask: u64,
    egm: bool,
    nvswitch: bool,
    out: &mut [u8],
) -> Option<usize> {
    let n = pre_setup_bytes(layout);
    let b = out.get_mut(..n)?;
    idx::zero(b);
    idx::put_u32(b, 0, peer_id);
    let flags = match layout {
        Layout::R580 => {
            idx::put_u64(b, 8, link_mask);
            16
        }
        Layout::R620 => {
            gsp::put_link_mask(b, 8, 2, LinkMask([link_mask, 0]));
            32
        }
    };
    b[flags] = u8::from(egm);
    b[flags + 1] = u8::from(nvswitch);
    Some(n)
}

/// A decoded `PRE_SETUP_NVLINK_PEER` block.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PreSetup {
    pub peer_id: u32,
    pub link_mask: LinkMask,
    pub egm: bool,
    pub nvswitch: bool,
}

/// A `PRE_SETUP_NVLINK_PEER` block of `layout` (in B, the mask words `lenMasks` names, up to 2).
pub fn decode_pre_setup(layout: Layout, b: &[u8]) -> Option<PreSetup> {
    let b = b.get(..pre_setup_bytes(layout))?;
    let (link_mask, flags) = match layout {
        Layout::R580 => (LinkMask([idx::u64(b, 8), 0]), 16),
        Layout::R620 => {
            let words = usize::from(b[8]).min(2);
            let mut m = LinkMask::default();
            for (w, word) in m.0.iter_mut().enumerate().take(words) {
                *word = idx::u64(b, 16 + 8 * w);
            }
            (m, 32)
        }
    };
    Some(PreSetup {
        peer_id: idx::u32(b, 0),
        link_mask,
        egm: b[flags] != 0,
        nvswitch: b[flags + 1] != 0,
    })
}

/// `POST_SETUP_NVLINK_PEER {peerMask}` (zeroed first, A :299-300).
pub fn encode_post_setup(peer_mask: u32, out: &mut [u8; POST_SETUP_NVLINK_PEER_BYTES]) {
    idx::put_u32(out, 0, peer_mask);
}

/// `peerMask` of a `POST_SETUP_NVLINK_PEER` block.
pub fn decode_post_setup(b: &[u8]) -> Option<u32> {
    let b = b.get(..POST_SETUP_NVLINK_PEER_BYTES)?;
    Some(idx::u32(b, 0))
}

/// `REMOVE_NVLINK_MAPPING` as `knvlinkRemoveMapping_GA100` fills it (zeroed first, `kernel_nvlink_ga100.c` A
/// :140-156).
pub fn encode_remove_mapping(
    map_types: u32,
    peer_mask: u32,
    l2_entry: bool,
    out: &mut [u8; REMOVE_NVLINK_MAPPING_BYTES],
) {
    idx::zero(out);
    idx::put_u32(out, 0, map_types);
    idx::put_u32(out, 4, peer_mask);
    out[8] = u8::from(l2_entry);
}

/// `(mapTypeMask, peerMask, bL2Entry)` of a `REMOVE_NVLINK_MAPPING` block.
pub fn decode_remove_mapping(b: &[u8]) -> Option<(u32, u32, bool)> {
    let b = b.get(..REMOVE_NVLINK_MAPPING_BYTES)?;
    Some((idx::u32(b, 0), idx::u32(b, 4), b[8] != 0))
}

/// `P2P_MAX_NUM_PEERS` (`kbusGetUnusedPeerId_GM107` stops at `numPeers`, set to it, `kern_bus_gm107.c` A :138).
pub const MAX_PEERS: usize = 8;
/// `BUS_INVALID_PEER` (`generated/g_kern_bus_nvoc.h` A :164).
pub const INVALID_PEER: u32 = u32::MAX;

/// `NVBIT32(id)`: 0 for an ID no 32-bit mask has (stock never builds one; an x86 shift would wrap).
const fn bit(id: u32) -> u32 {
    if id < 32 {
        1 << id
    } else {
        0
    }
}

/// One of `KernelBus.p2pPcie.busPeer[]`: the PCIe mappings using the ID, the far GPU's ID for this pair (PCIe
/// only), and whether NVLink holds it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BusPeer {
    pub ref_count: u32,
    pub remote_peer_id: u32,
    pub reserved: bool,
}

/// One GPU's peer IDs: `KernelBus.p2pPcie` (`busPeer[8]`, `peerNumberMask[32]`) and the NVLink part of `KernelBus.p2p`
/// (`busNvlinkPeerNumberMask[32]`, `busNvlinkMappingRefcountPerPeerId[8]`, `busNvlinkMappingRefcountPerGpu[32]`,
/// `g_kern_bus_nvoc.h` A :380-385). Masks are indexed by the remote GPU's instance. All-zero is empty (module
/// comment, contract item 6).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PeerTable {
    pub bus_peer: [BusPeer; MAX_PEERS],
    /// `p2pPcie.peerNumberMask`: the PCIe-mailbox IDs to each remote instance.
    pub pcie_peer_mask: [u32; MAX_INSTANCES],
    /// `p2p.busNvlinkPeerNumberMask`: the NVLink IDs to each remote instance.
    pub nvlink_peer_mask: [u32; MAX_INSTANCES],
    pub nvlink_refs_per_peer: [u32; MAX_PEERS],
    pub nvlink_refs_per_gpu: [u32; MAX_INSTANCES],
}

impl PeerTable {
    /// Back to empty, element by element, from a zero the compiler cannot see: a whole-struct store of this size
    /// would be a `memset` call, which the kernel object must not make.
    pub fn clear(&mut self) {
        let zero = core::hint::black_box(0u32);
        for p in self.bus_peer.iter_mut() {
            p.ref_count = zero;
            p.remote_peer_id = zero;
            p.reserved = false;
        }
        for m in self
            .pcie_peer_mask
            .iter_mut()
            .chain(self.nvlink_peer_mask.iter_mut())
            .chain(self.nvlink_refs_per_peer.iter_mut())
            .chain(self.nvlink_refs_per_gpu.iter_mut())
        {
            *m = zero;
        }
    }

    /// `busNvlinkPeerNumberMask[inst]` (none past the array).
    pub fn nvlink_mask(&self, inst: u32) -> u32 {
        self.nvlink_peer_mask
            .get(inst as usize)
            .copied()
            .unwrap_or(0)
    }

    /// `p2pPcie.peerNumberMask[inst]` (none past the array).
    pub fn pcie_mask(&self, inst: u32) -> u32 {
        self.pcie_peer_mask.get(inst as usize).copied().unwrap_or(0)
    }

    fn slot(&self, id: u32) -> Option<&BusPeer> {
        self.bus_peer.get(id as usize)
    }

    fn nvlink_refs(&self, id: u32) -> u32 {
        self.nvlink_refs_per_peer
            .get(id as usize)
            .copied()
            .unwrap_or(0)
    }

    /// `kbusGetUnusedPeerId_GM107` (`kern_bus_gm107.c` A :4523-4541): the lowest ID with no PCIe mapping and not
    /// reserved by NVLink. It is also the PCIe allocator on GA102 (`kbusGetUnusedPciePeerId_GM107`, :4553).
    pub fn unused_peer_id(&self) -> Option<u32> {
        self.bus_peer
            .iter()
            .position(|p| p.ref_count == 0 && !p.reserved)
            .map(|i| i as u32)
    }

    /// `kbusReserveP2PPeerIds_GM200` (`kern_bus_gm200.c` A :748-771): each ID of `mask` reserved for NVLink, in
    /// ascending order; one with a PCIe mapping ends it with `NV_ERR_IN_USE`, the lower ones staying reserved. IDs
    /// past the table are not looked at (stock would index past `busPeer`).
    pub fn reserve(&mut self, mask: u32) -> u32 {
        for (id, p) in self.bus_peer.iter_mut().enumerate() {
            if mask & bit(id as u32) == 0 {
                continue;
            }
            if p.ref_count != 0 {
                return status::IN_USE.0;
            }
            p.reserved = true;
        }
        0
    }

    /// `kbusUnreserveP2PPeerIds_GP100` (`kern_bus_gp100.c` A :898-936): `NV_ERR_IN_USE` without a change if NVLink
    /// still maps any ID of `mask`; then each one's reservation cleared in ascending order, one with a PCIe mapping
    /// ending it with `NV_ERR_IN_USE`.
    pub fn unreserve(&mut self, mask: u32) -> u32 {
        if (0..MAX_PEERS as u32).any(|id| mask & bit(id) != 0 && self.nvlink_refs(id) > 0) {
            return status::IN_USE.0;
        }
        for (id, p) in self.bus_peer.iter_mut().enumerate() {
            if mask & bit(id as u32) == 0 {
                continue;
            }
            if p.ref_count != 0 {
                return status::IN_USE.0;
            }
            p.reserved = false;
        }
        0
    }

    /// `kbusGetPeerId_GM107` (`kern_bus_gm107.c` A :4572-4591): the lowest PCIe ID to `remote`.
    pub fn pcie_peer_id(&self, remote: u32) -> Option<u32> {
        let m = self.pcie_mask(remote);
        (m != 0).then(|| m.trailing_zeros())
    }

    /// `kbusGetPeerId_GP100` (`kern_bus_gp100.c` A :738-768): the lowest NVLink ID to `remote` (none is EGM here),
    /// else the PCIe one. What caps (`busPeerIds`) and peer PTEs read.
    pub fn peer_id(&self, remote: u32) -> Option<u32> {
        let m = self.nvlink_mask(remote);
        if m == 0 {
            self.pcie_peer_id(remote)
        } else {
            Some(m.trailing_zeros())
        }
    }

    /// `kbusGetNvlinkP2PPeerId_GA100` (`kern_bus_ga100.c` A :1013-1150) for one direction, this GPU to the GPU of
    /// instance `remote`, `links` being the core library's mask to it (`peerLinkMasks[remote]`):
    /// - no links (not paired yet): `Ok(None)`, nothing reserved (A :1072-1078);
    /// - an ID this GPU already reads for `remote` ([`Self::peer_id`], A :1081-1091): that ID, returned as it is,
    ///   not reserved again. A PCIe mailbox's ID to `remote` is returned too, so stock would map NVLink on it
    ///   unreserved; GeForce GA102 never has both to one GPU (caps pick NVLink, `p2p_api.c` A :568-577);
    /// - else the lowest free ID ([`Self::unused_peer_id`], A :1124), reserved; none free is `NV_ERR_GENERIC` (A
    ///   :1132).
    pub fn nvlink_p2p_peer_id(&mut self, remote: u32, links: u64) -> Result<Option<u32>, u32> {
        if links == 0 {
            return Ok(None);
        }
        if let Some(id) = self.peer_id(remote) {
            return Ok(Some(id));
        }
        let Some(id) = self.unused_peer_id() else {
            return Err(status::GENERIC.0);
        };
        match self.reserve(bit(id)) {
            0 => Ok(Some(id)),
            st => Err(st),
        }
    }
}

/// The NVLink bookkeeping of `kbusCreateP2PMappingForNvlink_GP100` for IDs `p0` (GPU `i0` to `i1`) and `p1` (back):
/// with both already mapped, only the per-ID and per-GPU refcounts go up on both GPUs (A :279-317, `false`); else the
/// IDs are set in the peer masks too (A :339-357, `true`: the controls follow).
pub fn nvlink_add_mapping(
    t0: &mut PeerTable,
    i0: u32,
    p0: u32,
    t1: &mut PeerTable,
    i1: u32,
    p1: u32,
) -> bool {
    let existing = t0.nvlink_mask(i1) & bit(p0) != 0 && t1.nvlink_mask(i0) & bit(p1) != 0;
    for (t, remote, p) in [(&mut *t0, i1, p0), (&mut *t1, i0, p1)] {
        if !existing {
            if let Some(m) = t.nvlink_peer_mask.get_mut(remote as usize) {
                *m |= bit(p);
            }
        }
        if let Some(r) = t.nvlink_refs_per_peer.get_mut(p as usize) {
            *r += 1;
        }
        if let Some(r) = t.nvlink_refs_per_gpu.get_mut(remote as usize) {
            *r += 1;
        }
    }
    !existing
}

/// The bookkeeping half of `_kbusRemoveNvlinkPeerMapping` (`kern_bus_gp100.c` A :437-511) on one GPU, for its ID
/// `peer` to the GPU of instance `remote`: `NV_WARN_NOTHING_TO_DO` when not mapped (A :451-454), `NV_ERR_INVALID_STATE`
/// when a refcount is already 0 (A :457-462); else both refcounts go down and the mask loses every ID to `remote` when
/// none is left to it, or this ID when none is left on it (bug 6088482, A :494-511). `Ok(true)` when the ID is no
/// longer used for NVLink to any GPU: the hardware teardown follows (A :517).
pub fn nvlink_remove_one(t: &mut PeerTable, remote: u32, peer: u32) -> Result<bool, u32> {
    let r = remote as usize;
    let p = peer as usize;
    if t.nvlink_mask(remote) & bit(peer) == 0 {
        return Err(status::WARN_NOTHING_TO_DO.0);
    }
    // the mask has the bit, so both indices are in the arrays
    if t.nvlink_refs_per_peer[p] == 0 || t.nvlink_refs_per_gpu[r] == 0 {
        return Err(status::INVALID_STATE.0);
    }
    t.nvlink_refs_per_peer[p] -= 1;
    t.nvlink_refs_per_gpu[r] -= 1;
    if t.nvlink_refs_per_gpu[r] == 0 {
        t.nvlink_peer_mask[r] = 0;
    } else if t.nvlink_refs_per_peer[p] == 0 {
        t.nvlink_peer_mask[r] &= !bit(peer);
    }
    Ok(t.nvlink_refs_per_peer[p] == 0)
}

/// The PCIe-mailbox side's ID choice, `kbusCreateP2PMappingForMailbox_GM200` (`kern_bus_gm200.c` A :345-562) with
/// no ID requested and no loopback, for GPU instances `i0` and `i1`: an existing mapping (A :430-447: the lowest ID
/// and its recorded far ID, which must point back, else `NV_ERR_INVALID_STATE`) gets one more reference on both
/// GPUs, `Ok((p0, p1, false))`; else each GPU's lowest free ID ([`PeerTable::unused_peer_id`], A :503-511; none on
/// either is `NV_ERR_INSUFFICIENT_RESOURCES`, A :514-521) is mapped with refcount 1, `Ok((p0, p1, true))`. The
/// mailbox controls are the caller's (#1367).
pub fn pcie_create_mapping(
    t0: &mut PeerTable,
    i0: u32,
    t1: &mut PeerTable,
    i1: u32,
) -> Result<(u32, u32, bool), u32> {
    let (m0, m1) = (t0.pcie_mask(i1), t1.pcie_mask(i0));
    if m0 != 0 && m1 != 0 {
        let p0 = m0.trailing_zeros();
        let p1 = t0.slot(p0).map_or(INVALID_PEER, |s| s.remote_peer_id);
        let back = t1.slot(p1).map(|s| s.remote_peer_id);
        if p0 as usize >= MAX_PEERS || back != Some(p0) {
            return Err(status::INVALID_STATE.0);
        }
        t0.bus_peer[p0 as usize].ref_count += 1;
        t1.bus_peer[p1 as usize].ref_count += 1;
        return Ok((p0, p1, false));
    }
    let (Some(p0), Some(p1)) = (t0.unused_peer_id(), t1.unused_peer_id()) else {
        return Err(status::INSUFFICIENT_RESOURCES.0);
    };
    for (t, remote, p, far) in [(&mut *t0, i1, p0, p1), (&mut *t1, i0, p1, p0)] {
        let s = &mut t.bus_peer[p as usize];
        s.remote_peer_id = far;
        s.ref_count += 1;
        if let Some(m) = t.pcie_peer_mask.get_mut(remote as usize) {
            *m |= bit(p);
        }
    }
    Ok((p0, p1, true))
}

/// `kbusRemoveP2PMappingForMailbox_GM200` (`kern_bus_gm200.c` A :658-735): `NV_ERR_INVALID_ARGUMENT` when the IDs
/// are not this pair's (A :677-689), `NV_ERR_GENERIC` when a refcount is 0 or the two differ (A :694-711); else one
/// reference less on both, and at the last the IDs leave the masks, `Ok(true)` (the mailboxes are then destroyed,
/// A :715-725).
pub fn pcie_remove_mapping(
    t0: &mut PeerTable,
    i0: u32,
    p0: u32,
    t1: &mut PeerTable,
    i1: u32,
    p1: u32,
) -> Result<bool, u32> {
    if t0.pcie_mask(i1) & bit(p0) == 0 || t1.pcie_mask(i0) & bit(p1) == 0 {
        return Err(status::INVALID_ARGUMENT.0);
    }
    // the masks have the bits, so both IDs are in the tables
    let (a, b) = (p0 as usize, p1 as usize);
    let (r0, r1) = (t0.bus_peer[a].ref_count, t1.bus_peer[b].ref_count);
    if r0 == 0 || r1 == 0 || r0 != r1 {
        return Err(status::GENERIC.0);
    }
    t1.bus_peer[b].ref_count -= 1;
    t0.bus_peer[a].ref_count -= 1;
    if t0.bus_peer[a].ref_count != 0 {
        return Ok(false);
    }
    t0.pcie_peer_mask[i1 as usize] &= !bit(p0);
    t1.pcie_peer_mask[i0 as usize] &= !bit(p1);
    Ok(true)
}

/// What `knvlinkSetupPeerMapping_GP100` did on one GPU. Stock only asserts these statuses (the function is `void`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PeerSetup {
    /// It had links to the peer and sent the controls (A :282).
    pub sent: bool,
    /// `PRE_SETUP_NVLINK_PEER`, `knvlinkUpdateCurrentConfig` (with the CE remap), `POST_SETUP_NVLINK_PEER`.
    pub pre: u32,
    pub config: u32,
    pub post: u32,
}

/// What [`setup_peer_mapping`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PeerReport {
    /// `NV_OK` or the status that ended it.
    pub status: u32,
    /// The IDs GPU 0 and GPU 1 use for each other ([`INVALID_PEER`] when not chosen).
    pub peers: (u32, u32),
    /// A new mapping: the controls were sent (`false` when only the refcounts went up).
    pub created: bool,
    pub setup: [PeerSetup; 2],
}

impl PeerReport {
    fn new(status: u32, peers: (u32, u32)) -> PeerReport {
        PeerReport {
            status,
            peers,
            created: false,
            setup: [PeerSetup::default(); 2],
        }
    }
}

/// `ENABLE_NVLINK_PEER {BIT(peer), enable}` to device `d`.
fn enable_peer<T: CoreTransport>(t: &mut T, d: usize, peer: u32, enable: bool) -> u32 {
    let mut b = [0u8; ENABLE_NVLINK_PEER_BYTES];
    encode_enable_nvlink_peer(bit(peer), enable, &mut b);
    t.control(d, CMD_ENABLE_NVLINK_PEER, &mut b)
}

/// `knvlinkSetupPeerMapping_GP100` (`kernel_nvlink_gp100.c` A :253-307) on device `d` for its ID `peer` to device
/// `remote`, not forced, not loopback: with links to the peer (`peerLinkMasks`, the effective mask being the same,
/// A :279-282), `PRE_SETUP_NVLINK_PEER {peer, links, bEgmPeer 0, bNvswitchConn 0}` (A :284-294),
/// `knvlinkUpdateCurrentConfig` ("Update *ALL* the HSHUB settings together", A :296-297: the bridge filter's SYNC,
/// `UPDATE_CURRENT_CONFIG`, the CE remap; [`CoreLib::update_current_config`]), `POST_SETUP_NVLINK_PEER {BIT(peer)}`
/// (A :299-306). No status stops it.
fn setup_one<T: CoreTransport>(
    lib: &mut CoreLib,
    t: &mut T,
    d: usize,
    remote: usize,
    peer: u32,
) -> PeerSetup {
    let mut r = PeerSetup::default();
    let links = lib.links_to_peer(d, remote);
    if links == 0 {
        return r;
    }
    r.sent = true;
    let mut b = [0u8; MAX_PARAM_BYTES];
    let n = encode_pre_setup(lib.device(d).layout(), peer, links, false, false, &mut b)
        .unwrap_or(MAX_PARAM_BYTES);
    r.pre = t.control(d, CMD_PRE_SETUP_NVLINK_PEER, &mut b[..n]);
    r.config = lib.update_current_config(t, d);
    let mut b = [0u8; POST_SETUP_NVLINK_PEER_BYTES];
    encode_post_setup(bit(peer), &mut b);
    r.post = t.control(d, CMD_POST_SETUP_NVLINK_PEER, &mut b);
    r
}

/// `kbusCreateP2PMappingForNvlink_GP100` (`kern_bus_gp100.c` A :198-422) for library devices `d0` and `d1` (two
/// GPUs, each with its table) and no requested IDs, as an NV50_P2P construct over NVLink reaches it:
/// 1. each direction's ID ([`PeerTable::nvlink_p2p_peer_id`], A :241, :257), whose error returns; either one missing
///    (a GPU not paired, or not in the library: stock's GPU without KernelNvlink) is `NV_ERR_INVALID_REQUEST`
///    (A :264-267);
/// 2. [`nvlink_add_mapping`]: an existing mapping returns here with `NV_OK` and sends nothing;
/// 3. `ENABLE_NVLINK_PEER {BIT(peer0), 1}` to `d0`, then `{BIT(peer1), 1}` to `d1`, each failure returning
///    (A :383-415);
/// 4. [`setup_one`] on `d0`, then on `d1` (A :419-420), whose statuses are only reported.
///
/// Where stock returns, this returns and leaves what was done (a reservation of step 1, the bookkeeping of step 2) as
/// stock leaves it.
pub fn setup_peer_mapping<T: CoreTransport>(
    lib: &mut CoreLib,
    t: &mut T,
    d0: usize,
    t0: &mut PeerTable,
    d1: usize,
    t1: &mut PeerTable,
) -> PeerReport {
    if d0 == d1 {
        // loopback is not ported (module comment)
        return PeerReport::new(status::NOT_SUPPORTED.0, (INVALID_PEER, INVALID_PEER));
    }
    let both = lib.is_device(d0) && lib.is_device(d1);
    let links = |a, b| if both { lib.links_to_peer(a, b) } else { 0 };
    let (l01, l10) = (links(d0, d1), links(d1, d0));
    let (i0, i1) = if both {
        (lib.device(d0).instance, lib.device(d1).instance)
    } else {
        (0, 0)
    };
    let p0 = match t0.nvlink_p2p_peer_id(i1, l01) {
        Ok(p) => p.unwrap_or(INVALID_PEER),
        Err(st) => return PeerReport::new(st, (INVALID_PEER, INVALID_PEER)),
    };
    let p1 = match t1.nvlink_p2p_peer_id(i0, l10) {
        Ok(p) => p.unwrap_or(INVALID_PEER),
        Err(st) => return PeerReport::new(st, (p0, INVALID_PEER)),
    };
    if p0 == INVALID_PEER || p1 == INVALID_PEER {
        return PeerReport::new(status::INVALID_REQUEST.0, (p0, p1));
    }
    let mut r = PeerReport::new(0, (p0, p1));
    if !nvlink_add_mapping(t0, i0, p0, t1, i1, p1) {
        return r;
    }
    r.created = true;
    for (d, p) in [(d0, p0), (d1, p1)] {
        r.status = enable_peer(t, d, p, true);
        if r.status != 0 {
            return r;
        }
    }
    r.setup[0] = setup_one(lib, t, d0, d1, p0);
    r.setup[1] = setup_one(lib, t, d1, d0, p1);
    r
}

/// `knvlinkRemoveMapping_GA100` (`kernel_nvlink_ga100.c` A :128-198) for peer IDs `peer_mask` on device `d`, not
/// all mappings, not L2: `REMOVE_NVLINK_MAPPING {PEER, peer_mask, 0}`, `knvlinkSyncLinkMasksAndVbiosInfo`, each
/// failure returning, then `knvlinkUpdateCurrentConfig` unconditionally
/// (`PDB_PROP_KNVLINK_CONFIG_REQUIRE_INITIALIZED_LINKS_CHECK` is FALSE on GA102, `g_kernel_nvlink_nvoc.c` A
/// :257-267), whose status is the result.
fn remove_mapping<T: CoreTransport>(lib: &mut CoreLib, t: &mut T, d: usize, peer_mask: u32) -> u32 {
    let mut b = [0u8; REMOVE_NVLINK_MAPPING_BYTES];
    encode_remove_mapping(MAPPING_TYPE_PEER, peer_mask, false, &mut b);
    let st = t.control(d, CMD_REMOVE_NVLINK_MAPPING, &mut b);
    if st != 0 {
        return st;
    }
    let st = lib.sync(t, d);
    if st != 0 {
        return st;
    }
    lib.update_current_config(t, d)
}

/// `_kbusRemoveNvlinkPeerMapping` (`kern_bus_gp100.c` A :437-617) on device `d` (table `tab`) for its ID `peer` to
/// device `remote`: [`nvlink_remove_one`]; when the ID is no longer used, `flush` of `d` and of `remote` (`kbusFlush_HAL
/// (BUS_FLUSH_VIDEO_MEMORY)` on both, A :527-534; `PDB_PROP_KBUS_NVLINK_DECONFIG_HSHUB_ON_NO_MAPPING` is TRUE on GA102),
/// `ENABLE_NVLINK_PEER {BIT(peer), 0}` (A :559-573), [`remove_mapping`] (A :576-590), SYNC (A :596-601) and
/// `knvlinkUpdateCurrentConfig` again (A :603-608). Each failure returns; the last update's status is the result.
fn remove_one<T: CoreTransport, F: FnMut(usize)>(
    lib: &mut CoreLib,
    t: &mut T,
    flush: &mut F,
    d: usize,
    tab: &mut PeerTable,
    remote: (usize, u32),
    peer: u32,
) -> u32 {
    match nvlink_remove_one(tab, remote.1, peer) {
        Err(st) => return st,
        Ok(false) => return 0,
        Ok(true) => {}
    }
    flush(d);
    flush(remote.0);
    let st = enable_peer(t, d, peer, false);
    if st != 0 {
        return st;
    }
    let st = remove_mapping(lib, t, d, bit(peer));
    if st != 0 {
        return st;
    }
    let st = lib.sync(t, d);
    if st != 0 {
        return st;
    }
    lib.update_current_config(t, d)
}

/// `kbusRemoveP2PMappingForNvlink_GP100` (`kern_bus_gp100.c` A :668-725) for the mapping [`setup_peer_mapping`] made
/// between device `d0` (its ID `p0`) and `d1` (`p1`), as an NV50_P2P destruct reaches it:
/// `NV_ERR_INVALID_STATE` unless both are library devices and both tables map the IDs to each other (A :682-686); [`remove_one`] on `d0`, then on
/// `d1` (`NV_ASSERT_OK_OR_RETURN`, A :689-690); then each GPU's ID no longer used by NVLink is unreserved (A :696-722),
/// a failure returning. `flush(d)` is the caller's `kbusFlush_GM107` of device `d` (a BAR0 flush from the CPU in
/// stock; what the GSP route does there is for the kernel change that calls this).
#[allow(clippy::too_many_arguments)]
pub fn remove_peer_mapping<T: CoreTransport, F: FnMut(usize)>(
    lib: &mut CoreLib,
    t: &mut T,
    flush: &mut F,
    d0: usize,
    t0: &mut PeerTable,
    p0: u32,
    d1: usize,
    t1: &mut PeerTable,
    p1: u32,
) -> u32 {
    if d0 == d1 || !lib.is_device(d0) || !lib.is_device(d1) {
        return status::INVALID_STATE.0;
    }
    let (i0, i1) = (lib.device(d0).instance, lib.device(d1).instance);
    if t0.nvlink_mask(i1) & bit(p0) == 0 || t1.nvlink_mask(i0) & bit(p1) == 0 {
        return status::INVALID_STATE.0;
    }
    let st = remove_one(lib, t, flush, d0, t0, (d1, i1), p0);
    if st != 0 {
        return st;
    }
    let st = remove_one(lib, t, flush, d1, t1, (d0, i0), p1);
    if st != 0 {
        return st;
    }
    for (tab, p) in [(t0, p0), (t1, p1)] {
        if tab.nvlink_refs(p) == 0 {
            let st = tab.unreserve(bit(p));
            if st != 0 {
                return st;
            }
        }
    }
    0
}

#[cfg(test)]
#[path = "nvlink_peer_tests.rs"]
mod tests;
