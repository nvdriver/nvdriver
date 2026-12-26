//! Copies between video memory and the system memory that keeps it during a sleep, on the scrubber's channel.
use super::*;
use core::ffi::c_void;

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

/// Copies the whole of `buffer` from (`save`) or to the video memory at `vram`, and waits for the end. On an error
/// copies may still be under way.
#[inline(never)]
pub(crate) fn copy(g: &mut Ga10xGpu, vram: u64, buffer: &SleepBuffer, save: bool) -> Result<(), i32> {
    if !is_active(g) {
        return Err(EINVAL);
    }
    // SAFETY: a live buffer; no copy uses it yet.
    unsafe { nv_rs_sleep_buffer_sync(buffer.handle, false) };
    let (mut done, mut index) = (0u64, 0usize);
    while done < buffer.bytes {
        let mut dma = 0u64;
        // SAFETY: as above
        let chunk = unsafe { nv_rs_sleep_buffer_chunk(buffer.handle, index, &mut dma) };
        let chunk = chunk.min(buffer.bytes - done);
        if chunk == 0 {
            return Err(EINVAL);
        }
        drain_for(g, 1, COPIES_IN_FLIGHT)?;
        let seq = g.scrub.last_submit.wrapping_add(1).max(1);
        // SAFETY: `&mut Ga10xGpu` under the RM API lock serializes `SCRUB_PB_WORDS`.
        let words = unsafe { slot_scratch() };
        let push = ce::encode_vram_sysmem_copy_push(vram + done, dma, save, chunk, SCRUB_SEM_VA, seq, words);
        let (dwords, covered) = push.ok_or(EINVAL)?;
        if covered != chunk {
            return Err(EINVAL);
        }
        submit_push(g, dwords, seq)?;
        done += chunk;
        index += 1;
    }
    wait_seq(g, g.scrub.last_submit, SCRUB_TIMEOUT_US)?;
    // SAFETY: the copies have ended.
    unsafe { nv_rs_sleep_buffer_sync(buffer.handle, true) };
    Ok(())
}

/// All video memory of a GPU whose GSP-RM has saved itself and stopped.
struct Saved {
    client: SleepBuffer,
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

/// The bytes of the programs' memory and of the kernel side's area; `None` when they cannot be saved.
fn save_sizes(g: &Ga10xGpu) -> Option<(u64, u64)> {
    let (base, last) = (g.mem.client_base, g.mem.client_last);
    let area = g.mem.int_top.saturating_sub(g.mem.int_floor);
    (last >= base && is_active(g) && !g.mem.zero_fb && area != 0 && !g.mem.any_lent())
        .then(|| ((last - base + 1) & !0xfff, area))
}

/// Allocates the memory for a [`sleep`] ahead of it, while the kernel can still make room, and before a hibernation
/// counts the pages of its image. Without it the GPU is not saved.
#[cfg(not(test))]
pub(crate) fn reserve(gpu_id: u32) {
    let (claimed, replaced) = {
        let _guard = crate::gsp_bringup::NodeLockGuard::acquire();
        // SAFETY: the lock is held.
        let slot = unsafe { &mut *RESERVED.0.get() };
        let Some(g) = crate::ga10x::get(gpu_id) else {
            return;
        };
        let Some((client, area)) = save_sizes(g) else {
            return;
        };
        let BeginReserve::Claimed { token, replaced } = slot.begin(gpu_id, |existing| {
            existing.client.bytes == client && existing.area.bytes == area
        }) else {
            return;
        };
        let claimed = match g.sleep_reserve_gsp() {
            Ok(request) => Some((g.pci, (client, area), request, token)),
            Err(_) => {
                if let FinishReserve::ReleaseGsp { .. } = slot.finish(gpu_id, token, None, false) {
                    g.sleep_release_gsp();
                }
                None
            }
        };
        (claimed, replaced)
    };
    drop(replaced);
    let Some((pci, (client, area), request, token)) = claimed else {
        return;
    };
    // not under the lock, which the programs still need: the caller keeps the GPU bound
    let candidate = match (SleepBuffer::new(pci, client), SleepBuffer::new(pci, area)) {
        (Ok(client), Ok(area)) => Some(Saved {
            client,
            area,
            request,
            pte_clears: 0,
        }),
        _ => None,
    };
    let discarded = {
        let _guard = crate::gsp_bringup::NodeLockGuard::acquire();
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

/// Gives back what [`reserve`] allocated and no sleep used.
#[cfg(not(test))]
pub(crate) fn unreserve(gpu_id: u32) {
    let removed = {
        let _guard = crate::gsp_bringup::NodeLockGuard::acquire();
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

/// Pauses the programs, saves all video memory and lets GSP-RM save itself. After an error the GPU has to be torn down,
/// which ends the programs.
#[inline(never)]
fn save(g: &mut Ga10xGpu) -> Result<Saved, i32> {
    let (base, floor) = (g.mem.client_base, g.mem.int_floor);
    let (bytes, area_bytes) = save_sizes(g).ok_or(EINVAL)?;
    if !g.sleep_ready {
        return Err(ga10x_gsp::EBUSY); // it did not get quiet before the freeze, or a program came later
    }
    let reserved = take_reserved(g.gpu_id).filter(|s| s.client.bytes == bytes && s.area.bytes == area_bytes);
    let Saved { client, mut area, mut request, .. } = reserved.ok_or(ENOMEM)?;
    g.pause_user_channels(true)?;
    if let Err(e) = g.sleep_register_now(&mut request) {
        let _ = g.pause_user_channels(false);
        return Err(e);
    }
    let pte_clears = pte_clears(g.gpu_id);
    if pte_clears & 1 != 0 {
        // a PTE is being cleared right now: the copy could miss it, and the count would not change again
        let _ = g.pause_user_channels(false);
        return Err(ga10x_gsp::EBUSY);
    }
    let saved = copy(g, base, &client, true).and_then(|()| copy(g, floor, &area, true));
    if let Err(e) = saved {
        client.abandon(g.gpu_id);
        area.abandon(g.gpu_id);
        let _ = g.pause_user_channels(false);
        return Err(e);
    }
    let stopped = crate::ga10x_events::sleep(g, true)
        .and_then(|()| g.sleep_kernel_channels(true))
        .and_then(|()| {
            // their state went to memory only now
            for page in g.sleep_channel_pages() {
                if page >= floor && page < floor + area_bytes {
                    g.mem.window_read_page(page, area.page(page - floor)?)?;
                }
            }
            Ok(())
        });
    if let Err(e) = stopped {
        let _ = g.sleep_kernel_channels(false);
        let _ = crate::ga10x_events::sleep(g, false);
        let _ = g.pause_user_channels(false);
        return Err(e);
    }
    g.sleep_gsp(true)?;
    Ok(Saved { client, area, request, pte_clears })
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

/// Boots GSP-RM from where it saved itself, puts all video memory back and lets the programs go on. The kernel side's
/// area returns through the BAR0 window first: the page tables of BAR1 and the copy engine's channel are in it.
#[inline(never)]
fn restore(g: &mut Ga10xGpu, mut saved: Saved) -> Result<(), i32> {
    let t0 = ga10x_gsp::now_ns();
    g.sleep_gsp(false)?;
    let t1 = ga10x_gsp::now_ns();
    let pages = restore_kernel_side(g, &mut saved.area)?;
    let t2 = ga10x_gsp::now_ns();
    crate::ga10x_events::sleep(g, false)?;
    g.sleep_kernel_channels(false)?;
    let base = g.mem.client_base;
    if let Err(e) = copy(g, base, &saved.client, false) {
        saved.client.abandon(g.gpu_id);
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
    if saved.pte_clears != pte_clears(g.gpu_id) {
        return Err(crate::pci::ESTALE); // a restored table may map a page that the kernel has taken back
    }
    g.pause_user_channels(false)
}

fn pte_clears(gpu_id: u32) -> u64 {
    crate::ga10x::vid_pte_clears(gpu_id).load(core::sync::atomic::Ordering::SeqCst)
}

/// Before a system sleep: [`save`], kept for [`wake`]. Returns 0 or a negative errno. The caller holds the RM API node's
/// lock.
pub(crate) fn sleep(g: &mut Ga10xGpu, hibernate: bool) -> i32 {
    // SAFETY: the caller's lock.
    let slot = unsafe { &mut *ASLEEP.0.get() };
    if slot.is_some() {
        return EINVAL; // one GPU at a time
    }
    let t0 = ga10x_gsp::now_ns();
    g.sleep_kind(hibernate);
    match save(g) {
        Ok(saved) => {
            *slot = Some((g.gpu_id, saved));
            ga10x_gsp::note(g.pci, b"sleep: saved (us)\0", (ga10x_gsp::now_ns() - t0) / 1000, 0, 0, 0);
            0
        }
        Err(e) => {
            ga10x_gsp::error(g.pci, b"sleep: video memory not saved (errno)\0", e as u64, 0, 0, 0);
            e
        }
    }
}

/// Gives the memory back that holds the state of `gpu_id`, whose programs run on without it. A later [`wake`] fails, so
/// the GPU is restarted.
pub(crate) fn discard(gpu_id: u32) {
    // SAFETY: the caller holds the RM API node's lock.
    let slot = unsafe { &mut *ASLEEP.0.get() };
    if slot.as_ref().is_some_and(|(id, _)| *id == gpu_id) {
        *slot = None;
    }
}

/// After it: [`restore`], or without `powered` only gives the saved memory back. Returns 0 or a negative errno; after an
/// error the GPU has to be torn down.
pub(crate) fn wake(g: &mut Ga10xGpu, powered: bool) -> i32 {
    g.sleep_powered_on();
    // SAFETY: the caller holds the RM API node's lock.
    let slot = unsafe { &mut *ASLEEP.0.get() };
    let saved = match slot.take() {
        Some((gpu_id, saved)) if gpu_id == g.gpu_id => saved,
        other => {
            *slot = other;
            return EINVAL;
        }
    };
    if !powered {
        return EIO;
    }
    match restore(g, saved) {
        Ok(()) => 0,
        Err(e) => {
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
