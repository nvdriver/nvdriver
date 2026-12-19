//! GA10x kernel-side RM objects: what NVIDIA's kernel side does itself for channel groups, context shares,
//! channels, GR objects and VA spaces on a GPU run by GSP-RM (open-gpu-kernel-modules 580.178.04:
//! `kernel_channel_group_api.c`, `kernel_channel_group_gv100.c`, `kernel_ctxshare.c`, `kernel_channel.c`,
//! `kernel_graphics_object.c`, `kernel_graphics_context.c`, `vaspace_api.c`, `subdevice_ctrl_timer_kernel.c`), checked
//! call by call against NVIDIA's open 580.178.04 modules running the same CUDA programs on an RTX 3090. GSP-RM gets
//! the objects; the kernel side gives them their memory (instance blocks, method buffers, GR context buffers, page
//! directories) and answers the controls that are its own.
//!
//! All entry points run under the RM API node's lock.
use core::ffi::c_void;

use crate::dma::LinuxDma;
use crate::ga10x::Ga10xGpu;
use crate::ga10x_gsp::{self, DmaBuf, EBUSY, EINVAL, ENOMEM, ENOSPC};
use crate::kernel_vec::KernelVec;
use nv_rs_core::gpu::ga10x_gsp as fw;
use nv_rs_core::gpu::gsp_xid::ChannelProcess;
use nv_rs_core::uvm::channel_stop::{self, ChannelStop};

unsafe extern "C" {
    fn nv_rs_rmapi_os_kernel_write(
        gpu_id: u32,
        token: u64,
        offset: u64,
        bytes: *const u8,
        length: usize,
    ) -> u32;
    fn nv_rs_pci_gpu_id(pci: *mut c_void) -> u32;
    fn nv_rs_os_capable_admin() -> bool;
    pub(crate) fn nv_rs_os_tgid() -> u32;
    fn nv_rs_current_comm(out: *mut u8, len: usize);
    fn nv_rs_os_cpu_clock(which: u32) -> u64;
}

const CHIDS: usize = 2048;
const MAX_CHAN: usize = CHIDS;
// gpu_nice can track every channel and channel group of one GPU, so none of them is left without a policy.
// A CUDA context takes 16 channels in 3 groups, so 256 groups are enough for 85 contexts.
const MAX_TSG: usize = nv_rs_core::gpu_nice::MAX_TRACKED_TSGS;
const _: () = assert!(MAX_CHAN <= nv_rs_core::gpu_nice::MAX_TRACKED_CHANNELS);
const MAX_SHARE: usize = 1024;
const MAX_VAS: usize = 256;
const CHID_MIN: usize = 8;
/// `sizeof(NV_CHANNEL_GROUP_ALLOCATION_PARAMETERS)` in R620+ (`nvos.h:2912-2923`):
/// `internalFlags` sits at byte offset 28 (`+0x1c`), absent in 20-byte R580 / 28-byte R615 params.
const TSG_ALLOC_PARAMS_620: usize = 32;
const TSG_INTERNAL_FLAGS_OFFSET: usize = 28;
/// Counting hash buckets tracking channel-referenced memory handles (`userd_mem` / `err_mem`)
/// so `channel_using_memory` rejects the 99.9% unattached allocations in O(1).
const CHAN_MEM_BUCKETS: usize = 1024;

#[inline]
fn chan_mem_bucket(client: u32, memory: u32) -> usize {
    let h = client.wrapping_mul(0x9e37_79b1) ^ memory.wrapping_mul(0x85eb_ca77);
    ((h ^ (h >> 11)) as usize) & (CHAN_MEM_BUCKETS - 1)
}

const ST_INSERT_DUPLICATE_NAME: u32 = nv_rs_core::rmapi::status::INSERT_DUPLICATE_NAME.0;
const ST_NO_MEMORY: u32 = 0x51;
const ST_INSUFFICIENT_RESOURCES: u32 = 0x1a;
const ST_INSUFFICIENT_PERMISSIONS: u32 = 0x1b;
const ST_INVALID_ARGUMENT: u32 = 0x1f;
const ST_INVALID_STATE: u32 = 0x40;
const ST_NOT_SUPPORTED: u32 = 0x56;
pub(crate) const ST_OBJECT_NOT_FOUND: u32 = 0x57;
const ST_OUT_OF_RANGE: u32 = 0x5b;

/// Reserved high-VA region inside the 40-bit GR VA range (`960 GiB .. 1020 GiB`) for
/// kernel-mapped GR context buffers (global buffers at `KERNEL_CTX_VA_START`, per-TSG buffers
/// indexed by TSG slot at `KERNEL_CTX_TSG_VA_BASE`). Must stay within 40 bits because GR
/// context-buffer registers truncate VAs to 40 bits, and stops below `0xff_0000_0000` so
/// userspace (`libnvidia-eglcore.so`) can still reserve the top-of-40-bit guard page at
/// `0x0000_00ff_ffff_0000`.
pub(crate) const KERNEL_CTX_VA_START: u64 = 0x0000_00f0_0000_0000;
pub(crate) const KERNEL_CTX_TSG_VA_BASE: u64 = 0x0000_00f1_0000_0000;
pub(crate) const KERNEL_CTX_VA_END: u64 = 0x0000_00fe_ffff_ffff;

#[derive(Clone, Copy)]
struct Tsg {
    client: u32,
    handle: u32,
    /// True for kernel-synthesized implicit TSGs created for standalone channels;
    /// excluded from explicit handle lookups so client TSG handles can never collide.
    implicit: bool,
    /// Caller admin privilege (`CAP_SYS_ADMIN`) recorded at TSG creation; channels joining
    /// this TSG must match so GR context promotion maps the right access map for all members.
    privileged: bool,
    engine: u32,
    vas: u32,
    mthd_size: u32,
    mthd: [u64; 2],
    ctx_promoted: bool,
    ctx: [u64; 3],
    ctx_size: [u64; 3],
    /// Kernel-managed VA space root and GPU VAs where per-TSG `ctx[0..3]` were mapped (0 = unmapped).
    ctx_map_root: u64,
    ctx_map_va: [u64; 3],
    ctx_map_len: [u64; 3],
    /// Bytes already unmapped in `ctx_map_va[k]..ctx_map_va[k]+ctx_map_len[k]` during bounded teardown.
    ctx_unmapped: [u64; 3],
    /// The 64 subcontext ids in use.
    subctx: u64,
}

#[inline(never)]
fn zero_u64_3(dst: &mut [u64; 3]) {
    dst[0] = 0;
    dst[1] = 0;
    dst[2] = 0;
}

impl Tsg {
    #[inline(never)]
    fn clear_ctx_and_mthd(&mut self) {
        self.mthd_size = 0;
        self.mthd[0] = 0;
        self.mthd[1] = 0;
        self.ctx_promoted = false;
        self.ctx_map_root = 0;
        zero_u64_3(&mut self.ctx);
        zero_u64_3(&mut self.ctx_size);
        zero_u64_3(&mut self.ctx_map_va);
        zero_u64_3(&mut self.ctx_map_len);
        zero_u64_3(&mut self.ctx_unmapped);
        self.subctx = 0;
    }
}

#[derive(Clone, Copy)]
struct Chan {
    client: u32,
    handle: u32,
    /// RM parent handle (`tsg` for TSG channels, `device` for standalone channels).
    parent: u32,
    /// Parent TSG handle (`0xa06c`), or `0` for standalone Device-parented channels
    /// (used by NVENC/NVDEC/NVJPG/OFA and non-TSG Vulkan/CUDA clients).
    tsg: u32,
    /// Non-zero (`slot + 1`) when a standalone Device-parented GR channel created a local TSG tracking slot.
    internal_tsg_slot: u16,
    /// `NV2080_ENGINE_TYPE_*` for this channel (standalone or TSG).
    engine: u32,
    /// Bound `FERMI_VASPACE_A` handle (from `hContextShare`, `hVASpace`, parent TSG, or `DEV_DEFAULT_VAS`).
    vas: u32,
    chid: u32,
    inst: u64,
    /// Kernel-owned method buffer for standalone Device-parented channels (`0` when TSG-owned).
    own_mthd: u64,
    own_mthd_size: u32,
    /// Kernel-allocated Falcon engine context buffer for NVDEC/NVENC/NVJPG/OFA (`kflcnAllocContext`).
    flcn_ctx_pa: u64,
    flcn_ctx_va: u64,
    flcn_ctx_size: u64,
    /// Bytes already unmapped from `flcn_ctx_va` during bounded teardown.
    flcn_ctx_unmapped: u64,
    /// The error notifier's system-memory allocation (nvdriver's OS token), 0 = none.
    err: u64,
    /// Byte offset inside the error notifier allocation (non-zero when bound via `NV01_CONTEXT_DMA`).
    err_off: u64,
    /// True when the error notifier resides in VRAM (`err_pa` is FB physical offset).
    err_vram: bool,
    err_pa: u64,
    err_size: u64,
    /// Notifier index for `NV_CHANNELGPFIFO_NOTIFICATION_TYPE_WORK_SUBMIT_TOKEN` (default 1,
    /// updated by `NVC36F_CTRL_CMD_GPFIFO_SET_WORK_SUBMIT_TOKEN_NOTIF_INDEX`).
    notif_index: u32,
    /// The client's memory objects GSP-RM has the addresses of: USERD (`hUserdMemory[0]`) and the error notifier
    /// (`hObjectError` backing memory, 0 = none). The channel goes before either of them (`channel_using_memory`).
    userd_pa: u64,
    userd_mem: u32,
    err_mem: u32,
    /// Original `NV01_CONTEXT_DMA` (`0x0002`) handle and monotonic `gpu::Table` entry identity
    /// from `hObjectError`, or `0` if none / direct memory.
    err_ctxdma: u32,
    err_ctxdma_id: u64,
    /// Monotonic channel insertion sequence (`>= 1`, `0` when free) preserving stock
    /// `kfifoChannelListAppend` TSG membership order even when freed slots are reused.
    alloc_seq: u64,
    /// True when allocated with `NVOS04_FLAGS_PRIVILEGED_CHANNEL_TRUE` (root/kernel).
    privileged: bool,
    /// The `ProcessID` the channel was allocated with (`KernelChannel::ProcessID`) and that process's name then: the
    /// process its Xid lines name.
    process: ChannelProcess,
    /// True once the host mirror was dropped after an unconfirmed GSP-RM free: firmware-owned
    /// backing memory stays retained until `client_free`/`release_all`, while the entry is no
    /// longer eligible for host-side control lookup or TSG error-notifier fan-out.
    host_retired: bool,
}

#[derive(Clone, Copy)]
struct Share {
    client: u32,
    handle: u32,
    tsg: u32,
    vas: u32,
    id: u32,
}

#[derive(Clone, Copy)]
struct Vas {
    client: u32,
    /// Parent handle used when GSP-RM allocated `gsp_handle` (e.g. `Device` handle), so
    /// [`reconcile_retained_vas`] can target the exact `(client, parent, gsp_handle)` key.
    parent: u32,
    handle: u32,
    /// GSP-RM `FERMI_VASPACE_A` handle (equals `handle` for explicit VA spaces, or an internal
    /// `0x5b00_0000 | slot` handle when backing a `Device`'s implicit default VA space).
    gsp_handle: u32,
    /// Set when `COPY_SERVER_RESERVED_PDES` was published to GSP-RM and its reply failed or timed
    /// out: the PD root must stay allocated until confirmed object/client free (or GPU stop) plus
    /// FB flush + TLB invalidate, and is excluded from all live handle lookups and `vas_dup`.
    retained: bool,
    root: u64,
    /// Monotonic RM VA-space identity (`SpaceEntry::space_id` or `Entry::default_space_id`,
    /// `0` for internal golden/untracked spaces), preventing stale pending cleanups from acting
    /// on a recycled root page owned by another client.
    space_id: u64,
}

impl Vas {
    #[inline]
    fn is_live(&self) -> bool {
        self.handle != 0 && self.root != 0 && !self.retained
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.handle == 0 && self.root == 0 && !self.retained
    }
}

/// Quarantined VA space awaiting TLB invalidation and/or resumable bounded page-table reclamation.
#[derive(Clone, Copy)]
struct UnretiredVas {
    /// Owning RM client handle, or `0` when shared/unknown (blocks any client's completion).
    client: u32,
    root: u64,
    space_id: u64,
    /// `true` once FB flush + TLB invalidation has already succeeded for `root` and only
    /// remaining page-table reclamation (`free_space_until`) is still pending.
    tlb_invalidated: bool,
}

impl UnretiredVas {
    const EMPTY: Self = Self {
        client: 0,
        root: 0,
        space_id: 0,
        tlb_invalidated: false,
    };
}

/// Quarantined VRAM context backing awaiting FB flush + TLB invalidation before `g.mem.free`.
#[derive(Clone, Copy)]
struct UnretiredCtx {
    /// Owning RM client handle, or `0` when global/unowned.
    client: u32,
    /// VA root the backing was mapped into, or `0` when a global TLB invalidation is required.
    root: u64,
    pa: u64,
    size: u64,
    /// `true` once FB flush + TLB invalidation covering `root` succeeded; only reclamation
    /// (`g.mem.free`) remains when the owning client/wildcard retry runs.
    tlb_invalidated: bool,
}

impl UnretiredCtx {
    const EMPTY: Self = Self {
        client: 0,
        root: 0,
        pa: 0,
        size: 0,
        tlb_invalidated: false,
    };
}

/// The kernel-side object tables of one GA10x GPU. Valid all-zero.
pub(crate) struct Objects {
    tsg: [Tsg; MAX_TSG],
    /// One past the last occupied `tsg` slot.
    tsg_end: usize,
    chan: [Chan; MAX_CHAN],
    /// One past the last occupied `chan` slot. Hardware ChIDs are independent.
    chan_end: usize,
    /// Total active channel memory attachments (`userd_mem` + `err_mem`) and per-bucket counts.
    chan_mem_count: u32,
    chan_mem_buckets: [u16; CHAN_MEM_BUCKETS],
    share: [Share; MAX_SHARE],
    /// One past the last occupied `share` slot.
    share_end: usize,
    vas: [Vas; MAX_VAS],
    /// One past the last occupied `vas` slot.
    vas_end: usize,
    retired_vas: [(u64, u64); MAX_VAS],
    next_retired_vas: usize,
    /// Quarantined VA spaces whose `vas_release` TLB invalidation failed or whose bounded
    /// page-table walk yielded mid-tree: dynamically backed so every unretired root retains an
    /// owned recovery record until invalidation and page-table freeing complete.
    unretired_vas: KernelVec<UnretiredVas>,
    /// Defensive fallback set only if kernel-heap growth fails when quarantining a root;
    /// forces global TLB invalidation on retry.
    unretired_vas_oom: bool,
    /// VRAM context backings unmapped from a VAS whose bounded FB flush / TLB invalidation timed
    /// out, retained until invalidation succeeds so `g.mem` cannot reuse pages still cached in
    /// GPU TLBs. `root == 0` requires a global TLB invalidation.
    unretired_ctx: KernelVec<UnretiredCtx>,
    /// Defensive fallback set only if kernel-heap growth fails when quarantining context backing;
    /// forces global TLB invalidation on retry (the untracked pages stay leaked until GPU reset).
    unretired_ctx_oom: bool,
    chids: [u64; CHIDS / 64],
    next_chan_seq: u64,
    /// Cached `NV2080_CTRL_CMD_GPU_GET_CONSTRUCTED_FALCON_INFO` (`engDesc`, `ctxBufferSize`).
    flcn_loaded: bool,
    flcn_count: usize,
    flcn_desc: [u32; 32],
    flcn_ctx_size: [u32; 32],
}

impl Objects {
    fn active_tsgs(&self) -> &[Tsg] {
        &self.tsg[..self.tsg_end]
    }

    fn note_tsg_used(&mut self, slot: usize) {
        self.tsg_end = self.tsg_end.max(slot + 1);
    }

    fn shrink_tsg_end(&mut self) {
        while self.tsg_end > 0 && self.tsg[self.tsg_end - 1].handle == 0 {
            self.tsg_end -= 1;
        }
    }

    fn active_channels(&self) -> &[Chan] {
        &self.chan[..self.chan_end]
    }

    fn note_chan_used(&mut self, slot: usize) {
        self.chan_end = self.chan_end.max(slot + 1);
    }

    fn shrink_chan_end(&mut self) {
        while self.chan_end > 0 && self.chan[self.chan_end - 1].handle == 0 {
            self.chan_end -= 1;
        }
    }

    fn active_shares(&self) -> &[Share] {
        &self.share[..self.share_end]
    }

    fn note_share_used(&mut self, slot: usize) {
        self.share_end = self.share_end.max(slot + 1);
    }

    fn shrink_share_end(&mut self) {
        while self.share_end > 0 && self.share[self.share_end - 1].handle == 0 {
            self.share_end -= 1;
        }
    }

    fn active_vas(&self) -> &[Vas] {
        &self.vas[..self.vas_end]
    }

    fn active_vas_mut(&mut self) -> &mut [Vas] {
        &mut self.vas[..self.vas_end]
    }

    fn note_vas_used(&mut self, slot: usize) {
        self.vas_end = self.vas_end.max(slot + 1);
    }

    fn shrink_vas_end(&mut self) {
        while self.vas_end > 0 && self.vas[self.vas_end - 1].is_empty() {
            self.vas_end -= 1;
        }
    }

    #[inline]
    fn chan_mem_add(&mut self, client: u32, memory: u32) {
        if memory == 0 {
            return;
        }
        let b = chan_mem_bucket(client, memory);
        self.chan_mem_buckets[b] = self.chan_mem_buckets[b].saturating_add(1);
        self.chan_mem_count = self.chan_mem_count.saturating_add(1);
    }

    #[inline]
    fn chan_mem_remove(&mut self, client: u32, memory: u32) {
        if memory == 0 {
            return;
        }
        let b = chan_mem_bucket(client, memory);
        self.chan_mem_buckets[b] = self.chan_mem_buckets[b].saturating_sub(1);
        self.chan_mem_count = self.chan_mem_count.saturating_sub(1);
    }

    #[inline]
    fn chan_mem_may_exist(&self, client: u32, memory: u32) -> bool {
        memory != 0
            && self.chan_mem_count != 0
            && self.chan_mem_buckets[chan_mem_bucket(client, memory)] != 0
    }

    fn find_channel_using_memory(&self, client: u32, memory: u32) -> Option<(u32, u32)> {
        if !self.chan_mem_may_exist(client, memory) {
            return None;
        }
        self.active_channels()
            .iter()
            .find(|c| {
                c.handle != 0
                    && c.client == client
                    && (c.userd_mem == memory || c.err_mem == memory)
            })
            .map(|c| (c.handle, c.parent))
    }

    /// Returns `true` if any live or retained `Vas` entry for `client` occupies `handle` either
    /// as its logical tracking handle or as its underlying GSP-RM firmware handle (`gsp_handle`).
    fn has_vas_entry(&self, client: u32, handle: u32) -> bool {
        self.active_vas().iter().any(|v| {
            !v.is_empty() && v.client == client && (v.handle == handle || v.gsp_handle == handle)
        })
    }

    fn free_vas_slot(&self) -> Option<usize> {
        self.vas.iter().position(Vas::is_empty)
    }

    fn tsg(&mut self, client: u32, handle: u32) -> Option<usize> {
        self.active_tsgs()
            .iter()
            .position(|t| !t.implicit && t.handle != 0 && t.client == client && t.handle == handle)
    }

    fn chan_tsg(&mut self, c: usize) -> Option<usize> {
        let ch = self.chan[c];
        if ch.internal_tsg_slot != 0 {
            let ts = (ch.internal_tsg_slot - 1) as usize;
            if ts < MAX_TSG && self.tsg[ts].handle != 0 && self.tsg[ts].client == ch.client {
                return Some(ts);
            }
            return None;
        }
        if ch.tsg != 0 {
            self.tsg(ch.client, ch.tsg)
        } else {
            None
        }
    }

    fn chan(&mut self, client: u32, handle: u32) -> Option<usize> {
        self.active_channels()
            .iter()
            .position(|c| c.handle != 0 && c.client == client && c.handle == handle)
    }

    fn live_chan(&self, client: u32, handle: u32) -> Option<usize> {
        self.active_channels().iter().position(|c| {
            c.handle != 0 && !c.host_retired && c.client == client && c.handle == handle
        })
    }

    pub(crate) fn channel_tsg(&self, client: u32, handle: u32) -> Option<u32> {
        self.active_channels()
            .iter()
            .find(|c| c.handle != 0 && c.client == client && c.handle == handle)
            .map(|c| c.tsg)
    }

    /// The process of the channel with `chid` (`kfifoChidMgrGetKernelChannel` -> `KernelChannel::ProcessID` and the
    /// name `RmClient::name` holds).
    pub(crate) fn chid_process(&self, chid: u32) -> Option<ChannelProcess> {
        self.chan
            .iter()
            .find(|c| c.handle != 0 && c.chid == chid)
            .map(|c| c.process)
    }

    pub(crate) fn chid_used(&self, i: usize) -> bool {
        i < CHIDS && self.chids[i / 64] >> (i % 64) & 1 != 0
    }

    pub(crate) fn chid_set(&mut self, i: usize, on: bool) {
        if i >= CHIDS {
            return;
        }
        if on {
            self.chids[i / 64] |= 1 << (i % 64);
        } else {
            self.chids[i / 64] &= !(1 << (i % 64));
        }
    }

    fn free_chid(&self, from: usize) -> Option<usize> {
        (from..CHIDS).find(|&i| !self.chid_used(i))
    }

    pub(crate) fn alloc_internal_chid(&mut self) -> Option<u32> {
        let chid = self.free_chid(CHID_MIN)?;
        self.chid_set(chid, true);
        Some(chid as u32)
    }

    pub(crate) fn free_internal_chid(&mut self, chid: u32) {
        let idx = chid as usize;
        if idx < CHIDS {
            self.chid_set(idx, false);
        }
    }

    #[cfg(test)]
    pub(crate) fn test_seed_tsg(&mut self, slot: usize, client: u32, handle: u32, engine: u32) {
        self.tsg[slot].client = client;
        self.tsg[slot].handle = handle;
        self.tsg[slot].engine = engine;
        self.note_tsg_used(slot);
    }

    #[cfg(test)]
    pub(crate) fn test_seed_chan(
        &mut self,
        slot: usize,
        client: u32,
        parent: u32,
        handle: u32,
        chid: u32,
    ) {
        self.chan[slot].client = client;
        self.chan[slot].parent = parent;
        self.chan[slot].handle = handle;
        self.chan[slot].chid = chid;
        self.note_chan_used(slot);
    }

    #[cfg(test)]
    pub(crate) fn test_count_chan(&self, client: u32, handle: u32) -> usize {
        self.chan
            .iter()
            .filter(|c| c.handle == handle && c.client == client)
            .count()
    }

    #[cfg(test)]
    pub(crate) fn test_count_share(&self, client: u32, handle: u32) -> usize {
        self.share
            .iter()
            .filter(|s| s.handle == handle && s.client == client)
            .count()
    }
}

// ---- system memory for GPU objects (method buffers, the FECS event buffer) ----

const POOL_CHUNK: u64 = 0x20_0000;
const POOL_CHUNKS: usize = 16;
const POOL_PAGES: usize = (POOL_CHUNK >> 12) as usize;

/// Coherent system memory handed to GSP-RM for objects: 2 MiB chunks (one DMA context, allocated as needed), 4 KiB
/// pages, first fit. Valid all-zero.
pub(crate) struct SysPool {
    pci: *mut c_void,
    dma: LinuxDma,
    open: bool,
    chunks: [DmaBuf; POOL_CHUNKS],
    map: [[u64; POOL_PAGES / 64]; POOL_CHUNKS],
}

static ZERO_PAGE: [u8; 4096] = [0; 4096];

impl SysPool {
    #[inline(never)]
    pub fn open(&mut self, pci: *mut c_void) -> Result<(), i32> {
        self.pci = pci;
        let dma = match unsafe { LinuxDma::from_owned_pci(pci, 47) } {
            Ok(d) => Ok(d),
            Err(e) if e.0 == ga10x_gsp::EBUSY => unsafe { LinuxDma::from_owned_pci(pci, 32) },
            Err(e) => Err(e),
        };
        self.dma = dma.map_err(|e| e.0)?;
        self.open = true;
        Ok(())
    }

    #[allow(dead_code)]
    pub fn is_open(&self) -> bool {
        self.open
    }

    fn chunk_of(&self, addr: u64, bytes: u64) -> Option<(usize, u64)> {
        if !self.open || addr == 0 || bytes == 0 {
            return None;
        }
        let end = addr.checked_add(bytes)?;
        for c in 0..POOL_CHUNKS {
            if self.chunks[c].live {
                let base = self.chunks[c].addr();
                if addr >= base && end <= base + POOL_CHUNK {
                    return Some((c, addr - base));
                }
            }
        }
        None
    }

    /// Writes `src` into an allocation at device address `addr` inside the pool.
    #[allow(dead_code)]
    #[inline(never)]
    pub fn write(&mut self, addr: u64, src: &[u8]) -> Result<(), i32> {
        let (c, off) = self.chunk_of(addr, src.len() as u64).ok_or(EINVAL)?;
        self.chunks[c].write(&mut self.dma, off, src)
    }

    /// Reads one 32-bit word at device address `addr` inside the pool.
    #[allow(dead_code)]
    #[inline(never)]
    pub fn read_u32(&self, addr: u64) -> Option<u32> {
        let (c, off) = self.chunk_of(addr, 4)?;
        Some(self.chunks[c].rd32(&self.dma, off))
    }

    fn used(&self, c: usize, i: usize) -> bool {
        self.map[c][i / 64] >> (i % 64) & 1 != 0
    }

    fn mark(&mut self, c: usize, start: usize, n: usize, on: bool) {
        for i in start..start + n {
            if on {
                self.map[c][i / 64] |= 1 << (i % 64);
            } else {
                self.map[c][i / 64] &= !(1 << (i % 64));
            }
        }
    }

    /// `bytes` (up to 2 MiB) of zeroed system memory; its device address.
    #[inline(never)]
    pub fn alloc(&mut self, bytes: u64) -> Result<u64, i32> {
        if !self.open || bytes == 0 || bytes > POOL_CHUNK {
            return Err(EINVAL);
        }
        let n = (fw::align_up(bytes, 0x1000) >> 12) as usize;
        for c in 0..POOL_CHUNKS {
            if !self.chunks[c].live {
                self.chunks[c].alloc_into(&mut self.dma, POOL_CHUNK)?;
            }
            let mut i = 0usize;
            while i + n <= POOL_PAGES {
                match (i..i + n).find(|&k| self.used(c, k)) {
                    Some(k) => i = k + 1,
                    None => {
                        self.mark(c, i, n, true);
                        for p in i..i + n {
                            self.chunks[c].write(&mut self.dma, (p as u64) << 12, &ZERO_PAGE)?;
                        }
                        return Ok(self.chunks[c].addr() + ((i as u64) << 12));
                    }
                }
            }
        }
        Err(ENOMEM)
    }
    #[inline(never)]
    pub fn free(&mut self, addr: u64, bytes: u64) {
        if addr == 0 || bytes == 0 {
            return;
        }
        let n = (fw::align_up(bytes, 0x1000) >> 12) as usize;
        for c in 0..POOL_CHUNKS {
            let (live, base) = (self.chunks[c].live, self.chunks[c].addr());
            if live && addr >= base && addr + bytes <= base + POOL_CHUNK {
                let start = ((addr - base) >> 12) as usize;
                self.mark(c, start, n, false);
                return;
            }
        }
        ga10x_gsp::error(
            self.pci,
            b"system memory free outside the pool (address, bytes)\0",
            addr,
            bytes,
            0,
            0,
        );
    }

    #[inline(never)]
    pub fn alloc_dma_buf(&mut self, buf: &mut DmaBuf, bytes: u64) -> Result<(), i32> {
        if !self.open || bytes == 0 {
            return Err(EINVAL);
        }
        let aligned = fw::align_up(bytes, 0x1000);
        buf.alloc_into(&mut self.dma, aligned)?;
        let mut off = 0u64;
        while off < aligned {
            if let Err(e) = buf.write(&mut self.dma, off, &ZERO_PAGE) {
                buf.free(&mut self.dma);
                return Err(e);
            }
            off += 0x1000;
        }
        Ok(())
    }

    #[inline(never)]
    pub fn free_dma_buf(&mut self, buf: &mut DmaBuf) {
        if self.open && buf.live {
            buf.free(&mut self.dma);
        }
    }

    pub fn dma(&self) -> &LinuxDma {
        &self.dma
    }

    pub fn dma_mut(&mut self) -> &mut LinuxDma {
        &mut self.dma
    }

    pub fn abandon_pci(&mut self) -> bool {
        if !self.open {
            return true;
        }
        if self.dma.abandon_pci().is_ok() {
            self.open = false;
            true
        } else {
            false
        }
    }
    #[inline(never)]
    pub fn close(&mut self) -> bool {
        if !self.open {
            return true;
        }
        let (chunks, dma) = (&mut self.chunks, &mut self.dma);
        for c in chunks.iter_mut() {
            c.free(dma);
        }
        if self.dma.close_in_place().is_ok() {
            self.open = false;
        }
        !self.open
    }
}

// ---- VA spaces ----

/// `FERMI_VASPACE_A` the kernel side manages: page directories down to GSP-RM's reserved range, then
/// `NV90F1_CTRL_CMD_VASPACE_COPY_SERVER_RESERVED_PDES` on the object. `(RM status, root)`.
#[inline(never)]
pub(crate) fn vas_kernel_side(
    g: &mut Ga10xGpu,
    client: u32,
    parent: u32,
    object: u32,
    space_id: u64,
) -> Result<(u32, u64), i32> {
    vas_kernel_side_staged(g, client, parent, object, space_id).map_err(|(e, _, _)| e)
}

/// Reconciles retained failed `Vas` entries under `(client, handle)` with GSP-RM before
/// allocating or duplicating a replacement under the same handle.
///
/// When `child_only` is true (device default-VA retries), only reconciles kernel-private child
/// entries (`v.gsp_handle != handle`) so a live `Device` handle is never passed to `rm_free`.
/// Returns `Err(EBUSY)` without releasing if GSP-RM does not confirm the old object is absent
/// (`Ok(0 | ST_OBJECT_NOT_FOUND)`), or if a live entry already owns `(client, handle)` when
/// `!child_only`.
#[inline(never)]
fn reconcile_retained_vas_inner(
    g: &mut Ga10xGpu,
    client: u32,
    handle: u32,
    child_only: bool,
) -> Result<(), i32> {
    if handle == 0 {
        return Err(EINVAL);
    }
    while let Some(i) = g.objs.active_vas().iter().position(|v| {
        v.retained
            && v.client == client
            && if child_only {
                v.handle == handle && v.gsp_handle != handle
            } else {
                v.handle == handle || v.gsp_handle == handle
            }
    }) {
        let (parent, old_gsp) = (g.objs.vas[i].parent, g.objs.vas[i].gsp_handle);
        match g.rm_free(client, parent, old_gsp) {
            Ok(0 | ST_OBJECT_NOT_FOUND) => vas_release(g, i),
            _ => return Err(EBUSY),
        }
    }
    if !child_only && g.objs.has_vas_entry(client, handle) {
        return Err(EBUSY);
    }
    Ok(())
}

/// Marks any kernel-managed `Vas` entries for `(client, handle)` as retained/recoverable after an
/// unconfirmed teardown dropped the routing mirror, excluding them from live handle lookups while
/// preserving their PD roots and `space_id` until confirmed free + FB flush + TLB invalidate.
#[inline(never)]
pub(crate) fn mark_vas_retained(g: &mut Ga10xGpu, client: u32, handle: u32) {
    if handle == 0 {
        return;
    }
    for v in g.objs.active_vas_mut() {
        if !v.is_empty() && v.client == client && v.handle == handle {
            v.retained = true;
        }
    }
}

/// Reconciles any retained VA entry under `(client, handle)` before GSP-RM creates a new
/// firmware object of any class (`rm_alloc`, `rm_alloc_memory_contiguous`, `rm_dup_object`) under
/// that key, and rejects with `EBUSY` if `handle` is still occupied by any live or retained
/// entry's logical `handle` or firmware `gsp_handle`.
pub(crate) fn reconcile_retained_vas(
    g: &mut Ga10xGpu,
    client: u32,
    handle: u32,
) -> Result<(), i32> {
    reconcile_retained_vas_inner(g, client, handle, false)
}

/// Staged variant of [`vas_kernel_side`] returning `Err((errno, published, root))`.
///
/// When `COPY_SERVER_RESERVED_PDES` was published to GSP-RM before its reply failed or timed out
/// (`published == true`), the page-directory tree is **not** freed immediately: its `Vas` entry is
/// retained so GSP-RM cannot touch recycled PD pages, and freeing is deferred until GSP-RM
/// confirms freeing the VA space/client (or stops) and FB flush + TLB invalidate succeed.
#[inline(never)]
pub(crate) fn vas_kernel_side_staged(
    g: &mut Ga10xGpu,
    client: u32,
    parent: u32,
    object: u32,
    space_id: u64,
) -> Result<(u32, u64), (i32, bool, u64)> {
    if object == 0 {
        return Err((EINVAL, false, 0));
    }
    // Reject handle reuse while a live or retained-failed entry still owns `(client, object)` so
    // a retry can never publish a second root under the same key before the prior entry is
    // reconciled and retired.
    if g.objs.has_vas_entry(client, object) {
        return Err((EBUSY, false, 0));
    }
    let slot = g.objs.free_vas_slot().ok_or((ENOSPC, false, 0))?;
    // Pre-reserve enough quarantine slots for every live root (plus this new one) so
    // `vas_release` can always record an unretired root without risking OOM later.
    let mut live_roots = 0usize;
    for i in 0..g.objs.vas_end {
        let r = g.objs.vas[i].root;
        if g.objs.vas[i].handle != 0
            && r != 0
            && !g.objs.vas[..i].iter().any(|p| p.handle != 0 && p.root == r)
        {
            live_roots += 1;
        }
    }
    let free_unretired = g.objs.unretired_vas.iter().filter(|u| u.root == 0).count();
    let needed = (live_roots + 1).saturating_sub(free_unretired);
    if needed != 0 && !g.objs.unretired_vas.reserve(needed) {
        return Err((ENOMEM, false, 0));
    }
    let mut p = crate::ga10x_mem::params(0xb8).map_err(|e| (e, false, 0))?;
    let root = g
        .mem
        .vas_server_pdes(&mut p.get()[..0xb8])
        .map_err(|e| (e, false, 0))?;
    if let Err(e) = g.fb_flush() {
        free_space(g, root);
        return Err((e, false, 0));
    }
    let st = match g.rm_page_directory_control(client, object, 0x90f1_0106, &mut p.get()[..0xb8]) {
        Ok(st) => st,
        Err((e, false)) => {
            free_space(g, root);
            return Err((e, false, 0));
        }
        Err((e, true)) => {
            // Retain the PD root with `retained: true` and `space_id: 0` so it stays completely
            // invisible to live handle lookups and `vas_dup`, while remaining allocated until
            // confirmed object/client free (or GPU stop) + FB flush + TLB invalidate.
            g.objs.vas[slot] = Vas {
                client,
                parent,
                handle: object,
                gsp_handle: object,
                retained: true,
                root,
                space_id: 0,
            };
            g.objs.note_vas_used(slot);
            return Err((e, true, root));
        }
    };
    if st != 0 {
        free_space(g, root);
        return Ok((st, 0));
    }
    g.objs.vas[slot] = Vas {
        client,
        parent,
        handle: object,
        gsp_handle: object,
        retained: false,
        root,
        space_id,
    };
    g.objs.note_vas_used(slot);
    Ok((0, root))
}

/// Returns the PD3 root physical address for a live kernel-managed VA space (`FERMI_VASPACE_A`
/// handle or `Device` handle for the implicit default VA space).
pub(crate) fn vas_root(g: &Ga10xGpu, client: u32, handle: u32) -> Option<u64> {
    if handle == 0 {
        return None;
    }
    g.objs
        .active_vas()
        .iter()
        .find(|v| v.is_live() && v.client == client && v.handle == handle)
        .map(|v| v.root)
}

/// Returns `(root, space_id)` for a live kernel-managed VA space (`FERMI_VASPACE_A` or `Device`).
pub(crate) fn vas_root_and_space_id(g: &Ga10xGpu, client: u32, handle: u32) -> Option<(u64, u64)> {
    if handle == 0 {
        return None;
    }
    g.objs
        .active_vas()
        .iter()
        .find(|v| v.is_live() && v.client == client && v.handle == handle)
        .map(|v| (v.root, v.space_id))
}

/// Binds a monotonic RM `space_id` onto an existing live kernel-managed `Vas` entry if it was
/// created before its RM `space_id` was supplied (e.g. standalone channel alloc before first DMA
/// map).
pub(crate) fn bind_vas_space_id(g: &mut Ga10xGpu, client: u32, handle: u32, space_id: u64) {
    if handle == 0 || space_id == 0 {
        return;
    }
    if let Some(v) = g
        .objs
        .active_vas_mut()
        .iter_mut()
        .find(|v| v.is_live() && v.client == client && v.handle == handle)
    {
        if v.space_id == 0 {
            v.space_id = space_id;
        }
    }
}

/// Returns `true` if `root` is a live kernel-managed VA-space PD3 root on `g`.
pub(crate) fn has_vas_root(g: &Ga10xGpu, root: u64) -> bool {
    root != 0
        && g.objs
            .active_vas()
            .iter()
            .any(|v| v.is_live() && v.root == root)
}

/// Returns `true` if `root` is a live or still-unretired kernel-managed VA-space PD3 root
/// belonging to `space_id` (or any live VA space when `space_id == 0`).
pub(crate) fn has_vas_root_for_space(g: &Ga10xGpu, root: u64, space_id: u64) -> bool {
    if root == 0 {
        return false;
    }
    g.objs.active_vas().iter().any(|v| {
        v.handle != 0
            && v.root == root
            && (!v.retained || v.space_id != 0)
            && (space_id == 0 || v.space_id == space_id)
    })
}

pub(crate) fn has_retired_vas(g: &Ga10xGpu, root: u64, space_id: u64) -> bool {
    space_id != 0
        && g.objs.retired_vas.contains(&(root, space_id))
        && !has_vas_root_for_space(g, root, space_id)
        && !is_vas_space_unretired(g, root, space_id)
}

/// Returns `true` if any quarantined context backing is awaiting TLB invalidation for
/// `(root, client)` (`root == 0` matches any root; `client == 0` matches any client; unowned
/// entries with `entry.client == 0` and OOM fallbacks match every client).
fn has_unretired_ctx_for(g: &Ga10xGpu, root: u64, client: u32) -> bool {
    if g.objs.unretired_ctx_oom {
        return true;
    }
    g.objs.unretired_ctx.iter().any(|u| {
        u.pa != 0
            && (client == 0 || u.client == 0 || u.client == client)
            && (root == 0 || u.root == 0 || u.root == root)
    })
}

#[cfg(test)]
std::thread_local! {
    static TEST_TLB_INVAL_OK: core::cell::Cell<Option<bool>> = const { core::cell::Cell::new(None) };
    static TEST_TLB_INVAL_CALLS: core::cell::Cell<u32> = const { core::cell::Cell::new(0) };
    static TEST_LAST_TLB_DEADLINE: core::cell::Cell<u64> = const { core::cell::Cell::new(0) };
    static TEST_LAST_TLB_ROOT: core::cell::Cell<u64> = const { core::cell::Cell::new(0) };
    static TEST_PT_MEM: core::cell::RefCell<std::collections::BTreeMap<u64, u64>> =
        const { core::cell::RefCell::new(std::collections::BTreeMap::new()) };
    static TEST_CTX_UNMAP_CALLS: core::cell::Cell<u32> = const { core::cell::Cell::new(0) };
    static TEST_RECORD_CTX_UNMAP_VAS: core::cell::Cell<bool> = const { core::cell::Cell::new(false) };
    static TEST_CTX_UNMAP_VAS: core::cell::RefCell<std::vec::Vec<u64>> =
        const { core::cell::RefCell::new(std::vec::Vec::new()) };
}

fn pt_rd64(g: &Ga10xGpu, pa: u64) -> u64 {
    #[cfg(test)]
    if g.mem.regs.0.is_null() {
        return TEST_PT_MEM.with(|m| m.borrow().get(&pa).copied().unwrap_or(0));
    }
    g.mem.rd64(pa)
}

fn pt_wr64(g: &Ga10xGpu, pa: u64, val: u64) {
    #[cfg(test)]
    if g.mem.regs.0.is_null() {
        TEST_PT_MEM.with(|m| {
            let mut map = m.borrow_mut();
            if val == 0 {
                map.remove(&pa);
            } else {
                map.insert(pa, val);
            }
        });
        return;
    }
    g.mem.wr64(pa, val);
}

fn flush_and_invalidate_tlb_until(g: &mut Ga10xGpu, root: u64, deadline_ns: Option<u64>) -> bool {
    #[cfg(test)]
    if g.mem.regs.0.is_null() {
        TEST_TLB_INVAL_CALLS.with(|c| c.set(c.get().saturating_add(1)));
        TEST_LAST_TLB_DEADLINE.with(|c| c.set(deadline_ns.unwrap_or(u64::MAX)));
        TEST_LAST_TLB_ROOT.with(|c| c.set(root));
        if let Some(ok) = TEST_TLB_INVAL_OK.with(|c| c.get()) {
            return ok;
        }
    }
    match deadline_ns {
        Some(deadline) => {
            g.fb_flush_until(Some(deadline)).is_ok()
                && g.mem.tlb_invalidate_until(root, deadline).is_ok()
        }
        None => g.fb_flush().is_ok() && g.mem.tlb_invalidate(root).is_ok(),
    }
}

fn flush_and_invalidate_tlb_bounded(g: &mut Ga10xGpu, root: u64, tlb_timeout_us: u64) -> bool {
    let deadline_ns =
        crate::ga10x_gsp::now_ns().saturating_add(tlb_timeout_us.saturating_mul(1_000));
    flush_and_invalidate_tlb_until(g, root, Some(deadline_ns))
}

fn unmap_ctx_page(g: &mut Ga10xGpu, root: u64, va: u64) {
    #[cfg(test)]
    if g.mem.regs.0.is_null() {
        let _ = root;
        TEST_CTX_UNMAP_CALLS.with(|c| c.set(c.get().saturating_add(1)));
        if TEST_RECORD_CTX_UNMAP_VAS.with(|f| f.get()) {
            TEST_CTX_UNMAP_VAS.with(|v| v.borrow_mut().push(va));
        }
        return;
    }
    g.mem.unmap4k(root, va);
}

/// Resumably unmaps `va + *unmapped .. va + len` under `root`. When `deadline_ns` is `Some`,
/// stops once `now_fn() >= deadline` after unmapping at least one page in this call so bounded
/// background teardown neither overruns its pass deadline nor livelocks on a zero-us budget.
/// Returns `true` once the entire range has been unmapped.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn unmap_ctx_range_until<T: FnMut() -> u64>(
    g: &mut Ga10xGpu,
    root: u64,
    va: u64,
    len: u64,
    unmapped: &mut u64,
    made_progress: &mut bool,
    deadline_ns: Option<u64>,
    now_fn: &mut T,
) -> bool {
    while *unmapped < len {
        if *made_progress {
            if let Some(deadline) = deadline_ns {
                if now_fn() >= deadline {
                    return false;
                }
            }
        }
        unmap_ctx_page(g, root, va.saturating_add(*unmapped));
        *unmapped += (len - *unmapped).min(0x1000);
        *made_progress = true;
    }
    true
}

fn unmap_ctx_range(g: &mut Ga10xGpu, root: u64, va: u64, len: u64) {
    let mut unmapped = 0u64;
    let mut made_progress = false;
    let _ = unmap_ctx_range_until(
        g,
        root,
        va,
        len,
        &mut unmapped,
        &mut made_progress,
        None,
        &mut || 0,
    );
}

/// Returns `true` if any concrete quarantined VA-space entry in `unretired_vas` matches
/// `(root, space_id, client)` (excluding global OOM flags and `unretired_ctx` entries so a
/// targeted `(root, space_id)` retry cannot claim ownership of an unowned VA space).
fn has_matching_unretired_vas(g: &Ga10xGpu, root: u64, space_id: u64, client: u32) -> bool {
    g.objs.unretired_vas.iter().any(|u| {
        u.root != 0
            && (client == 0 || u.client == 0 || u.client == client)
            && (root == 0 || u.root == root)
            && (space_id == 0 || u.space_id == space_id)
    })
}

/// Returns `true` if `(root, space_id)` (or any context backing mapped under `root`) owned by
/// `client` (or unowned / global when `client == 0`, `entry.client == 0`, or OOM) is still
/// quarantined awaiting TLB invalidation or bounded page-table reclamation.
fn is_vas_space_unretired_for(g: &Ga10xGpu, root: u64, space_id: u64, client: u32) -> bool {
    if g.objs.unretired_vas_oom || has_unretired_ctx_for(g, root, client) {
        return true;
    }
    has_matching_unretired_vas(g, root, space_id, client)
}

/// Returns `true` if `(root, space_id)` (or any context backing mapped under `root`) is still
/// quarantined awaiting TLB invalidation.
pub(crate) fn is_vas_space_unretired(g: &Ga10xGpu, root: u64, space_id: u64) -> bool {
    is_vas_space_unretired_for(g, root, space_id, 0)
}

/// Returns `true` if `g` has any live implicit device default VA space or quarantined unretired
/// VA space / context backing awaiting TLB invalidation.
pub(crate) fn has_any_device_default_vas(g: &Ga10xGpu) -> bool {
    if is_vas_space_unretired(g, 0, 0) {
        return true;
    }
    g.objs
        .active_vas()
        .iter()
        .any(|v| v.handle != 0 && v.root != 0 && v.gsp_handle != v.handle)
}

/// Retries FB flush + TLB invalidation and/or resumable page-table freeing for quarantined
/// `(root, space_id)` VA roots and context backings scoped to `client_filter` (`0` = any client,
/// nonzero = entries owned by `client_filter` plus unowned `client == 0` / OOM fallbacks) under
/// one absolute `deadline_ns` and optional page-table `WalkBudget`. Returns `None` if nothing
/// matching is quarantined, `Some(true)` once matching entries retire, or `Some(false)` if
/// invalidation or page-table freeing remains pending.
#[inline(never)]
fn retry_unretired_vas_until<T: FnMut() -> u64>(
    g: &mut Ga10xGpu,
    root: u64,
    space_id: u64,
    client_filter: u32,
    deadline_ns: Option<u64>,
    mut budget: Option<&mut WalkBudget>,
    now_fn: &mut T,
) -> Option<bool> {
    let has_target = if root == 0 && space_id == 0 {
        is_vas_space_unretired_for(g, 0, 0, client_filter)
    } else {
        // Targeted `(root, space_id)` retry (used by `ga10x_unmap_root` -> `unmap_space_checked`):
        // only own and retire entries explicitly quarantined in `unretired_vas` for `(root, space_id)`.
        // Global OOM flags or pending context-backing quarantines (including `root == 0` entries)
        // must not make an unowned `(root, space_id)` report `Some(true)` (`OK`).
        has_matching_unretired_vas(g, root, space_id, client_filter)
    };
    if !has_target {
        return None;
    }
    let client_matches = |owner: u32| client_filter == 0 || owner == 0 || owner == client_filter;
    let vas_matches = |u: UnretiredVas| {
        u.root != 0
            && client_matches(u.client)
            && (root == 0 || u.root == root)
            && (space_id == 0 || u.space_id == space_id)
    };
    let ctx_matches = |u: UnretiredCtx| {
        u.pa != 0 && client_matches(u.client) && (root == 0 || u.root == 0 || u.root == root)
    };
    let global_inval = g.objs.unretired_vas_oom
        || g.objs.unretired_ctx_oom
        || (client_filter == 0 && root == 0)
        || g.objs
            .unretired_ctx
            .iter()
            .any(|&u| ctx_matches(u) && !u.tlb_invalidated && u.root == 0);
    let needs_tlb_inval = g.objs.unretired_vas_oom
        || g.objs.unretired_ctx_oom
        || g.objs
            .unretired_ctx
            .iter()
            .any(|&u| ctx_matches(u) && !u.tlb_invalidated)
        || g.objs
            .unretired_vas
            .iter()
            .any(|&u| vas_matches(u) && !u.tlb_invalidated);
    if needs_tlb_inval {
        let inv_root = if global_inval {
            0
        } else if root != 0 {
            root
        } else {
            let mut single: Option<u64> = None;
            let mut multi = false;
            for &u in g.objs.unretired_vas.iter() {
                if vas_matches(u) && !u.tlb_invalidated {
                    match single {
                        None => single = Some(u.root),
                        Some(r) if r == u.root => {}
                        Some(_) => {
                            multi = true;
                            break;
                        }
                    }
                }
            }
            if !multi {
                for &u in g.objs.unretired_ctx.iter() {
                    if ctx_matches(u) && !u.tlb_invalidated {
                        if u.root == 0 {
                            multi = true;
                            break;
                        }
                        match single {
                            None => single = Some(u.root),
                            Some(r) if r == u.root => {}
                            Some(_) => {
                                multi = true;
                                break;
                            }
                        }
                    }
                }
            }
            if multi {
                0
            } else {
                single.unwrap_or(0)
            }
        };
        if !flush_and_invalidate_tlb_until(g, inv_root, deadline_ns) {
            return Some(false);
        }
        let invalidated_all = inv_root == 0;
        for u in g.objs.unretired_vas.iter_mut() {
            if u.root != 0 && (invalidated_all || u.root == inv_root) {
                u.tlb_invalidated = true;
            }
        }
        if invalidated_all {
            g.objs.unretired_vas_oom = false;
        }
        for u in g.objs.unretired_ctx.iter_mut() {
            if u.pa != 0 && (invalidated_all || u.root == inv_root) {
                u.tlb_invalidated = true;
            }
        }
        if invalidated_all {
            g.objs.unretired_ctx_oom = false;
        }
    }
    let ctx_n = g.objs.unretired_ctx.len();
    let mut ctx_remaining = false;
    for i in 0..ctx_n {
        let u = g.objs.unretired_ctx.as_slice()[i];
        if u.pa == 0 {
            continue;
        }
        if u.tlb_invalidated && ctx_matches(u) {
            g.objs.unretired_ctx.as_mut_slice()[i] = UnretiredCtx::EMPTY;
            g.mem.free(u.pa, u.size);
        } else {
            ctx_remaining = true;
        }
    }
    if !ctx_remaining && !g.objs.unretired_ctx_oom {
        g.objs.unretired_ctx.clear();
    }
    let n = g.objs.unretired_vas.len();
    let mut remaining = false;
    let mut incomplete = false;
    for i in 0..n {
        let u = g.objs.unretired_vas.as_slice()[i];
        if u.root == 0 {
            continue;
        }
        if !vas_matches(u) {
            remaining = true;
            continue;
        }
        if !u.tlb_invalidated {
            remaining = true;
            incomplete = true;
            continue;
        }
        if let Some(b) = budget.as_deref_mut() {
            if incomplete
                || b.nodes_left == 0
                || ((needs_tlb_inval || b.made_progress) && now_fn() > b.deadline_ns)
            {
                remaining = true;
                incomplete = true;
                continue;
            }
            if free_space_until(g, u.root, b, now_fn) {
                g.objs.unretired_vas.as_mut_slice()[i] = UnretiredVas::EMPTY;
                record_retired_vas(g, u.root, u.space_id);
            } else {
                remaining = true;
                incomplete = true;
            }
        } else {
            g.objs.unretired_vas.as_mut_slice()[i] = UnretiredVas::EMPTY;
            retire_vas(g, u.root, u.space_id);
        }
    }
    if !remaining && !g.objs.unretired_vas_oom {
        // Keep pre-reserved quarantine capacity while VA roots may still be live so a later
        // failed invalidation never needs a heap allocation; `release_all` frees the buffer.
        g.objs.unretired_vas.clear();
    }
    Some(!incomplete)
}

#[inline(never)]
pub(crate) fn retry_unretired_vas(g: &mut Ga10xGpu, root: u64, space_id: u64) -> Option<bool> {
    retry_unretired_vas_until(g, root, space_id, 0, None, None, &mut || 0)
}

#[inline(never)]
pub(crate) fn retry_unretired_vas_bounded(
    g: &mut Ga10xGpu,
    root: u64,
    space_id: u64,
    client: u32,
    deadline_ns: Option<u64>,
) -> Option<bool> {
    retry_unretired_vas_until(
        g,
        root,
        space_id,
        client,
        deadline_ns,
        None,
        &mut crate::ga10x_gsp::now_ns,
    )
}

#[inline(never)]
fn record_unretired_vas_state(
    g: &mut Ga10xGpu,
    client: u32,
    root: u64,
    space_id: u64,
    tlb_invalidated: bool,
) {
    if root == 0 {
        return;
    }
    for slot in g.objs.unretired_vas.iter_mut() {
        if slot.root == root && slot.space_id == space_id {
            slot.tlb_invalidated |= tlb_invalidated;
            if slot.client != client {
                slot.client = 0;
            }
            return;
        }
    }
    let entry = UnretiredVas {
        client,
        root,
        space_id,
        tlb_invalidated,
    };
    for slot in g.objs.unretired_vas.iter_mut() {
        if slot.root == 0 {
            *slot = entry;
            return;
        }
    }
    if g.objs.unretired_vas.push(entry).is_none() {
        g.objs.unretired_vas_oom = true;
    }
}

/// Pre-reserves `unretired_ctx` capacity for every live mapped falcon/TSG context backing plus
/// `extra` newly mapped buffers so a later bounded TLB invalidation failure during teardown or
/// rollback can always quarantine `UnretiredCtx` without risking OOM.
#[inline(never)]
fn reserve_unretired_ctx(g: &mut Ga10xGpu, extra: usize) -> Result<(), i32> {
    let mut live_ctx = 0usize;
    for c in &g.objs.chan {
        if c.handle != 0 && c.flcn_ctx_pa != 0 && c.flcn_ctx_va != 0 && c.flcn_ctx_size != 0 {
            live_ctx += 1;
        }
    }
    for t in &g.objs.tsg {
        if t.handle != 0 && t.ctx_promoted && t.ctx_map_root != 0 {
            for k in 0..3 {
                if t.ctx[k] != 0
                    && t.ctx_size[k] != 0
                    && t.ctx_map_va[k] != 0
                    && t.ctx_map_len[k] != 0
                {
                    live_ctx += 1;
                }
            }
        }
    }
    let free_slots = g.objs.unretired_ctx.iter().filter(|u| u.pa == 0).count();
    let needed = (live_ctx + extra).saturating_sub(free_slots);
    if needed != 0 && !g.objs.unretired_ctx.reserve(needed) {
        return Err(ENOMEM);
    }
    Ok(())
}

#[inline(never)]
fn record_unretired_ctx(g: &mut Ga10xGpu, client: u32, root: u64, pa: u64, size: u64) {
    if pa == 0 || size == 0 {
        return;
    }
    let entry = UnretiredCtx {
        client,
        root,
        pa,
        size,
        tlb_invalidated: false,
    };
    for slot in g.objs.unretired_ctx.iter_mut() {
        if slot.pa == 0 {
            *slot = entry;
            return;
        }
    }
    if g.objs.unretired_ctx.push(entry).is_none() {
        g.objs.unretired_ctx_oom = true;
    }
}

/// Base of kernel-internal `FERMI_VASPACE_A` handles backing each `Device`'s implicit default VA
/// space (`hVASpace == 0`, used by standalone RM channels such as NVENC/NVDEC). Each slot uses a
/// distinct `DEV_DEFAULT_VAS_BASE + slot + 1` handle so clients with multiple devices never collide.
const DEV_DEFAULT_VAS_BASE: u32 = 0x5b00_0000;

/// Ensures a `Device`'s implicit default VA space (`hVASpace == 0`) has a live kernel-managed
/// `FERMI_VASPACE_A` on GSP-RM with its split-VAS server-reserved PDEs installed, tracked under
/// `(client, device)` so freeing the `Device` releases the page tables cleanly.
/// When another Device already owns a live root for the same nonzero `space_id` (`hClientShare`),
/// reuses that existing root and duplicates the GSP-RM `FERMI_VASPACE_A` handle so each Device
/// retains its own reference and the root is only retired/freed when the last Device releases it.
/// Returns `Ok((0, gsp_vas_handle))` on success.
#[inline(never)]
pub(crate) fn ensure_device_vas_kernel_side(
    g: &mut Ga10xGpu,
    client: u32,
    device: u32,
    space_id: u64,
) -> Result<(u32, u32), i32> {
    if device == 0 {
        return Err(EINVAL);
    }
    if let Some(v) = g
        .objs
        .active_vas_mut()
        .iter_mut()
        .find(|v| v.is_live() && v.client == client && v.handle == device)
    {
        if v.space_id == 0 && space_id != 0 {
            v.space_id = space_id;
        }
        return Ok((0, v.gsp_handle));
    }
    // Reconcile any retained failed default-VA child associated with this `device` before
    // reserving another slot so repeated failures cannot accumulate in the shared 256-entry
    // table.
    reconcile_retained_vas_inner(g, client, device, true)?;
    let slot = g.objs.free_vas_slot().ok_or(ENOSPC)?;
    let default_vas_handle = |idx: usize| DEV_DEFAULT_VAS_BASE | ((idx as u32) + 1);
    let gsp_handle = Some(default_vas_handle(slot))
        .filter(|&h| !g.objs.has_vas_entry(client, h))
        .or_else(|| {
            (0..MAX_VAS)
                .map(default_vas_handle)
                .find(|&h| !g.objs.has_vas_entry(client, h))
        })
        .ok_or(ENOSPC)?;
    // Reuse the existing PD3 root when another Device shares the same default-space identity
    // (`hClientShare`), duplicating the GSP-RM `0x90f1` handle under `(client, device)` so each
    // Device retains its own reference to the shared root.
    if space_id != 0 {
        if let Some((src_client, src_gsp_handle, existing_root)) = g
            .objs
            .active_vas()
            .iter()
            .find(|v| v.is_live() && v.space_id == space_id)
            .map(|v| (v.client, v.gsp_handle, v.root))
        {
            let st = g.rm_dup_object(client, device, gsp_handle, src_client, src_gsp_handle, 0)?;
            if st != 0 {
                return Ok((st, 0));
            }
            g.objs.vas[slot] = Vas {
                client,
                parent: device,
                handle: device,
                gsp_handle,
                retained: false,
                root: existing_root,
                space_id,
            };
            g.objs.note_vas_used(slot);
            return Ok((0, gsp_handle));
        }
    }
    let mut pb = crate::ga10x_mem::params(0x38)?;
    let va = &mut pb.get()[..0x38];
    fw::zero(va);
    // NV_VASPACE_ALLOCATION_INDEX_GPU_NEW = 0x00, flags = 0 (kernel-managed).
    let st = g.rm_alloc(client, device, gsp_handle, 0x90f1, va)?;
    if st != 0 {
        return Ok((st, 0));
    }
    match vas_kernel_side_staged(g, client, device, gsp_handle, space_id) {
        Ok((0, _root)) => {
            if let Some(v) = g
                .objs
                .active_vas_mut()
                .iter_mut()
                .find(|v| v.is_live() && v.client == client && v.handle == gsp_handle)
            {
                v.handle = device;
                v.gsp_handle = gsp_handle;
                v.space_id = space_id;
            }
            Ok((0, gsp_handle))
        }
        Ok((st, _)) => {
            let _ = g.rm_free(client, device, gsp_handle);
            Ok((st, 0))
        }
        Err((e, published, _)) => {
            let freed = matches!(
                g.rm_free(client, device, gsp_handle),
                Ok(0 | ST_OBJECT_NOT_FOUND)
            );
            if freed {
                release_kernel_vas(g, client, gsp_handle);
            } else if published {
                if let Some(v) = g
                    .objs
                    .active_vas_mut()
                    .iter_mut()
                    .find(|v| v.retained && v.client == client && v.handle == gsp_handle)
                {
                    // Keep the parent `device` handle on the newly retained child entry so
                    // `obj_free(g, client, device)` releases it and a retry reconciles this slot
                    // instead of allocating another one.
                    v.handle = device;
                }
            }
            Err(e)
        }
    }
}

/// Default per-pass table-free quota for bounded VAS page-table reclamation on background /
/// retained-owner retry paths. Small VA spaces finish in one pass while very large spaces yield
/// across retry ticks instead of holding `nv_rs_rmapi_lock` indefinitely.
pub(crate) const BOUNDED_FREE_TREE_NODES: u32 = 16;

/// Shared retirement budget carried across one or more `client_free_with_budget` calls during a
/// single locked pass (e.g. `free_client_root_on_gpu`, `close`, `step_retained_clients_async`, or
/// `retry_retained_clients_on_gpu`), bounding aggregate local retirement time and page-table frees
/// across all roots retired under the same `nv_rs_rmapi_lock` hold.
///
/// Local retirement time is tracked as `remaining_ns` and charged only while local teardown runs
/// inside `client_free_with_budget_using`, so blocking firmware `RM_FREE` RPCs before or between
/// local retirements never consume the FB-flush / TLB-invalidation window.
pub(crate) struct ClientRetireBudget {
    remaining_ns: u64,
    tlb_timeout_zero: bool,
    per_op_wait: bool,
    walk_nodes_left: Option<u32>,
    started_any: bool,
}

impl ClientRetireBudget {
    pub(crate) fn new(tlb_timeout_us: u64, node_quota: Option<u32>) -> Self {
        Self {
            remaining_ns: tlb_timeout_us.saturating_mul(1_000),
            tlb_timeout_zero: tlb_timeout_us == 0,
            per_op_wait: false,
            walk_nodes_left: node_quota,
            started_any: false,
        }
    }

    /// Synchronous explicit root FREE budget: gives each FB flush and each pre/post-trigger TLB
    /// wait its full per-operation limit (preserving 200 ms per wait on explicit FREE) while still
    /// retaining backing on any genuine timeout.
    pub(crate) fn new_synchronous() -> Self {
        Self {
            remaining_ns: u64::MAX,
            tlb_timeout_zero: false,
            per_op_wait: true,
            walk_nodes_left: None,
            started_any: false,
        }
    }

    #[inline]
    fn can_start_work<T: FnMut() -> u64>(
        &self,
        walk_budget: Option<&WalkBudget>,
        call_deadline: u64,
        now_fn: &mut T,
    ) -> bool {
        if self.per_op_wait {
            return true;
        }
        if walk_budget.is_some_and(|b| b.nodes_left == 0) {
            return false;
        }
        if self.tlb_timeout_zero {
            return !self.started_any;
        }
        let now = now_fn();
        !self.started_any || (self.remaining_ns > 0 && now < call_deadline)
    }

    /// Returns `true` once this shared pass budget has no remaining capacity (table quota spent,
    /// or local retirement time budget exhausted after work has started).
    #[inline]
    pub(crate) fn is_exhausted(&self) -> bool {
        if self.per_op_wait {
            return false;
        }
        if self.walk_nodes_left == Some(0) {
            return true;
        }
        if !self.started_any {
            return false;
        }
        self.tlb_timeout_zero || self.remaining_ns == 0
    }

    /// Returns `None` for synchronous per-op waits, `Some(0)` when the time/node budget is already
    /// exhausted, or `Some(deadline_ns)` for a bounded background pass.
    #[inline]
    pub(crate) fn remaining_deadline_ns(&self, now_ns: u64) -> Option<u64> {
        if self.per_op_wait {
            return None;
        }
        if self.walk_nodes_left == Some(0) || self.tlb_timeout_zero || self.remaining_ns == 0 {
            return Some(0);
        }
        Some(now_ns.saturating_add(self.remaining_ns))
    }

    /// Charges elapsed wall-clock time from a bounded cleanup helper back into this budget.
    #[inline]
    pub(crate) fn charge_elapsed(&mut self, elapsed_ns: u64, timed_out: bool) {
        if self.per_op_wait {
            return;
        }
        self.started_any = true;
        self.remaining_ns = if timed_out {
            0
        } else {
            self.remaining_ns.saturating_sub(elapsed_ns)
        };
    }

    /// Executes a bounded FB flush (e.g. after clearing display instance-memory bindings on
    /// confirmed client-root free) under this shared retirement budget, charging elapsed time
    /// against `remaining_ns` and skipping the wait once the time budget is exhausted.
    #[inline]
    pub(crate) fn fb_flush_bounded(&mut self, g: &mut Ga10xGpu) -> bool {
        if self.per_op_wait {
            self.started_any = true;
            return g.fb_flush().is_ok();
        }
        self.fb_flush_bounded_using(crate::ga10x_gsp::now_ns, |deadline_ns| {
            g.fb_flush_until(Some(deadline_ns)).is_ok()
        })
    }

    pub(crate) fn fb_flush_bounded_using<T, F>(&mut self, mut now_fn: T, mut flush_until: F) -> bool
    where
        T: FnMut() -> u64,
        F: FnMut(u64) -> bool,
    {
        self.started_any = true;
        if self.tlb_timeout_zero || self.remaining_ns == 0 {
            self.remaining_ns = 0;
            return false;
        }
        let start = now_fn();
        let deadline_ns = start.saturating_add(self.remaining_ns);
        let ok = flush_until(deadline_ns);
        let elapsed = now_fn().saturating_sub(start);
        self.remaining_ns = if ok {
            self.remaining_ns.saturating_sub(elapsed)
        } else {
            0
        };
        ok
    }

    #[cfg(test)]
    pub(crate) fn charge_nodes(&mut self, count: u32) {
        self.started_any = true;
        if let Some(left) = self.walk_nodes_left.as_mut() {
            *left = left.saturating_sub(count);
        }
    }

    #[cfg(test)]
    pub(crate) fn nodes_left(&self) -> Option<u32> {
        self.walk_nodes_left
    }

    #[cfg(test)]
    pub(crate) fn remaining_ns(&self) -> u64 {
        self.remaining_ns
    }
}

struct WalkBudget {
    deadline_ns: u64,
    nodes_left: u32,
    made_progress: bool,
}

impl WalkBudget {
    fn new(deadline_ns: u64, nodes_left: u32) -> Self {
        Self {
            deadline_ns,
            nodes_left,
            made_progress: false,
        }
    }

    #[inline]
    fn exhausted<T: FnMut() -> u64>(&self, now_fn: &mut T) -> bool {
        self.nodes_left == 0 || (self.made_progress && now_fn() > self.deadline_ns)
    }

    #[inline]
    fn note_freed(&mut self) {
        self.made_progress = true;
        self.nodes_left = self.nodes_left.saturating_sub(1);
    }
}

/// Frees the tables of the kernel-managed space with root `root` unconditionally (`free_tree_inner`).
fn free_space(g: &mut Ga10xGpu, root: u64) {
    let level = if g.mem.v3 { 4 } else { 3 };
    let _ = free_tree_inner(g, root, level, None, &mut || 0);
}

/// Resumably frees the tables of the kernel-managed space with root `root`, stopping once
/// `budget` reaches its table quota or `deadline_ns` (after freeing at least one table).
/// Every freed child's PDE is zeroed in its parent so the next retry pass skips finished subtrees.
fn free_space_until<T: FnMut() -> u64>(
    g: &mut Ga10xGpu,
    root: u64,
    budget: &mut WalkBudget,
    now_fn: &mut T,
) -> bool {
    let level = if g.mem.v3 { 4 } else { 3 };
    free_tree_inner(g, root, level, Some(budget), now_fn)
}

/// Frees a kernel-managed space's tables: every directory and page table reached from `table` that is in the
/// kernel-side area (GSP-RM's own tables below its reserved range are not ours and stay). `level`: 4 = PD4 (the root
/// in MMU format version 3) .. 0 = PD0.
#[inline(never)]
fn free_tree_inner<T: FnMut() -> u64>(
    g: &mut Ga10xGpu,
    table: u64,
    level: u32,
    mut budget: Option<&mut WalkBudget>,
    now_fn: &mut T,
) -> bool {
    if table < g.mem.int_floor || table >= g.mem.int_top {
        return true;
    }
    let (entries, stride) = match level {
        4 => (2u64, 8u64),
        3 if !g.mem.v3 => (4, 8),
        1..=3 => (512, 8),
        0 => (256, 16),
        _ => (0, 0),
    };
    for i in 0..entries {
        if (i & 63) == 0 && i != 0 {
            if let Some(b) = budget.as_deref()
                && b.exhausted(now_fn)
            {
                return false;
            }
        }
        let off = i * stride;
        // PD0: the small-page table pointer is the upper half; the lower half is a big-page table or a 2 MiB PTE
        let halves: &[u64] = if level == 0 { &[0, 8] } else { &[0] };
        for &h in halves {
            let entry_pa = table + off + h;
            let Some(child) = g.mem.pde_target(pt_rd64(g, entry_pa)) else {
                continue; // a PTE, or nothing
            };
            if child < g.mem.int_floor || child >= g.mem.int_top {
                continue; // GSP-RM's own table; leave untouched
            }
            if let Some(b) = budget.as_deref()
                && b.exhausted(now_fn)
            {
                return false;
            }
            if level > 0 {
                if !free_tree_inner(g, child, level - 1, budget.as_deref_mut(), now_fn) {
                    return false;
                }
                if budget.is_some() {
                    pt_wr64(g, entry_pa, 0);
                }
            } else {
                g.mem.free(child, 0x1000);
                if let Some(b) = budget.as_deref_mut() {
                    pt_wr64(g, entry_pa, 0);
                    b.note_freed();
                }
            }
        }
    }
    if let Some(b) = budget.as_deref()
        && b.exhausted(now_fn)
    {
        return false;
    }
    g.mem.free(table, 0x1000);
    if let Some(b) = budget.as_deref_mut() {
        b.note_freed();
    }
    true
}
#[inline(never)]
pub(crate) fn vas_dup(
    g: &mut Ga10xGpu,
    src_client: u32,
    src_object: u32,
    dst_client: u32,
    dst_parent: u32,
    dst_object: u32,
) -> Result<(), i32> {
    let Some((root, space_id)) = g
        .objs
        .active_vas()
        .iter()
        .find(|v| v.is_live() && v.handle == src_object && v.client == src_client)
        .map(|v| (v.root, v.space_id))
    else {
        return Ok(());
    };
    if dst_object == 0 {
        return Err(EINVAL);
    }
    if g.objs.has_vas_entry(dst_client, dst_object) {
        return Err(EBUSY);
    }
    let slot = g.objs.free_vas_slot().ok_or(ENOSPC)?;
    g.objs.vas[slot] = Vas {
        client: dst_client,
        parent: dst_parent,
        handle: dst_object,
        gsp_handle: dst_object,
        retained: false,
        root,
        space_id,
    };
    g.objs.note_vas_used(slot);
    Ok(())
}

#[inline(never)]
fn record_retired_vas(g: &mut Ga10xGpu, root: u64, space_id: u64) {
    if space_id != 0 {
        let slot = g.objs.next_retired_vas;
        g.objs.retired_vas[slot] = (root, space_id);
        g.objs.next_retired_vas = (slot + 1) % MAX_VAS;
    }
}

#[inline(never)]
fn retire_vas(g: &mut Ga10xGpu, root: u64, space_id: u64) {
    free_space(g, root);
    record_retired_vas(g, root, space_id);
}

/// Retires already-unmapped quarantined context backings bound to `root` after FB flush + TLB
/// invalidation for `root` succeeds, so the owning VA space no longer reports active.
#[inline(never)]
fn retire_unretired_ctx_for_root(g: &mut Ga10xGpu, root: u64) {
    if root == 0 {
        return;
    }
    let ctx_n = g.objs.unretired_ctx.len();
    let mut ctx_remaining = false;
    for i in 0..ctx_n {
        let u = g.objs.unretired_ctx.as_slice()[i];
        if u.pa == 0 {
            continue;
        }
        if u.root == root {
            g.objs.unretired_ctx.as_mut_slice()[i] = UnretiredCtx::EMPTY;
            g.mem.free(u.pa, u.size);
        } else {
            ctx_remaining = true;
        }
    }
    if !ctx_remaining && !g.objs.unretired_ctx_oom {
        g.objs.unretired_ctx.clear();
    }
}

#[inline(never)]
fn vas_release_until<T: FnMut() -> u64>(
    g: &mut Ga10xGpu,
    i: usize,
    deadline_ns: Option<u64>,
    budget: Option<&mut WalkBudget>,
    now_fn: &mut T,
) -> bool {
    let client = g.objs.vas[i].client;
    let root = g.objs.vas[i].root;
    let space_id = g.objs.vas[i].space_id;
    g.objs.vas[i] = Vas {
        client: 0,
        parent: 0,
        handle: 0,
        gsp_handle: 0,
        retained: false,
        root: 0,
        space_id: 0,
    };
    g.objs.shrink_vas_end();
    if root != 0
        && !g
            .objs
            .active_vas()
            .iter()
            .any(|v| v.handle != 0 && v.root == root)
    {
        g.mem.invalidate_pd0_cache_root(root);
        // Only recycle `root` back into `g.mem`'s first-fit pool after confirming FB flush and
        // TLB invalidation; otherwise quarantine `(client, root, space_id)` so hardware cannot
        // walk stale PTEs in a reused root page.
        if flush_and_invalidate_tlb_until(g, root, deadline_ns) {
            retire_unretired_ctx_for_root(g, root);
            if let Some(b) = budget {
                if b.nodes_left == 0 || now_fn() > b.deadline_ns {
                    record_unretired_vas_state(g, client, root, space_id, true);
                    return false;
                }
                if !free_space_until(g, root, b, now_fn) {
                    record_unretired_vas_state(g, client, root, space_id, true);
                    return false;
                }
                record_retired_vas(g, root, space_id);
                true
            } else {
                retire_vas(g, root, space_id);
                true
            }
        } else {
            record_unretired_vas_state(g, client, root, space_id, false);
            false
        }
    } else {
        true
    }
}

#[inline(never)]
fn vas_release(g: &mut Ga10xGpu, i: usize) {
    let _ = vas_release_until(g, i, None, None, &mut || 0);
}

/// Releases all kernel-managed VA space entries (live or retained) tracked under
/// `(client, handle)`, flushing FB and invalidating each root's TLB entries (or quarantining
/// its root on invalidation failure).
#[inline(never)]
pub(crate) fn release_kernel_vas(g: &mut Ga10xGpu, client: u32, handle: u32) {
    if handle == 0 {
        return;
    }
    let end = g.objs.vas_end;
    for i in 0..end {
        if g.objs.vas[i].client == client && g.objs.vas[i].handle == handle {
            vas_release(g, i);
        }
    }
}

// ---- channel groups, context shares, channels ----
#[inline(never)]
fn chan_release_until<T: FnMut() -> u64>(
    g: &mut Ga10xGpu,
    i: usize,
    deadline_ns: Option<u64>,
    now_fn: &mut T,
) -> bool {
    let c = g.objs.chan[i];
    let flcn_root = if c.flcn_ctx_pa != 0 && c.flcn_ctx_size != 0 && c.flcn_ctx_va != 0 {
        vas_root(g, c.client, c.vas)
    } else {
        None
    };
    if let Some(root) = flcn_root {
        let mut unmapped = c.flcn_ctx_unmapped;
        let mut made_progress = false;
        if !unmap_ctx_range_until(
            g,
            root,
            c.flcn_ctx_va,
            c.flcn_ctx_size,
            &mut unmapped,
            &mut made_progress,
            deadline_ns,
            now_fn,
        ) {
            g.objs.chan[i].flcn_ctx_unmapped = unmapped;
            return false;
        }
        g.objs.chan[i].flcn_ctx_unmapped = unmapped;
    }
    g.xid_channel_freed(c.chid, c.process);
    g.objs.chid_set(c.chid as usize, false);
    if c.own_mthd != 0 && c.own_mthd_size != 0 {
        g.sys.free(c.own_mthd, u64::from(c.own_mthd_size));
    }
    let mut ctx_retired = true;
    if c.flcn_ctx_pa != 0 && c.flcn_ctx_size != 0 {
        if c.flcn_ctx_va != 0 {
            if let Some(root) = flcn_root {
                if flush_and_invalidate_tlb_until(g, root, deadline_ns) {
                    g.mem.free(c.flcn_ctx_pa, c.flcn_ctx_size);
                } else {
                    record_unretired_ctx(g, c.client, root, c.flcn_ctx_pa, c.flcn_ctx_size);
                    ctx_retired = false;
                }
            } else if is_vas_space_unretired(g, 0, 0) {
                // VAS was already removed from `g.objs.vas` with pending TLB invalidation; keep
                // context backing quarantined until the pending invalidation succeeds.
                record_unretired_ctx(g, c.client, 0, c.flcn_ctx_pa, c.flcn_ctx_size);
                ctx_retired = false;
            } else {
                g.mem.free(c.flcn_ctx_pa, c.flcn_ctx_size);
            }
        } else {
            g.mem.free(c.flcn_ctx_pa, c.flcn_ctx_size);
        }
    }
    let inst = c.inst;
    let old_client = c.client;
    let old_userd_mem = c.userd_mem;
    let old_err_mem = c.err_mem;
    let c = &mut g.objs.chan[i];
    c.handle = 0;
    c.client = 0;
    c.parent = 0;
    c.tsg = 0;
    c.internal_tsg_slot = 0;
    c.engine = 0;
    c.vas = 0;
    c.own_mthd = 0;
    c.own_mthd_size = 0;
    c.flcn_ctx_pa = 0;
    c.flcn_ctx_va = 0;
    c.flcn_ctx_size = 0;
    c.flcn_ctx_unmapped = 0;
    c.err = 0;
    c.err_off = 0;
    c.err_vram = false;
    c.err_pa = 0;
    c.err_size = 0;
    c.notif_index = 0;
    c.userd_pa = 0;
    c.alloc_seq = 0;
    c.privileged = false;
    c.host_retired = false;
    c.userd_mem = 0;
    c.err_mem = 0;
    c.process = ChannelProcess::NONE;
    c.err_ctxdma = 0;
    c.err_ctxdma_id = 0;
    g.objs.chan_mem_remove(old_client, old_userd_mem);
    g.objs.chan_mem_remove(old_client, old_err_mem);
    g.objs.shrink_chan_end();
    g.mem.free(inst, 0x1000);
    ctx_retired
}

#[inline(never)]
fn chan_release(g: &mut Ga10xGpu, i: usize) {
    let _ = chan_release_until(g, i, None, &mut || 0);
}

#[inline(never)]
fn unmap_ctx_bufs_until<T: FnMut() -> u64>(
    g: &mut Ga10xGpu,
    root: u64,
    vas: &[u64; 3],
    lens: &[u64; 3],
    unmapped: &mut [u64; 3],
    deadline_ns: Option<u64>,
    now_fn: &mut T,
) -> Option<bool> {
    if root == 0 {
        return Some(false);
    }
    let mut any = false;
    let mut made_progress = false;
    for k in 0..3 {
        let va = vas[k];
        let len = lens[k];
        if va == 0 || len == 0 {
            continue;
        }
        any = true;
        if !unmap_ctx_range_until(
            g,
            root,
            va,
            len,
            &mut unmapped[k],
            &mut made_progress,
            deadline_ns,
            now_fn,
        ) {
            return None;
        }
    }
    Some(any)
}

#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn flush_and_release_ctx_bufs(
    g: &mut Ga10xGpu,
    client: u32,
    root: u64,
    vas: &[u64; 3],
    lens: &[u64; 3],
    pas: &[u64; 3],
    sizes: &[u64; 3],
    free_pas: bool,
    any_mapped: bool,
    deadline_ns: Option<u64>,
) -> bool {
    let retired = if any_mapped {
        flush_and_invalidate_tlb_until(g, root, deadline_ns)
    } else {
        true
    };
    if free_pas {
        for k in 0..3 {
            if pas[k] == 0 || sizes[k] == 0 {
                continue;
            }
            if retired || root == 0 || vas[k] == 0 || lens[k] == 0 {
                g.mem.free(pas[k], sizes[k]);
            } else {
                record_unretired_ctx(g, client, root, pas[k], sizes[k]);
            }
        }
    }
    retired
}

#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn release_or_quarantine_ctx_bufs(
    g: &mut Ga10xGpu,
    client: u32,
    root: u64,
    vas: &[u64; 3],
    lens: &[u64; 3],
    pas: &[u64; 3],
    sizes: &[u64; 3],
    free_pas: bool,
) -> bool {
    let mut unmapped = [0u64; 3];
    let any_mapped =
        unmap_ctx_bufs_until(g, root, vas, lens, &mut unmapped, None, &mut || 0).unwrap_or(true);
    flush_and_release_ctx_bufs(
        g, client, root, vas, lens, pas, sizes, free_pas, any_mapped, None,
    )
}

#[inline(never)]
fn tsg_release_until<T: FnMut() -> u64>(
    g: &mut Ga10xGpu,
    i: usize,
    deadline_ns: Option<u64>,
    now_fn: &mut T,
) -> bool {
    let client = g.objs.tsg[i].client;
    let mthd_size = u64::from(g.objs.tsg[i].mthd_size);
    let m0 = g.objs.tsg[i].mthd[0];
    let m1 = g.objs.tsg[i].mthd[1];
    let ctx_promoted = g.objs.tsg[i].ctx_promoted;
    let ctx = g.objs.tsg[i].ctx;
    let ctx_size = g.objs.tsg[i].ctx_size;
    let ctx_map_root = g.objs.tsg[i].ctx_map_root;
    let ctx_map_va = g.objs.tsg[i].ctx_map_va;
    let ctx_map_len = g.objs.tsg[i].ctx_map_len;
    let mut ctx_unmapped = g.objs.tsg[i].ctx_unmapped;
    let Some(any_mapped) = unmap_ctx_bufs_until(
        g,
        ctx_map_root,
        &ctx_map_va,
        &ctx_map_len,
        &mut ctx_unmapped,
        deadline_ns,
        now_fn,
    ) else {
        g.objs.tsg[i].ctx_unmapped = ctx_unmapped;
        return false;
    };
    g.sys.free(m0, mthd_size);
    g.sys.free(m1, mthd_size);
    let ctx_retired = flush_and_release_ctx_bufs(
        g,
        client,
        ctx_map_root,
        &ctx_map_va,
        &ctx_map_len,
        &ctx,
        &ctx_size,
        ctx_promoted,
        any_mapped,
        deadline_ns,
    );
    let t = &mut g.objs.tsg[i];
    t.handle = 0;
    t.client = 0;
    t.implicit = false;
    t.privileged = false;
    t.clear_ctx_and_mthd();
    g.objs.shrink_tsg_end();
    ctx_retired
}

fn tsg_release(g: &mut Ga10xGpu, i: usize) {
    let _ = tsg_release_until(g, i, None, &mut || 0);
}
#[inline(never)]
fn share_release(g: &mut Ga10xGpu, i: usize) {
    let s = g.objs.share[i];
    if let Some(t) = g.objs.tsg(s.client, s.tsg) {
        g.objs.tsg[t].subctx &= !(1u64 << (s.id & 63));
    }
    g.objs.share[i] = Share {
        client: 0,
        handle: 0,
        tsg: 0,
        vas: 0,
        id: 0,
    };
    g.objs.shrink_share_end();
}

pub(crate) fn put_memdesc(
    p: &mut [u8],
    off: usize,
    base: u64,
    size: u64,
    aperture: u32,
    cache: u32,
) -> Result<(), i32> {
    let e = |_| EINVAL;
    fw::wr64(p, off, base).map_err(e)?;
    fw::wr64(p, off + 8, size).map_err(e)?;
    fw::wr32(p, off + 16, aperture).map_err(e)?;
    fw::wr32(p, off + 20, cache).map_err(e)
}

/// `KEPLER_CHANNEL_GROUP_A`: `NV2080_CTRL_CMD_CE_GET_FAULT_METHOD_BUFFER_SIZE` (0x20802a08) on GSP-RM's internal
/// subdevice, the alloc with the user's parameters, then the two method buffers (system memory, zeroed) through
/// `NVA06C_CTRL_CMD_INTERNAL_PROMOTE_FAULT_METHOD_BUFFERS` (0xa06c010a: `methodBufferMemdesc[2]` of { base, size,
/// alignment, addressSpace 1 = system, cpuCacheAttrib 0 }, `bar2Addr[2]` = 0, `numValidEntries` = 2; 0x58 bytes).
#[inline(never)]
pub(crate) fn tsg_alloc(
    g: &mut Ga10xGpu,
    client: u32,
    parent: u32,
    object: u32,
    params: &mut [u8],
) -> Result<u32, i32> {
    if object == 0 {
        return Ok(ST_INVALID_ARGUMENT);
    }
    if g.objs.tsg(client, object).is_some() {
        return Ok(ST_INSERT_DUPLICATE_NAME);
    }
    let slot = g
        .objs
        .tsg
        .iter()
        .position(|t| t.handle == 0)
        .ok_or(ENOSPC)?;
    let size = match g.ce_mthd_buf_size_status()? {
        Ok(sz) => sz,
        Err(st) => {
            crate::gsp_route::trace(
                b"tsg: method buffer size query (object, status, size)\0",
                object,
                st,
                0,
                0,
            );
            return Ok(st);
        }
    };
    // NV_CHANNEL_GROUP_ALLOCATION_PARAMETERS: hObjectError (+0) and hObjectEccError (+4)
    // name kernel-side memory handles that are not mirrored into GSP-RM; clear them before
    // forwarding to GSP-RM so GSP-RM does not reject the TSG with OBJECT_NOT_FOUND (0x57).
    if params.len() >= 8 {
        let _ = fw::wr32(params, 0, 0);
        let _ = fw::wr32(params, 4, 0);
    }
    // Stock `kchangrpapiConstruct` (ogkm-620.73.04 `kernel_channel_group_api.c:124-125`) clears
    // `internalFlags` (+28 in the 32-byte R620 struct) on every client call so userspace cannot
    // forge `TSG_ID_VALID` or `GSP_OWNED`, letting GSP-RM assign a free `grpID` from its own pool.
    if params.len() >= TSG_ALLOC_PARAMS_620 {
        let _ = fw::wr32(params, TSG_INTERNAL_FLAGS_OFFSET, 0);
    }
    let st = g.rm_alloc(client, parent, object, 0xa06c, params)?;
    crate::gsp_route::trace(
        b"tsg: GSP-RM alloc (object, status, params bytes, engineType)\0",
        object,
        st,
        params.len() as u32,
        fw::rd32(params, 12).unwrap_or(0),
    );
    if st != 0 {
        return Ok(st);
    }
    let vas = if params.len() >= 12 {
        fw::rd32(params, 8).unwrap_or(0)
    } else {
        0
    };
    let engine = if params.len() >= 16 {
        fw::rd32(params, 12).unwrap_or(0)
    } else {
        0
    };
    let admin = unsafe { nv_rs_os_capable_admin() };
    {
        let t = &mut g.objs.tsg[slot];
        t.client = client;
        t.handle = object;
        t.implicit = false;
        t.privileged = admin;
        t.engine = engine;
        t.vas = vas;
        t.clear_ctx_and_mthd();
        t.mthd_size = size;
    }
    g.objs.note_tsg_used(slot);
    let mut p = [0u8; 0x58];
    let mut r = Ok(0u32);
    for i in 0..2 {
        match g.sys.alloc(u64::from(size)) {
            Ok(a) => g.objs.tsg[slot].mthd[i] = a,
            Err(_) => r = Ok(ST_NO_MEMORY),
        }
    }
    if r == Ok(0) {
        // methodBufferMemdesc: base +0, size +8, alignment +16 (u64), addressSpace +24 (1 = system), cpuCacheAttrib +28
        let e = |_| EINVAL;
        for i in 0..2 {
            let m = g.objs.tsg[slot].mthd[i];
            fw::wr64(&mut p, 32 * i, m).map_err(e)?;
            fw::wr64(&mut p, 32 * i + 8, u64::from(size)).map_err(e)?;
            fw::wr64(&mut p, 32 * i + 16, 1).map_err(e)?;
            fw::wr32(&mut p, 32 * i + 24, 1).map_err(e)?;
            fw::wr32(&mut p, 32 * i + 28, 0).map_err(e)?;
        }
        fw::wr32(&mut p, 0x50, 2).map_err(e)?;
        r = g.rm_control(client, object, 0xa06c_010a, &mut p);
    }
    crate::gsp_route::trace(
        b"tsg: promote method buffers (object, status, errno, size)\0",
        object,
        r.unwrap_or(0),
        r.err().unwrap_or(0) as u32,
        size,
    );
    match r {
        Ok(0) => Ok(0),
        other => {
            // undo: GSP-RM's group goes, and its kernel-side memory only once GSP-RM freed it
            let freed = g.rm_free(client, parent, object);
            if freed == Ok(0) {
                tsg_release(g, slot);
            }
            match other {
                Ok(st) => Ok(st),
                Err(e) => Err(e),
            }
        }
    }
}

/// `FERMI_CONTEXT_SHARE_A`: the kernel side picks the subcontext id (params: hVASpace, flags, subctxId): ASYNC
/// (flags 1) the highest free one, SYNC the lowest (`kctxshareInitCommon`); the id stays taken until the share is
/// freed.
#[inline(never)]
pub(crate) fn ctxshare_alloc(
    g: &mut Ga10xGpu,
    client: u32,
    parent: u32,
    object: u32,
    params: &mut [u8],
) -> Result<u32, i32> {
    if object == 0 {
        return Ok(ST_INVALID_ARGUMENT);
    }
    if g.objs
        .active_shares()
        .iter()
        .any(|s| s.handle == object && s.client == client)
    {
        return Ok(ST_INSERT_DUPLICATE_NAME);
    }
    let t = g.objs.tsg(client, parent).ok_or(EINVAL)?;
    let slot = g
        .objs
        .share
        .iter()
        .position(|s| s.handle == 0)
        .ok_or(ENOSPC)?;
    if params.len() < 12 {
        return Err(EINVAL);
    }
    let used = g.objs.tsg[t].subctx;
    let async_ = fw::rd32(params, 4).unwrap_or(0) & 1 != 0;
    let id = if async_ {
        (0..64).rev().find(|&i| used & (1 << i) == 0)
    } else {
        (0..64).find(|&i| used & (1 << i) == 0)
    };
    let Some(id) = id else {
        return Ok(ST_INSUFFICIENT_RESOURCES);
    };
    fw::wr32(params, 8, id).map_err(|_| EINVAL)?;
    let st = g.rm_alloc(client, parent, object, 0x9067, params)?;
    if st == 0 {
        let vas = fw::rd32(params, 0).unwrap_or(0);
        g.objs.tsg[t].subctx |= 1 << id;
        g.objs.share[slot] = Share {
            client,
            handle: object,
            tsg: parent,
            vas,
            id,
        };
        g.objs.note_share_used(slot);
    }
    Ok(st)
}

/// `AMPERE_CHANNEL_GPFIFO_A` (`NV_CHANNEL_ALLOC_PARAMS`: 0x170 bytes on 580, 0x178 on 615, offsets from
/// [`channel_layout`]): the user's part up to `hObjectEccError` as given; the ChID ours, pinned through flags `USERD_INDEX_PAGE_FIXED` (21) with page (20:12) = ChID / 8
/// and index (10:8) = ChID % 8; `PRIVILEGED_CHANNEL` (5) set only for a process with CAP_SYS_ADMIN, as NVIDIA's
/// kernel side does (the caller's bit is ignored); a 4 KiB instance block in video memory with RAMFC its first
/// 0x200 bytes; USERD and the error notifier at their physical addresses; the group's method buffer of the
/// channel's runqueue (flags 4:4); `internalFlags` PRIVILEGE (1:0) ADMIN or USER, ERROR_NOTIFIER_TYPE (3:2) MEMORY 3
/// or NONE 1, ECC_ERROR_NOTIFIER_TYPE (5:4) NONE 1; `ProcessID`. The ChID goes back to the caller (`cid`, +0x84).
/// `err_token` is the error notifier's allocation (written by [`work_submit_token`]).
#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn channel_alloc(
    g: &mut Ga10xGpu,
    client: u32,
    parent: u32,
    object: u32,
    class: u32,
    user: &mut [u8],
    userd_pa: u64,
    err_pa: u64,
    err_token: u64,
    err_off: u64,
    err_size: u64,
    err_vram: bool,
    err_mem: u32,
    err_ctxdma: u32,
    err_ctxdma_id: u64,
    dev_space_id: u64,
) -> Result<u32, i32> {
    if object == 0 {
        return Ok(ST_INVALID_ARGUMENT);
    }
    if g.objs.chan(client, object).is_some() {
        return Ok(ST_INSERT_DUPLICATE_NAME);
    }
    if err_pa != 0 && err_size < 32 {
        return Ok(0x1f); // NV_ERR_INVALID_ARGUMENT: notifier backing too small for slot 1 (32 B)
    }
    let tsg_idx = g.objs.tsg(client, parent);
    let admin = unsafe { nv_rs_os_capable_admin() };
    if let Some(t) = tsg_idx {
        if g.objs.tsg[t].privileged != admin {
            return Ok(ST_INSUFFICIENT_PERMISSIONS);
        }
    }
    let slot = g
        .objs
        .chan
        .iter()
        .position(|c| c.handle == 0)
        .ok_or(ENOSPC)?;
    let chid = g.objs.free_chid(CHID_MIN).ok_or(ENOSPC)? as u32;
    let l = channel_layout(g);
    let mut pb = crate::ga10x_mem::params(l.bytes)?;
    let p = &mut pb.get()[..l.bytes];
    fw::zero(p);
    let n = l.user_end.min(user.len());
    fw::copy(&mut p[..n], &user[..n]);
    let mut flags = fw::rd32(p, 0x14).unwrap_or(0);
    let rq = (flags >> 4) & 1;
    // Clear USERD_INDEX_PAGE_FIXED/VALUE (21:12), USERD_INDEX_FIXED/VALUE (11:8), PRIVILEGED (5).
    // PAGE_FIXED=1 with INDEX_FIXED=1 returns NV_ERR_INVALID_STATE in GSP-RM.
    flags &= !((0x3ff << 12) | (0xf << 8) | (1 << 5));
    flags |= (1 << 21) | (chid / 8) << 12 | (chid % 8) << 8;
    if admin {
        flags |= 1 << 5;
    }
    let mut chan_vas_key = fw::rd32(p, 0x1c).unwrap_or(0);
    if tsg_idx.is_none() && chan_vas_key == 0 {
        let (st, gsp_vas) = ensure_device_vas_kernel_side(g, client, parent, dev_space_id)?;
        if st != 0 {
            return Ok(st);
        }
        fw::wr32(p, 0x1c, gsp_vas).map_err(|_| EINVAL)?;
        chan_vas_key = parent;
    }
    let (mthd_pa, mthd_size, own_mthd, phys_tsg, chan_engine) = match tsg_idx {
        Some(t) => {
            let tsg = g.objs.tsg[t];
            (tsg.mthd[rq as usize], tsg.mthd_size, 0u64, 0u32, tsg.engine)
        }
        None => {
            // Standalone Device-parented channel (NVENC / NVDEC / NVJPG / OFA / non-TSG):
            // mirrors `kchannelConstruct_IMPL` + `_kchannelSendChannelAllocRpc`, which wraps
            // the channel in an implicit physical TSG (`hPhysChannelGroup`) with its own
            // fault method buffer in system memory.
            let sz = match g.ce_mthd_buf_size_status()? {
                Ok(sz) => sz,
                Err(st) => return Ok(st),
            };
            let m = g.sys.alloc(u64::from(sz))?;
            let eng = fw::rd32(p, l.engine_type).unwrap_or(0);
            let implicit_tsg = 0x5a00_0000u32 | (chid & 0xfff);
            (m, sz, m, implicit_tsg, eng)
        }
    };
    let inst = match g.mem.alloc(0x1000, 0x1000) {
        Some(a) => a,
        None => {
            if own_mthd != 0 {
                g.sys.free(own_mthd, u64::from(mthd_size));
            }
            return Err(ENOMEM);
        }
    };
    let e = |_| EINVAL;
    fw::wr32(p, 0x14, flags).map_err(e)?;
    fw::wr32(p, l.cid, 0).map_err(e)?;
    put_memdesc(p, l.instance_mem, inst, 0x1000, 2, 1)?;
    put_memdesc(p, l.userd_mem, userd_pa, 0x200, 2, 1)?;
    put_memdesc(p, l.ramfc_mem, inst, 0x200, 2, 1)?;
    put_memdesc(p, l.mthdbuf_mem, mthd_pa, u64::from(mthd_size), 1, 0)?;
    if phys_tsg != 0 {
        fw::wr32(p, l.h_phys_channel_group, phys_tsg).map_err(e)?;
    }
    if err_pa != 0 {
        let (ap, cache) = if err_vram { (2, 1) } else { (1, 0) };
        let desc_sz = if err_size != 0 { err_size } else { 0x1000 };
        put_memdesc(p, l.error_notifier_mem, err_pa, desc_sz, ap, cache)?;
    }
    let notifier = if err_pa != 0 { 3u32 } else { 1 };
    fw::wr32(
        p,
        l.internal_flags,
        u32::from(admin) | notifier << 2 | 1 << 4,
    )
    .map_err(e)?;
    // the name is kept with the pid, as stock prints the name its RM client stored when it was made
    // (`rmclientConstruct`, `client.c:118`), not one looked up by a pid the process may have given up since
    let mut process = ChannelProcess::NONE;
    process.pid = unsafe { nv_rs_os_tgid() };
    unsafe { nv_rs_current_comm(process.name.as_mut_ptr(), process.name.len()) };
    fw::wr32(p, l.process_id, process.pid).map_err(e)?;
    let st = match g.rm_alloc(client, parent, object, class, p) {
        Ok(st) => st,
        Err(err) => {
            g.mem.free(inst, 0x1000);
            if own_mthd != 0 {
                g.sys.free(own_mthd, u64::from(mthd_size));
            }
            return Err(err);
        }
    };
    if st != 0 {
        g.mem.free(inst, 0x1000);
        if own_mthd != 0 {
            g.sys.free(own_mthd, u64::from(mthd_size));
        }
        return Ok(st);
    }
    {
        let h_ctxshare = fw::rd32(user, 0x18).unwrap_or(0);
        let share_vas = if h_ctxshare != 0 {
            g.objs
                .active_shares()
                .iter()
                .find(|s| s.handle == h_ctxshare && s.client == client)
                .map_or(0, |s| s.vas)
        } else {
            0
        };
        let chan_vas = if share_vas != 0 {
            share_vas
        } else if chan_vas_key != 0 {
            chan_vas_key
        } else if let Some(t) = tsg_idx {
            g.objs.tsg[t].vas
        } else {
            0
        };
        g.objs.next_chan_seq += 1;
        let alloc_seq = g.objs.next_chan_seq;
        let c = &mut g.objs.chan[slot];
        c.client = client;
        c.handle = object;
        c.parent = parent;
        c.tsg = if tsg_idx.is_some() { parent } else { 0 };
        c.internal_tsg_slot = 0;
        c.engine = chan_engine;
        c.vas = chan_vas;
        c.chid = chid;
        c.inst = inst;
        c.own_mthd = own_mthd;
        c.own_mthd_size = if own_mthd != 0 { mthd_size } else { 0 };
        c.flcn_ctx_pa = 0;
        c.flcn_ctx_va = 0;
        c.flcn_ctx_size = 0;
        c.flcn_ctx_unmapped = 0;
        c.err = if err_pa != 0 && !err_vram {
            err_token
        } else {
            0
        };
        c.err_off = if err_pa != 0 && !err_vram { err_off } else { 0 };
        c.err_vram = err_pa != 0 && err_vram;
        c.err_pa = err_pa;
        c.err_size = if err_pa != 0 { err_size } else { 0 };
        c.notif_index = 1;
        c.userd_pa = userd_pa;
        let userd_mem = fw::rd32(user, l.h_userd_memory).unwrap_or(0);
        let bound_err_mem = if err_pa != 0 { err_mem } else { 0 };
        c.userd_mem = userd_mem;
        c.err_mem = bound_err_mem;
        c.err_ctxdma = if err_pa != 0 { err_ctxdma } else { 0 };
        c.err_ctxdma_id = if err_pa != 0 && err_ctxdma != 0 {
            err_ctxdma_id
        } else {
            0
        };
        c.alloc_seq = alloc_seq;
        c.privileged = admin;
        c.process = process;
        c.host_retired = false;
        g.objs.chan_mem_add(client, userd_mem);
        g.objs.chan_mem_add(client, bound_err_mem);
    }
    g.objs.note_chan_used(slot);
    g.objs.chid_set(chid as usize, true);
    // events GSP-RM sent before this allocation returned were of the ChID's earlier channel
    g.xid_channel_allocated(chid);
    if user.len() >= l.cid + 4 {
        fw::wr32(user, l.cid, chid).map_err(e)?;
    }
    Ok(0)
}

/// The `NV_CHANNEL_ALLOC_PARAMS` layout GSP-RM speaks (and the client sent): 615.71.09's with `ga10x_gsp_rm=615`.
pub(crate) fn channel_layout(g: &Ga10xGpu) -> nv_rs_core::gpu::gsp_gmc::rm_layout::ChannelAlloc {
    use nv_rs_core::gpu::gsp_gmc::rm_layout::{channel_alloc, CHANNEL_ALLOC_580};
    if g.gmc() {
        channel_alloc()
    } else {
        CHANNEL_ALLOC_580
    }
}

// ---- GR contexts ----

const GOLD_CLIENT: u32 = nv_rs_core::rmapi::server::INTERNAL_CLIENT_GOLDEN;
const GOLD_DEVICE: u32 = 0xcaf0_0000;
const GOLD_SUBDEV: u32 = 0xcaf0_0001;
const GOLD_GROUP: u32 = 0xcaf0_0002;
const GOLD_VAS: u32 = 0xbaba_0042;
const GOLD_CHAN: u32 = 0xbaba_0045;
const GOLD_GR: u32 = 0xbaba_0046;

/// A golden attempt's temporaries (0: none): main, patch, instance block and USERD in video memory, the method buffer
/// in system memory. `held`: the free of that attempt's golden client failed, so GSP-RM may still have the client, its
/// VA space (with our tables) and these buffers.
#[derive(Clone, Copy)]
pub(crate) struct GoldenTemps {
    held: bool,
    chid: u32,
    vid: [u64; 4],
    vid_size: [u64; 4],
    mthd: u64,
    mthd_size: u64,
}

/// The golden context. Before any client's GR context, NVIDIA's kernel side makes one GR channel of its own during
/// init: an internal client with device, subdevice and a kernel-managed VA space, a channel under the device (engine
/// GR0, no subcontexts, privileged, internalFlags 0x16, hPhysChannelGroup naming its internal group), PROMOTE_CTX of
/// the main, patch, global and FECS / priv-access buffers at VAs it mapped itself, and a 3D object (AMPERE_B 0xc797,
/// no parameters); GSP-RM captures the golden context image there. Then all of it is freed: in GSP-RM, and here the
/// VA space's tables and the temporary buffers. Without it the first client context GSP-RM builds faults
/// (INJECTED_BUNDLE_ERROR through subcontext 0's empty PDB).
#[inline(never)]
fn golden(g: &mut Ga10xGpu) -> Result<(), i32> {
    // an earlier attempt whose client free failed: that free again first. Until GSP-RM confirms it, nothing of that
    // attempt is freed and no new attempt starts (it would ask GSP-RM for the same handles). When that attempt made
    // the golden context, only this cleanup is left, and each GR allocation tries it again
    if g.golden_held.held {
        if !matches!(
            g.rm_free(GOLD_CLIENT, 0, GOLD_CLIENT),
            Ok(0 | ST_OBJECT_NOT_FOUND)
        ) {
            return if g.golden_done {
                Ok(())
            } else {
                Err(ga10x_gsp::EBUSY)
            };
        }
        ga10x_gsp::note(
            g.pci,
            b"golden: earlier client freed, its memory released\0",
            0,
            0,
            0,
            0,
        );
        let t = g.golden_held;
        g.golden_held.held = false;
        golden_release(g, t);
    }
    if g.golden_done {
        return Ok(());
    }
    let ctx = g.ctx_sizes();
    let main = g.mem.alloc(ctx[0], 0x1000);
    let patch = g.mem.alloc(ctx[2], 0x1000);
    let inst = g.mem.alloc(0x1000, 0x1000);
    let userd = g.mem.alloc(0x1000, 0x1000);
    let chid = g.objs.free_chid(1).filter(|&c| c < CHID_MIN);
    let (st, size) = match g.ce_mthd_buf_size_status() {
        Ok(Ok(sz)) => (Ok(0), u64::from(sz)),
        Ok(Err(rm_st)) => (Ok(rm_st), 0),
        Err(e) => (Err(e), 0),
    };
    let mthd = if size != 0 {
        g.sys.alloc(size).ok()
    } else {
        None
    };
    // whether GSP-RM may hold the golden client (and so the buffers below it)
    let mut client = false;
    let mut reserved_chid = 0u32;
    let r = match (main, patch, inst, userd, chid, st, mthd) {
        (Some(main), Some(patch), Some(inst), Some(userd), Some(chid), Ok(0), Some(mthd)) => {
            // Reserve the kernel ChID in `g.objs.chids` while `GOLD_CLIENT` may be live so
            // `ga10x_kchan::take_ids` (`kernel_chid` in `1..8`) skips it if `GOLD_CLIENT` free
            // fails and `golden_held` keeps the channel alive in GSP-RM.
            g.objs.chid_set(chid, true);
            reserved_chid = chid as u32;
            golden_run(
                g,
                main,
                patch,
                ctx,
                inst,
                userd,
                reserved_chid,
                mthd,
                size,
                &mut client,
            )
        }
        _ => {
            ga10x_gsp::error(
                g.pci,
                b"golden: setup (chid, method buffer size)\0",
                chid.unwrap_or(usize::MAX) as u64,
                size,
                0,
                0,
            );
            Err(ENOMEM)
        }
    };
    let t = GoldenTemps {
        held: false,
        chid: reserved_chid,
        vid: [
            main.unwrap_or(0),
            patch.unwrap_or(0),
            inst.unwrap_or(0),
            userd.unwrap_or(0),
        ],
        vid_size: [ctx[0], ctx[2], 0x1000, 0x1000],
        mthd: mthd.unwrap_or(0),
        mthd_size: size,
    };
    // all of it was GSP-RM's to keep only until the free of its client; without a client GSP-RM never had any of it.
    // A failed free keeps it all, and the next attempt frees that client first
    if !client {
        golden_release(g, t);
    } else {
        let freed = g.rm_free(GOLD_CLIENT, 0, GOLD_CLIENT);
        if matches!(freed, Ok(0 | ST_OBJECT_NOT_FOUND)) {
            golden_release(g, t);
        } else {
            ga10x_gsp::error(
                g.pci,
                b"golden: client free (status, error), its memory kept\0",
                u64::from(freed.unwrap_or(u32::MAX)),
                freed.err().unwrap_or(0) as u64,
                0,
                0,
            );
            g.golden_held = GoldenTemps { held: true, ..t };
        }
    }
    r
}

/// Frees a golden attempt's temporaries: the VA space's tables, reserved ChID, and buffers. Only once GSP-RM has no golden client.
#[inline(never)]
fn golden_release(g: &mut Ga10xGpu, t: GoldenTemps) {
    release_kernel_vas(g, GOLD_CLIENT, GOLD_VAS);
    if t.chid != 0 {
        g.objs.chid_set(t.chid as usize, false);
    }
    for (pa, sz) in t.vid.into_iter().zip(t.vid_size) {
        if pa != 0 && sz != 0 {
            g.mem.free(pa, sz);
        }
    }
    if t.mthd != 0 {
        g.sys.free(t.mthd, t.mthd_size);
    }
}

#[allow(clippy::too_many_arguments)]
#[inline(never)]
fn golden_run(
    g: &mut Ga10xGpu,
    main: u64,
    patch: u64,
    ctx: [u64; 3],
    inst: u64,
    userd: u64,
    chid: u32,
    mthd: u64,
    mthd_size: u64,
    client: &mut bool,
) -> Result<(), i32> {
    let (chan_class, gr_class) = g.golden_classes();
    // VAs as NVIDIA's kernel side used: main, patch, bundle CB, pagepool, attribute CB, RTV, FECS event, priv access
    // map (not mapped), unrestricted priv access map
    const GID: [u16; 9] = [0, 2, 3, 4, 5, 6, 9, 10, 11];
    const GVA: [u64; 9] = [
        0x1_2002_0000,
        0x1_201b_6000,
        0x1_201b_b000,
        0x1_2024_0000,
        0x1_2100_0000,
        0x1_2026_0000,
        0x1_2001_0000,
        0,
        0x1_201c_0000,
    ];
    let mut gva = GVA;
    if ctx[0] > GVA[1] - GVA[0] {
        gva[0] = 0x1_2400_0000;
    }
    if ctx[2] > GVA[2] - GVA[1] {
        gva[1] = 0x1_2500_0000;
    }
    // those addresses fit a GA102's sizes: by the GPU's own sizes here, each aligned to its size (the attribute CB
    // must be, `kgraphicsMapCtxBuffer`)
    if g.mem.v3 {
        let mut va = GVA[6];
        for i in 0..9 {
            let size = match GID[i] {
                0 => ctx[0],
                2 => ctx[2],
                id => g.gr_global_size[id as usize],
            };
            if gva[i] != 0 && size != 0 {
                let size = size.next_power_of_two();
                gva[i] = fw::align_up(va, size);
                va = gva[i] + size;
            }
        }
    }
    let mut pb = crate::ga10x_mem::params(0x230)?;
    let fail = |g: &Ga10xGpu, what: &'static [u8], st: u32| {
        ga10x_gsp::error(g.pci, what, u64::from(st), 0, 0, 0);
        Err(ga10x_gsp::EIO)
    };
    // client (NV0000_ALLOC_PARAMETERS: hClient, processID), device, subdevice, VA space
    {
        let p = &mut pb.get()[..120];
        fw::wr32(p, 0, GOLD_CLIENT).map_err(|_| EINVAL)?;
        fw::wr32(p, 4, u32::MAX).map_err(|_| EINVAL)?;
        // from here GSP-RM may have the client (a transport error leaves that open); a refusal says it has not
        *client = true;
        let st = g.rm_alloc(GOLD_CLIENT, 0, GOLD_CLIENT, 0, p)?;
        if st != 0 {
            *client = false;
            return fail(g, b"golden: client (status)\0", st);
        }
    }
    for (parent, object, class, len) in [
        (GOLD_CLIENT, GOLD_DEVICE, 0x80u32, 0x38usize),
        (GOLD_DEVICE, GOLD_SUBDEV, 0x2080, 4),
        (GOLD_DEVICE, GOLD_VAS, 0x90f1, 0x38),
    ] {
        let p = &mut pb.get()[..len];
        fw::zero(p);
        let st = g.rm_alloc(GOLD_CLIENT, parent, object, class, p)?;
        if st != 0 {
            return fail(g, b"golden: device / subdevice / VA space (status)\0", st);
        }
    }
    let (st, root) = vas_kernel_side(g, GOLD_CLIENT, GOLD_DEVICE, GOLD_VAS, 0)?;
    if st != 0 {
        return fail(g, b"golden: VA space directories (status)\0", st);
    }
    // the buffers at their VAs, 4 KiB pages in the space's tables
    for i in 0..9 {
        if gva[i] == 0 {
            continue;
        }
        let (pa, sz, sys) = match GID[i] {
            0 => (main, ctx[0], false),
            2 => (patch, ctx[2], false),
            id => (
                g.gr_global_pa[id as usize],
                g.gr_global_size[id as usize],
                id == 9,
            ),
        };
        let mut off = 0u64;
        while off < sz && pa != 0 {
            g.mem.map4k(root, gva[i] + off, pa + off, sys)?;
            off += 0x1000;
        }
    }
    g.mem.tlb_invalidate(0)?;
    // the channel (as NVIDIA's: GPFIFO none, 0x20 entries, flags PAGE_FIXED + ChID, PRIVILEGED; engine GR0)
    {
        let l = channel_layout(g);
        let p = &mut pb.get()[..l.bytes];
        fw::zero(p);
        let e = |_| EINVAL;
        fw::wr32(p, 0x10, 0x20).map_err(e)?;
        fw::wr32(
            p,
            0x14,
            (1 << 21) | (chid / 8) << 12 | (chid % 8) << 8 | (1 << 5),
        )
        .map_err(e)?;
        fw::wr32(p, 0x1c, GOLD_VAS).map_err(e)?;
        fw::wr32(p, l.engine_type, 1).map_err(e)?;
        put_memdesc(p, l.instance_mem, inst, 0x1000, 2, 1)?;
        put_memdesc(p, l.userd_mem, userd, 0x200, 2, 1)?;
        put_memdesc(p, l.ramfc_mem, inst, 0x200, 2, 1)?;
        put_memdesc(p, l.mthdbuf_mem, mthd, mthd_size, 1, 0)?;
        fw::wr32(p, l.h_phys_channel_group, GOLD_GROUP).map_err(e)?;
        fw::wr32(p, l.internal_flags, 0x16).map_err(e)?; // PRIVILEGE KERNEL, notifiers NONE
        fw::wr32(p, l.process_id, unsafe { nv_rs_os_tgid() }).map_err(e)?;
        let st = g.rm_alloc(GOLD_CLIENT, GOLD_DEVICE, GOLD_CHAN, chan_class, p)?;
        ga10x_gsp::note(
            g.pci,
            b"golden: channel (chid, instance, root, status)\0",
            u64::from(chid),
            inst,
            root,
            u64::from(st),
        );
        if st != 0 {
            return fail(g, b"golden: channel (status)\0", st);
        }
    }
    // PROMOTE_CTX on the subdevice: hChanClient, hObject = the channel; entries with VAs
    {
        let p = &mut pb.get()[..0x230];
        fw::zero(p);
        let e = |_| EINVAL;
        fw::wr32(p, 0x00, 1).map_err(e)?;
        fw::wr32(p, 0x0c, GOLD_CLIENT).map_err(e)?;
        fw::wr32(p, 0x10, GOLD_CHAN).map_err(e)?;
        let mut n = 0usize;
        for i in 0..9 {
            let id = GID[i];
            let (pa, sz) = match id {
                0 => (main, ctx[0]),
                2 => (patch, ctx[2]),
                id => (g.gr_global_pa[id as usize], g.gr_global_size[id as usize]),
            };
            if pa == 0 {
                continue;
            }
            let o = 0x30 + 0x20 * n;
            if matches!(id, 0 | 2 | 9 | 10 | 11) {
                fw::wr64(p, o, pa).map_err(e)?;
                fw::wr64(p, o + 0x10, sz).map_err(e)?;
                fw::wr32(p, o + 0x18, if id == 9 { 5 } else { 4 }).map_err(e)?;
                fw::wr8(p, o + 0x1e, 1).map_err(e)?;
            }
            fw::wr64(p, o + 0x08, gva[i]).map_err(e)?;
            fw::wr16(p, o + 0x1c, id).map_err(e)?;
            fw::wr8(p, o + 0x1f, u8::from(gva[i] == 0)).map_err(e)?;
            n += 1;
        }
        fw::wr32(p, 0x28, n as u32).map_err(e)?;
        let st = g.rm_control(GOLD_CLIENT, GOLD_SUBDEV, 0x2080_012b, p)?;
        ga10x_gsp::note(
            g.pci,
            b"golden: promote (buffers, status)\0",
            n as u64,
            u64::from(st),
            0,
            0,
        );
        if st != 0 {
            return fail(g, b"golden: promote (status)\0", st);
        }
    }
    // the 3D object: GSP-RM captures the golden context
    let st = g.rm_alloc(GOLD_CLIENT, GOLD_CHAN, GOLD_GR, gr_class, &mut [])?;
    ga10x_gsp::note(
        g.pci,
        b"golden: 3D class (class, status)\0",
        u64::from(gr_class),
        u64::from(st),
        0,
        0,
    );
    if st != 0 {
        return fail(g, b"golden: 3D class (status)\0", st);
    }
    g.golden_done = true;
    g.gr_global_init = true;
    Ok(())
}

/// Maps `[0..size)` of physical memory at `pa` into `root` at `va` in 4 KiB pages with explicit
/// MMU v2 `PRIVILEGE` / `READ_ONLY` protection bits.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn map_ctx_buf(
    g: &mut Ga10xGpu,
    root: u64,
    va: u64,
    pa: u64,
    sz: u64,
    sys: bool,
    priv_only: bool,
    read_only: bool,
) -> Result<(), i32> {
    let mut off = 0u64;
    while off < sz && pa != 0 {
        g.mem
            .map4k_flags(root, va + off, pa + off, sys, 0, priv_only, read_only)?;
        off += 0x1000;
    }
    Ok(())
}

/// A GR object (compute / 3D / 2D / I2M) under a channel: promotes the group's GR context buffers
/// (`NV2080_CTRL_CMD_GPU_PROMOTE_CTX` 0x2080012b on the client's subdevice) before the group's first
/// GR object. For externally owned UVM VA spaces (CUDA), buffers are promoted `bNonmapped = 1`. For
/// kernel-managed RM VA spaces (Vulkan/OpenGL), per-TSG and global GR buffers (`MAIN`, `PM`, `PATCH`,
/// `BUNDLE_CB`, `PAGEPOOL`, `ATTRIBUTE_CB`, `RTV_CB_GLOBAL`, `FECS_EVENT`, `UNRESTRICTED_PRIV_ACCESS_MAP`)
/// are mapped into the channel's GPU VA space and promoted with their GPU VAs (matching 580.126.09
/// `kgrobjGetPromoteIds_FWCLIENT` + `kgrctxPreparePromoteCtxBuffer`).
#[inline(never)]
pub(crate) fn gr_object_alloc(
    g: &mut Ga10xGpu,
    client: u32,
    subdevice: u32,
    parent: u32,
    object: u32,
    class: u32,
    params: &mut [u8],
) -> Result<u32, i32> {
    let c = g.objs.chan(client, parent).ok_or(EINVAL)?;
    let tsg_handle = g.objs.chan[c].tsg;
    let ch_vas = g.objs.chan[c].vas;
    let t = if tsg_handle == 0 {
        let implicit_tsg = 0x5a00_0000u32 | (g.objs.chan[c].chid & 0xfff);
        let ts = g
            .objs
            .tsg
            .iter()
            .position(|x| x.handle == 0)
            .ok_or(ENOSPC)?;
        let lt = &mut g.objs.tsg[ts];
        lt.client = client;
        lt.handle = implicit_tsg;
        lt.implicit = true;
        lt.privileged = g.objs.chan[c].privileged;
        lt.engine = g.objs.chan[c].engine;
        lt.vas = ch_vas;
        lt.clear_ctx_and_mthd();
        g.objs.note_tsg_used(ts);
        g.objs.chan[c].tsg = implicit_tsg;
        g.objs.chan[c].internal_tsg_slot = (ts + 1) as u16;
        ts
    } else if g.objs.chan[c].internal_tsg_slot != 0 {
        let ts = (g.objs.chan[c].internal_tsg_slot - 1) as usize;
        if ts < MAX_TSG && g.objs.tsg[ts].handle != 0 && g.objs.tsg[ts].client == client {
            ts
        } else {
            return Err(EINVAL);
        }
    } else {
        g.objs.tsg(client, tsg_handle).ok_or(EINVAL)?
    };
    // Ok also when the golden context is in place and only the cleanup of its attempt is pending
    if !g.golden_done || g.golden_held.held {
        if let Err(e) = golden(g) {
            ga10x_gsp::error(g.pci, b"golden context (error)\0", e as u64, 0, 0, 0);
            return Ok(if e == ENOMEM {
                ST_NO_MEMORY
            } else {
                ST_INVALID_STATE
            });
        }
    }
    if !g.objs.tsg[t].ctx_promoted {
        let mapped_vas_root = vas_root(g, client, ch_vas);
        if mapped_vas_root.is_some() {
            reserve_unretired_ctx(g, 3)?;
        }
        let ctx = g.ctx_sizes();
        let mut pa = [0u64; 3];
        for k in 0..3 {
            let Some(a) = g.mem.alloc(ctx[k], 0x1000) else {
                for (a, sz) in pa.into_iter().zip(ctx) {
                    if a != 0 {
                        g.mem.free(a, sz);
                    }
                }
                return Ok(ST_NO_MEMORY);
            };
            pa[k] = a;
        }
        let mut pb = match crate::ga10x_mem::params(0x230) {
            Ok(pb) => pb,
            Err(err) => {
                for k in 0..3 {
                    g.mem.free(pa[k], ctx[k]);
                }
                return Err(err);
            }
        };
        let p = &mut pb.get()[..0x230];
        let e = |_| EINVAL;
        fw::wr32(p, 0x00, 1).map_err(e)?; // engineType GR0
        fw::wr32(p, 0x0c, client).map_err(e)?; // hChanClient
        fw::wr32(p, 0x10, parent).map_err(e)?; // hObject: the channel
        let mut n = 0usize;
        let mut mapped_root = 0u64;
        let mut mapped_va = [0u64; 3];
        let mut mapped_len = [0u64; 3];
        if let Some(root) = mapped_vas_root {
            // Kernel-managed RM VA space (Vulkan/OpenGL): map & promote all 3D/2D/compute GR buffers
            // in the reserved top-of-47-bit region (`KERNEL_CTX_VA_START..=KERNEL_CTX_VA_END`).
            // Global buffers (3..=6, 9, 10/11) share fixed VAs at `KERNEL_CTX_VA_START`; per-TSG buffers
            // (0, 1, 2) get unique TSG-slot-indexed VAs so multiple TSGs sharing one VA space never collide.
            const IDS: [u16; 10] = [0, 1, 2, 3, 4, 5, 6, 9, 10, 11];
            const STRIDE: u64 = 0x0200_0000;
            // the attribute CB of a GB205 is 50 MiB, and must be aligned to its size
            const GLOBAL_STRIDE: u64 = 0x1000_0000;
            const TSG_STRIDE: u64 = 0x0600_0000;
            // every channel group's buffers stay below the Falcon context VAs
            const _: () =
                assert!(KERNEL_CTX_TSG_VA_BASE + MAX_TSG as u64 * TSG_STRIDE <= FLCN_CTX_VA_BASE);
            mapped_root = root;
            let privileged = g.objs.chan[c].privileged;
            for (slot_idx, &id) in IDS.iter().enumerate() {
                let (buf_pa, buf_sz, sys, init_buf) = match id {
                    0 => (pa[0], ctx[0], false, true),
                    1 => (pa[1], ctx[1], false, true),
                    2 => (pa[2], ctx[2], false, true),
                    9 => (
                        g.gr_global_pa[9],
                        g.gr_global_size[9],
                        true,
                        !g.gr_global_init,
                    ),
                    10 | 11 => (
                        g.gr_global_pa[id as usize],
                        g.gr_global_size[id as usize],
                        false,
                        !g.gr_global_init,
                    ),
                    _ => (
                        g.gr_global_pa[id as usize],
                        g.gr_global_size[id as usize],
                        false,
                        false,
                    ),
                };
                if buf_pa == 0 || buf_sz == 0 {
                    continue;
                }
                // Privileged channels map UNRESTRICTED_PRIV_ACCESS_MAP (11) and leave
                // PRIV_ACCESS_MAP (10) unmapped; non-privileged channels map PRIV_ACCESS_MAP
                // (10) and leave UNRESTRICTED_PRIV_ACCESS_MAP (11) unmapped (exact 580.178.04
                // `kgrctxMapGlobalCtxBuffer` / `kgrctxPromoteCtx`).
                let mapped = if privileged { id != 10 } else { id != 11 };
                if !mapped && !init_buf {
                    continue;
                }
                let va = if !mapped {
                    0
                } else if id < 3 {
                    KERNEL_CTX_TSG_VA_BASE + (t as u64) * TSG_STRIDE + u64::from(id) * STRIDE
                } else {
                    KERNEL_CTX_VA_START + (slot_idx as u64) * GLOBAL_STRIDE
                };
                if mapped {
                    // Kernel/shared GR context buffers must never be writable (or accessible) by
                    // unprivileged GPU shaders (580.126.09 `kgrctxMapGlobalCtxBuffer`): mark all
                    // GR context buffers privileged (`NV_MMU_VER2_PTE_PRIVILEGE_TRUE`), and mark
                    // `PRIV_ACCESS_MAP` (10) / `UNRESTRICTED_PRIV_ACCESS_MAP` (11) / FECS (9) read-only.
                    let read_only = matches!(id, 7 | 9 | 10 | 11);
                    if let Err(err) = map_ctx_buf(g, root, va, buf_pa, buf_sz, sys, true, read_only)
                    {
                        if id < 3 {
                            mapped_va[id as usize] = va;
                            mapped_len[id as usize] = buf_sz;
                        }
                        let _ = release_or_quarantine_ctx_bufs(
                            g,
                            client,
                            mapped_root,
                            &mapped_va,
                            &mapped_len,
                            &pa,
                            &ctx,
                            true,
                        );
                        return Err(err);
                    }
                    if id < 3 {
                        mapped_va[id as usize] = va;
                        mapped_len[id as usize] = buf_sz;
                    }
                }
                let o = 0x30 + 0x20 * n;
                if init_buf {
                    fw::wr64(p, o, buf_pa).map_err(e)?;
                    fw::wr64(p, o + 0x10, buf_sz).map_err(e)?;
                    fw::wr32(p, o + 0x18, if id == 9 { 5 } else { 4 }).map_err(e)?;
                    fw::wr8(p, o + 0x1e, 1).map_err(e)?; // bInitialize
                }
                fw::wr64(p, o + 0x08, va).map_err(e)?; // gpuVirtAddr
                fw::wr16(p, o + 0x1c, id).map_err(e)?; // bufferId
                fw::wr8(p, o + 0x1f, u8::from(!mapped)).map_err(e)?; // bNonmapped
                n += 1;
            }
            g.fb_flush()?;
            g.mem.tlb_invalidate(root)?;
        } else {
            // Externally owned UVM VA space (CUDA): initialize per-TSG buffers as bNonmapped.
            for k in 0..3 {
                let o = 0x30 + 0x20 * k;
                fw::wr64(p, o, pa[k]).map_err(e)?;
                fw::wr64(p, o + 0x10, ctx[k]).map_err(e)?;
                fw::wr32(p, o + 0x18, 4).map_err(e)?; // physAttr
                fw::wr16(p, o + 0x1c, k as u16).map_err(e)?; // MAIN, PM, PATCH
                fw::wr8(p, o + 0x1e, 1).map_err(e)?; // bInitialize
                fw::wr8(p, o + 0x1f, 1).map_err(e)?; // bNonmapped
            }
            n = 3;
            if !g.gr_global_init {
                for id in [9u16, 10, 11] {
                    let g_pa = g.gr_global_pa[id as usize];
                    if g_pa == 0 {
                        continue;
                    }
                    let o = 0x30 + 0x20 * n;
                    fw::wr64(p, o, g_pa).map_err(e)?;
                    fw::wr64(p, o + 0x10, g.gr_global_size[id as usize]).map_err(e)?;
                    fw::wr32(p, o + 0x18, if id == 9 { 5 } else { 4 }).map_err(e)?;
                    fw::wr16(p, o + 0x1c, id).map_err(e)?;
                    fw::wr8(p, o + 0x1e, 1).map_err(e)?;
                    fw::wr8(p, o + 0x1f, 1).map_err(e)?;
                    n += 1;
                }
            }
        }
        fw::wr32(p, 0x28, n as u32).map_err(e)?;
        let st = g.rm_control(client, subdevice, 0x2080_012b, p);
        if st != Ok(0) {
            ga10x_gsp::error(
                g.pci,
                b"gr_object_alloc: promote failed (class, n, vas, status)\0",
                u64::from(class),
                n as u64,
                u64::from(ch_vas),
                u64::from(st.unwrap_or(u32::MAX)),
            );
            let _ = release_or_quarantine_ctx_bufs(
                g,
                client,
                mapped_root,
                &mapped_va,
                &mapped_len,
                &pa,
                &ctx,
                true,
            );
            return st;
        }
        g.gr_global_init = true;
        g.objs.tsg[t].ctx_promoted = true;
        g.objs.tsg[t].ctx = pa;
        g.objs.tsg[t].ctx_size = ctx;
        g.objs.tsg[t].ctx_map_root = mapped_root;
        g.objs.tsg[t].ctx_map_va = mapped_va;
        g.objs.tsg[t].ctx_map_len = mapped_len;
        g.objs.tsg[t].ctx_unmapped = [0; 3];
    }
    g.rm_alloc(client, parent, object, class, params)
}

fn media_eng_desc(nv2080_engine: u32) -> Option<u32> {
    fw::media_eng_desc(nv2080_engine)
}

/// Queries (and caches) `NV2080_CTRL_CMD_GPU_GET_CONSTRUCTED_FALCON_INFO` (`0x208001b0`) from
/// GSP-RM to obtain the exact `ctxBufferSize` for a Falcon engine descriptor (`gpu.c:5350`).
#[inline(never)]
fn falcon_ctx_buffer_size(g: &mut Ga10xGpu, eng_desc: u32) -> Result<u32, i32> {
    if !g.objs.flcn_loaded {
        let mut pb = crate::ga10x_mem::params(0x504)?;
        let p = &mut pb.get()[..0x504];
        let (ic, is) = (g.mem.info.client, g.mem.info.subdevice);
        let st = g.rm_control(ic, is, 0x2080_01b0, p)?;
        if st == 0 {
            let count = (fw::rd32(p, 0).unwrap_or(0) as usize).min(32);
            for i in 0..count {
                let off = 4 + i * 20;
                g.objs.flcn_desc[i] = fw::rd32(p, off).unwrap_or(0);
                g.objs.flcn_ctx_size[i] = fw::rd32(p, off + 8).unwrap_or(0);
            }
            g.objs.flcn_count = count;
            g.objs.flcn_loaded = true;
        } else {
            return Ok(0);
        }
    }
    for i in 0..g.objs.flcn_count {
        if g.objs.flcn_desc[i] == eng_desc {
            return Ok(g.objs.flcn_ctx_size[i]);
        }
    }
    Ok(0)
}

/// Per-ChID stride (1 MiB) in the kernel-reserved Falcon context VA window.
const FLCN_CTX_VA_BASE: u64 = 0x0000_00f8_0000_0000;
const FLCN_CTX_VA_STRIDE: u64 = 0x0010_0000;

/// Video/media Falcon object (`NVC*B7_VIDEO_ENCODER`, `NVC*B0_VIDEO_DECODER`, `NVC*D1_VIDEO_NVJPG`,
/// `NVC*FA_VIDEO_OFA`) under a channel: mirrors `msencctxConstructHal_KERNEL` /
/// `nvdecctxConstructHal_KERNEL` -> `kflcnAllocContext_IMPL` (`kernel_falcon.c:279`):
/// allocates a zeroed Falcon context buffer of `ctxBufferSize`, maps it into the channel's
/// kernel-managed VA space (or promotes physical address when externally owned), calls
/// `NV2080_CTRL_CMD_GPU_PROMOTE_CTX` (`0x2080012b`), and forwards `GSP_RM_ALLOC`.
#[inline(never)]
pub(crate) fn media_object_alloc(
    g: &mut Ga10xGpu,
    client: u32,
    subdevice: u32,
    parent: u32,
    object: u32,
    class: u32,
    params: &mut [u8],
) -> Result<u32, i32> {
    let c = g.objs.chan(client, parent).ok_or(EINVAL)?;
    let (chid, eng_type, chan_vas, has_ctx) = {
        let ch = &g.objs.chan[c];
        (ch.chid, ch.engine, ch.vas, ch.flcn_ctx_pa != 0)
    };
    let eng_desc = media_eng_desc(eng_type);
    let ctx_size = match eng_desc {
        Some(d) => falcon_ctx_buffer_size(g, d)?,
        None => 0,
    };
    if ctx_size != 0 && !has_ctx {
        let sz = fw::align_up(u64::from(ctx_size), 0x1000);
        if sz > FLCN_CTX_VA_STRIDE {
            return Ok(ST_OUT_OF_RANGE);
        }
        let Some(pa) = g.mem.alloc(sz, 0x1000) else {
            return Ok(ST_NO_MEMORY);
        };
        let vas_root = vas_root(g, client, chan_vas).unwrap_or(0);
        if vas_root != 0 {
            if let Err(e) = reserve_unretired_ctx(g, 1) {
                g.mem.free(pa, sz);
                return Err(e);
            }
        }
        let mut va = 0u64;
        let mut pb = match crate::ga10x_mem::params(0x230) {
            Ok(b) => b,
            Err(e) => {
                g.mem.free(pa, sz);
                return Err(e);
            }
        };
        let p = &mut pb.get()[..0x230];
        let e = |_| EINVAL;
        fw::wr32(p, 0x00, eng_type).map_err(e)?;
        fw::wr32(p, 0x04, client).map_err(e)?;
        fw::wr32(p, 0x08, chid).map_err(e)?;
        fw::wr32(p, 0x0c, client).map_err(e)?;
        fw::wr32(p, 0x10, parent).map_err(e)?;
        fw::wr64(p, 0x20, u64::from(ctx_size)).map_err(e)?;
        if vas_root != 0 {
            va = FLCN_CTX_VA_BASE + (u64::from(chid) * FLCN_CTX_VA_STRIDE);
            let mut off = 0u64;
            while off < sz {
                if let Err(err) = g.mem.map4k(vas_root, va + off, pa + off, false) {
                    if off != 0 {
                        unmap_ctx_range(g, vas_root, va, off);
                        if flush_and_invalidate_tlb_bounded(g, vas_root, 200_000) {
                            g.mem.free(pa, sz);
                        } else {
                            record_unretired_ctx(g, client, vas_root, pa, sz);
                        }
                    } else {
                        g.mem.free(pa, sz);
                    }
                    return Err(err);
                }
                off += 0x1000;
            }
            let _ = g.mem.tlb_invalidate(vas_root);
            fw::wr64(p, 0x18, va).map_err(e)?;
            fw::wr32(p, 0x28, 0).map_err(e)?;
        } else {
            fw::wr32(p, 0x28, 1).map_err(e)?;
            fw::wr64(p, 0x30, pa).map_err(e)?;
            fw::wr64(p, 0x40, sz).map_err(e)?;
            fw::wr32(p, 0x48, 4).map_err(e)?;
            fw::wr16(p, 0x4c, 0).map_err(e)?;
            fw::wr8(p, 0x4e, 1).map_err(e)?;
            fw::wr8(p, 0x4f, 1).map_err(e)?;
        }
        let st = g.rm_control(client, subdevice, 0x2080_012b, p);
        if st != Ok(0) {
            if vas_root != 0 {
                unmap_ctx_range(g, vas_root, va, sz);
                if flush_and_invalidate_tlb_bounded(g, vas_root, 200_000) {
                    g.mem.free(pa, sz);
                } else {
                    record_unretired_ctx(g, client, vas_root, pa, sz);
                }
            } else {
                g.mem.free(pa, sz);
            }
            return st;
        }
        // Retained on the channel until `chan_release` (even if `rm_alloc` below fails)
        // because GSP-RM now holds the promoted context reference for the channel's lifetime.
        let ch = &mut g.objs.chan[c];
        ch.flcn_ctx_pa = pa;
        ch.flcn_ctx_va = va;
        ch.flcn_ctx_size = sz;
        ch.flcn_ctx_unmapped = 0;
    }
    g.rm_alloc(client, parent, object, class, params)
}

// ---- channel queries and controls the kernel side answers ----
/// A channel of `client` whose USERD or error notifier is the client's memory object `memory`: `(channel, group)`.
pub(crate) fn channel_using_memory(g: &Ga10xGpu, client: u32, memory: u32) -> Option<(u32, u32)> {
    g.objs.find_channel_using_memory(client, memory)
}

/// `NVC36F_CTRL_CMD_GPFIFO_SET_WORK_SUBMIT_TOKEN_NOTIF_INDEX` (0xc36f010a):
/// Kernel-side only on GSP-RM (mirrors `kchannelCtrlCmdGpfifoSetWorkSubmitTokenNotifIndex_IMPL` +
/// `kchannelUpdateWorkSubmitTokenNotifIndex_IMPL` in 580.126.09 `kernel_channel.c`).
#[inline(never)]
pub(crate) fn set_work_submit_token_notif_index(
    g: &mut Ga10xGpu,
    client: u32,
    object: u32,
    index: u32,
) -> u32 {
    let Some(c) = g.objs.live_chan(client, object) else {
        return ST_OBJECT_NOT_FOUND;
    };
    // Clobbering slot 0 (NV_CHANNELGPFIFO_NOTIFICATION_TYPE_ERROR) is illegal.
    if index == 0 {
        return ST_INVALID_ARGUMENT;
    }
    let Some(needed) = u64::from(index)
        .checked_add(1)
        .and_then(|n| n.checked_mul(16))
    else {
        return ST_OUT_OF_RANGE;
    };
    let ch = g.objs.chan[c];
    if ch.err_mem == 0 || ch.err_size == 0 {
        return ST_OBJECT_NOT_FOUND;
    }
    if ch.err_size < needed {
        return ST_OUT_OF_RANGE;
    }
    g.objs.chan[c].notif_index = index;
    0
}

#[inline(never)]
pub(crate) fn channel_chid(g: &mut Ga10xGpu, client: u32, object: u32) -> Option<u32> {
    let c = g.objs.live_chan(client, object)?;
    Some(g.objs.chan[c].chid)
}

#[inline(never)]
pub(crate) fn channel_engine(g: &mut Ga10xGpu, client: u32, object: u32) -> Option<u32> {
    let c = g.objs.chan(client, object)?;
    Some(g.objs.chan[c].engine)
}

/// Marks channel slot(s) whose host mirror was dropped after an unconfirmed GSP-RM free as
/// ineligible for host-side control lookup and TSG error-notifier fan-out, while retaining
/// firmware-owned backing resources until `client_free`/`release_all`.
#[inline(never)]
pub(crate) fn retire_channels_host(g: &mut Ga10xGpu, client: u32, object: Option<u32>) {
    for c in &mut g.objs.chan[..g.objs.chan_end] {
        if c.handle != 0 && c.client == client && object.is_none_or(|h| c.handle == h) {
            c.host_retired = true;
        }
    }
}

pub(crate) fn ptimer(g: &Ga10xGpu) -> u64 {
    #[cfg(test)]
    if g.mem.regs.0.is_null() {
        return 0;
    }
    let r = g.mem.regs;
    loop {
        let hi = r.rd(0x9410);
        let lo = r.rd(0x9400);
        if r.rd(0x9410) == hi {
            return u64::from(hi) << 32 | u64::from(lo);
        }
    }
}

/// Builds the `NV_VIRTUAL_FUNCTION_DOORBELL` work-submit token for `(runlist, chid)` across
/// Turing through Blackwell (`kfifoGenerateWorkSubmitTokenHal_{TU102,GA100,GB100,GB202}`).
pub(crate) fn work_submit_token_for(g: &Ga10xGpu, runlist: u8, chid: u32) -> u32 {
    // Same encoder as `work_submit_token`; the scrubber already knows its runlist id.
    nv_rs_core::gpu::gsp_engine_topology::DoorbellPolicy::for_existing_boot(g.boot_id())
        .encode(runlist, chid)
}

fn chan_engine_nv2080(g: &mut Ga10xGpu, c: usize) -> Option<u32> {
    let ch = g.objs.chan[c];
    if let Some(t) = g.objs.chan_tsg(c) {
        Some(if g.objs.tsg[t].engine != 0 {
            g.objs.tsg[t].engine
        } else {
            1
        })
    } else if ch.tsg != 0 {
        None
    } else if ch.engine != 0 {
        Some(ch.engine)
    } else {
        Some(1)
    }
}

fn write_notifier_slot(
    g: &Ga10xGpu,
    ch: &Chan,
    slot: u64,
    rec: &[u8; fw::NV_NOTIFICATION_BYTES],
) -> u32 {
    let need = fw::NV_NOTIFICATION_BYTES as u64;
    let Some(slot_off) = slot.checked_mul(need) else {
        return ST_OBJECT_NOT_FOUND;
    };
    let Some(end) = slot_off.checked_add(need) else {
        return ST_OBJECT_NOT_FOUND;
    };
    if ch.err_mem == 0 || ch.err_size < end {
        return ST_OBJECT_NOT_FOUND;
    }
    if ch.err != 0
        && let Some(base) = ch.err_off.checked_add(slot_off)
        && base.checked_add(need).is_some()
    {
        let gpu_id = unsafe { nv_rs_pci_gpu_id(g.mem.regs.0) };
        let (prefix_len, tail_len) = fw::notifier_prefix_tail(base);
        let st =
            unsafe { nv_rs_rmapi_os_kernel_write(gpu_id, ch.err, base, rec.as_ptr(), prefix_len) };
        if st != 0 {
            return st;
        }
        core::sync::atomic::fence(core::sync::atomic::Ordering::Release);
        return unsafe {
            nv_rs_rmapi_os_kernel_write(
                gpu_id,
                ch.err,
                base + prefix_len as u64,
                rec[prefix_len..].as_ptr(),
                tail_len,
            )
        };
    }
    if ch.err_vram
        && ch.err_pa != 0
        && let Some(pa) = ch.err_pa.checked_add(slot_off)
        && pa.checked_add(need).is_some()
    {
        return match fw::write_vram_notification_ordered(
            |addr| g.mem.try_rd32(addr),
            |addr, word| g.mem.try_wr32(addr, word),
            pa,
            rec,
        ) {
            Ok(()) => 0,
            Err(_) => ST_INVALID_STATE,
        };
    }
    ST_OBJECT_NOT_FOUND
}

fn write_error_notifier_slot0(
    g: &Ga10xGpu,
    ch: &Chan,
    rec: &[u8; fw::NV_NOTIFICATION_BYTES],
) -> u32 {
    write_notifier_slot(g, ch, 0, rec)
}

fn set_error_notifier_with(
    g: &mut Ga10xGpu,
    client: u32,
    object: u32,
    each_in_tsg: bool,
    mut sample_time: impl FnMut(&Ga10xGpu) -> u64,
    mut write_slot: impl FnMut(&Ga10xGpu, &Chan, &[u8; fw::NV_NOTIFICATION_BYTES]) -> u32,
    mut on_write: impl FnMut(&Ga10xGpu, u32, u64) -> u32,
) -> u32 {
    let Some(c) = g.objs.live_chan(client, object) else {
        return ST_OBJECT_NOT_FOUND;
    };
    let engine = chan_engine_nv2080(g, c).unwrap_or(1);
    let (ch_client, ch_tsg, ch_err_ctxdma, ch_err_ctxdma_id) = (
        g.objs.chan[c].client,
        g.objs.chan[c].tsg,
        g.objs.chan[c].err_ctxdma,
        g.objs.chan[c].err_ctxdma_id,
    );
    if each_in_tsg && ch_tsg != 0 {
        // Traverse live TSG members in membership insertion order (`alloc_seq`), matching stock
        // `kfifoChannelListAppend` + `krcErrorSetNotifier_IMPL` (`pChanList->pHead -> pNext`).
        let mut prev_seq = 0u64;
        let mut notify_err = 0u32;
        loop {
            let mut next: Option<(u64, usize)> = None;
            for i in 0..g.objs.chan_end {
                let member = &g.objs.chan[i];
                if member.handle != 0
                    && !member.host_retired
                    && member.client == ch_client
                    && member.tsg == ch_tsg
                    && member.alloc_seq > prev_seq
                    && next.is_none_or(|(best_seq, _)| member.alloc_seq < best_seq)
                {
                    next = Some((member.alloc_seq, i));
                }
            }
            let Some((seq, idx)) = next else {
                break;
            };
            let member = &g.objs.chan[idx];
            // Stock `krcErrorSetNotifier_IMPL` invokes the notifier writer per TSG member,
            // sampling PTIMER independently inside each member's write (`method_notification.c`).
            let rec = fw::error_notifier_record(sample_time(g), engine);
            let st = write_slot(g, member, &rec);
            if st != 0 {
                return if notify_err != 0 { notify_err } else { st };
            }
            if member.err_ctxdma != 0 {
                let notify_st = on_write(g, member.err_ctxdma, member.err_ctxdma_id);
                if notify_st != 0 && notify_err == 0 {
                    notify_err = notify_st;
                }
            }
            prev_seq = seq;
        }
        notify_err
    } else {
        let rec = fw::error_notifier_record(sample_time(g), engine);
        let st = write_slot(g, &g.objs.chan[c], &rec);
        if st == 0 && ch_err_ctxdma != 0 {
            return on_write(g, ch_err_ctxdma, ch_err_ctxdma_id);
        }
        st
    }
}

/// `NVA06F_CTRL_CMD_SET_ERROR_NOTIFIER` (`0xa06f_0108`): CPU-RM only on GSP-RM
/// (`kchannelCtrlCmdSetErrorNotifier_IMPL` -> `krcErrorSetNotifier_IMPL` in 580.178.04 & 620.73.04).
/// Writes slot 0 (`ROBUST_CHANNEL_GR_EXCEPTION`, engine type, status `0xffff`) of the channel's
/// error notifier, or of every channel in its explicit TSG when `each_in_tsg` is set; stops on
/// the first channel without a valid error notifier with `NV_ERR_OBJECT_NOT_FOUND`.
#[inline(never)]
pub(crate) fn set_error_notifier(
    g: &mut Ga10xGpu,
    client: u32,
    object: u32,
    each_in_tsg: bool,
    on_write: impl FnMut(&Ga10xGpu, u32, u64) -> u32,
) -> u32 {
    set_error_notifier_with(
        g,
        client,
        object,
        each_in_tsg,
        ptimer,
        write_error_notifier_slot0,
        on_write,
    )
}

/// `NVC36F_CTRL_CMD_GPFIFO_GET_WORK_SUBMIT_TOKEN`: `NV_CTRL_VF_DOORBELL` RUNLIST_ID (22:16) | VECTOR (11:0) = ChID
/// (`kfifoGenerateWorkSubmitTokenHal_GA100`). As `kchannelNotifyWorkSubmitToken`, the token also goes into the
/// channel's error notifier, `NvNotification` slot `token_notif_idx` (default 1 =
/// `NV_CHANNELGPFIFO_NOTIFICATION_TYPE_WORK_SUBMIT_TOKEN`):
/// timeStamp (PTIMER ns), info32 = token, info16 = 0, status = IN_PROGRESS | 0x7fff, the status written last. libcuda
/// reads the token there and rings the doorbell only once it has it.
#[inline(never)]
pub(crate) fn work_submit_token(
    g: &mut Ga10xGpu,
    client: u32,
    object: u32,
) -> Result<Option<u32>, u32> {
    let Some(c) = g.objs.live_chan(client, object) else {
        return if g.objs.chan(client, object).is_some() {
            Err(ST_OBJECT_NOT_FOUND)
        } else {
            Ok(None)
        };
    };
    let ch = g.objs.chan[c];
    let Some(engine_nv2080) = chan_engine_nv2080(g, c) else {
        return Ok(None);
    };
    let policy =
        nv_rs_core::gpu::gsp_engine_topology::DoorbellPolicy::for_existing_boot(g.boot_id());
    let Some(token) = g
        .engine_topology()
        .work_submit_token(policy, engine_nv2080, ch.chid)
    else {
        return Ok(None);
    };
    let slot = u64::from(ch.notif_index.max(1));
    let notif_off = slot * 16;
    if ch.err_mem != 0
        && notif_off
            .checked_add(16)
            .is_some_and(|end| end <= ch.err_size)
        && ((ch.err != 0 && ch.err_off.checked_add(notif_off + 16).is_some())
            || (ch.err_vram && ch.err_pa != 0 && ch.err_pa.checked_add(notif_off + 16).is_some()))
    {
        // NvNotification slot `notif_index` at `err_off`: timeStamp, info32, then info16 + status (written last)
        let ns = ptimer(g);
        let mut rec = [0u8; fw::NV_NOTIFICATION_BYTES];
        let _ = fw::wr64(&mut rec, 0, ns);
        let _ = fw::wr32(&mut rec, 8, token);
        let _ = fw::wr32(&mut rec, 12, 0xffff_0000);
        let st = write_notifier_slot(g, &g.objs.chan[c], slot, &rec);
        if st != 0 {
            return Err(st);
        }
    }
    Ok(Some(token))
}

/// UVM stops a channel before it unmaps the channel's context buffers (`uvm_va_space_destroy` ->
/// `remove_gpu_va_space`). NVIDIA's UVM (`nvGpuOpsStopChannel`) sends `NVA06F_CTRL_CMD_STOP_CHANNEL` (0xa06f0112,
/// the caller's bImmediate: 580.178.04 nv_gpu_ops.c:10960; one NvBool, ctrla06fgpfifo.h:241-243) on the channel, then
/// for a GR channel `NV2080_CTRL_CMD_GPU_EVICT_CTX` (0x2080012c: engineType GR0, hClient, ChID 0, hChanClient, hObject;
/// 20 bytes) on its session's subdevice, so the engine saves the context while the buffers are still mapped. Here on
/// the channel's own client and subdevice (`channel_stop::gsp_stop_channel`). EVICT_CTX goes out whatever
/// STOP_CHANNEL returned, as in stock (each control is only `NV_ASSERT_OK`, nv_gpu_ops.c:10961-10988).
///
/// `Unconfirmed` when neither control was answered: nothing shows that GSP-RM finished the stop, and the integrated
/// UVM then keeps the channel's GPU VA space instead of unmapping it (`VaSpace::remove_gpu_va_space`). Logged once
/// here. A channel the kernel side no longer has was freed in GSP-RM (`obj_free` runs only after GSP-RM freed it):
/// `Stopped`.
#[inline(never)]
pub(crate) fn stop_channel(
    g: &mut Ga10xGpu,
    client: u32,
    subdevice: u32,
    handle: u32,
    immediate: bool,
) -> ChannelStop {
    let Some(c) = g.objs.chan(client, handle) else {
        return ChannelStop::Stopped;
    };
    let ch = g.objs.chan[c];
    let engine = if ch.tsg != 0 {
        g.objs.chan_tsg(c).map_or(1, |t| {
            if g.objs.tsg[t].engine != 0 {
                g.objs.tsg[t].engine
            } else {
                1
            }
        })
    } else if ch.engine != 0 {
        ch.engine
    } else {
        1
    };
    // A STOP_CHANNEL whose reply wait timed out here (bImmediate = 0 may wait for a busy channel) does not skip
    // EVICT_CTX. GSP-RM answers in order (620.73.04 kernel_gsp.c:3957-3961, :1852-1854), so EVICT_CTX's reply
    // comes only after GSP-RM has finished the stop; the late STOP_CHANNEL reply is dropped as stale
    // (`Ga10xGsp::wait`).
    let r = channel_stop::gsp_stop_channel(
        &mut |object, cmd, p: &mut [u8]| g.rm_control(client, object, cmd, p),
        client,
        subdevice,
        handle,
        engine == 1,
        immediate,
    );
    let (st, st2) = (r.stop.unwrap_or(0), r.evict.map_or(0, |e| e.unwrap_or(0)));
    if st != 0 || st2 != 0 {
        ga10x_gsp::error(
            g.pci,
            b"stop channel: STOP_CHANNEL, EVICT_CTX status (handle)\0",
            u64::from(st),
            u64::from(st2),
            u64::from(handle),
            0,
        );
    }
    let outcome = r.outcome();
    if outcome == ChannelStop::Unconfirmed {
        let errno =
            |reply: Result<u32, i32>| reply.err().map_or(0, |e| u64::from(e.unsigned_abs()));
        ga10x_gsp::error(
            g.pci,
            b"stop channel: no answer to STOP_CHANNEL or EVICT_CTX, not confirmed stopped (errno, errno, handle)\0",
            errno(r.stop),
            r.evict.map_or(0, errno),
            u64::from(handle),
            0,
        );
    }
    outcome
}

/// UVM_REGISTER_CHANNEL: runlist, group index, and the context buffers UVM maps into the VA space, by PROMOTE_CTX
/// id (as NVIDIA's UVM bound them on this card: MAIN 0, PM 1, PATCH 2 of the group; BUNDLE_CB 3, PAGEPOOL 4,
/// ATTRIBUTE_CB 5, RTV_CB 6, FECS_EVENT 9 (system memory: bit 63 of the address), PRIV_ACCESS_MAP 10,
/// UNRESTRICTED_PRIV_ACCESS_MAP 11 of the GPU).
#[inline(never)]
pub(crate) fn channel_info(
    g: &mut Ga10xGpu,
    client: u32,
    handle: u32,
    ids: &mut [u32; 12],
    pa: &mut [u64; 12],
    size: &mut [u64; 12],
) -> Option<(u32, u32, usize)> {
    let c = g.objs.chan(client, handle)?;
    let t = g.objs.chan_tsg(c)?;
    let tsg = g.objs.tsg[t];
    let runlist = g
        .engine_topology()
        .uvm_runlist(if tsg.engine != 0 { tsg.engine } else { 1 });
    let mut k = 0usize;
    if tsg.ctx_promoted {
        for (id, sz) in [
            (0u32, fw::align_up(tsg.ctx_size[0], 0x1000)),
            (1, fw::align_up(tsg.ctx_size[1], 0x1000)),
            (2, fw::align_up(tsg.ctx_size[2], 0x1000)),
        ] {
            ids[k] = id;
            pa[k] = tsg.ctx[id as usize];
            size[k] = sz;
            k += 1;
        }
        for id in [3usize, 4, 5, 6, 9, 10, 11] {
            if g.gr_global_pa[id] == 0 {
                continue;
            }
            ids[k] = id as u32;
            pa[k] = g.gr_global_pa[id] | if id == 9 { 1 << 63 } else { 0 };
            size[k] = g.gr_global_size[id];
            k += 1;
        }
    }
    Some((runlist, t as u32, k))
}

/// The binding: PROMOTE_CTX with each buffer's GPU VA (bInitialize 0, bNonmapped 0) on the client's subdevice, as
/// NVIDIA's UVM `BindChannelResources` did (hChanClient = the channel's client, hObject = the channel).
#[inline(never)]
pub(crate) fn bind_channel(
    g: &mut Ga10xGpu,
    client: u32,
    subdevice: u32,
    handle: u32,
    ids: &[u32],
    vas: &[u64],
) -> Result<u32, i32> {
    let n = ids.len().min(vas.len());
    if n > 16 {
        return Err(EINVAL);
    }
    let mut pb = crate::ga10x_mem::params(0x230)?;
    let p = &mut pb.get()[..0x230];
    let e = |_| EINVAL;
    fw::wr32(p, 0x00, 1).map_err(e)?;
    fw::wr32(p, 0x0c, client).map_err(e)?;
    fw::wr32(p, 0x10, handle).map_err(e)?;
    fw::wr32(p, 0x28, n as u32).map_err(e)?;
    for i in 0..n {
        fw::wr64(p, 0x30 + 0x20 * i + 0x08, vas[i]).map_err(e)?;
        fw::wr16(p, 0x30 + 0x20 * i + 0x1c, ids[i] as u16).map_err(e)?;
    }
    g.rm_control(client, subdevice, 0x2080_012b, p)
}

/// Controls whose answer NVIDIA's kernel side shapes from GSP-RM's: `NV2080_CTRL_CMD_GPU_GET_ENGINES_V2`
/// (0x20800170: only the engines it exposes) and `NV2080_CTRL_CMD_CE_GET_ALL_CAPS` (0x20802a0a: the exposed CEs
/// present, under 580 the first two non-GR CEs given SYSMEM_READ and SYSMEM_WRITE).
#[inline(never)]
pub(crate) fn kernel_view(g: &mut Ga10xGpu, cmd: u32, p: &mut [u8]) {
    if g.mem.info.engine_caps[0] == 0 {
        return;
    }
    if cmd == 0x2080_0170 && p.len() >= 4 {
        nv_rs_core::gpu::gsp_split_turing::filter_engine_list(g.mem.exposed_engines(), p);
    } else if cmd == 0x2080_2a0a && p.len() >= 0x88 {
        let engines = g.mem.exposed_engines();
        // Preserve the 580 assignment policy; GMC does not synthesize
        // SYSMEM_READ/WRITE flags. Existing firmware caps are authoritative.
        nv_rs_core::gpu::gsp_split_turing::filter_ce_caps(engines, !g.gmc(), p);
    }
}

/// `NV0080_CTRL_CMD_DMA_SET_PAGE_DIRECTORY` (0x00801813 on the device: physAddress, numEntries, flags (APERTURE 1:0
/// 0 = video memory, 1 = coherent system; ALL_CHANNELS 3), hVASpace, chId, subDeviceId (instance + 1), pasid; 0x20
/// bytes; as NVIDIA's UVM: 4 PDE3 entries, or 2 PDE4 entries in MMU format version 3, flags 8, subDeviceId 1, pasid 0xffffffff).
#[inline(never)]
pub(crate) fn set_page_directory(
    g: &mut Ga10xGpu,
    client: u32,
    device: u32,
    vas: u32,
    root: u64,
    sysmem: bool,
) -> Result<u32, (i32, bool)> {
    let mut p = [0u8; 0x20];
    let e = |_| (EINVAL, false);
    fw::wr64(&mut p, 0, root).map_err(e)?;
    fw::wr32(&mut p, 0x08, if g.mem.v3 { 2 } else { 4 }).map_err(e)?;
    fw::wr32(&mut p, 0x0c, (1 << 3) | u32::from(sysmem)).map_err(e)?;
    fw::wr32(&mut p, 0x10, vas).map_err(e)?;
    fw::wr32(&mut p, 0x18, 1).map_err(e)?;
    fw::wr32(&mut p, 0x1c, u32::MAX).map_err(e)?;
    g.rm_page_directory_control(client, device, 0x0080_1813, &mut p)
}

/// `NV0080_CTRL_CMD_DMA_UNSET_PAGE_DIRECTORY` (0x00801814: hVASpace, subDeviceId).
#[inline(never)]
pub(crate) fn unset_page_directory(
    g: &mut Ga10xGpu,
    client: u32,
    device: u32,
    vas: u32,
) -> Result<u32, (i32, bool)> {
    let mut p = [0u8; 8];
    fw::wr32(&mut p, 0, vas).map_err(|_| (EINVAL, false))?;
    fw::wr32(&mut p, 4, 1).map_err(|_| (EINVAL, false))?;
    g.rm_page_directory_control(client, device, 0x0080_1814, &mut p)
}

/// `NV2080_CTRL_CMD_TIMER_GET_GPU_CPU_TIME_CORRELATION_INFO` for the CPU clocks, as NVIDIA's kernel side
/// (`subdevice_ctrl_timer_kernel.c`): GSP-RM cannot read them. Params (264 B): cpuClkId u8, sampleCount u8,
/// samples[16] { u64 cpuTime, u64 gpuTime } at +8. `None`: the GSP's own clock, GSP-RM answers.
#[inline(never)]
pub(crate) fn time_correlation(g: &mut Ga10xGpu, p: &mut [u8]) -> Option<u32> {
    if p.len() < 264 {
        return Some(ST_INVALID_ARGUMENT);
    }
    let (id, n) = (p[0], usize::from(p[1]));
    if id >> 4 == 1 {
        return None;
    }
    if id >> 4 != 0 || n > 16 {
        return Some(ST_INVALID_ARGUMENT);
    }
    let clock = match id & 0xf {
        1 => 1, // OSTIME: microseconds since the epoch
        2 => 2, // TSC
        3 => 3, // PLATFORM_API: CLOCK_MONOTONIC_RAW, ns
        _ => return Some(ST_NOT_SUPPORTED),
    };
    for i in 0..n {
        let o = 8 + 16 * i;
        if clock == 3 {
            // the GPU time between two CPU reads, the pair with the shortest gap of three
            let r = g.mem.regs;
            let (mut best, mut cpu, mut gpu) = (u64::MAX, 0u64, 0u64);
            for _ in 0..3 {
                let hi = r.rd(0x9410);
                let a = unsafe { nv_rs_os_cpu_clock(3) };
                let lo = r.rd(0x9400);
                let b = unsafe { nv_rs_os_cpu_clock(3) };
                if r.rd(0x9410) != hi || b < a {
                    continue;
                }
                if b - a < best {
                    best = b - a;
                    cpu = a + (b - a) / 2;
                    gpu = u64::from(hi) << 32 | u64::from(lo);
                }
            }
            if best == u64::MAX {
                cpu = unsafe { nv_rs_os_cpu_clock(3) };
                gpu = ptimer(g);
            }
            let _ = fw::wr64(p, o, cpu);
            let _ = fw::wr64(p, o + 8, gpu);
        } else {
            let _ = fw::wr64(p, o, unsafe { nv_rs_os_cpu_clock(clock) });
            let _ = fw::wr64(p, o + 8, ptimer(g));
        }
    }
    Some(0)
}

// ---- object lifetime ----

/// An object of the GPU went away in GSP-RM: its kernel-side state and memory go.
#[inline(never)]
pub(crate) fn obj_free(g: &mut Ga10xGpu, client: u32, object: u32) {
    if let Some(c) = g.objs.chan(client, object) {
        let internal_tsg_slot = g.objs.chan[c].internal_tsg_slot;
        chan_release(g, c);
        if internal_tsg_slot != 0 {
            let t = (internal_tsg_slot - 1) as usize;
            if t < MAX_TSG && g.objs.tsg[t].handle != 0 && g.objs.tsg[t].client == client {
                tsg_release(g, t);
            }
        }
    }
    if let Some(i) = g
        .objs
        .active_shares()
        .iter()
        .position(|s| s.handle == object && s.client == client)
    {
        share_release(g, i);
    }
    if let Some(t) = g.objs.tsg(client, object) {
        tsg_release(g, t);
    }
    release_kernel_vas(g, client, object);
}

#[inline(never)]
fn client_free_with_budget_using<T>(
    g: &mut Ga10xGpu,
    client: u32,
    budget: &mut ClientRetireBudget,
    mut now_fn: T,
) -> bool
where
    T: FnMut() -> u64,
{
    let call_start = now_fn();
    let call_deadline = call_start.saturating_add(budget.remaining_ns);
    let op_deadline = (!budget.per_op_wait).then_some(call_deadline);
    let mut walk_budget = budget
        .walk_nodes_left
        .map(|q| WalkBudget::new(call_deadline, q));
    let done = 'retire: {
        for i in 0..g.objs.chan_end {
            if g.objs.chan[i].handle != 0 && g.objs.chan[i].client == client {
                if !budget.can_start_work(walk_budget.as_ref(), call_deadline, &mut now_fn) {
                    break 'retire false;
                }
                budget.started_any = true;
                if !chan_release_until(g, i, op_deadline, &mut now_fn) {
                    break 'retire false;
                }
            }
        }
        for i in 0..g.objs.share_end {
            if g.objs.share[i].handle != 0 && g.objs.share[i].client == client {
                if !budget.can_start_work(walk_budget.as_ref(), call_deadline, &mut now_fn) {
                    break 'retire false;
                }
                budget.started_any = true;
                share_release(g, i);
            }
        }
        for i in 0..g.objs.tsg_end {
            if g.objs.tsg[i].handle != 0 && g.objs.tsg[i].client == client {
                if !budget.can_start_work(walk_budget.as_ref(), call_deadline, &mut now_fn) {
                    break 'retire false;
                }
                budget.started_any = true;
                if !tsg_release_until(g, i, op_deadline, &mut now_fn) {
                    break 'retire false;
                }
            }
        }
        for i in 0..g.objs.vas_end {
            if !g.objs.vas[i].is_empty() && g.objs.vas[i].client == client {
                if !budget.can_start_work(walk_budget.as_ref(), call_deadline, &mut now_fn) {
                    break 'retire false;
                }
                budget.started_any = true;
                if !vas_release_until(g, i, op_deadline, walk_budget.as_mut(), &mut now_fn) {
                    break 'retire false;
                }
            }
        }
        // Also flush any earlier quarantined VAS roots / context backings owned by `client` (plus
        // shared `client == 0` / OOM fallbacks) within the remaining shared pass budget without
        // blocking unrelated clients on another client's quarantined queue entries.
        if is_vas_space_unretired_for(g, 0, 0, client) {
            if !budget.can_start_work(walk_budget.as_ref(), call_deadline, &mut now_fn) {
                break 'retire false;
            }
            budget.started_any = true;
            if let Some(false) = retry_unretired_vas_until(
                g,
                0,
                0,
                client,
                op_deadline,
                walk_budget.as_mut(),
                &mut now_fn,
            ) {
                break 'retire false;
            }
        }
        !is_vas_space_unretired_for(g, 0, 0, client)
    };
    if let Some(wb) = walk_budget {
        budget.walk_nodes_left = Some(wb.nodes_left);
    }
    if !budget.per_op_wait {
        let elapsed = now_fn().saturating_sub(call_start);
        budget.remaining_ns = budget.remaining_ns.saturating_sub(elapsed);
    }
    budget.started_any = true;
    done
}

#[cfg(test)]
fn client_free_bounded_with<T>(
    g: &mut Ga10xGpu,
    client: u32,
    tlb_timeout_us: u64,
    node_quota: Option<u32>,
    now_fn: T,
) -> bool
where
    T: FnMut() -> u64,
{
    let mut budget = ClientRetireBudget::new(tlb_timeout_us, node_quota);
    client_free_with_budget_using(g, client, &mut budget, now_fn)
}

/// Frees kernel-side objects for `client`, charging local retirement time and page-table frees
/// against a caller-owned `ClientRetireBudget` shared across all roots retired in one locked pass.
#[inline(never)]
pub(crate) fn client_free_with_budget(
    g: &mut Ga10xGpu,
    client: u32,
    budget: &mut ClientRetireBudget,
) -> bool {
    client_free_with_budget_using(g, client, budget, crate::ga10x_gsp::now_ns)
}

/// A client went away in GSP-RM (with everything below it).
/// Frees kernel-side objects for `client`, enforcing one aggregate absolute deadline
/// (`tlb_timeout_us`) across FB flushes and both pre- and post-trigger TLB invalidate waits.
/// When `node_quota` is `Some(q)` (background/retained retry paths), page-table reclamation also
/// yields after freeing `q` tables or hitting the deadline so `nv_rs_rmapi_lock` is never held
/// across huge trees; explicit synchronous `RM_FREE` passes `None` so healthy large VA spaces
/// complete in one call once TLB invalidation succeeds.
#[cfg(test)]
#[inline(never)]
pub(crate) fn client_free_bounded(
    g: &mut Ga10xGpu,
    client: u32,
    tlb_timeout_us: u64,
    node_quota: Option<u32>,
) -> bool {
    let mut budget = ClientRetireBudget::new(tlb_timeout_us, node_quota);
    client_free_with_budget_using(g, client, &mut budget, crate::ga10x_gsp::now_ns)
}

/// The GPU's GSP-RM session ends: all kernel-side object state goes.
#[inline(never)]
pub(crate) fn release_all(g: &mut Ga10xGpu) {
    for i in 0..g.objs.chan_end {
        if g.objs.chan[i].handle != 0 {
            chan_release(g, i);
        }
    }
    for i in 0..g.objs.tsg_end {
        if g.objs.tsg[i].handle != 0 {
            tsg_release(g, i);
        }
    }
    for i in 0..g.objs.share_end {
        if g.objs.share[i].handle != 0 {
            g.objs.share[i].handle = 0;
        }
    }
    g.objs.share_end = 0;
    for i in 0..g.objs.vas_end {
        if !g.objs.vas[i].is_empty() {
            vas_release(g, i);
        }
    }
    let unretired_n = g.objs.unretired_vas.len();
    for i in 0..unretired_n {
        let r = g.objs.unretired_vas.as_slice()[i].root;
        if r != 0 {
            g.objs.unretired_vas.as_mut_slice()[i] = UnretiredVas::EMPTY;
            free_space(g, r);
        }
    }
    g.objs.unretired_vas.clear_and_free();
    g.objs.unretired_vas_oom = false;
    let ctx_n = g.objs.unretired_ctx.len();
    for i in 0..ctx_n {
        let u = g.objs.unretired_ctx.as_slice()[i];
        if u.pa != 0 {
            g.objs.unretired_ctx.as_mut_slice()[i] = UnretiredCtx::EMPTY;
            g.mem.free(u.pa, u.size);
        }
    }
    g.objs.unretired_ctx.clear_and_free();
    g.objs.unretired_ctx_oom = false;
    let fecs = g.gr_global_pa[9];
    g.sys.free(fecs, g.gr_global_size[9]);
    g.gr_global_pa[9] = 0;
}

#[cfg(test)]
pub(crate) fn seed_test_channel(
    g: &mut Ga10xGpu,
    client: u32,
    handle: u32,
    err_mem: u32,
    err_ctxdma: u32,
) {
    g.objs.chan[0].client = client;
    g.objs.chan[0].handle = handle;
    g.objs.chan[0].err_mem = err_mem;
    g.objs.chan[0].err_ctxdma = err_ctxdma;
    g.objs.chan[0].err_size = 64;
    g.objs.chan[0].alloc_seq = 1;
    g.objs.note_chan_used(0);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retained_default_va_gsp_handle_blocks_unconfirmed_reuse_and_reconciles_when_absent() {
        let gpu_id = 0x0007_0001u32;
        let client = 0xc1e0_0001u32;
        let device = 0xde00_0001u32;
        let gsp_handle = DEV_DEFAULT_VAS_BASE | 1;

        // 1. Retained default-VA child whose rollback FREE cannot be confirmed:
        //    all object creation/dup paths targeting `gsp_handle` must fail with EBUSY before
        //    issuing the allocation/dup RPC, keeping the retained entry intact.
        let (cmds_before_reject, still_retained) =
            crate::ga10x_gsp::with_test_enodev_transport(false, |gsp| {
                crate::ga10x::with_test_control_gpu(gpu_id, gsp, || {
                    let g = crate::ga10x::get(gpu_id).unwrap();
                    g.objs.vas[0] = Vas {
                        client,
                        parent: device,
                        handle: device,
                        gsp_handle,
                        retained: true,
                        root: 0,
                        space_id: 0,
                    };
                    g.objs.note_vas_used(0);
                    assert!(g.objs.has_vas_entry(client, device));
                    assert!(g.objs.has_vas_entry(client, gsp_handle));
                    assert_eq!(vas_root(g, client, device), None);
                    assert_eq!(vas_root(g, client, gsp_handle), None);

                    let mut params = [0u8; 0x38];
                    assert_eq!(
                        g.rm_alloc(client, device, gsp_handle, 0x90f1, &mut params),
                        Err(EBUSY)
                    );
                    let hdr = nv_rs_core::gpu::gsp_rpc::AllocMemoryHeader {
                        client,
                        device,
                        memory: gsp_handle,
                        class: 0x003e,
                        flags: 0,
                        pte_adjust: 0,
                        format: 0,
                        length: 0x1000,
                        page_count: 1,
                    };
                    assert_eq!(g.rm_alloc_memory_contiguous(&hdr, 0x10_0000), Err(EBUSY));
                    assert_eq!(
                        g.rm_dup_object(client, device, gsp_handle, client, 0x1234, 0),
                        Err(EBUSY)
                    );

                    (
                        0u32,
                        g.objs.vas[0].retained && g.objs.vas[0].gsp_handle == gsp_handle,
                    )
                })
            });
        assert_eq!(cmds_before_reject, 0);
        assert!(still_retained);

        // 2. When GSP-RM confirms the retained child is absent (`ST_OBJECT_NOT_FOUND` = 0x57)
        //    on the reconciliation `FREE`, `reconcile_retained_vas` retires the reservation
        //    and lets the replacement `rm_alloc` succeed with 0x00.
        let mut free_reply = [0u8; 16];
        fw::wr32(&mut free_reply, 12, ST_OBJECT_NOT_FOUND).unwrap();
        let mut alloc_reply = [0u8; nv_rs_core::gpu::gsp_rpc::RM_ALLOC_HEADER_BYTES];
        fw::wr32(&mut alloc_reply, 16, 0).unwrap();

        let (res, entry_cleared) = crate::ga10x_gsp::with_test_rm_replies(
            &[
                (fw::function::FREE, &free_reply),
                (fw::function::GSP_RM_ALLOC, &alloc_reply),
            ],
            |gsp| {
                crate::ga10x::with_test_control_gpu(gpu_id, gsp, || {
                    let g = crate::ga10x::get(gpu_id).unwrap();
                    g.objs.vas[0] = Vas {
                        client,
                        parent: device,
                        handle: device,
                        gsp_handle,
                        retained: true,
                        root: 0,
                        space_id: 0,
                    };
                    g.objs.note_vas_used(0);
                    let mut params = [0u8; 0x38];
                    let r = g.rm_alloc(client, device, gsp_handle, 0x90f1, &mut params);
                    (r, g.objs.vas[0].is_empty())
                })
            },
        );
        assert_eq!(res, Ok(0));
        assert!(entry_cleared);
    }

    #[test]
    fn channel_alloc_rejects_retained_duplicate_handle_before_rm_alloc() {
        let gpu_id = 0x0007_0002u32;
        let client = 0xc1e0_0002u32;
        let parent = 0xa06c_0001u32;
        let handle = 0xc56f_0001u32;

        let (st, count) = crate::ga10x_gsp::with_test_enodev_transport(false, |gsp| {
            crate::ga10x::with_test_control_gpu(gpu_id, gsp, || {
                let g = crate::ga10x::get(gpu_id).unwrap();
                // Simulate a channel record retained after `gsp_route::record()` failed rollback.
                g.objs.chan[0].client = client;
                g.objs.chan[0].handle = handle;
                g.objs.chan[0].parent = parent;
                g.objs.chan[0].chid = 8;
                g.objs.note_chan_used(0);

                let mut user = [0u8; 0x170];
                let st = channel_alloc(
                    g, client, parent, handle, 0xc56f, &mut user, 0x10_0000, 0, 0, 0, 0, false, 0,
                    0, 0, 0,
                );
                let count = g
                    .objs
                    .chan
                    .iter()
                    .filter(|c| c.handle == handle && c.client == client)
                    .count();
                (st, count)
            })
        });
        assert_eq!(st, Ok(ST_INSERT_DUPLICATE_NAME));
        assert_eq!(count, 1);
    }

    #[test]
    fn retained_default_va_gsp_handle_blocks_short_free_reply() {
        let gpu_id = 0x0007_0005u32;
        let client = 0xc1e0_0005u32;
        let device = 0xde00_0005u32;
        let gsp_handle = DEV_DEFAULT_VAS_BASE | 1;

        // A truncated FREE reply (`rpc_result = 0`, payload length 12 < 16 bytes, omitting the
        // RM status word at +12) must not be treated as `Ok(0)` from the zeroed request scratch:
        // `rm_free` returns `Err(EIO)`, `rm_alloc` rejects with `EBUSY`, and the retained entry
        // stays intact.
        let short_free_reply = [0u8; 12];
        let (free_res, alloc_res, still_retained) = crate::ga10x_gsp::with_test_rm_replies(
            &[
                (fw::function::FREE, &short_free_reply),
                (fw::function::FREE, &short_free_reply),
            ],
            |gsp| {
                crate::ga10x::with_test_control_gpu(gpu_id, gsp, || {
                    let g = crate::ga10x::get(gpu_id).unwrap();
                    g.objs.vas[0] = Vas {
                        client,
                        parent: device,
                        handle: device,
                        gsp_handle,
                        retained: true,
                        root: 0,
                        space_id: 0,
                    };
                    g.objs.note_vas_used(0);
                    let free_res = g.rm_free(client, device, gsp_handle);
                    let mut params = [0u8; 0x38];
                    let alloc_res = g.rm_alloc(client, device, gsp_handle, 0x90f1, &mut params);
                    let still_retained =
                        g.objs.vas[0].retained && g.objs.vas[0].gsp_handle == gsp_handle;
                    (free_res, alloc_res, still_retained)
                })
            },
        );
        assert_eq!(free_res, Err(crate::ga10x_gsp::EIO));
        assert_eq!(alloc_res, Err(EBUSY));
        assert!(still_retained);
    }

    #[test]
    fn freed_channel_xids_keep_their_process_when_chid_and_client_handle_are_reused() {
        use nv_rs_core::gpu::gsp_xid::{LogPush, OsErrorLog, RcTriggered};
        let gpu_id = 0x0007_0006u32;
        // client A's handle is given to client B after A goes (an explicit `hClient`); B's channel gets A's ChID
        let client = 0xc1e0_000au32;
        let (chan_a, chan_b) = (0xc56f_000au32, 0xc56f_000bu32);
        let (proc_a, proc_b) = (
            test_process(3730, b"cuda-soak-fault"),
            test_process(4242, b"proc-b"),
        );
        let mut rc = [0u8; 0x30];
        fw::wr32(&mut rc, 0x04, 8).unwrap();
        fw::wr32(&mut rc, 0x10, 31).unwrap();
        let rc = RcTriggered::parse(&rc).unwrap();
        let mut log = [0u8; 0x20];
        fw::wr32(&mut log, 0x00, 31).unwrap();
        fw::wr32(&mut log, 0x0c, 8).unwrap();
        log[0x10..0x15].copy_from_slice(b"B's\0\0");
        let log = OsErrorLog::parse(&log).unwrap();

        let owners = crate::ga10x_gsp::with_test_enodev_transport(false, |gsp| {
            let gsp: *mut crate::ga10x_gsp::Ga10xGsp = gsp;
            crate::ga10x::with_test_control_gpu(gpu_id, unsafe { &mut *gsp }, || {
                let g = crate::ga10x::get(gpu_id).unwrap();
                // the queue is reached again for each use: `g` reaches it too
                let xid = || unsafe { &mut (*gsp).xid };
                g.objs.test_seed_chan(0, client, client, chan_a, 8);
                g.objs.chan[0].process = proc_a;
                assert!(xid().push_rc_triggered(&rc));
                // channel A goes with its Xid still queued; ChID 8 and the client handle go to B, whose error log
                // follows
                obj_free(g, client, chan_a);
                assert_eq!(g.objs.chan[0].process, ChannelProcess::NONE);
                g.objs.test_seed_chan(1, client, client, chan_b, 8);
                g.objs.chan[1].process = proc_b;
                g.xid_channel_allocated(8);
                assert_eq!(xid().push_os_error_log(&log), LogPush::Queued);
                let mut owners = std::vec::Vec::new();
                while let Some(r) = xid().front() {
                    owners.push(r.owner_process(|chid| g.objs.chid_process(chid)));
                    xid().pop();
                }
                owners
            })
        });
        assert_eq!(owners, [Some(proc_a), Some(proc_b)]);
    }

    /// A channel process as `channel_alloc` captures it (the kernel crate cannot reach `gsp_xid`'s test `process`).
    fn test_process(pid: u32, name: &[u8]) -> ChannelProcess {
        let mut p = ChannelProcess::NONE;
        p.pid = pid;
        p.name[..name.len()].copy_from_slice(name);
        p
    }

    unsafe extern "C" {
        /// The last line `nv_rs_ga10x_xid` printed since the previous call (tests/kernel-unit/ffi.c), 0 bytes for none.
        fn nv_rs_test_last_xid_line(out: *mut u8, len: u32) -> u32;
    }

    fn last_xid_line() -> std::vec::Vec<u8> {
        let mut line = [0u8; nv_rs_core::gpu::gsp_xid::LINE_BYTES];
        let n = unsafe { nv_rs_test_last_xid_line(line.as_mut_ptr(), line.len() as u32) };
        line[..n as usize].to_vec()
    }

    #[test]
    fn xid_lines_name_the_process_as_captured_when_its_channel_was_allocated() {
        use nv_rs_core::gpu::gsp_xid::RcTriggered;
        let gpu_id = 0x0007_0006u32;
        let client = 0xc1e0_000au32;
        let (chan_a, chan_b) = (0xc56f_000au32, 0xc56f_000bu32);
        let rc = |chid: u32| {
            let mut p = [0u8; 0x30];
            fw::wr32(&mut p, 0x04, chid).unwrap();
            fw::wr32(&mut p, 0x10, 31).unwrap();
            RcTriggered::parse(&p).unwrap()
        };

        let lines = crate::ga10x_gsp::with_test_enodev_transport(false, |gsp| {
            let gsp: *mut crate::ga10x_gsp::Ga10xGsp = gsp;
            crate::ga10x::with_test_control_gpu(gpu_id, unsafe { &mut *gsp }, || {
                let g = crate::ga10x::get(gpu_id).unwrap();
                let xid = || unsafe { &mut (*gsp).xid };
                let mut lines = std::vec::Vec::new();
                // a live channel's line names the process its allocation captured
                g.objs.test_seed_chan(0, client, client, chan_a, 8);
                g.objs.chan[0].process = test_process(3730, b"cuda-soak-fault");
                assert!(xid().push_rc_triggered(&rc(8)));
                g.log_gsp_xids(gpu_id);
                lines.push(last_xid_line());
                // A is freed with an Xid queued: the line still names A as captured, whatever process holds pid 3730
                // when it is printed; nothing is looked up by pid
                assert!(xid().push_rc_triggered(&rc(8)));
                obj_free(g, client, chan_a);
                g.log_gsp_xids(gpu_id);
                lines.push(last_xid_line());
                // a channel whose allocation captured no name prints the no-owner form
                g.objs.test_seed_chan(1, client, client, chan_b, 9);
                g.objs.chan[1].process.pid = 4242;
                assert!(xid().push_rc_triggered(&rc(9)));
                g.log_gsp_xids(gpu_id);
                lines.push(last_xid_line());
                lines
            })
        });
        let line = |owner: &str, chid: u32| {
            std::format!(
                "NVRM: Xid (PCI:0007:00:06): 31, {owner}channel 0x{chid:08x}, engine 0x00000000"
            )
            .into_bytes()
        };
        assert_eq!(
            lines,
            [
                line("pid=3730, name=cuda-soak-fault, ", 8),
                line("pid=3730, name=cuda-soak-fault, ", 8),
                line("", 9),
            ]
        );
    }

    fn zeroed_objects() -> std::boxed::Box<Objects> {
        let layout = core::alloc::Layout::new::<Objects>();
        // SAFETY: `Objects` documents "Valid all-zero" and contains only zero-valid primitives/arrays.
        unsafe {
            let ptr = std::alloc::alloc_zeroed(layout) as *mut Objects;
            assert!(!ptr.is_null());
            std::boxed::Box::from_raw(ptr)
        }
    }

    #[test]
    fn chan_mem_o1_index_and_hi_water_bounds_o6a() {
        let mut o = zeroed_objects();
        assert_eq!(o.chan_mem_count, 0);
        assert!(!o.chan_mem_may_exist(0xc1, 0x1001));
        assert!(o.find_channel_using_memory(0xc1, 0x1001).is_none());

        // Attach USERD and error notifier handles for a channel.
        o.chan[3].client = 0xc1;
        o.chan[3].handle = 0x5000;
        o.chan[3].parent = 0x6000;
        o.chan[3].userd_mem = 0x1001;
        o.chan[3].err_mem = 0x1002;
        o.note_chan_used(3);
        o.chan_mem_add(0xc1, 0x1001);
        o.chan_mem_add(0xc1, 0x1002);

        assert_eq!(o.chan_mem_count, 2);
        assert!(o.chan_mem_may_exist(0xc1, 0x1001));
        assert!(o.chan_mem_may_exist(0xc1, 0x1002));
        assert_eq!(
            o.find_channel_using_memory(0xc1, 0x1001),
            Some((0x5000, 0x6000))
        );
        assert_eq!(
            o.find_channel_using_memory(0xc1, 0x1002),
            Some((0x5000, 0x6000))
        );
        // Unattached allocations miss in O(1).
        assert!(o.find_channel_using_memory(0xc1, 0x9999).is_none());
        assert!(o.find_channel_using_memory(0xc2, 0x1001).is_none());

        // Detach and shrink back to empty.
        o.chan[3].handle = 0;
        o.chan_mem_remove(0xc1, 0x1001);
        o.chan_mem_remove(0xc1, 0x1002);
        o.shrink_chan_end();
        assert_eq!(o.chan_mem_count, 0);
        assert_eq!(o.chan_end, 0);
        assert!(!o.chan_mem_may_exist(0xc1, 0x1001));

        // Hi-water bounds for tsg, share, and vas grow and shrink accurately (including retained Vas).
        o.tsg[7].client = 0xc1;
        o.tsg[7].handle = 0x2007;
        o.note_tsg_used(7);
        assert_eq!(o.active_tsgs().len(), 8);
        assert_eq!(o.tsg(0xc1, 0x2007), Some(7));
        o.tsg[7].handle = 0;
        o.shrink_tsg_end();
        assert_eq!(o.active_tsgs().len(), 0);
        assert_eq!(o.tsg(0xc1, 0x2007), None);

        o.share[12].client = 0xc1;
        o.share[12].handle = 0x3012;
        o.note_share_used(12);
        assert_eq!(o.active_shares().len(), 13);
        assert_eq!(
            o.active_shares()
                .iter()
                .position(|s| s.client == 0xc1 && s.handle == 0x3012),
            Some(12)
        );
        o.share[12].handle = 0;
        o.shrink_share_end();
        assert_eq!(o.active_shares().len(), 0);

        o.vas[5].client = 0xc1;
        o.vas[5].handle = 0x4005;
        o.vas[5].retained = true;
        o.note_vas_used(5);
        assert_eq!(o.active_vas().len(), 6);
        assert!(o.has_vas_entry(0xc1, 0x4005));
        o.vas[5].handle = 0;
        // Retained slot must NOT be shrunk past until `retained` is cleared.
        o.shrink_vas_end();
        assert_eq!(o.active_vas().len(), 6);
        o.vas[5].retained = false;
        o.shrink_vas_end();
        assert_eq!(o.active_vas().len(), 0);
    }

    #[test]
    fn context_backing_quarantined_until_tlb_invalidation_succeeds() {
        let gpu_id = 0x0007_0007u32;
        let client = 0xc1e0_0007u32;
        let vas_handle = 0x90f1_0007u32;
        let tsg_handle = 0xa06c_0007u32;
        let chan_handle = 0xc56f_0007u32;

        crate::ga10x_gsp::with_test_enodev_transport(false, |gsp| {
            crate::ga10x::with_test_control_gpu(gpu_id, gsp, || {
                let g = crate::ga10x::get(gpu_id).unwrap();
                let mut bitmap = [0b111u64; 1];
                g.mem.test_set_pool(0x10_0000, 8, bitmap.as_mut_ptr());
                g.mem.int_used = 3 * 0x1000;

                let flcn_pa = 0x10_0000u64;
                let tsg_pa = 0x10_1000u64;
                let inst_pa = 0x10_2000u64;
                assert_eq!(bitmap[0], 0b111);

                let root = 0x20_0000u64;
                g.objs.vas[0] = Vas {
                    client,
                    parent: client,
                    handle: vas_handle,
                    gsp_handle: vas_handle,
                    retained: false,
                    root,
                    space_id: 0,
                };
                g.objs.note_vas_used(0);
                g.objs.chan[0].client = client;
                g.objs.chan[0].handle = chan_handle;
                g.objs.chan[0].vas = vas_handle;
                g.objs.chan[0].inst = inst_pa;
                g.objs.chan[0].flcn_ctx_pa = flcn_pa;
                g.objs.chan[0].flcn_ctx_va = 0x1_0000_0000;
                g.objs.chan[0].flcn_ctx_size = 0x1000;
                g.objs.note_chan_used(0);

                g.objs.tsg[0].client = client;
                g.objs.tsg[0].handle = tsg_handle;
                g.objs.tsg[0].ctx_promoted = true;
                g.objs.tsg[0].ctx[0] = tsg_pa;
                g.objs.tsg[0].ctx_size[0] = 0x1000;
                g.objs.tsg[0].ctx_map_root = root;
                g.objs.tsg[0].ctx_map_va[0] = 0x1_0001_0000;
                g.objs.tsg[0].ctx_map_len[0] = 0x1000;
                g.objs.note_tsg_used(0);

                // Keep VAS alive (different client) so only channel & TSG release run here.
                g.objs.vas[1] = Vas {
                    client: client + 1,
                    parent: client + 1,
                    handle: vas_handle,
                    gsp_handle: vas_handle,
                    retained: false,
                    root,
                    space_id: 0,
                };
                g.objs.note_vas_used(1);

                // Pre-reserve quarantine capacity for the 2 live mapped context backings so
                // teardown quarantine never requires heap growth.
                reserve_unretired_ctx(g, 0).unwrap();

                // First pass stops immediately after chan[0]'s missed TLB wait, bounding the
                // pass under `nv_rs_rmapi_lock` while keeping tsg[0] live & pinned for retry!
                TEST_TLB_INVAL_OK.with(|c| c.set(Some(false)));
                let retired = client_free_bounded(g, client, 500, Some(BOUNDED_FREE_TREE_NODES));
                assert!(
                    !retired,
                    "client must not report released while ctx TLB inval failed"
                );
                assert!(!g.objs.unretired_ctx_oom);
                assert_eq!(g.objs.unretired_ctx.len(), 1);
                assert_eq!(g.objs.tsg[0].handle, tsg_handle);
                assert!(is_vas_space_unretired(g, 0, 0));
                assert!(is_vas_space_unretired(g, root, 0));
                // Instance block (unmapped from GPU VA) was freed, while flcn_pa & tsg_pa stay owned.
                assert_eq!(bitmap[0], 0b011);

                // Second pass while invalidation still fails resumes at tsg[0], quarantines
                // tsg_pa as well, and keeps both context backings owned.
                assert!(!client_free_bounded(
                    g,
                    client,
                    500,
                    Some(BOUNDED_FREE_TREE_NODES)
                ));
                assert_eq!(g.objs.unretired_ctx.len(), 2);
                assert_eq!(g.objs.tsg[0].handle, 0);
                assert_eq!(bitmap[0], 0b011);

                // Once TLB invalidation succeeds, client_free_bounded finishes retiring both
                // quarantined context backings and frees them cleanly.
                TEST_TLB_INVAL_OK.with(|c| c.set(Some(true)));
                assert!(client_free_bounded(
                    g,
                    client,
                    500,
                    Some(BOUNDED_FREE_TREE_NODES)
                ));
                assert!(!is_vas_space_unretired(g, 0, 0));
                assert_eq!(bitmap[0], 0);
                TEST_TLB_INVAL_OK.with(|c| c.set(None));

                g.objs.unretired_ctx.clear_and_free();
                g.mem.test_set_pool(0, 0, core::ptr::null_mut());
            });
        });
    }

    #[test]
    fn root_zero_context_quarantine_does_not_confirm_unowned_vas_unmap() {
        let gpu_id = 0x0007_0017u32;
        let client = 0xc1e0_0017u32;
        let unowned_root = 0x2000_0000u64;
        let unowned_space_id = 77u64;

        crate::ga10x_gsp::with_test_enodev_transport(false, |gsp| {
            crate::ga10x::with_test_control_gpu(gpu_id, gsp, || {
                let g = crate::ga10x::get(gpu_id).unwrap();
                let mut bitmap = [0b1u64; 1];
                g.mem.test_set_pool(0x10_0000, 8, bitmap.as_mut_ptr());
                g.mem.int_used = 0x1000;

                // Quarantine a root-0 context backing (no `unretired_vas` entry for `unowned_root`).
                reserve_unretired_ctx(g, 1).unwrap();
                record_unretired_ctx(g, client, 0, 0x10_0000, 0x1000);
                assert!(has_unretired_ctx_for(g, unowned_root, 0));

                TEST_TLB_INVAL_OK.with(|c| c.set(Some(true)));
                TEST_TLB_INVAL_CALLS.with(|c| c.set(0));

                // Targeted retry and `ga10x_unmap_root` for an unowned `(root, space_id)` must
                // return `None` (which `unmap_space_checked` maps to `NOT_SUPPORTED`), never
                // `Some(true)` / `OK`, and must not spuriously drain the root-0 context backing.
                assert_eq!(retry_unretired_vas(g, unowned_root, unowned_space_id), None);
                assert_eq!(
                    crate::gsp_route::ga10x_unmap_root(
                        gpu_id,
                        unowned_root,
                        unowned_space_id,
                        0x1_0000_0000,
                        0x1000,
                        false,
                    ),
                    None
                );
                assert_eq!(TEST_TLB_INVAL_CALLS.with(|c| c.get()), 0);
                assert_eq!(bitmap[0], 0b1);

                // Even with `unretired_ctx_oom` or `unretired_vas_oom`, an unowned `(root, space_id)`
                // must still return `None` instead of falsely confirming retirement.
                g.objs.unretired_ctx_oom = true;
                g.objs.unretired_vas_oom = true;
                assert_eq!(retry_unretired_vas(g, unowned_root, unowned_space_id), None);
                assert_eq!(
                    crate::gsp_route::ga10x_unmap_root(
                        gpu_id,
                        unowned_root,
                        unowned_space_id,
                        0x1_0000_0000,
                        0x1000,
                        false,
                    ),
                    None
                );

                // Wildcard `(0, 0)` drain still invalidates and frees the quarantined root-0 backing.
                assert_eq!(retry_unretired_vas(g, 0, 0), Some(true));
                assert_eq!(bitmap[0], 0);
                assert!(!g.objs.unretired_ctx_oom);
                assert!(!g.objs.unretired_vas_oom);
                assert!(!is_vas_space_unretired(g, 0, 0));

                TEST_TLB_INVAL_OK.with(|c| c.set(None));
                TEST_TLB_INVAL_CALLS.with(|c| c.set(0));
                g.objs.unretired_ctx.clear_and_free();
                g.mem.test_set_pool(0, 0, core::ptr::null_mut());
            });
        });
    }

    #[test]
    fn promoted_tsg_ctx_quarantine_scoped_to_root_does_not_block_other_client_retired_vas() {
        let gpu_id = 0x0007_0018u32;
        let client_b = 0xc1e0_0018u32;
        let root_a = 0x2000_0000u64;
        let space_a = 88u64;
        let root_b = 0x3000_0000u64;
        let tsg_handle = 0xa06c_0018u32;

        crate::ga10x_gsp::with_test_enodev_transport(false, |gsp| {
            crate::ga10x::with_test_control_gpu(gpu_id, gsp, || {
                let g = crate::ga10x::get(gpu_id).unwrap();
                let mut bitmap = [0b1u64; 1];
                g.mem.test_set_pool(0x10_0000, 8, bitmap.as_mut_ptr());
                g.mem.int_used = 0x1000;
                let tsg_pa = 0x10_0000u64;

                // Client A's VA space has already retired cleanly.
                record_retired_vas(g, root_a, space_a);
                assert!(has_retired_vas(g, root_a, space_a));
                assert!(!crate::gsp_route::ga10x_space_active(
                    gpu_id, root_a, space_a
                ));

                // Client B owns a promoted TSG mapped into `root_b`.
                g.objs.tsg[0].client = client_b;
                g.objs.tsg[0].handle = tsg_handle;
                g.objs.tsg[0].ctx_promoted = true;
                g.objs.tsg[0].ctx[0] = tsg_pa;
                g.objs.tsg[0].ctx_size[0] = 0x1000;
                g.objs.tsg[0].ctx_map_root = root_b;
                g.objs.tsg[0].ctx_map_va[0] = 0x1_0001_0000;
                g.objs.tsg[0].ctx_map_len[0] = 0x1000;
                g.objs.note_tsg_used(0);
                reserve_unretired_ctx(g, 0).unwrap();

                // When client B's TSG release times out on TLB invalidation, the context backing
                // is quarantined under `root_b` (not wildcard `0`), so client A's retired VA space
                // remains inactive and eligible for DMA cleanup.
                TEST_TLB_INVAL_OK.with(|c| c.set(Some(false)));
                TEST_LAST_TLB_ROOT.with(|c| c.set(u64::MAX));
                assert!(!client_free_bounded(
                    g,
                    client_b,
                    500,
                    Some(BOUNDED_FREE_TREE_NODES)
                ));
                assert_eq!(TEST_LAST_TLB_ROOT.with(|c| c.get()), root_b);
                assert_eq!(g.objs.unretired_ctx.len(), 1);
                assert_eq!(g.objs.unretired_ctx.as_slice()[0].root, root_b);
                assert_eq!(bitmap[0], 0b1);

                assert!(has_retired_vas(g, root_a, space_a));
                assert!(!is_vas_space_unretired(g, root_a, space_a));
                assert!(!crate::gsp_route::ga10x_space_active(
                    gpu_id, root_a, space_a
                ));
                assert!(is_vas_space_unretired(g, root_b, 0));

                // Root-scoped retry for client B invalidates `root_b` and drains/frees B's backing.
                TEST_TLB_INVAL_OK.with(|c| c.set(Some(true)));
                TEST_LAST_TLB_ROOT.with(|c| c.set(u64::MAX));
                assert!(client_free_bounded(
                    g,
                    client_b,
                    500,
                    Some(BOUNDED_FREE_TREE_NODES)
                ));
                assert_eq!(TEST_LAST_TLB_ROOT.with(|c| c.get()), root_b);
                assert_eq!(bitmap[0], 0);
                assert!(!is_vas_space_unretired(g, root_b, 0));
                assert!(!is_vas_space_unretired(g, 0, 0));

                TEST_TLB_INVAL_OK.with(|c| c.set(None));
                TEST_LAST_TLB_ROOT.with(|c| c.set(0));
                g.objs.unretired_ctx.clear_and_free();
                g.mem.test_set_pool(0, 0, core::ptr::null_mut());
            });
        });
    }

    #[test]
    fn client_free_bounded_enforces_aggregate_time_budget_and_resumes_pinned_objs() {
        let gpu_id = 0x0007_0003u32;
        let client = 0xc1e0_0003u32;
        let vas_handle = 0x0003_0001u32;

        crate::ga10x_gsp::with_test_enodev_transport(false, |gsp| {
            crate::ga10x::with_test_control_gpu(gpu_id, gsp, || {
                let g = crate::ga10x::get(gpu_id).unwrap();
                let mut bitmap = [0b11_1111u64; 1];
                g.mem.test_set_pool(0x10_0000, 8, bitmap.as_mut_ptr());
                g.mem.int_used = 6 * 0x1000;

                let root = 0x20_0000u64;
                // Keep VAS owned by another client so channel release exercises TLB wait without
                // invoking BAR0 PRAMIN page-table walk in `free_space`.
                g.objs.vas[0] = Vas {
                    client,
                    parent: client,
                    handle: vas_handle,
                    gsp_handle: vas_handle,
                    retained: false,
                    root,
                    space_id: 0,
                };
                g.objs.vas[1] = Vas {
                    client: client + 1,
                    parent: client + 1,
                    handle: vas_handle,
                    gsp_handle: vas_handle,
                    retained: false,
                    root,
                    space_id: 0,
                };
                g.objs.note_vas_used(1);
                for idx in 0..3usize {
                    let ctx_pa = 0x10_0000u64 + ((idx * 2) as u64) * 0x1000;
                    let inst_pa = 0x10_0000u64 + ((idx * 2 + 1) as u64) * 0x1000;
                    g.objs.chan[idx].client = client;
                    g.objs.chan[idx].handle = 0x00c0_0001 + idx as u32;
                    g.objs.chan[idx].vas = vas_handle;
                    g.objs.chan[idx].inst = inst_pa;
                    g.objs.chan[idx].flcn_ctx_pa = ctx_pa;
                    g.objs.chan[idx].flcn_ctx_va = 0x1_0000_0000 + (idx as u64) * 0x1_0000;
                    g.objs.chan[idx].flcn_ctx_size = 0x1000;
                    g.objs.note_chan_used(idx);
                }
                assert_eq!(bitmap[0], 0b11_1111);

                // Simulate clock advancing past the 500 us aggregate pass budget after releasing
                // chan[0]: chan[1] and chan[2] (and their backing) must stay live & pinned until
                // the next retry tick.
                TEST_TLB_INVAL_OK.with(|c| c.set(Some(true)));
                let mut ticks = 0u64;
                let done_pass1 =
                    client_free_bounded_with(g, client, 500, Some(BOUNDED_FREE_TREE_NODES), || {
                        let t = ticks;
                        ticks = ticks.saturating_add(300_000); // +300 us per clock read
                        t
                    });
                assert!(
                    !done_pass1,
                    "exhausted aggregate budget must stop pass early"
                );
                assert_eq!(g.objs.chan[0].handle, 0);
                assert_ne!(
                    g.objs.chan[1].handle, 0,
                    "chan[1] must stay live & pinned for retry"
                );
                assert_ne!(
                    g.objs.chan[2].handle, 0,
                    "chan[2] must stay live & pinned for retry"
                );
                assert_eq!(
                    bitmap[0], 0b11_1100,
                    "only chan[0] backing should be freed on pass 1"
                );

                // Next pass with ample remaining budget finishes chan[1], chan[2], and vas[0].
                let done_pass2 =
                    client_free_bounded_with(g, client, 500, Some(BOUNDED_FREE_TREE_NODES), || {
                        1_000_000
                    });
                assert!(
                    done_pass2,
                    "small remaining client work must finish on next pass"
                );
                assert_eq!(g.objs.chan[1].handle, 0);
                assert_eq!(g.objs.chan[2].handle, 0);
                assert_eq!(g.objs.vas[0].handle, 0);
                assert_eq!(bitmap[0], 0);
                TEST_TLB_INVAL_OK.with(|c| c.set(None));

                g.mem.test_set_pool(0, 0, core::ptr::null_mut());
            });
        });
    }

    #[test]
    fn client_free_bounded_bounds_large_pt_walk_and_resumes_without_reinvalidation() {
        let gpu_id = 0x0007_0004u32;
        let client = 0xc1e0_0004u32;
        let vas_handle = 0x0004_0001u32;
        let space_id = 42u64;
        let v2_pde = |pa: u64| ((pa >> 12) << 8) | (1 << 1);

        crate::ga10x_gsp::with_test_enodev_transport(false, |gsp| {
            crate::ga10x::with_test_control_gpu(gpu_id, gsp, || {
                let g = crate::ga10x::get(gpu_id).unwrap();
                // 10 pages: 0=PD3 root, 1=PD2, 2=PD1, 3=PD0, 4..10=6 leaf PTs.
                let mut bitmap = [(1u64 << 10) - 1; 1];
                let base = 0x10_0000u64;
                g.mem.test_set_pool(base, 16, bitmap.as_mut_ptr());
                g.mem.int_used = 10 * 0x1000;
                g.mem.v3 = false;

                let root = base;
                let pd2 = base + 0x1000;
                let pd1 = base + 0x2000;
                let pd0 = base + 0x3000;
                TEST_PT_MEM.with(|m| m.borrow_mut().clear());
                pt_wr64(g, root, v2_pde(pd2));
                pt_wr64(g, pd2, v2_pde(pd1));
                pt_wr64(g, pd1, v2_pde(pd0));
                for k in 0..6u64 {
                    pt_wr64(g, pd0 + k * 16, v2_pde(base + (4 + k) * 0x1000));
                }

                g.objs.vas[0] = Vas {
                    client,
                    parent: client,
                    handle: vas_handle,
                    gsp_handle: vas_handle,
                    retained: false,
                    root,
                    space_id,
                };
                g.objs.note_vas_used(0);
                assert!(g.objs.unretired_vas.reserve(1));

                TEST_TLB_INVAL_OK.with(|c| c.set(Some(true)));
                TEST_TLB_INVAL_CALLS.with(|c| c.set(0));

                // Quota of 3 tables per pass: pass 1 invalidates TLB once, frees 3 leaf PTs,
                // zeroes their PDEs, and leaves `root` tracked in `unretired_vas` with
                // `tlb_invalidated = true`.
                assert!(!client_free_bounded_with(g, client, 500, Some(3), || {
                    1_000_000
                }));
                assert_eq!(TEST_TLB_INVAL_CALLS.with(|c| c.get()), 1);
                assert!(is_vas_space_unretired(g, root, space_id));
                assert!(!has_retired_vas(g, root, space_id));
                assert_eq!(g.mem.int_used, 7 * 0x1000);
                assert_eq!(
                    bitmap[0] & 1,
                    1,
                    "root must stay allocated until walk finishes"
                );

                // Pass 2 resumes directly from the remaining 3 leaf PTs WITHOUT re-invalidating
                // TLB, and stops before freeing PD0 (charging directory frees against quota!).
                assert!(!client_free_bounded_with(g, client, 500, Some(3), || {
                    2_000_000
                }));
                assert_eq!(
                    TEST_TLB_INVAL_CALLS.with(|c| c.get()),
                    1,
                    "resumed walk must not re-run TLB invalidation"
                );
                assert_eq!(
                    g.mem.int_used,
                    4 * 0x1000,
                    "directory free must respect remaining node quota (PD0..PD3 stay until next pass)"
                );
                assert!(is_vas_space_unretired(g, root, space_id));
                assert_eq!(
                    bitmap[0] & 1,
                    1,
                    "root still pinned while directories remain"
                );

                // Pass 3 finishes the remaining 4 directory tables (PD0..PD3) and frees `root`.
                assert!(client_free_bounded_with(g, client, 500, Some(4), || {
                    3_000_000
                }));
                assert_eq!(TEST_TLB_INVAL_CALLS.with(|c| c.get()), 1);
                assert!(!is_vas_space_unretired(g, root, space_id));
                assert!(has_retired_vas(g, root, space_id));
                assert_eq!(bitmap[0], 0);
                assert_eq!(g.mem.int_used, 0);

                // Large tree (21 tables > BOUNDED_FREE_TREE_NODES) with `node_quota: None`
                // (explicit synchronous RM_FREE) finishes in a single call once TLB invalidates.
                let mut big_bitmap = [(1u64 << 21) - 1; 1];
                g.mem.test_set_pool(base, 32, big_bitmap.as_mut_ptr());
                g.mem.int_used = 21 * 0x1000;
                TEST_PT_MEM.with(|m| m.borrow_mut().clear());
                pt_wr64(g, root, v2_pde(pd2));
                pt_wr64(g, pd2, v2_pde(pd1));
                pt_wr64(g, pd1, v2_pde(pd0));
                for k in 0..17u64 {
                    pt_wr64(g, pd0 + k * 16, v2_pde(base + (4 + k) * 0x1000));
                }
                g.objs.vas[0] = Vas {
                    client,
                    parent: client,
                    handle: vas_handle,
                    gsp_handle: vas_handle,
                    retained: false,
                    root,
                    space_id: space_id + 1,
                };
                g.objs.note_vas_used(0);
                assert!(client_free_bounded_with(g, client, 500, None, || 4_000_000));
                assert_eq!(big_bitmap[0], 0);
                assert_eq!(g.mem.int_used, 0);
                assert!(has_retired_vas(g, root, space_id + 1));

                // Small tree (<= BOUNDED_FREE_TREE_NODES) completes in a single bounded pass.
                bitmap[0] = 0b1_1111;
                g.mem.test_set_pool(base, 16, bitmap.as_mut_ptr());
                g.mem.int_used = 5 * 0x1000;
                TEST_PT_MEM.with(|m| m.borrow_mut().clear());
                pt_wr64(g, root, v2_pde(pd2));
                pt_wr64(g, pd2, v2_pde(pd1));
                pt_wr64(g, pd1, v2_pde(pd0));
                pt_wr64(g, pd0, v2_pde(base + 0x4000));
                g.objs.vas[0] = Vas {
                    client,
                    parent: client,
                    handle: vas_handle,
                    gsp_handle: vas_handle,
                    retained: false,
                    root,
                    space_id: space_id + 2,
                };
                g.objs.note_vas_used(0);
                assert!(client_free_bounded_with(
                    g,
                    client,
                    500,
                    Some(BOUNDED_FREE_TREE_NODES),
                    || 5_000_000,
                ));
                assert_eq!(bitmap[0], 0);
                assert_eq!(g.mem.int_used, 0);
                assert!(has_retired_vas(g, root, space_id + 2));

                TEST_PT_MEM.with(|m| m.borrow_mut().clear());
                TEST_TLB_INVAL_OK.with(|c| c.set(None));
                g.mem.test_set_pool(0, 0, core::ptr::null_mut());
            });
        });
    }

    #[test]
    fn client_free_quarantine_is_scoped_per_client_while_shared_and_oom_pin_all() {
        let gpu_id = 0x0007_0005u32;
        let client_a = 0xc1e0_0051u32;
        let client_b = 0xc1e0_0052u32;
        let v2_pde = |pa: u64| ((pa >> 12) << 8) | (1 << 1);

        crate::ga10x_gsp::with_test_enodev_transport(false, |gsp| {
            crate::ga10x::with_test_control_gpu(gpu_id, gsp, || {
                let g = crate::ga10x::get(gpu_id).unwrap();
                let mut bitmap = [0b11_1111u64; 1];
                let base = 0x10_0000u64;
                g.mem.test_set_pool(base, 16, bitmap.as_mut_ptr());
                g.mem.int_used = 6 * 0x1000;
                g.mem.v3 = false;

                let root_a = base;
                let root_b = base + 0x1000;
                let ctx_a = base + 0x2000;
                let shared_root = base + 0x3000;
                TEST_PT_MEM.with(|m| m.borrow_mut().clear());
                // client_a has a quarantined VAS and quarantined ctx backing; client_b has no
                // dependency on client_a.
                assert!(g.objs.unretired_vas.reserve(4));
                assert!(g.objs.unretired_ctx.reserve(2));
                record_unretired_vas_state(g, client_a, root_a, 101, false);
                record_unretired_ctx(g, client_a, root_a, ctx_a, 0x1000);

                // Even while TLB invalidation fails, unrelated client_b with its own empty VAS or
                // no local objects is NOT blocked by client_a's quarantine.
                TEST_TLB_INVAL_OK.with(|c| c.set(Some(false)));
                assert!(
                    !client_free_bounded_with(
                        g,
                        client_a,
                        500,
                        Some(BOUNDED_FREE_TREE_NODES),
                        || { 1_000_000 }
                    ),
                    "client_a must stay pinned while its own quarantined VAS/ctx fail TLB inval"
                );
                assert!(
                    client_free_bounded_with(
                        g,
                        client_b,
                        500,
                        Some(BOUNDED_FREE_TREE_NODES),
                        || { 1_000_000 }
                    ),
                    "unrelated client_b must complete without waiting on client_a's quarantine"
                );

                // Client B's own VAS succeeds independently once TLB inval works for B while A
                // still has a partially walked PT tree waiting in `unretired_vas`.
                TEST_TLB_INVAL_OK.with(|c| c.set(Some(true)));
                pt_wr64(g, root_b, v2_pde(base + 0x4000));
                g.objs.vas[0] = Vas {
                    client: client_b,
                    parent: client_b,
                    handle: 0x0005_0001,
                    gsp_handle: 0x0005_0001,
                    retained: false,
                    root: root_b,
                    space_id: 102,
                };
                g.objs.note_vas_used(0);
                assert!(client_free_bounded_with(
                    g,
                    client_b,
                    500,
                    Some(BOUNDED_FREE_TREE_NODES),
                    || 2_000_000
                ));
                assert!(has_retired_vas(g, root_b, 102));
                assert!(
                    is_vas_space_unretired_for(g, 0, 0, client_a),
                    "retiring client_b must leave client_a's quarantined VAS intact"
                );
                assert!(!is_vas_space_unretired_for(g, 0, 0, client_b));

                // An unowned/shared (`client == 0`) quarantined entry blocks every client until
                // TLB invalidation succeeds.
                record_unretired_vas_state(g, 0, shared_root, 103, false);
                TEST_TLB_INVAL_OK.with(|c| c.set(Some(false)));
                assert!(
                    !client_free_bounded_with(
                        g,
                        client_b,
                        500,
                        Some(BOUNDED_FREE_TREE_NODES),
                        || { 3_000_000 }
                    ),
                    "shared/unowned client==0 quarantine must pin client_b too"
                );

                // Once TLB invalidation recovers, client_a drains both its own and shared entries.
                TEST_TLB_INVAL_OK.with(|c| c.set(Some(true)));
                assert!(client_free_bounded_with(
                    g,
                    client_a,
                    500,
                    Some(BOUNDED_FREE_TREE_NODES),
                    || 4_000_000
                ));
                assert!(!is_vas_space_unretired(g, 0, 0));

                TEST_PT_MEM.with(|m| m.borrow_mut().clear());
                TEST_TLB_INVAL_OK.with(|c| c.set(None));
                g.objs.unretired_vas.clear_and_free();
                g.objs.unretired_ctx.clear_and_free();
                g.mem.test_set_pool(0, 0, core::ptr::null_mut());
            });
        });
    }

    #[test]
    fn shared_client_retire_budget_bounds_multiple_successful_roots_in_one_pass() {
        let gpu_id = 0x0007_0006u32;
        let client_a = 0xc1e0_0061u32;
        let client_b = 0xc1e0_0062u32;
        let client_c = 0xc1e0_0063u32;
        let v2_pde = |pa: u64| ((pa >> 12) << 8) | (1 << 1);

        crate::ga10x_gsp::with_test_enodev_transport(false, |gsp| {
            crate::ga10x::with_test_control_gpu(gpu_id, gsp, || {
                let g = crate::ga10x::get(gpu_id).unwrap();
                // 3 small 2-table trees (root + 1 PD2 each = 2 tables per client, 6 total).
                let mut bitmap = [(1u64 << 6) - 1; 1];
                let base = 0x10_0000u64;
                g.mem.test_set_pool(base, 16, bitmap.as_mut_ptr());
                g.mem.int_used = 6 * 0x1000;
                g.mem.v3 = false;
                TEST_PT_MEM.with(|m| m.borrow_mut().clear());

                for (idx, cl) in [client_a, client_b, client_c].into_iter().enumerate() {
                    let root = base + ((idx * 2) as u64) * 0x1000;
                    let child = root + 0x1000;
                    pt_wr64(g, root, v2_pde(child));
                    g.objs.vas[idx] = Vas {
                        client: cl,
                        parent: cl,
                        handle: 0x0006_0001 + idx as u32,
                        gsp_handle: 0x0006_0001 + idx as u32,
                        retained: false,
                        root,
                        space_id: 200 + idx as u64,
                    };
                    g.objs.note_vas_used(idx);
                }
                assert!(g.objs.unretired_vas.reserve(4));
                TEST_TLB_INVAL_OK.with(|c| c.set(Some(true)));

                // Shared budget of 4 tables total across the whole pass:
                // - client_a frees 2 tables -> succeeds (2 left)
                // - client_b frees 2 tables -> succeeds (0 left, budget now exhausted!)
                // - client_c must NOT get a fresh quota -> yields immediately with vas[2] intact.
                let mut pass_budget = ClientRetireBudget::new(500, Some(4));
                assert!(client_free_with_budget_using(
                    g,
                    client_a,
                    &mut pass_budget,
                    || 1_000_000
                ));
                assert_eq!(pass_budget.nodes_left(), Some(2));
                assert!(!pass_budget.is_exhausted());

                assert!(client_free_with_budget_using(
                    g,
                    client_b,
                    &mut pass_budget,
                    || 1_000_000
                ));
                assert_eq!(pass_budget.nodes_left(), Some(0));
                assert!(pass_budget.is_exhausted());

                assert!(
                    !client_free_with_budget_using(g, client_c, &mut pass_budget, || 1_000_000),
                    "exhausted shared budget must defer client_c to next tick"
                );
                assert_ne!(
                    g.objs.vas[2].handle, 0,
                    "client_c vas must remain untouched"
                );

                // Next tick with a fresh pass budget retires client_c cleanly.
                let mut pass2_budget = ClientRetireBudget::new(500, Some(4));
                assert!(client_free_with_budget_using(
                    g,
                    client_c,
                    &mut pass2_budget,
                    || 2_000_000
                ));
                assert_eq!(bitmap[0], 0);
                assert_eq!(g.mem.int_used, 0);

                TEST_PT_MEM.with(|m| m.borrow_mut().clear());
                TEST_TLB_INVAL_OK.with(|c| c.set(None));
                g.objs.unretired_vas.clear_and_free();
                g.mem.test_set_pool(0, 0, core::ptr::null_mut());
            });
        });
    }

    #[test]
    fn client_retire_budget_excludes_blocking_rpc_wait_before_and_between_retirements() {
        let gpu_id = 0x0007_0007u32;
        let client_a = 0xc1e0_0071u32;
        let client_b = 0xc1e0_0072u32;
        let client_c = 0xc1e0_0073u32;

        crate::ga10x_gsp::with_test_enodev_transport(false, |gsp| {
            crate::ga10x::with_test_control_gpu(gpu_id, gsp, || {
                let g = crate::ga10x::get(gpu_id).unwrap();
                let mut bitmap = [0b111u64; 1];
                let base = 0x10_0000u64;
                g.mem.test_set_pool(base, 8, bitmap.as_mut_ptr());
                g.mem.int_used = 3 * 0x1000;
                g.mem.v3 = false;
                TEST_PT_MEM.with(|m| m.borrow_mut().clear());

                for (idx, cl) in [client_a, client_b, client_c].into_iter().enumerate() {
                    let root = base + (idx as u64) * 0x1000;
                    g.objs.vas[idx] = Vas {
                        client: cl,
                        parent: cl,
                        handle: 0x0007_0001 + idx as u32,
                        gsp_handle: 0x0007_0001 + idx as u32,
                        retained: false,
                        root,
                        space_id: 300 + idx as u64,
                    };
                    g.objs.note_vas_used(idx);
                }
                assert!(g.objs.unretired_vas.reserve(4));
                TEST_TLB_INVAL_OK.with(|c| c.set(Some(true)));
                TEST_TLB_INVAL_CALLS.with(|c| c.set(0));
                TEST_LAST_TLB_DEADLINE.with(|c| c.set(0));

                // 200 ms shared local retirement budget (like `free_client_root_on_gpu` / `close`).
                // Simulate a 250 ms blocking `g.rm_free()` RPC before client_a's local teardown
                // starts at `t = 1_250_000_000`: local teardown must receive the full 200 ms
                // deadline (`1_450_000_000`), NOT an already-expired deadline from budget creation.
                let mut budget = ClientRetireBudget::new(200_000, Some(BOUNDED_FREE_TREE_NODES));
                assert!(!budget.is_exhausted());

                let mut clock_a = [
                    1_250_000_000u64,
                    1_250_000_000,
                    1_250_000_000,
                    1_300_000_000,
                ]
                .into_iter();
                assert!(client_free_with_budget_using(
                    g,
                    client_a,
                    &mut budget,
                    || { clock_a.next().unwrap_or(1_300_000_000) }
                ));
                assert_eq!(
                    TEST_LAST_TLB_DEADLINE.with(|c| c.get()),
                    1_450_000_000,
                    "first local teardown after a 250 ms RPC must get the full 200 ms deadline"
                );
                assert_eq!(budget.remaining_ns(), 150_000_000);
                assert!(!budget.is_exhausted());

                // Simulate a 400 ms blocking `g.rm_free()` RPC for client_b (`t` jumps to
                // `1_700_000_000`, well past client_a's `1_450_000_000` deadline): RPC wait must
                // NOT exhaust the local budget, and client_b receives the remaining 150 ms.
                assert!(!budget.is_exhausted());
                let mut clock_b = [
                    1_700_000_000u64,
                    1_700_000_000,
                    1_700_000_000,
                    1_850_000_000,
                ]
                .into_iter();
                assert!(client_free_with_budget_using(
                    g,
                    client_b,
                    &mut budget,
                    || { clock_b.next().unwrap_or(1_850_000_000) }
                ));
                assert_eq!(
                    TEST_LAST_TLB_DEADLINE.with(|c| c.get()),
                    1_850_000_000,
                    "subsequent root after a 400 ms RPC must receive the remaining 150 ms local budget"
                );
                assert_eq!(budget.remaining_ns(), 0);
                assert!(
                    budget.is_exhausted(),
                    "spending 50 ms + 150 ms of local teardown must exhaust the 200 ms pass budget"
                );

                // Client_c must be deferred once the 200 ms aggregate local budget is spent.
                let calls_before_c = TEST_TLB_INVAL_CALLS.with(|c| c.get());
                assert!(!client_free_with_budget_using(
                    g,
                    client_c,
                    &mut budget,
                    || 1_850_000_000
                ));
                assert_eq!(TEST_TLB_INVAL_CALLS.with(|c| c.get()), calls_before_c);
                assert_ne!(g.objs.vas[2].handle, 0);

                // A fresh pass retires client_c cleanly.
                let mut budget2 = ClientRetireBudget::new(200_000, None);
                assert!(client_free_with_budget_using(
                    g,
                    client_c,
                    &mut budget2,
                    || 2_000_000_000
                ));
                assert_eq!(TEST_LAST_TLB_DEADLINE.with(|c| c.get()), 2_200_000_000);
                assert_eq!(bitmap[0], 0);
                assert_eq!(g.mem.int_used, 0);

                TEST_PT_MEM.with(|m| m.borrow_mut().clear());
                TEST_TLB_INVAL_OK.with(|c| c.set(None));
                TEST_LAST_TLB_DEADLINE.with(|c| c.set(0));
                g.objs.unretired_vas.clear_and_free();
                g.mem.test_set_pool(0, 0, core::ptr::null_mut());
            });
        });
    }

    #[test]
    fn client_free_with_budget_charges_scan_time_even_without_local_objects() {
        let gpu_id = 0x0007_0008u32;
        let client_empty = 0xc1e0_0081u32;

        crate::ga10x_gsp::with_test_enodev_transport(false, |gsp| {
            crate::ga10x::with_test_control_gpu(gpu_id, gsp, || {
                let g = crate::ga10x::get(gpu_id).unwrap();
                // 500 us pass budget shared across device-only roots with zero local objects:
                // each scan advances the clock by 200 us, so after 3 scans the 500 us budget
                // must be exhausted even though no channel/TSG/VAS release ran.
                let mut budget = ClientRetireBudget::new(500, Some(BOUNDED_FREE_TREE_NODES));
                let mut now = 1_000_000u64;
                for expected_left in [300_000u64, 100_000, 0] {
                    let mut calls = 0u32;
                    assert!(client_free_with_budget_using(
                        g,
                        client_empty,
                        &mut budget,
                        || {
                            let t = now;
                            if calls == 0 {
                                now += 200_000;
                            }
                            calls += 1;
                            t
                        },
                    ));
                    assert_eq!(budget.remaining_ns(), expected_left);
                    assert_eq!(budget.is_exhausted(), expected_left == 0);
                }
            });
        });
    }

    #[test]
    fn fb_flush_bounded_charges_and_exhausts_shared_budget() {
        let mut budget = ClientRetireBudget::new(500, Some(BOUNDED_FREE_TREE_NODES));
        let now = core::cell::Cell::new(1_000_000u64);
        let mut seen_deadlines = [0u64; 3];
        let mut flush_calls = 0usize;

        // First flush succeeds after 150 us: deadline is start + 500 us, 350 us left.
        let ok1 = budget.fb_flush_bounded_using(
            || now.get(),
            |deadline| {
                seen_deadlines[flush_calls] = deadline;
                flush_calls += 1;
                now.set(now.get() + 150_000);
                true
            },
        );
        assert!(ok1);
        assert_eq!(seen_deadlines[0], 1_500_000);
        assert_eq!(budget.remaining_ns(), 350_000);
        assert!(!budget.is_exhausted());

        // Second flush times out: deadline uses remaining 350 us and exhausts the pass budget.
        let ok2 = budget.fb_flush_bounded_using(
            || now.get(),
            |deadline| {
                seen_deadlines[flush_calls] = deadline;
                flush_calls += 1;
                now.set(now.get() + 350_000);
                false
            },
        );
        assert!(!ok2);
        assert_eq!(seen_deadlines[1], 1_500_000);
        assert_eq!(budget.remaining_ns(), 0);
        assert!(budget.is_exhausted());

        // Third flush on the already-exhausted budget must not invoke flush_until at all.
        let ok3 = budget.fb_flush_bounded_using(
            || now.get(),
            |deadline| {
                seen_deadlines[flush_calls] = deadline;
                flush_calls += 1;
                true
            },
        );
        assert!(!ok3);
        assert_eq!(flush_calls, 2);
        assert!(budget.is_exhausted());
    }

    #[test]
    fn synchronous_client_retire_budget_keeps_per_op_tlb_waits_and_quarantines_on_timeout() {
        let gpu_id = 0x0007_0009u32;
        let client_a = 0xc1e0_0091u32;
        let client_b = 0xc1e0_0092u32;

        crate::ga10x_gsp::with_test_enodev_transport(false, |gsp| {
            crate::ga10x::with_test_control_gpu(gpu_id, gsp, || {
                let g = crate::ga10x::get(gpu_id).unwrap();
                let mut bitmap = [0b11u64; 1];
                let base = 0x10_0000u64;
                g.mem.test_set_pool(base, 8, bitmap.as_mut_ptr());
                g.mem.int_used = 2 * 0x1000;
                g.mem.v3 = false;
                TEST_PT_MEM.with(|m| m.borrow_mut().clear());

                for (idx, cl) in [client_a, client_b].into_iter().enumerate() {
                    g.objs.vas[idx] = Vas {
                        client: cl,
                        parent: cl,
                        handle: 0x0009_0001 + idx as u32,
                        gsp_handle: 0x0009_0001 + idx as u32,
                        retained: false,
                        root: base + (idx as u64) * 0x1000,
                        space_id: 400 + idx as u64,
                    };
                    g.objs.note_vas_used(idx);
                }
                assert!(g.objs.unretired_vas.reserve(4));
                TEST_TLB_INVAL_OK.with(|c| c.set(Some(true)));
                TEST_LAST_TLB_DEADLINE.with(|c| c.set(0));

                // Synchronous root FREE preserves per-operation 200 ms TLB waits (`None` ->
                // `u64::MAX` sentinel in the test hook) instead of sharing one shared deadline.
                let mut sync_budget = ClientRetireBudget::new_synchronous();
                assert!(client_free_with_budget_using(
                    g,
                    client_a,
                    &mut sync_budget,
                    || 1_000_000_000
                ));
                assert_eq!(
                    TEST_LAST_TLB_DEADLINE.with(|c| c.get()),
                    u64::MAX,
                    "synchronous root FREE must invoke per-operation TLB invalidation"
                );
                assert!(!sync_budget.is_exhausted());

                // A genuine TLB invalidation failure on synchronous FREE still quarantines backing.
                TEST_TLB_INVAL_OK.with(|c| c.set(Some(false)));
                assert!(!client_free_with_budget_using(
                    g,
                    client_b,
                    &mut sync_budget,
                    || 2_000_000_000
                ));
                assert_eq!(TEST_LAST_TLB_DEADLINE.with(|c| c.get()), u64::MAX);
                assert_ne!(
                    bitmap[0] & 0b10,
                    0,
                    "failed TLB invalidation on synchronous FREE must keep backing quarantined"
                );
                assert!(is_vas_space_unretired(g, base + 0x1000, 401));

                TEST_PT_MEM.with(|m| m.borrow_mut().clear());
                TEST_TLB_INVAL_OK.with(|c| c.set(None));
                TEST_LAST_TLB_DEADLINE.with(|c| c.set(0));
                g.objs.unretired_vas.clear_and_free();
                g.mem.test_set_pool(0, 0, core::ptr::null_mut());
            });
        });
    }

    #[test]
    fn bounded_chan_and_tsg_ctx_unmap_stops_at_deadline_and_gates_flush_and_free() {
        let gpu_id = 0x0007_000au32;
        let client = 0xc1e0_000au32;
        let vas_handle = 0x000a_0001u32;
        let root = 0x20_0000u64;

        crate::ga10x_gsp::with_test_enodev_transport(false, |gsp| {
            crate::ga10x::with_test_control_gpu(gpu_id, gsp, || {
                let g = crate::ga10x::get(gpu_id).unwrap();
                // 8 pages: 0..4 = chan flcn_ctx (16 KiB), 4 = chan inst, 5..7 = tsg ctx[0] (8 KiB),
                // 7 = tsg ctx[1] (4 KiB).
                let base = 0x10_0000u64;
                let mut bitmap = [(1u64 << 8) - 1; 1];
                g.mem.test_set_pool(base, 8, bitmap.as_mut_ptr());
                g.mem.int_used = 8 * 0x1000;

                // Keep VAS alive under another client so only channel & TSG teardown runs.
                g.objs.vas[0] = Vas {
                    client,
                    parent: client,
                    handle: vas_handle,
                    gsp_handle: vas_handle,
                    retained: false,
                    root,
                    space_id: 0,
                };
                g.objs.vas[1] = Vas {
                    client: client + 1,
                    parent: client + 1,
                    handle: vas_handle,
                    gsp_handle: vas_handle,
                    retained: false,
                    root,
                    space_id: 0,
                };
                g.objs.note_vas_used(1);

                g.objs.chan[0].client = client;
                g.objs.chan[0].handle = 0x00c0_a001;
                g.objs.chan[0].vas = vas_handle;
                g.objs.chan[0].inst = base + 4 * 0x1000;
                g.objs.chan[0].flcn_ctx_pa = base;
                g.objs.chan[0].flcn_ctx_va = 0x1_0000_0000;
                g.objs.chan[0].flcn_ctx_size = 4 * 0x1000;
                g.objs.chan[0].flcn_ctx_unmapped = 0;
                g.objs.note_chan_used(0);

                g.objs.tsg[0].client = client;
                g.objs.tsg[0].handle = 0x00a0_a001;
                g.objs.tsg[0].ctx_promoted = true;
                g.objs.tsg[0].ctx[0] = base + 5 * 0x1000;
                g.objs.tsg[0].ctx_size[0] = 2 * 0x1000;
                g.objs.tsg[0].ctx[1] = base + 7 * 0x1000;
                g.objs.tsg[0].ctx_size[1] = 0x1000;
                g.objs.tsg[0].ctx_map_root = root;
                g.objs.tsg[0].ctx_map_va[0] = 0x2_0000_0000;
                g.objs.tsg[0].ctx_map_len[0] = 2 * 0x1000;
                g.objs.tsg[0].ctx_map_va[1] = 0x2_0001_0000;
                g.objs.tsg[0].ctx_map_len[1] = 0x1000;
                g.objs.tsg[0].ctx_unmapped = [0; 3];
                g.objs.note_tsg_used(0);
                reserve_unretired_ctx(g, 0).unwrap();

                TEST_TLB_INVAL_OK.with(|c| c.set(Some(true)));
                TEST_TLB_INVAL_CALLS.with(|c| c.set(0));
                TEST_CTX_UNMAP_CALLS.with(|c| c.set(0));
                TEST_CTX_UNMAP_VAS.with(|v| v.borrow_mut().clear());
                TEST_RECORD_CTX_UNMAP_VAS.with(|f| f.set(true));

                // Pass 1 (budget 500 us): clock reads are call_start=0, can_start=200 us,
                // page1 check=400 us (<500 us -> unmaps page 1), page2 check=600 us (>=500 us -> stops).
                let mut t = 0u64;
                let done1 =
                    client_free_bounded_with(g, client, 500, Some(BOUNDED_FREE_TREE_NODES), || {
                        let cur = t;
                        t += 200_000;
                        cur
                    });
                assert!(!done1, "chan unmap must stop at pass deadline");
                assert_eq!(
                    g.objs.chan[0].handle, 0x00c0_a001,
                    "chan stays live until unmap completes"
                );
                assert_eq!(g.objs.chan[0].flcn_ctx_unmapped, 2 * 0x1000);
                assert_eq!(
                    TEST_TLB_INVAL_CALLS.with(|c| c.get()),
                    0,
                    "TLB flush must stay gated on unmap completion"
                );
                assert_eq!(
                    bitmap[0],
                    (1u64 << 8) - 1,
                    "no backing freed before unmap + flush"
                );
                assert_eq!(
                    TEST_CTX_UNMAP_VAS.with(|v| v.borrow().clone()),
                    std::vec![0x1_0000_0000, 0x1_0000_1000]
                );

                // Pass 2 (budget 500 us, +200 us/read): finishes chan pages 2..4, flushes & frees chan,
                // then stops before TSG (call_start=0, can_start=200 us, page3 check=400 us, tsg can_start=600 us).
                t = 0;
                TEST_CTX_UNMAP_VAS.with(|v| v.borrow_mut().clear());
                let done2 =
                    client_free_bounded_with(g, client, 500, Some(BOUNDED_FREE_TREE_NODES), || {
                        let cur = t;
                        t += 200_000;
                        cur
                    });
                assert!(!done2);
                assert_eq!(
                    g.objs.chan[0].handle, 0,
                    "chan retires once remaining pages unmap"
                );
                assert_eq!(TEST_TLB_INVAL_CALLS.with(|c| c.get()), 1);
                assert_eq!(bitmap[0], 0b1110_0000, "only chan flcn_ctx + inst freed");
                assert_eq!(
                    TEST_CTX_UNMAP_VAS.with(|v| v.borrow().clone()),
                    std::vec![0x1_0000_2000, 0x1_0000_3000],
                    "resume must not re-unmap pages already cleared on pass 1"
                );

                // Pass 3 (zero-us budget): TSG makes forward progress on ctx[0] page 0 (and stops
                // before page 1), without flushing or freeing ctx[0]/ctx[1].
                TEST_CTX_UNMAP_VAS.with(|v| v.borrow_mut().clear());
                let done3 =
                    client_free_bounded_with(g, client, 0, Some(BOUNDED_FREE_TREE_NODES), || {
                        1_000_000
                    });
                assert!(!done3);
                assert_eq!(g.objs.tsg[0].handle, 0x00a0_a001);
                assert_eq!(g.objs.tsg[0].ctx_unmapped, [0x1000, 0, 0]);
                assert_eq!(TEST_TLB_INVAL_CALLS.with(|c| c.get()), 1);
                assert_eq!(bitmap[0], 0b1110_0000);
                assert_eq!(
                    TEST_CTX_UNMAP_VAS.with(|v| v.borrow().clone()),
                    std::vec![0x2_0000_0000]
                );

                // Pass 4 (budget 500 us, +300 us/read): finishes ctx[0] page 1 (can_start=300 us),
                // stops before ctx[1] page 0 (600 us >= 500 us) — ctx[0] still must NOT be freed yet!
                t = 0;
                TEST_CTX_UNMAP_VAS.with(|v| v.borrow_mut().clear());
                let done4 =
                    client_free_bounded_with(g, client, 500, Some(BOUNDED_FREE_TREE_NODES), || {
                        let cur = t;
                        t += 300_000;
                        cur
                    });
                assert!(!done4);
                assert_eq!(g.objs.tsg[0].handle, 0x00a0_a001);
                assert_eq!(g.objs.tsg[0].ctx_unmapped, [2 * 0x1000, 0, 0]);
                assert_eq!(TEST_TLB_INVAL_CALLS.with(|c| c.get()), 1);
                assert_eq!(
                    bitmap[0], 0b1110_0000,
                    "ctx[0] must stay allocated until all TSG buffers unmap + flush"
                );
                assert_eq!(
                    TEST_CTX_UNMAP_VAS.with(|v| v.borrow().clone()),
                    std::vec![0x2_0000_1000]
                );

                // Pass 5: finishes ctx[1] page 0, then TLB flush fails — BOTH ctx[0] (finished on
                // pass 4) and ctx[1] must be quarantined in unretired_ctx rather than freed early!
                TEST_TLB_INVAL_OK.with(|c| c.set(Some(false)));
                TEST_CTX_UNMAP_VAS.with(|v| v.borrow_mut().clear());
                let done5 =
                    client_free_bounded_with(g, client, 500, Some(BOUNDED_FREE_TREE_NODES), || {
                        1_000_000
                    });
                assert!(!done5);
                assert_eq!(g.objs.tsg[0].handle, 0);
                assert_eq!(TEST_TLB_INVAL_CALLS.with(|c| c.get()), 2);
                assert_eq!(
                    TEST_CTX_UNMAP_VAS.with(|v| v.borrow().clone()),
                    std::vec![0x2_0001_0000]
                );
                assert_eq!(
                    bitmap[0], 0b1110_0000,
                    "failed flush must quarantine both ctx[0] and ctx[1]"
                );
                assert_eq!(g.objs.unretired_ctx.len(), 2);

                // Pass 6: TLB flush succeeds -> quarantined ctx[0], ctx[1], and vas[0] retire cleanly.
                TEST_TLB_INVAL_OK.with(|c| c.set(Some(true)));
                let done6 =
                    client_free_bounded_with(g, client, 500, Some(BOUNDED_FREE_TREE_NODES), || {
                        2_000_000
                    });
                assert!(done6);
                assert_eq!(g.objs.vas[0].handle, 0);
                assert_eq!(bitmap[0], 0);
                assert!(g.objs.unretired_ctx.is_empty());

                TEST_RECORD_CTX_UNMAP_VAS.with(|f| f.set(false));
                TEST_CTX_UNMAP_VAS.with(|v| v.borrow_mut().clear());
                TEST_CTX_UNMAP_CALLS.with(|c| c.set(0));
                TEST_TLB_INVAL_OK.with(|c| c.set(None));
                TEST_TLB_INVAL_CALLS.with(|c| c.set(0));
                g.objs.unretired_ctx.clear_and_free();
                g.mem.test_set_pool(0, 0, core::ptr::null_mut());
            });
        });
    }

    #[test]
    fn set_error_notifier_notifies_ctxdma_per_successful_write_only() {
        crate::ga10x_gsp::with_test_enodev_transport(false, |gsp| {
            crate::ga10x::with_test_control_gpu(1, gsp, || {
                let g = crate::ga10x::get(1).unwrap();
                let client = 0xc1d0_0001;
                let tsg = 0xa06c_0001;
                g.objs.tsg[0].client = client;
                g.objs.tsg[0].handle = tsg;
                g.objs.tsg[0].engine = 1;
                g.objs.note_tsg_used(0);

                // Populate channels out of slot order to verify alloc_seq traversal and ContextDma notification.
                for (slot, handle, err_mem, err_ctxdma, alloc_seq, host_retired) in [
                    (2usize, 0xc36f_0001u32, 0x3001u32, 0x2001u32, 10u64, false),
                    (0, 0xc36f_0002, 0x3002, 0x2002, 20, false),
                    // Direct memory hObjectError (no ContextDma) succeeds without a ContextDma event.
                    (1, 0xc36f_0003, 0x3003, 0, 30, false),
                    // Host-retired sibling is skipped in TSG fan-out.
                    (3, 0xc36f_0004, 0x3004, 0x2004, 15, true),
                ] {
                    g.objs.chan[slot].client = client;
                    g.objs.chan[slot].handle = handle;
                    g.objs.chan[slot].parent = tsg;
                    g.objs.chan[slot].tsg = tsg;
                    g.objs.chan[slot].err_mem = err_mem;
                    g.objs.chan[slot].err_ctxdma = err_ctxdma;
                    g.objs.chan[slot].err_size = 64;
                    g.objs.chan[slot].alloc_seq = alloc_seq;
                    g.objs.chan[slot].host_retired = host_retired;
                    g.objs.note_chan_used(slot);
                }

                let mut notified = std::vec::Vec::new();
                let mut ts_samples = 0u64;
                let mut seen_ts = std::vec::Vec::new();
                let st = set_error_notifier_with(
                    g,
                    client,
                    0xc36f_0001,
                    true,
                    |_| {
                        ts_samples += 1;
                        0x1000_0000_0000_0000 + ts_samples
                    },
                    |_, _, rec| {
                        let hi = u64::from(fw::rd32(rec, 0).unwrap());
                        let lo = u64::from(fw::rd32(rec, 4).unwrap());
                        seen_ts.push((hi << 32) | lo);
                        0
                    },
                    |_, ctxdma, _| {
                        notified.push(ctxdma);
                        0
                    },
                );
                assert_eq!(st, 0);
                assert_eq!(notified, std::vec![0x2001, 0x2002]);
                assert_eq!(
                    seen_ts,
                    std::vec![
                        0x1000_0000_0000_0001,
                        0x1000_0000_0000_0002,
                        0x1000_0000_0000_0003,
                    ],
                    "each live TSG member must sample ptimer independently"
                );

                // Failed write on single channel does not notify and samples ptimer exactly once.
                let mut single_fail = std::vec::Vec::new();
                let mut single_samples = 0u64;
                let st = set_error_notifier_with(
                    g,
                    client,
                    0xc36f_0001,
                    false,
                    |_| {
                        single_samples += 1;
                        single_samples
                    },
                    |_, _, _| ST_OBJECT_NOT_FOUND,
                    |_, ctxdma, _| {
                        single_fail.push(ctxdma);
                        0
                    },
                );
                assert_eq!(st, ST_OBJECT_NOT_FOUND);
                assert_eq!(single_samples, 1);
                assert!(single_fail.is_empty());

                // Mid-TSG write failure stops and skips notification for the failing channel, while
                // keeping notification for earlier channels whose notifier write succeeded.
                let mut partial = std::vec::Vec::new();
                let st = set_error_notifier_with(
                    g,
                    client,
                    0xc36f_0001,
                    true,
                    |_| 1,
                    |_, ch, _| {
                        if ch.handle == 0xc36f_0002 {
                            ST_OBJECT_NOT_FOUND
                        } else {
                            0
                        }
                    },
                    |_, ctxdma, _| {
                        partial.push(ctxdma);
                        0
                    },
                );
                assert_eq!(st, ST_OBJECT_NOT_FOUND);
                assert_eq!(partial, std::vec![0x2001]);

                // Earlier listener-delivery failure must be preserved if a later TSG member's write
                // fails, while still stopping traversal at the failing member.
                let mut written_before_stop = std::vec::Vec::new();
                let st = set_error_notifier_with(
                    g,
                    client,
                    0xc36f_0001,
                    true,
                    |_| 1,
                    |_, ch, _| {
                        written_before_stop.push(ch.handle);
                        if ch.handle == 0xc36f_0002 {
                            ST_OBJECT_NOT_FOUND
                        } else {
                            0
                        }
                    },
                    |_, ctxdma, _| if ctxdma == 0x2001 { 0x51 } else { 0 },
                );
                assert_eq!(
                    st, 0x51,
                    "first nonzero failure (earlier notify_err) must not be hidden by later write failure"
                );
                assert_eq!(written_before_stop, std::vec![0xc36f_0001, 0xc36f_0002]);

                // Listener-delivery failure on an earlier TSG member must NOT halt notifier writes
                // or notifications for subsequent valid TSG members; returns the first delivery
                // error after completing traversal.
                let mut written = std::vec::Vec::new();
                let mut delivered = std::vec::Vec::new();
                let st = set_error_notifier_with(
                    g,
                    client,
                    0xc36f_0001,
                    true,
                    |_| 1,
                    |_, ch, _| {
                        written.push(ch.handle);
                        0
                    },
                    |_, ctxdma, _| {
                        delivered.push(ctxdma);
                        if ctxdma == 0x2001 {
                            0x51
                        } else {
                            0
                        }
                    },
                );
                assert_eq!(st, 0x51);
                assert_eq!(written, std::vec![0xc36f_0001, 0xc36f_0002, 0xc36f_0003]);
                assert_eq!(delivered, std::vec![0x2001, 0x2002]);

                // Host-retired channel must be rejected by token and notifier-index controls.
                assert_eq!(
                    set_work_submit_token_notif_index(g, client, 0xc36f_0004, 2),
                    ST_OBJECT_NOT_FOUND
                );
                assert_eq!(
                    work_submit_token(g, client, 0xc36f_0004),
                    Err(ST_OBJECT_NOT_FOUND)
                );
            });
        });
    }

    #[test]
    fn tsg_alloc_clears_client_internal_flags_and_notifier_handles_on_620_params() {
        use nv_rs_core::gpu::gsp_rpc::{RM_ALLOC_HEADER_BYTES as H, RM_CONTROL_HEADER_BYTES as CH};
        const TSG_INTERNAL_FLAGS_TSG_ID_VALID: u32 = 1 << 16;

        let gpu_id = 0x0007_0062u32;
        let client = 0xc1d0_0062u32;
        let device = 0xde00_0062u32;
        let tsg = 0xa06c_0062u32;

        // Reply 0: `NV2080_CTRL_CMD_CE_GET_FAULT_METHOD_BUFFER_SIZE` (0x2080_2a08) -> size 0x1000.
        let mut ctrl_reply = [0u8; CH + 4];
        fw::wr32(&mut ctrl_reply, 8, 0x2080_2a08).unwrap();
        fw::wr32(&mut ctrl_reply, 12, 0).unwrap();
        fw::wr32(&mut ctrl_reply, 16, 4).unwrap();
        fw::wr32(&mut ctrl_reply, CH, 0x1000).unwrap();

        // Reply 1: `GSP_RM_ALLOC` for 0xa06c (non-zero status stops before SysPool alloc while
        // still letting us verify the exact sanitized wire payload placed in cmdq page 1).
        let mut alloc_reply = [0u8; H];
        fw::wr32(&mut alloc_reply, 16, ST_INSUFFICIENT_RESOURCES).unwrap();

        let (st, sent) = crate::ga10x_gsp::with_test_rm_replies(
            &[
                (fw::function::GSP_RM_CONTROL, &ctrl_reply),
                (fw::function::GSP_RM_ALLOC, &alloc_reply),
            ],
            |gsp| {
                let st = crate::ga10x::with_test_control_gpu(gpu_id, gsp, || {
                    let g = crate::ga10x::get(gpu_id).unwrap();
                    let mut params = [0u8; TSG_ALLOC_PARAMS_620];
                    fw::wr32(&mut params, 0, 0xdead_0001).unwrap(); // hObjectError
                    fw::wr32(&mut params, 4, 0xdead_0002).unwrap(); // hObjectEccError
                    fw::wr32(&mut params, 8, 0x5c00_0001).unwrap(); // hVASpace
                    fw::wr32(&mut params, 12, 0x0b).unwrap(); // engineType COPY2
                                                              // Client-supplied forged internalFlags: TSG_ID=1 | TSG_ID_VALID | GSP_OWNED
                    fw::wr32(
                        &mut params,
                        TSG_INTERNAL_FLAGS_OFFSET,
                        1 | TSG_INTERNAL_FLAGS_TSG_ID_VALID | (1 << 17),
                    )
                    .unwrap();
                    tsg_alloc(g, client, device, tsg, &mut params)
                });
                (st, gsp.test_cmdq_payload(1, H + TSG_ALLOC_PARAMS_620))
            },
        );
        assert_eq!(st, Ok(ST_INSUFFICIENT_RESOURCES));
        assert_eq!(fw::rd32(&sent, 0).unwrap(), client);
        assert_eq!(fw::rd32(&sent, 4).unwrap(), device);
        assert_eq!(fw::rd32(&sent, 8).unwrap(), tsg);
        assert_eq!(fw::rd32(&sent, 12).unwrap(), 0xa06c);

        let wire = &sent[H..H + TSG_ALLOC_PARAMS_620];
        assert_eq!(fw::rd32(wire, 0).unwrap(), 0);
        assert_eq!(fw::rd32(wire, 4).unwrap(), 0);
        assert_eq!(fw::rd32(wire, 8).unwrap(), 0x5c00_0001);
        assert_eq!(fw::rd32(wire, 12).unwrap(), 0x0b);
        assert_eq!(
            fw::rd32(wire, TSG_INTERNAL_FLAGS_OFFSET).unwrap(),
            0,
            "client internalFlags must be cleared per kernel_channel_group_api.c:125"
        );
    }

    #[test]
    fn golden_release_frees_reserved_kernel_chid_after_held_golden_client() {
        let gpu_id = 0x0007_0063u32;
        crate::ga10x_gsp::with_test_enodev_transport(false, |gsp| {
            crate::ga10x::with_test_control_gpu(gpu_id, gsp, || {
                let g = crate::ga10x::get(gpu_id).unwrap();
                let chid = g.objs.free_chid(1).filter(|&c| c < CHID_MIN).unwrap();
                assert_eq!(chid, 1);
                g.objs.chid_set(chid, true);
                let held = GoldenTemps {
                    held: true,
                    chid: chid as u32,
                    vid: [0; 4],
                    vid_size: [0; 4],
                    mthd: 0,
                    mthd_size: 0,
                };
                // While golden holds ChID 1, kernel_chid must skip it so ga10x_kchan cannot collide.
                assert_eq!(
                    nv_rs_core::gpu::kchan::kernel_chid(|c| g.objs.chid_used(c as usize)),
                    Some(2)
                );
                golden_release(g, held);
                assert!(!g.objs.chid_used(1));
                assert_eq!(
                    nv_rs_core::gpu::kchan::kernel_chid(|c| g.objs.chid_used(c as usize)),
                    Some(1)
                );
            });
        });
    }

    #[test]
    fn golden_retry_releases_held_chid_on_object_not_found() {
        let gpu_id = 0x0007_0064u32;
        let mut free_reply = [0u8; 16];
        fw::wr32(&mut free_reply, 12, ST_OBJECT_NOT_FOUND).unwrap();

        let (res, held_after, chid_used_after) =
            crate::ga10x_gsp::with_test_rm_replies(&[(fw::function::FREE, &free_reply)], |gsp| {
                crate::ga10x::with_test_control_gpu(gpu_id, gsp, || {
                    let g = crate::ga10x::get(gpu_id).unwrap();
                    g.objs.chid_set(1, true);
                    g.golden_done = true;
                    g.golden_held = GoldenTemps {
                        held: true,
                        chid: 1,
                        vid: [0; 4],
                        vid_size: [0; 4],
                        mthd: 0,
                        mthd_size: 0,
                    };
                    let res = golden(g);
                    (res, g.golden_held.held, g.objs.chid_used(1))
                })
            });
        assert_eq!(res, Ok(()));
        assert!(!held_after);
        assert!(!chid_used_after);
    }

    #[test]
    fn vas_release_retires_unretired_ctx_for_same_root_and_retry_keeps_ctx_scoped() {
        let gpu_id = 0x0007_0065u32;
        let client_a = 0xc1e0_0061u32;
        let client_b = 0xc1e0_0062u32;

        crate::ga10x_gsp::with_test_enodev_transport(false, |gsp| {
            crate::ga10x::with_test_control_gpu(gpu_id, gsp, || {
                let g = crate::ga10x::get(gpu_id).unwrap();
                let mut bitmap = [0b11_1111u64; 1];
                let base = 0x20_0000u64;
                g.mem.test_set_pool(base, 16, bitmap.as_mut_ptr());
                g.mem.int_used = 6 * 0x1000;
                g.mem.v3 = false;
                TEST_PT_MEM.with(|m| m.borrow_mut().clear());

                // 1. Releasing the last VAS alias for `root0` after successful TLB invalidation
                //    retires already-unmapped `unretired_ctx` entries bound to `root0` so the
                //    space no longer reports active.
                let root0 = base;
                let ctx0 = base + 0x1000;
                assert!(g.objs.unretired_ctx.reserve(4));
                record_unretired_ctx(g, client_a, root0, ctx0, 0x1000);
                g.objs.vas[0] = Vas {
                    client: client_a,
                    parent: client_a,
                    handle: 0x0009_0001,
                    gsp_handle: 0x0009_0001,
                    retained: false,
                    root: root0,
                    space_id: 501,
                };
                g.objs.note_vas_used(0);
                TEST_TLB_INVAL_OK.with(|c| c.set(Some(true)));
                vas_release(g, 0);
                assert!(!is_vas_space_unretired(g, root0, 501));
                assert_eq!(bitmap[0] & 0b11, 0, "root0 and ctx0 must both be freed");

                // 2. When client_a has pending contexts under two roots, its retry performs a
                //    global TLB invalidation, reclaims ONLY client_a's backings, and marks
                //    client_b's context `tlb_invalidated = true` without reclaiming B's backing
                //    (so B's later retry reclaims it without another TLB invalidation).
                let ctx_a1 = base + 0x2000;
                let ctx_a2 = base + 0x3000;
                let ctx_b = base + 0x4000;
                record_unretired_ctx(g, client_a, base + 0x10000, ctx_a1, 0x1000);
                record_unretired_ctx(g, client_a, base + 0x20000, ctx_a2, 0x1000);
                record_unretired_ctx(g, client_b, base + 0x30000, ctx_b, 0x1000);
                TEST_TLB_INVAL_CALLS.with(|c| c.set(0));
                assert_eq!(
                    retry_unretired_vas_until(g, 0, 0, client_a, None, None, &mut || 0),
                    Some(true)
                );
                assert_eq!(TEST_TLB_INVAL_CALLS.with(|c| c.get()), 1);
                assert_eq!(bitmap[0] & (1 << 2), 0, "ctx_a1 freed");
                assert_eq!(bitmap[0] & (1 << 3), 0, "ctx_a2 freed");
                assert_ne!(
                    bitmap[0] & (1 << 4),
                    0,
                    "ctx_b must stay unfreed during client_a retry"
                );
                assert!(has_unretired_ctx_for(g, 0, client_b));

                // Client B's retry reclaims its already-invalidated backing with 0 extra TLB flushes.
                assert_eq!(
                    retry_unretired_vas_until(g, 0, 0, client_b, None, None, &mut || 0),
                    Some(true)
                );
                assert_eq!(TEST_TLB_INVAL_CALLS.with(|c| c.get()), 1);
                assert_eq!(bitmap[0] & (1 << 4), 0, "ctx_b freed on client_b retry");
                assert!(!has_unretired_ctx_for(g, 0, 0));

                TEST_PT_MEM.with(|m| m.borrow_mut().clear());
                TEST_TLB_INVAL_OK.with(|c| c.set(None));
                g.mem.test_set_pool(0, 0, core::ptr::null_mut());
            });
        });
    }
}
