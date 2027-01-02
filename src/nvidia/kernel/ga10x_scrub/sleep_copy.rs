//! Copies between video memory and the system memory that keeps it during a sleep, on the scrubber's channel.
use super::*;
use crate::kernel_vec::AutoKernelVec;
use core::ffi::c_void;
use nv_rs_core::rmapi::backing_set::{self, BackingSet};
use nv_rs_core::rmapi::memory::Extent;
use nv_rs_core::rmapi::page_set::{self, PAGE};

unsafe extern "C" {
    fn nv_rs_sleep_buffer_alloc(pci: *mut c_void, bytes: u64, out: *mut *mut c_void) -> i32;
    fn nv_rs_sleep_buffer_free(handle: *mut c_void);
    fn nv_rs_sleep_buffer_abandon(handle: *mut c_void, gpu_id: u32);
    fn nv_rs_sleep_buffer_free_abandoned(gpu_id: u32);
    fn nv_rs_sleep_buffer_retain_abandoned(gpu_id: u32);
    fn nv_rs_sleep_buffer_chunk(handle: *const c_void, index: usize, dma: *mut u64) -> u64;
    fn nv_rs_sleep_buffer_at(handle: *const c_void, offset: u64) -> *mut c_void;
    fn nv_rs_sleep_buffer_sync(handle: *mut c_void, for_cpu: bool);
    fn nv_rs_sleep_buffer_fill(handle: *mut c_void, seed: u64);
    fn nv_rs_sleep_buffer_mismatches(handle: *const c_void, seed: u64) -> u64;
}

/// System memory for one range of video memory.
pub(crate) struct SleepBuffer {
    handle: *mut c_void,
    bytes: u64,
}

impl SleepBuffer {
    pub(crate) fn new(pci: *mut c_void, bytes: u64) -> Result<Self, i32> {
        let mut handle = core::ptr::null_mut();
        // SAFETY: `pci` is the live adapter handle of the GPU.
        match unsafe { nv_rs_sleep_buffer_alloc(pci, bytes, &mut handle) } {
            0 => Ok(Self { handle, bytes }),
            e => Err(e),
        }
    }

    /// The 4 KiB at `offset`. No copy may use the buffer meanwhile.
    fn page(&mut self, offset: u64) -> Result<&mut [u32], i32> {
        if !valid_page_offset(offset, self.bytes) {
            return Err(EINVAL);
        }
        // SAFETY: `handle` is live, `offset` is 4 KiB-aligned, and `[offset, offset + 0x1000)`
        // lies within the buffer's whole-page chunks.
        let page = unsafe { nv_rs_sleep_buffer_at(self.handle, offset) };
        if page.is_null() {
            return Err(EINVAL);
        }
        // SAFETY: `nv_rs_sleep_buffer_at` returned a page-aligned 4 KiB window within a single
        // chunk (1024 `u32` words), borrowed exclusively via `&mut self`.
        Ok(unsafe { core::slice::from_raw_parts_mut(page.cast::<u32>(), 1024) })
    }

    /// Keeps the memory until [`after_gsp_stop`]: a copy that did not end may still use it. The caller holds the RM API
    /// node's lock.
    fn abandon(self, gpu_id: u32) {
        // SAFETY: `handle` is live, and its owner is the list from here on.
        unsafe { nv_rs_sleep_buffer_abandon(core::mem::ManuallyDrop::new(self).handle, gpu_id) };
    }
}

impl Drop for SleepBuffer {
    fn drop(&mut self) {
        // SAFETY: `handle` came from `nv_rs_sleep_buffer_alloc` and is freed once.
        unsafe { nv_rs_sleep_buffer_free(self.handle) };
    }
}

/// Frees the buffers of copies that did not end: the DMA of `gpu_id` has stopped. The caller holds the RM API node's lock.
pub(crate) fn after_gsp_stop(gpu_id: u32) {
    // SAFETY: no copy can use them any more.
    unsafe { nv_rs_sleep_buffer_free_abandoned(gpu_id) };
}

/// The same for a GPU that is given up without a confirmed stop: they wait for a reset of the device, with its other DMA
/// memory. The caller holds the RM API node's lock.
pub(crate) fn abandon_pci(gpu_id: u32) {
    // SAFETY: the buffers stay allocated and mapped.
    unsafe { nv_rs_sleep_buffer_retain_abandoned(gpu_id) };
}

/// Copies in flight at most, fewer than the ring holds. The last wait of [`copy`] is for all of them, and they run at the
/// speed of the PCIe link: these (up to 2 MiB each) end within [`SCRUB_TIMEOUT_US`] from 0.5 GB/s on, a full ring of
/// them would need more than 4 GB/s.
const COPIES_IN_FLIGHT: u32 = 480;

/// Copies the whole of `buffer` from (`save`) or to the video memory at `vram`, as [`copy_runs`] does.
pub(crate) fn copy(g: &mut Ga10xGpu, vram: u64, buffer: &SleepBuffer, save: bool) -> Result<(), i32> {
    let last = vram.checked_add(buffer.bytes).and_then(|end| end.checked_sub(1)).ok_or(EINVAL)?;
    copy_runs(g, core::iter::once(Extent { base: vram, last }), buffer, save)
}

/// Copies `runs` of video memory to `buffer` (`save`), where they lie one after the other, or back, and waits for the
/// end. On an error copies may still be under way.
#[inline(never)]
pub(crate) fn copy_runs(
    g: &mut Ga10xGpu,
    runs: impl Iterator<Item = Extent>,
    buffer: &SleepBuffer,
    save: bool,
) -> Result<(), i32> {
    if !is_active(g) {
        return Err(EINVAL);
    }
    // SAFETY: a live buffer; no copy uses it yet.
    unsafe { nv_rs_sleep_buffer_sync(buffer.handle, false) };
    // the chunk of the buffer that is next, and how much of it is taken
    let (mut index, mut taken) = (0usize, 0u64);
    for run in runs {
        let mut vram = run.base;
        while vram <= run.last {
            let mut dma = 0u64;
            // SAFETY: as above
            let chunk = unsafe { nv_rs_sleep_buffer_chunk(buffer.handle, index, &mut dma) };
            // no chunk left: the buffer is too small
            let bytes = chunk.saturating_sub(taken).min(run.last - vram + 1);
            if bytes == 0 {
                return Err(EINVAL);
            }
            drain_for(g, 1, COPIES_IN_FLIGHT)?;
            let seq = g.scrub.last_submit.wrapping_add(1).max(1);
            // SAFETY: `&mut Ga10xGpu` under the RM API lock serializes `SCRUB_PB_WORDS`.
            let words = unsafe { slot_scratch() };
            let push = ce::encode_vram_sysmem_copy_push(vram, dma + taken, save, bytes, SCRUB_SEM_VA, seq, words);
            let (dwords, covered) = push.ok_or(EINVAL)?;
            if covered != bytes {
                return Err(EINVAL);
            }
            submit_push(g, dwords, seq)?;
            vram += bytes;
            taken += bytes;
            if taken == chunk {
                (index, taken) = (index + 1, 0);
            }
        }
    }
    wait_seq(g, g.scrub.last_submit, SCRUB_TIMEOUT_US)?;
    // SAFETY: the copies have ended.
    unsafe { nv_rs_sleep_buffer_sync(buffer.handle, true) };
    Ok(())
}

/// The used pages of the programs' memory.
struct UsedPages {
    heap: Extent,
    /// [`page_set`], allocated whole ahead of the save.
    pages: AutoKernelVec<u64>,
    /// For a [`BackingSet`], allocated with it; after the save the room of [`Self::index`].
    seen: AutoKernelVec<backing_set::Entry>,
}

impl UsedPages {
    /// None used yet. `None` without the memory. The caller holds the RM API node's lock.
    #[cfg(not(test))]
    fn new(heap: Extent) -> Option<Self> {
        let words = usize::try_from(page_set::words(heap.last - heap.base + 1)).ok()?;
        let mut pages = AutoKernelVec::new();
        // SAFETY: a zeroed `u64` is valid and needs no drop.
        let zeroed = unsafe { pages.0.reallocate_zeroed_with(words, |_, _| Some(words)) };
        // the programs' next `MORE_BYTES` are one backing a page at most
        // SAFETY: the caller's lock; nothing here refers to the node.
        let backings = unsafe { crate::rmapi_node::ga10x_used_video_backings() } + (MORE_BYTES / PAGE) as usize;
        let entries = backing_set::entries(backings)?;
        let mut seen = AutoKernelVec::new();
        // SAFETY: as for `pages`.
        let zeroed = zeroed && unsafe { seen.0.reallocate_zeroed_with(entries, |_, _| Some(entries)) };
        zeroed.then_some(Self { heap, pages, seen })
    }

    /// Finds the pages that are in use now, without an allocation, and returns their bytes. `None` when the programs
    /// made more allocations than [`Self::new`] left room for. The caller holds the RM API node's lock.
    fn fill(&mut self, gpu_id: u32) -> Option<u64> {
        let Extent { base, last } = self.heap;
        let set = self.pages.0.as_mut_slice();
        page_set::clear(set);
        // SAFETY: the caller's lock; nothing here refers to the node.
        let found = unsafe {
            let mut seen = BackingSet::new(self.seen.0.as_mut_slice());
            crate::rmapi_node::ga10x_visit_used_video(gpu_id, &mut seen, &mut |used| {
                let (first, end) = (used.base.max(base), used.last.min(last));
                first > end || page_set::insert(set, (first - base) / PAGE, (end - base) / PAGE)
            })
        };
        found.then(|| page_set::count(self.pages.0.as_slice()) * PAGE)
    }

    /// Their runs, in address order.
    fn runs(&self) -> impl Iterator<Item = Extent> + '_ {
        let mut from = 0;
        core::iter::from_fn(move || {
            let (first, last) = page_set::next_run(self.pages.0.as_slice(), from)?;
            from = last + 1;
            let last = (self.heap.base + last * PAGE + (PAGE - 1)).min(self.heap.last);
            Some(Extent { base: self.heap.base + first * PAGE, last })
        })
    }

    /// Makes [`Self::offset_of`] work, until the next [`Self::fill`]. The index takes the place of `seen`, which only
    /// `fill` needs, so this allocates nothing: with one word for 16 MiB there is more than enough room.
    fn index(&mut self) {
        page_set::fill_index(self.pages.0.as_slice(), self.seen.0.as_mut_slice().as_flattened_mut());
    }

    /// Where `vram` lies in a buffer that holds [`Self::runs`] one after the other. `None` when it is not in use.
    fn offset_of(&self, vram: u64) -> Option<u64> {
        let at = vram.checked_sub(self.heap.base)?;
        let before = page_set::rank(self.pages.0.as_slice(), self.seen.0.as_slice().as_flattened(), at / PAGE)?;
        Some(before * PAGE + at % PAGE)
    }
}

/// The used video memory of a GPU whose GSP-RM has saved itself and stopped.
struct Saved {
    /// The runs of `used`, one after the other.
    client: SleepBuffer,
    used: UsedPages,
    /// The kernel side's area.
    area: SleepBuffer,
    /// Used up by the save.
    request: ga10x_gsp::HeapRequest,
    /// [`crate::ga10x::vid_pte_clears`] before the copy.
    pte_clears: u64,
}

const PAGE_BYTES: u64 = 0x1000;

/// Returns `true` when `offset` is 4 KiB-aligned and `[offset, offset + 4 KiB)` fits within
/// `bytes` without overflow.
#[inline(always)]
fn valid_page_offset(offset: u64, bytes: u64) -> bool {
    (offset & (PAGE_BYTES - 1)) == 0
        && offset
            .checked_add(PAGE_BYTES)
            .is_some_and(|end| end <= bytes)
}

/// What [`sleep`] saved for [`wake`].
struct Asleep(core::cell::UnsafeCell<Option<(u32, Saved)>>);
// SAFETY: used only under the RM API node's lock.
unsafe impl Sync for Asleep {}
static ASLEEP: Asleep = Asleep(core::cell::UnsafeCell::new(None));

/// What is left of a sleep that failed while the GPU cannot copy its memory itself ([`leave`]).
struct Left<T> {
    gpu_id: u32,
    /// A copy of [`restore`] did not end and may still read `saved.client`.
    reading: bool,
    saved: T,
}
// a move of more bytes would be a call of `memcpy`
const _: () = assert!(size_of::<Option<Left<Saved>>>() <= 128);

/// One for each GPU.
struct LeftSlots<T>([Option<Left<T>>; crate::ga10x::MAX_GPUS]);

impl<T> LeftSlots<T> {
    const fn new() -> Self {
        Self([const { None }; crate::ga10x::MAX_GPUS])
    }

    /// The GPU has none yet.
    fn put(&mut self, left: Left<T>) {
        if let Some(free) = self.0.iter_mut().find(|s| s.is_none()) {
            *free = Some(left);
        }
    }

    fn get(&mut self, gpu_id: u32) -> Option<&mut T> {
        self.0.iter_mut().flatten().find(|left| left.gpu_id == gpu_id).map(|left| &mut left.saved)
    }

    fn take(&mut self, gpu_id: u32) -> Option<Left<T>> {
        self.0.iter_mut().find(|s| s.as_ref().is_some_and(|left| left.gpu_id == gpu_id))?.take()
    }
}

struct LeftCell(core::cell::UnsafeCell<LeftSlots<Saved>>);
// SAFETY: used only under the RM API node's lock.
unsafe impl Sync for LeftCell {}
static LEFT: LeftCell = LeftCell(core::cell::UnsafeCell::new(LeftSlots::new()));

/// Reservation slot protected by `NodeLockGuard`, tracking a per-attempt token across the
/// unlocked `SleepBuffer` allocation window so overlapping or superseded attempts never clobber
/// another reservation or release a newer attempt's GSP save area.
struct ReserveSlot<T> {
    saved: Option<(u32, T)>,
    in_flight: Option<(u32, u64)>,
    next_token: u64,
}

#[derive(Debug, Eq, PartialEq)]
enum BeginReserve<T> {
    Claimed { token: u64, replaced: Option<T> },
    AlreadyReserved,
    Busy,
}

#[derive(Debug, Eq, PartialEq)]
enum FinishReserve<T> {
    Stored { replaced: Option<T> },
    ReleaseGsp { discarded: Option<T> },
    Superseded { discarded: Option<T> },
}

impl<T> ReserveSlot<T> {
    const fn new() -> Self {
        Self {
            saved: None,
            in_flight: None,
            next_token: 0,
        }
    }

    fn reserved_for_other(&self, gpu_id: u32) -> bool {
        self.saved.as_ref().is_some_and(|(id, _)| *id != gpu_id)
    }

    /// Starts an unlocked reservation attempt for `gpu_id`. Refuses if another GPU holds a
    /// reservation or any attempt (same or other GPU) is already in flight, and keeps an
    /// existing same-GPU reservation intact when `matches_existing` returns `true`.
    fn begin(&mut self, gpu_id: u32, matches_existing: impl FnOnce(&T) -> bool) -> BeginReserve<T> {
        if self.reserved_for_other(gpu_id) || self.in_flight.is_some() {
            return BeginReserve::Busy;
        }
        if let Some((_, existing)) = self.saved.as_ref() {
            if matches_existing(existing) {
                return BeginReserve::AlreadyReserved;
            }
        }
        let replaced = self.saved.take().map(|(_, saved)| saved);
        self.next_token = self.next_token.wrapping_add(1).max(1);
        let token = self.next_token;
        self.in_flight = Some((gpu_id, token));
        BeginReserve::Claimed { token, replaced }
    }

    /// Completes the attempt identified by `(gpu_id, token)` after reacquiring the lock.
    fn finish(
        &mut self,
        gpu_id: u32,
        token: u64,
        candidate: Option<T>,
        gpu_present: bool,
    ) -> FinishReserve<T> {
        if self.in_flight != Some((gpu_id, token)) {
            return FinishReserve::Superseded {
                discarded: candidate,
            };
        }
        self.in_flight = None;
        if gpu_present && !self.reserved_for_other(gpu_id) {
            if let Some(saved) = candidate {
                let replaced = self.saved.replace((gpu_id, saved)).map(|(_, old)| old);
                return FinishReserve::Stored { replaced };
            }
        }
        FinishReserve::ReleaseGsp {
            discarded: candidate,
        }
    }

    /// Takes any stored reservation for `gpu_id` and invalidates any in-flight attempt for
    /// `gpu_id` so a racing [`reserve`] cannot commit stale buffers afterwards.
    fn take(&mut self, gpu_id: u32) -> Option<T> {
        if self.in_flight.is_some_and(|(id, _)| id == gpu_id) {
            self.in_flight = None;
        }
        self.saved
            .take_if(|(id, _)| *id == gpu_id)
            .map(|(_, saved)| saved)
    }
}

struct ReservedCell(core::cell::UnsafeCell<ReserveSlot<Saved>>);
// SAFETY: used only under the RM API node's lock.
unsafe impl Sync for ReservedCell {}
/// The memory for a pending sleep, from [`reserve`].
static RESERVED: ReservedCell = ReservedCell(core::cell::UnsafeCell::new(ReserveSlot::new()));

/// The bytes of the kernel side's area; `None` when the video memory cannot be saved.
fn area_bytes(g: &Ga10xGpu) -> Option<u64> {
    let area = g.mem.int_top.saturating_sub(g.mem.int_floor);
    (g.mem.client_last >= g.mem.client_base && is_active(g) && !g.mem.zero_fb && area != 0 && !g.mem.any_lent())
        .then_some(area)
}

/// What the programs may still allocate between [`reserve`] and their freeze.
#[cfg(not(test))]
const MORE_BYTES: u64 = 256 << 20;

/// Allocates the memory for a [`sleep`] ahead of it, while the kernel can still make room, and before a hibernation
/// counts the pages of its image. Without it the GPU is not saved.
#[cfg(not(test))]
pub(crate) fn reserve(gpu_id: u32) {
    let (claimed, replaced) = {
        let _guard = crate::gsp_quarantine::NodeLockGuard::acquire();
        // SAFETY: the lock is held.
        let slot = unsafe { &mut *RESERVED.0.get() };
        if slot.reserved_for_other(gpu_id) || slot.in_flight.is_some() {
            return;
        }
        let Some(g) = crate::ga10x::get(gpu_id) else {
            return;
        };
        let sizes = area_bytes(g).and_then(|area| {
            // under the lock: it is small, and the size of the save follows from it
            let mut used = UsedPages::new(Extent { base: g.mem.client_base, last: g.mem.client_last })?;
            let most = used.heap.last - used.heap.base + 1;
            let client = (used.fill(gpu_id)? + MORE_BYTES).min(most).next_multiple_of(PAGE);
            Some((used, client, area))
        });
        let Some((used, client, area)) = sizes else {
            ga10x_gsp::error(
                g.pci,
                b"sleep: video memory cannot be saved (scrubber active, zero FB, lent by the heap), or none left to list it\0",
                u64::from(is_active(g)),
                u64::from(g.mem.zero_fb),
                u64::from(g.mem.any_lent()),
                0,
            );
            return;
        };
        let BeginReserve::Claimed { token, replaced } = slot.begin(gpu_id, |existing| {
            existing.client.bytes == client
                && existing.area.bytes == area
                && existing.used.heap == used.heap
                && existing.used.seen.0.len() >= used.seen.0.len()
        }) else {
            return;
        };
        let claimed = match g.sleep_reserve_gsp() {
            Ok(request) => Some((g.pci, (used, client, area), request, token)),
            Err(e) => {
                ga10x_gsp::error(g.pci, b"sleep: GSP-RM's save area not prepared (errno)\0", e as u64, 0, 0, 0);
                if let FinishReserve::ReleaseGsp { .. } = slot.finish(gpu_id, token, None, false) {
                    g.sleep_release_gsp();
                }
                None
            }
        };
        (claimed, replaced)
    };
    drop(replaced);
    let Some((pci, (used, client, area), request, token)) = claimed else {
        return;
    };
    // not under the lock, which the programs still need: the caller keeps the GPU bound
    let candidate = match (SleepBuffer::new(pci, client), SleepBuffer::new(pci, area)) {
        (Ok(client), Ok(area)) => Some(Saved {
            client,
            used,
            area,
            request,
            pte_clears: 0,
        }),
        _ => {
            ga10x_gsp::error(pci, b"sleep: too little free system memory for the save (bytes)\0", client, area, 0, 0);
            None
        }
    };
    let discarded = {
        let _guard = crate::gsp_quarantine::NodeLockGuard::acquire();
        // SAFETY: the lock is held.
        let slot = unsafe { &mut *RESERVED.0.get() };
        let gpu_present = crate::ga10x::get(gpu_id).is_some();
        match slot.finish(gpu_id, token, candidate, gpu_present) {
            FinishReserve::Stored { replaced } => replaced,
            FinishReserve::ReleaseGsp { discarded } => {
                if let Some(g) = crate::ga10x::get(gpu_id) {
                    g.sleep_release_gsp();
                }
                discarded
            }
            FinishReserve::Superseded { discarded } => discarded,
        }
    };
    drop(discarded);
}

/// The bytes of the programs that [`save`] would store now. `None` without the memory to count them. The caller holds the
/// RM API node's lock.
#[cfg(not(test))]
pub(crate) fn used_bytes(g: &Ga10xGpu) -> Option<u64> {
    UsedPages::new(Extent { base: g.mem.client_base, last: g.mem.client_last })?.fill(g.gpu_id)
}

/// Whether the programs, now frozen, use more than [`reserve`] left room for: [`save`] would fail.
#[cfg(not(test))]
pub(crate) fn outgrown(gpu_id: u32) -> bool {
    let _guard = crate::gsp_quarantine::NodeLockGuard::acquire();
    // SAFETY: the lock is held.
    match unsafe { &mut *RESERVED.0.get() }.saved.as_mut() {
        Some((id, saved)) if *id == gpu_id => saved.used.fill(gpu_id).is_none_or(|bytes| bytes > saved.client.bytes),
        _ => false,
    }
}

/// Gives back what [`reserve`] allocated and no sleep used.
#[cfg(not(test))]
pub(crate) fn unreserve(gpu_id: u32) {
    let removed = {
        let _guard = crate::gsp_quarantine::NodeLockGuard::acquire();
        let removed = take_reserved(gpu_id);
        if let Some(g) = crate::ga10x::get(gpu_id) {
            g.sleep_release_gsp();
        }
        removed
    };
    drop(removed);
}

/// The caller holds the RM API node's lock.
fn take_reserved(gpu_id: u32) -> Option<Saved> {
    // SAFETY: the caller's lock.
    unsafe { &mut *RESERVED.0.get() }.take(gpu_id)
}

/// Before the programs of a GPU that HMM may hold pages for go on: [`crate::ga10x::hmm_wakes`]. False when it failed.
fn hmm_wakes(g: &Ga10xGpu) -> bool {
    !crate::uvm_r620::may_have_hmm_pages(g.gpu_id) || crate::ga10x::hmm_wakes(g.gpu_id)
}

/// Keeps `saved` for the teardown that follows a failed sleep. The UVM kernel channel still sleeps, so the GPU cannot
/// copy the pages back that HMM moved to its video memory, and nothing can change them there either: [`saved_page`] has
/// them, also for the CPU until then. The programs' channels are off, or the GPU itself is ([`give_up`]), so no other
/// [`sleep`] of it comes before its teardown, and it has only one. The caller holds the RM API node's lock.
/// Part of stock divergence SD-190, as [`go_on`].
#[inline(never)]
fn leave(gpu_id: u32, mut saved: Saved, reading: bool) {
    saved.used.index(); // the teardown asks for its HMM pages one by one
    // SAFETY: the caller's lock.
    unsafe { &mut *LEFT.0.get() }.put(Left { gpu_id, reading, saved });
}

/// Ends [`leave`]: the teardown of `gpu_id` has moved its HMM pages, and has not stopped its DMA yet. The caller holds
/// the RM API node's lock.
pub(crate) fn forget_left(gpu_id: u32) {
    // SAFETY: the caller's lock.
    if let Some(left) = unsafe { &mut *LEFT.0.get() }.take(gpu_id)
        && left.reading
    {
        left.saved.client.abandon(gpu_id);
    }
}

/// The 4 KiB that lay at `vram` when a sleep of `gpu_id` failed, null without them. Valid as long as the caller holds
/// the RM API node's lock.
pub(crate) fn saved_page(gpu_id: u32, vram: u64) -> *const c_void {
    // SAFETY: the caller's lock. A copy that did not end only reads the memory, as the caller does.
    let left = unsafe { &mut *LEFT.0.get() }.get(gpu_id);
    left.and_then(|saved| {
        let at = saved.used.offset_of(vram)?;
        saved.client.page(at).ok()
    })
    .map_or(core::ptr::null(), |words| words.as_ptr().cast())
}

/// The end of a [`save`] that failed, however far it got, on a GPU that still works. Its programs go on, in case the
/// teardown that follows is refused, and the teardown can copy pages out of its video memory. Only with `reachable`,
/// the result of [`hmm_wakes`]: otherwise the GPU may still use pages that the kernel took back, and a fault on a held
/// page fails, so the programs' channels and the service of their faults are off until the teardown, however far the
/// save got and whatever still runs (stock divergence SD-190).
///
/// The UVM kernel channel wakes in both cases: nothing else has the pages that HMM moved to the video memory, as what
/// the save copied is gone. It copies by physical address, so no stale translation matters to it, and a page goes back
/// only after its own TLB invalidate was confirmed: until then it is held, and the kernel does not migrate it.
pub(crate) fn go_on(g: &mut Ga10xGpu, reachable: bool) {
    crate::uvm_kchan::wake(g.gpu_id);
    if reachable {
        // When a flush of this sleep broke the UVM kernel channel, the programs go on all the same, as after such a
        // failure outside a sleep: there is no saved copy to keep, and programs without pageable memory lose nothing
        // (SD-190).
        let _ = crate::uvm_r620::wake(g);
        if g.user_channels_off {
            let _ = g.pause_user_channels(false);
        }
        return;
    }
    ga10x_gsp::error(g.pci, b"sleep: no TLB invalidate after it, the programs' channels are off\0", 0, 0, 0, 0);
    if !g.user_channels_off {
        g.stop_user_channels(); // the save did not get that far, or its pause was undone
    }
    crate::uvm_r620::sleep(g);
}

/// Pauses the programs, saves the used video memory and lets GSP-RM save itself. After an error the GPU has to be torn
/// down, which ends the programs. Their HMM pages come back: the GPU copies them after [`go_on`], which the caller does
/// unless they are [`leave`]t.
#[inline(never)]
fn save(g: &mut Ga10xGpu) -> Result<Saved, i32> {
    let floor = g.mem.int_floor;
    let area_bytes = area_bytes(g).ok_or(EINVAL)?;
    if !g.sleep_ready {
        return Err(ga10x_gsp::EBUSY); // it did not get quiet before the freeze, or a program came later
    }
    let reserved = take_reserved(g.gpu_id).filter(|s| s.area.bytes == area_bytes);
    let Saved { client, mut used, area, mut request, .. } = reserved.ok_or(ENOMEM)?;
    // this allocates nothing: the programs are frozen, and a failure here would end them
    let bytes = used.fill(g.gpu_id).ok_or(ENOMEM)?;
    ga10x_gsp::note(
        g.pci,
        b"sleep: used memory of the programs (bytes, runs, bytes reserved, bytes of the kernel side)\0",
        bytes,
        used.runs().count() as u64,
        client.bytes,
        area_bytes,
    );
    if bytes > client.bytes {
        return Err(ENOMEM); // the programs took more after the reservation than it allows for
    }
    g.pause_user_channels(true)?;
    crate::uvm_r620::sleep(g);
    g.sleep_register_now(&mut request)?;
    let pte_clears = pte_clears(g.gpu_id);
    if pte_clears & 1 != 0 {
        // a PTE is being cleared right now: the copy could miss it, and the count would not change again
        return Err(ga10x_gsp::EBUSY);
    }
    crate::uvm_kchan::sleep(g.gpu_id);
    let saved = copy_runs(g, used.runs(), &client, true).and_then(|()| copy(g, floor, &area, true));
    if let Err(e) = saved {
        client.abandon(g.gpu_id);
        area.abandon(g.gpu_id);
        return Err(e);
    }
    let mut saved = Saved { client, used, area, request, pte_clears };
    let stopped = crate::ga10x_events::sleep(g, true)
        .and_then(|()| g.sleep_kernel_channels(true))
        .and_then(|()| {
            // their state went to memory only now
            for page in g.sleep_channel_pages() {
                if page >= floor && page < floor + area_bytes {
                    g.mem.window_read_page(page, saved.area.page(page - floor)?)?;
                }
            }
            Ok(())
        });
    if let Err(e) = stopped {
        let channels = g.sleep_kernel_channels(false);
        let events = crate::ga10x_events::sleep(g, false);
        // Without them the GPU is no use to the programs, whose channels stay off: `nv_rs_ga10x_sleep_end` tells that it
        // needs a restart.
        if channels.and(events).is_err() {
            leave(g.gpu_id, saved, false);
        }
        return Err(e);
    }
    if let Err(e) = g.sleep_gsp(true) {
        // GSP-RM may have stopped halfway: nothing tells whether its channels would run again, so none is started
        leave(g.gpu_id, saved, false);
        return Err(e);
    }
    Ok(saved)
}

/// Puts the pages in use of the kernel side's area back. The BAR0 window takes 0.4 ms for a page, so only the top of the
/// area goes through it, where `bar1_identity` put the page tables of BAR1. The rest goes through BAR1 when a first page
/// written there arrives.
#[inline(never)]
fn restore_kernel_side(g: &mut Ga10xGpu, area: &mut SleepBuffer) -> Result<u64, i32> {
    const TOP: u64 = 4 << 20;
    let floor = g.mem.int_floor;
    let split = g.mem.int_top.saturating_sub(TOP).max(floor);
    let mut pages = 0;
    let mut from = split;
    while let Some(page) = g.mem.used_page_from(from) {
        g.mem.window_write_page(page, area.page(page - floor)?)?;
        pages += 1;
        from = page + 0x1000;
    }
    g.mem.fb_flush()?;
    g.mem.tlb_invalidate(0)?;
    let mut bar1 = None;
    from = floor;
    while let Some(page) = g.mem.used_page_from(from).filter(|&page| page < split) {
        let words = area.page(page - floor)?;
        if bar1 != Some(false) {
            g.mem.wr32_words(page, words);
        }
        if bar1.is_none() {
            g.mem.fb_flush()?;
            let mut arrived = g.mem.pt_window().is_some();
            for (i, &word) in words.iter().enumerate() {
                arrived &= g.mem.try_rd32(page + 4 * i as u64)? == word;
            }
            bar1 = Some(arrived);
        }
        if bar1 == Some(false) {
            g.mem.window_write_page(page, words)?;
        }
        pages += 1;
        from = page + 0x1000;
    }
    g.mem.fb_flush()?;
    ga10x_gsp::note(g.pci, b"sleep: kernel side through BAR1 (1 yes, 0 no)\0", u64::from(bar1 == Some(true)), 0, 0, 0);
    Ok(pages)
}

/// Boots GSP-RM from where it saved itself, puts the used video memory back and lets the programs go on. The kernel
/// side's area returns through the BAR0 window first: the page tables of BAR1 and the copy engine's channel are in it.
/// `slot` holds what was saved, and after an error still does unless [`go_on_restored`] took it. `reading` is set when
/// a copy may still read it then.
#[inline(never)]
fn restore(g: &mut Ga10xGpu, slot: &mut Option<Saved>, reading: &mut bool) -> Result<(), i32> {
    let saved = slot.as_mut().ok_or(EINVAL)?;
    let t0 = ga10x_gsp::now_ns();
    g.sleep_gsp(false)?;
    let t1 = ga10x_gsp::now_ns();
    let pages = restore_kernel_side(g, &mut saved.area)?;
    let t2 = ga10x_gsp::now_ns();
    crate::ga10x_events::sleep(g, false)?;
    g.sleep_kernel_channels(false)?;
    if let Err(e) = copy_runs(g, saved.used.runs(), &saved.client, false) {
        *reading = true;
        return Err(e);
    }
    let t3 = ga10x_gsp::now_ns();
    ga10x_gsp::note(
        g.pci,
        b"sleep: restored (kernel-side pages, us of GSP-RM's boot, us for them, us for the programs' memory)\0",
        pages,
        (t1 - t0) / 1000,
        (t2 - t1) / 1000,
        (t3 - t2) / 1000,
    );
    go_on_restored(g, slot)
}

/// The end of [`restore`]: the GPU has its memory back. Until every check has passed the programs do not run, so after
/// an error `slot` still holds the same data for the teardown. The last check needs the UVM kernel channel and the
/// fault service awake. When a flush of this sleep broke that channel, the GPU can no longer copy the pages back that
/// HMM moved to its video memory, and its programs' faults would wait forever, so the restore fails while the saved
/// copy is there. A channel that broke before the sleep ends no program now.
///
/// Then the saved copy is let go, as it would become stale. When the programs' channels do not start again some may
/// have run, and only the GPU has the data: the UVM kernel channel stays awake to copy it back in the teardown, while
/// the channels are stopped for good and the fault service pauses.
#[inline(never)]
fn go_on_restored(g: &mut Ga10xGpu, slot: &mut Option<Saved>) -> Result<(), i32> {
    if slot.as_ref().ok_or(EINVAL)?.pte_clears != pte_clears(g.gpu_id) {
        return Err(crate::pci::ESTALE); // a restored table may map a page that the kernel has taken back
    }
    crate::ga10x::zero_heap_after_sleep(g);
    if !hmm_wakes(g) {
        return Err(EIO);
    }
    crate::uvm_kchan::wake(g.gpu_id);
    if !crate::uvm_r620::wake(g) {
        crate::uvm_r620::sleep(g);
        return Err(EIO);
    }
    let _returned = slot.take(); // freed at the end
    let on = g.pause_user_channels(false);
    if on.is_err() {
        g.stop_user_channels();
        crate::uvm_r620::sleep(g);
    }
    on
}

fn pte_clears(gpu_id: u32) -> u64 {
    crate::ga10x::vid_pte_clears(gpu_id).load(core::sync::atomic::Ordering::SeqCst)
}

/// Whether [`sleep`] is not possible now: one GPU sleeps at a time, and one whose channels are still off after a sleep
/// that failed waits for its teardown. The caller holds the RM API node's lock.
pub(crate) fn refused(g: &Ga10xGpu) -> bool {
    // SAFETY: the caller's lock.
    g.user_channels_off || unsafe { &*ASLEEP.0.get() }.is_some()
}

/// Before a system sleep: [`save`], kept for [`wake`], of a GPU that is not [`refused`]. Returns 0 or a negative errno.
/// The caller holds the RM API node's lock.
pub(crate) fn sleep(g: &mut Ga10xGpu, hibernate: bool) -> i32 {
    let t0 = ga10x_gsp::now_ns();
    g.sleep_kind(hibernate);
    match save(g) {
        Ok(saved) => {
            // SAFETY: the caller's lock.
            unsafe { *ASLEEP.0.get() = Some((g.gpu_id, saved)) };
            ga10x_gsp::note(g.pci, b"sleep: saved (us)\0", (ga10x_gsp::now_ns() - t0) / 1000, 0, 0, 0);
            0
        }
        Err(e) => {
            ga10x_gsp::error(g.pci, b"sleep: video memory not saved (errno)\0", e as u64, 0, 0, 0);
            // SAFETY: the caller's lock.
            if unsafe { &mut *LEFT.0.get() }.get(g.gpu_id).is_none() {
                let reachable = hmm_wakes(g);
                go_on(g, reachable);
            }
            e
        }
    }
}

/// Whether another GPU sleeps, whose state takes the only place for one. The caller holds the RM API node's lock.
pub(crate) fn another_sleeps(gpu_id: u32) -> bool {
    // SAFETY: the caller's lock.
    unsafe { &*ASLEEP.0.get() }.as_ref().is_some_and(|(id, _)| *id != gpu_id)
}

/// Takes what [`sleep`] saved of `gpu_id`. The caller holds the RM API node's lock.
fn take_asleep(gpu_id: u32) -> Option<Saved> {
    // SAFETY: the caller's lock.
    unsafe { &mut *ASLEEP.0.get() }.take_if(|(id, _)| *id == gpu_id).map(|(_, saved)| saved)
}

/// The GPU will not get `saved` back. Its memory is freed, unless HMM may have pages in the video memory of `gpu_id`:
/// nothing else has their data, so it is [`leave`]t for the teardown. The caller holds the RM API node's lock.
#[inline(never)]
fn give_up(gpu_id: u32, saved: Saved) {
    if crate::uvm_r620::may_have_hmm_pages(gpu_id) {
        leave(gpu_id, saved, false);
    }
}

/// [`give_up`]s the state of `gpu_id`, which does not power on, and whose programs run on without it. A later [`wake`]
/// fails, so the GPU is restarted. The caller holds the RM API node's lock.
pub(crate) fn discard(gpu_id: u32) {
    if let Some(saved) = take_asleep(gpu_id) {
        give_up(gpu_id, saved);
    }
}

/// After it: [`restore`], or without `powered` only [`give_up`]. Returns 0 or a negative errno; after an error the GPU
/// has to be torn down.
pub(crate) fn wake(g: &mut Ga10xGpu, powered: bool) -> i32 {
    g.sleep_powered_on();
    let Some(saved) = take_asleep(g.gpu_id) else {
        return EINVAL;
    };
    if !powered {
        give_up(g.gpu_id, saved);
        return EIO;
    }
    let (mut saved, mut reading) = (Some(saved), false);
    match restore(g, &mut saved, &mut reading) {
        Ok(()) => 0,
        Err(e) => {
            if let Some(saved) = saved {
                leave(g.gpu_id, saved, reading);
            }
            ga10x_gsp::error(g.pci, b"sleep: not restored, the programs are lost (errno)\0", e as u64, 0, 0, 0);
            e
        }
    }
}

/// Writes a pattern to `bytes` of video memory at `vram` and reads it back into another buffer. The range must be free;
/// its contents are lost. False when a copy did not end or the words that came back are wrong: the channel may not be
/// used further.
#[inline(never)]
pub(crate) fn selftest(g: &mut Ga10xGpu, vram: u64, bytes: u64) -> bool {
    const SEED: u64 = 0x5afe_51ee_b000;
    let (out, back) = match (SleepBuffer::new(g.pci, bytes), SleepBuffer::new(g.pci, bytes)) {
        (Ok(out), Ok(back)) => (out, back),
        _ => {
            ga10x_gsp::error(g.pci, b"sleep copy self-test: no system memory, skipped\0", bytes, 0, 0, 0);
            return true;
        }
    };
    // SAFETY: live buffers that no copy uses.
    let before = unsafe {
        nv_rs_sleep_buffer_fill(out.handle, SEED);
        nv_rs_sleep_buffer_fill(back.handle, !SEED);
        nv_rs_sleep_buffer_mismatches(back.handle, SEED)
    };
    let t0 = ga10x_gsp::now_ns();
    let restored = copy(g, vram, &out, false);
    let t1 = ga10x_gsp::now_ns();
    let saved = restored.and_then(|()| copy(g, vram, &back, true));
    let t2 = ga10x_gsp::now_ns();
    if let Err(e) = saved {
        ga10x_gsp::error(g.pci, b"sleep copy self-test: FAILED, copy did not end (errno, vram, bytes)\0", e as u64, vram, bytes, 0);
        out.abandon(g.gpu_id);
        back.abandon(g.gpu_id);
        return false;
    }
    // SAFETY: the copies have ended.
    let wrong = unsafe { nv_rs_sleep_buffer_mismatches(back.handle, SEED) };
    ga10x_gsp::note(
        g.pci,
        b"sleep copy self-test: PASSED if 0 (wrong words after, words wrong before, us to VRAM, us from VRAM)\0",
        wrong,
        before,
        (t1 - t0) / 1000,
        (t2 - t1) / 1000,
    );
    wrong == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_page_offset_and_sleep_buffer_page_enforce_alignment_and_bounds() {
        // Valid first and last 4 KiB pages of an 8 KiB buffer.
        assert!(valid_page_offset(0, 0x2000));
        assert!(valid_page_offset(0x1000, 0x2000));
        // Past end, misaligned, truncated tail (< 4 KiB), and u64 overflow are rejected.
        assert!(!valid_page_offset(0x2000, 0x2000));
        assert!(!valid_page_offset(4, 0x2000));
        assert!(!valid_page_offset(0x0fff, 0x2000));
        assert!(!valid_page_offset(0x1000, 0x1800));
        assert!(!valid_page_offset(0, 0x0fff));
        assert!(!valid_page_offset(u64::MAX - 0xfff, u64::MAX));
        assert!(!valid_page_offset(u64::MAX, u64::MAX));

        // `SleepBuffer::page` rejects every invalid offset with `EINVAL` before calling
        // `nv_rs_sleep_buffer_at` (which aborts on unexpected calls in the unit harness).
        let mut buf = SleepBuffer {
            handle: core::ptr::null_mut(),
            bytes: 0x2000,
        };
        assert_eq!(buf.page(4), Err(EINVAL));
        assert_eq!(buf.page(0x1004), Err(EINVAL));
        assert_eq!(buf.page(0x2000), Err(EINVAL));
        assert_eq!(buf.page(u64::MAX - 0xfff), Err(EINVAL));
        buf.bytes = 0x1800;
        assert_eq!(buf.page(0x1000), Err(EINVAL));
    }

    #[test]
    fn a_page_lies_after_the_used_pages_before_it() {
        let heap = Extent { base: 0x10_0000, last: 0x5f_ffff };
        let (mut pages, mut seen) = (AutoKernelVec::new(), AutoKernelVec::new());
        let words = page_set::words(heap.last - heap.base + 1) as usize;
        // SAFETY: zeroed integers are valid and need no drop.
        assert!(unsafe { pages.0.reallocate_zeroed_with(words, |_, _| Some(words)) });
        // SAFETY: as above.
        assert!(unsafe { seen.0.reallocate_zeroed_with(8, |_, _| Some(8)) });
        for (base, last) in [(0x10_0000, 0x10_2fff), (0x20_0000, 0x20_0fff), (0x40_0000, 0x5f_ffff)] {
            let page = |vram| (vram - heap.base) / PAGE;
            assert!(page_set::insert(pages.0.as_mut_slice(), page(base), page(last)));
        }
        let mut used = UsedPages { heap, pages, seen };
        used.index();
        let at = |vram| used.offset_of(vram);
        assert_eq!(at(0x10_0000), Some(0));
        assert_eq!(at(0x10_2000), Some(0x2000));
        assert_eq!(at(0x20_0000), Some(0x3000));
        assert_eq!(at(0x40_0000), Some(0x4000));
        assert_eq!(at(0x5f_f000), Some(0x20_3000));
        // where the runs lie one after the other, as the save wrote them
        let mut before = 0;
        for run in used.runs() {
            assert_eq!(at(run.base), Some(before));
            before += run.last - run.base + 1;
        }
        // free memory was not saved
        assert_eq!([at(0xf_f000), at(0x10_3000), at(0x20_1000), at(0x60_0000)], [None; 4]);
        // nothing is left of a sleep that did not fail
        assert!(saved_page(7, 0x10_0000).is_null());
        forget_left(7);
    }

    #[test]
    fn each_gpu_keeps_what_its_own_failed_sleep_left() {
        let mut left = LeftSlots::new();
        let of = |gpu_id, saved| Left { gpu_id, reading: gpu_id == 3, saved };
        for gpu_id in 1..=crate::ga10x::MAX_GPUS as u32 {
            left.put(of(gpu_id, gpu_id * 10));
        }
        assert_eq!((left.get(1).copied(), left.get(8).copied(), left.get(9)), (Some(10), Some(80), None));
        assert!(left.take(3).is_some_and(|l| l.saved == 30 && l.reading) && left.take(3).is_none());
        // the place that the teardown of one GPU frees serves another sleep
        left.put(of(3, 31));
        assert!(left.take(3).is_some_and(|l| l.saved == 31) && left.take(1).is_some_and(|l| !l.reading));
        assert_eq!(left.get(2).copied(), Some(20));
    }

    fn saved_nothing(pte_clears: u64) -> Saved {
        let buffer = || SleepBuffer { handle: core::ptr::null_mut(), bytes: 0 };
        let heap = Extent { base: 0, last: PAGE - 1 };
        let used = UsedPages { heap, pages: AutoKernelVec::new(), seen: AutoKernelVec::new() };
        Saved { client: buffer(), used, area: buffer(), request: ga10x_gsp::HeapRequest::for_test(), pte_clears }
    }

    unsafe extern "C" {
        /// What the next `nv_rs_uvm_hmm_gpu_awake` calls return.
        fn nv_rs_test_hmm_gpu_awake(confirmed: bool);
        fn nv_rs_rmapi_pause_user_mappings(gpu_id: u32, pause: bool);
        fn nv_rs_test_user_mappings_paused() -> u32;
        fn fixture_gsp_regs(on: bool);
    }

    /// Runs `body` with a GPU that serves pageable faults; `body` looks it up for each step.
    fn with_hmm_gpu(gpu_id: u32, body: impl FnOnce()) {
        use crate::uvm_r620::tests::{serve_pageable_faults, with_published_buffer};
        crate::ga10x_objects::tests::with_ram_backed_test_pool(gpu_id, 0x8a0_0000, 64, false, || {
            with_published_buffer(gpu_id, || {
                serve_pageable_faults(gpu_id);
                body();
            });
        });
    }

    /// A GPU that is refused because another one sleeps stays as it was, also when it would not confirm a TLB
    /// invalidate.
    #[test]
    fn a_refused_sleep_leaves_the_programs_alone() {
        const GPU: u32 = 0x0007_0096;
        with_hmm_gpu(GPU, || {
            // SAFETY: the unit tests run one after the other, in place of the lock.
            unsafe { *ASLEEP.0.get() = Some((GPU + 1, saved_nothing(0))) };
            // SAFETY: the fixture only notes the answer.
            unsafe { nv_rs_test_hmm_gpu_awake(false) };
            assert_eq!(crate::ga10x::sleep_save(GPU, false), EINVAL);
            // SAFETY: as above.
            unsafe { nv_rs_test_hmm_gpu_awake(true) };
            discard(GPU + 1);
            assert!(!crate::ga10x::get(GPU).unwrap().user_channels_off);
            assert!(!crate::uvm_r620::tests::sleeps(GPU));
        });
    }

    /// After a save that failed only the GPU has its HMM pages: the channel that copies them back for the teardown
    /// runs, also when the programs and the service of their faults must not.
    #[test]
    fn a_failed_save_leaves_the_kernel_channel_on_for_the_teardown() {
        use crate::{uvm_kchan, uvm_r620};
        const GPU: u32 = 0x0007_0099;
        for reachable in [true, false] {
            with_hmm_gpu(GPU, || {
                uvm_kchan::tests::with_ready_port(GPU, || {
                    let g = || crate::ga10x::get(GPU).unwrap();
                    uvm_kchan::sleep(GPU);
                    assert!(!uvm_kchan::ready_gpu(GPU));
                    go_on(g(), reachable);
                    assert!(uvm_kchan::ready_gpu(GPU));
                    assert_eq!(uvm_r620::tests::sleeps(GPU), !reachable);
                    assert_eq!(core::mem::take(&mut g().user_channels_off), !reachable);
                    // SAFETY: the fixture only notes which GPU's mappings are paused.
                    unsafe { nv_rs_rmapi_pause_user_mappings(GPU, false) };
                });
            });
        }
    }

    /// The saved copy stays, and the fault service sleeps, until only the programs' channels can still fail.
    #[test]
    fn a_restore_that_fails_keeps_the_saved_copy_until_the_programs_may_have_run() {
        use crate::uvm_r620::{self, tests::sleeps};
        const GPU: u32 = 0x0007_0098;
        with_hmm_gpu(GPU, || {
            let g = || crate::ga10x::get(GPU).unwrap();
            uvm_r620::sleep(g());
            let cleared = pte_clears(GPU);
            let mut slot = Some(saved_nothing(cleared + 1));
            assert_eq!(go_on_restored(g(), &mut slot), Err(crate::pci::ESTALE));
            assert!(slot.is_some() && sleeps(GPU), "a page was taken back meanwhile");
            slot = Some(saved_nothing(cleared));
            // SAFETY: the fixture only notes the answer.
            unsafe { nv_rs_test_hmm_gpu_awake(false) };
            assert_eq!(go_on_restored(g(), &mut slot), Err(EIO));
            assert!(slot.is_some() && sleeps(GPU), "no TLB invalidate");
            uvm_r620::kchan_broken(GPU);
            assert!(!uvm_r620::gpu_hmm(GPU) && uvm_r620::service_lost(GPU));
            assert_eq!(go_on_restored(g(), &mut slot), Err(EIO), "pages held since before the service was lost");
            // SAFETY: as above.
            unsafe { nv_rs_test_hmm_gpu_awake(true) };
            assert!(slot.is_some() && sleeps(GPU));
            // SAFETY: the test GPU has no PCI device; its registers are the fixture's until they are switched off.
            unsafe { fixture_gsp_regs(true) };
            assert_eq!(go_on_restored(g(), &mut slot), Err(EIO));
            assert!(slot.is_some() && sleeps(GPU), "the service was lost during the sleep");
            // it sleeps again, so now the service was lost before the sleep
            let on = go_on_restored(g(), &mut slot);
            // SAFETY: as above.
            unsafe { fixture_gsp_regs(false) };
            assert!(on.is_err() && slot.is_none(), "GSP-RM does not answer here");
            assert!(sleeps(GPU) && g().user_channels_off, "the programs are stopped");
            // SAFETY: the fixture only notes which GPU's mappings are paused.
            unsafe {
                assert_eq!(nv_rs_test_user_mappings_paused(), GPU);
                nv_rs_rmapi_pause_user_mappings(GPU, false);
            }
        });
    }

    /// A GPU that does not power on, or is removed while it sleeps, never gets its memory back: what was saved of it
    /// stays for the teardown when HMM may have pages there, and is freed otherwise.
    #[test]
    fn a_saved_state_given_up_stays_for_the_teardown_of_a_gpu_with_hmm() {
        use crate::uvm_r620;
        const GPU: u32 = 0x0007_0095;
        crate::ga10x_objects::tests::with_ram_backed_test_pool(GPU, 0x8a0_0000, 64, false, || {
            // SAFETY: the unit tests run one after the other, in place of the lock.
            let fall_asleep = || unsafe { *ASLEEP.0.get() = Some((GPU, saved_nothing(0))) };
            // SAFETY: as above.
            let kept = || unsafe { &mut *LEFT.0.get() }.take(GPU).is_some_and(|left| !left.reading);
            fall_asleep();
            discard(GPU + 1);
            assert!(another_sleeps(GPU + 1) && !kept(), "another GPU's state");
            discard(GPU);
            assert!(!another_sleeps(GPU + 1) && !kept(), "no HMM: freed");
            uvm_r620::tests::with_published_buffer(GPU, || {
                uvm_r620::tests::serve_pageable_faults(GPU);
                fall_asleep();
                discard(GPU);
                assert!(!another_sleeps(GPU + 1) && kept(), "HMM");
                uvm_r620::kchan_broken(GPU);
                fall_asleep();
                discard(GPU);
                assert!(kept(), "HMM moved pages there before the service was lost");
                discard(GPU);
                assert!(!kept(), "nothing was saved");
            });
        });
    }

    #[test]
    fn reserve_slot_handles_failure_replacement_and_overlapping_attempts() {
        let mut slot = ReserveSlot::<(u64, u64)>::new();

        // Initial reservation succeeds and stores the entry.
        let BeginReserve::Claimed { token: t1, replaced } = slot.begin(1, |_| false) else {
            panic!("expected Claimed");
        };
        assert_eq!(replaced, None);

        // Concurrent same-GPU and cross-GPU attempts while `t1` is in flight are refused.
        assert_eq!(slot.begin(1, |_| false), BeginReserve::Busy);
        assert_eq!(slot.begin(2, |_| false), BeginReserve::Busy);

        assert_eq!(
            slot.finish(1, t1, Some((0x2000, 0x1000)), true),
            FinishReserve::Stored { replaced: None }
        );

        // Repeating `reserve` with matching sizes leaves the live reservation untouched.
        assert_eq!(
            slot.begin(1, |&(c, a)| c == 0x2000 && a == 0x1000),
            BeginReserve::AlreadyReserved
        );
        // Another GPU cannot claim while GPU 1 holds a reservation.
        assert_eq!(slot.begin(2, |_| false), BeginReserve::Busy);

        // Size change replaces the old entry; if allocation then fails, only the failed
        // attempt's GSP save area is released.
        let BeginReserve::Claimed { token: t2, replaced } =
            slot.begin(1, |&(c, a)| c == 0x4000 && a == 0x1000)
        else {
            panic!("expected Claimed for resized reservation");
        };
        assert_eq!(replaced, Some((0x2000, 0x1000)));
        assert_eq!(
            slot.finish(1, t2, None, true),
            FinishReserve::ReleaseGsp { discarded: None }
        );

        // If `take` (from `unreserve` / `sleep`) runs during the unlocked window, the old
        // attempt is superseded and cannot clobber a newer reservation or release its GSP state.
        let BeginReserve::Claimed { token: t3, replaced } = slot.begin(1, |_| false) else {
            panic!("expected Claimed");
        };
        assert_eq!(replaced, None);
        assert_eq!(slot.take(1), None);

        let BeginReserve::Claimed { token: t4, replaced } = slot.begin(1, |_| false) else {
            panic!("expected Claimed after take");
        };
        assert_eq!(replaced, None);
        assert_eq!(
            slot.finish(1, t4, Some((0x8000, 0x1000)), true),
            FinishReserve::Stored { replaced: None }
        );
        assert_eq!(
            slot.finish(1, t3, Some((0x2000, 0x1000)), true),
            FinishReserve::Superseded {
                discarded: Some((0x2000, 0x1000)),
            }
        );
        assert_eq!(
            slot.finish(1, t3, None, true),
            FinishReserve::Superseded { discarded: None }
        );
        // Newer reservation survived intact.
        assert_eq!(slot.take(1), Some((0x8000, 0x1000)));

        // GPU removed while unlocked: discards buffers and does not store.
        let BeginReserve::Claimed { token: t5, replaced } = slot.begin(1, |_| false) else {
            panic!("expected Claimed");
        };
        assert_eq!(replaced, None);
        assert_eq!(
            slot.finish(1, t5, Some((0x1000, 0x1000)), false),
            FinishReserve::ReleaseGsp {
                discarded: Some((0x1000, 0x1000)),
            }
        );
        assert_eq!(slot.take(1), None);
    }
}
