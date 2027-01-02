//! A port of the parts of stock's NVLink core library and of KernelNvlink's core-library glue that bring the
//! NVLink 3.x links of GPUs on GSP-RM (GA10x, no NVSwitch, no ALI) from OFF to SWCFG, pair them across GPUs, and
//! train them to ACTIVE, every per-link step being one `NV2080_CTRL_CMD_INTERNAL_NVLINK_CORE_CALLBACK` (`0x20800a24`)
//! control on GSP-RM's internal client, as stock's CPU-RM sends it (`ga10x_nvlink=train`, S4 of the plan).
//!
//! Stock is open source for all of it (A = open-gpu-kernel-modules 580.178.04, B = 620.85.02; the files below are the
//! same in A and B for NVLink 3.x, the B changes being NVLink 6 only). Paths:
//! - core library: `src/common/nvlink/kernel/nvlink/` (`core/nvlink_initialize.c`, `core/nvlink_discovery.c`,
//!   `core/nvlink_training.c`, `core/nvlink_conn_mgmt.c`, `core/nvlink_link_mgmt.c`, `interface/*_entry.c`);
//! - KernelNvlink glue, `src/nvidia/src/kernel/gpu/nvlink/`: KCB = `kernel_nvlinkcorelibcallback.c` (each core-library
//!   link handler marshalled into `0x20800a24`), KCL = `kernel_nvlinkcorelib.c` (registration), KT =
//!   `kernel_nvlinkcorelibtrain.c` (discovery and P2P training). The Linux handler table
//!   (`arch/nvalloc/unix/src/osnvlink.c` A :680-704) passes each core-library call straight to KCB.
//!
//! Line numbers are A's.
//!
//! The order for a GA10x pair (no ALI, `knvlinkIsAliSupported` is a stub; `enableALI = 0`, KCL :214):
//! 1. Registration at StateLoad (`knvlinkStateLoad_IMPL`, `kernel_nvlinkstate.c` :415/:525): [`CoreLib::add_device`],
//!    [`CoreLib::add_link`] per enabled link.
//! 2. Discovery, at the first CE-caps query, `GET_NVLINK_STATUS` or P2P-caps query (KT :72,
//!    `knvlinkCoreGetRemoteDeviceInfo_IMPL`; [`CoreLib::get_remote_device_info`]): `nvlink_lib_discover_and_get_remote_
//!    conn_info` for each still-disconnected link, whose first call brings every registered link of every device from
//!    OFF to SWCFG (`nvlink_core_init_links_from_off_to_swcfg`, `nvlink_initialize.c` :38-281) and pairs them by the
//!    system IDs (SIDs) MINION learnt in INITNEGOTIATE (`_nvlink_core_discover_topology`, `nvlink_discovery.c`
//!    :133-267).
//! 3. Activation of each new GPU connection (`_knvlinkActivateDiscoveredP2pConn`, KT :1707-1837): the CPU-side state
//!    is ported ([`CoreLib::get_remote_device_info`]); its RPCs are not (S5, below).
//! 4. Training (`knvlinkTrainP2pLinksToActive_IMPL`, KT :588-818; [`CoreLib::train_p2p_links_to_active`]):
//!    `ARE_LINKS_TRAINED` (`0x20800a90`), the core library's ALT sequence (`nvlink_core_train_intranode_conns_from_
//!    swcfg_to_active_ALT`, `nvlink_training.c` :1004-1181), `ARE_LINKS_TRAINED` again.
//!
//! StateLoad's own controls (SYNC `0x20803039`, `0x2080303b`, `0x20800a8f`, ENABLE_LINKS `0x2080303a`, ...) are in
//! `nvlink_stateload` (S3), which registers the GPU at stock's two points (`add_device`, [`add_enabled_links`]).
//!
//! Not here (stock divergence SD-302): the RPCs of step 3 (`UPDATE_LINK_CONNECTION` `0x20800a82`, `UPDATE_PEER_LINK_MASK`
//! `0x20800a7d`, SYNC + `UPDATE_CURRENT_CONFIG` `0x20800a78` and the CE remap; S5); shutdown and L2 (S9); NVSwitch,
//! sysmem links, ALI and NVLink 4.0+ (`add_device` refuses any IP version but 3.0 and 3.1).

use super::nvlink_gsp::{self as gsp, Layout, LinkMask};
use super::nvlink_gsp_ctrl::version;
use crate::le::idx;

/// `NV2080_CTRL_CMD_INTERNAL_NVLINK_CORE_CALLBACK` (`ctrl2080internal.h` A :4595, B the same).
pub const CMD_CORE_CALLBACK: u32 = 0x2080_0a24;
/// The controls the core library and its training glue send: `CORE_CALLBACK` and `ARE_LINKS_TRAINED`.
pub fn is_core_command(cmd: u32) -> bool {
    cmd == CMD_CORE_CALLBACK || cmd == gsp::CMD_ARE_LINKS_TRAINED
}

/// `NV2080_CTRL_INTERNAL_NVLINK_CORE_CALLBACK_PARAMS`: 64 B in A and B (identical declarations, A :4336-4593).
pub const CORE_CALLBACK_BYTES: usize = 64;

/// `NV2080_CTRL_INTERNAL_NVLINK_CALLBACK_TYPE_*` (`ctrl2080internal.h` A :4343-4356).
pub mod cb_type {
    pub const GET_DL_LINK_MODE: u8 = 0x0;
    pub const SET_DL_LINK_MODE: u8 = 0x1;
    pub const GET_TL_LINK_MODE: u8 = 0x2;
    pub const SET_TL_LINK_MODE: u8 = 0x3;
    pub const GET_TX_SUBLINK_MODE: u8 = 0x4;
    pub const SET_TX_SUBLINK_MODE: u8 = 0x5;
    pub const GET_RX_SUBLINK_MODE: u8 = 0x6;
    pub const SET_RX_SUBLINK_MODE: u8 = 0x7;
    pub const GET_RX_SUBLINK_DETECT: u8 = 0x8;
    pub const SET_RX_SUBLINK_DETECT: u8 = 0x9;
    pub const WRITE_DISCOVERY_TOKEN: u8 = 0xa;
    pub const READ_DISCOVERY_TOKEN: u8 = 0xb;
    pub const TRAINING_COMPLETE: u8 = 0xc;
    pub const GET_UPHY_LOAD: u8 = 0xd;
}

/// `NVLINK_LINKSTATE_*` (`src/common/nvlink/interface/nvlink.h` A :337-367); KCB asserts that
/// `NV2080_INTERNAL_NVLINK_CORE_LINK_STATE_*` has the same values (KCB :51-108).
pub mod dl {
    pub const OFF: u64 = 0x00;
    pub const HS: u64 = 0x01;
    pub const SAFE: u64 = 0x02;
    pub const FAULT: u64 = 0x03;
    pub const RECOVERY: u64 = 0x04;
    pub const FAIL: u64 = 0x05;
    pub const DETECT: u64 = 0x06;
    pub const RESET: u64 = 0x07;
    pub const ENABLE_PM: u64 = 0x08;
    pub const SLEEP: u64 = 0x0a;
    pub const PRE_HS: u64 = 0x0e;
    pub const TRAFFIC_SETUP: u64 = 0x12;
    pub const INITPHASE1: u64 = 0x13;
    pub const INITNEGOTIATE: u64 = 0x14;
    pub const POST_INITNEGOTIATE: u64 = 0x15;
    pub const INITOPTIMIZE: u64 = 0x16;
    pub const POST_INITOPTIMIZE: u64 = 0x17;
    pub const INVALID: u64 = 0xff;
}

/// `NVLINK_SUBLINK_STATE_TX_*` (`nvlink.h` A :370-381).
pub mod tx {
    pub const HS: u64 = 0x0;
    pub const SINGLE_LANE: u64 = 0x4;
    pub const SAFE: u64 = 0x6;
    pub const OFF: u64 = 0x7;
    pub const COMMON_MODE: u64 = 0x8;
    pub const COMMON_MODE_DISABLE: u64 = 0x9;
    pub const DATA_READY: u64 = 0xa;
    pub const EQ: u64 = 0xb;
    pub const POST_HS: u64 = 0xd;
}

/// `NVLINK_SUBLINK_STATE_RX_*` (`nvlink.h` A :384-391).
pub mod rx {
    pub const HS: u64 = 0x0;
    pub const SINGLE_LANE: u64 = 0x4;
    pub const SAFE: u64 = 0x6;
    pub const OFF: u64 = 0x7;
    pub const RXCAL: u64 = 0x8;
    pub const INIT_TERM: u64 = 0x9;
}

/// `NVLINK_SUBLINK_SUBSTATE_{TX,RX}_STABLE` (`nvlink.h` A :394/:397).
pub const SUBSTATE_STABLE: u32 = 0;

/// `NVLINK_STATE_CHANGE_ASYNC` / `_SYNC` (`nvlink.h` A :400-401).
pub const ASYNC: u32 = 0;
pub const SYNC: u32 = 1;

/// `NVLINK_DEVICE_TYPE_GPU` (`nvlink.h` A :59).
pub const DEVICE_TYPE_GPU: u32 = 2;

/// `NVLINK_TRANSITION_SAFE_TIMEOUT` / `_HS_TIMEOUT` (`nvlink.h` A :74-75): polls 1 ms apart.
pub const TRANSITION_SAFE_TIMEOUT: u32 = 70;
pub const TRANSITION_HS_TIMEOUT: u32 = 7000;
/// `NVLINK_MAX_NUM_SAFE_RETRIES` (`nvlink.h` A :332); only links below NVLink 3.0 are failed for it.
pub const MAX_NUM_SAFE_RETRIES: u32 = 7;
/// `NVLINK_MAX_NUM_PACKET_INJECTION_RETRIES` (`nvlink.h` A :333).
pub const MAX_NUM_PACKET_INJECTION_RETRIES: u32 = 4;
/// `NVLINK_INITOPTIMIZE_POLL_COUNT_DELAY_MS` and `NVLINK_INITOPTIMIZE_POLL_TIMEOUT` (us)
/// (`generated/g_kernel_nvlink_nvoc.h` A :111/:113).
pub const INITOPTIMIZE_POLL_DELAY_MS: u32 = 1000;
pub const INITOPTIMIZE_POLL_TIMEOUT_US: u32 = 10_000_000;
/// The `POST_INITOPTIMIZE` requests sent at most (stock divergence SD-302): stock polls until GSP-RM says done or a
/// request fails, the 10 s thread-state timeout it sets before the loop (KCB :616-624) being what ends a poll that is
/// never done; the requests that fit 10 s at one per second.
pub const INITOPTIMIZE_MAX_POLLS: u32 =
    INITOPTIMIZE_POLL_TIMEOUT_US / (INITOPTIMIZE_POLL_DELAY_MS * 1000) + 1;

/// `NV_ERR_INVALID_STATE`, what [`CoreLib::train_p2p_links_to_active`] answers when a link did not reach ACTIVE
/// (KT :811), and `NV_ERR_GENERIC`.
pub const NV_ERR_INVALID_STATE: u32 = 0x40;
pub const NV_ERR_GENERIC: u32 = 0xffff;

/// Field offsets of `NV2080_CTRL_INTERNAL_NVLINK_CORE_CALLBACK_PARAMS`, from a C `offsetof` probe compiled from A's and
/// B's `ctrl2080internal.h` (the same in both).
pub mod off {
    pub const LINK_ID: usize = 0;
    pub const TYPE: usize = 8;
    /// `callbackParams`; for the getters `mode` / `sublinkMode` / `laneRxdetStatusMask` / `bSync` / `bUnlocked`.
    pub const PARAMS: usize = 16;
    /// `getTx/RxSublinkMode.sublinkSubMode`.
    pub const SUB_MODE: usize = 20;
    /// `set*.bSync` (`setRxSublinkDetect.bSync` is at [`PARAMS`]).
    pub const SET_SYNC: usize = 24;
    /// `setDlLinkMode.linkMode`.
    pub const LINK_MODE: usize = 28;
    /// `setDlLinkMode.linkModeParams`: `seedData`, `linkModePreHsParams.remoteDeviceType`,
    /// `bInitnegotiateConfigGood`, `bPollDone`.
    pub const LINK_MODE_PARAMS: usize = 32;
    /// `linkModePreHsParams.ipVerDlPl`.
    pub const PRE_HS_IP_VER: usize = 36;
    /// `linkModePostInitNegotiateParams.remoteLocalSidInfo`.
    pub const REMOTE_SID: usize = 40;
    pub const REMOTE_DEVICE_TYPE: usize = 48;
    pub const REMOTE_LINK_ID: usize = 52;
    pub const LOCAL_SID: usize = 56;
    /// `rd/wrDiscoveryToken.token` (`ipVerDlPl` is at [`PARAMS`]).
    pub const TOKEN: usize = 24;
}

/// One `0x20800a24` request, as KCB fills it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Callback {
    GetDlLinkMode,
    /// `mode` is the `NVLINK_LINKSTATE_*` asked for; `link_mode` is what KCB copies into `linkMode`: the same value
    /// for OFF, PRE_HS, INITPHASE1, POST_INITNEGOTIATE and POST_INITOPTIMIZE, 0 for every other mode (KCB :538-669);
    /// `pre_hs` is `(remoteDeviceType, ipVerDlPl)` for PRE_HS (KCB :552-555), else zero.
    SetDlLinkMode {
        mode: u64,
        sync: bool,
        link_mode: u32,
        pre_hs: (u32, u32),
    },
    GetTlLinkMode,
    SetTlLinkMode {
        mode: u64,
        sync: bool,
    },
    GetTxSublinkMode,
    SetTxSublinkMode {
        mode: u64,
        sync: bool,
    },
    GetRxSublinkMode,
    SetRxSublinkMode {
        mode: u64,
        sync: bool,
    },
    GetRxSublinkDetect,
    SetRxSublinkDetect {
        sync: bool,
    },
    WriteDiscoveryToken {
        ip_ver_dlpl: u32,
        token: u64,
    },
    ReadDiscoveryToken {
        ip_ver_dlpl: u32,
    },
    TrainingComplete,
    GetUphyLoad,
}

impl Callback {
    /// `SET_DL_LINK_MODE` as KCB fills it for `mode` (KCB :530-669).
    pub const fn set_dl(mode: u64, flags: u32, pre_hs: (u32, u32)) -> Callback {
        let link_mode = match mode {
            dl::OFF
            | dl::PRE_HS
            | dl::INITPHASE1
            | dl::POST_INITNEGOTIATE
            | dl::POST_INITOPTIMIZE => mode as u32,
            _ => 0,
        };
        Callback::SetDlLinkMode {
            mode,
            sync: flags == SYNC,
            link_mode,
            pre_hs: if mode == dl::PRE_HS { pre_hs } else { (0, 0) },
        }
    }

    pub const fn kind(&self) -> u8 {
        match self {
            Callback::GetDlLinkMode => cb_type::GET_DL_LINK_MODE,
            Callback::SetDlLinkMode { .. } => cb_type::SET_DL_LINK_MODE,
            Callback::GetTlLinkMode => cb_type::GET_TL_LINK_MODE,
            Callback::SetTlLinkMode { .. } => cb_type::SET_TL_LINK_MODE,
            Callback::GetTxSublinkMode => cb_type::GET_TX_SUBLINK_MODE,
            Callback::SetTxSublinkMode { .. } => cb_type::SET_TX_SUBLINK_MODE,
            Callback::GetRxSublinkMode => cb_type::GET_RX_SUBLINK_MODE,
            Callback::SetRxSublinkMode { .. } => cb_type::SET_RX_SUBLINK_MODE,
            Callback::GetRxSublinkDetect => cb_type::GET_RX_SUBLINK_DETECT,
            Callback::SetRxSublinkDetect { .. } => cb_type::SET_RX_SUBLINK_DETECT,
            Callback::WriteDiscoveryToken { .. } => cb_type::WRITE_DISCOVERY_TOKEN,
            Callback::ReadDiscoveryToken { .. } => cb_type::READ_DISCOVERY_TOKEN,
            Callback::TrainingComplete => cb_type::TRAINING_COMPLETE,
            Callback::GetUphyLoad => cb_type::GET_UPHY_LOAD,
        }
    }
}

/// Fills `out` (at least [`CORE_CALLBACK_BYTES`]) with the request KCB sends for `cb` on `link_id`: zeroed first
/// (`portMemSet`, KCB :503 and the like), then the fields. The sublink getters carry stock's defaults, OFF and
/// STABLE (KCB :1078-1081, :1137-1140). Gives the parameter size.
pub fn encode_callback(link_id: u32, cb: &Callback, out: &mut [u8]) -> Option<usize> {
    let b = out.get_mut(..CORE_CALLBACK_BYTES)?;
    // `knvlinkCoreSetRxSublinkModeCallback` alone has no `portMemSet` (KCB :989-1029), so stock sends stack bytes around
    // the fields it sets; zeroes here (stock divergence SD-302).
    idx::zero(b);
    idx::put_u32(b, off::LINK_ID, link_id);
    b[off::TYPE] = cb.kind();
    match *cb {
        Callback::SetDlLinkMode {
            mode,
            sync,
            link_mode,
            pre_hs,
        } => {
            idx::put_u64(b, off::PARAMS, mode);
            b[off::SET_SYNC] = u8::from(sync);
            idx::put_u32(b, off::LINK_MODE, link_mode);
            // INITPHASE1's `seedData` stays zero: KCB copies `core_link->seedData`, which only an OFF request with
            // `PDB_PROP_KIOCTRL_MINION_CACHE_SEEDS` fills (KCB :564-572, :697-704), and this port sends no OFF.
            idx::put_u32(b, off::LINK_MODE_PARAMS, pre_hs.0);
            idx::put_u32(b, off::PRE_HS_IP_VER, pre_hs.1);
        }
        Callback::SetTlLinkMode { mode, sync }
        | Callback::SetTxSublinkMode { mode, sync }
        | Callback::SetRxSublinkMode { mode, sync } => {
            idx::put_u64(b, off::PARAMS, mode);
            b[off::SET_SYNC] = u8::from(sync);
        }
        Callback::GetTxSublinkMode => {
            idx::put_u32(b, off::PARAMS, tx::OFF as u32);
            idx::put_u32(b, off::SUB_MODE, SUBSTATE_STABLE);
        }
        Callback::GetRxSublinkMode => {
            idx::put_u32(b, off::PARAMS, rx::OFF as u32);
            idx::put_u32(b, off::SUB_MODE, SUBSTATE_STABLE);
        }
        Callback::SetRxSublinkDetect { sync } => b[off::PARAMS] = u8::from(sync),
        Callback::WriteDiscoveryToken { ip_ver_dlpl, token } => {
            idx::put_u32(b, off::PARAMS, ip_ver_dlpl);
            idx::put_u64(b, off::TOKEN, token);
        }
        Callback::ReadDiscoveryToken { ip_ver_dlpl } => idx::put_u32(b, off::PARAMS, ip_ver_dlpl),
        Callback::GetDlLinkMode
        | Callback::GetTlLinkMode
        | Callback::GetRxSublinkDetect
        | Callback::TrainingComplete
        | Callback::GetUphyLoad => {}
    }
    Some(CORE_CALLBACK_BYTES)
}

/// `(linkId, request)` of a `0x20800a24` block: what GSP-RM (or the simulated bridge) reads.
pub fn decode_callback(buf: &[u8]) -> Option<(u32, Callback)> {
    let b = buf.get(..CORE_CALLBACK_BYTES)?;
    let mode = idx::u64(b, off::PARAMS);
    let sync = b[off::SET_SYNC] != 0;
    let cb = match b[off::TYPE] {
        cb_type::GET_DL_LINK_MODE => Callback::GetDlLinkMode,
        cb_type::SET_DL_LINK_MODE => Callback::SetDlLinkMode {
            mode,
            sync,
            link_mode: idx::u32(b, off::LINK_MODE),
            pre_hs: (
                idx::u32(b, off::LINK_MODE_PARAMS),
                idx::u32(b, off::PRE_HS_IP_VER),
            ),
        },
        cb_type::GET_TL_LINK_MODE => Callback::GetTlLinkMode,
        cb_type::SET_TL_LINK_MODE => Callback::SetTlLinkMode { mode, sync },
        cb_type::GET_TX_SUBLINK_MODE => Callback::GetTxSublinkMode,
        cb_type::SET_TX_SUBLINK_MODE => Callback::SetTxSublinkMode { mode, sync },
        cb_type::GET_RX_SUBLINK_MODE => Callback::GetRxSublinkMode,
        cb_type::SET_RX_SUBLINK_MODE => Callback::SetRxSublinkMode { mode, sync },
        cb_type::GET_RX_SUBLINK_DETECT => Callback::GetRxSublinkDetect,
        cb_type::SET_RX_SUBLINK_DETECT => Callback::SetRxSublinkDetect {
            sync: b[off::PARAMS] != 0,
        },
        cb_type::WRITE_DISCOVERY_TOKEN => Callback::WriteDiscoveryToken {
            ip_ver_dlpl: idx::u32(b, off::PARAMS),
            token: idx::u64(b, off::TOKEN),
        },
        cb_type::READ_DISCOVERY_TOKEN => Callback::ReadDiscoveryToken {
            ip_ver_dlpl: idx::u32(b, off::PARAMS),
        },
        cb_type::TRAINING_COMPLETE => Callback::TrainingComplete,
        cb_type::GET_UPHY_LOAD => Callback::GetUphyLoad,
        _ => return None,
    };
    Some((idx::u32(b, off::LINK_ID), cb))
}

/// `NV2080_CTRL_INTERNAL_NVLINK_REMOTE_LOCAL_SID_INFO` with `bInitnegotiateConfigGood`, as a `POST_INITNEGOTIATE`
/// answer carries them (`ctrl2080internal.h` A :4408-4425).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PostInitNegotiate {
    pub config_good: bool,
    pub remote_sid: u64,
    pub remote_device_type: u32,
    pub remote_link_id: u32,
    pub local_sid: u64,
}

pub fn decode_post_initnegotiate(b: &[u8; CORE_CALLBACK_BYTES]) -> PostInitNegotiate {
    PostInitNegotiate {
        config_good: b[off::LINK_MODE_PARAMS] != 0,
        remote_sid: idx::u64(b, off::REMOTE_SID),
        remote_device_type: idx::u32(b, off::REMOTE_DEVICE_TYPE),
        remote_link_id: idx::u32(b, off::REMOTE_LINK_ID),
        local_sid: idx::u64(b, off::LOCAL_SID),
    }
}

/// How the core library reaches GSP-RM: stock's `knvlinkExecGspRmRpc` (`kernel_nvlink.c` A :2635), a control on the
/// internal client and subdevice of the GPU, and its sleeps. `dev` is a [`CoreLib`] device index.
pub trait CoreTransport {
    /// Sends `cmd` with `params` to GPU `dev` and gives the RM status once the block came back (0 = `NV_OK`). A
    /// transport error, or an answer that did not come back whole, is any non-zero status: stock treats every
    /// failure of these controls alike.
    fn control(&mut self, dev: usize, cmd: u32, params: &mut [u8]) -> u32;
    /// `nvlink_sleep` / `osDelay` (`kernel-open/nvidia/nvlink_linux.c` A :532).
    fn sleep_ms(&mut self, ms: u32);
}

/// Most devices and links per device this port keeps (GA10x has 4 links, GA100 12).
pub const MAX_DEVICES: usize = 4;
pub const MAX_LINKS: usize = 12;
const MAX_CONNS: usize = MAX_DEVICES * MAX_LINKS;

/// One end of a link: device index and link number.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct End {
    pub dev: u8,
    pub link: u8,
}

/// `KNVLINK_RM_LINK.remoteEndInfo`: what KernelNvlink knows of the far end of a link (filled by discovery, KT :232-246,
/// and by the activation of the other end, KT :1762-1774).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RemoteEndInfo {
    pub connected: bool,
    pub domain: u32,
    pub bus: u8,
    pub device: u8,
    pub function: u8,
    pub pci_device_id: u32,
    pub device_type: u32,
    pub link_number: u32,
    pub chip_sid: u64,
    pub ip_ver_dlpl: u32,
    pub uuid: [u8; 16],
}

/// One link: stock's `nvlink_link` (the core library's) and the `KNVLINK_RM_LINK` fields KCB reads. All-zero is
/// "not registered".
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Link {
    pub registered: bool,
    /// `KNVLINK_LINK_GET_IOCTRL(...) != NULL` (KCB :516-519).
    pub ioctrl: bool,
    /// `KNVLINK_RM_LINK.ipVerDlPl` (from `GET_NVLINK_DEVICE_INFO`'s `linkInfo[].ipVerDlPl`).
    pub ip_ver_dlpl: u32,
    /// `link->state == NVLINK_LINKSTATE_FAIL` (the only state the 3.x path gives `state` besides OFF).
    pub fail: bool,
    /// The cached sublink states KCB keeps (KCB :966-975, :1040-1048); OFF at registration (KCL :423-424).
    pub tx_sublink_state: u64,
    pub rx_sublink_state: u64,
    pub rx_detected: bool,
    pub tx_common_mode_fail: bool,
    pub initphase5_fails: bool,
    pub safe_transition_fail: bool,
    pub initnegotiate_config_good: bool,
    pub safe_retries: u32,
    pub packet_injection_retries: u32,
    pub local_sid: u64,
    pub remote_sid: u64,
    pub remote_link_id: u32,
    pub remote_device_type: u32,
    /// The AN0 discovery token (stock divergence SD-302: stock's is the link's kernel address,
    /// `nvlink_kern_registration_entry.c` A :303; any value unique among registered links and not 0 matches the same
    /// way).
    pub token: u64,
    pub lane_rxdet_status_mask: u32,
    /// `powerStateTransitionStatus == nvlink_power_state_in_L0`.
    pub in_l0: bool,
    pub master: bool,
    pub remote: RemoteEndInfo,
}

/// One GPU: stock's `nvlink_device` and the KernelNvlink fields the glue reads. All-zero is "not registered".
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Device {
    pub registered: bool,
    /// `gpuGetInstance`: orders the link masters (KT :1816-1829).
    pub instance: u32,
    /// `ipVerNvlink` (`link->version`, KCL :427).
    pub version: u32,
    pub domain: u32,
    pub bus: u8,
    pub device: u8,
    pub pci_device_id: u32,
    pub uuid: [u8; 16],
    pub enabled_links: u64,
    pub disconnected_links: u64,
    /// `initializedLinks` from GSP-RM's last SYNC in StateLoad (`nvlink_stateload`); 0 without it.
    pub initialized_links: u64,
    /// The links in registration order (`FOR_EACH_LINK_REGISTERED`).
    pub order: [u8; MAX_LINKS],
    pub count: u8,
    pub links: [Link; MAX_LINKS],
}

/// `nvlinkLibCtx` and the registered devices. All-zero is an empty library (the kernel allocates it zeroed on the
/// heap: it is several kilobytes, and every method takes it by reference).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CoreLib {
    pub devices: [Device; MAX_DEVICES],
    pub count: u8,
    pub registered_endpoints: u32,
    pub connected_endpoints: u32,
    pub not_connected_endpoints: u32,
    pub new_endpoints: bool,
    pub endpoints_in_fail: u32,
    pub endpoints_in_safe: u32,
    pub endpoints_in_active: u32,
    pub conns: [(End, End); MAX_CONNS],
    pub conn_count: u8,
    tokens: u64,
}

impl Default for CoreLib {
    fn default() -> Self {
        CoreLib {
            devices: [Device::default(); MAX_DEVICES],
            count: 0,
            registered_endpoints: 0,
            connected_endpoints: 0,
            not_connected_endpoints: 0,
            new_endpoints: false,
            endpoints_in_fail: 0,
            endpoints_in_safe: 0,
            endpoints_in_active: 0,
            conns: [(End { dev: 0, link: 0 }, End { dev: 0, link: 0 }); MAX_CONNS],
            conn_count: 0,
            tokens: 0,
        }
    }
}

/// `nvlink_conn_info` (`nvlink_core_copy_intranode_conn_info`, `nvlink_conn_mgmt.c` A :521-551).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ConnInfo {
    pub connected: bool,
    pub domain: u32,
    pub bus: u8,
    pub device: u8,
    pub function: u8,
    pub pci_device_id: u32,
    pub chip_sid: u64,
    pub device_type: u32,
    pub uuid: [u8; 16],
    pub link_number: u32,
}

/// The PCI identity and versions [`CoreLib::add_device`] registers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DeviceId {
    pub instance: u32,
    pub version: u32,
    pub domain: u32,
    pub bus: u8,
    pub device: u8,
    pub pci_device_id: u32,
    pub uuid: [u8; 16],
}

/// Why registration was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RegisterError {
    /// No room for another device or link.
    Full,
    /// Not NVLink 3.0 or 3.1: the only path ported.
    Version,
    /// The device index or link number is not a registered device's, or the link is registered already.
    Invalid,
}

/// The outcome of [`CoreLib::train_p2p_links_to_active`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TrainReport {
    /// `NV_OK` or the failing status (KT :698-701, :783-787, :811).
    pub status: u32,
    /// The links of the first GPU that were asked to train, and those `ARE_LINKS_TRAINED` called active at the end.
    pub trained: u64,
    pub active: u64,
    /// Returned early: links already initialized (KT :656-679) or already active (KT :705-729).
    pub skipped: bool,
}

impl CoreLib {
    pub fn device(&self, d: usize) -> &Device {
        &self.devices[d]
    }

    pub fn link(&self, e: End) -> &Link {
        &self.devices[usize::from(e.dev)].links[usize::from(e.link)]
    }

    fn link_mut(&mut self, e: End) -> &mut Link {
        &mut self.devices[usize::from(e.dev)].links[usize::from(e.link)]
    }

    fn version(&self, e: End) -> u32 {
        self.devices[usize::from(e.dev)].version
    }

    /// `knvlinkCoreAddDevice_IMPL` (KCL :134-247) and `nvlink_lib_register_device` (`nvlink_kern_registration_entry.c`
    /// A :43-86, appended to the device list): the device index.
    pub fn add_device(&mut self, id: &DeviceId) -> Result<usize, RegisterError> {
        if id.version != version::V3_0 && id.version != version::V3_1 {
            return Err(RegisterError::Version);
        }
        let d = usize::from(self.count);
        if d >= MAX_DEVICES {
            return Err(RegisterError::Full);
        }
        let dev = &mut self.devices[d];
        dev.registered = true;
        dev.instance = id.instance;
        dev.version = id.version;
        dev.domain = id.domain;
        dev.bus = id.bus;
        dev.device = id.device;
        dev.pci_device_id = id.pci_device_id;
        dev.uuid = id.uuid;
        self.count += 1;
        Ok(d)
    }

    /// `knvlinkStateLoad_IMPL`'s mask bookkeeping for a link it registers (`kernel_nvlinkstate.c` A :511-518):
    /// enabled, and disconnected until discovery finds its far end; then `knvlinkCoreAddLink_IMPL` (KCL :353-466) and
    /// `nvlink_lib_register_link` (registration entry A :246-317: appended, a new token, `bNewEndpoints`).
    pub fn add_link(&mut self, d: usize, link: u8, ip_ver_dlpl: u32) -> Result<End, RegisterError> {
        let l = usize::from(link);
        if d >= usize::from(self.count) || l >= MAX_LINKS || self.devices[d].links[l].registered {
            return Err(RegisterError::Invalid);
        }
        self.tokens += 1;
        let token = self.tokens;
        let dev = &mut self.devices[d];
        let n = usize::from(dev.count);
        dev.order[n] = link;
        dev.count += 1;
        dev.enabled_links |= 1 << l;
        dev.disconnected_links |= 1 << l;
        dev.links[l] = Link {
            registered: true,
            ioctrl: true,
            ip_ver_dlpl,
            tx_sublink_state: tx::OFF,
            rx_sublink_state: rx::OFF,
            token,
            ..Link::default()
        };
        self.registered_endpoints += 1;
        self.new_endpoints = true;
        Ok(End { dev: d as u8, link })
    }

    /// Every registered link, devices then links in registration order (`FOR_EACH_DEVICE_REGISTERED` /
    /// `FOR_EACH_LINK_REGISTERED`). Gives how many were written.
    pub fn all_links(&self, out: &mut [End; MAX_CONNS]) -> usize {
        let mut n = 0;
        for (d, dev) in self
            .devices
            .iter()
            .enumerate()
            .take(usize::from(self.count))
        {
            for &link in dev.order.iter().take(usize::from(dev.count)) {
                out[n] = End { dev: d as u8, link };
                n += 1;
            }
        }
        n
    }

    // --- KCB: each link handler, one `0x20800a24` ------------------------------------------------------------------

    fn callback<T: CoreTransport>(
        t: &mut T,
        e: End,
        cb: &Callback,
        b: &mut [u8; CORE_CALLBACK_BYTES],
    ) -> u32 {
        let _ = encode_callback(u32::from(e.link), cb, b);
        t.control(usize::from(e.dev), CMD_CORE_CALLBACK, b)
    }

    /// `knvlinkCoreGetDlLinkModeCallback` (KCB :749-788).
    fn get_dl<T: CoreTransport>(&self, t: &mut T, e: End) -> Option<u64> {
        let mut b = [0u8; CORE_CALLBACK_BYTES];
        (Self::callback(t, e, &Callback::GetDlLinkMode, &mut b) == 0)
            .then(|| u64::from(idx::u32(&b, off::PARAMS)))
    }

    /// `knvlinkCoreGetTlLinkModeCallback` (KCB :863-901).
    fn get_tl<T: CoreTransport>(&self, t: &mut T, e: End) -> Option<u64> {
        let mut b = [0u8; CORE_CALLBACK_BYTES];
        (Self::callback(t, e, &Callback::GetTlLinkMode, &mut b) == 0)
            .then(|| u64::from(idx::u32(&b, off::PARAMS)))
    }

    /// `knvlinkCoreGetTx/RxSublinkModeCallback` (KCB :1062-1168): `(mode, subMode)`.
    fn get_sublink<T: CoreTransport>(&self, t: &mut T, e: End, cb: Callback) -> Option<(u64, u32)> {
        let mut b = [0u8; CORE_CALLBACK_BYTES];
        (Self::callback(t, e, &cb, &mut b) == 0).then(|| {
            (
                u64::from(idx::u32(&b, off::PARAMS)),
                idx::u32(&b, off::SUB_MODE),
            )
        })
    }

    fn get_tx<T: CoreTransport>(&self, t: &mut T, e: End) -> Option<(u64, u32)> {
        self.get_sublink(t, e, Callback::GetTxSublinkMode)
    }

    fn get_rx<T: CoreTransport>(&self, t: &mut T, e: End) -> Option<(u64, u32)> {
        self.get_sublink(t, e, Callback::GetRxSublinkMode)
    }

    /// `knvlinkCoreSetDlLinkModeCallback` (KCB :486-738). `Err` is stock's non-zero return.
    fn set_dl<T: CoreTransport>(
        &mut self,
        t: &mut T,
        e: End,
        mode: u64,
        flags: u32,
    ) -> Result<(), ()> {
        let l = self.link(e);
        if self.version(e) < version::V5_0 && !l.ioctrl {
            return Ok(());
        }
        // `knvlinkGetSupportedCoreLinkStateMask_GP100` is 0xFFFFFFFF on GA10x (`kernel_nvlink_gp100.c` A :397-403;
        // `g_kernel_nvlink_nvoc.c` A :965): every state below 32. `bSkipLinkTraining` (a regkey) is false.
        if mode >= 32 {
            return Ok(());
        }
        let cb = Callback::set_dl(mode, flags, (l.remote.device_type, l.remote.ip_ver_dlpl));
        let mut b = [0u8; CORE_CALLBACK_BYTES];
        if mode == dl::POST_INITOPTIMIZE {
            // KCB :583-662: resend until GSP-RM says the poll is done, a second apart. Stock sends the block GSP-RM
            // answered again, unchanged: so does this
            let _ = encode_callback(u32::from(e.link), &cb, &mut b);
            let mut polls = 0;
            loop {
                if t.control(usize::from(e.dev), CMD_CORE_CALLBACK, &mut b) != 0 {
                    return Err(());
                }
                if b[off::LINK_MODE_PARAMS] != 0 {
                    return Ok(());
                }
                polls += 1;
                if polls >= INITOPTIMIZE_MAX_POLLS {
                    return Err(());
                }
                t.sleep_ms(INITOPTIMIZE_POLL_DELAY_MS);
            }
        }
        if Self::callback(t, e, &cb, &mut b) != 0 {
            return Err(());
        }
        if mode == dl::POST_INITNEGOTIATE {
            // KCB :708-729
            let p = decode_post_initnegotiate(&b);
            let link = self.link_mut(e);
            link.initnegotiate_config_good = p.config_good;
            link.remote_sid = p.remote_sid;
            link.remote_device_type = p.remote_device_type;
            link.remote_link_id = p.remote_link_id;
            link.local_sid = p.local_sid;
        }
        Ok(())
    }

    /// `knvlinkCoreSetTx/RxSublinkModeCallback` (KCB :913-1050), with the sublink state each caches.
    fn set_sublink<T: CoreTransport>(
        &mut self,
        t: &mut T,
        e: End,
        is_tx: bool,
        mode: u64,
        flags: u32,
    ) -> Result<(), ()> {
        let sync = flags == SYNC;
        let cb = if is_tx {
            Callback::SetTxSublinkMode { mode, sync }
        } else {
            Callback::SetRxSublinkMode { mode, sync }
        };
        let mut b = [0u8; CORE_CALLBACK_BYTES];
        if Self::callback(t, e, &cb, &mut b) != 0 {
            return Err(());
        }
        let link = self.link_mut(e);
        if is_tx && matches!(mode, tx::COMMON_MODE | tx::EQ | tx::DATA_READY) {
            link.tx_sublink_state = mode;
        } else if !is_tx && matches!(mode, rx::RXCAL | rx::INIT_TERM) {
            link.rx_sublink_state = mode;
        }
        Ok(())
    }

    /// `knvlinkCoreSetRxSublinkDetectCallback` (KCB :1179-1225).
    fn set_rx_detect<T: CoreTransport>(&self, t: &mut T, e: End, flags: u32) -> Result<(), ()> {
        let mut b = [0u8; CORE_CALLBACK_BYTES];
        let cb = Callback::SetRxSublinkDetect {
            sync: flags == SYNC,
        };
        (Self::callback(t, e, &cb, &mut b) == 0)
            .then_some(())
            .ok_or(())
    }

    /// `knvlinkCoreGetRxSublinkDetectCallback` (KCB :1236-1287): keeps the lane mask whatever the status, and
    /// `bRxDetected` = the status was `NV_OK`.
    fn get_rx_detect<T: CoreTransport>(&mut self, t: &mut T, e: End) -> Result<(), ()> {
        let mut b = [0u8; CORE_CALLBACK_BYTES];
        let st = Self::callback(t, e, &Callback::GetRxSublinkDetect, &mut b);
        let link = self.link_mut(e);
        link.lane_rxdet_status_mask = idx::u32(&b, off::PARAMS);
        link.rx_detected = st == 0;
        (st == 0).then_some(()).ok_or(())
    }

    /// `knvlinkCoreWriteDiscoveryTokenCallback` below NVLink 4.0 (KCB :1299-1388).
    fn write_token<T: CoreTransport>(&self, t: &mut T, e: End) -> Result<(), ()> {
        let l = self.link(e);
        let cb = Callback::WriteDiscoveryToken {
            ip_ver_dlpl: l.ip_ver_dlpl,
            token: l.token,
        };
        let mut b = [0u8; CORE_CALLBACK_BYTES];
        (Self::callback(t, e, &cb, &mut b) == 0)
            .then_some(())
            .ok_or(())
    }

    /// `knvlinkCoreReadDiscoveryTokenCallback` below NVLink 4.0 (KCB :1394-1459).
    fn read_token<T: CoreTransport>(&self, t: &mut T, e: End) -> Option<u64> {
        let cb = Callback::ReadDiscoveryToken {
            ip_ver_dlpl: self.link(e).ip_ver_dlpl,
        };
        let mut b = [0u8; CORE_CALLBACK_BYTES];
        (Self::callback(t, e, &cb, &mut b) == 0).then(|| idx::u64(&b, off::TOKEN))
    }

    /// `knvlinkCoreTrainingCompleteCallback` (KCB :1468-1496): the status is only logged.
    fn training_complete<T: CoreTransport>(&self, t: &mut T, e: End) {
        let mut b = [0u8; CORE_CALLBACK_BYTES];
        let _ = Self::callback(t, e, &Callback::TrainingComplete, &mut b);
    }

    // --- core library: link-state checks and polls (`nvlink_link_mgmt.c`) -----------------------------------------

    /// `nvlink_core_check_link_state` for the DL states (`nvlink_link_mgmt.c` A :81-172).
    fn check_link_state<T: CoreTransport>(&self, t: &mut T, e: End, state: u64) -> bool {
        state < 32 && self.get_dl(t, e) == Some(state)
    }

    /// `nvlink_core_check_tx_sublink_state` / `_rx_` (A :184-312): OFF and SAFE exactly, HS or single-lane for HS.
    fn check_sublink_state<T: CoreTransport>(
        &self,
        t: &mut T,
        e: End,
        is_tx: bool,
        state: u64,
    ) -> bool {
        let cur = if is_tx {
            self.get_tx(t, e)
        } else {
            self.get_rx(t, e)
        };
        match cur {
            None => false,
            Some((m, _)) if state == tx::HS => m == tx::HS || m == tx::SINGLE_LANE,
            Some((m, _)) => m == state,
        }
    }

    /// `nvlink_core_poll_link_state` (A :325-370): a failed read keeps the last value (initially `~0`).
    fn poll_link_state<T: CoreTransport>(
        &self,
        t: &mut T,
        e: End,
        state: u64,
        mut timeout: u32,
    ) -> Result<(), u32> {
        if state >= 32 {
            return Err(NV_ERR_GENERIC);
        }
        let mut cur = u64::MAX;
        if let Some(m) = self.get_dl(t, e) {
            cur = m;
        }
        while cur != state {
            t.sleep_ms(1);
            timeout = timeout.wrapping_sub(1);
            if timeout == 0 {
                return Err(NV_ERR_INVALID_STATE);
            }
            if let Some(m) = self.get_dl(t, e) {
                cur = m;
            }
        }
        Ok(())
    }

    /// `nvlink_core_poll_tx_sublink_state` / `_rx_` (A :451-568).
    fn poll_sublink<T: CoreTransport>(
        &self,
        t: &mut T,
        e: End,
        is_tx: bool,
        state: u64,
        mut timeout: u32,
    ) -> Result<(), u32> {
        if self.version(e) >= version::V5_0 {
            return Ok(());
        }
        let read = |s: &Self, t: &mut T| {
            if is_tx {
                s.get_tx(t, e)
            } else {
                s.get_rx(t, e)
            }
        };
        let mut cur = (u64::MAX, u32::MAX);
        if let Some(v) = read(self, t) {
            cur = v;
        }
        while !(cur.0 == state && cur.1 == SUBSTATE_STABLE) {
            t.sleep_ms(1);
            timeout = timeout.wrapping_sub(1);
            if timeout == 0 {
                return Err(NV_ERR_INVALID_STATE);
            }
            if let Some(v) = read(self, t) {
                cur = v;
            }
        }
        Ok(())
    }

    // --- core library: OFF to SWCFG (`nvlink_initialize.c`) --------------------------------------------------------

    /// The "is the link in a bad state" reads of the ASYNC path (`nvlink_initialize.c` A :68-85 and the like): only
    /// logged by stock. `skip` says which links stock does not read.
    fn async_state_reads<T: CoreTransport, F: Fn(&Link) -> bool>(
        &self,
        t: &mut T,
        links: &[End],
        flags: u32,
        skip: F,
    ) {
        if flags != ASYNC {
            return;
        }
        for &e in links {
            if !skip(self.link(e)) {
                let _ = self.get_dl(t, e);
            }
        }
    }

    /// `nvlink_core_init_links_from_off_to_swcfg` (`nvlink_initialize.c` A :38-281), NVLink 3.x.
    pub fn init_links_from_off_to_swcfg<T: CoreTransport>(
        &mut self,
        t: &mut T,
        links: &[End],
        flags: u32,
    ) {
        if links.is_empty() {
            return;
        }
        // step 1: INITPHASE1 (:65-85)
        self.initphase1(t, links, flags);
        self.async_state_reads(t, links, flags, |_| false);
        // step 2.0: RX termination (:87-111)
        self.rx_init_term(t, links, flags);
        self.async_state_reads(t, links, flags, |l| l.rx_detected);
        // step 2.1: receiver detect (:113-142); 3.0 and 3.1 read it back serially inside `set_rx_detect`
        self.set_rx_detect_all(t, links, flags);
        // step 2.2 (:144-145): nothing for 3.0/3.1 (A :1042-1044)
        self.get_rx_detect_all(t, links);
        // TX common mode (:152-176)
        self.enable_common_mode(t, links, flags);
        self.async_state_reads(t, links, flags, |l| !l.rx_detected || l.tx_common_mode_fail);
        // RXCAL, common mode off, data ready (:178-208)
        self.calibrate(t, links, flags);
        self.disable_common_mode(t, links, flags);
        self.enable_data(t, links, flags);
        self.async_state_reads(t, links, flags, |l| !l.rx_detected || l.tx_common_mode_fail);
        // SAFE (:210-264)
        for &e in links {
            let l = *self.link(e);
            if !l.rx_detected || l.tx_common_mode_fail {
                continue;
            }
            let mode = self.get_dl(t, e).unwrap_or(0);
            if mode != dl::SAFE && mode != dl::HS {
                if l.fail {
                    continue;
                }
                if l.safe_retries > MAX_NUM_SAFE_RETRIES && self.version(e) < version::V3_0 {
                    self.link_mut(e).fail = true;
                    continue;
                }
                let _ = self.set_dl(t, e, dl::SAFE, flags);
                self.link_mut(e).safe_retries += 1;
            }
        }
        // poll for SAFE (:266-277)
        for &e in links {
            if self.wait_for_link_init(t, e).is_ok() {
                self.link_mut(e).in_l0 = true;
            }
        }
        // INITNEGOTIATE (:279-280)
        self.initnegotiate(t, links, flags);
    }

    /// `nvlink_core_initphase1` (A :610-733).
    fn initphase1<T: CoreTransport>(&mut self, t: &mut T, links: &[End], flags: u32) {
        for &e in links {
            if self.version(e) < version::V3_0 {
                continue;
            }
            // `get_uphy_load` is for 4.0+ only (:653-654); `bPhyUnlocked` stays false
            let tl = self.get_tl(t, e).unwrap_or(0);
            let dlm = self.get_dl(t, e).unwrap_or(0);
            let (mut txm, mut rxm) = (0, 0);
            if dlm != dl::RESET {
                txm = self.get_tx(t, e).map_or(0, |v| v.0);
                rxm = self.get_rx(t, e).map_or(0, |v| v.0);
            }
            if tl == dl::SLEEP || dlm == dl::RESET || (txm == tx::OFF && rxm == rx::OFF) {
                if self.link(e).fail {
                    continue;
                }
                let _ = self.set_dl(t, e, dl::INITPHASE1, flags);
            }
        }
    }

    /// The DL-state switch shared by the init steps: `Some(())` for the `default:` case, where the step acts.
    fn init_step_state<T: CoreTransport>(
        &self,
        t: &mut T,
        e: End,
        on_error: Option<u64>,
    ) -> Option<()> {
        let mode = match self.get_dl(t, e) {
            Some(m) => m,
            None => on_error?,
        };
        match mode {
            dl::SAFE | dl::HS | dl::FAULT | dl::RECOVERY | dl::FAIL => None,
            _ => Some(()),
        }
    }

    /// `nvlink_core_rx_init_term` (A :745-847): a failed read leaves OFF (`linkMode` is initialised to OFF).
    fn rx_init_term<T: CoreTransport>(&mut self, t: &mut T, links: &[End], flags: u32) {
        for &e in links {
            if self.version(e) < version::V2_2 || self.link(e).rx_detected {
                continue;
            }
            if self.init_step_state(t, e, Some(dl::OFF)).is_none()
                || self.link(e).rx_sublink_state == rx::RXCAL
            {
                continue;
            }
            let _ = self.set_sublink(t, e, false, rx::INIT_TERM, flags);
        }
    }

    /// `nvlink_core_set_rx_detect` (A :859-990).
    fn set_rx_detect_all<T: CoreTransport>(&mut self, t: &mut T, links: &[End], flags: u32) {
        for &e in links {
            if self.version(e) < version::V2_2 || self.link(e).rx_detected {
                continue;
            }
            let mode = self.get_dl(t, e).unwrap_or(dl::OFF);
            match mode {
                dl::SAFE | dl::HS => {
                    self.link_mut(e).rx_detected = true;
                    continue;
                }
                dl::FAULT | dl::RECOVERY | dl::FAIL => continue,
                _ => {}
            }
            if self.link(e).rx_sublink_state == rx::RXCAL {
                continue;
            }
            let _ = self.set_rx_detect(t, e, flags);
            // Bug 2546220: 3.0 and 3.1 read receiver detect back serially (:947-975)
            let v = self.version(e);
            if v == version::V3_0 || v == version::V3_1 {
                let _ = self.get_dl(t, e);
                if self.get_rx_detect(t, e).is_ok() {
                    self.link_mut(e).rx_detected = true;
                }
            }
        }
    }

    /// `nvlink_core_get_rx_detect` (A :1002-1112): 3.0 and 3.1 skip it.
    fn get_rx_detect_all<T: CoreTransport>(&mut self, t: &mut T, links: &[End]) {
        for &e in links {
            let v = self.version(e);
            if self.link(e).rx_detected || v == version::V3_0 || v == version::V3_1 {
                continue;
            }
            let mode = self.get_dl(t, e).unwrap_or(dl::OFF);
            match mode {
                dl::SAFE | dl::HS => {
                    self.link_mut(e).rx_detected = true;
                    continue;
                }
                dl::FAULT | dl::RECOVERY | dl::FAIL => continue,
                _ => {}
            }
            if self.link(e).rx_sublink_state == rx::RXCAL {
                continue;
            }
            if self.get_rx_detect(t, e).is_ok() {
                self.link_mut(e).rx_detected = true;
            }
        }
    }

    /// `nvlink_core_enable_common_mode` (A :1124-1228).
    fn enable_common_mode<T: CoreTransport>(&mut self, t: &mut T, links: &[End], flags: u32) {
        for &e in links {
            if !self.link(e).rx_detected || self.init_step_state(t, e, None).is_none() {
                continue;
            }
            if matches!(
                self.link(e).tx_sublink_state,
                tx::COMMON_MODE | tx::COMMON_MODE_DISABLE | tx::DATA_READY
            ) {
                continue;
            }
            if self
                .set_sublink(t, e, true, tx::COMMON_MODE, flags)
                .is_err()
            {
                self.link_mut(e).tx_common_mode_fail = true;
            }
        }
    }

    fn rx_and_common_mode(&self, e: End) -> bool {
        let l = self.link(e);
        l.rx_detected && !l.tx_common_mode_fail
    }

    /// `nvlink_core_calibrate_links` (A :1240-1338).
    fn calibrate<T: CoreTransport>(&mut self, t: &mut T, links: &[End], flags: u32) {
        for &e in links {
            if !self.rx_and_common_mode(e) || self.init_step_state(t, e, None).is_none() {
                continue;
            }
            if self.link(e).rx_sublink_state == rx::RXCAL {
                continue;
            }
            let _ = self.set_sublink(t, e, false, rx::RXCAL, flags);
        }
    }

    /// `nvlink_core_disable_common_mode` (A :1350-1453).
    fn disable_common_mode<T: CoreTransport>(&mut self, t: &mut T, links: &[End], flags: u32) {
        for &e in links {
            if !self.rx_and_common_mode(e) || self.init_step_state(t, e, None).is_none() {
                continue;
            }
            if matches!(
                self.link(e).tx_sublink_state,
                tx::COMMON_MODE_DISABLE | tx::DATA_READY
            ) {
                continue;
            }
            let _ = self.set_sublink(t, e, true, tx::COMMON_MODE_DISABLE, flags);
        }
    }

    /// `nvlink_core_enable_data` (A :1465-1565).
    fn enable_data<T: CoreTransport>(&mut self, t: &mut T, links: &[End], flags: u32) {
        for &e in links {
            if !self.rx_and_common_mode(e) || self.init_step_state(t, e, None).is_none() {
                continue;
            }
            if self.link(e).tx_sublink_state == tx::DATA_READY {
                continue;
            }
            let _ = self.set_sublink(t, e, true, tx::DATA_READY, flags);
        }
    }

    /// `nvlink_core_wait_for_link_init` (A :1722-1821).
    fn wait_for_link_init<T: CoreTransport>(&mut self, t: &mut T, e: End) -> Result<(), u32> {
        let l = *self.link(e);
        if l.tx_common_mode_fail || l.initphase5_fails {
            return Err(NV_ERR_INVALID_STATE);
        }
        let mode = self.get_dl(t, e).ok_or(NV_ERR_GENERIC)?;
        match mode {
            dl::FAULT | dl::RECOVERY | dl::FAIL => return Err(NV_ERR_INVALID_STATE),
            dl::SAFE | dl::HS => return Ok(()),
            // "Failing status is expected for non-initialized links"
            dl::OFF | dl::RESET => return Err(NV_ERR_GENERIC),
            _ => {}
        }
        self.link_mut(e).safe_transition_fail = false;
        let polled = self
            .poll_link_state(t, e, dl::SAFE, TRANSITION_SAFE_TIMEOUT)
            .and_then(|()| self.poll_sublink(t, e, true, tx::SAFE, TRANSITION_SAFE_TIMEOUT))
            .and_then(|()| self.poll_sublink(t, e, false, rx::SAFE, TRANSITION_SAFE_TIMEOUT));
        if polled.is_err() {
            self.link_mut(e).safe_transition_fail = true;
        }
        polled
    }

    /// `nvlink_core_initnegotiate` (A :1577-1712).
    fn initnegotiate<T: CoreTransport>(&mut self, t: &mut T, links: &[End], flags: u32) {
        for &e in links {
            let l = *self.link(e);
            if !l.rx_detected
                || l.tx_common_mode_fail
                || l.safe_transition_fail
                || l.initphase5_fails
            {
                continue;
            }
            if self.version(e) < version::V3_0 {
                continue;
            }
            if self.get_dl(t, e) == Some(dl::SAFE) && !self.link(e).fail {
                let _ = self.set_dl(t, e, dl::INITNEGOTIATE, flags);
            }
        }
        // Bug 2398907: CONFIG_GOOD can take up to 125 us (:1656-1657)
        t.sleep_ms(1);
        for &e in links {
            let l = *self.link(e);
            if !l.rx_detected || l.tx_common_mode_fail || l.safe_transition_fail {
                continue;
            }
            if self.version(e) < version::V3_0 {
                continue;
            }
            let Some(mode) = self.get_dl(t, e) else {
                continue;
            };
            if (mode == dl::SAFE || mode == dl::HS)
                && !self.link(e).fail
                && !self.link(e).initnegotiate_config_good
            {
                let _ = self.set_dl(t, e, dl::POST_INITNEGOTIATE, flags);
            }
        }
    }

    // --- core library: topology (`nvlink_discovery.c`, `nvlink_conn_mgmt.c`) ------------------------------------

    /// `nvlink_core_get_intranode_conn` (`nvlink_conn_mgmt.c` A :37-58).
    pub fn conn_of(&self, e: End) -> Option<(End, End)> {
        self.conns
            .iter()
            .take(usize::from(self.conn_count))
            .copied()
            .find(|c| c.0 == e || c.1 == e)
    }

    /// `nvlink_core_add_intranode_conn` (A :99-161).
    fn add_conn(&mut self, e0: End, e1: End) {
        if self.conn_of(e0).is_some() {
            return;
        }
        let n = usize::from(self.conn_count);
        if n >= MAX_CONNS {
            return;
        }
        self.conns[n] = (e0, e1);
        self.conn_count += 1;
        self.connected_endpoints += if e0 == e1 { 1 } else { 2 };
    }

    /// `_nvlink_core_all_links_initialized` (`nvlink_discovery.c` A :276-399). `txMode`/`rxMode` live across the
    /// loop as in stock (a failed read keeps the previous link's value; stock's start is uninitialised, 0 here).
    fn all_links_initialized<T: CoreTransport>(&mut self, t: &mut T) -> bool {
        if self.registered_endpoints == 0 {
            return true;
        }
        self.endpoints_in_fail = 0;
        self.endpoints_in_safe = 0;
        self.endpoints_in_active = 0;
        let (mut txm, mut rxm) = (0, 0);
        let mut all = [End::default(); MAX_CONNS];
        let n = self.all_links(&mut all);
        for &e in &all[..n] {
            if self.new_endpoints {
                let l = self.link_mut(e);
                l.safe_retries = 0;
                l.packet_injection_retries = 0;
            }
            if self.link(e).fail {
                if self.new_endpoints {
                    self.link_mut(e).fail = false;
                } else {
                    self.endpoints_in_fail += 1;
                }
                continue;
            }
            let Some(mode) = self.get_dl(t, e) else {
                continue;
            };
            if mode == dl::SAFE {
                if let Some(v) = self.get_tx(t, e) {
                    txm = v.0;
                }
                if let Some(v) = self.get_rx(t, e) {
                    rxm = v.0;
                }
                if txm == tx::OFF || rxm == rx::OFF {
                    continue;
                }
                self.link_mut(e).rx_detected = true;
                self.endpoints_in_safe += 1;
            } else if mode == dl::HS {
                self.link_mut(e).rx_detected = true;
                self.endpoints_in_active += 1;
            }
        }
        self.new_endpoints = false;
        self.registered_endpoints
            - self.endpoints_in_fail
            - self.endpoints_in_safe
            - self.endpoints_in_active
            == 0
    }

    fn all_found(&self) -> bool {
        self.connected_endpoints
            == self
                .registered_endpoints
                .wrapping_sub(self.not_connected_endpoints)
    }

    /// `_nvlink_core_discover_topology` (`nvlink_discovery.c` A :133-267): for NVLink 3.x with both SIDs known, the
    /// far end is the link whose local SID and number match this link's remote SID and link ID; otherwise the AN0
    /// token is written and read back on every link. `linkMode` lives across the loop as in stock.
    fn discover_topology<T: CoreTransport>(&mut self, t: &mut T) {
        self.not_connected_endpoints = 0;
        let mut all = [End::default(); MAX_CONNS];
        let n = self.all_links(&mut all);
        let mut mode = dl::OFF;
        for (i, &e0) in all[..n].iter().enumerate() {
            // the device loop's own "all found" check (:261-265), after a device's last link
            if i > 0 && all[i - 1].dev != e0.dev && self.all_found() {
                break;
            }
            let l0 = *self.link(e0);
            if !l0.rx_detected || l0.tx_common_mode_fail || self.conn_of(e0).is_some() {
                continue;
            }
            if l0.packet_injection_retries > MAX_NUM_PACKET_INJECTION_RETRIES {
                self.not_connected_endpoints += 1;
                continue;
            }
            if let Some(m) = self.get_dl(t, e0) {
                mode = m;
            }
            if mode != dl::SAFE && mode != dl::HS {
                self.not_connected_endpoints += 1;
                continue;
            }
            let sids = self.version(e0) >= version::V3_0 && l0.local_sid != 0 && l0.remote_sid != 0;
            if !sids {
                let _ = self.write_token(t, e0);
            }
            self.link_mut(e0).packet_injection_retries += 1;
            for &e1 in &all[..n] {
                let l1 = *self.link(e1);
                if !l1.rx_detected || l1.tx_common_mode_fail {
                    continue;
                }
                let token = if sids {
                    if l0.remote_sid == l1.local_sid && l0.remote_link_id == u32::from(e1.link) {
                        l0.token
                    } else {
                        0
                    }
                } else {
                    self.read_token(t, e1).unwrap_or(0)
                };
                if token == l0.token {
                    // R4 tokens on 3.0+: mark INITNEGOTIATE passed, or ALT training never starts (:234-243)
                    if self.version(e0) >= version::V3_0 && !sids {
                        self.link_mut(e0).initnegotiate_config_good = true;
                        self.link_mut(e1).initnegotiate_config_good = true;
                    }
                    self.add_conn(e0, e1);
                    break;
                }
            }
            // :254-258
            if self.all_found() {
                break;
            }
        }
    }

    /// `nvlink_core_discover_and_get_remote_end` (`nvlink_discovery.c` A :47-125) for NVLink 3.x.
    fn discover_and_get_remote_end<T: CoreTransport>(
        &mut self,
        t: &mut T,
        end: End,
        flags: u32,
        force: bool,
    ) -> Option<End> {
        if self.new_endpoints || force {
            if !self.all_links_initialized(t) {
                let mut all = [End::default(); MAX_CONNS];
                let n = self.all_links(&mut all);
                // below 4.0: `nvlink_core_init_links_from_off_to_swcfg` (:96-106)
                self.init_links_from_off_to_swcfg(t, &all[..n], flags);
            }
            self.discover_topology(t);
        }
        self.conn_of(end)
            .map(|c| if c.0 == end { c.1 } else { c.0 })
    }

    /// `nvlink_lib_discover_and_get_remote_conn_info` (`nvlink_kern_discovery_entry.c` A :182-283) and
    /// `nvlink_core_copy_intranode_conn_info` (`nvlink_conn_mgmt.c` A :521-551).
    pub fn discover_and_get_remote_conn_info<T: CoreTransport>(
        &mut self,
        t: &mut T,
        end: End,
        flags: u32,
        force: bool,
    ) -> ConnInfo {
        let Some(r) = self.discover_and_get_remote_end(t, end, flags, force) else {
            return ConnInfo::default();
        };
        let dev = &self.devices[usize::from(r.dev)];
        ConnInfo {
            connected: true,
            domain: dev.domain,
            bus: dev.bus,
            device: dev.device,
            function: 0,
            pci_device_id: dev.pci_device_id,
            chip_sid: self.link(r).local_sid,
            device_type: DEVICE_TYPE_GPU,
            uuid: dev.uuid,
            link_number: u32::from(r.link),
        }
    }

    // --- KernelNvlink: discovery and activation (KT) --------------------------------------------------------------

    /// `knvlinkCoreGetRemoteDeviceInfo_IMPL` (KT :72-285) on a GPU without NVSwitch or fabric manager: the core
    /// library's answer for each still-disconnected link, kept as the link's far end, then the CPU-side state of
    /// `_knvlinkActivateDiscoveredConns` / `_knvlinkActivateDiscoveredP2pConn` (KT :1565-1837) for each link that is
    /// now connected to a GPU. Gives the links whose connected state changed, on every device (bit `link` of entry
    /// `dev`): stock sends `UPDATE_LINK_CONNECTION` (`0x20800a82`) for each (KT :249-257, :1776-1784), which is S5's.
    pub fn get_remote_device_info<T: CoreTransport>(
        &mut self,
        t: &mut T,
        d: usize,
    ) -> [u64; MAX_DEVICES] {
        let mut changed = [0u64; MAX_DEVICES];
        if d >= usize::from(self.count) {
            return changed;
        }
        // IP 2.2 alone initialises asynchronously (KT :216-220)
        let flags = if self.devices[d].version == version::V2_2 {
            ASYNC
        } else {
            SYNC
        };
        let initial = self.devices[d].disconnected_links;
        for link in 0..MAX_LINKS as u8 {
            if initial & (1 << link) == 0 || !self.devices[d].links[usize::from(link)].registered {
                continue;
            }
            let e = End { dev: d as u8, link };
            let ci = self.discover_and_get_remote_conn_info(t, e, flags, false);
            let r = &mut self.link_mut(e).remote;
            if r.connected != ci.connected {
                changed[d] |= 1 << link;
            }
            r.connected = ci.connected;
            if ci.connected {
                r.domain = ci.domain;
                r.bus = ci.bus;
                r.device = ci.device;
                r.function = ci.function;
                r.pci_device_id = ci.pci_device_id;
                r.device_type = ci.device_type;
                r.link_number = ci.link_number;
                r.chip_sid = ci.chip_sid;
                r.uuid = ci.uuid;
            }
        }
        // `_knvlinkActivateDiscoveredConns`: the links that were disconnected and are now connected (KT :1589-1643)
        for link in 0..MAX_LINKS as u8 {
            let e = End { dev: d as u8, link };
            if initial & (1 << link) == 0 || !self.link(e).remote.connected {
                continue;
            }
            self.devices[d].disconnected_links &= !(1u64 << link);
            if self.link(e).remote.device_type == DEVICE_TYPE_GPU {
                self.activate_p2p_conn(e, &mut changed);
            }
        }
        changed
    }

    /// The registered device a far end's PCI identity names (KT :1723-1733: domain, bus, device, function 0).
    fn device_at(&self, r: &RemoteEndInfo) -> Option<usize> {
        (0..usize::from(self.count)).find(|&i| {
            let x = &self.devices[i];
            x.domain == r.domain && x.bus == r.bus && x.device == r.device && r.function == 0
        })
    }

    /// The CPU-side state of `_knvlinkActivateDiscoveredP2pConn` (KT :1707-1837). Its RPCs are S5's
    /// (stock divergence SD-302): `UPDATE_PEER_LINK_MASK` on this GPU (:1737) and on the peer (:1789),
    /// `UPDATE_LINK_CONNECTION` on the peer when its end was disconnected (:1776-1784; flagged in `changed`), and
    /// `knvlinkEnableLinksPostTopology_HAL`, a stub on GA10x.
    fn activate_p2p_conn(&mut self, e: End, changed: &mut [u64; MAX_DEVICES]) {
        let r = self.link(e).remote;
        let Some(d1) = self.device_at(&r) else {
            return;
        };
        let rl = r.link_number as usize;
        if rl >= MAX_LINKS || !self.devices[d1].links[rl].registered {
            return;
        }
        let d0 = usize::from(e.dev);
        let (local_sid, local_dlpl) = (self.link(e).local_sid, self.link(e).ip_ver_dlpl);
        let peer_dlpl = self.devices[d1].links[rl].ip_ver_dlpl;
        let dev0 = &self.devices[d0];
        // :1758-1770
        let near = RemoteEndInfo {
            connected: true,
            domain: dev0.domain,
            bus: dev0.bus,
            device: dev0.device,
            function: 0,
            pci_device_id: dev0.pci_device_id,
            device_type: DEVICE_TYPE_GPU,
            chip_sid: local_sid,
            link_number: u32::from(e.link),
            // the DLPL revisions are exchanged (:1772-1774)
            ip_ver_dlpl: local_dlpl,
            // :1805-1808
            uuid: dev0.uuid,
        };
        let (i0, i1) = (dev0.instance, self.devices[d1].instance);
        let far = &mut self.devices[d1].links[rl];
        if !far.remote.connected {
            changed[d1] |= 1 << rl;
        }
        far.remote = near;
        self.link_mut(e).remote.ip_ver_dlpl = peer_dlpl;
        self.devices[d1].disconnected_links &= !(1u64 << rl);
        // the lower GPU instance (or link number on loopback) is the master (:1816-1829), unless the other end
        // already is (`nvlink_lib_set_link_master`, `nvlink_kern_link_mgmt_entry.c` A :131-215)
        let far_end = End {
            dev: d1 as u8,
            link: rl as u8,
        };
        let (master, other) = if i0 < i1 || (i0 == i1 && usize::from(e.link) < rl) {
            (e, far_end)
        } else if i1 < i0 || (i1 == i0 && rl < usize::from(e.link)) {
            (far_end, e)
        } else {
            return;
        };
        if !self.link(other).master {
            self.link_mut(master).master = true;
        }
    }

    /// `KNVLINK_IS_LINK_CONNECTED_TO_GPU` (`generated/g_kernel_nvlink_nvoc.h` A :2363-2369).
    pub fn connected_to(&self, e: End, d1: usize) -> bool {
        let r = &self.link(e).remote;
        let x = &self.devices[d1];
        r.connected
            && r.domain == x.domain
            && r.bus == x.bus
            && r.device == x.device
            && r.function == 0
    }

    // --- core library: SWCFG to ACTIVE (`nvlink_kern_training_entry.c`, `nvlink_training.c`) ---------------------

    /// `nvlink_core_check_intranode_conn_state` for SAFE and HS (`nvlink_conn_mgmt.c` A :293-469), with stock's
    /// short-circuit order of reads.
    fn check_conn_state<T: CoreTransport>(
        &self,
        t: &mut T,
        c: (End, End),
        state: u64,
    ) -> Result<(), u32> {
        let (a, b) = c;
        let both = self.check_link_state(t, a, state) && self.check_link_state(t, b, state);
        if both {
            if state == dl::SAFE {
                if self.check_sublink_state(t, a, true, tx::OFF)
                    && self.check_sublink_state(t, b, true, tx::OFF)
                    && self.check_sublink_state(t, a, false, rx::OFF)
                    && self.check_sublink_state(t, b, false, rx::OFF)
                {
                    // pseudo-clean shutdown: sublinks OFF
                    return Err(NV_ERR_GENERIC);
                }
                let ok = self.check_sublink_state(t, a, true, tx::SAFE)
                    && self.check_sublink_state(t, b, true, tx::SAFE)
                    && self.check_sublink_state(t, a, false, rx::SAFE)
                    && self.check_sublink_state(t, b, false, rx::SAFE);
                return if ok {
                    Ok(())
                } else {
                    Err(NV_ERR_INVALID_STATE)
                };
            }
            // HS: below 4.0 the sublinks must be HS too
            if self.version(a) < version::V4_0
                && !(self.check_sublink_state(t, a, true, tx::HS)
                    && self.check_sublink_state(t, b, true, tx::HS)
                    && self.check_sublink_state(t, a, false, rx::HS)
                    && self.check_sublink_state(t, b, false, rx::HS))
            {
                return Err(NV_ERR_INVALID_STATE);
            }
            return Ok(());
        }
        if self.check_link_state(t, a, state) || self.check_link_state(t, b, state) {
            return Err(NV_ERR_INVALID_STATE);
        }
        Err(NV_ERR_GENERIC)
    }

    /// `nvlink_lib_train_links_from_swcfg_to_active` (`nvlink_kern_training_entry.c` A :161-360) for NVLink 3.x:
    /// the connections of `links` that passed INITNEGOTIATE and are in SAFE, then the ALT sequence.
    pub fn train_links_from_swcfg_to_active<T: CoreTransport>(
        &mut self,
        t: &mut T,
        links: &[End],
        flags: u32,
    ) -> u32 {
        // every link must have a connection, or nothing is trained (:227-250)
        if links.iter().any(|&e| self.conn_of(e).is_none()) {
            return NV_ERR_GENERIC;
        }
        let mut conns = [(End::default(), End::default()); MAX_CONNS];
        let mut n = 0;
        // one status, as stock's `status`: each state check overwrites it, and with no connection left to train it
        // is what the function returns (:281-299, :315-359): success when the last checked connection is already
        // HS, `NV_ERR_INVALID_STATE` for an HS/SAFE pair, the SAFE check's error otherwise
        let mut status = 0;
        for &e in links {
            let Some(c) = self.conn_of(e) else {
                continue;
            };
            let v3 = self.version(c.0) >= version::V3_0 || self.version(c.1) >= version::V3_0;
            if v3 && !self.link(e).initnegotiate_config_good {
                continue;
            }
            status = self.check_conn_state(t, c, dl::HS).err().unwrap_or(0);
            if status == 0 || status == NV_ERR_INVALID_STATE {
                continue;
            }
            status = self.check_conn_state(t, c, dl::SAFE).err().unwrap_or(0);
            if status != 0 {
                continue;
            }
            if !conns[..n].contains(&c) && n < MAX_CONNS {
                conns[n] = c;
                n += 1;
            }
        }
        if n == 0 {
            return status;
        }
        self.train_alt(t, &conns[..n], flags)
    }

    /// `nvlink_core_train_intranode_conns_from_swcfg_to_active_ALT` (`nvlink_training.c` A :1004-1181).
    fn train_alt<T: CoreTransport>(&mut self, t: &mut T, conns: &[(End, End)], flags: u32) -> u32 {
        let mut status = 0;
        let mut skip = [false; MAX_CONNS];
        for (i, c) in conns.iter().enumerate() {
            // HS on end0 implies both are HS (:1040-1047)
            if self.get_dl(t, c.0) == Some(dl::HS) {
                skip[i] = true;
            }
        }
        // INITOPTIMIZE, then POST_INITOPTIMIZE, on both ends (loopback: once) (:1050-1090)
        for mode in [dl::INITOPTIMIZE, dl::POST_INITOPTIMIZE] {
            for (i, &(a, b)) in conns.iter().enumerate() {
                if skip[i] {
                    continue;
                }
                let _ = self.set_dl(t, a, mode, flags);
                if a != b {
                    let _ = self.set_dl(t, b, mode, flags);
                }
            }
        }
        // PRE_HS on both ends (`_nvlink_core_set_link_pre_active_settings`, :1387-1398), then ACTIVE on end0 only:
        // the other end follows (:1092-1111)
        for (i, &(a, b)) in conns.iter().enumerate() {
            if skip[i] {
                continue;
            }
            let _ = self.set_dl(t, a, dl::PRE_HS, flags);
            let _ = self.set_dl(t, b, dl::PRE_HS, flags);
            let _ = self.set_dl(t, a, dl::HS, flags);
        }
        // poll end1 for HS, then training complete, TX POST_HS, TRAFFIC_SETUP, ENABLE_PM per end (:1113-1178)
        for (i, &(a, b)) in conns.iter().enumerate() {
            if skip[i] {
                continue;
            }
            if let Err(st) = self.poll_link_state(t, b, dl::HS, TRANSITION_HS_TIMEOUT) {
                status = st;
            }
            self.training_complete(t, a);
            if a != b {
                self.training_complete(t, b);
            }
            let _ = self.set_sublink(t, a, true, tx::POST_HS, flags);
            if a != b {
                let _ = self.set_sublink(t, b, true, tx::POST_HS, flags);
            }
            for mode in [dl::TRAFFIC_SETUP, dl::ENABLE_PM] {
                let _ = self.set_dl(t, a, mode, flags);
                if a != b {
                    let _ = self.set_dl(t, b, mode, flags);
                }
            }
        }
        status
    }

    /// `ARE_LINKS_TRAINED` (`0x20800a90`) with `bActiveOnly` for the enabled links of `d`, as KT sends it
    /// (:681-702, :768-787): the active links, or the failing status.
    fn links_active<T: CoreTransport>(
        &self,
        t: &mut T,
        layout: Layout,
        d: usize,
    ) -> Result<u64, u32> {
        let mut b = [0u8; 160];
        let mask = LinkMask([self.devices[d].enabled_links, 0]);
        let Some((n, sent)) = gsp::encode_are_links_trained(layout, mask, true, &mut b) else {
            return Err(NV_ERR_GENERIC);
        };
        let st = t.control(d, gsp::CMD_ARE_LINKS_TRAINED, &mut b[..n]);
        if st != 0 {
            return Err(st);
        }
        Ok(gsp::decode_links_trained(layout, &b[..n], sent).map_or(0, |m| m.0[0]))
    }

    /// `knvlinkTrainP2pLinksToActive_IMPL` (KT :588-818, B :614) from GPU `d0` to GPU `d1`, with no RTD3 (L2 is
    /// off on GA10x, `knvlinkPoweredUpForD3_TU102`), no regkey skip, no forced configuration and no fabric manager.
    /// `layout` is the booted GSP-RM's, for `ARE_LINKS_TRAINED` (A asks about the low 32 links, B about all).
    pub fn train_p2p_links_to_active<T: CoreTransport>(
        &mut self,
        t: &mut T,
        layout: Layout,
        d0: usize,
        d1: usize,
    ) -> TrainReport {
        let mut r = TrainReport::default();
        if d0 >= usize::from(self.count) || d1 >= usize::from(self.count) {
            r.status = NV_ERR_GENERIC;
            return r;
        }
        // Bug 3601144 (Ampere+): done when the links both ends say are initialized cover the connection. Stock walks
        // the second GPU's enabled links with the first GPU's link records (:661-671).
        let (mut local, mut remote) = (0u64, 0u64);
        for i in 0..MAX_LINKS {
            if self.devices[d1].enabled_links & (1 << i) == 0 {
                continue;
            }
            let e = End {
                dev: d0 as u8,
                link: i as u8,
            };
            if self.connected_to(e, d1) {
                local |= 1 << i;
                remote |= 1u64
                    .checked_shl(self.link(e).remote.link_number)
                    .unwrap_or(0);
            }
        }
        if self.devices[d0].initialized_links & local == local
            && self.devices[d1].initialized_links & remote == remote
        {
            r.skipped = true;
            return r;
        }
        let connected = |s: &Self| {
            (0..MAX_LINKS as u8)
                .filter(|&i| s.devices[d0].enabled_links & (1 << i) != 0)
                .filter(|&i| {
                    s.connected_to(
                        End {
                            dev: d0 as u8,
                            link: i,
                        },
                        d1,
                    )
                })
                .fold(0u64, |m, i| m | 1 << i)
        };
        let want = connected(self);
        let active = match self.links_active(t, layout, d0) {
            Ok(a) => a,
            Err(st) => {
                r.status = st;
                return r;
            }
        };
        // Bug 3424466: nothing to do when every connected link is active (:705-729)
        if want & !active == 0 {
            r.skipped = true;
            r.active = active;
            return r;
        }
        let mut links = [End::default(); MAX_CONNS];
        let mut n = 0;
        for i in 0..MAX_LINKS as u8 {
            if want & (1 << i) != 0 {
                links[n] = End {
                    dev: d0 as u8,
                    link: i,
                };
                n += 1;
            }
        }
        r.trained = want;
        // the core library's status is not looked at (:764-765)
        let _ = self.train_links_from_swcfg_to_active(t, &links[..n], ASYNC);
        match self.links_active(t, layout, d0) {
            Ok(a) => {
                r.active = a;
                // stock logs an NVLINK_ERROR Xid and a fatal-error event per link left behind (:802-811)
                if want & !a != 0 {
                    r.status = NV_ERR_INVALID_STATE;
                }
            }
            Err(st) => r.status = st,
        }
        r
    }
}

/// One GPU's GSP-RM as the core library's transport, for a library with that GPU alone registered (device 0): the
/// controls go through a [`gsp::ProbeTransport`] (GSP-RM's internal client and subdevice), and the first transport
/// error (a request left unanswered, a refused send) ends the conversation: every later request fails without being
/// sent and the sleeps are skipped, so the library runs out its loops without reaching GSP-RM again.
pub struct OneGpu<'a, T: gsp::ProbeTransport, S: FnMut(u32)> {
    t: &'a mut T,
    sleep: S,
    /// The first transport error (an errno).
    pub transport_error: Option<i32>,
    /// Controls sent, and those answered with a status other than `NV_OK` (or not copied back whole).
    pub sent: u32,
    pub failed: u32,
}

impl<'a, T: gsp::ProbeTransport, S: FnMut(u32)> OneGpu<'a, T, S> {
    pub fn new(t: &'a mut T, sleep: S) -> Self {
        OneGpu {
            t,
            sleep,
            transport_error: None,
            sent: 0,
            failed: 0,
        }
    }
}

impl<T: gsp::ProbeTransport, S: FnMut(u32)> CoreTransport for OneGpu<'_, T, S> {
    fn control(&mut self, dev: usize, cmd: u32, params: &mut [u8]) -> u32 {
        if dev != 0 || self.transport_error.is_some() {
            return NV_ERR_GENERIC;
        }
        self.sent += 1;
        let st = match self.t.control(cmd, params) {
            Ok((0, true)) => 0,
            Ok((0, false)) => NV_ERR_GENERIC,
            Ok((st, _)) => st,
            Err(e) => {
                self.transport_error = Some(e);
                NV_ERR_GENERIC
            }
        };
        if st != 0 {
            self.failed += 1;
        }
        st
    }

    fn sleep_ms(&mut self, ms: u32) {
        if self.transport_error.is_none() {
            (self.sleep)(ms);
        }
    }
}

impl DeviceId {
    /// The identity of a GPU from its RM GPU ID (`domain << 16 | bus << 8 | device`), `ipVerNvlink` and
    /// `PCIDeviceID`. The UUID stays zero until stock's `knvlinkCoreUpdateDeviceUUID` would set it (S5).
    pub const fn from_gpu_id(gpu_id: u32, version: u32, pci_device_id: u32) -> DeviceId {
        DeviceId {
            instance: 0,
            version,
            domain: gpu_id >> 16,
            bus: (gpu_id >> 8) as u8,
            device: gpu_id as u8,
            pci_device_id,
            uuid: [0; 16],
        }
    }
}

/// StateLoad's registration of one GPU from the state discovery kept (`knvlinkStateLoad_IMPL`, `kernel_nvlinkstate.c`
/// A :415 and :525-535): the device, then each enabled link in ascending order with its `ipVerDlPl`.
pub fn register_gpu(
    lib: &mut CoreLib,
    state: &super::nvlink_gsp_ctrl::KernelNvlinkLite,
    id: &DeviceId,
) -> Result<usize, RegisterError> {
    let d = lib.add_device(id)?;
    add_enabled_links(lib, d, state)?;
    Ok(d)
}

/// `knvlinkCoreAddLink` for each of `state`'s enabled links, in link order (`kernel_nvlinkstate.c` A :525-535).
pub fn add_enabled_links(
    lib: &mut CoreLib,
    d: usize,
    state: &super::nvlink_gsp_ctrl::KernelNvlinkLite,
) -> Result<(), RegisterError> {
    for link in 0..MAX_LINKS {
        if state.enabled.bit(link) {
            lib.add_link(d, link as u8, state.ip_ver_dlpl[link])?;
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "nvlink_core_sim.rs"]
pub(crate) mod sim;

#[cfg(test)]
#[path = "nvlink_core_tests.rs"]
mod tests;
