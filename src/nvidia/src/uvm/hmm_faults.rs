//! HMM H3b: the replayable faults on pageable addresses that the R620 fault servicer deferred
//! ([`super::r620_service::Serviced::Deferred`]) and the driver resolves outside the pass, as pure code. The kernel side
//! keeps one [`DeferredPages`] for all GPUs under the UVM lock, answers [`DeferredPages::on_fault`] from
//! `ServiceIo::service_fault`, takes the queued pages after the pass ([`DeferredPages::next_queued`]) and records each
//! one's outcome ([`DeferredPages::resolved`]).
//!
//! Stock has no such table: it services a pageable fault inside the pass, under the mm's `mmap_lock`
//! (`service_fault_batch_dispatch` -> `uvm_hmm_va_block_find_create`, uvm_gpu_replayable_faults.c:1970-1974 [OGKM
//! 615]). nvidia_rs's pass runs under locks that must not be held across `mmap_lock` or `hmm_range_fault`, so a fault
//! there is replayed unserviced, the page resolved after the pass, and the GPU's next fault on it answered from here.
//!
//! A failure is decided under locks the driver drops before the GPU's next fault comes ([`State::Failed`]). Stock
//! cancels a fault only while it holds the `mmap_lock` and the VA space lock it decided under, across the flush and
//! the refetch (`service_fault_batch_for_cancel`, uvm_gpu_replayable_faults.c:2058-2064 [OGKM 580]): so a failed answer
//! is given to a fault only while the driver holds them again and has checked the page once more under them
//! ([`DeferredPages::recheck`], [`DeferredPages::disarm`]); a fault that finds it unconfirmed is deferred.
#![forbid(unsafe_code)]

use super::r620_service::Serviced;

/// Pages deferred at once, over all GPUs and VA spaces. A fault on a further page is deferred without an entry: the
/// GPU faults on it again after the replay, and it is queued once an entry is free.
pub const DEFERRED_PAGES: usize = 64;

/// Entries one GPU VA space may hold at once: a fault source that keeps faulting on pages HMM cannot resolve (they
/// are admitted before the HMM pass checks them) leaves the rest of the table to other VA spaces and GPUs. A VA space
/// at its share makes room from its own mapped entries ([`DeferredPages::on_fault`]).
pub const DEFERRED_PAGES_PER_VA_SPACE: usize = DEFERRED_PAGES / 4;

/// One page of one GPU VA space: the GPU, the VA space's name in the instance table (`va_space_key` of its tree's
/// root) and the page's address (4 KiB aligned).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PageKey {
    pub gpu: u32,
    pub va_space: u64,
    pub page: u64,
}

/// What became of a deferred page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    /// Waiting for the driver.
    Queued,
    /// Taken by the driver ([`DeferredPages::next_queued`]) and not answered yet.
    Resolving,
    /// The page is mapped in the VA space's tree: the GPU's next fault on it is replayed.
    Mapped,
    /// The page could not be resolved (no valid VMA, `hmm_range_fault` failed) for the access it was resolved for:
    /// every fault on it that this failure covers (any access after a failed read, a write or atomic after a failed
    /// write) is handled as one outside any VA range (stock's `NV_ERR_INVALID_ADDRESS` from
    /// `uvm_hmm_va_block_find_create`) until the end of the first service pass without an error in or after which the
    /// precise cancel of one of them completed ([`DeferredPages::cancelled`], [`DeferredPages::pass_ended`]), so every
    /// such fault on the page, of any engine, is cancelled; or until a channel of its VA space is released
    /// ([`DeferredPages::channel_released`]) or its VA space goes, or [`FAILED_IDLE_PASSES`] such passes looked it up
    /// for no fault. No new page takes its slot: its faults' cancels depend on it. A read after a failed write is
    /// deferred and decided on its own once the entry went, and the write's cancel names writes and atomics only
    /// ([`Serviced::WritesDenied`]).
    ///
    /// The answer is given only while the driver holds the locks the failure depends on (the mm's `mmap_lock`, the RM
    /// API node lock and `nv_rs_uvm_lock`) and found the page still failing under them ([`DeferredPages::recheck`]); at
    /// any other time a fault the failure covers is deferred, and the driver confirms the failure again
    /// ([`DeferredPages::next_denied`]). A page whose mapping became valid since is resolved again instead.
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Entry {
    key: PageKey,
    /// Resolved for a write or atomic access; [`State::Failed`]: it failed for one (a read may still be resolved).
    write: bool,
    state: State,
    /// [`State::Failed`]: the precise cancel of a fault on the page completed in the current pass.
    cancelled: bool,
    /// [`State::Failed`]: a fault found the answer in the current pass.
    looked_up: bool,
    /// [`State::Failed`]: service passes of the GPU that ended without an error and in which no fault found the answer,
    /// since one last did (or since it was recorded); at [`FAILED_IDLE_PASSES`] the entry goes
    /// ([`DeferredPages::pass_ended`]).
    idle: u8,
    /// [`State::Failed`]: confirmed under the locks the failure depends on, which the driver still holds: the answer
    /// is given ([`DeferredPages::recheck`]); cleared when it drops them ([`DeferredPages::disarm`]).
    armed: bool,
    /// [`State::Failed`]: a fault the failure covers found it unconfirmed (or it was just recorded): the driver is to
    /// confirm it ([`DeferredPages::next_denied`]).
    wanted: bool,
    /// The page was resolved again once because a confirmation found its mapping allowing the access its failure was
    /// resolved under, unchanged: a further failure under such a mapping is confirmed, so a page `hmm_range_fault` or
    /// its DMA mapping keeps failing on is not resolved again for ever. A new entry starts without it.
    retried: bool,
    /// [`State::Failed`]: the failure was resolved under a mapping that did not allow the access
    /// ([`DeferredPages::failed_by_mapping`]). A confirmation that finds the access allowed sees a mapping the process
    /// changed since, and the page is resolved again under it whatever [`Entry::retried`] says: a retry spent under
    /// one mapping does not cancel a fault the current one allows. Such rounds are bounded by the process's own
    /// mapping changes, each followed by a new resolution; one that fails under a mapping allowing the access is
    /// bounded by `retried`.
    by_mapping: bool,
}

/// Error-free service passes of its GPU after which a failed answer that no fault looked up goes: its faults did not
/// come back (an instance-wide cancel, a refetch that found none of them), so the slot returns to the table. A fault
/// that comes later is deferred and resolved again, one more HMM round. A cancel in progress looks the answer up in
/// the pass that issues it, so it never loses its answer this way.
pub const FAILED_IDLE_PASSES: u8 = 2;

/// The deferred pages. Valid all-`None`.
#[derive(Clone, Copy, Debug)]
pub struct DeferredPages {
    entries: [Option<Entry>; DEFERRED_PAGES],
}

impl Default for DeferredPages {
    fn default() -> Self {
        Self::EMPTY
    }
}

impl DeferredPages {
    pub const EMPTY: Self = Self {
        entries: [None; DEFERRED_PAGES],
    };

    fn find(&self, key: &PageKey) -> Option<usize> {
        self.entries
            .iter()
            .position(|e| e.is_some_and(|e| e.key == *key))
    }

    /// A mapped entry of a page `fits` admits, which a new page may take: no later fault may come for it.
    fn mapped_slot(&self, fits: impl Fn(&PageKey) -> bool) -> Option<usize> {
        self.entries
            .iter()
            .position(|e| e.is_some_and(|e| e.state == State::Mapped && fits(&e.key)))
    }

    /// The answer to a replayable fault on pageable page `key` (`write`: a write or atomic access):
    /// - a page the driver mapped: [`Serviced::Mapped`], and the entry goes (a further fault there, after an
    ///   invalidation, is deferred again);
    /// - a page the driver failed on, for an access that failure covers ([`State::Failed`]), while the failure is
    ///   confirmed ([`Self::recheck`]): [`Serviced::NotManaged`], and the entry stays: the pass cancels the fault
    ///   precisely, which flushes, replays and services the refetched
    ///   fault again, and that fault, and any other such fault on the page in the pass, must find the same answer to
    ///   reach its cancel. The entry goes at the end of the pass in which a cancel completed ([`Self::cancelled`],
    ///   [`Self::pass_ended`]). A read on a page that failed for a write is [`Serviced::Deferred`], to be decided on
    ///   its own once the write's cancel released the entry. An unconfirmed failure is [`Serviced::Deferred`] and
    ///   wanted for confirmation ([`Self::next_denied`]);
    /// - otherwise [`Serviced::Deferred`], the page queued (once; a write fault on a page queued for a read makes it a
    ///   write) in a free entry or, with every entry taken, a mapped one (which no later fault may come for). A VA
    ///   space that holds [`DEFERRED_PAGES_PER_VA_SPACE`] entries already takes only one of its own mapped entries, so
    ///   mapped answers no fault came back for do not keep its new pages from HMM. A failed entry is never taken: the
    ///   cancels of its faults, which a precise cancel refetches, depend on it. Without a free or mapped entry the page
    ///   is not queued now and its next fault, after the replay, tries again.
    pub fn on_fault(&mut self, key: PageKey, write: bool) -> Serviced {
        if let Some(i) = self.find(&key) {
            if let Some(e) = self.entries[i].as_mut() {
                return match e.state {
                    State::Mapped if write && !e.write => {
                        // mapped read-only: resolved again for the write
                        e.write = true;
                        e.state = State::Queued;
                        Serviced::Deferred
                    }
                    State::Mapped => {
                        self.entries[i] = None;
                        Serviced::Mapped
                    }
                    // failed for a write only: the read is decided on its own after the write's cancel or the
                    // answer's expiry; deferred, not answered, it does not keep the answer (`looked_up`)
                    State::Failed if e.write && !write => Serviced::Deferred,
                    State::Failed => {
                        e.looked_up = true;
                        if !e.armed {
                            // decided under locks the driver has dropped since: it confirms the failure under them
                            // first, so a mapping or permission change in between does not cancel the fault
                            e.wanted = true;
                            return Serviced::Deferred;
                        }
                        // a failed write's cancel names writes and atomics only
                        if e.write {
                            Serviced::WritesDenied
                        } else {
                            Serviced::NotManaged
                        }
                    }
                    State::Queued | State::Resolving => {
                        e.write |= write;
                        Serviced::Deferred
                    }
                };
            }
        }
        let same_space = |k: &PageKey| k.gpu == key.gpu && k.va_space == key.va_space;
        let held = self
            .entries
            .iter()
            .flatten()
            .filter(|e| same_space(&e.key))
            .count();
        let free = if held >= DEFERRED_PAGES_PER_VA_SPACE {
            self.mapped_slot(same_space)
        } else {
            self.entries
                .iter()
                .position(|e| e.is_none())
                .or_else(|| self.mapped_slot(|_| true))
        };
        if let Some(slot) = free.map(|i| &mut self.entries[i]) {
            *slot = Some(Entry {
                key,
                write,
                state: State::Queued,
                cancelled: false,
                looked_up: false,
                idle: 0,
                armed: false,
                wanted: false,
                retried: false,
                by_mapping: false,
            });
        }
        Serviced::Deferred
    }

    /// The next queued page for the driver, now [`State::Resolving`], with whether it is resolved for a write.
    pub fn next_queued(&mut self) -> Option<(PageKey, bool)> {
        let e = self
            .entries
            .iter_mut()
            .flatten()
            .find(|e| e.state == State::Queued)?;
        e.state = State::Resolving;
        Some((e.key, e.write))
    }

    /// The driver's outcome for a page it took: mapped (`true`) or failed under a mapping that allowed the access
    /// (`hmm_range_fault`, the DMA mapping or the PTE failed; [`Self::failed_by_mapping`] for a failure the mapping
    /// caused). A page that went meanwhile ([`Self::forget_va_space`]) is not recorded again. A write fault that
    /// arrived while a read was resolving queues the page again instead of marking it mapped (`write` is what was
    /// resolved).
    pub fn resolved(&mut self, key: PageKey, write: bool, mapped: bool) {
        self.record(key, write, mapped, false);
    }

    /// [`Self::resolved`] for a page that failed because its mapping did not allow the access when the driver resolved
    /// it: no VMA there, or one that does not allow it, or a VA range or no pageable access for the address
    /// ([`Entry::by_mapping`]).
    pub fn failed_by_mapping(&mut self, key: PageKey, write: bool) {
        self.record(key, write, false, true);
    }

    fn record(&mut self, key: PageKey, write: bool, mapped: bool, by_mapping: bool) {
        let Some(i) = self.find(&key) else {
            return;
        };
        let Some(e) = self.entries[i].as_mut() else {
            return;
        };
        if e.state != State::Resolving {
            return;
        }
        e.cancelled = false;
        e.looked_up = false;
        e.idle = 0;
        e.armed = false;
        e.by_mapping = by_mapping;
        // a new failure is confirmed right away: the GPU's fault on it comes back after the replay
        e.wanted = !mapped;
        e.state = if !mapped {
            // the failure covers the access it was resolved for: a read's every access, a write's writes
            e.write = write;
            State::Failed
        } else if e.write && !write {
            State::Queued
        } else {
            State::Mapped
        };
    }

    /// A page the driver took but could not finish now (its locks were busy, or the page changed while it was
    /// resolved): queued again, for the next pass.
    pub fn requeue(&mut self, key: PageKey) {
        if let Some(i) = self.find(&key)
            && let Some(e) = self.entries[i].as_mut()
            && e.state == State::Resolving
        {
            e.state = State::Queued;
        }
    }

    /// Every page still being resolved goes back to the queue: the driver's pass that took them ended without
    /// answering them (its locks were busy). The driver calls it before it takes pages again.
    pub fn requeue_resolving(&mut self) {
        for e in self.entries.iter_mut().flatten() {
            if e.state == State::Resolving {
                e.state = State::Queued;
            }
        }
    }

    /// The next failed page whose failure is to be confirmed (a fault it covers found it unconfirmed, or it was just
    /// recorded), with whether it failed for a write; it is not given again until a fault wants it once more. The
    /// driver checks it again under the locks the failure depends on ([`Self::recheck`]); when it cannot take them now,
    /// the page stays failed and unconfirmed, and its next fault asks again.
    pub fn next_denied(&mut self) -> Option<(PageKey, bool)> {
        let e = self
            .entries
            .iter_mut()
            .flatten()
            .find(|e| e.state == State::Failed && e.wanted && !e.armed)?;
        e.wanted = false;
        Some((e.key, e.write))
    }

    /// The driver checked the failed page `key` again under the locks its failure depends on, which it holds until
    /// [`Self::disarm`]: `serviceable` when its mapping now allows the access it failed for. Such a page is queued and
    /// resolved again: always when its failure was resolved under a mapping that did not allow the access
    /// ([`Entry::by_mapping`]), once ([`Entry::retried`]) when it was resolved under one that did. Any other is
    /// confirmed, and its faults are answered failed while the locks are held. Returns whether the failure is
    /// confirmed.
    pub fn recheck(&mut self, key: PageKey, serviceable: bool) -> bool {
        let Some(i) = self.find(&key) else {
            return false;
        };
        let Some(e) = self.entries[i].as_mut() else {
            return false;
        };
        if e.state != State::Failed {
            return false;
        }
        if serviceable && (e.by_mapping || !e.retried) {
            // a mapping change since the failure spends no retry: the next failure under this mapping still has one
            e.retried |= !e.by_mapping;
            e.wanted = false;
            e.state = State::Queued;
            return false;
        }
        e.armed = true;
        true
    }

    /// The driver dropped the locks it confirmed failures under: none is answered until confirmed again.
    pub fn disarm(&mut self) {
        for e in self.entries.iter_mut().flatten() {
            e.armed = false;
        }
    }

    /// The page's mapping went (an invalidation): a later fault there is deferred and resolved again.
    pub fn invalidated(&mut self, key: PageKey) {
        if let Some(i) = self.find(&key)
            && self.entries[i].is_some_and(|e| e.state == State::Mapped)
        {
            self.entries[i] = None;
        }
    }

    /// The precise cancel of a fault on `key` completed: a failed page's entry goes at the end of this pass
    /// ([`Self::pass_ended`]), so the page's other faults in the pass (another engine's, which that cancel does not
    /// cover) are cancelled too, and a later fault there (after a VMA made it pageable, say) is deferred and decided
    /// again.
    pub fn cancelled(&mut self, key: PageKey) {
        if let Some(i) = self.find(&key)
            && let Some(e) = self.entries[i].as_mut()
            && e.state == State::Failed
        {
            e.cancelled = true;
        }
    }

    /// The service pass of `gpu` ended without an error: the failed pages whose precise cancel completed since the last
    /// such pass go, and so do those no fault looked up in [`FAILED_IDLE_PASSES`] such passes. A pass that ended early
    /// (a cancel that failed) keeps them, so another engine's fault on the page that this pass did not cancel still
    /// finds the failed answer in the next one.
    pub fn pass_ended(&mut self, gpu: u32) {
        for slot in self.entries.iter_mut() {
            let Some(e) = slot.as_mut() else {
                continue;
            };
            if e.key.gpu != gpu || e.state != State::Failed {
                continue;
            }
            if e.looked_up {
                e.looked_up = false;
                e.idle = 0;
            } else {
                e.idle = e.idle.saturating_add(1);
            }
            if e.cancelled || e.idle >= FAILED_IDLE_PASSES {
                *slot = None;
            }
        }
    }

    /// A channel of the GPU VA space `va_space` on `gpu` was released: its pages go but the mapped ones. A fault of
    /// that channel that would have been cancelled with a failed answer is gone with it (its packets flushed), and the
    /// answer must not cancel another channel's fault after the page became pageable; a page still queued or being
    /// resolved may be that channel's too, and the driver's late answer for it is not recorded ([`Self::resolved`]).
    /// A live channel's fault on such a page is deferred and resolved again (one more round). A mapped answer stays:
    /// the page is mapped in the VA space's tree, whichever channel faulted on it.
    pub fn channel_released(&mut self, gpu: u32, va_space: u64) {
        for e in self.entries.iter_mut() {
            if e.is_some_and(|e| {
                e.key.gpu == gpu && e.key.va_space == va_space && e.state != State::Mapped
            }) {
                *e = None;
            }
        }
    }

    /// Every page of `gpu` goes: its pass no longer runs (its UVM kernel channel cannot push), so no fault of it is
    /// answered or cancelled again, and its entries must not keep their slots from the other GPUs. A late answer of
    /// the driver for one of them is not recorded ([`Self::resolved`]).
    pub fn forget_gpu(&mut self, gpu: u32) {
        for e in self.entries.iter_mut() {
            if e.is_some_and(|e| e.key.gpu == gpu) {
                *e = None;
            }
        }
    }

    /// Every page of the GPU VA space `va_space` on `gpu` goes: its tree is gone.
    pub fn forget_va_space(&mut self, gpu: u32, va_space: u64) {
        for e in self.entries.iter_mut() {
            if e.is_some_and(|e| e.key.gpu == gpu && e.key.va_space == va_space) {
                *e = None;
            }
        }
    }

    /// Whether any page waits for the driver.
    pub fn has_queued(&self) -> bool {
        self.entries
            .iter()
            .flatten()
            .any(|e| e.state == State::Queued)
    }

    /// The state of `key`, if it has an entry.
    pub fn state(&self, key: &PageKey) -> Option<State> {
        self.find(key)
            .and_then(|i| self.entries[i])
            .map(|e| e.state)
    }
}
