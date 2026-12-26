//! The copy-engine PCE-LCE mapping stock's CPU-RM computes for an Ampere GPU on GSP-RM and sends it with
//! `NV2080_CTRL_CMD_CE_UPDATE_PCE_LCE_MAPPINGS_V2` (`0x20802a0d`): at the CE's StateLoad and, with NVLink, each time
//! `knvlinkUpdateCurrentConfig` runs after a new connection (S8b of the NVLink plan).
//!
//! Stock is open source for all of it (A = open-gpu-kernel-modules 580.178.04, B = 620.85.02; paths under
//! `src/nvidia/src/kernel/gpu/ce/`). GA102-GA107 bind (GEN = `generated/g_kernel_ce_nvoc.c`, A line / B line):
//! `kceGetNvlinkAutoConfigCeValues_GA100` (:482 / :454), `kceGetAutoConfigTableEntry_GV100` (:524 / :496),
//! `kceIsCurrentMaxTopology_GA100` (:503 / :475), `kceGetMappings_GA100` (:599 / :575),
//! `kceMapPceLceForSysmemLinks_GA102` (:715 / :730), `kceMapPceLceForNvlinkPeers_GA100` (:729 / :744),
//! `kceMapAsyncLceDefault_GA100` (:776 / :791), the GA102 LCE masks (:750, :801, :820 / :765, :812, :835), 6 PCEs
//! (`kceGetPce2lceConfigSize1_GA102`, `published/ampere/ga102/dev_ce.h` A :30), 2 GRCEs (`kceGetGrceConfigSize1_TU102`)
//! and the gen4 move as an empty stub (`kceApplyGen4orHigherMapping_b3696a`, :844 / `_d44104` :859). GA100 binds the
//! same functions but its own sysmem, LCE-mask and gen4 ones, 18 PCEs. B's Ampere files differ from A by register
//! names, one assert and a `goto` with the same status; the parameter block of `0x20802a0d` grew with
//! `NV2080_CTRL_MAX_PCES` (32 in A, 64 in B).
//!
//! What is computed on the CPU and what GSP-RM answers ([`top_level_update`]; `kceTopLevelPceLceMappingsUpdate_IMPL`,
//! `kernel_ce.c` A :708-823, B :720-835):
//! 1. `CE_UPDATE_CLASS_DB` (`0x20802a06`): the stubbed CE mask (`kceUpdateClassDB_KERNEL`, A :618-656).
//! 2. `CE_GET_HUB_PCE_MASK_V2` (`0x20802a0e`): the PCEs of FBHUB and of each HSHUB (`kceGetAvailableHubPceMask_IMPL`,
//!    A :860-890).
//! 3. `INTERNAL_NVLINK_HSHUB_GET_SYSMEM_NVLINK_MASK` (`0x20800aab`): sysmem over PCIe or NVLink (GA102 :76-146).
//! 4. per NVLink peer `INTERNAL_HSHUB_GET_HSHUB_ID_FOR_LINKS` (`0x20800a8a`), and `INTERNAL_HSHUB_NEXT_HSHUB_ID`
//!    (`0x20800a8c`) when a hub has no PCE left (`kernel_ce_ga100.c` A :381-441, :737-910).
//! 5. `CE_UPDATE_PCE_LCE_MAPPINGS_V2` with the map, `bUpdateNvlinkPceLce` 1 and shim 0.
//! 6. `CE_UPDATE_CLASS_DB` again.
//!
//! [`get_mappings`] is the algorithm and [`Mapping::take_if_max`] the "largest topology" cache stock keeps
//! (`gpumgrGetSystemNvlinkTopo`/`Update`, `gpu_mgr.c` A :3526-3614). Where stock's C would index past one of its
//! arrays on a malformed GSP-RM reply, this keeps to the arrays: a reply bit at or above the chip's PCE count names
//! no PCE (the rule GA100's boot map, `ga10x_gsp::ga100_pce_lce_map`, had already), a hub id of 32 or more has no
//! PCE, and an FBHUB PCE left without a sysmem LCE is sent as `0xf` (the PCE2LCE field's NONE) rather than
//! `0xffffffff` (stock divergence SD-304).

use super::nvlink_core::{CoreTransport, MAX_INSTANCES, NV_ERR_GENERIC};
use super::nvlink_gsp::Layout;
use crate::le::idx;

/// `NV2080_CTRL_CMD_CE_UPDATE_CLASS_DB` (`ctrl2080ce.h` A :259-265, B :267-273): `NvU32 stubbedCeMask` (out).
pub const CMD_CE_UPDATE_CLASS_DB: u32 = 0x2080_2a06;
pub const CE_UPDATE_CLASS_DB_BYTES: usize = 4;
/// `NV2080_CTRL_CMD_CE_UPDATE_PCE_LCE_MAPPINGS_V2` (A :380-390, B :388-398); its size is [`update_v2_bytes`].
pub use super::ga10x_gsp::CE_UPDATE_PCE_LCE_V2 as CMD_CE_UPDATE_PCE_LCE_MAPPINGS_V2;
/// `NV2080_CTRL_CMD_CE_GET_HUB_PCE_MASK_V2` (A :404-412, B :412-420): `connectingHubPceMasks[32]`, `fbhubPceMask`
/// +0x80, `shimInstance` +0x84; 136 B in both.
pub use super::ga10x_gsp::{
    CE_GET_HUB_PCE_MASK_V2 as CMD_CE_GET_HUB_PCE_MASK_V2, CE_HUB_PCE_V2_BYTES,
};
/// `NV2080_CTRL_CMD_INTERNAL_HSHUB_GET_HSHUB_ID_FOR_LINKS` (`ctrl2080internal.h` A :2232-2240, B :2269-2277):
/// `NvU32 linkMask`, `NvU8 hshubIds[32]` at +4; 36 B.
pub const CMD_HSHUB_GET_HSHUB_ID_FOR_LINKS: u32 = 0x2080_0a8a;
pub const HSHUB_ID_FOR_LINKS_BYTES: usize = 36;
/// `NV2080_CTRL_CMD_INTERNAL_HSHUB_NEXT_HSHUB_ID` (A :2270-2276, B :2307-2313): `NvU8 hshubId` (in and out).
pub const CMD_HSHUB_NEXT_HSHUB_ID: u32 = 0x2080_0a8c;
pub const HSHUB_NEXT_HSHUB_ID_BYTES: usize = 1;
/// `NV2080_CTRL_CMD_INTERNAL_NVLINK_HSHUB_GET_SYSMEM_NVLINK_MASK` (A :5253-5259, B :5362-5368): `NvU32
/// sysmemLinkMask`.
pub const CMD_HSHUB_GET_SYSMEM_NVLINK_MASK: u32 = 0x2080_0aab;
pub const HSHUB_SYSMEM_NVLINK_MASK_BYTES: usize = 4;
/// `NV2080_CTRL_CMD_INTERNAL_CE_GET_PCE_CONFIG_FOR_LCE_TYPE` (`ctrl2080ce.h` A :449-461, B :465-478): `lceType`,
/// `metadataForLceType`, then (out) `numPces`, `numLces`, `supportedPceMask`, `supportedLceMask`, `pcePerHshub`;
/// B adds `multipleLceShimPreference`. 28 B in A, 32 B in B (both export tables). Only the CE's StateLoad sends it
/// ([`state_load`]).
pub const CMD_CE_GET_PCE_CONFIG_FOR_LCE_TYPE: u32 = 0x2080_2a0f;
/// `NV2080_CTRL_CE_LCE_TYPE_DECOMP` (`ctrl2080ce.h` A :416).
pub const LCE_TYPE_DECOMP: u32 = 2;

/// The size of [`CMD_CE_GET_PCE_CONFIG_FOR_LCE_TYPE`]'s block in `layout`.
pub const fn pce_config_bytes(layout: Layout) -> usize {
    match layout {
        Layout::R580 => 28,
        Layout::R620 => 32,
    }
}

/// The controls of [`top_level_update`], in the order it may send them.
pub const COMMANDS: [u32; 6] = [
    CMD_CE_UPDATE_CLASS_DB,
    CMD_CE_GET_HUB_PCE_MASK_V2,
    CMD_HSHUB_GET_SYSMEM_NVLINK_MASK,
    CMD_HSHUB_GET_HSHUB_ID_FOR_LINKS,
    CMD_HSHUB_NEXT_HSHUB_ID,
    CMD_CE_UPDATE_PCE_LCE_MAPPINGS_V2,
];

/// `NV2080_CTRL_MAX_PCES` in A (B has 64; only the parameter block of `0x20802a0d` depends on it,
/// [`update_v2_bytes`]).
pub const MAX_PCES: usize = 32;
/// `NV2080_CTRL_MAX_GRCES` (A and B).
pub const MAX_GRCES: usize = 4;
/// `NV2080_CTRL_CE_MAX_HSHUBS` (A and B).
pub const MAX_HUBS: usize = 32;
/// `NV2080_CTRL_CE_UPDATE_PCE_LCE_MAPPINGS_INVALID_LCE` (`ctrl2080ce.h` A :245), also the PCE2LCE field's
/// `ASSIGNED_LCE_NONE` and the GRCE config's `SHARED_LCE_NONE` (`dev_ce.h`).
pub const INVALID_LCE: u32 = 0xf;
/// `NV_CE_GRCE_CONFIG_SHARED` (bit 30) and `_SHARED_LCE` (3:0) (`dev_ce.h` GA100 :30-32, GA102 :33-35).
const GRCE_SHARED: u32 = 1 << 30;
/// `NV_CE_LCE_MASK_INIT` (`kernel_ce_ga100.c` A :43): what a caller passes for the first set of peer LCEs.
const LCE_MASK_INIT: u32 = u32::MAX;
/// `NV_CE_PCE_STRIDE`, `NV_CE_MIN_PCE_PER_PEER_LINK`, `NV_CE_NUM_DEFAULT_PCES`, `NV_CE_MAX_GRCE` (A :41-53).
const PCE_STRIDE: u32 = 3;
const MIN_PCE_PER_PEER_LINK: u32 = 1;
const NUM_DEFAULT_PCES: u32 = 2;
const MAX_GRCE: usize = 2;
/// `NV_CE_SYS_LCE_ALLOWED_HSPCE_CONFIG` (A :52): the LCE GA100's gen4 move takes to an HSHUB PCE.
const SYS_LCE_ALLOWED_HSPCE: u32 = 0x8;

/// Whether [`state_load`] sends `cmd`.
pub fn is_state_load_command(cmd: u32) -> bool {
    cmd == CMD_CE_GET_PCE_CONFIG_FOR_LCE_TYPE || COMMANDS.contains(&cmd)
}

/// The PCE count of `0x20802a0d`'s block in `layout`, and its size: A 156 B, B 284 B (`ctrl2080ce.h` A :192, B :200).
pub const fn update_v2_pces(layout: Layout) -> usize {
    match layout {
        Layout::R580 => 32,
        Layout::R620 => 64,
    }
}

pub const fn update_v2_bytes(layout: Layout) -> usize {
    update_v2_pces(layout) * 4 + MAX_GRCES * 4 + 12
}

/// The size of each of [`COMMANDS`] and of [`CMD_CE_GET_PCE_CONFIG_FOR_LCE_TYPE`] in `layout` (0 for any other
/// control).
pub const fn param_bytes(layout: Layout, cmd: u32) -> usize {
    match cmd {
        CMD_CE_UPDATE_CLASS_DB => CE_UPDATE_CLASS_DB_BYTES,
        CMD_CE_GET_HUB_PCE_MASK_V2 => CE_HUB_PCE_V2_BYTES,
        CMD_HSHUB_GET_SYSMEM_NVLINK_MASK => HSHUB_SYSMEM_NVLINK_MASK_BYTES,
        CMD_HSHUB_GET_HSHUB_ID_FOR_LINKS => HSHUB_ID_FOR_LINKS_BYTES,
        CMD_HSHUB_NEXT_HSHUB_ID => HSHUB_NEXT_HSHUB_ID_BYTES,
        CMD_CE_UPDATE_PCE_LCE_MAPPINGS_V2 => update_v2_bytes(layout),
        CMD_CE_GET_PCE_CONFIG_FOR_LCE_TYPE => pce_config_bytes(layout),
        _ => 0,
    }
}

/// The largest block [`top_level_update`] needs in its buffer.
pub const MAX_PARAM_BYTES: usize = update_v2_bytes(Layout::R620);

/// The chip-specific HAL picks the algorithm takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Chip {
    /// `kceGetPce2lceConfigSize1`: PCE2LCE registers.
    pub pces: usize,
    /// `kceGetNvlinkPeerSupportedLceMask`: GA100 even async LCEs first, then odd; GA102 LCE 4 only.
    ga100_peer_lces: bool,
    /// `kceApplyGen4orHigherMapping_GA100` (GA100 only; a stub on GA102).
    gen4_move: bool,
}

/// GA100 (`kernel_ce_ga100.c`, `published/ampere/ga100/dev_ce.h` A :27).
pub const GA100: Chip = Chip {
    pces: 18,
    ga100_peer_lces: true,
    gen4_move: true,
};
/// GA102-GA107 (`kernel_ce_ga102.c`, `published/ampere/ga102/dev_ce.h` A :30).
pub const GA10X: Chip = Chip {
    pces: 6,
    ga100_peer_lces: false,
    gen4_move: false,
};

/// `NV_CE_SYS_ALLOWED_LCE_MASK` and `NV_CE_GRCE_ALLOWED_LCE_MASK` (the same in GA100 and GA102, A ga100.c :44-45,
/// ga102.c :33-34).
const SYSMEM_LCES: u32 = 0x0c;
const GRCE_LCES: u32 = 0x03;

impl Chip {
    /// `kceGetNvlinkPeerSupportedLceMask`: GA100 (A ga100.c :976-995) the even async LCEs for the first set
    /// (`peerAvailableLceMask == NV_CE_LCE_MASK_INIT`), else the odd ones, within `NV_CE_MAX_LCE_MASK` 0x3ff; GA102
    /// (ga102.c :168-175) always LCE 4 (0x10 within 0x1f).
    const fn peer_lces(&self, available: u32) -> u32 {
        if !self.ga100_peer_lces {
            0x10 & 0x1f
        } else if available == LCE_MASK_INIT {
            0x5555_5550 & 0x3ff
        } else {
            0xaaaa_aaa0 & 0x3ff
        }
    }

    /// A reply mask with the bits that name a PCE of this chip.
    const fn pce_bits(&self, m: u32) -> u32 {
        if self.pces >= 32 {
            m
        } else {
            m & ((1 << self.pces) - 1)
        }
    }
}

/// `CE_GET_LOWEST_AVAILABLE_IDX` (`kernel_ce_private.h` A :31-32): `0xffffffff` for no bit and for all-ones.
const fn lowest(x: u32) -> u32 {
    if x == 0 || x == u32::MAX {
        u32::MAX
    } else {
        x.trailing_zeros()
    }
}

/// `NVBIT32`, an x86 shift: an index of 32 or more wraps.
const fn bit(i: u32) -> u32 {
    1u32.wrapping_shl(i)
}

/// The PCEs of each hub: `NVLINK_TOPOLOGY_PARAMS.pceAvailableMaskPerConnectingHub` (consumed as PCEs are assigned)
/// and `fbhubPceMask`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HubMasks {
    pub hub: [u32; MAX_HUBS],
    pub fb: u32,
}

impl HubMasks {
    /// No PCE anywhere, from a zero the compiler cannot see: a zeroing store of this size would be a `memset` call,
    /// which the kernel object must not make.
    pub fn empty() -> HubMasks {
        let zero = core::hint::black_box(0u32);
        HubMasks {
            hub: [zero; MAX_HUBS],
            fb: zero,
        }
    }

    /// Back to [`HubMasks::empty`], element by element (no `memset`).
    pub fn clear(&mut self) {
        let zero = core::hint::black_box(0u32);
        for m in self.hub.iter_mut() {
            *m = zero;
        }
        self.fb = zero;
    }

    /// A `CE_GET_HUB_PCE_MASK_V2` answer into `self`, keeping the bits that name a PCE of `chip`; `false` (nothing
    /// stored) when `b` is short.
    pub fn decode(&mut self, b: &[u8], chip: &Chip) -> bool {
        if b.len() < CE_HUB_PCE_V2_BYTES {
            return false;
        }
        for (h, m) in self.hub.iter_mut().enumerate() {
            *m = chip.pce_bits(idx::u32(b, 4 * h));
        }
        self.fb = chip.pce_bits(idx::u32(b, 0x80));
        true
    }

    /// The available PCEs of hub `h` (none past the array).
    fn avail(&self, h: u32) -> u32 {
        self.hub.get(h as usize).copied().unwrap_or(0)
    }

    fn take(&mut self, h: u32, pce: u32) {
        if let Some(m) = self.hub.get_mut(h as usize) {
            *m &= !bit(pce);
        }
    }
}

/// A PCE-LCE map: PCE to LCE, the GRCE configs (register form: `1 << 30 | lce` shared, `0xf` not), and the LCEs to
/// expose. [`Mapping::invalid`] is where `kceGetNvlinkAutoConfigCeValues_GA100`'s local maps start (A ga100.c
/// :167-175); all-zero (`Default`) is a fresh entry of the largest-topology cache stock keeps per GPU
/// (`nvlinkTopologyInfo`, `gpu_mgr.c` A :3526-3614, zero-allocated at attach :1590).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Mapping {
    pub pce_lce: [u32; MAX_PCES],
    pub grce: [u32; MAX_GRCES],
    pub expose: u32,
}

impl Mapping {
    /// Every entry invalid, nothing exposed.
    pub fn invalid() -> Mapping {
        Mapping {
            pce_lce: [INVALID_LCE; MAX_PCES],
            grce: [INVALID_LCE; MAX_GRCES],
            expose: 0,
        }
    }

    /// As the largest-topology cache: `kceIsCurrentMaxTopology_GA100` (A ga100.c :338-367) and the cache update
    /// (:250-276). A new map whose exposed LCEs leave out one the cached map exposes is not taken; any other replaces
    /// the cached one (its first `chip.pces` PCEs and two GRCEs).
    pub fn take_if_max(&mut self, local: &Mapping, chip: &Chip) {
        if self.expose & !local.expose != 0 {
            return;
        }
        for i in 0..chip.pces.min(MAX_PCES) {
            self.pce_lce[i] = local.pce_lce[i];
        }
        for i in 0..MAX_GRCE {
            self.grce[i] = local.grce[i];
        }
        self.expose = local.expose;
    }

    /// `o`'s values, element by element through a value the compiler cannot see (no `memcpy` in the kernel object).
    pub fn copy_from(&mut self, o: &Mapping) {
        let z = core::hint::black_box(0u32);
        for (d, s) in self.pce_lce.iter_mut().zip(o.pce_lce.iter()) {
            *d = *s | z;
        }
        for (d, s) in self.grce.iter_mut().zip(o.grce.iter()) {
            *d = *s | z;
        }
        self.expose = o.expose | z;
    }

    /// Back to a fresh cache entry, element by element (no `memset` in the kernel object).
    pub fn clear(&mut self) {
        let zero = core::hint::black_box(0u32);
        for v in self.pce_lce.iter_mut().chain(self.grce.iter_mut()) {
            *v = zero;
        }
        self.expose = zero;
    }

    /// PCE `i` as `kceGetNvlinkAutoConfigCeValues` returns it (A ga100.c :289-293) and `0x20802a0d` carries it: the
    /// first `chip.pces`, the rest invalid (`kceTopLevelPceLceMappingsUpdate`'s init, kernel_ce.c :721-725).
    pub fn sent_pce(&self, chip: &Chip, i: usize) -> u32 {
        if i < chip.pces {
            self.pce_lce.get(i).copied().unwrap_or(INVALID_LCE)
        } else {
            INVALID_LCE
        }
    }

    /// GRCE `i` likewise (A ga100.c :295-310): GRCE 0 and 1 as `1 << 30 | lce` when shared (the cached value is not
    /// `0xf`), else 0; GRCE 2 and 3 invalid.
    pub fn sent_grce(&self, i: usize) -> u32 {
        match self.grce.get(i) {
            Some(&g) if i < MAX_GRCE && g != INVALID_LCE => GRCE_SHARED | (g & 0xf),
            Some(_) if i < MAX_GRCE => 0,
            _ => INVALID_LCE,
        }
    }

    fn set(&mut self, pce: u32, lce: u32) {
        if let Some(m) = self.pce_lce.get_mut(pce as usize) {
            *m = lce;
        }
    }

    fn get(&self, pce: u32) -> u32 {
        self.pce_lce
            .get(pce as usize)
            .copied()
            .unwrap_or(INVALID_LCE)
    }

    /// Each PCE of `pces` (ascending, `FOR_EACH_INDEX_IN_MASK`) to `lce`.
    fn assign(&mut self, mut pces: u32, lce: u32) {
        while pces != 0 {
            self.set(pces.trailing_zeros(), lce);
            pces &= pces - 1;
        }
    }
}

/// The GSP-RM queries the algorithm makes: the hub masks, the sysmem NVLink mask, and the HSHUB of links. Each gives
/// `None` when refused.
pub trait CeQueries {
    /// `CE_GET_HUB_PCE_MASK_V2` into `out`; `false` (nothing stored) when refused.
    fn hub_pce_masks(&mut self, out: &mut HubMasks) -> bool;
    /// `INTERNAL_NVLINK_HSHUB_GET_SYSMEM_NVLINK_MASK`.
    fn sysmem_link_mask(&mut self) -> Option<u32>;
    /// `INTERNAL_HSHUB_GET_HSHUB_ID_FOR_LINKS`: `hshubIds[]` for `link_mask`.
    fn hshub_ids(&mut self, link_mask: u32) -> Option<[u8; 32]>;
    /// `INTERNAL_HSHUB_NEXT_HSHUB_ID`.
    fn next_hshub(&mut self, id: u8) -> Option<u8>;
}

/// `_ceGetAlgorithmPceIndex` (`kernel_ce_ga100.c` A :381-441): stride by 3 after the first PCE of a hub; if that PCE
/// is not free, the hub's lowest free one; if the hub has none, the next hub GSP-RM names (`NEXT_HSHUB_ID`; its
/// failure keeps the hub) and its lowest free PCE.
fn algorithm_pce_index<Q: CeQueries>(
    hubs: &HubMasks,
    pce: &mut u32,
    first: &mut bool,
    hub: &mut u8,
    q: &mut Q,
) {
    if !*first {
        *pce = pce.wrapping_add(PCE_STRIDE);
    }
    *first = false;
    if bit(*pce) & hubs.avail(u32::from(*hub)) == 0 {
        *pce = lowest(hubs.avail(u32::from(*hub)));
        if bit(*pce) & hubs.avail(u32::from(*hub)) == 0 {
            if let Some(next) = q.next_hshub(*hub) {
                *hub = next;
            }
            // with no PCE here either stock asserts and goes on with this index
            *pce = lowest(hubs.avail(u32::from(*hub)));
        }
    }
}

/// `kceMapPceLceForNvlinkPeers_GA100` (A ga100.c :737-910) for the peers' link masks `peers` (GPU-instance order,
/// `peerLinkMasks`; a zero entry is no peer): each peer one LCE, one PCE per link from the link's HSHUB. `Ok(true)`
/// when some peer got a PCE, `Ok(false)` for `NV_WARN_NOTHING_TO_DO`, `Err(())` when `HSHUB_ID_FOR_LINKS` failed
/// (A :835-838; B :844-848, the same status).
fn map_nvlink_peers<Q: CeQueries>(
    chip: &Chip,
    hubs: &mut HubMasks,
    peers: &[u64],
    q: &mut Q,
    m: &mut Mapping,
) -> Result<bool, ()> {
    let mut available = chip.peer_lces(LCE_MASK_INIT);
    let mut assigned = false;
    // stock's `pceIndex` is set at the first link (its hub differs from the 0xff start)
    let mut pce = 0u32;
    let mut first = false;
    for &peer in peers {
        if peer == 0 {
            continue;
        }
        if available == 0 {
            available = chip.peer_lces(available);
        }
        let lce = lowest(available);
        available &= !bit(lce);
        // `NvU32 peerLinkMask = knvlinkGetLinkMaskToPeer(...)` (A :821; B :823-831, the low 32 bits)
        let links = peer as u32;
        if links == 0 {
            continue;
        }
        let ids = q.hshub_ids(links).ok_or(())?;
        let mut prev = 0xffu8;
        let mut pces = 0u32;
        let mut l = links;
        while l != 0 {
            let link = l.trailing_zeros();
            l &= l - 1;
            let mut hub = ids[link as usize];
            if hub != prev {
                pce = lowest(hubs.avail(u32::from(hub)));
                first = true;
            }
            for _ in 0..MIN_PCE_PER_PEER_LINK {
                algorithm_pce_index(hubs, &mut pce, &mut first, &mut hub, q);
                pces |= bit(pce);
                hubs.take(u32::from(hub), pce);
                prev = hub;
            }
        }
        if pces != 0 {
            assigned = true;
            m.assign(pces, lce);
            m.expose |= bit(lce);
        }
        // the single pass of an externally managed fabric (A :888-891): not on a GA10x without an NVSwitch
    }
    Ok(assigned)
}

/// `kceGetMappings_GA100` (A ga100.c :456-575) with `chip`'s HAL picks: A. sysmem, B. the NVLink peers `peers` (or,
/// with none, the default async LCE on two hub-0 PCEs), C. the GRCEs on the FBHUB PCEs. `gen4` is GA100's number of
/// HSHUBs when its gen4 move applies (`kceIsGenXorHigherSupported_GA100`), `None` otherwise. `hubs` ends with the
/// PCEs left. `m` starts as [`Mapping::invalid`].
pub fn get_mappings<Q: CeQueries>(
    chip: &Chip,
    peers: &[u64],
    gen4: Option<u32>,
    q: &mut Q,
    hubs: &mut HubMasks,
    m: &mut Mapping,
) {
    // `kceGetAvailableHubPceMask` returns before its copy when refused (A kernel_ce.c :874-883): all zero, as
    // `pCurrentTopo` was zeroed (ga100.c :155)
    hubs.clear();
    let _ = q.hub_pce_masks(hubs);

    // A. sysmem (`kceMapPceLceForSysmemLinks_GA102`, ga102.c :76-146; GA100's PCIe branch, ga100.c :617-636): over
    // PCIe the FBHUB PCEs take the sysmem LCEs in turn; over NVLink GA102 assigns nothing; a failed query assigns
    // nothing (its status is not looked at, :515-520)
    if q.sysmem_link_mask() == Some(0) {
        let mut lces = SYSMEM_LCES;
        m.expose |= lces;
        let mut fb = hubs.fb;
        while fb != 0 {
            // an FBHUB PCE past the sysmem LCEs stays NONE (module comment)
            if lces != 0 {
                m.set(fb.trailing_zeros(), lowest(lces));
            }
            fb &= fb - 1;
            lces &= lces.wrapping_sub(1);
        }
    }

    // B. the peers; with none assigned, the default async LCE (`kceMapAsyncLceDefault_GA100`, :913-962)
    if map_nvlink_peers(chip, hubs, peers, q, m) == Ok(false) {
        let lce = lowest(chip.peer_lces(LCE_MASK_INIT));
        let mut pces = 0u32;
        for _ in 0..NUM_DEFAULT_PCES {
            let p = lowest(hubs.avail(0));
            pces |= bit(p);
            hubs.take(0, p);
        }
        m.assign(pces, lce);
        m.expose |= bit(lce);
    }

    // C. the GRCEs (:518-572): each shares the LCE of the next FBHUB PCE if that LCE is exposed, else takes that PCE
    let mut lces = GRCE_LCES;
    m.expose |= lces;
    let mut fb = hubs.fb;
    for g in 0..MAX_GRCE {
        if fb == 0 {
            break;
        }
        let p = lowest(fb);
        fb &= !bit(p);
        let l = m.get(p);
        if bit(l) & m.expose != 0 {
            m.grce[g] = GRCE_SHARED | (l & 0xf);
            if chip.gen4_move {
                if let Some(n) = gen4 {
                    apply_gen4(hubs, m, l, p, n);
                }
            }
        } else {
            let own = lowest(lces);
            m.set(p, own);
            lces &= !bit(own);
            m.grce[g] = INVALID_LCE;
        }
    }
}

/// `kceApplyGen4orHigherMapping_GA100` (A ga100.c :1097-1146): LCE 3 moves from its FBHUB PCE to the lowest free PCE
/// of the first of `num_hshubs` hubs that has one.
fn apply_gen4(hubs: &mut HubMasks, m: &mut Mapping, lce: u32, fb_pce: u32, num_hshubs: u32) {
    if bit(lce) & SYS_LCE_ALLOWED_HSPCE == 0 {
        return;
    }
    for h in 0..num_hshubs.min(MAX_HUBS as u32) {
        if hubs.avail(h) != 0 {
            let p = lowest(hubs.avail(h));
            m.set(p, lce);
            hubs.take(h, p);
            m.set(fb_pce, INVALID_LCE);
            return;
        }
    }
}

/// One row of `NVLINK_CE_AUTO_CONFIG_TABLE`.
struct TableRow {
    sysmem_links: u32,
    max_links_per_peer: u32,
    num_peers: u32,
    symmetric: bool,
    switch: bool,
    pce_lce: [u32; 18],
    grce: [u32; 2],
    expose: u32,
}

/// `nvLinkCeAutoConfigTable_GA100` (A ga100.c :69-79): the default minimal configuration, the only row.
const GA100_TABLE: [TableRow; 1] = [TableRow {
    sysmem_links: 0,
    max_links_per_peer: 0,
    num_peers: 0,
    symmetric: false,
    switch: false,
    pce_lce: [
        0xf, 0xf, 0xf, 0xf, 0xf, 0xf, 0xf, 0xf, 0xf, 0xf, 0xf, 0xf, 0xf, 0xf, 0xf, 0xf, 0x2, 0x3,
    ],
    grce: [0xf, 0xf],
    expose: 0xf,
}];

/// The topology `kceGetNvlinkAutoConfigCeValues_GA100` sums up (A ga100.c :174-215).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Topology {
    pub sysmem_links: u32,
    pub max_links_per_peer: u32,
    pub num_peers: u32,
    pub symmetric: bool,
    pub switch: bool,
}

impl Topology {
    /// From the links to each GPU instance (`knvlinkGetNumLinksToPeer`, KN A :947-963: a popcount of
    /// `peerLinkMasks`), with no sysmem link and no NVSwitch.
    pub fn of_peers(peers: &[u64]) -> Topology {
        let mut t = Topology {
            symmetric: true,
            ..Topology::default()
        };
        for &p in peers {
            let n = p.count_ones();
            if n == 0 {
                continue;
            }
            t.num_peers += 1;
            t.symmetric = t.symmetric && (t.max_links_per_peer == 0 || t.max_links_per_peer == n);
            if n > t.max_links_per_peer {
                t.max_links_per_peer = n;
            }
        }
        t
    }

    /// `kceGetAutoConfigTableEntry_GV100` (`kernel_ce_gv100.c` A :211-238) over [`GA100_TABLE`].
    fn table_entry(&self) -> Option<&'static TableRow> {
        GA100_TABLE.iter().find(|r| {
            r.sysmem_links == self.sysmem_links
                && r.max_links_per_peer == self.max_links_per_peer
                && r.symmetric == self.symmetric
                && r.switch == self.switch
                && (r.num_peers == self.num_peers || self.switch)
        })
    }
}

/// `NV2080_CTRL_CE_UPDATE_PCE_LCE_MAPPINGS_V2_PARAMS` as `kceTopLevelPceLceMappingsUpdate_IMPL` fills it (A kernel_ce.c
/// :771-791) from `m` ([`Mapping::sent_pce`], [`Mapping::sent_grce`]), `bUpdateNvlinkPceLce` 1, `shimInstance` 0.
/// Gives the size; `None` when `out` is short.
pub fn encode_update_v2(layout: Layout, chip: &Chip, m: &Mapping, out: &mut [u8]) -> Option<usize> {
    let n = update_v2_bytes(layout);
    let b = out.get_mut(..n)?;
    idx::zero(b);
    let pces = update_v2_pces(layout);
    for i in 0..pces {
        idx::put_u32(b, 4 * i, m.sent_pce(chip, i));
    }
    let grce = 4 * pces;
    for i in 0..MAX_GRCES {
        idx::put_u32(b, grce + 4 * i, m.sent_grce(i));
    }
    idx::put_u32(b, grce + 4 * MAX_GRCES, m.expose);
    b[grce + 4 * MAX_GRCES + 4] = 1;
    idx::put_u32(b, grce + 4 * MAX_GRCES + 8, 0);
    Some(n)
}

/// What [`top_level_update`] did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CeReport {
    /// `NV_OK` or the status that ended it (`knvlinkUpdateCurrentConfig` returns it, KN A :707-714).
    pub status: u32,
    /// The last `stubbedCeMask` GSP-RM answered.
    pub stubbed: Option<u32>,
    /// The map was sent and accepted.
    pub sent: bool,
    pub expose: u32,
    /// PCE 0..15 as nibbles, for the log.
    pub map: u64,
}

/// GSP-RM of one library device as [`CeQueries`].
struct Gsp<'a, T: CoreTransport> {
    t: &'a mut T,
    d: usize,
    buf: &'a mut [u8],
}

impl<T: CoreTransport> CeQueries for Gsp<'_, T> {
    fn hub_pce_masks(&mut self, out: &mut HubMasks) -> bool {
        let Some(b) = self.buf.get_mut(..CE_HUB_PCE_V2_BYTES) else {
            return false;
        };
        // `params = {0}`, `shimInstance` 0 (A kernel_ce.c :868-869)
        idx::zero(b);
        self.t.control(self.d, CMD_CE_GET_HUB_PCE_MASK_V2, b) == 0 && out.decode(b, &GA10X)
    }

    fn sysmem_link_mask(&mut self) -> Option<u32> {
        let mut b = [0u8; HSHUB_SYSMEM_NVLINK_MASK_BYTES];
        (self
            .t
            .control(self.d, CMD_HSHUB_GET_SYSMEM_NVLINK_MASK, &mut b)
            == 0)
            .then(|| idx::u32(&b, 0))
    }

    fn hshub_ids(&mut self, link_mask: u32) -> Option<[u8; 32]> {
        let mut b = [0u8; HSHUB_ID_FOR_LINKS_BYTES];
        idx::put_u32(&mut b, 0, link_mask);
        if self
            .t
            .control(self.d, CMD_HSHUB_GET_HSHUB_ID_FOR_LINKS, &mut b)
            != 0
        {
            return None;
        }
        Some(core::array::from_fn(|i| b[4 + i]))
    }

    fn next_hshub(&mut self, id: u8) -> Option<u8> {
        let mut b = [id];
        (self.t.control(self.d, CMD_HSHUB_NEXT_HSHUB_ID, &mut b) == 0).then_some(b[0])
    }
}

/// `CE_UPDATE_CLASS_DB` to device `d`: its status, and `stubbedCeMask` when answered.
fn update_class_db<T: CoreTransport>(t: &mut T, d: usize, r: &mut CeReport) -> u32 {
    let mut b = [0u8; CE_UPDATE_CLASS_DB_BYTES];
    let st = t.control(d, CMD_CE_UPDATE_CLASS_DB, &mut b);
    if st == 0 {
        r.stubbed = Some(idx::u32(&b, 0));
    }
    st
}

/// `kceTopLevelPceLceMappingsUpdate_IMPL` (A kernel_ce.c :708-823) for a GA10x GPU, library device `d`, with stock's
/// defaults (auto-config on, silicon, KernelNvlink present and not forced, no NVSwitch, no sysmem link): the class DB,
/// `kceGetNvlinkAutoConfigCeValues_GA100` over `peers` (each GPU instance's `peerLinkMasks`), the map, the class DB
/// again. `cache` is the GPU's largest-topology [`Mapping`]; `buf` holds the larger blocks ([`MAX_PARAM_BYTES`]).
/// The first failing status of a class-DB sync or of the map ends it; the queries' failures are not looked at, as
/// stock.
pub fn top_level_update<T: CoreTransport>(
    t: &mut T,
    d: usize,
    layout: Layout,
    peers: &[u64; MAX_INSTANCES],
    cache: &mut Mapping,
    buf: &mut [u8],
) -> CeReport {
    let mut r = CeReport::default();
    r.status = update_class_db(t, d, &mut r);
    if r.status != 0 {
        return r;
    }
    let chip = &GA10X;
    let topo = Topology::of_peers(peers);
    let mut local = Mapping::invalid();
    if let Some(row) = topo.table_entry() {
        for i in 0..chip.pces {
            local.pce_lce[i] = row.pce_lce[i];
        }
        for i in 0..MAX_GRCE {
            local.grce[i] = row.grce[i];
        }
        local.expose = row.expose;
    } else {
        let mut hubs = HubMasks::empty();
        let mut q = Gsp {
            t: &mut *t,
            d,
            buf: &mut *buf,
        };
        get_mappings(chip, peers, None, &mut q, &mut hubs, &mut local);
    }
    cache.take_if_max(&local, chip);
    r.expose = cache.expose;
    for i in 0..16 {
        r.map |= u64::from(cache.sent_pce(chip, i) & 0xf) << (4 * i);
    }
    let Some(n) = encode_update_v2(layout, chip, cache, buf) else {
        r.status = NV_ERR_GENERIC;
        return r;
    };
    r.status = t.control(d, CMD_CE_UPDATE_PCE_LCE_MAPPINGS_V2, &mut buf[..n]);
    if r.status != 0 {
        return r;
    }
    r.sent = true;
    r.status = update_class_db(t, d, &mut r);
    r
}

/// What [`state_load`] did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StateLoadReport {
    /// The status of the decompression PCE query (`NV_OK`, or the status that ended the StateLoad).
    pub config_status: u32,
    /// Its `supportedPceMask`, stock's `decompPceMask`.
    pub decomp_pce_mask: u32,
    /// The remap, when the query was answered.
    pub ce: CeReport,
}

/// `kceStateLoad_GP100` (`arch/pascal/kernel_ce_gp100.c` A :32-96, B :32-98) for the CE that owns the shim of a GA10x
/// GPU on GSP-RM (one per GPU: every CE has shim 0, and the first to load owns it), device `d` of `t`:
/// `kceGetPceConfigForLceType(DECOMP)` (`kernel_ce.c` A :977-1034), whose failure ends the StateLoad, then
/// [`top_level_update`] with no NVLink peer. `cache` is the GPU's largest-topology [`Mapping`], empty at the first
/// load; `buf` holds [`MAX_PARAM_BYTES`].
pub fn state_load<T: CoreTransport>(
    t: &mut T,
    d: usize,
    layout: Layout,
    cache: &mut Mapping,
    buf: &mut [u8],
) -> StateLoadReport {
    let mut r = StateLoadReport::default();
    let n = pce_config_bytes(layout);
    let Some(b) = buf.get_mut(..n) else {
        r.config_status = NV_ERR_GENERIC;
        return r;
    };
    // `portMemSet` of the block; `metadataForLceType` stays 0 for DECOMP (only the PCIe types fill it)
    idx::zero(b);
    idx::put_u32(b, 0, LCE_TYPE_DECOMP);
    r.config_status = t.control(d, CMD_CE_GET_PCE_CONFIG_FOR_LCE_TYPE, b);
    if r.config_status != 0 {
        return r;
    }
    r.decomp_pce_mask = idx::u32(b, 16);
    r.ce = top_level_update(t, d, layout, &[0; MAX_INSTANCES], cache, buf);
    r
}

#[cfg(test)]
#[path = "nvlink_ce_tests.rs"]
mod tests;
