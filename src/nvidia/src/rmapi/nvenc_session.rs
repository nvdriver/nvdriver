//! NVENC software sessions (`NVENC_SW_SESSION`, class `0xa0bc`): the per-GPU session list stock
//! CPU-RM keeps (`OBJGPU::nvencSessionList`) and the subdevice controls answered from it.
//!
//! "A :line" is open-gpu-kernel-modules 580.178.04, "B :line" 620.85.02; the functions below are
//! the same in both unless a line says otherwise.
//! - `nvencsessionConstruct_IMPL` (`gpu/nvenc/nvencsession.c` A :39-185, B :39-185) appends a
//!   record per session: a global counter's session id (`sessionCounter`, :35, starts at 1), the
//!   client's `ProcID`, `SubProcessID` (0 outside a vGPU host) and the codec and resolution of
//!   `NVA0BC_ALLOC_PARAMETERS`. `nvencsessionDestruct_IMPL` (:187-248) takes it out again.
//! - `NV2080_CTRL_CMD_GPU_GET_NVENC_SW_SESSION_STATS` (`0x2080016d`,
//!   `gpu/subdevice/subdevice_ctrl_gpu_kernel.c` A :969-1027, B :1035-1093), the session count
//!   and the FPS and latency averaged over the sessions.
//! - `NV2080_CTRL_GPU_GET_NVENC_SW_SESSION_INFO` (`0x2080016e`, A :1096-1128, B :1162-1194) and
//!   its inline `_V2` (`0x208001af`, A :1131-1161, B :1197-1227) through
//!   `_subdeviceCtrlCmdGpuGetNvencSwSessionInfo` (A :1031-1088, B :1097-1154).
//! - `NVA0BC_CTRL_CMD_NVENC_SW_SESSION_UPDATE_INFO{,_V2}` (`gpu/nvenc/nvencsessionctrl.c` A :32-189,
//!   B :32-193; 620 only adds an assert to the vGPU RPC branch).
//! - The 1 Hz stats-buffer pass of `NVA0BC_ALLOC_PARAMS_VER_1` sessions
//!   (`_gpuNvEncSessionDataProcessingCallback` -> `_gpuNvEncSessionDataProcessing` ->
//!   `_gpuNvEncSessionProcessBuffer`, `nvencsession.c` A/B :250-478): [`Table::stats_pass`] over
//!   the GPUs whose callback runs ([`Table::pass_armed`]), [`process_stats_buffer`] per session.
//!   The kernel node runs it once a second from a delayed work item while any GPU's callback runs
//!   (`nv_rs_nvenc_stats_pass`); it reads `hMem` on each pass rather than through a mapping kept
//!   for the session's life (stock divergence SD-287).

use super::slab::{DefaultAlloc, DynVec, RmAlloc, Slab};
use super::status;
use crate::le;
use nv_rs_abi::NvStatus;

/// `NV2080_CTRL_GPU_NVENC_SESSION_INFO_MAX_COPYOUT_ENTRIES` (`ctrl2080gpu.h` A :2388, B :2389).
pub const MAX_COPYOUT_ENTRIES: u32 = 0x200;
/// `sizeof(NV2080_CTRL_NVENC_SW_SESSION_INFO)` (A :2420-2429): eight `NvU32`.
pub const SESSION_INFO_BYTES: u32 = 32;
/// `NV2080_CTRL_GPU_GET_NVENC_SW_SESSION_INFO_PARAMS`: `sessionInfoTblEntry`, then the
/// `NvP64 sessionInfoTbl` at +8.
pub const SESSION_INFO_PARAMS_BYTES: usize = 16;
/// `NV2080_CTRL_GPU_GET_NVENC_SW_SESSION_INFO_V2_PARAMS`: `sessionInfoTblEntry`, then 512 inline
/// records at +4.
pub const SESSION_INFO_V2_PARAMS_BYTES: usize =
    4 + (MAX_COPYOUT_ENTRIES * SESSION_INFO_BYTES) as usize;
/// `NV2080_CTRL_GPU_GET_NVENC_SW_SESSION_STATS_PARAMS`: count, FPS, latency.
pub const SESSION_STATS_PARAMS_BYTES: usize = 12;
/// `NVA0BC_CTRL_CMD_NVENC_MAX_BUFFER_ENTRIES` (`ctrla0bc.h`): UPDATE_INFO's timestamp limit.
pub const MAX_TIMESTAMPS: u32 = 60;
/// `sizeof(NVA0BC_CTRL_NVENC_TIMESTAMP)`: `startTime`, `endTime`.
pub const TIMESTAMP_BYTES: usize = 16;
/// `NVA0BC_ALLOC_PARAMS_VER_1` (`cla0bc.h` :204): the session has a stats buffer (`hMem`).
pub const ALLOC_PARAMS_VER_1: u32 = 1;

/// `NV2080_CTRL_GPU_INFO_NVENC_STATS_REPORTING_STATE_*` (`ctrl2080gpu.h` :185-187).
pub const REPORTING_STATE_DISABLED: u32 = 0;
pub const REPORTING_STATE_ENABLED: u32 = 1;
pub const REPORTING_STATE_NOT_SUPPORTED: u32 = 2;
/// The state nvdriver reports as `NV2080_CTRL_GPU_INFO_INDEX_NVENC_STATS_REPORTING_STATE`
/// (`0x31`) and acts on here: enabled, stock's default on bare metal (`gpu_mgr.c` A :1411-1412,
/// B :1447-1448), with no registry override.
pub const REPORTING_STATE: u32 = REPORTING_STATE_ENABLED;

/// Entries per region of `NVENC_SESSION_INFO_V1` (`NVENC_SESSION_INFO_REGION_1_MAX_ENTRIES_COUNT_V1`,
/// `cla0bc.h` :103).
pub const STATS_BUFFER_ENTRIES: u32 = 256;
/// Region 2 (`{ startTSEntry, endTSEntry }`, 32 bytes each) follows region 1 (`submissionTSEntry`,
/// 16 bytes each).
const STATS_REGION_2: usize = STATS_BUFFER_ENTRIES as usize * 16;
/// `NVENC_SESSION_INFO_SIZE_V1`: what stock maps of `hMem` and copies each pass.
pub const STATS_BUFFER_BYTES: usize = STATS_REGION_2 + STATS_BUFFER_ENTRIES as usize * 32;

/// One `NV2080_CTRL_NVENC_SW_SESSION_INFO` (`NVENC_SESSION_ENTRY`), in its field order.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Record {
    pub process_id: u32,
    pub sub_process_id: u32,
    pub session_id: u32,
    pub codec_type: u32,
    pub h_resolution: u32,
    pub v_resolution: u32,
    pub average_encode_fps: u32,
    /// Microseconds.
    pub average_encode_latency: u32,
}

impl Record {
    /// Writes the record at `off` (32 bytes).
    fn write(&self, out: &mut [u8], off: usize) {
        for (index, value) in [
            self.process_id,
            self.sub_process_id,
            self.session_id,
            self.codec_type,
            self.h_resolution,
            self.v_resolution,
            self.average_encode_fps,
            self.average_encode_latency,
        ]
        .into_iter()
        .enumerate()
        {
            le::idx::put_u32(out, off + 4 * index, value);
        }
    }
}

/// Where the previous stats-buffer pass stopped (`NvencSession::lastProcessed{Index,FrameId,FrameTS}`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StatsCursor {
    pub last_index: u32,
    pub last_frame_id: u32,
    pub last_frame_ts: u64,
}

#[derive(Clone, Copy, Debug)]
struct Session {
    client: u32,
    handle: u32,
    gpu: u32,
    /// The slots of the sessions allocated just before and after this one, on any GPU: stock's
    /// lists are in allocation order, and a walk of this chain costs the live sessions only.
    prev: Option<usize>,
    next: Option<usize>,
    /// `NVA0BC_ALLOC_PARAMS_VER_0` or `_VER_1`.
    version: u32,
    /// The stats buffer of a `_VER_1` session.
    h_mem: u32,
    /// The identity of that memory object when the session was made (`memory::Table::object_id`):
    /// the session is its dependant (`refAddDependant`), and a later object reusing the handle is
    /// not its buffer.
    memory: u64,
    record: Record,
    cursor: StatsCursor,
}

/// The most GPUs whose callbacks [`Table::retain`] settles after its walk (`NV_MAX_DEVICES`); with
/// more armed it settles each removal as it goes.
const MAX_ARMED: usize = 32;

/// The live sessions of every GPU, in allocation order per GPU.
///
/// The sessions sit in slab slots (reused after a free, so slot order is not allocation order)
/// chained in allocation order through each session's `prev` and `next` from `head` to
/// `tail`. Every walk runs along that chain, so a control holding the RM API lock visits each
/// live session once, whatever the slab's size or how many of its slots are free.
pub struct Table<A: RmAlloc = DefaultAlloc> {
    sessions: Slab<Session, 0, A>,
    /// The oldest and newest live session.
    head: Option<usize>,
    tail: Option<usize>,
    /// `sessionCounter`: one counter for all GPUs, never reset.
    next_id: u32,
    /// The GPUs whose 1 Hz callback is registered (`osSchedule1HzCallback`), in registration
    /// order.
    armed: DynVec<u32, A>,
}

impl<A: RmAlloc> Default for Table<A> {
    fn default() -> Self {
        Self::new()
    }
}

/// The parsed `NVA0BC_ALLOC_PARAMETERS` (`cla0bc.h` :194-201): `codecType`, `hResolution`,
/// `vResolution`, `version` and `hMem`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AllocParams {
    pub codec_type: u32,
    pub h_resolution: u32,
    pub v_resolution: u32,
    pub version: u32,
    pub h_mem: u32,
}

impl AllocParams {
    /// Any `version` but `_VER_1` is `_VER_0` (`nvencsession.c` :84-91).
    pub fn parse(params: &[u8]) -> Self {
        Self {
            codec_type: le::u32(params, 0),
            h_resolution: le::u32(params, 4),
            v_resolution: le::u32(params, 8),
            version: u32::from(le::u32(params, 12) == ALLOC_PARAMS_VER_1),
            h_mem: le::u32(params, 16),
        }
    }

    /// Whether the constructor looks up `hMem` (`memGetByHandle`, :93-104).
    pub const fn has_stats_buffer(&self) -> bool {
        self.version == ALLOC_PARAMS_VER_1
    }
}

impl<A: RmAlloc> Table<A> {
    pub const fn new() -> Self {
        Self {
            sessions: Slab::new(),
            head: None,
            tail: None,
            next_id: 1,
            armed: DynVec::new(),
        }
    }

    /// Appends the session `(client, handle)` of `gpu` (`listAppendNew` and the record fill,
    /// :144-170). The caller has done the `hMem` lookup and passes the identity of that memory
    /// object in `memory` (0 for a `_VER_0` session). `NO_MEMORY` when no slot is left.
    ///
    /// A `_VER_1` session that is now the GPU's only one registers the GPU's 1 Hz callback
    /// (:172-181); one that joins other sessions does not, even when none of them is `_VER_1`.
    /// Like stock, a failed registration does not fail the session.
    pub fn add(
        &mut self,
        client: u32,
        handle: u32,
        gpu: u32,
        process_id: u32,
        params: AllocParams,
        memory: u64,
    ) -> NvStatus {
        let session = Session {
            client,
            handle,
            gpu,
            prev: self.tail,
            next: None,
            version: params.version,
            h_mem: params.h_mem,
            memory,
            record: Record {
                process_id,
                sub_process_id: 0,
                session_id: self.next_id,
                codec_type: params.codec_type,
                h_resolution: params.h_resolution,
                v_resolution: params.v_resolution,
                average_encode_fps: 0,
                average_encode_latency: 0,
            },
            cursor: StatsCursor::default(),
        };
        let Some(idx) = self.sessions.insert(session) else {
            return status::NO_MEMORY;
        };
        match self.tail.and_then(|tail| self.at_mut(tail)) {
            Some(tail) => tail.next = Some(idx),
            None => self.head = Some(idx),
        }
        self.tail = Some(idx);
        self.next_id = self.next_id.wrapping_add(1);
        if params.has_stats_buffer() && self.count(gpu) == 1 && !self.is_armed(gpu) {
            let _ = self.armed.try_push(gpu);
        }
        status::OK
    }

    fn is_armed(&self, gpu: u32) -> bool {
        self.armed.iter().any(|&armed| armed == gpu)
    }

    /// `osRemove1HzCallback` for `gpu`.
    fn disarm(&mut self, gpu: u32) {
        let Some(at) = self.armed.iter().position(|&armed| armed == gpu) else {
            return;
        };
        let last = self.armed.len() - 1;
        for i in at..last {
            self.armed[i] = self.armed[i + 1];
        }
        let _ = self.armed.pop();
        if self.armed.is_empty() {
            self.armed.clear_and_free();
        }
    }

    /// Whether any GPU's 1 Hz callback is registered: the kernel node keeps its pass running
    /// while it is.
    pub fn pass_armed(&self) -> bool {
        !self.armed.is_empty()
    }

    /// Whether no session lives on any GPU.
    pub fn is_empty(&self) -> bool {
        self.head.is_none()
    }

    fn at_mut(&mut self, idx: usize) -> Option<&mut Session> {
        self.sessions.as_mut_slice().get_mut(idx)?.as_mut()
    }

    /// `(slot, session)` of every live session, of every GPU, in allocation order.
    fn in_order(&self) -> impl Iterator<Item = (usize, &Session)> {
        let mut at = self.head;
        core::iter::from_fn(move || {
            let idx = at?;
            let session = self.sessions.as_slice().get(idx)?.as_ref()?;
            at = session.next;
            Some((idx, session))
        })
    }

    fn slot(&self, client: u32, handle: u32) -> Option<usize> {
        self.in_order()
            .find(|(_, s)| s.client == client && s.handle == handle)
            .map(|(idx, _)| idx)
    }

    fn session_mut(&mut self, client: u32, handle: u32) -> Option<&mut Session> {
        let idx = self.slot(client, handle)?;
        self.at_mut(idx)
    }

    /// Frees the slot of the session at `idx` and closes the chain over it.
    fn unlink(&mut self, idx: usize) -> Option<Session> {
        let session = self.sessions.clear_slot(idx)?;
        match session.prev.and_then(|prev| self.at_mut(prev)) {
            Some(prev) => prev.next = session.next,
            None => self.head = session.next,
        }
        match session.next.and_then(|next| self.at_mut(next)) {
            Some(next) => next.prev = session.prev,
            None => self.tail = session.prev,
        }
        Some(session)
    }

    /// Drops every session `keep` refuses, one at a time as stock destructs them: a `_VER_1`
    /// session that leaves its GPU's list empty removes the GPU's 1 Hz callback (:239-245).
    ///
    /// One walk of the chain, then one per armed GPU: the session whose removal empties a GPU's
    /// list is the last of that GPU removed here, once no session of the GPU is kept, so the
    /// callbacks are removed after the walk from the version of that last session. Removal only
    /// drops entries of the registration order, so the order left is the one stock leaves.
    fn retain(&mut self, mut keep: impl FnMut(&Session) -> bool) {
        // per armed GPU, by its place in `armed`: whether the last session of it removed so far
        // is a `_VER_1` one
        let mut last_v1 = [None::<bool>; MAX_ARMED];
        let deferred = self.armed.len() <= MAX_ARMED;
        let mut at = self.head;
        while let Some(idx) = at {
            let Some(session) = self.sessions.get(idx) else {
                break;
            };
            at = session.next;
            if keep(&session) {
                continue;
            }
            let _ = self.unlink(idx);
            let v1 = session.version == ALLOC_PARAMS_VER_1;
            if !deferred {
                if v1 && self.count(session.gpu) == 0 {
                    self.disarm(session.gpu);
                }
            } else if let Some(place) = self.armed.iter().position(|&armed| armed == session.gpu) {
                last_v1[place] = Some(v1);
            }
        }
        if !deferred {
            return;
        }
        // from the newest registration down, so the places of those not yet looked at stay put
        for place in (0..self.armed.len()).rev() {
            let gpu = self.armed[place];
            if last_v1[place] == Some(true) && self.count(gpu) == 0 {
                self.disarm(gpu);
            }
        }
    }

    /// `nvencsessionDestruct_IMPL`'s `listRemove` (:227-237) and callback removal (:239-245).
    pub fn remove(&mut self, client: u32, handle: u32) {
        self.retain(|s| s.client != client || s.handle != handle);
    }

    /// The sessions of a freed client.
    pub fn remove_client(&mut self, client: u32) {
        self.retain(|s| s.client != client);
    }

    /// The sessions of a GPU that left, except those of the clients `skip` names. Its callback
    /// goes with it once it has no session left.
    pub fn remove_gpu(&mut self, gpu: u32, mut skip: impl FnMut(u32) -> bool) {
        self.retain(|s| s.gpu != gpu || skip(s.client));
        if self.count(gpu) == 0 {
            self.disarm(gpu);
        }
    }

    /// Whether the `_VER_1` session `candidate` of `client` has the memory object `(client,
    /// memory)`, of identity `memory_id`, as its stats buffer: `refAddDependant` (:121-123), so
    /// freeing the memory frees the session first.
    pub fn depends_on(&self, client: u32, candidate: u32, memory: u32, memory_id: u64) -> bool {
        self.buffer_users(client, memory, memory_id)
            .any(|s| s.handle == candidate)
    }

    /// Whether some `_VER_1` session has `(client, memory)` of identity `memory_id` as its stats
    /// buffer.
    pub fn has_dependants(&self, client: u32, memory: u32, memory_id: u64) -> bool {
        self.buffer_users(client, memory, memory_id)
            .next()
            .is_some()
    }

    /// The `_VER_1` sessions of `client` whose stats buffer is `memory` of identity `memory_id`.
    fn buffer_users(
        &self,
        client: u32,
        memory: u32,
        memory_id: u64,
    ) -> impl Iterator<Item = &Session> {
        self.in_order().map(|(_, s)| s).filter(move |s| {
            s.client == client
                && s.version == ALLOC_PARAMS_VER_1
                && s.h_mem == memory
                && s.memory == memory_id
        })
    }

    /// `listCount(&pGpu->nvencSessionList)`.
    pub fn count(&self, gpu: u32) -> u32 {
        self.in_order().filter(|(_, s)| s.gpu == gpu).count() as u32
    }

    /// The record of `(client, handle)`, if it is a live session.
    pub fn record(&self, client: u32, handle: u32) -> Option<Record> {
        self.slot(client, handle)
            .and_then(|idx| self.sessions.get(idx))
            .map(|s| s.record)
    }

    /// The sessions of `gpu` in allocation order, until `f` returns false: one walk of the
    /// chain.
    fn each_in_order(&self, gpu: u32, mut f: impl FnMut(&Session) -> bool) {
        for (_, session) in self.in_order().filter(|(_, s)| s.gpu == gpu) {
            if !f(session) {
                return;
            }
        }
    }

    /// `0x2080016d` (`subdeviceCtrlCmdGpuGetNvencSwSessionStats_IMPL`): the count, and FPS and
    /// latency summed in 32 bits and divided by the count.
    pub fn encoder_stats(&self, gpu: u32, params: &mut [u8]) -> NvStatus {
        if params.len() < SESSION_STATS_PARAMS_BYTES {
            return status::INVALID_PARAM_STRUCT;
        }
        let (mut count, mut fps, mut latency) = (0u32, 0u32, 0u32);
        for (_, s) in self.in_order().filter(|(_, s)| s.gpu == gpu) {
            count += 1;
            fps = fps.wrapping_add(s.record.average_encode_fps);
            latency = latency.wrapping_add(s.record.average_encode_latency);
        }
        let (fps, latency) = match count {
            0 => (0, 0),
            n => (fps / n, latency / n),
        };
        le::idx::put_u32(params, 0, count);
        le::idx::put_u32(params, 4, fps);
        le::idx::put_u32(params, 8, latency);
        status::OK
    }

    /// `0x2080016e` (`subdeviceCtrlCmdGpuGetNvencSwSessionInfo_IMPL`) with `table`, the copy of
    /// `sessionInfoTbl` (`sessionInfoTblEntry` records) the adapter copies out after OK.
    ///
    /// The embedded copy (`embedded_param_copy.c` A :229-241, B :200-212) zeroes that copy rather
    /// than reading the caller's (`SKIP_COPYIN | ZERO_BUFFER`); it has already refused a count
    /// without a table, a table without a count and more than 1 MiB of records
    /// (`rmapiParamsAcquire`, `param_copy.c` :41-52; `server::Server::control_with_version`).
    /// With reporting enabled, a null table or an empty list returns the count alone, whatever
    /// `sessionInfoTblEntry` was; otherwise the table must hold exactly
    /// [`MAX_COPYOUT_ENTRIES`] records. nvdriver has no copy of a table a kernel caller names, so a
    /// table shorter than its count is refused with `INVALID_ARGUMENT`.
    pub fn session_info(&self, gpu: u32, params: &mut [u8], table: &mut [u8]) -> NvStatus {
        if params.len() < SESSION_INFO_PARAMS_BYTES {
            return status::INVALID_PARAM_STRUCT;
        }
        le::idx::zero(table);
        let entries = le::idx::u32(params, 0);
        let pointer = le::idx::u64(params, 8);
        let answer = self.answer_count(gpu, pointer == 0, |list| {
            let needed = entries as usize * SESSION_INFO_BYTES as usize;
            match table.get_mut(..needed) {
                Some(table) => list.write_records(gpu, entries, table),
                None => Err(status::INVALID_ARGUMENT),
            }
        });
        put_count(params, answer)
    }

    /// `0x208001af` (`subdeviceCtrlCmdGpuGetNvencSwSessionInfoV2_IMPL`): as [`Self::session_info`]
    /// with the records inline at +4 and a count of 0 in place of a null table.
    pub fn session_info_v2(&self, gpu: u32, params: &mut [u8]) -> NvStatus {
        if params.len() < SESSION_INFO_V2_PARAMS_BYTES {
            return status::INVALID_PARAM_STRUCT;
        }
        let entries = le::idx::u32(params, 0);
        let (_, records) = params.split_at_mut(4);
        let answer = self.answer_count(gpu, entries == 0, |list| {
            list.write_records(gpu, entries, records)
        });
        put_count(params, answer)
    }

    /// The count both session-info controls answer: 0 with reporting not enabled, the live
    /// count for a count-only query or an empty list, else what `write_records` wrote.
    fn answer_count(
        &self,
        gpu: u32,
        count_only: bool,
        fill: impl FnOnce(&Self) -> Result<u32, NvStatus>,
    ) -> Result<u32, NvStatus> {
        if REPORTING_STATE != REPORTING_STATE_ENABLED {
            return Ok(0);
        }
        match self.count(gpu) {
            live if count_only || live == 0 => Ok(live),
            _ => fill(self),
        }
    }

    /// `_subdeviceCtrlCmdGpuGetNvencSwSessionInfo`: `INVALID_ARGUMENT` unless `entries` is
    /// [`MAX_COPYOUT_ENTRIES`]; otherwise zeroes that many records of `out` and writes the
    /// sessions of `gpu` in list order, at most [`MAX_COPYOUT_ENTRIES`]. Returns how many.
    fn write_records(&self, gpu: u32, entries: u32, out: &mut [u8]) -> Result<u32, NvStatus> {
        if entries != MAX_COPYOUT_ENTRIES {
            return Err(status::INVALID_ARGUMENT);
        }
        let bytes = (MAX_COPYOUT_ENTRIES * SESSION_INFO_BYTES) as usize;
        let Some(out) = out.get_mut(..bytes) else {
            return Err(status::INVALID_ARGUMENT);
        };
        le::idx::zero(out);
        let mut written = 0u32;
        self.each_in_order(gpu, |s| {
            s.record.write(out, (written * SESSION_INFO_BYTES) as usize);
            written += 1;
            written < MAX_COPYOUT_ENTRIES
        });
        Ok(written)
    }

    /// `NVA0BC_CTRL_CMD_NVENC_SW_SESSION_UPDATE_INFO{,_V2}` on the session `(client, handle)`:
    /// `params` is the 32-byte (legacy) or 984-byte (V2) block, `timestamps` the
    /// `NVA0BC_CTRL_NVENC_TIMESTAMP` entries (the legacy control's nested copy, V2's inline array).
    /// More than [`MAX_TIMESTAMPS`] is `INVALID_ARGUMENT`. The resolution is taken in every case;
    /// a `_VER_0` session also takes FPS and latency, from the timestamps when there are any and
    /// from the caller's values when there are none: a count of 0, or the legacy control's null
    /// `timestampBuffer` (+24; V2 has the entries inline) (`nvencsessionctrl.c` :50-91, :139-150).
    /// A `_VER_1` session's statistics come from its stats buffer only. When `timestamps` is
    /// shorter than its count (a kernel caller's non-null buffer, which nvdriver does not copy) the
    /// statistics stay.
    pub fn update_info(
        &mut self,
        client: u32,
        handle: u32,
        params: &[u8],
        timestamps: &[u8],
    ) -> NvStatus {
        if params.len() < 32 {
            return status::INVALID_PARAM_STRUCT;
        }
        let count = le::idx::u32(params, 16);
        if count > MAX_TIMESTAMPS {
            return status::INVALID_ARGUMENT;
        }
        let Some(session) = self.session_mut(client, handle) else {
            return status::OK;
        };
        let record = &mut session.record;
        record.h_resolution = le::idx::u32(params, 0);
        record.v_resolution = le::idx::u32(params, 4);
        if session.version != ALLOC_PARAMS_VER_1 {
            let null_buffer = params.len() == 32 && le::idx::u64(params, 24) == 0;
            if count == 0 || null_buffer {
                record.average_encode_latency = le::idx::u32(params, 8);
                record.average_encode_fps = le::idx::u32(params, 12);
            } else if let Some(timestamps) = timestamps.get(..count as usize * TIMESTAMP_BYTES) {
                apply_timestamps(record, timestamps);
            }
        }
        status::OK
    }

    /// One run of the 1 Hz callbacks (`_gpuNvEncSessionDataProcessing`, :400-438): for every GPU
    /// whose callback is registered, in registration order, every session of its list in list
    /// order. A `_VER_1` session's stats buffer is copied into `buffer` ([`STATS_BUFFER_BYTES`])
    /// by `read(client, hMem, memory identity, buffer)` and, when the copy succeeded, decoded into
    /// its statistics ([`process_stats_buffer`]); a `_VER_0` session has no buffer and is left
    /// alone (`pSessionStatsBuffer == NULL`, :268-273). Returns [`Self::pass_armed`].
    pub fn stats_pass(
        &mut self,
        buffer: &mut [u8],
        mut read: impl FnMut(u32, u32, u64, &mut [u8]) -> bool,
    ) -> bool {
        for at in 0..self.armed.len() {
            let gpu = self.armed[at];
            // one walk of the chain per armed GPU: each session is visited once per GPU
            let mut next = self.head;
            while let Some(session) = next.and_then(|idx| self.at_mut(idx)) {
                next = session.next;
                if session.gpu == gpu
                    && session.version == ALLOC_PARAMS_VER_1
                    && read(session.client, session.h_mem, session.memory, buffer)
                {
                    process_stats_buffer(&mut session.record, &mut session.cursor, buffer);
                }
            }
        }
        self.pass_armed()
    }
}

/// Writes `sessionInfoTblEntry` of an answered session-info control; an error leaves it.
fn put_count(params: &mut [u8], answer: Result<u32, NvStatus>) -> NvStatus {
    match answer {
        Ok(count) => {
            le::idx::put_u32(params, 0, count);
            status::OK
        }
        Err(st) => st,
    }
}

/// The `_VER_0` averages of `_nvencsessionCtrlCmdNvencSwSessionUpdateInfo` (:55-86) over
/// `timestamps`, one or more `{ startTime, endTime }` pairs: the latency is the mean of
/// `endTime - startTime` (a wrapped pair counts `(u64::MAX - start) + end`), the FPS the count
/// times 10^6 over the span from the first start to the last end (wrapped likewise). A zero span
/// leaves the FPS as it was.
pub fn apply_timestamps(record: &mut Record, timestamps: &[u8]) {
    let count = (timestamps.len() / TIMESTAMP_BYTES) as u64;
    if count == 0 {
        return;
    }
    let span = |start: u64, end: u64| {
        if start > end {
            (u64::MAX - start).wrapping_add(end)
        } else {
            end - start
        }
    };
    let mut total = 0u64;
    for i in 0..count as usize {
        let at = i * TIMESTAMP_BYTES;
        total = total.wrapping_add(span(
            le::idx::u64(timestamps, at),
            le::idx::u64(timestamps, at + 8),
        ));
    }
    record.average_encode_latency = (total / count) as u32;
    let first_start = le::idx::u64(timestamps, 0);
    let last_end = le::idx::u64(timestamps, (count as usize - 1) * TIMESTAMP_BYTES + 8);
    // stock tests `end > start` here, so equal ends take the wrapped form: u64::MAX
    let elapsed = if last_end > first_start {
        last_end - first_start
    } else {
        (u64::MAX - first_start).wrapping_add(last_end)
    };
    // `tempTimestampBufferSize * 1000 * 1000` is 32-bit arithmetic (at most 60 * 10^6); no span
    // leaves the FPS
    if let Some(fps) = (count * 1_000_000).checked_div(elapsed) {
        record.average_encode_fps = fps as u32;
    }
}

/// `NVENC_SESSION_INFO_V1` region-1 submission entry `index`: `(frameId, timestamp)`.
fn submission(buffer: &[u8], index: u32) -> (u32, u64) {
    let at = index as usize * 16;
    (le::idx::u32(buffer, at), le::idx::u64(buffer, at + 8))
}

/// Region-2 entry `index`: `((frameId, timestamp) of startTSEntry, (frameId, timestamp) of endTSEntry)`.
fn encode(buffer: &[u8], index: u32) -> ((u32, u64), (u32, u64)) {
    let at = STATS_REGION_2 + index as usize * 32;
    (
        (le::idx::u32(buffer, at), le::idx::u64(buffer, at + 8)),
        (le::idx::u32(buffer, at + 16), le::idx::u64(buffer, at + 24)),
    )
}

/// One pass of `_gpuNvEncSessionProcessBuffer` (`nvencsession.c` :250-398) over `buffer`, a
/// snapshot of a `_VER_1` session's `NVENC_SESSION_INFO_V1` ([`STATS_BUFFER_BYTES`]; a shorter
/// one counts as no buffer and changes nothing).
///
/// The pass resumes after the last processed entry when it still holds the last processed frame,
/// and otherwise at the oldest entry of the ring (the start of the run of falling frame ids that
/// ends at the last entry). It walks the whole ring once, stops at an entry older than the latest
/// one it took, and skips entries whose three frame ids differ or whose submission, start and end
/// times are out of order. Latency is the mean of `end - submission` in microseconds (clamped to
/// `u32::MAX`); FPS is the frames since the last pass over the time since its last end. With no
/// entry taken, or no time elapsed, both are 0.
pub fn process_stats_buffer(record: &mut Record, cursor: &mut StatsCursor, buffer: &[u8]) {
    if buffer.len() < STATS_BUFFER_BYTES {
        return;
    }
    let ring = STATS_BUFFER_ENTRIES;
    let mut index = if submission(buffer, cursor.last_index % ring).0 == cursor.last_frame_id {
        (cursor.last_index + 1) % ring
    } else {
        let mut oldest = ring - 1;
        let mut min_frame = submission(buffer, oldest).0;
        while oldest > 0 {
            oldest -= 1;
            let frame = submission(buffer, oldest).0;
            if min_frame > frame {
                min_frame = frame;
            } else {
                oldest += 1;
                break;
            }
        }
        oldest
    };
    let mut total_ns = 0u64;
    let mut frames = 0u64;
    let mut latest = index;
    if cursor.last_frame_ts == 0 {
        cursor.last_frame_ts = encode(buffer, index).0 .1;
    }
    for _ in 0..ring {
        let (sub_frame, sub_ts) = submission(buffer, index);
        let ((start_frame, start_ts), (end_frame, end_ts)) = encode(buffer, index);
        if submission(buffer, latest).0 > sub_frame {
            break;
        }
        if sub_frame == start_frame
            && start_frame == end_frame
            && sub_ts <= start_ts
            && start_ts <= end_ts
        {
            latest = index;
            total_ns = total_ns.wrapping_add(end_ts - sub_ts);
            frames += 1;
        }
        index = (index + 1) % ring;
    }
    if frames == 0 {
        record.average_encode_latency = 0;
        record.average_encode_fps = 0;
        return;
    }
    let latest_frame = submission(buffer, latest).0;
    let latest_end = encode(buffer, latest).1 .1;
    let latency_us = total_ns / frames / 1000;
    record.average_encode_latency = if latency_us < u64::from(u32::MAX) {
        latency_us as u32
    } else {
        u32::MAX
    };
    let elapsed = latest_end.wrapping_sub(cursor.last_frame_ts) as i64;
    if elapsed > 0 {
        let frames = u64::from(latest_frame.wrapping_sub(cursor.last_frame_id));
        record.average_encode_fps = (frames * 1_000_000_000 / elapsed as u64) as u32;
    } else {
        record.average_encode_latency = 0;
        record.average_encode_fps = 0;
    }
    *cursor = StatsCursor {
        last_index: latest,
        last_frame_id: latest_frame,
        last_frame_ts: latest_end,
    };
}

#[cfg(test)]
#[path = "nvenc_session_tests.rs"]
mod tests;
