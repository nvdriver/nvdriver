//! Internal hardware Copy Engine (CE) physical-VRAM zero-scrubber for GSP-RM GPUs
//! (Turing through Blackwell, `0xc5b5..=0xcab5`).
//!
//! Allocates a private GSP-RM client, device, subdevice, small kernel-managed VA space
//! (`0x90f1`), kernel-privileged channel on an exposed async CE runlist, and CE object.
//! GPFIFO, one pushbuffer slot per GPFIFO entry, and a 1-word completion semaphore live in
//! coherent sysmem mapped into the scrubber's VA space. A slot is not rewritten until that
//! GPFIFO entry has completed. `LAUNCH_DMA` zeroes arbitrary physical VRAM offsets
//! (`SET_DST_PHYS_MODE = LOCAL_FB`, `DST_TYPE_PHYSICAL | REMAP_ENABLE | DISABLE_PLC`)
//! independent of BAR1 aperture size and with zero VRAM page-table churn.
//!
//! All entry points run under the RM API node's lock.

use core::sync::atomic::{fence, Ordering};

use crate::ga10x::Ga10xGpu;
use crate::ga10x_gsp::{self, DmaBuf, EINVAL, EIO, ENOMEM, ENOSPC, ETIMEDOUT};
use crate::ga10x_objects::{self as objs, SysPool};
use nv_rs_core::gpu::ga10x_gsp as fw;
use nv_rs_core::gpu::gv100_ce_scrub::{self as ce, MAX_PUSH_DWORDS};

pub(crate) mod sleep_copy;

const STATE_UNINIT: u8 = 0;
const STATE_ACTIVE: u8 = 1;
const STATE_FAILED: u8 = 2;

const SCRUB_CLIENT: u32 = 0xc1e0_f002;
/// The client that stops channels ([`set_space_running`]).
const STOP_CLIENT: u32 = nv_rs_core::gpu::kchan::kernel_client::STOP;
const STOP_DEVICE: u32 = 0xcaf0_0100;
const STOP_SUBDEV: u32 = 0xcaf0_0101;
const SCRUB_DEVICE: u32 = 0xcaf0_0100;
const SCRUB_SUBDEV: u32 = 0xcaf0_0101;
const SCRUB_GROUP: u32 = 0xcaf0_0102;
const SCRUB_VAS: u32 = 0xbaba_0142;
const SCRUB_CHAN: u32 = 0xbaba_0145;
const SCRUB_CE: u32 = 0xbaba_0146;

/// GPU VA layout above GSP-RM's server-reserved range (`0x1_0000_0000..0x1_2000_0000`)
/// and below `2^40` so 8-bit `GP_ENTRY1_GET_HI` (bits 39:32) holds the address directly.
/// One pushbuffer slot per GPFIFO entry. The synchronous scrubber waited out each push
/// before writing the single page again; async submission must not do that.
const SCRUB_GPFIFO_VA: u64 = 0x0000_0002_0000_0000;
const GPFIFO_OFF: u64 = 0x0000;
/// Stock's ring: `NUM_COPY_BLOCKS` (580.178.04 `ce_utils_sizes.h:27`), as many as its scrub list holds
/// (`MAX_SCRUB_ITEMS`, `mem_scrub.h:56`).
const GPFIFO_ENTRIES: u32 = 4096;
const PB_OFF: u64 = GPFIFO_OFF + (GPFIFO_ENTRIES as u64) * 8;
/// A slot holds the longest zero and the longest copy of a system sleep ([`slot_scratch`] is no longer than that).
const PB_SLOT_DWORDS: usize = ce::LONGEST_PIPELINED_PUSH_DWORDS;
const PB_SLOT_BYTES: u64 = (PB_SLOT_DWORDS * 4) as u64;
const PB_BYTES: u64 = PB_SLOT_BYTES * (GPFIFO_ENTRIES as u64);
const SEM_OFF: u64 = PB_OFF + PB_BYTES;
/// Behind the semaphore, in its page: a push of [`copy`] that is longer than a slot, since it names every run of host
/// pages. [`copy`] waits for each push, so there is never more than one.
const LONG_PUSH_OFF: u64 = SEM_OFF + 0x400;
const RING_BYTES: u64 = SEM_OFF + 0x1000;
const SCRUB_SEM_VA: u64 = SCRUB_GPFIFO_VA + SEM_OFF;

/// `NV_VIRTUAL_FUNCTION_FULL_PHYS_OFFSET + NV_VIRTUAL_FUNCTION_DOORBELL` (`0x00b8_0000 + 0x3_0090`),
/// shared across Turing through Blackwell (`kfifoUpdateUsermodeDoorbell_{TU102,GA100}`).
pub(crate) const VF_DOORBELL: u32 = 0x00bb_0090;
/// `GPPut` dword offset inside `USERD` (`Nv*Control.GPPut`).
pub(crate) const USERD_GPPUT_OFF: u64 = 0x8c;

const INIT_TIMEOUT_US: u64 = 500_000;
/// For a wait on the queue, up to all of it. The length of the ring does not add to that: a queued frame is SCRUBBING, so
/// it is not granted and freed again before its push has ended, and a full ring is at most one zero of the video
/// memory, which every load queues. Stock's waits end after `GPU_TIMEOUT_DEFAULT` (`_scrubWaitAndSave`,
/// `scrubberDestruct`): 4 s, or 30 s in compute mode (`osGetTimeoutParams`, `os.c:2005`; 1.8 s on a vGPU host):
/// stock divergence SD-255.
pub(crate) const SCRUB_TIMEOUT_US: u64 = 2_000_000;
/// Minimum cooldown between `SCRUB_VAS` retirement retries once `SCRUB_CLIENT` is
/// confirmed stopped, preventing ordinary allocator settlement from stalling other
/// RMAPI clients under `nv_rs_rmapi_node_lock`.
const VAS_RETRY_COOLDOWN_NS: u64 = 1_000_000_000;

/// Off-stack pushbuffer scratch (all callers hold `nv_rs_rmapi_node_lock`).
static mut SCRUB_PB_WORDS: [u32; MAX_PUSH_DWORDS] = [0; MAX_PUSH_DWORDS];
static mut SCRUB_PB_BYTES: [u8; MAX_PUSH_DWORDS * 4] = [0; MAX_PUSH_DWORDS * 4];

/// The part of the scratch that a push for a slot is encoded in, so that no encoder can write more than a slot holds.
///
/// # Safety
/// The caller holds `nv_rs_rmapi_node_lock` and keeps no other reference to the scratch.
unsafe fn slot_scratch() -> &'static mut [u32] {
    // SAFETY: the lock serializes every user of the scratch.
    unsafe { &mut (&mut *core::ptr::addr_of_mut!(SCRUB_PB_WORDS))[..PB_SLOT_DWORDS] }
}

/// Finer 256 MiB push granularity (matching `ce::MAX_CHUNK_BYTES`) so concurrent allocators
/// unblock as soon as each 256 MiB piece completes instead of waiting for a full 1 GiB push.
const SCRUB_PUSH_BYTES: u64 = ce::MAX_CHUNK_BYTES;

/// Multi-CE parallel scrubber lanes (up to 4 total: lane 0 + up to 3 extra disjoint-PCE async CEs).
const MAX_EXTRA_LANES: usize = 3;
const SCRUB_GROUP_EXTRA_BASE: u32 = 0xcaf0_0110;
const SCRUB_CHAN_EXTRA_BASE: u32 = 0xbaba_0150;
const SCRUB_CE_EXTRA_BASE: u32 = 0xbaba_0160;
const EXTRA_GPFIFO_VA_BASE: u64 = 0x0000_0002_1000_0000;
const EXTRA_VA_STRIDE: u64 = 0x0010_0000;
const EXTRA_GPFIFO_ENTRIES: u32 = 1024;
const EXTRA_PB_OFF: u64 = (EXTRA_GPFIFO_ENTRIES as u64) * 8;
const EXTRA_PB_BYTES: u64 = PB_SLOT_BYTES * (EXTRA_GPFIFO_ENTRIES as u64);
const EXTRA_SEM_OFF: u64 = EXTRA_PB_OFF + EXTRA_PB_BYTES;
const EXTRA_RING_BYTES: u64 = EXTRA_SEM_OFF + 0x1000;
const EXTRA_GPFIFO_ROOM: u32 = EXTRA_GPFIFO_ENTRIES - 32;
/// 128 MiB per lane per wave (384 MiB wave across 3 disjoint-PCE lanes).
const SCRUB_LANE_CHUNK_BYTES: u64 = 128 << 20;
/// Idle frees at or below 1 GiB stay on lane 0 to avoid multi-CE GDDR6 contention during
/// immediate client `first_touch`. Larger frees or backlogged queues stripe across all lanes.
const SCRUB_MULTI_LANE_MIN_BYTES: u64 = 1024 << 20;
const SCRUB_MULTI_LANE_BACKLOG_PUSHES: u32 = 4;
/// Minimum bytes per lane before striping; smaller frees stay on lane 0.
const SCRUB_STRIPE_MIN_PER_LANE: u64 = 0x0010_0000;

/// Chooses whether a scrub submission should stripe across multiple disjoint-PCE CE lanes.
#[inline]
const fn should_use_multi_lane(lanes: usize, bytes: u64, inflight_pushes: u32) -> bool {
    lanes > 1
        && (bytes > SCRUB_MULTI_LANE_MIN_BYTES
            || (bytes >= (lanes as u64).saturating_mul(SCRUB_STRIPE_MIN_PER_LANE)
                && inflight_pushes >= SCRUB_MULTI_LANE_BACKLOG_PUSHES))
}

/// Bytes each lane but the last takes of a striped `wave`, rounded down to 4 KiB (at least 4 KiB).
#[inline]
fn stripe_share(wave: u64, lanes: usize) -> u64 {
    ((wave / lanes as u64) & !0xfff).max(0x1000)
}

/// `(offset, len)` of lane `lane` in a striped `wave` across `lanes` lanes. The last lane takes the
/// remainder so the lanes cover `wave` exactly.
#[inline]
fn stripe_span(wave: u64, lanes: usize, lane: usize) -> (u64, u64) {
    let off = (lane as u64) * stripe_share(wave, lanes);
    let len = if lane + 1 == lanes {
        wave - off
    } else {
        stripe_share(wave, lanes)
    };
    (off, len)
}

/// Chunks of the last successful [`submit_range`]. Consumed by the caller before the next
/// submit. 768 entries is 192 GiB on one lane, or 288 GiB on 3 lanes and 384 GiB on 4 lanes when
/// a range is striped. Heaps above that fail the submit before any push. The PMA spec does not
/// mention this channel limit.
const NOTED_MAX: usize = 768;
/// Leave GPFIFO entries free: drain before a submit would pass this many in flight.
/// A slot is reused only after a full lap, which is already complete when fewer
/// than `GPFIFO_ENTRIES` pushes are outstanding. Not a PMA rule.
const GPFIFO_ROOM: u32 = GPFIFO_ENTRIES - 32;

const _: () = assert!(PB_OFF % 0x1000 == 0 && RING_BYTES % 0x1000 == 0);
const _: () = assert!(EXTRA_PB_OFF % 0x1000 == 0 && EXTRA_RING_BYTES % 0x1000 == 0);
const _: () = assert!(EXTRA_RING_BYTES <= EXTRA_VA_STRIDE);
const _: () = assert!(EXTRA_GPFIFO_ENTRIES.is_power_of_two());
const _: () = assert!(NOTED_MAX < EXTRA_GPFIFO_ROOM as usize);
const _: () = assert!(GPFIFO_ENTRIES.is_power_of_two() && NOTED_MAX < GPFIFO_ROOM as usize);
const _: () = assert!(ce::LONGEST_COPY_PUSH_DWORDS <= PB_SLOT_DWORDS);
const _: () = assert!(LONG_PUSH_OFF + (MAX_PUSH_DWORDS as u64) * 4 <= RING_BYTES);

const fn extra_gpfifo_va(idx: usize) -> u64 {
    EXTRA_GPFIFO_VA_BASE + (idx as u64) * EXTRA_VA_STRIDE
}

const fn extra_sem_va(idx: usize) -> u64 {
    extra_gpfifo_va(idx) + EXTRA_SEM_OFF
}

#[derive(Clone, Copy)]
struct NotedChunk {
    base: u64,
    len: u64,
    seq: u32,
}

static mut NOTED: [NotedChunk; NOTED_MAX] = [NotedChunk {
    base: 0,
    len: 0,
    seq: 0,
}; NOTED_MAX];
static mut NOTED_LEN: usize = 0;

/// One extra async CE scrubber lane (disjoint PCE mask from lane 0 and all other extra lanes).
/// Valid all-zero (`live == false`).
struct ExtraLane {
    live: bool,
    chan_live: bool,
    engine: u32,
    chid: u32,
    work_token: u32,
    inst_pa: u64,
    userd_pa: u64,
    mthd_pa: u64,
    mthd_size: u64,
    ring: DmaBuf,
    gp_put: u32,
    last_submit: u32,
    prev_done: u32,
    busy_floor: u32,
}

/// Per-GPU internal CE scrubber state. Valid all-zero (`STATE_UNINIT`).
pub(crate) struct CeScrubber {
    state: u8,
    client_live: bool,
    chan_live: bool,
    engine: u32,
    copy_class: u32,
    work_token: u32,
    chid: u32,
    inst_pa: u64,
    userd_pa: u64,
    mthd_pa: u64,
    mthd_size: u64,
    ring: DmaBuf,
    gp_put: u32,
    seq: u32,
    /// Last seq submitted to the CE. `0` means nothing has been submitted. The next seq is
    /// `last_submit.wrapping_add(1).max(1)` so seq 0 is never a fence target
    /// (`scrub_seq_reached(0, 0)` is true).
    last_submit: u32,
    /// How many channels this GPU has had. The seqs of each begin at 1.
    pub(crate) channel: u32,
    /// `retire` stopped `SCRUB_CLIENT`. False when the client is still live.
    retire_clean: bool,
    /// `retire` ran and the RM node has not yet disarmed or held this gpu.
    needs_release: bool,
    /// `SCRUB_VAS` page-table root and space ID tracked so VAS retirement checks stay scoped
    /// strictly to `SCRUB_CLIENT` instead of blocking on unrelated clients' quarantined spaces.
    vas_root: u64,
    vas_space_id: u64,
    /// Set only when `SCRUB_VAS`'s own `vas_release` failed TLB invalidation, decoupling
    /// scrubber retirement from unrelated clients' `unretired_vas_oom` fallback state.
    vas_unretired: bool,
    /// Monotonic timestamp (`now_ns`) before which a stopped scrubber will not re-run
    /// synchronous `SCRUB_VAS` TLB invalidation retries on ordinary settlement/zero paths.
    vas_retry_after_ns: u64,
    /// Number of active extra parallel CE lanes (`0..=MAX_EXTRA_LANES`).
    extra_count: u8,
    extra: [ExtraLane; MAX_EXTRA_LANES],
}

impl CeScrubber {
    /// Instance blocks and USERD pages for lane 0 and all extra lanes (`0` = unused).
    pub(crate) fn sleep_pages(&self) -> [u64; 8] {
        [
            self.inst_pa,
            self.userd_pa,
            self.extra[0].inst_pa,
            self.extra[0].userd_pa,
            self.extra[1].inst_pa,
            self.extra[1].userd_pa,
            self.extra[2].inst_pa,
            self.extra[2].userd_pa,
        ]
    }

    /// Releases the coherent ring DMA buffers after `gsp.fini()` confirms GSP-RM and falcons
    /// are stopped (covers the rare case where an earlier `rm_free` failed during runtime).
    #[inline(never)]
    pub(crate) fn free_ring_after_gsp_stop(&mut self, sys: &mut SysPool) {
        if self.ring.live {
            sys.free_dma_buf(&mut self.ring);
        }
        for lane in &mut self.extra {
            if lane.ring.live {
                sys.free_dma_buf(&mut lane.ring);
            }
        }
    }
}

fn scrub_vas_unretired(g: &Ga10xGpu) -> bool {
    g.scrub.vas_unretired
}

fn has_retained_resources(g: &Ga10xGpu) -> bool {
    if g.scrub.ring.live
        || g.scrub.inst_pa != 0
        || g.scrub.userd_pa != 0
        || g.scrub.mthd_pa != 0
        || g.scrub.chid != 0
    {
        return true;
    }
    for lane in &g.scrub.extra {
        if lane.ring.live
            || lane.inst_pa != 0
            || lane.userd_pa != 0
            || lane.mthd_pa != 0
            || lane.chid != 0
        {
            return true;
        }
    }
    false
}

/// Called from `ga10x_objects::retire_vas` (and global OOM quarantine clear) when a
/// quarantined VAS root retires, so `CeScrubber` clears `vas_unretired` immediately and
/// cannot later match an unrelated client that reuses the same physical root page.
pub(crate) fn on_vas_retired(g: &mut Ga10xGpu, root: u64, space_id: u64) {
    if g.scrub.vas_unretired
        && (root == 0
            || (g.scrub.vas_root == root
                && (g.scrub.vas_space_id == 0 || g.scrub.vas_space_id == space_id)))
    {
        g.scrub.vas_unretired = false;
        g.scrub.vas_root = 0;
        g.scrub.vas_space_id = 0;
        g.scrub.vas_retry_after_ns = 0;
    }
}

/// Releases all kernel-side resources once GSP-RM no longer holds `SCRUB_CLIENT`.
/// Returns `false` and retains buffers mapped into `SCRUB_VAS` if `SCRUB_VAS`'s own TLB
/// invalidation failed and remains quarantined (ignoring unrelated clients' quarantined spaces).
#[inline(never)]
fn release_resources(g: &mut Ga10xGpu) -> bool {
    if g.scrub.vas_unretired && ga10x_gsp::now_ns() < g.scrub.vas_retry_after_ns {
        return false;
    }
    if g.scrub.vas_root == 0
        && let Some((root, space_id)) = objs::vas_root_and_space_id(g, SCRUB_CLIENT, SCRUB_VAS)
    {
        g.scrub.vas_root = root;
        g.scrub.vas_space_id = space_id;
    }
    if let Err((root, space_id)) =
        objs::release_kernel_vas_returning_quarantined(g, SCRUB_CLIENT, SCRUB_VAS)
    {
        if g.scrub.vas_root == 0 && root != 0 {
            g.scrub.vas_root = root;
            g.scrub.vas_space_id = space_id;
        }
        g.scrub.vas_unretired = true;
        g.scrub.vas_retry_after_ns = ga10x_gsp::now_ns().saturating_add(VAS_RETRY_COOLDOWN_NS);
        return false;
    }
    if g.scrub.vas_unretired {
        if !objs::retry_unretired_vas_scoped(g, g.scrub.vas_root, g.scrub.vas_space_id)
            || g.scrub.vas_unretired
        {
            g.scrub.vas_retry_after_ns = ga10x_gsp::now_ns().saturating_add(VAS_RETRY_COOLDOWN_NS);
            return false;
        }
    }
    g.scrub.vas_root = 0;
    g.scrub.vas_space_id = 0;
    g.scrub.vas_retry_after_ns = 0;
    if g.scrub.inst_pa != 0 {
        g.mem.free(g.scrub.inst_pa, 0x1000);
        g.scrub.inst_pa = 0;
    }
    if g.scrub.userd_pa != 0 {
        g.mem.free(g.scrub.userd_pa, 0x1000);
        g.scrub.userd_pa = 0;
    }
    if g.scrub.mthd_pa != 0 {
        let (pa, sz) = (g.scrub.mthd_pa, g.scrub.mthd_size);
        g.scrub.mthd_pa = 0;
        g.scrub.mthd_size = 0;
        g.sys.free(pa, sz);
    }
    if g.scrub.ring.live {
        g.sys.free_dma_buf(&mut g.scrub.ring);
    }
    if g.scrub.chid != 0 {
        let chid = g.scrub.chid;
        g.scrub.chid = 0;
        g.objs.free_internal_chid(chid);
    }
    for idx in 0..MAX_EXTRA_LANES {
        if !g.scrub.extra[idx].chan_live {
            release_extra_lane_resources(g, idx);
        }
    }
    true
}

fn reset_extra_lane_cursor(lane: &mut ExtraLane) {
    lane.live = false;
    lane.chan_live = false;
    lane.gp_put = 0;
    lane.last_submit = 0;
    lane.prev_done = 0;
    lane.busy_floor = 0;
}

fn release_extra_lane_resources(g: &mut Ga10xGpu, idx: usize) {
    let inst = g.scrub.extra[idx].inst_pa;
    if inst != 0 {
        g.scrub.extra[idx].inst_pa = 0;
        g.mem.free(inst, 0x1000);
    }
    let userd = g.scrub.extra[idx].userd_pa;
    if userd != 0 {
        g.scrub.extra[idx].userd_pa = 0;
        g.mem.free(userd, 0x1000);
    }
    let mthd_pa = g.scrub.extra[idx].mthd_pa;
    if mthd_pa != 0 {
        let sz = g.scrub.extra[idx].mthd_size;
        g.scrub.extra[idx].mthd_pa = 0;
        g.scrub.extra[idx].mthd_size = 0;
        g.sys.free(mthd_pa, sz);
    }
    if g.scrub.extra[idx].ring.live {
        g.sys.free_dma_buf(&mut g.scrub.extra[idx].ring);
    }
    let chid = g.scrub.extra[idx].chid;
    if chid != 0 {
        g.scrub.extra[idx].chid = 0;
        g.objs.free_internal_chid(chid);
    }
    g.scrub.extra[idx].live = false;
    g.scrub.extra[idx].chan_live = false;
}

/// Retires the CE scrubber channels: stops and frees `SCRUB_CLIENT` in GSP-RM and releases
/// kernel-side backing only once GSP-RM confirms the free. Returns `true` when retired cleanly.
/// Sets `needs_release` so the next alloc disarms or holds this gpu. Does not clear `scrub_rc`:
/// an RC delivered while `rm_free` drains the queue stays for [`take_fault`].
#[inline(never)]
fn retire(g: &mut Ga10xGpu) -> bool {
    g.scrub.state = STATE_FAILED;
    g.scrub.needs_release = true;
    g.scrub.retire_clean = false;
    if g.scrub.client_live {
        if g.scrub.chan_live {
            let mut stop_p = [1u8]; // NVA06F_CTRL_CMD_STOP_CHANNEL (bImmediate = 1)
            let _ = g.rm_control(SCRUB_CLIENT, SCRUB_CHAN, 0xa06f_0112, &mut stop_p);
        }
        for idx in 0..MAX_EXTRA_LANES {
            if g.scrub.extra[idx].chan_live {
                let mut stop_p = [1u8];
                let _ = g.rm_control(
                    SCRUB_CLIENT,
                    SCRUB_CHAN_EXTRA_BASE + idx as u32,
                    0xa06f_0112,
                    &mut stop_p,
                );
            }
        }
        let freed = g.rm_free(SCRUB_CLIENT, 0, SCRUB_CLIENT);
        // Accept OK and already-gone client/object statuses (0x23 INVALID_CLIENT,
        // 0x33 INVALID_OBJECT_HANDLE, 0x57 OBJECT_NOT_FOUND) so an ambiguous first
        // free followed by a confirmed-absent retry does not wedge video allocations.
        if !matches!(freed, Ok(0 | 0x23 | 0x33 | 0x57)) {
            ga10x_gsp::error(
                g.pci,
                b"CE scrubber: client free failed (status, errno), retaining buffers\0",
                u64::from(freed.unwrap_or(u32::MAX)),
                freed.err().unwrap_or(0) as u64,
                0,
                0,
            );
            return false;
        }
        g.scrub.client_live = false;
        g.scrub.chan_live = false;
        for lane in &mut g.scrub.extra {
            lane.chan_live = false;
            lane.live = false;
        }
        g.scrub.extra_count = 0;
    }
    let clean = release_resources(g);
    g.clear_scrub_watch();
    g.scrub.retire_clean = clean;
    clean
}

/// Writes `put` to the channel's `GP_PUT` (USERD) after its GPFIFO entry, as stock `channelFillGpFifo` does
/// (580.178.04 `channel_utils.c:523-531`, 620.85.02 `:519-527`): one `MEM_WR32` through the CPU's persistent BAR1
/// mapping of the video-memory USERD (`_memUtilsMapUserd_GM107`) and `osFlushCpuWriteCombineBuffer`, with no read
/// back and no FB flush. Each read over Thunderbolt costs about 3 us, and this runs on every video-memory free. Done so
/// on Turing, Ampere and Ada only: before a BAR0 doorbell 580.178.04 also flushes video memory on Hopper and later
/// (`kbusFlushPcieForBar0Doorbell_GH100`, `channel_utils.c:537`; a stub on the earlier chips). Those chips, and a
/// USERD page outside the BAR1 window, go through the BAR0 window with a read back and an FB flush:
/// stock divergence SD-160.
fn publish_gp_put_at(g: &mut Ga10xGpu, userd_pa: u64, put: u32) -> Result<(), i32> {
    let at = userd_pa + USERD_GPPUT_OFF;
    if g.mem.flush_mode == fw::SysmembarFlush::LegacyUflush && g.mem.wc_wr32(at, put) {
        return Ok(());
    }
    g.mem.try_wr32(at, put)?;
    let _ = g.mem.try_rd32(at)?;
    g.fb_flush()
}

/// Packs `SCRUB_PB_WORDS[..dwords]` into `SCRUB_PB_BYTES[..dwords * 4]` using volatile byte
/// stores so LLVM's LoopIdiomRecognize cannot fold the loop into a `memcpy` call / GOT reloc.
///
/// # Safety
/// Caller holds `nv_rs_rmapi_node_lock` (serializing `SCRUB_PB_WORDS`/`SCRUB_PB_BYTES`) and
/// ensures `dwords <= MAX_PUSH_DWORDS`.
unsafe fn pack_push_words(dwords: usize) -> &'static [u8] {
    // SAFETY: guaranteed by caller contract above.
    unsafe {
        let words = &*core::ptr::addr_of!(SCRUB_PB_WORDS);
        let bytes = &mut *core::ptr::addr_of_mut!(SCRUB_PB_BYTES);
        let mut i = 0;
        while i < dwords {
            let w = words[i];
            let dst = bytes.as_mut_ptr().add(i * 4);
            core::ptr::write_volatile(dst, w as u8);
            core::ptr::write_volatile(dst.add(1), (w >> 8) as u8);
            core::ptr::write_volatile(dst.add(2), (w >> 16) as u8);
            core::ptr::write_volatile(dst.add(3), (w >> 24) as u8);
            i += 1;
        }
        &bytes[..dwords * 4]
    }
}

fn ring_lane_doorbell(g: &mut Ga10xGpu, userd_pa: u64, put: u32, token: u32) -> Result<(), i32> {
    fence(Ordering::SeqCst);
    publish_gp_put_at(g, userd_pa, put)?;
    // `kfifoUpdateUsermodeDoorbell` flushes the write-combine buffer again before the doorbell
    // write (620.85.02 `kernel_fifo.c:4187`).
    fence(Ordering::SeqCst);
    g.mem.regs.try_wr(VF_DOORBELL, token)
}

/// Stages `dwords` from `SCRUB_PB_WORDS` into lane 0's ring/GPFIFO without ringing the doorbell.
#[inline(never)]
fn stage_push_lane0(g: &mut Ga10xGpu, dwords: usize, seq: u32) -> Result<u32, i32> {
    if dwords == 0 || dwords > MAX_PUSH_DWORDS || !g.scrub.ring.live {
        return Err(EINVAL);
    }
    let slot = u64::from(g.scrub.gp_put & (GPFIFO_ENTRIES - 1));
    let pb_off = if dwords > PB_SLOT_DWORDS {
        LONG_PUSH_OFF
    } else {
        PB_OFF + slot * PB_SLOT_BYTES
    };
    let pb_va = SCRUB_GPFIFO_VA + pb_off;
    // SAFETY: Caller holds `nv_rs_rmapi_node_lock` and `dwords <= MAX_PUSH_DWORDS` above.
    unsafe {
        let pb = pack_push_words(dwords);
        g.scrub.ring.write(g.sys.dma_mut(), pb_off, pb)?;
    }
    let gp = ce::encode_gpfifo_entry_user(pb_va, dwords as u32);
    let mut gp_bytes = [0u8; 8];
    let _ = fw::wr32(&mut gp_bytes, 0, gp[0]);
    let _ = fw::wr32(&mut gp_bytes, 4, gp[1]);
    g.scrub
        .ring
        .write(g.sys.dma_mut(), GPFIFO_OFF + slot * 8, &gp_bytes)?;
    let next_put = (g.scrub.gp_put + 1) & (GPFIFO_ENTRIES - 1);
    g.scrub.gp_put = next_put;
    g.scrub.last_submit = seq;
    Ok(next_put)
}

/// Stages `dwords` from `SCRUB_PB_WORDS` into extra lane `idx`'s ring/GPFIFO without ringing the
/// doorbell. When `seed_floor` is `true`, samples the lane's semaphore once to record an idle
/// `prev_done`/`busy_floor` baseline for wrap-safe multi-lane tracking.
#[inline(never)]
fn stage_push_extra(
    g: &mut Ga10xGpu,
    idx: usize,
    dwords: usize,
    seq: u32,
    prev_global: u32,
    seed_floor: bool,
) -> Result<u32, i32> {
    if dwords == 0 || dwords > PB_SLOT_DWORDS || !g.scrub.extra[idx].ring.live {
        return Err(EINVAL);
    }
    let slot = u64::from(g.scrub.extra[idx].gp_put & (EXTRA_GPFIFO_ENTRIES - 1));
    let pb_off = EXTRA_PB_OFF + slot * PB_SLOT_BYTES;
    let pb_va = extra_gpfifo_va(idx) + pb_off;
    // SAFETY: Caller holds `nv_rs_rmapi_node_lock` and `dwords <= PB_SLOT_DWORDS <= MAX_PUSH_DWORDS`.
    unsafe {
        let pb = pack_push_words(dwords);
        g.scrub.extra[idx].ring.write(g.sys.dma_mut(), pb_off, pb)?;
    }
    let gp = ce::encode_gpfifo_entry_user(pb_va, dwords as u32);
    let mut gp_bytes = [0u8; 8];
    let _ = fw::wr32(&mut gp_bytes, 0, gp[0]);
    let _ = fw::wr32(&mut gp_bytes, 4, gp[1]);
    g.scrub.extra[idx]
        .ring
        .write(g.sys.dma_mut(), GPFIFO_OFF + slot * 8, &gp_bytes)?;

    if seed_floor {
        let prev_lane_submit = g.scrub.extra[idx].last_submit;
        if read_ring_sem(g, &g.scrub.extra[idx].ring, EXTRA_SEM_OFF) == Some(prev_lane_submit) {
            // The lane is idle with no GPU write in flight. After a 2^32 sequence wrap, its stale
            // semaphore payload could match either wave 1 or a later wave in a multi-wave push
            // (which runs with `seed_floor == false`). Reset it to `prev_global` so it cannot
            // match any upcoming wave `seq` within `ring_limit`.
            if prev_lane_submit != prev_global {
                g.scrub.extra[idx].ring.write(
                    g.sys.dma_mut(),
                    EXTRA_SEM_OFF,
                    &prev_global.to_le_bytes(),
                )?;
            }
            g.scrub.extra[idx].prev_done = prev_global;
            g.scrub.extra[idx].busy_floor = prev_global;
        }
    }

    let next_put = (g.scrub.extra[idx].gp_put + 1) & (EXTRA_GPFIFO_ENTRIES - 1);
    g.scrub.extra[idx].gp_put = next_put;
    g.scrub.extra[idx].last_submit = seq;
    Ok(next_put)
}

fn flush_dirty_doorbells(g: &mut Ga10xGpu, ring_dirty: &mut [bool; 4]) -> Result<(), i32> {
    if ring_dirty[0] {
        let (userd_pa, put, token) = (g.scrub.userd_pa, g.scrub.gp_put, g.scrub.work_token);
        ring_lane_doorbell(g, userd_pa, put, token)?;
        ring_dirty[0] = false;
    }
    let extra_n = g.scrub.extra_count as usize;
    for k in 0..extra_n {
        if ring_dirty[1 + k] {
            let lane = &g.scrub.extra[k];
            let (userd_pa, put, token) = (lane.userd_pa, lane.gp_put, lane.work_token);
            ring_lane_doorbell(g, userd_pa, put, token)?;
            ring_dirty[1 + k] = false;
        }
    }
    Ok(())
}

/// Ends a failed [`submit_range`]: clears the chunk log, retires the channel and returns `Err(e)`.
fn fail_submit(g: &mut Ga10xGpu, e: i32) -> Result<(), i32> {
    // SAFETY: All entry points in this module run under `nv_rs_rmapi_node_lock`, serializing
    // access to `NOTED_LEN`.
    unsafe { *core::ptr::addr_of_mut!(NOTED_LEN) = 0 };
    let _ = retire(g);
    Err(e)
}

/// Rings the pending doorbells once the GPFIFO holds `limit` or more pushes in flight, so
/// staged waves are announced before the loop waits for room.
fn flush_if_congested(g: &mut Ga10xGpu, ring_dirty: &mut [bool; 4], limit: u32) -> Result<(), i32> {
    if ring_dirty.iter().any(|&d| d) && inflight(g).is_ok_and(|f| f >= limit) {
        flush_dirty_doorbells(g, ring_dirty)?;
    }
    Ok(())
}

/// Submits `dwords` already encoded in `SCRUB_PB_WORDS` and rings `VF_DOORBELL`.
/// Does not wait. Records `seq` as [`CeScrubber::last_submit`] after staging.
#[inline(never)]
fn submit_push(g: &mut Ga10xGpu, dwords: usize, seq: u32) -> Result<(), i32> {
    let _ = g.drain_gsp_msgq();
    if g.scrub_rc_pending() {
        return Err(EIO);
    }
    let (prev_put, prev_submit) = (g.scrub.gp_put, g.scrub.last_submit);
    let next_put = stage_push_lane0(g, dwords, seq)?;
    let (userd_pa, token) = (g.scrub.userd_pa, g.scrub.work_token);
    if let Err(e) = ring_lane_doorbell(g, userd_pa, next_put, token) {
        g.scrub.gp_put = prev_put;
        g.scrub.last_submit = prev_submit;
        return Err(e);
    }
    Ok(())
}

/// Submits `dwords` already encoded in `SCRUB_PB_WORDS` on extra lane `idx` and rings `VF_DOORBELL`.
/// `prev_global` is the global `last_submit` strictly before `seq` (used for wrap-safe busy tracking).
#[inline(never)]
fn submit_push_extra(
    g: &mut Ga10xGpu,
    idx: usize,
    dwords: usize,
    seq: u32,
    prev_global: u32,
) -> Result<(), i32> {
    let _ = g.drain_gsp_msgq();
    if g.scrub_rc_pending() {
        return Err(EIO);
    }
    let (prev_put, prev_submit, prev_done, prev_floor) = (
        g.scrub.extra[idx].gp_put,
        g.scrub.extra[idx].last_submit,
        g.scrub.extra[idx].prev_done,
        g.scrub.extra[idx].busy_floor,
    );
    let next_put = stage_push_extra(g, idx, dwords, seq, prev_global, true)?;
    let (userd_pa, token) = (g.scrub.extra[idx].userd_pa, g.scrub.extra[idx].work_token);
    if let Err(e) = ring_lane_doorbell(g, userd_pa, next_put, token) {
        g.scrub.extra[idx].gp_put = prev_put;
        g.scrub.extra[idx].last_submit = prev_submit;
        g.scrub.extra[idx].prev_done = prev_done;
        g.scrub.extra[idx].busy_floor = prev_floor;
        if prev_submit != prev_global {
            let _ = g.scrub.extra[idx].ring.write(
                g.sys.dma_mut(),
                EXTRA_SEM_OFF,
                &prev_submit.to_le_bytes(),
            );
        }
        return Err(e);
    }
    Ok(())
}

fn read_ring_sem(g: &Ga10xGpu, ring: &DmaBuf, sem_off: u64) -> Option<u32> {
    if g.scrub_rc_pending() || !ring.live {
        return None;
    }
    let v = ring.try_rd32(g.sys.dma(), sem_off).ok()?;
    // After the load. A failed `dma_rmb` is not a completed fence.
    g.sys
        .dma()
        .sync_cpu_shared(&ring.backing, &ring.mapping, sem_off, 4)
        .ok()?;
    Some(v)
}

#[inline]
fn older_seq(a: u32, b: u32) -> u32 {
    if ce::scrub_seq_reached(a, b) {
        b
    } else {
        a
    }
}

/// `None`: the ring is dead, an RC is pending, or the DMA read failed. A failed read is not 0.
/// Seq 0 is a real semaphore value (`scrub_seq_reached(0, u32::MAX)` is true); coercing a
/// failed read to 0 would grant unzeroed VRAM. Does not require `STATE_ACTIVE` (the init
/// self-test waits before the state is published).
/// With extra lanes active, returns the oldest incomplete sequence across all lanes, or
/// `g.scrub.last_submit` when every lane has completed its last submitted push.
fn read_sem(g: &Ga10xGpu) -> Option<u32> {
    let s0 = read_ring_sem(g, &g.scrub.ring, SEM_OFF)?;
    let extra_n = g.scrub.extra_count as usize;
    if extra_n == 0 {
        return Some(s0);
    }
    let mut min_busy = if s0 != g.scrub.last_submit {
        Some(s0)
    } else {
        None
    };
    for k in 0..extra_n {
        let lane = &g.scrub.extra[k];
        if !lane.live {
            continue;
        }
        let sk = read_ring_sem(g, &lane.ring, EXTRA_SEM_OFF)?;
        if sk != lane.last_submit {
            let eff = if sk == lane.prev_done {
                lane.busy_floor
            } else {
                sk
            };
            min_busy = Some(match min_busy {
                None => eff,
                Some(cur) => older_seq(cur, eff),
            });
        }
    }
    Some(min_busy.unwrap_or(g.scrub.last_submit))
}

/// Waits until the semaphore has reached `seq` (wrap-safe). Does not retire on timeout.
/// A pending RC or a failed read is not completion.
#[inline(never)]
fn wait_seq(g: &mut Ga10xGpu, seq: u32, timeout_us: u64) -> Result<(), i32> {
    let _ = g.drain_gsp_msgq();
    if g.scrub_rc_pending() {
        return Err(EIO);
    }
    if ga10x_gsp::poll_sleep(timeout_us, || {
        // An RC posted during the wait is invisible until the msgq is drained, and
        // this caller holds the RM node lock so nobody else can drain it.
        if g.has_pending_gsp_msgq() {
            let _ = g.drain_gsp_msgq();
        }
        if g.scrub_rc_pending() {
            return true;
        }
        read_sem(g).is_some_and(|done| ce::scrub_seq_reached(done, seq))
    }) {
        if g.scrub_rc_pending() {
            return Err(EIO);
        }
        if ce::scrub_seq_reached(seq, g.scrub.seq) {
            g.scrub.seq = seq;
        }
        Ok(())
    } else {
        Err(ETIMEDOUT)
    }
}

/// Submits one push and waits until `seq` has completed.
#[inline(never)]
fn submit_and_wait(g: &mut Ga10xGpu, dwords: usize, seq: u32, timeout_us: u64) -> Result<(), i32> {
    submit_push(g, dwords, seq)?;
    wait_seq(g, seq, timeout_us)
}

fn inflight(g: &Ga10xGpu) -> Result<u32, i32> {
    let done = read_sem(g).ok_or(EIO)?;
    Ok(g.scrub.last_submit.wrapping_sub(done))
}

/// Pushes are queued on a working channel, and one more would wait for them.
pub(crate) fn has_queued(g: &Ga10xGpu) -> bool {
    is_active(g) && inflight(g).is_ok_and(|n| n != 0)
}

/// Waits until `chunks` more pushes make no more than `limit` in flight ([`GPFIFO_ROOM`] or less). A failed semaphore
/// read fails closed.
fn drain_for(g: &mut Ga10xGpu, chunks: u32, limit: u32) -> Result<(), i32> {
    let room = limit.saturating_sub(chunks);
    if inflight(g)? <= room {
        return Ok(());
    }
    let target = g.scrub.last_submit.wrapping_sub(room);
    wait_seq(g, target, SCRUB_TIMEOUT_US)
}

/// The channel's zeroed USERD page: in the BAR1 window when it has room, where [`publish_gp_put_at`] writes `GP_PUT` as
/// stock does through its BAR1 mapping of USERD; elsewhere in the area otherwise, said once in the log, and `GP_PUT`
/// then goes through the BAR0 window (stock divergence SD-160).
#[inline(never)]
fn alloc_userd(g: &mut Ga10xGpu) -> Option<u64> {
    if let Some(pa) = g.mem.alloc_bar1_page() {
        return Some(pa);
    }
    let pa = g.mem.alloc(0x1000, 0x1000)?;
    ga10x_gsp::note(
        g.pci,
        b"CE scrubber USERD outside the BAR1 window, GP_PUT goes through BAR0 (USERD)\0",
        pa,
        0,
        0,
        0,
    );
    Some(pa)
}

/// Greedy multi-lane selector: picks up to 4 exposed non-GR async CEs (`9..=18`) with non-zero,
/// pairwise-disjoint `pce_mask`, choosing max `count_ones()` then highest engine index per step.
/// Falls back to 1 lane via `ce::select_async_ce_engine` (`mask = 0`) when no candidate reports a
/// non-zero mask.
fn select_async_ce_lanes(
    runlist: &[u8],
    runlist_valid: &[bool],
    mut exposed: impl FnMut(u32) -> bool,
    mut pce_mask_of: impl FnMut(u32) -> u32,
) -> ([(u32, u8, u32); 4], usize) {
    let gr_rl = if runlist_valid.get(1).copied().unwrap_or(false) {
        runlist.get(1).copied()
    } else {
        None
    };
    let mut cands = [(0u32, 0u8, 0u32); 10];
    let mut n = 0usize;
    for eng in 9u32..=18 {
        let idx = eng as usize;
        if !exposed(eng) || !runlist_valid.get(idx).copied().unwrap_or(false) {
            continue;
        }
        let Some(&rl) = runlist.get(idx) else {
            continue;
        };
        if gr_rl == Some(rl) {
            continue;
        }
        let mask = pce_mask_of(eng);
        if n < cands.len() {
            cands[n] = (eng, rl, mask);
            n += 1;
        }
    }
    let mut picked = [(0u32, 0u8, 0u32); 4];
    let mut count = 0usize;
    let mut used_pces = 0u32;
    let mut chosen_bits = 0u32;
    while count < 4 {
        let mut best_i: Option<usize> = None;
        let mut best_pces = 0u32;
        for (i, &(_eng, _rl, mask)) in cands.iter().enumerate().take(n) {
            if (chosen_bits & (1u32 << i)) != 0 {
                continue;
            }
            if mask == 0 || (used_pces & mask) != 0 {
                continue;
            }
            let pces = mask.count_ones();
            // Higher engine index comes later in `cands`, so `>=` tie-breaks toward higher engine.
            if pces >= best_pces {
                best_pces = pces;
                best_i = Some(i);
            }
        }
        let Some(bi) = best_i else {
            break;
        };
        chosen_bits |= 1u32 << bi;
        used_pces |= cands[bi].2;
        picked[count] = cands[bi];
        count += 1;
    }
    if count > 0 {
        return (picked, count);
    }
    if let Some((e, rl)) = ce::select_async_ce_engine(runlist, runlist_valid, exposed) {
        picked[0] = (e, rl, 0);
        return (picked, 1);
    }
    (picked, 0)
}

#[cfg(test)]
fn select_best_async_ce_engine(
    runlist: &[u8],
    runlist_valid: &[bool],
    exposed: impl FnMut(u32) -> bool,
    pce_mask_of: impl FnMut(u32) -> u32,
) -> Option<(u32, u8, u32)> {
    let (lanes, n) = select_async_ce_lanes(runlist, runlist_valid, exposed, pce_mask_of);
    (n > 0).then_some(lanes[0])
}

/// Maps a ring DMA buffer into `SCRUB_VAS`, allocates the kernel-privileged CE channel + CE
/// object, and schedules the channel. Shared by lane 0 (`init_inner`) and extra lanes.
#[allow(clippy::too_many_arguments)]
#[inline(never)]
fn alloc_ce_channel_objects(
    g: &mut Ga10xGpu,
    root: u64,
    ring_dma: u64,
    ring_bytes: u64,
    chan_class: u32,
    copy_class: u32,
    mthd_size: u64,
    engine: u32,
    chid: u32,
    gpfifo_va: u64,
    gpfifo_entries: u32,
    inst: u64,
    userd: u64,
    mthd_pa: u64,
    chan_h: u32,
    group_h: u32,
    ce_h: u32,
    chan_live: &mut bool,
) -> Result<(), i32> {
    let pages = ring_bytes / 0x1000;
    for page in 0..pages {
        g.mem.map4k(
            root,
            gpfifo_va + page * 0x1000,
            ring_dma + page * 0x1000,
            true,
        )?;
    }
    g.fb_flush()?;
    g.mem.tlb_invalidate(root)?;

    let l = objs::channel_layout(g);
    let mut pb = crate::ga10x_mem::params(l.bytes.max(120))?;
    // Kernel-privileged CE channel under SCRUB_DEVICE with implicit physical TSG.
    {
        let p = &mut pb.get()[..l.bytes];
        fw::zero(p);
        let e = |_| EINVAL;
        fw::wr64(p, 0x08, gpfifo_va).map_err(e)?;
        fw::wr32(p, 0x10, gpfifo_entries).map_err(e)?;
        let flags = (1u32 << 21) | ((chid / 8) << 12) | ((chid % 8) << 8) | (1 << 5);
        fw::wr32(p, 0x14, flags).map_err(e)?;
        fw::wr32(p, 0x1c, SCRUB_VAS).map_err(e)?;
        fw::wr32(p, l.engine_type, engine).map_err(e)?;
        objs::put_memdesc(p, l.instance_mem, inst, 0x1000, 2, 1)?;
        objs::put_memdesc(p, l.userd_mem, userd, 0x200, 2, 1)?;
        objs::put_memdesc(p, l.ramfc_mem, inst, 0x200, 2, 1)?;
        objs::put_memdesc(p, l.mthdbuf_mem, mthd_pa, mthd_size, 1, 0)?;
        fw::wr32(p, l.h_phys_channel_group, group_h).map_err(e)?;
        fw::wr32(p, l.internal_flags, 0x16).map_err(e)?; // PRIVILEGE KERNEL, notifiers NONE
        // SAFETY: `nv_rs_os_tgid` reads the current task's thread-group ID.
        fw::wr32(p, l.process_id, unsafe { objs::nv_rs_os_tgid() }).map_err(e)?;
        // Preserve `chan_live` whenever `rm_alloc_staged` published the request before a
        // transport error so callers keep backing and channel IDs reserved until retirement.
        match g.rm_alloc_staged(SCRUB_CLIENT, SCRUB_DEVICE, chan_h, chan_class, p) {
            Ok(0) => {
                *chan_live = true;
            }
            Ok(_) => return Err(EIO),
            Err((e, published)) => {
                if published {
                    *chan_live = true;
                }
                return Err(e);
            }
        }
    }
    // Allocate CE class object (`NVC0B5_ALLOCATION_PARAMETERS`: version=1, engineType=engine).
    {
        let mut ce_p = [0u8; 8];
        fw::wr32(&mut ce_p, 0, 1).map_err(|_| EINVAL)?;
        fw::wr32(&mut ce_p, 4, engine).map_err(|_| EINVAL)?;
        let st = g.rm_alloc(SCRUB_CLIENT, chan_h, ce_h, copy_class, &mut ce_p)?;
        if st != 0 {
            return Err(EIO);
        }
    }
    // Schedule channel (`NVA06F_CTRL_CMD_GPFIFO_SCHEDULE`: bEnable = 1).
    let mut sched_p = [1u8, 0, 0];
    let st = g.rm_control(SCRUB_CLIENT, chan_h, 0xa06f_0103, &mut sched_p)?;
    if st != 0 {
        return Err(EIO);
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
#[inline(never)]
fn init_extra_lane(
    g: &mut Ga10xGpu,
    idx: usize,
    root: u64,
    chan_class: u32,
    copy_class: u32,
    mthd_size: u64,
    engine: u32,
    runlist: u8,
) -> Result<(), i32> {
    reset_extra_lane_cursor(&mut g.scrub.extra[idx]);
    let chid = g.objs.alloc_internal_chid().ok_or(ENOSPC)?;
    g.scrub.extra[idx].chid = chid;
    g.scrub.extra[idx].engine = engine;
    g.scrub.extra[idx].work_token = objs::work_submit_token_for(g, runlist, chid);

    let inst = g.mem.alloc(0x1000, 0x1000).ok_or(ENOMEM)?;
    g.scrub.extra[idx].inst_pa = inst;
    let userd = alloc_userd(g).ok_or(ENOMEM)?;
    g.scrub.extra[idx].userd_pa = userd;
    let mthd_pa = g.sys.alloc(mthd_size)?;
    g.scrub.extra[idx].mthd_pa = mthd_pa;
    g.scrub.extra[idx].mthd_size = mthd_size;

    g.sys.alloc_dma_buf(&mut g.scrub.extra[idx].ring, EXTRA_RING_BYTES)?;
    let ring_dma = g.scrub.extra[idx].ring.addr();
    let va_base = extra_gpfifo_va(idx);
    let mut chan_live = false;
    let res = alloc_ce_channel_objects(
        g,
        root,
        ring_dma,
        EXTRA_RING_BYTES,
        chan_class,
        copy_class,
        mthd_size,
        engine,
        chid,
        va_base,
        EXTRA_GPFIFO_ENTRIES,
        inst,
        userd,
        mthd_pa,
        SCRUB_CHAN_EXTRA_BASE + idx as u32,
        SCRUB_GROUP_EXTRA_BASE + idx as u32,
        SCRUB_CE_EXTRA_BASE + idx as u32,
        &mut chan_live,
    );
    g.scrub.extra[idx].chan_live = chan_live;
    res?;
    g.arm_scrub_watch(chid);
    // SAFETY: caller holds `nv_rs_rmapi_node_lock`, serializing `SCRUB_PB_WORDS`.
    let words = unsafe { slot_scratch() };
    let dwords = ce::encode_init_push_class(copy_class, extra_sem_va(idx), 1, words)
        .ok_or(EINVAL)?;
    submit_push_extra(g, idx, dwords, 1, 0)?;
    if !ga10x_gsp::poll_sleep(INIT_TIMEOUT_US, || {
        if g.has_pending_gsp_msgq() {
            let _ = g.drain_gsp_msgq();
        }
        if g.scrub_rc_pending() {
            return true;
        }
        read_ring_sem(g, &g.scrub.extra[idx].ring, EXTRA_SEM_OFF) == Some(1)
    }) || g.scrub_rc_pending()
    {
        return Err(ETIMEDOUT);
    }
    g.scrub.extra[idx].live = true;
    g.scrub.extra[idx].last_submit = 1;
    g.scrub.extra[idx].prev_done = 1;
    g.scrub.extra[idx].busy_floor = 1;
    Ok(())
}

#[inline(never)]
fn init_inner(g: &mut Ga10xGpu) -> Result<(), i32> {
    let (chan_class, copy_class) = g.scrub_ce_classes().ok_or(EINVAL)?;
    let (ic, is) = (g.mem.info.client, g.mem.info.subdevice);
    let exposed = g.mem.exposed_engines();
    let runlist_snap = g.runlist;
    let valid_snap = g.runlist_valid;
    let (candidates, cand_count) = select_async_ce_lanes(
        &runlist_snap,
        &valid_snap,
        |e| exposed.contains(e),
        |e| {
            let mut pce_b = [0u8; 8];
            let _ = fw::wr32(&mut pce_b, 0, e);
            let r = g.rm_control_with_copyback(ic, is, 0x2080_2a02, &mut pce_b);
            let mask = match r {
                Ok((0, true)) => fw::rd32(&pce_b, 4).unwrap_or(0),
                _ => 0,
            };
            let rl = runlist_snap.get(e as usize).copied().unwrap_or(0xff);
            ga10x_gsp::note(
                g.pci,
                b"CE scrubber candidate (engine, runlist, pce_mask, rc)\0",
                u64::from(e),
                u64::from(rl),
                u64::from(mask),
                u64::from(r.map(|(st, _)| st).unwrap_or(u32::MAX)),
            );
            mask
        },
    );
    if cand_count == 0 {
        return Err(ENOSPC);
    }
    let (engine, runlist, pce_mask0) = candidates[0];
    let mut pce_union = pce_mask0;

    let mut mthd_sz_b = [0u8; 4];
    let st = g.rm_control(ic, is, 0x2080_2a08, &mut mthd_sz_b)?;
    let mthd_size = u64::from(nv_rs_core::le::idx::u32(&mthd_sz_b, 0));
    if st != 0 || mthd_size == 0 || mthd_size > 0x4_0000 {
        return Err(EIO);
    }

    let chid = g.objs.alloc_internal_chid().ok_or(ENOSPC)?;
    g.clear_scrub_watch();
    g.scrub.chid = chid;
    g.arm_scrub_watch(chid);
    g.scrub.engine = engine;
    g.scrub.copy_class = copy_class;
    g.scrub.work_token = objs::work_submit_token_for(g, runlist, chid);

    g.scrub.inst_pa = g.mem.alloc(0x1000, 0x1000).ok_or(ENOMEM)?;
    g.scrub.userd_pa = alloc_userd(g).ok_or(ENOMEM)?;
    g.scrub.mthd_pa = g.sys.alloc(mthd_size)?;
    g.scrub.mthd_size = mthd_size;

    g.sys.alloc_dma_buf(&mut g.scrub.ring, RING_BYTES)?;
    let ring_dma = g.scrub.ring.addr();

    let mut pb = crate::ga10x_mem::params(120)?;

    // 1. Private internal GSP-RM client, device, subdevice, and kernel-managed VA space.
    {
        g.scrub.client_live = true;
        if client_alloc(g, SCRUB_CLIENT, pb.get())? != 0 {
            g.scrub.client_live = false;
            return Err(EIO);
        }
    }
    objects_alloc(
        g,
        SCRUB_CLIENT,
        pb.get(),
        &[
            (SCRUB_CLIENT, SCRUB_DEVICE, 0x80, 0x38),
            (SCRUB_DEVICE, SCRUB_SUBDEV, 0x2080, 4),
            (SCRUB_DEVICE, SCRUB_VAS, 0x90f1, 0x38),
        ],
    )?;

    let (st, root) = objs::vas_kernel_side(g, SCRUB_CLIENT, SCRUB_DEVICE, SCRUB_VAS, 0)?;
    if st != 0 {
        return Err(EIO);
    }
    let (_, space_id) =
        objs::vas_root_and_space_id(g, SCRUB_CLIENT, SCRUB_VAS).unwrap_or((root, 0));
    g.scrub.vas_root = root;
    g.scrub.vas_space_id = space_id;
    g.scrub.vas_unretired = false;

    // The GPFIFO, one pushbuffer slot per GPFIFO entry, semaphore page, CE channel, and schedule.
    let (inst, userd, mthd_pa) = (g.scrub.inst_pa, g.scrub.userd_pa, g.scrub.mthd_pa);
    let mut chan_live = false;
    let res = alloc_ce_channel_objects(
        g,
        root,
        ring_dma,
        RING_BYTES,
        chan_class,
        copy_class,
        mthd_size,
        engine,
        chid,
        SCRUB_GPFIFO_VA,
        GPFIFO_ENTRIES,
        inst,
        userd,
        mthd_pa,
        SCRUB_CHAN,
        SCRUB_GROUP,
        SCRUB_CE,
        &mut chan_live,
    );
    g.scrub.chan_live = chan_live;
    res?;

    // 6. Self-test: SET_OBJECT(copy_class) on subchannel 4 + 1-word semaphore release (seq = 1).
    // SAFETY: the caller holds the RM API node's lock, and the scratch is not used past the encoding.
    let dwords = unsafe {
        ce::encode_init_push_class(copy_class, SCRUB_SEM_VA, 1, slot_scratch())
    }
    .ok_or(EINVAL)?;
    submit_and_wait(g, dwords, 1, INIT_TIMEOUT_US)?;

    g.scrub.channel = g.scrub.channel.wrapping_add(1);
    g.scrub.state = STATE_ACTIVE;
    g.scrub.extra_count = 0;
    let extra_limit = (cand_count.saturating_sub(1)).min(MAX_EXTRA_LANES);
    for c_idx in 0..extra_limit {
        let (eng_k, rl_k, mask_k) = candidates[1 + c_idx];
        let slot_k = g.scrub.extra_count as usize;
        if let Err(e) = init_extra_lane(
            g,
            slot_k,
            root,
            chan_class,
            copy_class,
            mthd_size,
            eng_k,
            rl_k,
        ) {
            ga10x_gsp::note(
                g.pci,
                b"CE scrubber extra lane skipped (idx, engine, errno)\0",
                slot_k as u64,
                u64::from(eng_k),
                e as u64,
                0,
            );
            if g.scrub.extra[slot_k].chan_live {
                let mut stop_p = [1u8];
                let _ = g.rm_control(
                    SCRUB_CLIENT,
                    SCRUB_CHAN_EXTRA_BASE + slot_k as u32,
                    0xa06f_0112,
                    &mut stop_p,
                );
                let freed = g.rm_free(
                    SCRUB_CLIENT,
                    SCRUB_DEVICE,
                    SCRUB_CHAN_EXTRA_BASE + slot_k as u32,
                );
                if matches!(freed, Ok(0 | 0x23 | 0x33 | 0x57)) {
                    g.scrub.extra[slot_k].chan_live = false;
                } else {
                    // Firmware may still reference this lane's backing and channel ID; keep
                    // them reserved for `retire()` / `free_ring_after_gsp_stop()` and stop
                    // creating further extra lanes so `slot_k` is never reused.
                    ga10x_gsp::error(
                        g.pci,
                        b"CE scrubber extra lane free failed (idx, status, errno), retaining slot\0",
                        slot_k as u64,
                        u64::from(freed.unwrap_or(u32::MAX)),
                        freed.err().unwrap_or(0) as u64,
                        0,
                    );
                    break;
                }
            }
            if !g.scrub.extra[slot_k].chan_live {
                g.disarm_scrub_watch(g.scrub.extra[slot_k].chid);
                release_extra_lane_resources(g, slot_k);
            }
            continue;
        }
        pce_union |= mask_k;
        g.scrub.extra_count += 1;
    }
    ga10x_gsp::note(
        g.pci,
        b"CE scrubber active (engine, class, chid, token)\0",
        u64::from(engine),
        u64::from(copy_class),
        u64::from(chid),
        u64::from(g.scrub.work_token),
    );
    if g.scrub.extra_count > 0 {
        ga10x_gsp::note(
            g.pci,
            b"CE scrubber multi-lane active (lanes, pce_mask_union, eng1, eng2)\0",
            u64::from(1 + g.scrub.extra_count),
            u64::from(pce_union),
            u64::from(g.scrub.extra[0].engine),
            u64::from(g.scrub.extra[1].engine),
        );
    }
    Ok(())
}

#[inline(never)]
fn ensure_init(g: &mut Ga10xGpu) {
    if g.scrub.state != STATE_UNINIT {
        return;
    }
    if let Err(e) = init_inner(g) {
        ga10x_gsp::note(
            g.pci,
            b"CE scrubber disabled, falling back to CPU zero (errno, engine, class)\0",
            e as u64,
            u64::from(g.scrub.engine),
            u64::from(g.scrub.copy_class),
            0,
        );
        let _ = retire(g);
    }
}

/// Encodes one pipelined physical VRAM zero-fill push into `SCRUB_PB_WORDS` with the Turing+
/// scrubber policy (`disable_plc = true`, `use_16b = true`). Stock 580.178.04 `_scrubMemory`
/// (`kernel/gpu/mem_mgr/mem_scrub.c:1084`) asks for the same pipelined memset; see
/// [`ce::encode_phys_memset_zero_push_pipelined`] for the completion rule and its evidence.
fn encode_scrub_push_at(phys: u64, bytes: u64, sem_va: u64, seq: u32) -> Option<(usize, u64)> {
    // SAFETY: Caller holds exclusive `&mut Ga10xGpu` under the RM API lock, serializing `SCRUB_PB_WORDS`.
    let words = unsafe { slot_scratch() };
    ce::encode_phys_memset_zero_push_pipelined(
        phys,
        bytes.min(SCRUB_PUSH_BYTES),
        sem_va,
        seq,
        true,
        true,
        words,
    )
}

fn encode_scrub_push(_g: &mut Ga10xGpu, phys: u64, bytes: u64, seq: u32) -> Option<(usize, u64)> {
    encode_scrub_push_at(phys, bytes, SCRUB_SEM_VA, seq)
}

#[inline]
fn ring_limit(g: &Ga10xGpu) -> u32 {
    if g.scrub.extra_count > 0 {
        EXTRA_GPFIFO_ROOM
    } else {
        GPFIFO_ROOM
    }
}

/// Zeroes `[phys, phys + bytes)` of physical VRAM using the hardware CE scrubber when available,
/// falling back to `Ga10xMem::zero` (BAR1 / PRAMIN) if the CE scrubber is unavailable or
/// `SCRUB_CLIENT` is confirmed stopped. Fails closed (`Err(ETIMEDOUT)`) only if `SCRUB_CLIENT`
/// remains live so an in-flight CE write could still target the range. Retained `SCRUB_VAS`
/// resources are retried opportunistically without blocking CPU zeroing, while keeping old
/// scrubber backing retained and CE `rearm` blocked until `SCRUB_VAS` retires.
#[inline(never)]
pub(crate) fn zero_vram(g: &mut Ga10xGpu, phys: u64, bytes: u64) -> Result<(), i32> {
    if bytes == 0 {
        return Ok(());
    }
    if g.scrub.state == STATE_UNINIT {
        ensure_init(g);
    }
    if g.scrub.state != STATE_ACTIVE {
        // A timed-out physical write can still target a range returned by a
        // later allocation while `SCRUB_CLIENT` is live. Once GSP-RM confirms
        // `SCRUB_CLIENT` stopped, CPU zeroing is safe even if `SCRUB_VAS` TLB
        // invalidation is still pending (old backing stays retained and `rearm`
        // stays blocked until `SCRUB_VAS` retires).
        if g.scrub.client_live {
            let _ = retire(g);
            if g.scrub.client_live {
                return Err(ETIMEDOUT);
            }
        } else if (scrub_vas_unretired(g) || has_retained_resources(g)) && release_resources(g) {
            g.scrub.retire_clean = true;
            // RMAPI may already have consumed the initial stop notification
            // while VAS retirement was pending. Wake settlement once more.
            g.scrub.needs_release = true;
        }
        return g.mem.zero(phys, bytes);
    }

    let mut cur = phys;
    let mut rem = bytes;
    while rem > 0 {
        let seq = g.scrub.last_submit.wrapping_add(1).max(1);
        let Some((dwords, covered)) = encode_scrub_push(g, cur, rem, seq) else {
            return g.mem.zero(cur, rem);
        };
        if dwords == 0 || covered == 0 {
            return g.mem.zero(cur, rem);
        }
        let limit = ring_limit(g);
        if let Err(e) = drain_for(g, 1, limit) {
            let _ = retire(g);
            return if !g.scrub.client_live {
                g.mem.zero(cur, rem)
            } else {
                Err(e)
            };
        }
        if let Err(e) = submit_and_wait(g, dwords, seq, SCRUB_TIMEOUT_US) {
            ga10x_gsp::error(
                g.pci,
                b"CE scrubber timeout/error, retiring (errno, phys, bytes, seq)\0",
                e as u64,
                cur,
                covered,
                u64::from(seq),
            );
            let _ = retire(g);
            return if !g.scrub.client_live {
                g.mem.zero(cur, rem)
            } else {
                Err(ETIMEDOUT)
            };
        }
        cur = cur.wrapping_add(covered);
        rem -= covered;
    }
    Ok(())
}

/// Copies between video memory and system memory on the scrub channel and waits for the end.
/// Only `Done` makes the destination valid. The caller keeps both ends allocated on `RetirePending { submitted: true }`:
/// the copy engine may still be writing.
#[inline(never)]
pub(crate) fn copy(g: &mut Ga10xGpu, path: ce::CopyPath<'_>) -> ce::ScrubCeOutcome {
    if !activate(g) {
        return if g.scrub.client_live {
            ce::ScrubCeOutcome::RetirePending { submitted: false }
        } else {
            ce::ScrubCeOutcome::Unavailable
        };
    }
    let Some(bytes) = path.copy_size() else {
        return ce::ScrubCeOutcome::Unavailable;
    };
    let mut done = 0;
    while done < bytes {
        let seq = g.scrub.last_submit.wrapping_add(1).max(1);
        // SAFETY: All entry points run under `nv_rs_rmapi_node_lock`, serializing exclusive
        // access to `SCRUB_PB_WORDS` for the duration of `encode_copy_at`.
        let encoded = unsafe {
            let words = &mut *core::ptr::addr_of_mut!(SCRUB_PB_WORDS);
            ce::encode_copy_at(path, done, SCRUB_SEM_VA, seq, words)
        };
        // Every earlier push has completed, so nothing of this copy is in flight here.
        let Some((dwords, covered)) = encoded.filter(|&(_, n)| n != 0 && n <= bytes - done) else {
            return ce::ScrubCeOutcome::Unavailable;
        };
        let limit = ring_limit(g);
        if let Err(e) =
            drain_for(g, 1, limit).and_then(|()| submit_and_wait(g, dwords, seq, SCRUB_TIMEOUT_US))
        {
            ga10x_gsp::error(
                g.pci,
                b"CE copy timeout/error, retiring the scrub channel (errno, bytes done, bytes, seq)\0",
                e as u64,
                done,
                bytes,
                u64::from(seq),
            );
            let _ = retire(g);
            return if g.scrub.client_live {
                ce::ScrubCeOutcome::RetirePending { submitted: true }
            } else {
                ce::ScrubCeOutcome::Unavailable
            };
        }
        done += covered;
    }
    ce::ScrubCeOutcome::Done
}

/// [`objs::set_space_running`] through a client of its own, made for a stop and freed after the start: a failed copy
/// frees the copy channel's client, and the stopped channels must start then too.
#[inline(never)]
pub(crate) fn set_space_running(
    g: &mut Ga10xGpu,
    space: u64,
    run: bool,
    space_of: &dyn Fn(u32, u32, u32) -> u64,
) -> Result<(), i32> {
    let client = if run { Ok(()) } else { stop_client_alloc(g) };
    let send = |g: &mut Ga10xGpu| {
        objs::set_space_running(g, space, run, space_of, |g, params| {
            g.rm_control(STOP_CLIENT, STOP_SUBDEV, objs::FIFO_DISABLE_CHANNELS, params)
        })
    };
    let mut set = client.and_then(|()| send(g));
    if run && set.is_err() {
        // Also a later try, whose client the one before has freed. Where it still exists, only the call is new.
        let _ = stop_client_alloc(g);
        set = send(g);
    }
    if let Err(e) = set {
        ga10x_gsp::error(
            g.pci,
            b"could not stop or start the channels of a VA space (errno, start, space)\0",
            e as u64,
            u64::from(run),
            space,
            0,
        );
    }
    if run {
        let _ = g.rm_free(STOP_CLIENT, 0, STOP_CLIENT);
    }
    set
}

fn stop_client_alloc(g: &mut Ga10xGpu) -> Result<(), i32> {
    let mut pb = crate::ga10x_mem::params(120)?;
    if client_alloc(g, STOP_CLIENT, pb.get())? != 0 {
        // The free after an earlier start may have failed: free that client now and try once more.
        let _ = g.rm_free(STOP_CLIENT, 0, STOP_CLIENT);
        if client_alloc(g, STOP_CLIENT, pb.get())? != 0 {
            return Err(EIO);
        }
    }
    objects_alloc(
        g,
        STOP_CLIENT,
        pb.get(),
        &[
            (STOP_CLIENT, STOP_DEVICE, 0x80, 0x38),
            (STOP_DEVICE, STOP_SUBDEV, 0x2080, 4),
        ],
    )
}

/// Allocates `(parent, object, class, length)` under `client` with zeroed parameters.
fn objects_alloc(
    g: &mut Ga10xGpu,
    client: u32,
    params: &mut [u8],
    objects: &[(u32, u32, u32, usize)],
) -> Result<(), i32> {
    for &(parent, object, class, len) in objects {
        let p = &mut params[..len];
        fw::zero(p);
        if g.rm_alloc(client, parent, object, class, p)? != 0 {
            return Err(EIO);
        }
    }
    Ok(())
}

/// A client of the kernel in GSP-RM; its status. `params` has at least 120 bytes.
fn client_alloc(g: &mut Ga10xGpu, client: u32, params: &mut [u8]) -> Result<u32, i32> {
    let p = &mut params[..120];
    fw::zero(p);
    fw::wr32(p, 0, client).map_err(|_| EINVAL)?;
    fw::wr32(p, 4, u32::MAX).map_err(|_| EINVAL)?;
    fw::copy(&mut p[8..17], b"nvidia_rs");
    g.rm_alloc(client, 0, client, 0, p)
}

/// Whether no copy of [`copy`] can still write: tries to stop a client that a failed copy left behind.
pub(crate) fn copy_retired(g: &mut Ga10xGpu) -> bool {
    !client_may_write(g) || {
        let _ = retire(g);
        !g.scrub.client_live
    }
}

/// Brings the CE scrubber up. False when it cannot be used (init failed, or a previous
/// retire left it failed). Does not submit the heap scrub.
#[inline(never)]
pub(crate) fn activate(g: &mut Ga10xGpu) -> bool {
    if g.scrub.state == STATE_UNINIT {
        ensure_init(g);
    }
    g.scrub.state == STATE_ACTIVE && g.scrub.ring.live
}

pub(crate) fn is_active(g: &Ga10xGpu) -> bool {
    g.scrub.state == STATE_ACTIVE && g.scrub.ring.live
}

/// This `Ga10xGpu` has not started a scrub channel, so a still-armed memory table
/// belongs to the previous channel. Fresh VRAM is not assumed zero: the first arm
/// of a load zeros the free client heap (`channel::zero_client_heap`).
pub(crate) fn is_fresh(g: &Ga10xGpu) -> bool {
    g.scrub.state == STATE_UNINIT && !g.scrub.client_live && !scrub_vas_unretired(g)
}

/// Drains the GSP queue, then reads the semaphore. `None` when the channel is not
/// active, an RC is already in the queue, or the read fails. The init self-test
/// waits through [`read_sem`] before the state is published; this does not.
pub(crate) fn sample(g: &mut Ga10xGpu) -> Option<u32> {
    let _ = g.drain_gsp_msgq();
    if !is_active(g) {
        return None;
    }
    read_sem(g)
}

/// Whether nothing is left to wait for: scrub `seq` of the channel with the number `channel` has ended, or that channel
/// has stopped or was made anew.
pub(crate) fn wait_over(g: &mut Ga10xGpu, channel: u32, seq: u32) -> bool {
    g.scrub.channel != channel || sample(g).is_none_or(|done| ce::scrub_seq_reached(done, seq))
}

/// Consumes a scrub-channel RC or a retire the RM node has not handled yet.
/// `Some(true)`: the client is stopped (`SCRUB_VAS` may still be quarantined, so
/// `retired_clean` stays `false` and re-arming stays blocked until it retires).
/// `Some(false)`: it may still be writing. `None`: nothing to retire. Clears
/// `needs_release` when it returns `Some`.
pub(crate) fn take_fault(g: &mut Ga10xGpu) -> Option<bool> {
    let _ = g.drain_gsp_msgq();
    if g.scrub_rc_pending() {
        g.clear_scrub_rc();
        let _ = retire(g);
        g.scrub.needs_release = false;
        return Some(!g.scrub.client_live);
    }
    if g.scrub.needs_release {
        let stopped = !g.scrub.client_live;
        g.scrub.needs_release = false;
        return Some(stopped);
    }
    // A failed rm_free left the client live: always re-check whether SCRUB_CLIENT has stopped.
    // Once SCRUB_CLIENT is stopped and only SCRUB_VAS TLB invalidation remains quarantined,
    // rate-limit retirement retries independently of ordinary allocator settlement so a stuck
    // invalidate cannot stall other RMAPI clients on every allocation or free.
    if client_may_write(g) {
        let _ = retire(g);
        g.scrub.needs_release = false;
        return Some(!g.scrub.client_live);
    }
    if g.scrub.state == STATE_FAILED && !g.scrub.client_live && !g.scrub.retire_clean {
        // After a global retry clears `vas_unretired`, bypass the invalidation cooldown so
        // settlement finishes freeing the retained scrubber backing right away.
        let ready = !scrub_vas_unretired(g) || ga10x_gsp::now_ns() >= g.scrub.vas_retry_after_ns;
        if ready && release_resources(g) {
            g.scrub.retire_clean = true;
            return Some(true);
        }
    }
    None
}

/// Whether the scrubber client has stopped while `SCRUB_VAS` invalidation is still pending,
/// so RMAPI can keep allocations on checked CPU zeroing without permanently closing CE scrub.
pub(crate) fn vas_retire_pending(g: &Ga10xGpu) -> bool {
    g.scrub.state == STATE_FAILED && !g.scrub.client_live && scrub_vas_unretired(g)
}

pub(crate) fn retired_clean(g: &Ga10xGpu) -> bool {
    g.scrub.retire_clean
}

/// Retire ran and GSP-RM has not yet confirmed `SCRUB_CLIENT` stopped (the CE
/// may still be writing VRAM). Distinct from [`unclean`], which also includes a
/// stopped client whose `SCRUB_VAS` TLB invalidation is still quarantined.
pub(crate) fn client_may_write(g: &Ga10xGpu) -> bool {
    g.scrub.state == STATE_FAILED && g.scrub.client_live
}

/// Retire ran and `SCRUB_CLIENT` is still live or `SCRUB_VAS` is still quarantined.
pub(crate) fn unclean(g: &Ga10xGpu) -> bool {
    g.scrub.state == STATE_FAILED && (g.scrub.client_live || scrub_vas_unretired(g))
}

/// Waits for `seq`. A timeout leaves the channel and its spans to the CE, as stock
/// `_waitForPayload` returns `NV_ERR_TIMEOUT` without tearing the scrubber down. An RC
/// or a failed semaphore read retires it.
#[inline(never)]
pub(crate) fn wait(g: &mut Ga10xGpu, seq: u32) -> Result<(), i32> {
    if g.scrub.state != STATE_ACTIVE || !g.scrub.ring.live {
        return Err(EINVAL);
    }
    match wait_seq(g, seq, SCRUB_TIMEOUT_US) {
        Ok(()) => Ok(()),
        Err(ETIMEDOUT) => Err(ETIMEDOUT),
        Err(e) => {
            let _ = retire(g);
            Err(e)
        }
    }
}

/// Stops the channel. Later allocs use the CPU zero path.
pub(crate) fn fail(g: &mut Ga10xGpu) {
    let _ = retire(g);
}

pub(crate) fn noted_len() -> usize {
    // SAFETY: All entry points in this module run under `nv_rs_rmapi_node_lock` (module doc),
    // serializing reads and writes of `NOTED_LEN`.
    unsafe { *core::ptr::addr_of!(NOTED_LEN) }
}

pub(crate) fn noted_chunk(i: usize) -> (u64, u64, u32) {
    // SAFETY: Serialized by `nv_rs_rmapi_node_lock`. The guard below checks `i < NOTED_LEN`,
    // and `submit_range` maintains the bounded-publication invariant `NOTED_LEN <= NOTED_MAX`,
    // so indexing `NOTED[i]` is in bounds.
    unsafe {
        if i >= *core::ptr::addr_of!(NOTED_LEN) {
            return (0, 0, 0);
        }
        let chunk = (*core::ptr::addr_of!(NOTED))[i];
        (chunk.base, chunk.len, chunk.seq)
    }
}

/// Submits an async zero of `[base, base + bytes)` as one seq per [`ce::MAX_PUSH_BYTES`] chunk.
/// The chunk list is visible through [`noted_len`] / [`noted_chunk`] only after every push
/// succeeds. A range the chunk log cannot name returns `ENOMEM`, and a full GPFIFO that
/// does not drain before anything is pushed returns `ETIMEDOUT`; both leave the channel up
/// (stock `scrubSubmitPages` does not tear down on a full queue). Any other failure
/// retires the channel and leaves the list empty.
#[inline(never)]
pub(crate) fn submit_range(g: &mut Ga10xGpu, base: u64, bytes: u64) -> Result<(), i32> {
    // SAFETY: All entry points in this module run under `nv_rs_rmapi_node_lock`, serializing
    // access to `NOTED_LEN`.
    unsafe {
        *core::ptr::addr_of_mut!(NOTED_LEN) = 0;
    }
    if bytes == 0 {
        return Ok(());
    }
    if g.scrub.state != STATE_ACTIVE || !g.scrub.ring.live {
        return Err(EINVAL);
    }
    let _ = g.drain_gsp_msgq();
    if g.scrub_rc_pending() {
        return Err(EIO);
    }
    let lanes = 1usize + g.scrub.extra_count as usize;
    let cur_inflight = inflight(g).unwrap_or(0);
    let use_multi = should_use_multi_lane(lanes, bytes, cur_inflight);
    let wave_bytes = if use_multi {
        (lanes as u64).saturating_mul(SCRUB_LANE_CHUNK_BYTES)
    } else {
        SCRUB_PUSH_BYTES
    };
    let max_bytes = (NOTED_MAX as u64).saturating_mul(wave_bytes);
    // The chunk log cannot name this range. Leave the channel up. The caller
    // sync-zeros this one range; later frees still go through the CE.
    if bytes > max_bytes {
        return Err(ENOMEM);
    }
    let limit = ring_limit(g);
    let chunks = bytes.div_ceil(wave_bytes) as u32;
    // Nothing of this range is pushed yet, so the caller sync-zeros it and the CE
    // keeps the earlier spans.
    if let Err(e) = drain_for(g, chunks, limit) {
        if e != ETIMEDOUT {
            let _ = retire(g);
        }
        return Err(e);
    }
    let mut cur = base;
    let mut rem = bytes;
    let mut n = 0usize;
    let mut ring_dirty = [false; 4];
    let mut extra_seeded = [false; MAX_EXTRA_LANES];
    let min_stripe = (lanes as u64).saturating_mul(SCRUB_STRIPE_MIN_PER_LANE);
    while rem > 0 {
        let prev_global = g.scrub.last_submit;
        let seq = prev_global.wrapping_add(1).max(1);
        let covered = if use_multi && rem >= min_stripe {
            let wave = rem.min(wave_bytes);
            let share = stripe_share(wave, lanes);
            if n >= NOTED_MAX {
                return fail_submit(g, EINVAL);
            }
            if let Err(e) = flush_if_congested(g, &mut ring_dirty, limit) {
                return fail_submit(g, e);
            }
            if let Err(e) = drain_for(g, 1, limit) {
                return fail_submit(g, e);
            }
            let Some((dwords0, cov0)) = encode_scrub_push_at(cur, share, SCRUB_SEM_VA, seq) else {
                return fail_submit(g, EINVAL);
            };
            if dwords0 == 0 || cov0 != share {
                return fail_submit(g, EINVAL);
            }
            if let Err(e) = stage_push_lane0(g, dwords0, seq) {
                return fail_submit(g, e);
            }
            ring_dirty[0] = true;
            let extra_n = g.scrub.extra_count as usize;
            for (k, seeded) in extra_seeded.iter_mut().enumerate().take(extra_n) {
                let (off, len) = stripe_span(wave, lanes, k + 1);
                let Some((dw, cov)) =
                    encode_scrub_push_at(cur.wrapping_add(off), len, extra_sem_va(k), seq)
                else {
                    return fail_submit(g, EINVAL);
                };
                if dw == 0 || cov != len {
                    return fail_submit(g, EINVAL);
                }
                let seed = !*seeded;
                if let Err(e) = stage_push_extra(g, k, dw, seq, prev_global, seed) {
                    return fail_submit(g, e);
                }
                *seeded = true;
                ring_dirty[1 + k] = true;
            }
            wave
        } else {
            let Some((dwords, covered)) = encode_scrub_push(g, cur, rem, seq) else {
                return fail_submit(g, EINVAL);
            };
            if dwords == 0 || covered == 0 || covered > rem || n >= NOTED_MAX {
                return fail_submit(g, EINVAL);
            }
            if let Err(e) = flush_if_congested(g, &mut ring_dirty, limit) {
                return fail_submit(g, e);
            }
            // A short chunk makes more pushes than `bytes / MAX_PUSH_BYTES`. Drain again so
            // the GPFIFO is not overrun. The PMA spec does not describe this ring.
            if let Err(e) = drain_for(g, 1, limit) {
                return fail_submit(g, e);
            }
            if let Err(e) = stage_push_lane0(g, dwords, seq) {
                return fail_submit(g, e);
            }
            ring_dirty[0] = true;
            covered
        };
        // Kick wave 0 immediately so the GPU starts zeroing while waves 1..N are staged;
        // batch doorbells for all subsequent waves until the end of `submit_range`.
        if n == 0 && let Err(e) = flush_dirty_doorbells(g, &mut ring_dirty) {
            return fail_submit(g, e);
        }
        // SAFETY: Serialized by `nv_rs_rmapi_node_lock` (module doc); `n < NOTED_MAX` was
        // verified above.
        unsafe {
            (*core::ptr::addr_of_mut!(NOTED))[n] = NotedChunk {
                base: cur,
                len: covered,
                seq,
            };
        }
        n += 1;
        cur = cur.wrapping_add(covered);
        rem -= covered;
    }
    if let Err(e) = flush_dirty_doorbells(g, &mut ring_dirty) {
        return fail_submit(g, e);
    }
    // SAFETY: Serialized by `nv_rs_rmapi_node_lock` (module doc); `n <= NOTED_MAX`.
    unsafe {
        *core::ptr::addr_of_mut!(NOTED_LEN) = n;
    }
    Ok(())
}

/// [`submit_range`] in pieces the chunk log can name, passing every chunk to `note`.
/// False: a submit or a note failed. The caller retires the channel.
#[inline(never)]
pub(crate) fn submit_noted(
    g: &mut Ga10xGpu,
    base: u64,
    bytes: u64,
    note: &mut dyn FnMut(u64, u64, u32) -> bool,
) -> bool {
    let lanes = 1usize + g.scrub.extra_count as usize;
    let wave_bytes = if lanes > 1 {
        SCRUB_PUSH_BYTES.min((lanes as u64).saturating_mul(SCRUB_LANE_CHUNK_BYTES))
    } else {
        SCRUB_PUSH_BYTES
    };
    let piece_max = (NOTED_MAX as u64).saturating_mul(wave_bytes);
    let mut cur = base;
    let mut rem = bytes;
    while rem > 0 {
        let piece = rem.min(piece_max);
        if submit_range(g, cur, piece).is_err() {
            return false;
        }
        let mut i = 0;
        while i < noted_len() {
            let (chunk_base, chunk_len, seq) = noted_chunk(i);
            if !note(chunk_base, chunk_len, seq) {
                return false;
            }
            i += 1;
        }
        cur = cur.wrapping_add(piece);
        rem -= piece;
    }
    true
}

/// CPU-zero `[phys, phys + bytes)`. Does not start or use the copy engine: a timed-out
/// CE is the reason this path exists, and waiting on it again is how one timeout used
/// to stick for the rest of the boot.
#[inline(never)]
pub(crate) fn sync_zero_vram(g: &mut Ga10xGpu, phys: u64, bytes: u64) -> Result<(), i32> {
    if bytes == 0 {
        return Ok(());
    }
    g.mem.zero(phys, bytes)
}

/// After a clean stop, build a new scrub channel. False when the old client is still
/// live or the new channel does not come up. `gp_put` is reset: the new GPFIFO starts
/// at 0, and a stale put would skip the first entries.
#[inline(never)]
pub(crate) fn rearm(g: &mut Ga10xGpu) -> bool {
    if g.scrub.client_live {
        return false;
    }
    if !release_resources(g) {
        return false;
    }
    if g.scrub.state == STATE_FAILED {
        g.scrub.state = STATE_UNINIT;
        g.scrub.needs_release = false;
        g.scrub.retire_clean = false;
        g.scrub.gp_put = 0;
        g.scrub.seq = 0;
        g.scrub.last_submit = 0;
    }
    activate(g)
}

/// Result of [`teardown`]. `waited` is the destruct wait. `client_stopped` is retire.
/// `reached` is the semaphore after that wait and before retire. `None`: not sampled.
pub(crate) struct ScrubDown {
    pub client_stopped: bool,
    pub waited: bool,
    pub reached: Option<u32>,
}

/// `waited` is true only when this teardown waited out an active submit, or when
/// nothing was submitted. A channel already in [`STATE_FAILED`] was not waited on.
#[inline(never)]
fn destruct_wait(g: &mut Ga10xGpu) -> (bool, Option<u32>) {
    let failed = g.scrub.state == STATE_FAILED;
    let can_wait = g.scrub.state == STATE_ACTIVE && g.scrub.ring.live && g.scrub.last_submit != 0;
    let wait_ok = if can_wait {
        wait_seq(g, g.scrub.last_submit, SCRUB_TIMEOUT_US).is_ok()
    } else {
        false
    };
    // After the wait, before retire. Retire would make [`sample`] return None.
    let reached = sample(g);
    (
        nv_rs_core::rmapi::channel::scrub_destruct_waited(failed, can_wait, wait_ok),
        reached,
    )
}

/// Tears down the CE scrubber channel and frees its GSP-RM client, VA space, VRAM, and DMA pages.
/// Stock `scrubberDestruct` waits out pending work, then the next load constructs again.
/// A failed wait still retires. The caller closes only when that wait did not finish.
#[inline(never)]
pub(crate) fn teardown(g: &mut Ga10xGpu) -> ScrubDown {
    let (waited, reached) = destruct_wait(g);
    if g.scrub.state != STATE_UNINIT
        || g.scrub.client_live
        || g.scrub.ring.live
        || scrub_vas_unretired(g)
    {
        g.scrub.vas_retry_after_ns = 0;
        let _ = retire(g);
    }
    // RMAPI handoff only depends on whether GSP-RM confirmed `SCRUB_CLIENT` stopped so no CE
    // writes remain in flight; if `SCRUB_VAS` TLB invalidation failed, `retire` retains the DMA
    // ring until `gsp.fini()` confirms `dma_closed`.
    let client_stopped = !g.scrub.client_live;
    ScrubDown {
        client_stopped,
        waited,
        reached,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use core::ffi::c_void;

    #[test]
    fn encode_scrub_push_writes_pipelined_fused_sem_to_scratch_buffer() {
        crate::ga10x_gsp::with_test_enodev_transport(false, |gsp| {
            crate::ga10x::with_test_control_gpu(0x0007_00a1, gsp, || {
                let g = crate::ga10x::get(0x0007_00a1).unwrap();
                // Single-chunk 2 MiB scrub: 17 dwords, final LAUNCH_DMA fuses PIPELINED + FLUSH + SEM + DISABLE_PLC.
                let (dwords, covered) =
                    encode_scrub_push(g, 0x2_0000_0000, 0x20_0000, 7).expect("encode 2 MiB");
                assert_eq!((dwords, covered), (17, 0x20_0000));
                // SAFETY: `g` holds exclusive `&mut Ga10xGpu` under the test GPU lock, matching `encode_scrub_push`.
                let snap = unsafe { (&(*core::ptr::addr_of!(SCRUB_PB_WORDS)))[..dwords].to_vec() };
                assert_eq!(
                    snap[16],
                    ce::LAUNCH_DMA_PHYS_MEMSET_PIPELINED_SEM_SYS | ce::LAUNCH_DMA_DISABLE_PLC
                );

                // Requests larger than `SCRUB_PUSH_BYTES` (256 MiB) are capped per push so
                // concurrent allocators unblock per 256 MiB chunk.
                let (dwords_cap, covered_cap) =
                    encode_scrub_push(g, 0x2_0000_0000, 0x4000_0000, 8).expect("encode 1 GiB cap");
                assert_eq!((dwords_cap, covered_cap), (17, SCRUB_PUSH_BYTES));

                // Multi-chunk 1 GiB (2 x 512 MiB) encoder check: intermediate chunk has no
                // flush/sem, final fuses both.
                // SAFETY: `SCRUB_PB_WORDS` is exclusively accessed under this test's lock.
                let (dwords2, covered2) = unsafe {
                    ce::encode_phys_memset_zero_push_pipelined(
                        0x2_0000_0000,
                        0x4000_0000,
                        SCRUB_SEM_VA,
                        8,
                        true,
                        true,
                        slot_scratch(),
                    )
                }
                .expect("encode 1 GiB multi-chunk");
                assert_eq!((dwords2, covered2), (24, 0x4000_0000));
                // SAFETY: same exclusive test-GPU serialization as above.
                let snap2 = unsafe { (&(*core::ptr::addr_of!(SCRUB_PB_WORDS)))[..dwords2].to_vec() };
                assert_eq!(
                    snap2[12],
                    ce::LAUNCH_DMA_PHYS_MEMSET_PIPELINED | ce::LAUNCH_DMA_DISABLE_PLC
                );
                assert_eq!(
                    snap2[23],
                    ce::LAUNCH_DMA_PHYS_MEMSET_PIPELINED_SEM_SYS | ce::LAUNCH_DMA_DISABLE_PLC
                );
            });
        });
    }

    #[cfg(test)]
    static SCRUB_FIXTURE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// The free after a start can fail, and the next stop makes the client again.
    #[test]
    fn a_stop_frees_a_client_that_an_earlier_start_left_behind() {
        let _fixture_guard = SCRUB_FIXTURE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        unsafe extern "C" {
            fn fixture_gsp_regs(on: bool);
        }
        unsafe { fixture_gsp_regs(true) };
        let ok = [0u8; 64];
        let mut exists = ok;
        fw::wr32(&mut exists, 16, 0x19).unwrap(); // NV_ERR_INSERT_DUPLICATE_NAME
        let replies: &[(u32, &[u8])] = &[
            (fw::function::GSP_RM_ALLOC, &exists),
            (fw::function::FREE, &ok),
            (fw::function::GSP_RM_ALLOC, &ok),
            (fw::function::GSP_RM_ALLOC, &ok),
            (fw::function::GSP_RM_ALLOC, &ok),
            (fw::function::GSP_RM_CONTROL, &ok),
        ];
        crate::ga10x_gsp::with_test_rm_replies(replies, |gsp| {
            crate::ga10x::with_test_control_gpu(0x7777_00f6, gsp, || {
                let g = crate::ga10x::get(0x7777_00f6).expect("test gpu");
                g.objs.test_seed_chan(0, 1, 0, 0x100, 0);
                assert_eq!(set_space_running(g, 0x1000, false, &|_, _, _| 0x1000), Ok(()));
            });
        });
        unsafe { fixture_gsp_regs(false) };
    }

    #[test]
    fn a_later_start_makes_the_client_that_the_first_one_freed() {
        let ok = [0u8; 64];
        let mut no_client = ok;
        fw::wr32(&mut no_client, 12, 0x23).unwrap(); // NV_ERR_INVALID_CLIENT
        let replies: &[(u32, &[u8])] = &[
            (fw::function::GSP_RM_CONTROL, &no_client),
            (fw::function::GSP_RM_ALLOC, &ok),
            (fw::function::GSP_RM_ALLOC, &ok),
            (fw::function::GSP_RM_ALLOC, &ok),
            (fw::function::GSP_RM_CONTROL, &ok),
            (fw::function::FREE, &ok),
        ];
        crate::ga10x_gsp::with_test_rm_replies(replies, |gsp| {
            crate::ga10x::with_test_control_gpu(0x7777_00f5, gsp, || {
                let g = crate::ga10x::get(0x7777_00f5).expect("test gpu");
                g.objs.test_seed_chan(0, 1, 0, 0x100, 0);
                assert_eq!(set_space_running(g, 0x1000, true, &|_, _, _| 0x1000), Ok(()));
            });
        });
    }

    /// A failed copy whose channel the firmware does not stop must keep both ends allocated until the stop is confirmed.
    #[test]
    fn failed_copy_is_pending_until_the_firmware_confirms_the_stop() {
        let _fixture_guard = SCRUB_FIXTURE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        unsafe extern "C" {
            fn fixture_pci_create() -> *mut c_void;
            fn fixture_pci_close(pci: *mut c_void) -> i32;
            fn fixture_gsp_regs(on: bool);
        }
        let gpu = 0x7777_00f4u32;
        let dma_pci = unsafe { fixture_pci_create() };
        assert!(!dma_pci.is_null());
        unsafe { fixture_gsp_regs(true) };
        let mut free_fail = [0u8; 16];
        fw::wr32(&mut free_fail, 12, 0x65).unwrap(); // NV_ERR_TIMEOUT
        let free_ok = [0u8; 16];
        let replies: &[(u32, &[u8])] = &[
            (fw::function::FREE, &free_fail),
            (fw::function::FREE, &free_fail),
            (fw::function::FREE, &free_ok),
        ];
        crate::ga10x_gsp::with_test_rm_replies(replies, |gsp| {
            crate::ga10x::with_test_control_gpu(gpu, gsp, || {
                let g = crate::ga10x::get(gpu).expect("test gpu");
                g.sys.open(dma_pci, 0x1000).expect("open test syspool");
                g.scrub.client_live = true;
                g.scrub.state = STATE_ACTIVE;
                g.sys
                    .alloc_dma_buf(&mut g.scrub.ring, 0x1000)
                    .expect("alloc test scrub ring");
                let path = ce::CopyPath::Evict {
                    vram: 0x1000,
                    pages: &[0x2000],
                };
                g.set_scrub_rc_for_test();
                assert!(copy(g, path) == ce::ScrubCeOutcome::RetirePending { submitted: true });
                // The next copy starts nothing.
                assert!(copy(g, path) == ce::ScrubCeOutcome::RetirePending { submitted: false });
                assert!(!copy_retired(g));
                assert!(copy_retired(g));
                assert!(copy(g, path) == ce::ScrubCeOutcome::Unavailable);
                assert!(g.sys.close());
            });
        });
        unsafe {
            fixture_gsp_regs(false);
            assert_eq!(fixture_pci_close(dma_pci), 0);
        }
    }

    #[test]
    fn quarantined_other_client_vas_does_not_hold_back_scrubber() {
        let _fixture_guard = SCRUB_FIXTURE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        unsafe extern "C" {
            fn fixture_pci_create() -> *mut c_void;
            fn fixture_pci_close(pci: *mut c_void) -> i32;
            fn fixture_gsp_regs(on: bool);
            fn fixture_tlb_invalidate_stuck(stuck: bool);
        }
        struct RegsReset;
        impl Drop for RegsReset {
            fn drop(&mut self) {
                unsafe { fixture_gsp_regs(false) };
            }
        }

        let gpu = 0x7777_00f2u32;
        let other_client = 0xc136_9999u32;
        let other_vas = 0x90f1_9999u32;
        let other_root = 0x0010_0000u64;
        let other_sid = 0x9999u64;
        let scrub_root_1 = 0x0011_0000u64;
        let scrub_sid_1 = 0x1111u64;
        let scrub_root_2 = 0x0012_0000u64;
        let scrub_sid_2 = 0x2222u64;

        let dma_pci = unsafe { fixture_pci_create() };
        assert!(!dma_pci.is_null());
        unsafe { fixture_gsp_regs(true) };
        let _reset = RegsReset;

        crate::ga10x_gsp::with_test_running_no_send_transport(|gsp| {
            crate::ga10x::with_test_control_gpu(gpu, gsp, || {
                let g = crate::ga10x::get(gpu).expect("test gpu");
                g.sys.open(dma_pci, 0x1000).expect("open test syspool");

                // 1. Quarantine an unrelated client's VA space under a stuck TLB invalidate.
                objs::seed_test_vas(g, 0, other_client, 0, other_vas, other_root, other_sid);
                unsafe { fixture_tlb_invalidate_stuck(true) };
                objs::release_kernel_vas(g, other_client, other_vas);
                assert!(objs::is_vas_space_unretired(g, other_root, other_sid));

                // 2. Unstuck hardware invalidate without retiring the unrelated client's entry,
                // and also set unrelated `unretired_vas_oom = true`.
                // Retiring SCRUB_VAS MUST complete cleanly and free the scrubber ring even though
                // `other_client` still has a quarantined VAS entry and OOM fallback set.
                unsafe { fixture_tlb_invalidate_stuck(false) };
                objs::set_test_unretired_vas_oom(g, true);
                objs::seed_test_vas(
                    g,
                    1,
                    SCRUB_CLIENT,
                    SCRUB_DEVICE,
                    SCRUB_VAS,
                    scrub_root_1,
                    scrub_sid_1,
                );
                g.scrub.vas_root = scrub_root_1;
                g.scrub.vas_space_id = scrub_sid_1;
                g.scrub.vas_unretired = false;
                g.scrub.state = STATE_ACTIVE;
                g.sys
                    .alloc_dma_buf(&mut g.scrub.ring, 0x1000)
                    .expect("alloc test scrub ring 1");
                assert!(g.scrub.ring.live);

                assert!(retire(g));
                assert!(retired_clean(g));
                assert!(!unclean(g));
                assert!(
                    !g.scrub.ring.live,
                    "scrubber ring must be freed once SCRUB_VAS retires despite unrelated OOM flag"
                );
                assert!(
                    objs::is_vas_space_unretired(g, other_root, other_sid),
                    "scrubber cleanup must not touch or depend on unrelated client's quarantined VAS"
                );
                objs::set_test_unretired_vas_oom(g, false);

                // 3. Negative control: when SCRUB_VAS's OWN invalidate is stuck, retire fails closed,
                // retains the scrubber ring, and blocks rearm until SCRUB_VAS retires.
                objs::seed_test_vas(
                    g,
                    1,
                    SCRUB_CLIENT,
                    SCRUB_DEVICE,
                    SCRUB_VAS,
                    scrub_root_2,
                    scrub_sid_2,
                );
                g.scrub.vas_root = scrub_root_2;
                g.scrub.vas_space_id = scrub_sid_2;
                g.scrub.vas_unretired = false;
                g.scrub.state = STATE_ACTIVE;
                g.sys
                    .alloc_dma_buf(&mut g.scrub.ring, 0x1000)
                    .expect("alloc test scrub ring 2");

                unsafe { fixture_tlb_invalidate_stuck(true) };
                assert!(!retire(g));
                assert!(!retired_clean(g));
                assert!(unclean(g));
                assert!(
                    !client_may_write(g),
                    "stopped SCRUB_CLIENT with quarantined SCRUB_VAS must not report client_may_write"
                );
                assert_eq!(
                    take_fault(g),
                    Some(true),
                    "take_fault (needs_release) must report client stopped even when SCRUB_VAS is quarantined"
                );
                assert_eq!(
                    take_fault(g),
                    None,
                    "take_fault must defer quarantined SCRUB_VAS retries during cooldown once client stopped"
                );
                assert!(!retired_clean(g));
                assert!(unclean(g));
                assert!(
                    g.scrub.ring.live,
                    "scrubber ring must be retained while SCRUB_VAS TLB invalidate is stuck"
                );
                assert!(
                    !rearm(g),
                    "rearm must refuse while SCRUB_VAS is still quarantined"
                );

                // Negative control: when SCRUB_CLIENT is still live, both `client_may_write`
                // and `take_fault` report that the client may still write.
                g.scrub.client_live = true;
                assert!(client_may_write(g));
                g.scrub.needs_release = true;
                assert_eq!(take_fault(g), Some(false));
                g.scrub.client_live = false;

                // 4. Even after TLB invalidate unstucks, cooldown suppresses immediate
                // settlement retries; once the fixture clock reaches the deadline, take_fault
                // retires SCRUB_VAS cleanly without draining unrelated clients' quarantined VAS or
                // clearing `unretired_vas_oom`.
                let base_ns = 10_000_000_000u64;
                let clock = ga10x_gsp::TestClockGuard::set(base_ns);
                g.scrub.vas_retry_after_ns = base_ns + VAS_RETRY_COOLDOWN_NS;
                objs::set_test_unretired_vas_oom(g, true);
                unsafe { fixture_tlb_invalidate_stuck(false) };
                clock.advance_to(base_ns + VAS_RETRY_COOLDOWN_NS - 1);
                assert_eq!(take_fault(g), None);
                assert!(g.scrub.ring.live);
                clock.advance_to(base_ns + VAS_RETRY_COOLDOWN_NS);
                assert_eq!(take_fault(g), Some(true));
                drop(clock);
                assert!(retired_clean(g));
                assert!(!unclean(g));
                assert!(!client_may_write(g));
                assert!(!g.scrub.ring.live);
                // `unretired_vas_oom` must still be set until cleared below.
                assert!(objs::is_vas_space_unretired(g, 0x9999_0000, 0x1));
                objs::set_test_unretired_vas_oom(g, false);
                assert!(!objs::is_vas_space_unretired(g, scrub_root_2, scrub_sid_2));
                assert!(
                    objs::is_vas_space_unretired(g, other_root, other_sid),
                    "scrubber scoped retry must not drain unrelated client's quarantined VAS under OOM"
                );

                // 4b. On teardown, a stuck SCRUB_VAS invalidation retains the DMA ring while still
                // reporting `client_stopped == true` to RMAPI once `SCRUB_CLIENT` has stopped.
                let scrub_root_td = 0x3_0000_u64;
                objs::seed_test_vas(
                    g,
                    1,
                    SCRUB_CLIENT,
                    SCRUB_DEVICE,
                    SCRUB_VAS,
                    scrub_root_td,
                    0x3333,
                );
                g.scrub.vas_root = 0; // Also verify partial-init root capture before release.
                g.scrub.vas_space_id = 0;
                g.scrub.vas_unretired = false;
                g.scrub.client_live = false;
                g.scrub.state = STATE_ACTIVE;
                g.sys
                    .alloc_dma_buf(&mut g.scrub.ring, 0x1000)
                    .expect("alloc test scrub ring teardown");
                unsafe { fixture_tlb_invalidate_stuck(true) };
                let down = teardown(g);
                assert!(
                    down.client_stopped,
                    "teardown must report client_stopped when SCRUB_CLIENT stopped despite VAS quarantine"
                );
                assert!(
                    g.scrub.ring.live,
                    "teardown must still retain DMA ring while SCRUB_VAS invalidation is stuck"
                );
                assert_eq!(g.scrub.vas_root, scrub_root_td);
                unsafe { fixture_tlb_invalidate_stuck(false) };
                g.scrub.vas_retry_after_ns = 0;
                assert!(retire(g));
                assert!(!g.scrub.ring.live);

                // 5. If an unrelated global `retry_unretired_vas(g, 0, 0)` retires SCRUB_VAS
                // (even with space_id == 0) and another client subsequently reuses the same
                // physical root page and gets quarantined, `rearm(g)` MUST still release the
                // scrubber's retained buffers without blocking on the recycled root.
                let scrub_root_3 = 0x4_0000_u64;
                objs::seed_test_vas(g, 1, SCRUB_CLIENT, SCRUB_DEVICE, SCRUB_VAS, scrub_root_3, 0);
                g.scrub.vas_root = scrub_root_3;
                g.scrub.vas_space_id = 0;
                g.scrub.vas_unretired = false;
                g.scrub.state = STATE_ACTIVE;
                g.sys
                    .alloc_dma_buf(&mut g.scrub.ring, 0x1000)
                    .expect("alloc test scrub ring 3");

                unsafe { fixture_tlb_invalidate_stuck(true) };
                assert!(!retire(g));
                assert!(g.scrub.ring.live);
                assert!(g.scrub.vas_unretired);

                unsafe { fixture_tlb_invalidate_stuck(false) };
                assert_eq!(objs::retry_unretired_vas(g, 0, 0), Some(true));
                assert!(
                    !g.scrub.vas_unretired,
                    "retire_vas must clear scrubber vas_unretired on global retirement"
                );
                // Another client reuses the exact same physical root page `scrub_root_3` and fails invalidate.
                objs::seed_test_vas(g, 2, 0xc1e0_0099, 0, 0xbaba_0099, scrub_root_3, 0x9999);
                unsafe { fixture_tlb_invalidate_stuck(true) };
                assert!(!objs::release_kernel_vas(g, 0xc1e0_0099, 0xbaba_0099));
                assert!(objs::is_vas_space_unretired(g, scrub_root_3, 0));

                // Retained ring is still live until `rearm(g)` releases it prior to re-init,
                // and must NOT block on the other client's recycled root quarantine.
                assert!(g.scrub.ring.live);
                let _ = rearm(g);
                assert!(
                    !g.scrub.ring.live,
                    "rearm must release retained scrubber ring even after recycled root quarantine"
                );
                unsafe { fixture_tlb_invalidate_stuck(false) };

                // 6. Retained partial-init SCRUB_VAS (e.g. page-directory control timed out, so
                // `retained == true` and live lookup returns None) with `g.scrub.vas_root == 0`:
                // cleanup must capture its root directly from `release_kernel_vas_returning_quarantined`
                // so the next scoped retry can invalidate and retire it once hardware recovers.
                let scrub_root_retained = 0x5_0000_u64;
                objs::seed_test_retained_vas(
                    g,
                    1,
                    SCRUB_CLIENT,
                    SCRUB_DEVICE,
                    SCRUB_VAS,
                    scrub_root_retained,
                );
                assert_eq!(
                    objs::vas_root_and_space_id(g, SCRUB_CLIENT, SCRUB_VAS),
                    None
                );
                g.scrub.vas_root = 0;
                g.scrub.vas_space_id = 0;
                g.scrub.vas_unretired = false;
                g.scrub.state = STATE_ACTIVE;
                g.sys
                    .alloc_dma_buf(&mut g.scrub.ring, 0x1000)
                    .expect("alloc test scrub ring retained");

                unsafe { fixture_tlb_invalidate_stuck(true) };
                assert!(!retire(g));
                assert!(g.scrub.vas_unretired);
                assert_eq!(g.scrub.vas_root, scrub_root_retained);
                assert!(g.scrub.ring.live);

                unsafe { fixture_tlb_invalidate_stuck(false) };
                g.scrub.vas_retry_after_ns = 0;
                assert!(retire(g));
                assert!(!g.scrub.vas_unretired);
                assert_eq!(g.scrub.vas_root, 0);
                assert!(!g.scrub.ring.live);

                assert!(g.sys.close());
                objs::release_all(g);
            });
        });
        assert_eq!(unsafe { fixture_pci_close(dma_pci) }, 0);
    }

    #[test]
    fn select_best_async_ce_prefers_most_pces_then_higher_engine() {
        let mut runlist = [0u8; 0x20];
        let mut valid = [false; 0x20];
        // GR0 on runlist 0; COPY0 shares GR0 (skipped); COPY2(0xb), COPY3(0xc), COPY4(0xd) async.
        runlist[1] = 0;
        valid[1] = true;
        runlist[9] = 0;
        valid[9] = true;
        runlist[0xb] = 8;
        valid[0xb] = true;
        runlist[0xc] = 9;
        valid[0xc] = true;
        runlist[0xd] = 10;
        valid[0xd] = true;

        // COPY2 has 1 PCE, COPY3 has 2 PCEs -> picks COPY3.
        let picked = select_best_async_ce_engine(
            &runlist,
            &valid,
            |e| matches!(e, 9 | 0xb | 0xc | 0xd),
            |e| match e {
                0xb => 0x1,
                0xc => 0x3,
                0xd => 0x1,
                _ => 0,
            },
        );
        assert_eq!(picked, Some((0xc, 9, 0x3)));

        // Equal non-zero PCE counts tie-break toward higher engine index (COPY4 over COPY2).
        let tied = select_best_async_ce_engine(
            &runlist,
            &valid,
            |e| matches!(e, 9 | 0xb | 0xd),
            |_| 0x1,
        );
        assert_eq!(tied, Some((0xd, 10, 0x1)));

        // All zero masks fall back to `ce::select_async_ce_engine` (lowest async = COPY2).
        let fallback = select_best_async_ce_engine(
            &runlist,
            &valid,
            |e| matches!(e, 9 | 0xb | 0xd),
            |_| 0,
        );
        assert_eq!(fallback, Some((0xb, 8, 0)));
    }

    #[test]
    fn select_async_ce_lanes_picks_all_disjoint_pce_engines() {
        let mut runlist = [0u8; 0x20];
        let mut valid = [false; 0x20];
        runlist[1] = 0;
        valid[1] = true;
        runlist[0xb] = 8;
        valid[0xb] = true;
        runlist[0xc] = 9;
        valid[0xc] = true;
        runlist[0xd] = 10;
        valid[0xd] = true;
        runlist[0xe] = 11;
        valid[0xe] = true;

        // Exact TU104 topology: COPY2(0xb)->0x4, COPY3(0xc)->0x8, COPY4(0xd)->0x2.
        let (lanes, n) = select_async_ce_lanes(
            &runlist,
            &valid,
            |e| matches!(e, 0xb | 0xc | 0xd),
            |e| match e {
                0xb => 0x4,
                0xc => 0x8,
                0xd => 0x2,
                _ => 0,
            },
        );
        assert_eq!(n, 3);
        assert_eq!(lanes[..3], [(0xd, 10, 0x2), (0xc, 9, 0x8), (0xb, 8, 0x4)]);

        // Overlapping mask (0xe shares 0x8 with 0xc) is skipped cleanly.
        let (lanes2, n2) = select_async_ce_lanes(
            &runlist,
            &valid,
            |e| matches!(e, 0xb | 0xc | 0xd | 0xe),
            |e| match e {
                0xb => 0x4,
                0xc => 0x8,
                0xd => 0x2,
                0xe => 0x8,
                _ => 0,
            },
        );
        assert_eq!(n2, 3);
        assert_eq!(lanes2[..3], [(0xe, 11, 0x8), (0xd, 10, 0x2), (0xb, 8, 0x4)]);
    }

    #[test]
    fn should_use_multi_lane_policy() {
        // Single-lane GPUs never stripe.
        assert!(!should_use_multi_lane(1, 3 << 30, 0));
        assert!(!should_use_multi_lane(1, 3 << 30, 16));
        // Idle frees <= 1 GiB stay single-lane to prevent GDDR6 contention on first_touch.
        assert!(!should_use_multi_lane(3, 64 << 20, 0));
        assert!(!should_use_multi_lane(3, 1024 << 20, 0));
        assert!(!should_use_multi_lane(3, 1024 << 20, 3));
        // Large frees (> 1 GiB) always stripe across all disjoint lanes.
        assert!(should_use_multi_lane(3, (1024 << 20) + 0x1000, 0));
        assert!(should_use_multi_lane(3, 3072 << 20, 0));
        // Backlogged queue (>= 4 in flight) stripes eligible frees even when <= 1 GiB.
        assert!(should_use_multi_lane(3, 64 << 20, 4));
        assert!(!should_use_multi_lane(3, 0x10_0000, 16));
    }

    #[test]
    fn stripe_span_covers_wave_exactly_across_lanes() {
        // Full 384 MiB wave over 3 lanes: 128 MiB each.
        let wave = 3 * SCRUB_LANE_CHUNK_BYTES;
        assert_eq!(stripe_span(wave, 3, 0), (0, 128 << 20));
        assert_eq!(stripe_span(wave, 3, 1), (128 << 20, 128 << 20));
        assert_eq!(stripe_span(wave, 3, 2), (256 << 20, 128 << 20));

        // 3 MiB + 4 KiB: shares round down to 1 MiB, the last lane takes the 4 KiB remainder.
        let wave = (3 << 20) + 0x1000;
        assert_eq!(stripe_span(wave, 3, 0), (0, 1 << 20));
        assert_eq!(stripe_span(wave, 3, 1), (1 << 20, 1 << 20));
        assert_eq!(stripe_span(wave, 3, 2), (2 << 20, (1 << 20) + 0x1000));

        // Lanes are contiguous and their lengths sum to the wave for any size at the striping minimum.
        for lanes in 2..=4usize {
            for wave in [
                (lanes as u64) * SCRUB_STRIPE_MIN_PER_LANE,
                (lanes as u64) * SCRUB_STRIPE_MIN_PER_LANE + 0x3000,
                (lanes as u64) * SCRUB_LANE_CHUNK_BYTES,
            ] {
                let mut next = 0u64;
                for lane in 0..lanes {
                    let (off, len) = stripe_span(wave, lanes, lane);
                    assert_eq!(off, next);
                    assert!(len > 0);
                    next += len;
                }
                assert_eq!(next, wave);
            }
        }
    }

    #[test]
    fn read_sem_handles_mixed_single_lane_and_batched_multi_lane_across_wrap() {
        with_test_ring(0x7777_00fc, |g| {
            g.sys
                .alloc_dma_buf(&mut g.scrub.extra[0].ring, EXTRA_RING_BYTES)
                .unwrap();
            let base = u32::MAX - 1;
            let seq_wave0 = base.wrapping_add(1); // u32::MAX
            let seq_wave1 = seq_wave0.wrapping_add(1).max(1); // 1 (wrapped past 0)
            let seq_single = seq_wave1.wrapping_add(1).max(1); // 2

            g.scrub.extra_count = 1;
            g.scrub.extra[0].live = true;
            g.scrub.extra[0].last_submit = seq_wave1;
            g.scrub.extra[0].prev_done = 5;
            g.scrub.extra[0].busy_floor = base;
            g.scrub.last_submit = seq_single;

            let set_sem = |g: &mut Ga10xGpu, s0: u32, s1: u32| {
                let b0 = s0.to_le_bytes();
                let b1 = s1.to_le_bytes();
                g.scrub.ring.write(g.sys.dma_mut(), SEM_OFF, &b0).unwrap();
                g.scrub.extra[0].ring.write(g.sys.dma_mut(), EXTRA_SEM_OFF, &b1).unwrap();
            };

            // Extra lane still shows idle `prev_done = 5`, lane 0 finished wave 1 -> floor is `base`.
            set_sem(g, seq_wave1, 5);
            assert_eq!(read_sem(g), Some(base));
            // Extra lane finished wave 1, lane 0 still on wave 0 -> returns wave 0.
            set_sem(g, seq_wave0, seq_wave1);
            assert_eq!(read_sem(g), Some(seq_wave0));
            // Both lanes finished their respective last pushes -> returns global `seq_single`.
            set_sem(g, seq_single, seq_wave1);
            assert_eq!(read_sem(g), Some(seq_single));

            g.scrub.extra_count = 0;
            g.scrub.extra[0].live = false;
            g.sys.free_dma_buf(&mut g.scrub.extra[0].ring);
        });
    }

    #[test]
    fn stage_push_extra_handles_wrapped_seq_matching_stale_payload_and_cursor_reset() {
        with_test_ring(0x7777_00fd, |g| {
            g.sys
                .alloc_dma_buf(&mut g.scrub.extra[0].ring, EXTRA_RING_BYTES)
                .unwrap();

            // Simulate an extra lane left idle across a full 2^32 sequence wrap with stale sem == 42.
            g.scrub.extra_count = 1;
            g.scrub.extra[0].live = true;
            g.scrub.extra[0].gp_put = 1023;
            g.scrub.extra[0].last_submit = 42;
            g.scrub.last_submit = 42;
            g.scrub
                .ring
                .write(g.sys.dma_mut(), SEM_OFF, &42u32.to_le_bytes())
                .unwrap();
            g.scrub
                .extra[0]
                .ring
                .write(g.sys.dma_mut(), EXTRA_SEM_OFF, &42u32.to_le_bytes())
                .unwrap();

            // Stage a wrapped wave with `seq = 42` (`prev_global = 41`): sentinel overwrites stale 42.
            assert_eq!(stage_push_extra(g, 0, 1, 42, 41, true), Ok(0));
            assert_eq!(read_ring_sem(g, &g.scrub.extra[0].ring, EXTRA_SEM_OFF), Some(41));
            assert_eq!(read_sem(g), Some(41));

            // Once GPU finishes the new push and writes 42, `read_sem` reports completion.
            g.scrub
                .extra[0]
                .ring
                .write(g.sys.dma_mut(), EXTRA_SEM_OFF, &42u32.to_le_bytes())
                .unwrap();
            assert_eq!(read_sem(g), Some(42));

            // Two-wave wrapped-seq collision: idle extra lane retains stale 42 while global
            // wrapped to 40, and waves stage 41 (`seed_floor=true`) and 42 (`seed_floor=false`).
            g.scrub.extra[0].last_submit = 42;
            g.scrub.last_submit = 40;
            g.scrub
                .ring
                .write(g.sys.dma_mut(), SEM_OFF, &40u32.to_le_bytes())
                .unwrap();
            g.scrub
                .extra[0]
                .ring
                .write(g.sys.dma_mut(), EXTRA_SEM_OFF, &42u32.to_le_bytes())
                .unwrap();
            assert_eq!(stage_push_extra(g, 0, 1, 41, 40, true), Ok(1));
            assert_eq!(read_ring_sem(g, &g.scrub.extra[0].ring, EXTRA_SEM_OFF), Some(40));
            assert_eq!(stage_push_extra(g, 0, 1, 42, 41, false), Ok(2));
            assert_eq!(g.scrub.extra[0].last_submit, 42);
            // Lane 0 finished 42 before extra lane wrote 41: lane must stay busy at floor 40.
            g.scrub.last_submit = 42;
            g.scrub
                .ring
                .write(g.sys.dma_mut(), SEM_OFF, &42u32.to_le_bytes())
                .unwrap();
            assert_eq!(read_sem(g), Some(40));
            // Extra lane finishes wave 1 (41), then wave 2 (42).
            g.scrub
                .extra[0]
                .ring
                .write(g.sys.dma_mut(), EXTRA_SEM_OFF, &41u32.to_le_bytes())
                .unwrap();
            assert_eq!(read_sem(g), Some(41));
            g.scrub
                .extra[0]
                .ring
                .write(g.sys.dma_mut(), EXTRA_SEM_OFF, &42u32.to_le_bytes())
                .unwrap();
            assert_eq!(read_sem(g), Some(42));

            // Recreating the extra lane resets `gp_put` and completion baselines.
            g.scrub.extra[0].gp_put = 1023;
            reset_extra_lane_cursor(&mut g.scrub.extra[0]);
            assert_eq!(g.scrub.extra[0].gp_put, 0);
            assert_eq!(g.scrub.extra[0].last_submit, 0);
            assert_eq!(g.scrub.extra[0].prev_done, 0);
            assert_eq!(g.scrub.extra[0].busy_floor, 0);
            assert!(!g.scrub.extra[0].live);
            assert!(!g.scrub.extra[0].chan_live);

            g.scrub.extra_count = 0;
            g.sys.free_dma_buf(&mut g.scrub.extra[0].ring);
        });
    }

    #[test]
    fn disarm_scrub_watch_clears_only_retired_lane_watch_and_rc_attribution() {
        with_test_ring(0x7777_00fe, |g| {
            g.clear_scrub_watch();
            g.clear_scrub_rc();
            g.arm_scrub_watch(10);
            g.arm_scrub_watch(20);
            // Case 1: RC only on retired extra lane 20 -> disarming clears watch and latched RC.
            g.record_scrub_rc_for_test(20);
            assert!(g.scrub_rc_pending());
            g.disarm_scrub_watch(20);
            assert!(!g.scrub_rc_pending());
            // Reused chid 20 must no longer trigger scrubber retirement.
            g.record_scrub_rc_for_test(20);
            assert!(!g.scrub_rc_pending());

            // Case 2: RC on both lane 0 (10) and extra lane 20 -> disarming 20 preserves lane 0's bit.
            g.arm_scrub_watch(20);
            g.record_scrub_rc_for_test(10);
            g.record_scrub_rc_for_test(20);
            g.disarm_scrub_watch(20);
            assert!(g.scrub_rc_pending());
            g.disarm_scrub_watch(10);
            assert!(!g.scrub_rc_pending());
        });
    }

    #[test]
    fn checked_zero_vram_distinguishes_stopped_client_from_vas_retirement() {
        let _fixture_guard = SCRUB_FIXTURE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        unsafe extern "C" {
            fn fixture_pci_create() -> *mut c_void;
            fn fixture_pci_close(pci: *mut c_void) -> i32;
            fn fixture_gsp_regs(on: bool);
            fn fixture_tlb_invalidate_stuck(stuck: bool);
        }
        struct RegsReset;
        impl Drop for RegsReset {
            fn drop(&mut self) {
                unsafe { fixture_gsp_regs(false) };
            }
        }

        let gpu = 0x7777_00f3u32;
        let dma_pci = unsafe { fixture_pci_create() };
        assert!(!dma_pci.is_null());
        unsafe { fixture_gsp_regs(true) };
        let _reset = RegsReset;

        let mut free_fail = [0u8; 16];
        fw::wr32(&mut free_fail, 12, 0x65).unwrap(); // NV_ERR_TIMEOUT
        let free_ok = [0u8; 16]; // NV_OK
        let replies: &[(u32, &[u8])] = &[
            (fw::function::FREE, &free_fail),
            (fw::function::FREE, &free_fail),
            (fw::function::FREE, &free_ok),
            (fw::function::FREE, &free_ok),
        ];

        crate::ga10x_gsp::with_test_rm_replies(replies, |gsp| {
            crate::ga10x::with_test_control_gpu(gpu, gsp, || {
                let g = crate::ga10x::get(gpu).expect("test gpu");
                g.sys.open(dma_pci, 0x1000).expect("open test syspool");

                let scrub_root_1 = 0x6_0000_u64;
                objs::seed_test_vas(
                    g,
                    1,
                    SCRUB_CLIENT,
                    SCRUB_DEVICE,
                    SCRUB_VAS,
                    scrub_root_1,
                    0x6666,
                );
                g.scrub.vas_root = scrub_root_1;
                g.scrub.vas_space_id = 0x6666;
                g.scrub.vas_unretired = false;
                g.scrub.client_live = true;
                g.scrub.chan_live = false;
                g.scrub.state = STATE_ACTIVE;
                g.sys
                    .alloc_dma_buf(&mut g.scrub.ring, 0x1000)
                    .expect("alloc test scrub ring 1");

                // 1. Active scrubber hits CE error and GSP-RM fails to free SCRUB_CLIENT:
                // must fail closed without CPU fallback.
                g.set_scrub_rc_for_test();
                unsafe { fixture_tlb_invalidate_stuck(true) };
                assert_eq!(zero_vram(g, 0x1000, 0x1000), Err(EIO));
                assert_eq!(g.scrub.state, STATE_FAILED);
                assert!(g.scrub.client_live);
                assert!(g.scrub.ring.live);

                // 2. Inactive scrubber with client still live and rm_free still failing:
                // must fail closed with ETIMEDOUT.
                assert_eq!(zero_vram(g, 0x1000, 0x1000), Err(ETIMEDOUT));
                assert!(g.scrub.client_live);
                assert!(g.scrub.ring.live);

                // 3. GSP-RM now confirms SCRUB_CLIENT stopped, while SCRUB_VAS TLB invalidate
                // is still stuck: CPU fallback MUST succeed, old backing stays retained, and
                // CE rearm stays blocked.
                assert_eq!(zero_vram(g, 0x1000, 0x1000), Ok(()));
                assert!(!g.scrub.client_live);
                assert!(g.scrub.vas_unretired);
                assert!(
                    g.scrub.ring.live,
                    "old scrubber ring must stay retained while SCRUB_VAS is quarantined"
                );
                assert!(
                    !rearm(g),
                    "rearm must stay blocked while SCRUB_VAS is quarantined"
                );

                // 4. Subsequent inactive zero_vram while VAS is still quarantined still falls
                // back to CPU zeroing without releasing the ring.
                assert_eq!(zero_vram(g, 0x2000, 0x1000), Ok(()));
                assert!(g.scrub.ring.live);
                assert!(g.scrub.vas_unretired);

                // 5. Once TLB invalidation recovers and cooldown expires, zero_vram
                // opportunistically frees the retained ring and clears vas_unretired
                // while zeroing on CPU.
                // Model consumed settlement without draining the preloaded FREE reply for case 6.
                g.scrub.needs_release = false;
                assert!(vas_retire_pending(g));
                let base_ns = 20_000_000_000u64;
                let clock = ga10x_gsp::TestClockGuard::set(base_ns);
                g.scrub.vas_retry_after_ns = base_ns + VAS_RETRY_COOLDOWN_NS;
                unsafe { fixture_tlb_invalidate_stuck(false) };
                clock.advance_to(base_ns + VAS_RETRY_COOLDOWN_NS - 1);
                assert_eq!(zero_vram(g, 0x3000, 0x1000), Ok(()));
                assert!(g.scrub.vas_unretired);
                clock.advance_to(base_ns + VAS_RETRY_COOLDOWN_NS);
                assert_eq!(zero_vram(g, 0x3000, 0x1000), Ok(()));
                drop(clock);
                assert!(!g.scrub.vas_unretired);
                assert!(!g.scrub.ring.live);
                assert!(retired_clean(g));
                assert!(g.scrub.needs_release);

                // 6. Active scrubber hits CE error, GSP-RM confirms client stopped, and VAS
                // invalidation fails on the same call: must immediately fall back to CPU zeroing
                // while retaining old backing and blocking rearm.
                let scrub_root_2 = 0x7_0000_u64;
                objs::seed_test_vas(
                    g,
                    1,
                    SCRUB_CLIENT,
                    SCRUB_DEVICE,
                    SCRUB_VAS,
                    scrub_root_2,
                    0x7777,
                );
                g.scrub.vas_root = scrub_root_2;
                g.scrub.vas_space_id = 0x7777;
                g.scrub.vas_unretired = false;
                g.scrub.client_live = true;
                g.scrub.chan_live = false;
                g.scrub.state = STATE_ACTIVE;
                g.sys
                    .alloc_dma_buf(&mut g.scrub.ring, 0x1000)
                    .expect("alloc test scrub ring 2");

                unsafe { fixture_tlb_invalidate_stuck(true) };
                assert_eq!(zero_vram(g, 0x4000, 0x1000), Ok(()));
                assert_eq!(g.scrub.state, STATE_FAILED);
                assert!(!g.scrub.client_live);
                assert!(g.scrub.vas_unretired);
                assert!(g.scrub.ring.live);
                assert!(!rearm(g));

                unsafe { fixture_tlb_invalidate_stuck(false) };
                g.scrub.vas_retry_after_ns = 0;
                assert!(retire(g));
                assert!(!g.scrub.ring.live);
                g.clear_scrub_rc();

                // 7. Global retry clearing `vas_unretired` while backing remains retained lets
                // the next `take_fault` finish releasing the ring immediately without waiting
                // for the invalidation retry cooldown.
                let global_root = 0x5_0000_u64;
                objs::seed_test_vas(
                    g,
                    1,
                    SCRUB_CLIENT,
                    SCRUB_DEVICE,
                    SCRUB_VAS,
                    global_root,
                    0x5555,
                );
                g.scrub.vas_root = global_root;
                g.scrub.vas_space_id = 0x5555;
                g.scrub.vas_unretired = false;
                g.scrub.client_live = false;
                g.scrub.chan_live = false;
                g.scrub.needs_release = false;
                g.scrub.retire_clean = false;
                g.scrub.state = STATE_FAILED;
                g.sys
                    .alloc_dma_buf(&mut g.scrub.ring, 0x1000)
                    .expect("alloc test scrub ring 7");
                unsafe { fixture_tlb_invalidate_stuck(true) };
                assert!(!release_resources(g));
                assert!(g.scrub.vas_unretired);
                unsafe { fixture_tlb_invalidate_stuck(false) };
                let clock = ga10x_gsp::TestClockGuard::set(g.scrub.vas_retry_after_ns - 1);
                assert!(objs::retry_unretired_vas_scoped(g, global_root, 0x5555));
                assert!(!g.scrub.vas_unretired);
                assert!(g.scrub.ring.live);
                assert_eq!(take_fault(g), Some(true));
                drop(clock);
                assert!(!g.scrub.ring.live);
                assert!(retired_clean(g));

                assert!(g.sys.close());
                objs::release_all(g);
            });
        });
        assert_eq!(unsafe { fixture_pci_close(dma_pci) }, 0);
    }

    // The kernel-unit fixture (`tests/kernel-unit/ffi.c`) for the tests below.
    unsafe extern "C" {
        fn fixture_pci_create() -> *mut c_void;
        fn fixture_pci_close(pci: *mut c_void) -> i32;
        fn fixture_gsp_regs(on: bool);
        fn fixture_bar1_zero_fails_after(calls: u32);
    }

    use crate::ga10x_mem::fixture_log::accesses;

    fn ring_word(g: &Ga10xGpu, at: u64) -> u32 {
        g.scrub.ring.try_rd32(g.sys.dma(), at).expect("ring word")
    }

    /// The push that GPFIFO entry `slot` names: its place in the ring's buffer and its words. The payload is the third
    /// word from the end.
    fn ring_push(g: &Ga10xGpu, slot: u64) -> (u64, std::vec::Vec<u32>) {
        let entry = GPFIFO_OFF + slot * 8;
        let (low, high) = (ring_word(g, entry), ring_word(g, entry + 4));
        let push = (u64::from(high & 0xff) << 32 | u64::from(low)) - SCRUB_GPFIFO_VA;
        (push, (0..u64::from(high >> 10)).map(|i| ring_word(g, push + i * 4)).collect())
    }

    /// Each submit's bus accesses after the pushbuffer and GPFIFO entry (system memory, not on the bus): on Ampere with
    /// USERD in the BAR1 window, `GP_PUT` through the window and the doorbell, nothing read (stock
    /// `channelFillGpFifo`); with USERD outside it, the BAR0 window with a read back and an FB flush (SD-160); on
    /// Hopper and later the same BAR0 path, which flushes before the doorbell.
    #[test]
    fn submit_push_bus_accesses() {
        const W: u8 = b'W';
        const R: u8 = b'R';
        const BW: u8 = b'w';
        const BR: u8 = b'r';
        with_test_ring(0x7777_00f4, |g| {
            let gp_put_at = PRAMIN_TEST + 0x308c;
            let dwords = {
                // SAFETY: the test holds the GPU as the RM API lock would, so it alone uses the scratch.
                let words = unsafe { &mut *core::ptr::addr_of_mut!(SCRUB_PB_WORDS) };
                ce::encode_init_push_class(0xc7b5, SCRUB_SEM_VA, 1, words).expect("encode")
            };

            // Ampere, USERD in the BAR1 window: one write there, then the doorbell.
            g.scrub.gp_put = 7;
            submit_push(g, dwords, 8).expect("submit through BAR1");
            assert_eq!(accesses(), [(W, 0x308c, 8), (BW, u64::from(VF_DOORBELL), 0x0002_0005)]);
            assert_eq!((g.scrub.gp_put, g.scrub.last_submit), (8, 8));

            // Ampere, no window: through the BAR0 window, read back, FB flush, doorbell.
            g.mem.test_set_pt_window(None);
            // SAFETY: a fixture switch without arguments.
            unsafe { fixture_gsp_regs(true) };
            submit_push(g, dwords, 9).expect("submit through BAR0");
            assert_eq!(
                accesses(),
                [
                    (BR, 0x1700, 0),
                    (BW, 0x1700, 0x100),
                    (BR, 0x1700, 0x100),
                    (BW, gp_put_at, 9),
                    (BR, 0x1700, 0x100),
                    (BR, gp_put_at, 9),
                    (BW, u64::from(fw::UFLUSH_FB_FLUSH), 1),
                    (BR, u64::from(fw::UFLUSH_FB_FLUSH), 0),
                    (BW, u64::from(VF_DOORBELL), 0x0002_0005),
                ]
            );

            // Hopper and later, even with the window: the BAR0 path and its flush before the doorbell.
            g.mem.flush_mode = fw::SysmembarFlush::XalUflush;
            g.mem.test_set_pt_window(Some(RING_TEST_AREA));
            // SAFETY: as above.
            unsafe { fixture_gsp_regs(true) };
            submit_push(g, dwords, 10).expect("submit on Hopper");
            let log = accesses();
            assert!(!log.iter().any(|a| a.0 == W), "{log:x?}");
            let put = log.iter().position(|a| *a == (BW, gp_put_at, 10)).expect("GP_PUT through BAR0");
            let drain = log.iter().position(|a| a.0 == R).expect("BAR1 drained");
            let flush = log
                .iter()
                .position(|a| a.0 == BR && a.1 == u64::from(fw::XAL_UFLUSH_FB_FLUSH))
                .expect("FB flush");
            assert!(put < drain && drain < flush, "{log:x?}");
            assert_eq!(log.last(), Some(&(BW, u64::from(VF_DOORBELL), 0x0002_0005)));
        });
    }

    /// Frees queue without a wait for as many scrubs as stock's list holds (`MAX_SCRUB_ITEMS`, less the entries that
    /// stay free), each push in a slot of its own, and later ones go round the ring as scrubs end.
    #[test]
    fn a_burst_of_frees_fills_the_ring_before_one_waits() {
        const BURST: u32 = 4096 - 32;
        const BYTES: u64 = 0x1_0000;
        with_test_ring(0x7777_00f6, |g| {
            g.scrub.state = STATE_ACTIVE;
            // no scrub ends: the semaphore stays 0
            for i in 0..BURST {
                let base = u64::from(i) * BYTES;
                assert_eq!(submit_range(g, base, BYTES), Ok(()), "free {i}");
                assert_eq!((noted_len(), noted_chunk(0)), (1, (base, BYTES, i + 1)));
            }
            for i in 0..BURST {
                let (push, words) = ring_push(g, u64::from(i));
                assert_eq!(push, PB_OFF + u64::from(i) * PB_SLOT_BYTES);
                assert_eq!(words[words.len() - 3], i + 1, "push {i}");
            }
            for i in BURST..3 * GPFIFO_ENTRIES {
                g.scrub.ring.wr32(g.sys.dma(), SEM_OFF, i + 1 - BURST).expect("one scrub ends");
                assert_eq!(submit_range(g, 0, BYTES), Ok(()), "free {i}");
                assert_eq!(ring_word(g, SEM_OFF), i + 1 - BURST, "a push over the semaphore");
            }
            assert_eq!((g.scrub.gp_put, g.scrub.last_submit), (0, 3 * GPFIFO_ENTRIES));
        });
    }

    /// A copy between video memory and scattered host pages names each run of pages. Such a push is longer than a slot,
    /// so it has a place of its own and the slots around stay as they are.
    #[test]
    fn a_copy_of_scattered_pages_fills_a_long_push_of_its_own() {
        with_test_ring(0x7777_00f9, |g| {
            g.scrub.state = STATE_ACTIVE;
            // the semaphore says that every push has ended
            g.scrub.ring.wr32(g.sys.dma(), SEM_OFF, 4).expect("semaphore");
            let pages: std::vec::Vec<u64> = (0..100).map(|i| 0x10_0000 + i * 0x2000).collect();
            let path = ce::CopyPath::Evict {
                vram: 0x1000,
                pages: &pages,
            };
            assert!(copy(g, path) == ce::ScrubCeOutcome::Done);
            assert_eq!(g.scrub.last_submit, 4, "pushes for 100 runs");
            for i in 0..4 {
                let (push, words) = ring_push(g, i);
                assert_eq!((push, words.len() > PB_SLOT_DWORDS), (LONG_PUSH_OFF, true), "push {i}");
                if i == 3 {
                    assert_eq!(words[words.len() - 3], 4, "its payload");
                }
            }
            assert!((0..8 * PB_SLOT_DWORDS as u64).all(|i| ring_word(g, PB_OFF + i * 4) == 0));
            assert_eq!(ring_word(g, SEM_OFF), 4, "a push over the semaphore");
        });
    }

    /// A context buffer in the kernel-side area does not wait behind the scrubs of a burst of frees where the CPU has a
    /// window to zero it through. Elsewhere it takes its place in the queue.
    #[test]
    fn a_context_buffer_does_not_wait_for_queued_scrubs() {
        with_test_ring(0x7777_00f8, |g| {
            g.scrub.state = STATE_ACTIVE;
            g.mem.bar1_mapped = g.mem.int_top;
            assert!(!has_queued(g));
            // no scrub ends: the semaphore stays 0
            assert_eq!(submit_range(g, 0, 0x1_0000), Ok(()));
            assert!(has_queued(g));
            let pa = objs::alloc_ctx_zeroed(g, 0x1800).expect("a context buffer");
            assert_eq!(accesses().last(), Some(&(b'C', pa, 0x2000)));
            assert_eq!((g.scrub.last_submit, g.scrub.state), (1, STATE_ACTIVE));

            // no window: the copy engine zeroes it, behind the scrub (the semaphore says that both have ended)
            g.mem.bar1_mapped = 0;
            g.scrub.ring.wr32(g.sys.dma(), SEM_OFF, 2).expect("both end");
            let (before, queued) = (accesses().iter().filter(|a| a.0 == b'C').count(), has_queued(g));
            assert!(queued && objs::alloc_ctx_zeroed(g, 0x1800).is_some());
            assert_eq!(accesses().iter().filter(|a| a.0 == b'C').count(), before);
            assert_eq!((g.scrub.last_submit, g.scrub.state), (2, STATE_ACTIVE));

            let (floor, top) = (g.mem.int_floor, g.mem.int_top);
            assert!(!g.mem.area_in_bar1(floor, 0x1000));
            g.mem.bar1_mapped = top;
            assert!(g.mem.area_in_bar1(floor, top - floor));
            for (pa, bytes) in [(floor - 0x1000, 0x1000), (top - 0x1000, 0x2000), (top + 0x1000, 0x1000), (floor, u64::MAX)] {
                assert!(!g.mem.area_in_bar1(pa, bytes), "{pa:#x} {bytes:#x}");
            }
            g.mem.bar1_mapped = pa + 0x1000;
            assert!(g.mem.area_in_bar1(pa, 0x1000) && !g.mem.area_in_bar1(pa, 0x2000));

            // the window shows the buffer, but only the part below 16 MiB can be mapped: the copy engine zeroes all of
            // it, and nothing goes through the BAR0 window
            let mut map = [0u64; 1];
            g.mem.test_set_pool(RING_TEST_AREA - 0x8000, 16, map.as_mut_ptr());
            g.mem.bar1_mapped = g.mem.int_top;
            g.scrub.ring.wr32(g.sys.dma(), SEM_OFF, 3).expect("the push ends");
            assert!(has_queued(g));
            // SAFETY: a fixture switch with a plain argument.
            unsafe { fixture_bar1_zero_fails_after(1) };
            let pa = objs::alloc_ctx_zeroed(g, 0x9000);
            // SAFETY: as above.
            unsafe { fixture_bar1_zero_fails_after(u32::MAX) };
            assert_eq!(pa, Some(RING_TEST_AREA - 0x8000));
            let log = accesses();
            assert_eq!(log.iter().rfind(|a| a.0 == b'C'), Some(&(b'C', RING_TEST_AREA - 0x8000, 0x8000)));
            assert!(!log.iter().any(|a| a.1 == 0x1700), "the BAR0 window was moved");
            assert_eq!((g.scrub.last_submit, g.scrub.state), (3, STATE_ACTIVE));
            let pushed = ring_push(g, 2).1;
            let (dwords, bytes) = encode_scrub_push(g, RING_TEST_AREA - 0x8000, 0x9000, 3).expect("a push");
            // SAFETY: the test holds the GPU as the RM API lock would, so it alone uses the scratch.
            assert_eq!((pushed, bytes), (unsafe { slot_scratch() }[..dwords].to_vec(), 0x9000));

            // an empty queue: the copy engine zeroes the buffer, also where the window shows it. This push never ends.
            assert!(!has_queued(g));
            assert!(objs::alloc_ctx_zeroed(g, 0x1000).is_some());
            assert_eq!((g.scrub.last_submit, g.scrub.state), (4, STATE_FAILED));
            g.mem.bar1_mapped = 0;
        });
    }

    /// The wait at the end of a sleep copy is for no more copies than end in time on a slow PCIe link.
    #[test]
    fn a_sleep_copy_does_not_fill_the_ring() {
        with_test_ring(0x7777_00f7, |g| {
            g.scrub.state = STATE_ACTIVE;
            let buffer = sleep_copy::SleepBuffer::new(g.pci, 4 << 30).expect("test buffer");
            // no copy ends: the semaphore stays 0
            assert_eq!(sleep_copy::copy(g, 0, &buffer, true), Err(ETIMEDOUT));
            assert_eq!(g.scrub.last_submit, 480);
        });
    }

    /// Used runs of video memory lie one after the other in the buffer, whose chunks they do not line up with: each
    /// push names the video memory and the place in the buffer that belong together, in both directions.
    #[test]
    fn a_sleep_copy_packs_the_used_runs() {
        const MIB: u64 = 1 << 20;
        // where the stub puts the first chunk of 2 MiB; the others follow
        const DMA: u64 = 0x1_0000_0000;
        let runs = [(0u64, MIB), (0x4000_0000, 2 * MIB), (0x8000_1000, 0x3000)].map(|(base, bytes)| {
            nv_rs_core::rmapi::memory::Extent { base, last: base + bytes - 1 }
        });
        with_test_ring(0x7777_00fb, |g| {
            g.scrub.state = STATE_ACTIVE;
            let buffer = sleep_copy::SleepBuffer::new(g.pci, 4 * MIB).expect("test buffer");
            for save in [true, false] {
                let first = g.scrub.last_submit;
                // the semaphore says that every push has ended
                g.scrub.ring.wr32(g.sys.dma(), SEM_OFF, first + 4).expect("semaphore");
                assert_eq!(sleep_copy::copy_runs(g, runs.into_iter(), &buffer, save), Ok(()));
                assert_eq!(g.scrub.last_submit, first + 4);
                let pushes = [
                    (0, DMA, MIB),
                    (0x4000_0000, DMA + MIB, MIB),
                    (0x4000_0000 + MIB, DMA + 2 * MIB, MIB),
                    (0x8000_1000, DMA + 3 * MIB, 0x3000),
                ];
                for (i, (vram, dma, bytes)) in (0..).zip(pushes) {
                    let seq = first + 1 + i;
                    // SAFETY: the test holds the GPU as the RM API lock would, so it alone uses the scratch.
                    let words = unsafe { slot_scratch() };
                    let push = ce::encode_vram_sysmem_copy_push(vram, dma, save, bytes, SCRUB_SEM_VA, seq, words);
                    let (dwords, covered) = push.expect("encode");
                    assert_eq!(covered, bytes);
                    assert_eq!(ring_push(g, u64::from(first + i)).1, words[..dwords], "push {i}, save {save}");
                }
            }
            // the runs need more than the buffer has
            let runs = [nv_rs_core::rmapi::memory::Extent { base: 0, last: 4 * MIB }];
            assert_eq!(sleep_copy::copy_runs(g, runs.into_iter(), &buffer, true), Err(EINVAL));
        });
    }

    /// Runs `test` on a GPU with the scrubber's ring and its USERD, the fourth page of a 64 KiB area at 16 MiB
    /// ([`RING_TEST_AREA`]) that the BAR1 window covers, as on Ampere.
    pub(crate) fn with_test_ring(gpu: u32, test: impl FnOnce(&mut Ga10xGpu)) {
        let _fixture_guard = SCRUB_FIXTURE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        struct RegsReset;
        impl Drop for RegsReset {
            fn drop(&mut self) {
                // SAFETY: a fixture switch without arguments.
                unsafe { fixture_gsp_regs(false) };
            }
        }
        // SAFETY: a fresh fixture PCI handle, closed at the end of the test.
        let dma_pci = unsafe { fixture_pci_create() };
        assert!(!dma_pci.is_null());
        let _reset = RegsReset;
        crate::ga10x_gsp::with_test_running_no_send_transport(|gsp| {
            crate::ga10x::with_test_control_gpu(gpu, gsp, || {
                let g = crate::ga10x::get(gpu).expect("test gpu");
                g.sys.open(dma_pci, 0x1000).expect("open test syspool");
                g.sys
                    .alloc_dma_buf(&mut g.scrub.ring, RING_BYTES)
                    .expect("alloc test scrub ring");
                let mut map = [0u64; 1];
                g.mem.test_set_pool(RING_TEST_AREA, 16, map.as_mut_ptr());
                g.scrub.userd_pa = RING_TEST_AREA + 0x3000;
                g.scrub.work_token = 0x0002_0005;
                g.mem.flush_mode = fw::SysmembarFlush::LegacyUflush;
                g.mem.test_set_pt_window(Some(RING_TEST_AREA));
                // SAFETY: a fixture switch without arguments.
                unsafe { fixture_gsp_regs(true) };
                test(g);
                g.mem.test_set_pt_window(None);
                g.mem.test_set_pool(0, 0, core::ptr::null_mut());
                g.sys.free_dma_buf(&mut g.scrub.ring);
                assert!(g.sys.close());
            });
        });
        // SAFETY: `dma_pci` came from `fixture_pci_create` above and is closed once.
        assert_eq!(unsafe { fixture_pci_close(dma_pci) }, 0);
    }

    /// The channel is up, and `last` is the last scrub that has ended.
    pub(crate) fn scrubs_ended(g: &mut Ga10xGpu, last: u32) {
        g.scrub.state = STATE_ACTIVE;
        g.scrub.ring.wr32(g.sys.dma(), SEM_OFF, last).expect("semaphore");
    }

    /// A new channel in place of the old one, after `submitted` pushes. Only the one of [`init_inner`] has ended.
    pub(crate) fn channel_made_anew(g: &mut Ga10xGpu, submitted: u32) {
        (g.scrub.gp_put, g.scrub.last_submit) = (submitted, submitted);
        g.scrub.channel += 1;
        scrubs_ended(g, 1);
    }

    /// A wait ends with its scrub, and also when that scrub cannot end any more: the channel has stopped, the GPU is
    /// gone, or the channel was made anew, whatever the new one has to do.
    #[test]
    fn a_wait_is_over_when_its_scrub_cannot_end_any_more() {
        const GPU: u32 = 0x7777_00fa;
        with_test_ring(GPU, |g| {
            scrubs_ended(g, 0);
            for i in 0..3 {
                assert_eq!(submit_range(g, i * 0x1_0000, 0x1_0000), Ok(()));
            }
            let over = |g: &mut Ga10xGpu, channel| [1, 2, 3].map(|seq| wait_over(g, channel, seq));
            let old = g.scrub.channel;
            assert_eq!(over(g, old), [false; 3]);
            scrubs_ended(g, 2);
            assert_eq!(over(g, old), [true, true, false]);
            channel_made_anew(g, 3);
            assert_eq!(over(g, old), [true; 3]);
            assert_eq!(over(g, old + 1), [true, false, false], "its own scrubs");
            g.scrub.state = STATE_FAILED;
            assert_eq!(over(g, old + 1), [true; 3]);
        });
        assert!(crate::gsp_route::scrub_wait_over(GPU, 3)());
    }

    /// USERD goes to the BAR1 window, from its top, while the window has a free page, and below it otherwise.
    #[test]
    fn userd_goes_to_the_bar1_window() {
        let _fixture_guard = SCRUB_FIXTURE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let gpu = 0x7777_00f5u32;
        // SAFETY: a fresh fixture PCI handle, closed at the end of the test.
        let pci = unsafe { fixture_pci_create() };
        assert!(!pci.is_null());
        crate::ga10x_gsp::with_test_running_no_send_transport(|gsp| {
            crate::ga10x::with_test_control_gpu(gpu, gsp, || {
                let g = crate::ga10x::get(gpu).expect("test gpu");
                g.sys.open(pci, 0x1000).expect("open test syspool");
                g.mem
                    .init_zero_fb_sized(
                        core::ptr::null_mut(),
                        fw::StaticInfo::default(),
                        false,
                        false,
                        &mut g.sys,
                        1 << 20,
                    )
                    .expect("init test area");
                let (floor, top) = (g.mem.int_floor, g.mem.int_floor + (1 << 20));
                g.mem.test_set_pt_window(Some(top - 0x2000));
                assert_eq!(alloc_userd(g), Some(top - 0x1000));
                assert_eq!(alloc_userd(g), Some(top - 0x2000));
                assert_eq!(alloc_userd(g), Some(floor), "the window is full");
                g.mem.test_set_pt_window(None);
                assert_eq!(alloc_userd(g), Some(floor + 0x1000), "no window");
                g.mem.fini();
                g.mem.free_sys_pool_after_gsp_stop(&mut g.sys);
                assert!(g.sys.close());
            });
        });
        // SAFETY: `pci` came from `fixture_pci_create` above and is closed once.
        assert_eq!(unsafe { fixture_pci_close(pci) }, 0);
    }

    /// `NV_PRAMIN`, the BAR0 window into video memory.
    const PRAMIN_TEST: u64 = 0x70_0000;
    const RING_TEST_AREA: u64 = 0x0100_0000;
}
