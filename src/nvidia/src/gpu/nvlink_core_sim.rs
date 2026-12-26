//! A simulated NVLink 3.x bridge between GPUs on GSP-RM, for the core-library tests: it answers
//! `NV2080_CTRL_CMD_INTERNAL_NVLINK_CORE_CALLBACK` (`0x20800a24`) and `ARE_LINKS_TRAINED` (`0x20800a90`) for each
//! simulated GPU, keeps every link's DL, TL and sublink states with stock's values (`nvlink.h` A :337-397), and
//! refuses a step out of the order stock's core library takes (`nvlink_initialize.c`, `nvlink_training.c`): a refused
//! step answers `NV_ERR_INVALID_STATE` and is recorded in [`Sim::violations`], which the tests require to be empty.
//!
//! Its model of what MINION does, for the steps stock's sequence depends on:
//! - receiver detect passes on a link whose far end exists and has its RX termination on;
//! - SAFE is reached once both ends asked for it, after the data-ready step;
//! - `POST_INITNEGOTIATE` answers CONFIG_GOOD with the SIDs once both ends sent INITNEGOTIATE (or no SIDs when
//!   [`Sim::sids`] is off, which makes the core library fall back to the AN0 tokens);
//! - `POST_INITOPTIMIZE` says done after [`Sim::optimize_polls`] requests once both ends sent INITOPTIMIZE;
//! - ACTIVE is asked on one end; the other end reads HS after [`Sim::hs_delay`] more `GET_DL_LINK_MODE` reads.

extern crate std;
use std::boxed::Box;
use std::format;
use std::string::String;
use std::vec::Vec;

use super::super::nvlink_ce as ce;
use super::super::nvlink_gsp::{self as gsp, Layout, LinkMask};
use super::super::nvlink_stateload as sl;
use super::*;

/// One link of a simulated GPU.
#[derive(Clone, Copy, Debug, Default)]
pub struct SimLink {
    pub present: bool,
    /// The far end, if a bridge connects it.
    pub peer: Option<(usize, usize)>,
    pub dl: u64,
    pub tl: u64,
    pub tx: u64,
    pub rx: u64,
    pub ip_ver_dlpl: u32,
    pub initphase1: bool,
    pub init_term: bool,
    pub rxdet_set: bool,
    pub rx_detected: bool,
    pub safe_asked: bool,
    pub initnegotiate: bool,
    pub config_good: bool,
    pub initoptimize: bool,
    pub optimize_polls: u32,
    pub optimized: bool,
    pub pre_hs: bool,
    pub hs_reads_left: u32,
    pub training_complete: bool,
    pub post_hs: bool,
    pub traffic_setup: bool,
    pub pm: bool,
    pub token: u64,
}

/// What the simulated GSP-RMs saw: `(GPU, line)`, one per control or sleep.
pub struct Sim {
    pub layout: Layout,
    pub gpus: Vec<[SimLink; MAX_LINKS]>,
    /// The system ID MINION reports for each GPU.
    pub sid: Vec<u64>,
    pub sids: bool,
    pub optimize_polls: u32,
    pub hs_delay: u32,
    pub log: Vec<String>,
    pub violations: Vec<String>,
    /// Fail the n-th control (0-based) with this status.
    pub fail_at: Option<(usize, u32)>,
    /// Every control from the n-th on fails, as a dead transport would.
    pub dead_from: Option<usize>,
    pub controls: usize,
    pub slept_ms: u64,
    /// What GSP-RM answers to StateLoad's controls (`nvlink_stateload`), the same for every GPU.
    pub sync_answer: sl::SyncOut,
    /// From the n-th SYNC on (0-based, counted over every GPU), this answer in place of `sync_answer`.
    pub sync_answer_from: Option<(usize, sl::SyncOut)>,
    pub syncs: usize,
    pub init_disabled_answer: u32,
    pub link_speed: u32,
    pub fabric_addr: u64,
    /// Every GPU that got `ENABLE_LINKS`.
    pub links_enabled: Vec<bool>,
    /// Refuse a `CORE_CALLBACK` to a GPU before its `ENABLE_LINKS` (stock's order: `kernel_nvlinkstate.c` A :546, and
    /// the core library only runs after StateLoad).
    pub enable_required: bool,
    /// What GSP-RM answers to the CE remap's queries (`nvlink_ce`), the same for every GPU: the FBHUB PCEs, each
    /// HSHUB's PCEs, the HSHUB of each link, and the stubbed CE mask.
    pub ce_fb_pces: u32,
    pub ce_hub_pces: [u32; 2],
    pub ce_hub_of_link: [u8; MAX_LINKS],
    pub ce_stubbed: u32,
}

const NV_OK: u32 = 0;

/// A GA102 of GPU instance `instance` on bus `bus`.
pub fn gpu(instance: u32, bus: u8) -> DeviceId {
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
pub fn library(gpus: usize, links: u8) -> Box<CoreLib> {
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

impl Sim {
    /// `gpus` GPUs with links `0..links` each, every link's DL in RESET with its TL and sublinks OFF, IP DLPL 6
    /// (NVLink 3.1); no bridge. RESET is what GSP-RM reports on a GA102 before INITPHASE1: on one with no bridge,
    /// `ga10x_nvlink=train` sent 44 requests (0x2c), not the 52 an OFF start gives, because stock's INITPHASE1 step
    /// reads no TX/RX mode of a link in RESET (`nvlink_initialize.c` A :655-668).
    pub fn new(gpus: usize, links: usize) -> Sim {
        let mut l = SimLink {
            present: true,
            dl: dl::RESET,
            tl: dl::OFF,
            tx: tx::OFF,
            rx: rx::OFF,
            ip_ver_dlpl: version::V3_1,
            ..SimLink::default()
        };
        l.present = true;
        let mut row = [SimLink::default(); MAX_LINKS];
        for slot in row.iter_mut().take(links) {
            *slot = l;
        }
        Sim {
            layout: Layout::R580,
            gpus: (0..gpus).map(|_| row).collect(),
            sid: (0..gpus as u64)
                .map(|g| 0x5100_0000_0000_0001 + g)
                .collect(),
            sids: true,
            optimize_polls: 1,
            hs_delay: 0,
            log: Vec::new(),
            violations: Vec::new(),
            fail_at: None,
            dead_from: None,
            controls: 0,
            slept_ms: 0,
            sync_answer: sl::SyncOut::default(),
            sync_answer_from: None,
            syncs: 0,
            init_disabled_answer: 0,
            link_speed: 0,
            fabric_addr: sl::INVALID_FABRIC_ADDR,
            links_enabled: (0..gpus).map(|_| false).collect(),
            enable_required: false,
            ce_fb_pces: 0x3,
            ce_hub_pces: [0x3c, 0],
            ce_hub_of_link: [0; MAX_LINKS],
            ce_stubbed: 0,
        }
    }

    /// A bridge between GPU `a`'s link `la` and GPU `b`'s link `lb`.
    pub fn wire(&mut self, a: usize, la: usize, b: usize, lb: usize) {
        self.gpus[a][la].peer = Some((b, lb));
        self.gpus[b][lb].peer = Some((a, la));
    }

    fn peer(&self, g: usize, l: usize) -> Option<&SimLink> {
        self.gpus[g][l].peer.map(|(pg, pl)| &self.gpus[pg][pl])
    }

    fn refuse(&mut self, g: usize, l: usize, what: &str) -> u32 {
        self.violations.push(format!("{g}:{l} {what}"));
        NV_ERR_INVALID_STATE
    }

    /// One `0x20800a24` on GPU `g`.
    fn core_callback(&mut self, g: usize, b: &mut [u8]) -> u32 {
        let Some((link, cb)) = decode_callback(b) else {
            self.violations.push(format!("{g}: undecodable callback"));
            return NV_ERR_GENERIC;
        };
        let l = link as usize;
        self.log.push(format!("{g}:{l} {}", describe(&cb)));
        if self.enable_required && !self.links_enabled[g] {
            return self.refuse(g, l, "callback before ENABLE_LINKS");
        }
        if l >= MAX_LINKS || !self.gpus[g][l].present {
            return self.refuse(g, l, "no such link");
        }
        let has_peer = self.gpus[g][l].peer.is_some();
        match cb {
            Callback::GetDlLinkMode => {
                let me = &mut self.gpus[g][l];
                if me.hs_reads_left > 0 {
                    me.hs_reads_left -= 1;
                    if me.hs_reads_left == 0 {
                        me.dl = dl::HS;
                    }
                }
                idx::put_u32(b, off::PARAMS, me.dl as u32);
            }
            Callback::GetTlLinkMode => idx::put_u32(b, off::PARAMS, self.gpus[g][l].tl as u32),
            Callback::GetTxSublinkMode | Callback::GetRxSublinkMode => {
                let me = &self.gpus[g][l];
                let m = if matches!(cb, Callback::GetTxSublinkMode) {
                    me.tx
                } else {
                    me.rx
                };
                // stock's defaults are in the request (OFF, STABLE)
                if idx::u32(b, off::PARAMS) != 7 || idx::u32(b, off::SUB_MODE) != SUBSTATE_STABLE {
                    return self.refuse(g, l, "sublink getter without stock's defaults");
                }
                idx::put_u32(b, off::PARAMS, m as u32);
                idx::put_u32(b, off::SUB_MODE, SUBSTATE_STABLE);
            }
            Callback::SetDlLinkMode {
                mode,
                link_mode,
                pre_hs,
                ..
            } => return self.set_dl(g, l, mode, link_mode, pre_hs, b),
            Callback::SetTlLinkMode { .. } => {
                return self.refuse(g, l, "SET_TL is not in the NVLink 3.x sequence")
            }
            Callback::SetTxSublinkMode { mode, .. } => {
                let me = self.gpus[g][l];
                let ok = match mode {
                    tx::COMMON_MODE => me.rx_detected,
                    tx::COMMON_MODE_DISABLE => me.rx == rx::RXCAL,
                    tx::DATA_READY => me.tx == tx::COMMON_MODE_DISABLE,
                    tx::POST_HS => me.training_complete,
                    _ => false,
                };
                if !ok {
                    return self.refuse(g, l, &format!("SET_TX {mode:#x} out of order"));
                }
                let me = &mut self.gpus[g][l];
                if mode == tx::POST_HS {
                    me.post_hs = true;
                } else {
                    me.tx = mode;
                }
            }
            Callback::SetRxSublinkMode { mode, .. } => {
                let me = self.gpus[g][l];
                let ok = match mode {
                    rx::INIT_TERM => me.initphase1,
                    rx::RXCAL => me.tx == tx::COMMON_MODE,
                    _ => false,
                };
                if !ok {
                    return self.refuse(g, l, &format!("SET_RX {mode:#x} out of order"));
                }
                let me = &mut self.gpus[g][l];
                if mode == rx::INIT_TERM {
                    me.init_term = true;
                } else {
                    me.rx = mode;
                }
            }
            Callback::SetRxSublinkDetect { .. } => {
                if !self.gpus[g][l].init_term {
                    return self.refuse(g, l, "RXDET before INIT_TERM");
                }
                self.gpus[g][l].rxdet_set = true;
            }
            Callback::GetRxSublinkDetect => {
                if !self.gpus[g][l].rxdet_set {
                    return self.refuse(g, l, "RXDET status before RXDET");
                }
                let found = has_peer && self.peer(g, l).is_some_and(|p| p.init_term);
                self.gpus[g][l].rx_detected = found;
                // a GA102 link has four lanes
                idx::put_u32(b, off::PARAMS, if found { 0xf } else { 0 });
                if !found {
                    return NV_ERR_GENERIC;
                }
            }
            Callback::WriteDiscoveryToken { token, .. } => self.gpus[g][l].token = token,
            Callback::ReadDiscoveryToken { .. } => {
                let t = self.peer(g, l).map_or(0, |p| p.token);
                idx::put_u64(b, off::TOKEN, t);
            }
            Callback::TrainingComplete => {
                if self.gpus[g][l].dl != dl::HS {
                    return self.refuse(g, l, "TRAINING_COMPLETE before HS");
                }
                self.gpus[g][l].training_complete = true;
            }
            Callback::GetUphyLoad => return self.refuse(g, l, "GET_UPHY_LOAD is NVLink 4.0+ only"),
        }
        NV_OK
    }

    fn set_dl(
        &mut self,
        g: usize,
        l: usize,
        mode: u64,
        link_mode: u32,
        pre_hs: (u32, u32),
        b: &mut [u8],
    ) -> u32 {
        let me = self.gpus[g][l];
        let peer = self.gpus[g][l].peer;
        let expected_link_mode = match mode {
            dl::OFF
            | dl::PRE_HS
            | dl::INITPHASE1
            | dl::POST_INITNEGOTIATE
            | dl::POST_INITOPTIMIZE => mode as u32,
            _ => 0,
        };
        if link_mode != expected_link_mode {
            return self.refuse(
                g,
                l,
                &format!("SET_DL {mode:#x} with linkMode {link_mode:#x}"),
            );
        }
        let ok = match mode {
            dl::INITPHASE1 => {
                me.dl == dl::OFF || me.dl == dl::RESET || (me.tx == tx::OFF && me.rx == rx::OFF)
            }
            dl::SAFE => me.tx == tx::DATA_READY,
            dl::INITNEGOTIATE => me.dl == dl::SAFE,
            dl::POST_INITNEGOTIATE => me.initnegotiate,
            dl::INITOPTIMIZE => me.config_good && me.dl == dl::SAFE,
            dl::POST_INITOPTIMIZE => me.initoptimize,
            dl::PRE_HS => me.optimized,
            dl::HS => me.pre_hs && peer.is_some_and(|(pg, pl)| self.gpus[pg][pl].pre_hs),
            dl::TRAFFIC_SETUP => me.post_hs,
            dl::ENABLE_PM => me.traffic_setup,
            _ => false,
        };
        if !ok {
            return self.refuse(g, l, &format!("SET_DL {mode:#x} out of order"));
        }
        match mode {
            dl::INITPHASE1 => self.gpus[g][l].initphase1 = true,
            dl::SAFE => {
                self.gpus[g][l].safe_asked = true;
                if let Some((pg, pl)) = peer {
                    if self.gpus[pg][pl].safe_asked {
                        for (x, y) in [(g, l), (pg, pl)] {
                            let s = &mut self.gpus[x][y];
                            s.dl = dl::SAFE;
                            s.tx = tx::SAFE;
                            s.rx = rx::SAFE;
                        }
                    }
                }
            }
            dl::INITNEGOTIATE => self.gpus[g][l].initnegotiate = true,
            dl::POST_INITNEGOTIATE => {
                let (pg, pl) = peer.unwrap_or((g, l));
                let good = self.gpus[pg][pl].initnegotiate;
                self.gpus[g][l].config_good = good;
                b[off::LINK_MODE_PARAMS] = u8::from(good);
                if good && self.sids {
                    idx::put_u64(b, off::REMOTE_SID, self.sid[pg]);
                    idx::put_u32(b, off::REMOTE_DEVICE_TYPE, DEVICE_TYPE_GPU);
                    idx::put_u32(b, off::REMOTE_LINK_ID, pl as u32);
                    idx::put_u64(b, off::LOCAL_SID, self.sid[g]);
                }
            }
            dl::INITOPTIMIZE => self.gpus[g][l].initoptimize = true,
            dl::POST_INITOPTIMIZE => {
                let peer_started = peer.is_some_and(|(pg, pl)| self.gpus[pg][pl].initoptimize);
                let s = &mut self.gpus[g][l];
                s.optimize_polls += 1;
                let done = peer_started && s.optimize_polls >= self.optimize_polls;
                s.optimized |= done;
                b[off::LINK_MODE_PARAMS] = u8::from(done);
            }
            dl::PRE_HS => {
                let (pg, pl) = peer.unwrap_or((g, l));
                if pre_hs != (DEVICE_TYPE_GPU, self.gpus[pg][pl].ip_ver_dlpl) {
                    return self.refuse(
                        g,
                        l,
                        &format!("PRE_HS with remote (type, DLPL) {pre_hs:?}"),
                    );
                }
                self.gpus[g][l].pre_hs = true;
            }
            dl::HS => {
                let (pg, pl) = peer.unwrap_or((g, l));
                for (x, y) in [(g, l), (pg, pl)] {
                    let s = &mut self.gpus[x][y];
                    s.tx = tx::HS;
                    s.rx = rx::HS;
                }
                self.gpus[g][l].dl = dl::HS;
                if self.hs_delay == 0 {
                    self.gpus[pg][pl].dl = dl::HS;
                } else {
                    self.gpus[pg][pl].hs_reads_left = self.hs_delay;
                }
            }
            dl::TRAFFIC_SETUP => self.gpus[g][l].traffic_setup = true,
            dl::ENABLE_PM => self.gpus[g][l].pm = true,
            _ => {}
        }
        NV_OK
    }

    fn are_links_trained(&mut self, g: usize, b: &mut [u8]) -> u32 {
        let Some((mask, active_only)) = gsp::are_links_trained_request(self.layout, b) else {
            self.violations
                .push(format!("{g}: short ARE_LINKS_TRAINED"));
            return NV_ERR_GENERIC;
        };
        self.log.push(format!(
            "{g} ARE_LINKS_TRAINED {:#x} active_only={active_only}",
            mask.0[0]
        ));
        // `bIsLinkActive[]`: A at 5, B at 25 (C offsetof probe; `nvlink_gsp_tests.rs` `trained_reply`)
        let base = if self.layout == Layout::R580 { 5 } else { 25 };
        for i in 0..MAX_LINKS {
            let l = &self.gpus[g][i];
            // active: HS on both ends, and the post-training steps done here
            let far_hs = self.peer(g, i).is_some_and(|p| p.dl == dl::HS);
            if mask.bit(i) {
                b[base + i] = u8::from(l.dl == dl::HS && far_hs && l.pm);
            }
        }
        NV_OK
    }
}

/// The log line of a request.
pub fn describe(cb: &Callback) -> String {
    let s = |sync: bool| if sync { " sync" } else { "" };
    match *cb {
        Callback::GetDlLinkMode => "GET_DL".into(),
        Callback::SetDlLinkMode { mode, sync, .. } => {
            format!("SET_DL {}{}", dl_name(mode), s(sync))
        }
        Callback::GetTlLinkMode => "GET_TL".into(),
        Callback::SetTlLinkMode { mode, sync } => format!("SET_TL {mode:#x}{}", s(sync)),
        Callback::GetTxSublinkMode => "GET_TX".into(),
        Callback::SetTxSublinkMode { mode, sync } => format!("SET_TX {}{}", tx_name(mode), s(sync)),
        Callback::GetRxSublinkMode => "GET_RX".into(),
        Callback::SetRxSublinkMode { mode, sync } => format!("SET_RX {}{}", rx_name(mode), s(sync)),
        Callback::GetRxSublinkDetect => "GET_RXDET".into(),
        Callback::SetRxSublinkDetect { sync } => format!("SET_RXDET{}", s(sync)),
        Callback::WriteDiscoveryToken { .. } => "WRITE_TOKEN".into(),
        Callback::ReadDiscoveryToken { .. } => "READ_TOKEN".into(),
        Callback::TrainingComplete => "TRAINING_COMPLETE".into(),
        Callback::GetUphyLoad => "GET_UPHY_LOAD".into(),
    }
}

fn dl_name(m: u64) -> String {
    match m {
        dl::OFF => "OFF".into(),
        dl::RESET => "RESET".into(),
        dl::HS => "HS".into(),
        dl::SAFE => "SAFE".into(),
        dl::ENABLE_PM => "ENABLE_PM".into(),
        dl::PRE_HS => "PRE_HS".into(),
        dl::TRAFFIC_SETUP => "TRAFFIC_SETUP".into(),
        dl::INITPHASE1 => "INITPHASE1".into(),
        dl::INITNEGOTIATE => "INITNEGOTIATE".into(),
        dl::POST_INITNEGOTIATE => "POST_INITNEGOTIATE".into(),
        dl::INITOPTIMIZE => "INITOPTIMIZE".into(),
        dl::POST_INITOPTIMIZE => "POST_INITOPTIMIZE".into(),
        _ => format!("{m:#x}"),
    }
}

fn tx_name(m: u64) -> String {
    match m {
        tx::COMMON_MODE => "COMMON_MODE".into(),
        tx::COMMON_MODE_DISABLE => "COMMON_MODE_DISABLE".into(),
        tx::DATA_READY => "DATA_READY".into(),
        tx::POST_HS => "POST_HS".into(),
        _ => format!("{m:#x}"),
    }
}

fn rx_name(m: u64) -> String {
    match m {
        rx::RXCAL => "RXCAL".into(),
        rx::INIT_TERM => "INIT_TERM".into(),
        _ => format!("{m:#x}"),
    }
}

fn mask(m: LinkMask) -> String {
    if m.0[1] == 0 {
        format!("{:#x}", m.0[0])
    } else {
        format!("{:#x}_{:016x}", m.0[1], m.0[0])
    }
}

impl Sim {
    /// The discovered links of GPU `g`: its present links.
    pub fn discovered(&self, g: usize) -> LinkMask {
        let mut m = LinkMask::default();
        for (i, l) in self.gpus[g].iter().enumerate() {
            if l.present {
                m.set(i);
            }
        }
        m
    }

    /// One of StateLoad's controls on GPU `g` (`nvlink_stateload`); `None` for another control. Every request must
    /// have the layout's size and stock's content.
    fn stateload_control(&mut self, g: usize, cmd: u32, b: &mut [u8]) -> Option<u32> {
        if !sl::is_stateload_command(cmd) || cmd == gsp::CMD_ARE_LINKS_TRAINED {
            return None;
        }
        if b.len() != sl::param_bytes(self.layout, cmd) {
            self.violations
                .push(format!("{g}: {cmd:#x} has {} B", b.len()));
            return Some(NV_ERR_GENERIC);
        }
        let zero = |b: &[u8]| b.iter().all(|&x| x == 0);
        match cmd {
            gsp::CMD_GET_NVLINK_DEVICE_INFO => {
                if !zero(b) {
                    self.violations.push(format!("{g}: device info input"));
                }
                self.log.push(format!("{g} DEVICE_INFO"));
                // the header offsets, as `nvlink_gsp_tests.rs` `device_reply` writes them
                let d = self.discovered(g);
                idx::put_u32(b, 0, 1); // ioctrlMask
                b[4] = 1; // ioctrlNumEntries
                let (ip, max, link0) = match self.layout {
                    Layout::R580 => {
                        idx::put_u64(b, 16, d.0[0]);
                        (24, 28, 32)
                    }
                    Layout::R620 => {
                        b[16] = 2;
                        idx::put_u64(b, 24, d.0[0]);
                        idx::put_u64(b, 32, d.0[1]);
                        (40, 44, 88)
                    }
                };
                idx::put_u32(b, ip, version::V3_1);
                idx::put_u32(b, max, MAX_LINKS as u32);
                for (i, l) in self.gpus[g].iter().enumerate() {
                    if l.present {
                        let o = link0 + 16 * i;
                        b[o] = 1;
                        b[o + 1] = i as u8;
                        idx::put_u32(b, o + 12, l.ip_ver_dlpl);
                    }
                }
            }
            sl::CMD_SYNC_LINK_MASKS_AND_VBIOS_INFO => {
                let m = sl::sync_request(self.layout, b)?;
                self.log.push(format!(
                    "{g} SYNC discovered={} connected={} sensable={} bridged={:#x}",
                    mask(m.discovered),
                    mask(m.connected),
                    mask(m.bridge_sensable),
                    m.bridged
                ));
                let answer = match self.sync_answer_from {
                    Some((n, a)) if self.syncs >= n => a,
                    _ => self.sync_answer,
                };
                self.syncs += 1;
                sl::encode_sync_reply(self.layout, &answer, b)?;
            }
            sl::CMD_PROCESS_INIT_DISABLED_LINKS => {
                if !zero(b) {
                    self.violations.push(format!("{g}: init-disabled input"));
                }
                self.log.push(format!("{g} PROCESS_INIT_DISABLED_LINKS"));
                let words = if self.layout == Layout::R580 { 1 } else { 2 };
                gsp::put_link_mask(
                    b,
                    8,
                    words,
                    LinkMask([u64::from(self.init_disabled_answer), 0]),
                );
            }
            sl::CMD_PROGRAM_LINK_SPEED => {
                if !zero(b) {
                    self.violations.push(format!("{g}: link speed input"));
                }
                self.log.push(format!("{g} PROGRAM_LINK_SPEED"));
                idx::put_u32(b, 8, self.link_speed);
            }
            sl::CMD_ENABLE_LINKS => {
                self.log.push(format!("{g} ENABLE_LINKS"));
                self.links_enabled[g] = true;
            }
            sl::CMD_GET_SET_NVSWITCH_FABRIC_ADDR => {
                self.log.push(format!(
                    "{g} FABRIC_ADDR bGet={} addr={:#x}",
                    b[0],
                    idx::u64(b, 8)
                ));
                idx::put_u64(b, 8, self.fabric_addr);
            }
            sl::CMD_SYNC_EXTERNAL_FABRIC_MGMT => {
                self.log
                    .push(format!("{g} SYNC_EXTERNAL_FABRIC_MGMT {}", b[0]));
            }
            sl::CMD_PROGRAM_BUFFERREADY => {
                self.log.push(format!(
                    "{g} BUFFERREADY flags={} bSysmem={} peerLinkMask={:#x}",
                    idx::u32(b, 0),
                    b[4],
                    idx::u64(b, 8)
                ));
            }
            _ => return None,
        }
        Some(NV_OK)
    }
}

impl Sim {
    /// The activation RPCs (`UPDATE_LINK_CONNECTION`, `UPDATE_PEER_LINK_MASK`, `UPDATE_CURRENT_CONFIG`) on GPU `g`,
    /// each logged with what it carries; a block of another size is a violation.
    fn activation(&mut self, g: usize, cmd: u32, b: &mut [u8]) -> u32 {
        let want = library_param_bytes(self.layout, cmd);
        if b.len() != want {
            self.violations
                .push(format!("{g}: {cmd:#x} has {} B", b.len()));
            return NV_ERR_GENERIC;
        }
        match cmd {
            CMD_UPDATE_LINK_CONNECTION => {
                let line = if b[39] != 0 {
                    format!(
                        "{g} UPDATE_LINK_CONNECTION link={} connected remote={:02x}:{} type={} sid={:#x} pci={:#x} lanes={:#x}",
                        idx::u32(b, 16),
                        b[36],
                        idx::u32(b, 24),
                        idx::u64(b, 0),
                        idx::u64(b, 8),
                        idx::u32(b, 28),
                        idx::u32(b, 20)
                    )
                } else {
                    format!(
                        "{g} UPDATE_LINK_CONNECTION link={} disconnected lanes={:#x}",
                        idx::u32(b, 16),
                        idx::u32(b, 20)
                    )
                };
                self.log.push(line);
            }
            CMD_UPDATE_PEER_LINK_MASK => {
                if b[4..8].iter().any(|&x| x != 0) {
                    self.violations.push(format!("{g}: peer link mask padding"));
                }
                self.log.push(format!(
                    "{g} UPDATE_PEER_LINK_MASK inst={} mask={:#x}",
                    idx::u32(b, 0),
                    idx::u64(b, 8)
                ));
            }
            _ => {
                if b[0] != 0 {
                    self.violations.push(format!("{g}: current config input"));
                }
                self.log.push(format!("{g} UPDATE_CURRENT_CONFIG"));
            }
        }
        NV_OK
    }
}

impl Sim {
    /// The CE remap's controls on GPU `g` (`kceTopLevelPceLceMappingsUpdate_IMPL`, `kernel_ce.c` A :708-823), each
    /// logged with what it carries; a block of another size or an input stock does not send is a violation.
    fn ce_control(&mut self, g: usize, cmd: u32, b: &mut [u8]) -> u32 {
        if b.len() != library_param_bytes(self.layout, cmd) {
            self.violations
                .push(format!("{g}: {cmd:#x} has {} B", b.len()));
            return NV_ERR_GENERIC;
        }
        let line = match cmd {
            ce::CMD_CE_UPDATE_CLASS_DB => {
                idx::put_u32(b, 0, self.ce_stubbed);
                format!("{g} CE_UPDATE_CLASS_DB")
            }
            ce::CMD_CE_GET_HUB_PCE_MASK_V2 => {
                if b.iter().any(|&x| x != 0) {
                    self.violations.push(format!("{g}: hub PCE mask input"));
                }
                for (h, &m) in self.ce_hub_pces.iter().enumerate() {
                    idx::put_u32(b, 4 * h, m);
                }
                idx::put_u32(b, 0x80, self.ce_fb_pces);
                format!("{g} CE_GET_HUB_PCE_MASK_V2")
            }
            ce::CMD_HSHUB_GET_SYSMEM_NVLINK_MASK => {
                idx::put_u32(b, 0, 0);
                format!("{g} HSHUB_GET_SYSMEM_NVLINK_MASK")
            }
            ce::CMD_HSHUB_GET_HSHUB_ID_FOR_LINKS => {
                let mask = idx::u32(b, 0);
                if b[4..].iter().any(|&x| x != 0) {
                    self.violations.push(format!("{g}: hshub ids input"));
                }
                for l in 0..MAX_LINKS {
                    if mask & (1 << l) != 0 {
                        b[4 + l] = self.ce_hub_of_link[l];
                    }
                }
                format!("{g} HSHUB_GET_HSHUB_ID_FOR_LINKS mask={mask:#x}")
            }
            ce::CMD_HSHUB_NEXT_HSHUB_ID => {
                let id = b[0];
                b[0] = ((usize::from(id) + 1) % self.ce_hub_pces.len()) as u8;
                format!("{g} HSHUB_NEXT_HSHUB_ID {id} -> {}", b[0])
            }
            _ => {
                let pces = ce::update_v2_pces(self.layout);
                let grce = 4 * pces;
                let map: Vec<String> = (0..6)
                    .map(|i| format!("{:x}", idx::u32(b, 4 * i)))
                    .collect();
                let rest_none = (6..pces).all(|i| idx::u32(b, 4 * i) == ce::INVALID_LCE);
                if !rest_none || idx::u32(b, grce + 0x14) != 1 || idx::u32(b, grce + 0x18) != 0 {
                    self.violations.push(format!("{g}: PCE-LCE map input"));
                }
                format!(
                    "{g} CE_UPDATE_PCE_LCE_MAPPINGS_V2 map={} grce={:#x},{:#x},{:#x},{:#x} expose={:#x}",
                    map.join(","),
                    idx::u32(b, grce),
                    idx::u32(b, grce + 4),
                    idx::u32(b, grce + 8),
                    idx::u32(b, grce + 12),
                    idx::u32(b, grce + 16)
                )
            }
        };
        self.log.push(line);
        NV_OK
    }
}

/// [`Sim`] as each GPU's GSP-RM for a [`Routed`] transport: device `d` is simulated GPU `gpu[d]`. Device `d`'s
/// requests from its `error_from[d]`-th on (counted from 0) are transport errors (`-110`), and `spent[d]` says its
/// unanswered-request budget is spent.
pub struct SimPorts<'a> {
    pub sim: &'a mut Sim,
    pub gpu: [usize; MAX_DEVICES],
    pub error_from: [usize; MAX_DEVICES],
    pub calls: [usize; MAX_DEVICES],
    pub spent: [bool; MAX_DEVICES],
}

impl<'a> SimPorts<'a> {
    pub fn new(sim: &'a mut Sim) -> SimPorts<'a> {
        SimPorts {
            sim,
            gpu: [0, 1, 2, 3],
            error_from: [usize::MAX; MAX_DEVICES],
            calls: [0; MAX_DEVICES],
            spent: [false; MAX_DEVICES],
        }
    }
}

impl GpuPorts for SimPorts<'_> {
    fn control(
        &mut self,
        dev: usize,
        cmd: u32,
        params: &mut [u8],
    ) -> Option<Result<(u32, bool), i32>> {
        let g = *self.gpu.get(dev)?;
        if g >= self.sim.gpus.len() {
            return None;
        }
        let n = self.calls[dev];
        self.calls[dev] += 1;
        if n >= self.error_from[dev] {
            self.sim.log.push(format!("{g} (transport error) {cmd:#x}"));
            return Some(Err(-110));
        }
        Some(Ok((self.sim.control(g, cmd, params), true)))
    }

    fn spent(&mut self, dev: usize) -> bool {
        self.spent[dev]
    }

    fn sleep_ms(&mut self, ms: u32) {
        self.sim.sleep_ms(ms);
    }
}

/// [`Sim`]'s GPU 0 as one GPU's GSP-RM transport ([`gsp::ProbeTransport`]): every control from the `error_from`-th
/// on (counted from 1 after the first `error_from`) is a transport error (`-110`).
pub struct OneSim {
    pub sim: Sim,
    pub error_from: usize,
    pub calls: usize,
}

impl OneSim {
    pub fn new(sim: Sim) -> OneSim {
        OneSim {
            sim,
            error_from: usize::MAX,
            calls: 0,
        }
    }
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

impl CoreTransport for Sim {
    fn control(&mut self, dev: usize, cmd: u32, params: &mut [u8]) -> u32 {
        let n = self.controls;
        self.controls += 1;
        if self.dead_from.is_some_and(|d| n >= d) {
            self.log.push(format!("{dev} (dead) {cmd:#x}"));
            return NV_ERR_GENERIC;
        }
        let st = match cmd {
            CMD_CORE_CALLBACK if params.len() == CORE_CALLBACK_BYTES => {
                self.core_callback(dev, params)
            }
            gsp::CMD_ARE_LINKS_TRAINED => self.are_links_trained(dev, params),
            CMD_UPDATE_LINK_CONNECTION | CMD_UPDATE_PEER_LINK_MASK | CMD_UPDATE_CURRENT_CONFIG => {
                self.activation(dev, cmd, params)
            }
            _ if ce::COMMANDS.contains(&cmd) => self.ce_control(dev, cmd, params),
            _ => match self.stateload_control(dev, cmd, params) {
                Some(st) => st,
                None => {
                    self.violations.push(format!(
                        "{dev}: unexpected control {cmd:#x} ({} B)",
                        params.len()
                    ));
                    NV_ERR_GENERIC
                }
            },
        };
        match self.fail_at {
            Some((at, status)) if at == n => status,
            _ => st,
        }
    }

    fn sleep_ms(&mut self, ms: u32) {
        self.slept_ms += u64::from(ms);
        self.log.push(format!("sleep {ms}"));
    }
}
