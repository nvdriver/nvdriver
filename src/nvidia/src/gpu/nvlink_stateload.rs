//! Stock's KernelNvlink StatePreInit and StateLoad for a GA10x on GSP-RM (`ga10x_nvlink=stateload` and `train`; S3
//! of the NVLink plan): every control CPU-RM sends GSP-RM there, in stock's order and with stock's parameters, and the
//! CPU-side masks it keeps.
//!
//! Stock is open source for all of it (A = open-gpu-kernel-modules 580.178.04, B = 620.85.02; KS =
//! `src/nvidia/src/kernel/gpu/nvlink/kernel_nvlinkstate.c`, KN = `.../kernel_nvlink.c`, GEN =
//! `generated/g_kernel_nvlink_nvoc.c`). Every control goes through `knvlinkExecGspRmRpc` (KN A :2635, B :3958) on
//! GSP-RM's internal client and subdevice, but `NV0000_CTRL_CMD_SYSTEM_SYNC_EXTERNAL_FABRIC_MGMT`, which goes to the
//! internal client itself (`sysSyncExternalFabricMgmtWAR_IMPL`, `src/kernel/core/system.c` A :821-839).
//!
//! The GA102 picks of the HALs StateLoad calls (GEN A / B): `PoweredUpForD3` a `NV_FALSE` stub (:699 / :739),
//! `IsAliSupported` an `NV_OK` stub, so ALI stays off (:710 / :750), `ProgramLinkSpeed_GV100` (:679 / :719),
//! `OverrideConfig_GA100` (:580 / :620), `FilterBridgeLinks_TU102` (:591 / :631), the dump, post-scheduling and
//! RBM-mode hooks stubs (:760, :837, :825 / :804, :896, :884), `kbusCheckFlaSupportedAndInit_ac1694` (`NV_OK`,
//! `g_kern_bus_nvoc.c` A :1152).
//!
//! The sequence ([`run`]; A line / B line of KS unless said otherwise):
//!
//! | # | Step | Control |
//! |---|---|---|
//! | 0 | StatePreInit: `knvlinkRemoveMissingIoctrlObjects` copies the device info again (:319 / :394) | `GET_NVLINK_DEVICE_INFO` `0x20800a87` |
//! | 1 | SYNC (:374 / :450; `knvlinkSyncLinkMasksAndVbiosInfo_IMPL`, KN A :1552-1607, B :1685-1747) | `0x20803039` |
//! | 2 | VBIOS and regkey filter (`_knvlinkFilterDiscoveredLinks`, :76-104 / :79-135) | – |
//! | 3 | `knvlinkCoreAddDevice` (:415 / :491) | – |
//! | 4 | `knvlinkProcessInitDisabledLinks_IMPL` (:436 / :512; KN A :2120-2162, B :2418-2446) | `0x2080303b` |
//! | 5 | discovered &= ~initDisabled; connected = discovered; initialized = 0 (:444-450 / :520-534) | – |
//! | 6 | SYNC (:453 / :537) | `0x20803039` |
//! | 7 | `knvlinkProgramLinkSpeed_GV100` (:467 / :551; `kernel_nvlink_gv100.c` A :425-455, B :418-448) | `0x20800a8f` |
//! | 8 | no discovered link: StateLoad ends with `NV_OK` (:478 / :562) | – |
//! | 9 | `knvlinkOverrideConfig_GA100`: no forced configuration on silicon (`kernel_nvlink_ga100.c` A :71-80) | – |
//! | 10 | enabled = discovered (:511 / :594) | – |
//! | 11 | `knvlinkFilterBridgeLinks_TU102` (:515 / :598; `kernel_nvlink_tu102.c` A :41-104), status ignored | `0x20803039` |
//! | 12 | disconnected = enabled; `knvlinkCoreAddLink` per enabled link (:518-535 / :601-618) | – |
//! | 13 | ENABLE_LINKS, no parameters (:546 / :629) | `0x2080303a` |
//! | 14 | `knvlinkDetectNvswitchProxy_IMPL` (:562 / :645; KN A :1334-1420, B :1461-1550) | `0x20800a90` (and `0x20800aae` if every enabled link is active) |
//! | 15 | `sysSyncExternalFabricMgmtWAR` (:583 / :666) | `0x13c` |
//! | 16 | `_knvlinkProcessSysmemLinks`, x86 path (:595 / :678; KS A :1259-1378, B :1387-1510) | `0x20800a64` |
//!
//! Inputs stock takes from elsewhere, and their values on a GeForce GA10x on Linux with no hypervisor, NVSwitch or
//! fabric manager and none of the registry keys set (each one's default path):
//! - KernelNvlink's masks start at zero: NVOC zeroes the object and `knvlinkApplyRegkeyOverrides_IMPL`
//!   (`kernel_nvlinkoverrides.c` A :52-63) zeroes `vbiosDisabledLinkMask`, `regkeyDisabledLinksMask` and
//!   `registryLinkMask` (`bRegistryLinkOverride` false). So the first SYNC sends connected, bridge-sensable and bridged
//!   as 0, and the regkey filter removes nothing.
//! - `PROCESS_INIT_DISABLED_LINKS`: A sends the links `gpumgrGetGpuInitDisabledNvlinks` gives (`gpu_mgr.c` A
//!   :3765-3790), which only `NV0000_CTRL_CMD_GPU_DISABLE_NVLINK_INIT` from a privileged client sets (A :3710-3750,
//!   `client_resource.c` A :5280-5304; the probed-GPU entry is zeroed at :289), so zero, with `bSkipHwNvlinkDisable`
//!   0; B sends zero parameters (B KN :2427). Both send 32 zero bytes.
//! - `PROGRAM_LINK_SPEED`: `osGetPlatformNvlinkLinerate` is `NV_ERR_NOT_SUPPORTED` on Linux
//!   (`arch/nvalloc/unix/src/osnvlink.c` A :775-783), so `bPlatformLinerateDefined` is 0.
//! - `OverrideConfig_GA100` reads chiplib overrides through `gpuSimEscapeRead` (`osnvlink.c` A :727-760), which fails on
//!   silicon: no `PROCESS_FORCED_CONFIGS` (`0x20800a95`).
//! - DetectNvswitchProxy: no NVSwitch (`_sysNvSwitchDetection`, `system.c` A :511-525), no fabric manager.
//! - `bExternalFabricMgmt` is `PDB_PROP_SYS_FABRIC_IS_EXTERNALLY_MANAGED`: set only by the `RmExternalFabricMgmt`
//!   registry key (`system.c` A :450-473), by an NVSwitch, or by a proxy found in step 14 (KS A :568-576).
//! - Sysmem links: the GPU is not forced-config and is silicon, so no `UPDATE_CURRENT_CONFIG`; no chiplib connection, so
//!   no post-setup; no link to the system yet, so no ATS (KS A :1301-1373).
//! - `knvlinkSetPowerFeatures_IMPL` (KN A :1296-1325) changes nothing for NVLink 3.x: `PDB_PROP_KNVLINK_L2_POWER_STATE_
//!   ENABLED` stays false (it is not in GEN's property table, so NVOC's zero), and with it every L2 path of StateLoad
//!   and StatePostUnload is off.
//!
//! Status handling, as stock: a failed SYNC (1, 6), `PROCESS_INIT_DISABLED_LINKS`, `PROGRAM_LINK_SPEED`, registration,
//! `ENABLE_LINKS`, `0x13c` or `PROGRAM_BUFFERREADY` ends StateLoad with that status; the bridge filter's SYNC (11),
//! `ARE_LINKS_TRAINED` and the fabric-address query are not checked. The SYNC answer is copied whatever the status
//! (KN A :1588-1604).
//!
//! What this does not do as stock does: stock divergence SD-303 (a failed StateLoad leaves NVLink absent instead of
//! failing the GPU's load; `platformLineRate`; the CPU-only steps; the external-fabric property per GPU).
//!
//! Unload: stock's StateUnload and StatePostUnload send GSP-RM no NVLink control on such a GPU (KS A :834-995:
//! `kbusDestroyFla_d44104` is a stub, no NVSwitch, `PDB_PROP_KNVLINK_LANE_SHUTDOWN_ON_UNLOAD` is set only by the
//! `RMNvlinkForceLaneshutdown` key or a drain-state client, `kernel_nvlinkoverrides.c` A :243-252, `client_resource.c` A
//! :4700-4712); `_knvlinkPurgeState` (:1005-1110) only drops CPU-side state. GSP-RM itself is unloaded
//! (`UNLOADING_GUEST_DRIVER`) and reset with the driver.

use super::nvlink_core::{
    self as core_lib, CoreLib, CoreTransport, DeviceId, OneGpu, RegisterError,
};
use super::nvlink_gsp::{self as gsp, Layout, LinkMask, ProbeLog, ProbeTransport};
use super::nvlink_gsp_ctrl::{self as ctrl, KernelNvlinkLite};
use crate::le;

/// `NV2080_CTRL_CMD_NVLINK_SYNC_LINK_MASKS_AND_VBIOS_INFO` (`ctrl2080nvlink.h` A :2305, B :2370).
pub const CMD_SYNC_LINK_MASKS_AND_VBIOS_INFO: u32 = 0x2080_3039;
/// `NV2080_CTRL_CMD_NVLINK_ENABLE_LINKS`: no parameters (A :2314, B :2379).
pub const CMD_ENABLE_LINKS: u32 = 0x2080_303a;
/// `NV2080_CTRL_CMD_NVLINK_PROCESS_INIT_DISABLED_LINKS` (A :2339, B :2401).
pub const CMD_PROCESS_INIT_DISABLED_LINKS: u32 = 0x2080_303b;
/// `NV2080_CTRL_CMD_INTERNAL_NVLINK_PROGRAM_LINK_SPEED` (`ctrl2080internal.h` A :5035, B :5121).
pub const CMD_PROGRAM_LINK_SPEED: u32 = 0x2080_0a8f;
/// `NV2080_CTRL_CMD_INTERNAL_NVLINK_PROGRAM_BUFFERREADY` (`ctrl2080internal.h` A :4791, B :4861).
pub const CMD_PROGRAM_BUFFERREADY: u32 = 0x2080_0a64;
/// `NV2080_CTRL_CMD_INTERNAL_NVLINK_GET_SET_NVSWITCH_FABRIC_ADDR` (`ctrl2080internal.h` A :2323, B :2369).
pub const CMD_GET_SET_NVSWITCH_FABRIC_ADDR: u32 = 0x2080_0aae;
/// `NV0000_CTRL_CMD_SYSTEM_SYNC_EXTERNAL_FABRIC_MGMT` (`ctrl0000system.h` A :2339, B :2348).
pub const CMD_SYNC_EXTERNAL_FABRIC_MGMT: u32 = 0x0000_013c;

/// `NVLINK_INVALID_FABRIC_ADDR` (`g_kernel_nvlink_nvoc.h` A :134).
pub const INVALID_FABRIC_ADDR: u64 = u64::MAX;
/// `NV2080_CTRL_INTERNAL_NVLINK_PROGRAM_BUFFERREADY_FLAGS_SET` (`ctrl2080internal.h` A :4768).
pub const BUFFERREADY_FLAGS_SET: u32 = 0;

/// Every control of [`run`]: its transport refuses any other.
pub const COMMANDS: [u32; 9] = [
    gsp::CMD_GET_NVLINK_DEVICE_INFO,
    CMD_SYNC_LINK_MASKS_AND_VBIOS_INFO,
    CMD_PROCESS_INIT_DISABLED_LINKS,
    CMD_PROGRAM_LINK_SPEED,
    CMD_ENABLE_LINKS,
    gsp::CMD_ARE_LINKS_TRAINED,
    CMD_GET_SET_NVSWITCH_FABRIC_ADDR,
    CMD_SYNC_EXTERNAL_FABRIC_MGMT,
    CMD_PROGRAM_BUFFERREADY,
];

/// Whether `cmd` is one of [`COMMANDS`].
pub fn is_stateload_command(cmd: u32) -> bool {
    COMMANDS.contains(&cmd)
}

/// Whether `cmd` goes to the internal client itself rather than its subdevice: the `NV0000` (root) controls.
pub const fn targets_client(cmd: u32) -> bool {
    cmd >> 16 == 0
}

/// Field offsets of `NV2080_CTRL_NVLINK_SYNC_LINK_MASKS_AND_VBIOS_INFO_PARAMS` from a C `offsetof` probe compiled from
/// each tree's `ctrl2080nvlink.h` (A :2286-2303, 176 B; B :2351-2368, 224 B). Each `*_mask` is a
/// `NV2080_CTRL_NVLINK_LINK_MASK` (`lenMasks`, then the words at +8).
struct Sync {
    bytes: usize,
    connected: usize,
    connected_mask: usize,
    bridge_sensable: usize,
    bridge_sensable_mask: usize,
    bridged: usize,
    bridged_mask: usize,
    init_disabled: usize,
    init_disabled_mask: usize,
    vbios_disabled: usize,
    vbios_disabled_mask: usize,
    /// A's `NvU32 initializedLinks`, which A ORs in (KN A :1594-1597). B swapped the types: its `initializedLinks` is
    /// the mask and the `NvU32 initializedLinkMasks` at 216 is not read (B KN :1730-1733).
    initialized: Option<usize>,
    initialized_mask: usize,
    training_at_load: usize,
    safe_mode_at_load: usize,
}

const SYNC_R580: Sync = Sync {
    bytes: 176,
    connected: 24,
    connected_mask: 32,
    bridge_sensable: 48,
    bridge_sensable_mask: 56,
    bridged: 72,
    bridged_mask: 80,
    init_disabled: 96,
    init_disabled_mask: 104,
    vbios_disabled: 120,
    vbios_disabled_mask: 128,
    initialized: Some(144),
    initialized_mask: 152,
    training_at_load: 168,
    safe_mode_at_load: 169,
};

const SYNC_R620: Sync = Sync {
    bytes: 224,
    connected: 32,
    connected_mask: 40,
    bridge_sensable: 64,
    bridge_sensable_mask: 72,
    bridged: 96,
    bridged_mask: 104,
    init_disabled: 128,
    init_disabled_mask: 136,
    vbios_disabled: 160,
    vbios_disabled_mask: 168,
    initialized: None,
    initialized_mask: 192,
    training_at_load: 220,
    safe_mode_at_load: 221,
};

/// `discoveredLinks` (`NvU64`) and `discoveredLinkMasks` (the mask), the same in A and B.
const SYNC_DISCOVERED: usize = 0;
const SYNC_DISCOVERED_MASK: usize = 8;

/// `NV2080_CTRL_NVLINK_PROCESS_INIT_DISABLED_LINKS_PARAMS`: 32 B in A (`initDisabledLinksMask`,
/// `initDisabledLinks` at 8, `bSkipHwNvlinkDisable` at 24) and in B (no `bSkipHwNvlinkDisable`).
pub const INIT_DISABLED_BYTES: usize = 32;
const INIT_DISABLED_MASK: usize = 8;
/// `NV2080_CTRL_INTERNAL_NVLINK_PROGRAM_LINK_SPEED_PARAMS`: `bPlatformLinerateDefined`, `platformLineRate` at 4,
/// `nvlinkLinkSpeed` at 8; 12 B in A and B.
pub const LINK_SPEED_BYTES: usize = 12;
/// `NV2080_CTRL_INTERNAL_NVLINK_PROGRAM_BUFFERREADY_PARAMS`: `flags`, `bSysmem` at 4, `peerLinkMask` at 8; 16 B.
pub const BUFFERREADY_BYTES: usize = 16;
/// `NV2080_CTRL_INTERNAL_NVLINK_GET_SET_NVSWITCH_FABRIC_ADDR_PARAMS`: `bGet`, `addr` at 8; 16 B.
pub const FABRIC_ADDR_BYTES: usize = 16;
/// `NV0000_CTRL_CMD_SYSTEM_SYNC_EXTERNAL_FABRIC_MGMT_PARAMS`: one `NvBool`.
pub const EXTERNAL_FABRIC_MGMT_BYTES: usize = 1;

const fn sync_of(layout: Layout) -> &'static Sync {
    match layout {
        Layout::R580 => &SYNC_R580,
        Layout::R620 => &SYNC_R620,
    }
}

/// Words of `NV2080_CTRL_NVLINK_LINK_MASK.masks` (`ctrl2080nvlink_common.h` A :37-42, B :38-43).
const fn mask_words(layout: Layout) -> usize {
    match layout {
        Layout::R580 => 1,
        Layout::R620 => 2,
    }
}

/// The parameter size of `cmd` in `layout` (0 for `ENABLE_LINKS`, which has none, and for a control not in
/// [`COMMANDS`]).
pub const fn param_bytes(layout: Layout, cmd: u32) -> usize {
    match cmd {
        CMD_SYNC_LINK_MASKS_AND_VBIOS_INFO => sync_of(layout).bytes,
        CMD_PROCESS_INIT_DISABLED_LINKS => INIT_DISABLED_BYTES,
        CMD_PROGRAM_LINK_SPEED => LINK_SPEED_BYTES,
        CMD_PROGRAM_BUFFERREADY => BUFFERREADY_BYTES,
        CMD_GET_SET_NVSWITCH_FABRIC_ADDR => FABRIC_ADDR_BYTES,
        CMD_SYNC_EXTERNAL_FABRIC_MGMT => EXTERNAL_FABRIC_MGMT_BYTES,
        _ => layout.param_bytes(cmd),
    }
}

/// The scratch [`run`] needs: its largest block, `GET_NVLINK_DEVICE_INFO`'s.
pub const fn scratch_bytes(layout: Layout) -> usize {
    layout.param_bytes(gsp::CMD_GET_NVLINK_DEVICE_INFO)
}

/// The layout of the booted GSP-RM firmware when its export table gives every control of [`COMMANDS`] that layout's
/// size; else `None`, and nothing of StateLoad is sent.
pub fn for_firmware(gmc: bool) -> Option<Layout> {
    Layout::for_firmware_of(gmc, &COMMANDS, param_bytes)
}

/// The masks of a SYNC request: KernelNvlink's at the time (KN A :1565-1577, B :1697-1714).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SyncIn {
    pub discovered: LinkMask,
    pub connected: LinkMask,
    pub bridge_sensable: LinkMask,
    pub bridged: u32,
}

/// SYNC (`0x20803039`). A fills each mask with `lenMasks` 1 and word 0 (KN A :1570-1577); B converts each bit vector
/// whole (`lenMasks` = the array length, `bitvector_nvlink.c` B :79-126) but writes `bridgedLinkMasks` with
/// `lenMasks` 1 (B KN :1713-1714). The scalars are the low 64 (`NvU64`) or 32 (`NvU32`) links. Gives the size.
pub fn encode_sync(layout: Layout, m: &SyncIn, out: &mut [u8]) -> Option<usize> {
    let o = sync_of(layout);
    let b = out.get_mut(..o.bytes)?;
    le::idx::zero(b);
    let words = mask_words(layout);
    le::idx::put_u64(b, SYNC_DISCOVERED, m.discovered.0[0]);
    gsp::put_link_mask(b, SYNC_DISCOVERED_MASK, words, m.discovered);
    le::idx::put_u32(b, o.connected, m.connected.0[0] as u32);
    gsp::put_link_mask(b, o.connected_mask, words, m.connected);
    le::idx::put_u64(b, o.bridge_sensable, m.bridge_sensable.0[0]);
    gsp::put_link_mask(b, o.bridge_sensable_mask, words, m.bridge_sensable);
    le::idx::put_u32(b, o.bridged, m.bridged);
    gsp::put_link_mask(b, o.bridged_mask, 1, LinkMask([u64::from(m.bridged), 0]));
    Some(o.bytes)
}

/// The words of the `NV2080_CTRL_NVLINK_LINK_MASK` at `off`, every one whatever `lenMasks` says, as stock's
/// `convertLinkMasksToBitVector` reads them (`common_nvlinkapi.c` A :1078-1110, `bitvector_nvlink.c` B :132-170).
fn all_words(b: &[u8], off: usize, words: usize) -> LinkMask {
    let mut m = LinkMask::default();
    for (w, word) in m.0.iter_mut().enumerate().take(words) {
        *word = le::u64(b, off + 8 + 8 * w);
    }
    m
}

fn or(a: LinkMask, lo: u64) -> LinkMask {
    LinkMask([a.0[0] | lo, a.0[1]])
}

/// The request of a SYNC block, for the tests' simulated GSP-RM.
pub fn sync_request(layout: Layout, buf: &[u8]) -> Option<SyncIn> {
    let o = sync_of(layout);
    let b = buf.get(..o.bytes)?;
    let words = mask_words(layout);
    Some(SyncIn {
        discovered: all_words(b, SYNC_DISCOVERED_MASK, words),
        connected: all_words(b, o.connected_mask, words),
        bridge_sensable: all_words(b, o.bridge_sensable_mask, words),
        bridged: le::u32(b, o.bridged),
    })
}

/// What CPU-RM keeps of a SYNC answer (KN A :1589-1604, B :1726-1744).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SyncOut {
    /// `vbiosDisabledLinkMask | vbiosDisabledLinks` (an `NvU64` in A, a bit vector in B).
    pub vbios_disabled: LinkMask,
    /// A: `initializedLinks | initializedLinkMasks`; B: `initializedLinks` (the mask) alone.
    pub initialized: LinkMask,
    /// `initDisabledLinksMask | initDisabledLinks`, kept as KernelNvlink's `NvU32`.
    pub init_disabled: u32,
    pub training_at_load: bool,
    pub safe_mode_at_load: bool,
}

pub fn decode_sync(layout: Layout, buf: &[u8]) -> Option<SyncOut> {
    let o = sync_of(layout);
    let b = buf.get(..o.bytes)?;
    let words = mask_words(layout);
    let initialized = all_words(b, o.initialized_mask, words);
    Some(SyncOut {
        vbios_disabled: or(
            all_words(b, o.vbios_disabled_mask, words),
            le::u64(b, o.vbios_disabled),
        ),
        initialized: match o.initialized {
            Some(off) => or(initialized, u64::from(le::u32(b, off))),
            None => initialized,
        },
        init_disabled: (all_words(b, o.init_disabled_mask, words).0[0]
            | u64::from(le::u32(b, o.init_disabled))) as u32,
        training_at_load: b[o.training_at_load] != 0,
        safe_mode_at_load: b[o.safe_mode_at_load] != 0,
    })
}

/// Writes a SYNC answer, for the tests' simulated GSP-RM.
pub fn encode_sync_reply(layout: Layout, a: &SyncOut, out: &mut [u8]) -> Option<()> {
    let o = sync_of(layout);
    let b = out.get_mut(..o.bytes)?;
    let words = mask_words(layout);
    gsp::put_link_mask(b, o.vbios_disabled_mask, words, a.vbios_disabled);
    gsp::put_link_mask(b, o.initialized_mask, words, a.initialized);
    gsp::put_link_mask(
        b,
        o.init_disabled_mask,
        words,
        LinkMask([u64::from(a.init_disabled), 0]),
    );
    b[o.training_at_load] = u8::from(a.training_at_load);
    b[o.safe_mode_at_load] = u8::from(a.safe_mode_at_load);
    Some(())
}

/// `PROCESS_INIT_DISABLED_LINKS` (`0x2080303b`) as A and B send it here: 32 zero bytes (module comment).
pub fn encode_init_disabled(out: &mut [u8]) -> Option<usize> {
    le::idx::zero(out.get_mut(..INIT_DISABLED_BYTES)?);
    Some(INIT_DISABLED_BYTES)
}

/// `initDisabledLinks` of the answer, kept as the `NvU32` `initDisabledLinksMask` (KN A :2150-2160, B :2436-2443:
/// the mask alone, every word).
pub fn decode_init_disabled(layout: Layout, buf: &[u8]) -> Option<u32> {
    let b = buf.get(..INIT_DISABLED_BYTES)?;
    Some(all_words(b, INIT_DISABLED_MASK, mask_words(layout)).0[0] as u32)
}

/// `PROGRAM_LINK_SPEED` (`0x20800a8f`) with `bPlatformLinerateDefined` 0 and `platformLineRate` 0 (stock divergence
/// SD-303: stock passes its uninitialised local, `kernel_nvlink_gv100.c` A :432, :441).
pub fn encode_link_speed(out: &mut [u8]) -> Option<usize> {
    le::idx::zero(out.get_mut(..LINK_SPEED_BYTES)?);
    Some(LINK_SPEED_BYTES)
}

/// `nvlinkLinkSpeed` of the answer (`kernel_nvlink_gv100.c` A :453).
pub fn decode_link_speed(buf: &[u8]) -> Option<u32> {
    Some(le::u32(buf.get(..LINK_SPEED_BYTES)?, 8))
}

/// `PROGRAM_BUFFERREADY` (`0x20800a64`) for the sysmem links: `flags` SET, `bSysmem` true, no peer links (KS A
/// :1330-1334).
pub fn encode_bufferready(out: &mut [u8]) -> Option<usize> {
    let b = out.get_mut(..BUFFERREADY_BYTES)?;
    le::idx::zero(b);
    le::idx::put_u32(b, 0, BUFFERREADY_FLAGS_SET);
    b[4] = 1;
    Some(BUFFERREADY_BYTES)
}

/// `GET_SET_NVSWITCH_FABRIC_ADDR` (`0x20800aae`) as a get: `bGet` true, `addr` invalid (KN A :1390-1394).
pub fn encode_fabric_addr_get(out: &mut [u8]) -> Option<usize> {
    let b = out.get_mut(..FABRIC_ADDR_BYTES)?;
    le::idx::zero(b);
    b[0] = 1;
    le::idx::put_u64(b, 8, INVALID_FABRIC_ADDR);
    Some(FABRIC_ADDR_BYTES)
}

/// `addr` of the answer.
pub fn decode_fabric_addr(buf: &[u8]) -> Option<u64> {
    Some(le::u64(buf.get(..FABRIC_ADDR_BYTES)?, 8))
}

/// What StatePreInit and StateLoad left, for the caller, the log and the tests.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Report {
    /// StateLoad returned `NV_OK`: every step ran, or it ended at step 8 with no discovered link.
    pub completed: bool,
    /// StateLoad's status: `NV_OK`, or the RM status of the step that ended it (`NV_ERR_GENERIC` for a block that was
    /// not copied back whole, or for a registration the port refuses).
    pub status: u32,
    /// The control whose failure ended it; 0 for none, or for a registration refused.
    pub failed_cmd: u32,
    /// The first transport error (an errno): nothing was sent after it.
    pub transport_error: Option<i32>,
    pub register_error: Option<RegisterError>,
    /// Controls sent, and of them answered with a status other than `NV_OK` or not copied back whole.
    pub sent: u32,
    pub failed: u32,
    /// The last SYNC answer kept.
    pub sync: SyncOut,
    /// KernelNvlink's `connectedLinksMask` after the bridge filter (step 11): what its next SYNC sends.
    pub connected: LinkMask,
    /// `PROCESS_INIT_DISABLED_LINKS`' answer.
    pub init_disabled: u32,
    pub link_speed: u32,
    /// DetectNvswitchProxy's `ARE_LINKS_TRAINED`: answered, and the links of those asked about (the enabled links; in
    /// A the low 32) answered active.
    pub trained_answered: bool,
    pub trained: LinkMask,
    /// `fabricBaseAddr` and `bNvswitchProxy`.
    pub fabric_base_addr: u64,
    pub nvswitch_proxy: bool,
    /// What `0x13c` sent.
    pub external_fabric_mgmt: bool,
}

enum Sent {
    Ok,
    Failed(u32),
    Stop,
}

/// The transport (the core library's one-GPU adapter: it counts and stops at the first transport error), the log and
/// the report of one run.
struct Ctx<'a, T: ProbeTransport, L: ProbeLog> {
    t: OneGpu<'a, T, fn(u32)>,
    log: &'a mut L,
    r: Report,
}

impl<T: ProbeTransport, L: ProbeLog> Ctx<'_, T, L> {
    /// Sends one control. A transport error is the last control sent; an RM error, or a block not copied back
    /// whole, is logged and given to the step, which decides as stock does.
    fn send(&mut self, cmd: u32, params: &mut [u8]) -> Sent {
        let st = self.t.control(0, cmd, params);
        self.r.sent = self.t.sent();
        self.r.failed = self.t.failed();
        if let Some(e) = self.t.transport_error() {
            self.r.transport_error = Some(e);
            self.r.status = core_lib::NV_ERR_GENERIC;
            self.r.failed_cmd = cmd;
            self.log.note(
                b"nvlink stateload: transport error, nothing more is sent (command, errno, 0, 0)\0",
                u64::from(cmd),
                e as i64 as u64,
                0,
                0,
            );
            return Sent::Stop;
        }
        if st == 0 {
            return Sent::Ok;
        }
        self.log.note(
            b"nvlink stateload: control failed (command, RM status, 0, 0)\0",
            u64::from(cmd),
            u64::from(st),
            0,
            0,
        );
        Sent::Failed(st)
    }

    /// Sends a control whose failure ends StateLoad: `Err(())` when it did (the report says why).
    fn must(&mut self, cmd: u32, params: &mut [u8]) -> Result<(), ()> {
        let sent = self.send(cmd, params);
        self.ended_by(sent, cmd)
    }

    /// `knvlinkSyncLinkMasksAndVbiosInfo_IMPL`: the request from `m`, the answer copied into the report whatever the
    /// status (KN A :1589-1604).
    fn sync(&mut self, layout: Layout, m: &SyncIn, scratch: &mut [u8]) -> Sent {
        let Some(n) = encode_sync(layout, m, scratch) else {
            return Sent::Stop;
        };
        let sent = self.send(CMD_SYNC_LINK_MASKS_AND_VBIOS_INFO, &mut scratch[..n]);
        if let Sent::Stop = sent {
            return sent;
        }
        let Some(a) = decode_sync(layout, &scratch[..n]) else {
            return Sent::Stop;
        };
        self.r.sync = a;
        self.log.note(
            b"nvlink stateload: SYNC (vbiosDisabledLinks 0-63, initializedLinks 0-63, initDisabledLinks, bEnableTrainingAtLoad | bEnableSafeModeAtLoad << 1)\0",
            a.vbios_disabled.0[0],
            a.initialized.0[0],
            u64::from(a.init_disabled),
            u64::from(a.training_at_load) | u64::from(a.safe_mode_at_load) << 1,
        );
        sent
    }

    /// A SYNC whose failure ends StateLoad.
    fn must_sync(&mut self, layout: Layout, m: &SyncIn, scratch: &mut [u8]) -> Result<(), ()> {
        let sent = self.sync(layout, m, scratch);
        self.ended_by(sent, CMD_SYNC_LINK_MASKS_AND_VBIOS_INFO)
    }

    /// What a control whose failure ends StateLoad gives the step: `Err(())` when it failed (its status and command
    /// are then StateLoad's).
    fn ended_by(&mut self, sent: Sent, cmd: u32) -> Result<(), ()> {
        match sent {
            Sent::Ok => Ok(()),
            Sent::Failed(st) => {
                self.r.status = st;
                self.r.failed_cmd = cmd;
                Err(())
            }
            Sent::Stop => Err(()),
        }
    }
}

/// `knvlinkFilterBridgeLinks_TU102`'s masks (`kernel_nvlink_tu102.c` A :48-81, B the same with bit vectors) on a
/// GPU without a chiplib override: every discovered link bridge-sensable (A: the low 32), and each of the low 32
/// discovered links connected and bridged when it is registered (`rx(link)` is `Some`) and passed receiver detect
/// (`Some(true)`), cleared otherwise.
pub fn filter_bridge_links(layout: Layout, m: &mut SyncIn, rx: impl Fn(usize) -> Option<bool>) {
    m.bridge_sensable = get_mask(layout, m.discovered, 32);
    for link in 0..32 {
        if m.discovered.0[0] & (1 << link) == 0 {
            continue;
        }
        if rx(link) == Some(true) {
            m.connected.0[0] |= 1 << link;
            m.bridged |= 1 << link;
        } else {
            m.connected.0[0] &= !(1 << link);
            m.bridged &= !(1 << link);
        }
    }
}

/// The links of `m` below `n` in A's `KNVLINK_GET_MASK(..., n)` and all of them in B, whose masks are bit vectors.
fn get_mask(layout: Layout, m: LinkMask, n: usize) -> LinkMask {
    match layout {
        Layout::R580 => m.below(n),
        Layout::R620 => m,
    }
}

fn and_not(a: LinkMask, b: LinkMask) -> LinkMask {
    LinkMask([a.0[0] & !b.0[0], a.0[1] & !b.0[1]])
}

/// Stock's StatePreInit and StateLoad for one GA10x GPU on GSP-RM (module comment): `state` is what discovery
/// (`knvlinkIsPresent`, [`ctrl::discover`]) kept, `lib` the NVLink core library the GPU is registered in (with RM GPU ID
/// `gpu_id`), `scratch` at least [`scratch_bytes`]. On success `state` holds StateLoad's masks (discovered, enabled,
/// bridge-sensable, bridged) and `lib` the device and its enabled links with GSP-RM's `initializedLinks`; on failure
/// NVLink is absent (`state` is [`KernelNvlinkLite::ABSENT`]; stock divergence SD-303). The first transport error ends
/// it. Every answer is logged.
pub fn run<T: ProbeTransport, L: ProbeLog>(
    layout: Layout,
    state: &mut KernelNvlinkLite,
    lib: &mut CoreLib,
    gpu_id: u32,
    t: &mut T,
    scratch: &mut [u8],
    log: &mut L,
) -> Report {
    let mut c = Ctx {
        t: OneGpu::new(t, |_| {}),
        log,
        r: Report {
            fabric_base_addr: INVALID_FABRIC_ADDR,
            ..Report::default()
        },
    };
    let ok = scratch.len() >= scratch_bytes(layout)
        && steps(layout, state, lib, gpu_id, &mut c, scratch).is_ok();
    c.r.completed = ok;
    if !ok {
        // `_knvlinkPurgeState`, and the GPU's load fails (stock divergence SD-303: NVLink absent instead)
        *state = KernelNvlinkLite::ABSENT;
    }
    c.log.note(
        b"nvlink stateload: done (completed, controls sent | failed << 32, StateLoad status, command that ended it)\0",
        u64::from(ok),
        u64::from(c.r.sent) | u64::from(c.r.failed) << 32,
        u64::from(c.r.status),
        u64::from(c.r.failed_cmd),
    );
    c.r
}

fn steps<T: ProbeTransport, L: ProbeLog>(
    layout: Layout,
    state: &mut KernelNvlinkLite,
    lib: &mut CoreLib,
    gpu_id: u32,
    c: &mut Ctx<'_, T, L>,
    scratch: &mut [u8],
) -> Result<(), ()> {
    // 0. StatePreInit: `knvlinkRemoveMissingIoctrlObjects_IMPL` copies the device info again (KS A :319)
    let n = gsp::encode_device_info(layout, scratch).ok_or(())?;
    c.must(gsp::CMD_GET_NVLINK_DEVICE_INFO, &mut scratch[..n])?;
    let (_, copied) =
        ctrl::copy_device_info(layout, &scratch[..n], state.pci_device_id).ok_or(())?;
    state.discovered = copied.discovered;
    state.ip_ver_nvlink = copied.ip_ver_nvlink;
    state.ip_ver_dlpl = copied.ip_ver_dlpl;
    c.log.note(
        b"nvlink stateload: StatePreInit device info (discoveredLinks 0-63, discoveredLinks 64-127, ipVerNvlink, layout 580 = 0, 620 = 1)\0",
        state.discovered.0[0],
        state.discovered.0[1],
        u64::from(state.ip_ver_nvlink),
        layout.log_id(),
    );

    // KernelNvlink's masks as StateLoad finds them (module comment)
    let mut m = SyncIn {
        discovered: state.discovered,
        ..SyncIn::default()
    };

    // 1. SYNC (KS A :374)
    c.must_sync(layout, &m, scratch)?;
    // 2. `_knvlinkFilterDiscoveredLinks` (KS A :76-104): VBIOS-disabled links; the regkey mask is zero
    m.discovered = and_not(m.discovered, get_mask(layout, c.r.sync.vbios_disabled, 64));
    // `_knvlinkFilterIoctrls` and `knvlinkSetPowerFeatures` change no control's input (stock divergence SD-303)

    // 3. `knvlinkCoreAddDevice` (KS A :415)
    let id = DeviceId::from_gpu_id(gpu_id, state.ip_ver_nvlink, state.pci_device_id);
    let d = lib.add_device(&id).map_err(|e| {
        c.r.register_error = Some(e);
        c.r.status = core_lib::NV_ERR_GENERIC;
    })?;

    // 4. `knvlinkProcessInitDisabledLinks` (KS A :436)
    let n = encode_init_disabled(scratch).ok_or(())?;
    c.must(CMD_PROCESS_INIT_DISABLED_LINKS, &mut scratch[..n])?;
    let init_disabled = decode_init_disabled(layout, &scratch[..n]).ok_or(())?;
    c.r.init_disabled = init_disabled;

    // 5. KS A :444-450 / B :520-534
    m.discovered = and_not(m.discovered, LinkMask([u64::from(init_disabled), 0]));
    m.connected = get_mask(layout, m.discovered, 32);
    c.log.note(
        b"nvlink stateload: init-disabled links (initDisabledLinks, discoveredLinks 0-63 after the filters, discoveredLinks 64-127, 0)\0",
        u64::from(init_disabled),
        m.discovered.0[0],
        m.discovered.0[1],
        0,
    );

    // 6. SYNC (KS A :453)
    c.must_sync(layout, &m, scratch)?;

    // 7. `knvlinkProgramLinkSpeed_GV100` (KS A :467)
    let n = encode_link_speed(scratch).ok_or(())?;
    c.must(CMD_PROGRAM_LINK_SPEED, &mut scratch[..n])?;
    c.r.link_speed = decode_link_speed(&scratch[..n]).unwrap_or(0);
    c.log.note(
        b"nvlink stateload: link speed (nvlinkLinkSpeed, 0, 0, 0)\0",
        u64::from(c.r.link_speed),
        0,
        0,
        0,
    );

    state.discovered = m.discovered;
    lib.devices[d].initialized_links = c.r.sync.initialized.0[0];
    // 8. KS A :478
    if m.discovered.is_empty() {
        state.enabled = LinkMask::default();
        state.bridge_sensable = LinkMask::default();
        state.bridged = 0;
        return Ok(());
    }

    // 9. `knvlinkOverrideConfig_GA100`: nothing on silicon. 10. KS A :511
    let enabled = get_mask(layout, m.discovered, 64);

    // 11. `knvlinkFilterBridgeLinks_TU102`: every link sensable; none registered yet, so none connected or bridged
    filter_bridge_links(layout, &mut m, |_| None);
    // its SYNC's status is not checked (KS A :515)
    if let Sent::Stop = c.sync(layout, &m, scratch) {
        return Err(());
    }
    // the device keeps the last SYNC's `initializedLinks`, as `pKernelNvlink->initializedLinks` does
    lib.devices[d].initialized_links = c.r.sync.initialized.0[0];
    state.enabled = enabled;
    state.bridge_sensable = m.bridge_sensable;
    state.bridged = m.bridged;
    c.r.connected = m.connected;
    c.log.note(
        b"nvlink stateload: masks (enabledLinks 0-63, bridgeSensableLinks 0-63, connectedLinksMask 0-63, bridgedLinks)\0",
        enabled.0[0],
        m.bridge_sensable.0[0],
        m.connected.0[0],
        u64::from(m.bridged),
    );

    // 12. KS A :518-535: `disconnectedLinkMask` = enabled (the library's `Device::disconnected_links`)
    core_lib::add_enabled_links(lib, d, state).map_err(|e| {
        c.r.register_error = Some(e);
        c.r.status = core_lib::NV_ERR_GENERIC;
    })?;

    // 13. ENABLE_LINKS (KS A :546)
    c.must(CMD_ENABLE_LINKS, &mut [])?;
    c.log
        .note(b"nvlink stateload: ENABLE_LINKS answered\0", 0, 0, 0, 0);

    // 14. `knvlinkDetectNvswitchProxy_IMPL`: no NVSwitch or fabric manager, discovered links present
    let (n, asked) = gsp::encode_are_links_trained(layout, enabled, false, scratch).ok_or(())?;
    match c.send(gsp::CMD_ARE_LINKS_TRAINED, &mut scratch[..n]) {
        Sent::Ok => {
            let trained = gsp::decode_links_trained(layout, &scratch[..n], asked).ok_or(())?;
            c.r.trained_answered = true;
            c.r.trained = trained;
            c.log.note(
                b"nvlink stateload: links trained (asked 0-63, active 0-63, asked 64-127, active 64-127)\0",
                asked.0[0],
                trained.0[0],
                asked.0[1],
                trained.0[1],
            );
            // every enabled link active (A: the low 32, `FOR_EACH_INDEX_IN_MASK(32, ...)`; B: all)
            if trained == asked {
                let n = encode_fabric_addr_get(scratch).ok_or(())?;
                match c.send(CMD_GET_SET_NVSWITCH_FABRIC_ADDR, &mut scratch[..n]) {
                    Sent::Ok => {
                        let addr = decode_fabric_addr(&scratch[..n]).ok_or(())?;
                        if addr != INVALID_FABRIC_ADDR {
                            c.r.fabric_base_addr = addr;
                            c.r.nvswitch_proxy = true;
                        }
                    }
                    Sent::Failed(_) => {}
                    Sent::Stop => return Err(()),
                }
            }
        }
        Sent::Failed(_) => {}
        Sent::Stop => return Err(()),
    }

    // 15. `sysSyncExternalFabricMgmtWAR` (KS A :583): a proxy enables external fabric management (:568-571); stock's
    // flag is the system's, this GPU's result here (stock divergence SD-303)
    c.r.external_fabric_mgmt = c.r.nvswitch_proxy;
    let b = scratch.get_mut(..EXTERNAL_FABRIC_MGMT_BYTES).ok_or(())?;
    b[0] = u8::from(c.r.external_fabric_mgmt);
    c.must(CMD_SYNC_EXTERNAL_FABRIC_MGMT, b)?;

    // 16. `_knvlinkProcessSysmemLinks`, x86: buffer ready for the sysmem links (KS A :1325-1345)
    let n = encode_bufferready(scratch).ok_or(())?;
    c.must(CMD_PROGRAM_BUFFERREADY, &mut scratch[..n])?;
    Ok(())
}

#[cfg(test)]
#[path = "nvlink_stateload_tests.rs"]
mod tests;
