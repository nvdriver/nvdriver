//! HMM H4f-3: the policy that `UVM_SET_PREFERRED_LOCATION` and `UVM_SET_ACCESSED_BY` (and their unsets) give pageable
//! memory, as pure code. Stock keeps it in each HMM block's `va_policy_tree` (`uvm_va_policy_set_range`,
//! `uvm_va_policy.c:534` [OGKM 615]; `uvm_hmm_set_preferred_location` / `uvm_hmm_set_accessed_by`,
//! `uvm_hmm.c:1198-1347`) and clears it where the CPU mapping goes (`hmm_invalidate` on `MMU_NOTIFY_UNMAP` or
//! `MMU_NOTIFY_CLEAR` -> `uvm_va_block_munmap_region` -> `uvm_va_policy_clear`, `uvm_hmm.c:502-503`,
//! `uvm_va_block.c:9641`). nvidia_rs's HMM blocks are per GPU page tree, so the kernel side keeps one
//! [`HmmPolicies`] per UVM file instead, under a lock of its own, and clears it from the file's notifier.
//!
//! HMM has no read duplication (`uvm_hmm_set_read_duplication` does nothing, `uvm_hmm.h:212-220`, Bug 3660922), so no
//! read-duplication policy is kept.
#![forbid(unsafe_code)]

use super::va_space::ProcessorId;

/// Room [`HmmPolicies::preferred_changes`] needs for every range it can find: one more than the spans.
pub const PREFERRED_CHANGES: usize = POLICY_SPANS + 1;

/// Spans one file keeps. A set that would need more answers [`PolicyFull`] (stock's `NV_ERR_NO_MEMORY` from a policy
/// node it cannot allocate).
pub const POLICY_SPANS: usize = 64;

/// `uvm_va_policy_t` as HMM uses it. All-zero is the default policy: no preferred location, `NUMA_NO_NODE`, accessed
/// by nobody.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HmmPolicy {
    /// 0: none (`UVM_ID_INVALID`), 1: the CPU, 2 + n: GPU n.
    preferred: u32,
    /// `preferred_nid + 1` (wrapping), so that 0 is `NUMA_NO_NODE`.
    nid: i32,
    /// Bit 0: the CPU, bit 1 + n: GPU n.
    accessed_by: u64,
}

impl HmmPolicy {
    /// `policy->preferred_location`; `None` for `UVM_ID_INVALID`.
    pub const fn preferred_location(&self) -> Option<ProcessorId> {
        processor_of_code(self.preferred)
    }

    /// `policy->preferred_nid` (`NUMA_NO_NODE` is -1).
    pub const fn preferred_nid(&self) -> i32 {
        self.nid.wrapping_sub(1)
    }

    /// Whether `processor` is in `policy->accessed_by`.
    pub const fn is_accessed_by(&self, processor: ProcessorId) -> bool {
        self.accessed_by >> bit(processor) & 1 != 0
    }

    /// `uvm_va_policy_preferred_location_equal` (`uvm_va_policy.c:103-117` [OGKM 615]): the same processor, and for the
    /// CPU the same node.
    pub fn preferred_equal(&self, location: Option<ProcessorId>, nid: i32) -> bool {
        self.preferred_location() == location
            && (location != Some(ProcessorId::Cpu) || self.preferred_nid() == nid)
    }

    fn set_preferred(&mut self, location: Option<ProcessorId>, nid: i32) {
        self.preferred = processor_code(location);
        self.nid = nid.wrapping_add(1);
    }

    fn set_accessed_by(&mut self, processor: ProcessorId, set: bool) {
        let mask = 1u64 << bit(processor);
        if set {
            self.accessed_by |= mask;
        } else {
            self.accessed_by &= !mask;
        }
    }
}

/// Where the VA space knows a pageable page to be resident when a GPU faults on it: the residency of stock's HMM block
/// for the page (`uvm_va_block_page_get_closest_resident`, `uvm_va_block.c:2552-2568` [OGKM 615]). Stock learns a
/// page's CPU residency when it services the page to the CPU or moves it back there (`populate_region`), and forgets
/// it at every invalidation of the page (`uvm_va_block_remove_cpu_chunks` in `hmm_invalidate`) and when the page moves
/// to a GPU: a page the CPU has but no fault or migration of the VA space touched since is resident nowhere.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Resident {
    Nowhere,
    Cpu,
    /// In the faulting GPU's video memory.
    Faulting,
    /// In another GPU's video memory.
    OtherGpu,
}

/// Where a GPU fault on a pageable page makes it resident, of the places nvidia_rs can put it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Placement {
    /// The faulting GPU's video memory (migrated there, or left there).
    Faulting,
    /// System memory, mapped from the GPU where it is.
    Cpu,
}

/// `block_select_processor_residency` (`uvm_va_block.c:11283-11433` [OGKM 615]) for a replayable fault of GPU
/// `faulting` on a page of an HMM block, after its first test (`uvm_hmm_must_use_sysmem`, migrations off: the CPU),
/// which the caller makes. What stock's branches reduce to here:
/// - read duplication: HMM never sets it (`uvm_hmm_set_read_duplication`), so `can_read_duplicate` is false;
/// - the faulting GPU is the preferred location: it;
/// - no thrashing pin: nvidia_rs has no thrashing detection, so the hint is always `NONE`;
/// - resident nowhere: the preferred location when the faulting GPU can access it, else the faulting GPU;
/// - the faulting GPU in `accessed_by` and able to access the resident copy: that copy stays;
/// - `map_remote_on_atomic_fault`: false, the resident copy being in system memory (its own test) or on a GPU without
///   native atomics to the faulting one;
/// - resident elsewhere and the preferred location accessible: the preferred location;
/// - else the faulting GPU.
///
/// "Accessible" is `va_space->accessible_from`: every GPU reaches system memory, and nvidia_rs registers no peer access
/// between GPUs, so another GPU's memory is never accessible from the faulting one. A preferred location on another GPU
/// therefore never wins, and a page resident on another GPU moves to the faulting one unless the CPU is preferred.
pub fn select_residency(
    policy: &HmmPolicy,
    faulting: ProcessorId,
    resident: Resident,
) -> Placement {
    let preferred = policy.preferred_location();
    if preferred == Some(faulting) {
        return Placement::Faulting;
    }
    let preferred_cpu = preferred == Some(ProcessorId::Cpu);
    match resident {
        Resident::Nowhere if preferred_cpu => Placement::Cpu,
        Resident::Nowhere | Resident::Faulting => Placement::Faulting,
        Resident::Cpu if policy.is_accessed_by(faulting) || preferred_cpu => Placement::Cpu,
        Resident::OtherGpu if preferred_cpu => Placement::Cpu,
        Resident::Cpu | Resident::OtherGpu => Placement::Faulting,
    }
}

/// A policy ioctl over pageable memory (`UVM_API_RANGE_TYPE_CDMM`) after the checks the VA space makes: what it
/// changes, and `status`, the answer of its processor checks, which the kernel side gives after the type check's VMA
/// half (`uvm_is_valid_vma_range`) passed ([OGKM 615] `uvm_policy.c:290-890`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PolicyRequest {
    pub op: PolicyOp,
    pub status: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PolicyOp {
    /// `UVM_SET_PREFERRED_LOCATION` (`Some`) or `UVM_UNSET_PREFERRED_LOCATION` (`None`).
    PreferredLocation {
        location: Option<ProcessorId>,
        nid: i32,
    },
    /// `UVM_SET_ACCESSED_BY` (`set`) or `UVM_UNSET_ACCESSED_BY`.
    AccessedBy { processor: ProcessorId, set: bool },
    /// `UVM_ENABLE_READ_DUPLICATION` or `UVM_DISABLE_READ_DUPLICATION`: nothing to change on HMM.
    ReadDuplication,
}

/// A processor as the kernel side carries it: 0 none, 1 the CPU, 2 + n GPU n.
pub const fn processor_code(processor: Option<ProcessorId>) -> u32 {
    match processor {
        None => 0,
        Some(ProcessorId::Cpu) => 1,
        Some(ProcessorId::Gpu(n)) => 2 + n as u32,
    }
}

/// The processor [`processor_code`] gave `code`; `None` for 0 and for a code no GPU id fits.
pub const fn processor_of_code(code: u32) -> Option<ProcessorId> {
    match code {
        0 => None,
        1 => Some(ProcessorId::Cpu),
        n if n - 2 <= u8::MAX as u32 => Some(ProcessorId::Gpu((n - 2) as u8)),
        _ => None,
    }
}

/// The processor's bit in `accessed_by`. GPU ids are below 32 (`ManagedPolicy::accessed_by_gpus`).
const fn bit(processor: ProcessorId) -> u32 {
    match processor {
        ProcessorId::Cpu => 0,
        ProcessorId::Gpu(n) => 1 + (n as u32 & 31),
    }
}

/// The table has no span left for a set ([`POLICY_SPANS`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PolicyFull;

/// One policy over the pages `[start, end]` (inclusive, 4 KiB aligned ends). Unused while `used` is 0.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Span {
    start: u64,
    end: u64,
    used: u64,
    policy: HmmPolicy,
}

impl Span {
    const fn contains(&self, address: u64) -> bool {
        self.used != 0 && self.start <= address && address <= self.end
    }

    const fn overlaps(&self, start: u64, end: u64) -> bool {
        self.used != 0 && self.start <= end && start <= self.end
    }
}

/// `policy` with `f` applied.
fn changed(mut policy: HmmPolicy, f: &impl Fn(&mut HmmPolicy)) -> HmmPolicy {
    f(&mut policy);
    policy
}

/// A file's pageable policy: disjoint spans, none of them with the default policy, no two adjacent ones equal. Plain
/// integers only, so the kernel side may hand zeroed memory as [`Self::EMPTY`].
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct HmmPolicies {
    spans: [Span; POLICY_SPANS],
}

impl Default for HmmPolicies {
    fn default() -> Self {
        Self::EMPTY
    }
}

impl HmmPolicies {
    pub const EMPTY: Self = Self {
        spans: [Span {
            start: 0,
            end: 0,
            used: 0,
            policy: HmmPolicy {
                preferred: 0,
                nid: 0,
                accessed_by: 0,
            },
        }; POLICY_SPANS],
    };

    /// The policy of the page at `address`: the default one where no span covers it.
    pub fn policy_at(&self, address: u64) -> HmmPolicy {
        self.spans
            .iter()
            .find(|s| s.contains(address))
            .map_or(HmmPolicy::default(), |s| s.policy)
    }

    /// The ranges of `[start, end]` (inclusive) whose preferred location is not `location` (with `nid` for the CPU),
    /// in address order, written to `out` as `[first, last]`: where `UVM_SET_PREFERRED_LOCATION` changes it, read
    /// before the set. Stock acts only on those (`hmm_set_preferred_location_locked` skips a policy node whose
    /// preferred location is already the new one, `uvm_hmm.c:1145-1146` [OGKM 615]). `location` is a processor:
    /// spans keep no default policy, so the parts no span covers have none and always differ from it. Returns how many
    /// ranges there are; at most [`PREFERRED_CHANGES`], and those past `out.len()` are not written.
    pub fn preferred_changes(
        &self,
        start: u64,
        end: u64,
        location: ProcessorId,
        nid: i32,
        out: &mut [[u64; 2]],
    ) -> usize {
        let mut equal = [0u8; POLICY_SPANS];
        let mut n = 0;
        for (i, s) in self.spans.iter().enumerate() {
            if s.used != 0
                && s.start <= end
                && start <= s.end
                && s.policy.preferred_equal(Some(location), nid)
            {
                equal[n] = i as u8;
                n += 1;
            }
        }
        // by start (spans are disjoint)
        for i in 1..n {
            let mut j = i;
            while j > 0
                && self.spans[equal[j - 1] as usize].start > self.spans[equal[j] as usize].start
            {
                equal.swap(j - 1, j);
                j -= 1;
            }
        }
        let mut count = 0;
        let mut push = |first: u64, last: u64| {
            if let Some(slot) = out.get_mut(count) {
                *slot = [first, last];
            }
            count += 1;
        };
        let mut cursor = start;
        for &k in &equal[..n] {
            let s = &self.spans[k as usize];
            if s.start > cursor {
                push(cursor, s.start - 1);
            }
            match s.end.checked_add(1) {
                Some(next) if s.end < end => cursor = cursor.max(next),
                _ => return count,
            }
        }
        push(cursor, end);
        count
    }

    /// HMM H4f-3c-2: the parts of `[start, end]` where `UVM_SET_PREFERRED_LOCATION` to `location` (with `nid`; `None`
    /// for the unset) changes the preferred location from a GPU in its own `accessed_by`, read before the set, written
    /// to `out` as `[first, last, processor_code]` of that GPU: stock maps it there as accessed-by
    /// (`hmm_set_preferred_location_locked`'s `set_accessed_by_processors`, `uvm_hmm.c:1145-1171` [OGKM 615]). A CPU
    /// there is left out: on HMM the kernel maps the CPU, and a page in a GPU's memory is a device-private page it
    /// never maps. Returns how many there are; at most [`POLICY_SPANS`], and those past `out.len()` are not written.
    pub fn preferred_accessed_by(
        &self,
        start: u64,
        end: u64,
        location: Option<ProcessorId>,
        nid: i32,
        out: &mut [[u64; 3]],
    ) -> usize {
        let nid = if location.is_some() { nid } else { -1 };
        let mut count = 0;
        for s in self.spans.iter() {
            if s.used == 0
                || s.start > end
                || start > s.end
                || s.policy.preferred_equal(location, nid)
            {
                continue;
            }
            let old = s.policy.preferred_location();
            if !matches!(old, Some(gpu @ ProcessorId::Gpu(_)) if s.policy.is_accessed_by(gpu)) {
                continue;
            }
            if let Some(slot) = out.get_mut(count) {
                *slot = [
                    s.start.max(start),
                    s.end.min(end),
                    processor_code(old) as u64,
                ];
            }
            count += 1;
        }
        count
    }

    /// HMM H4f-3c-2: the GPUs to map after a `UVM_MIGRATE` made the pages of `[start, end]` resident on the CPU, per
    /// span, written to `out` as `[first, last, mask]` with bit n for GPU n: the span's `accessed_by` GPUs without
    /// its preferred location when that is a GPU (`uvm_va_block_add_mappings_after_migration`,
    /// `uvm_va_block.c:10963-11060` [OGKM 615]: a preferred location with memory that is not the new residency gets
    /// no remote mapping). Parts no span covers, and spans without such a GPU, give nothing. Returns how many there
    /// are; at most [`POLICY_SPANS`], and those past `out.len()` are not written.
    pub fn accessed_by_gpus(&self, start: u64, end: u64, out: &mut [[u64; 3]]) -> usize {
        let mut count = 0;
        for s in self.spans.iter() {
            if s.used == 0 || s.start > end || start > s.end {
                continue;
            }
            let mut mask = s.policy.accessed_by >> 1 & 0xffff_ffff;
            if let Some(gpu @ ProcessorId::Gpu(_)) = s.policy.preferred_location() {
                mask &= !(1u64 << (bit(gpu) - 1));
            }
            if mask != 0 {
                if let Some(slot) = out.get_mut(count) {
                    *slot = [s.start.max(start), s.end.min(end), mask];
                }
                count += 1;
            }
        }
        count
    }

    /// Spans in use.
    pub fn len(&self) -> usize {
        self.spans.iter().filter(|s| s.used != 0).count()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// `UVM_SET_PREFERRED_LOCATION` (`location` `Some`) or `UVM_UNSET_PREFERRED_LOCATION` (`None`, `NUMA_NO_NODE`) over
    /// `[start, end]` (`uvm_va_policy_set_preferred_location` per policy node, `hmm_set_preferred_location_locked`,
    /// `uvm_hmm.c:1122-1196`). Nothing changes on [`PolicyFull`].
    pub fn set_preferred_location(
        &mut self,
        start: u64,
        end: u64,
        location: Option<ProcessorId>,
        nid: i32,
    ) -> Result<(), PolicyFull> {
        let nid = if location.is_some() { nid } else { -1 };
        self.update(start, end, |p| p.set_preferred(location, nid))
    }

    /// `UVM_SET_ACCESSED_BY` (`set`) or `UVM_UNSET_ACCESSED_BY` of `processor` over `[start, end]`
    /// (`uvm_va_policy_set_range(..., UVM_VA_POLICY_ACCESSED_BY, !set_bit, ...)`, `uvm_hmm.c:1322-1330`). Nothing
    /// changes on [`PolicyFull`].
    pub fn set_accessed_by(
        &mut self,
        start: u64,
        end: u64,
        processor: ProcessorId,
        set: bool,
    ) -> Result<(), PolicyFull> {
        self.update(start, end, |p| p.set_accessed_by(processor, set))
    }

    /// `UVM_UNREGISTER_GPU` of GPU `gpu`: it is the preferred location of no span and accesses none any more
    /// (`hmm_va_block_unregister_gpu`, `uvm_hmm.c:306-314` [OGKM 615]). Never fails: it takes no span.
    pub fn forget_gpu(&mut self, gpu: u8) {
        let gpu = ProcessorId::Gpu(gpu);
        for s in self.spans.iter_mut().filter(|s| s.used != 0) {
            if s.policy.preferred_location() == Some(gpu) {
                s.policy.set_preferred(None, -1);
            }
            s.policy.set_accessed_by(gpu, false);
        }
        self.normalize();
    }

    /// A deferred policy ioctl's change over `[start, end]` ([`PolicyRequest`]); read duplication changes nothing.
    pub fn apply(&mut self, op: PolicyOp, start: u64, end: u64) -> Result<(), PolicyFull> {
        match op {
            PolicyOp::PreferredLocation { location, nid } => {
                self.set_preferred_location(start, end, location, nid)
            }
            PolicyOp::AccessedBy { processor, set } => {
                self.set_accessed_by(start, end, processor, set)
            }
            PolicyOp::ReadDuplication => Ok(()),
        }
    }

    /// The CPU mapping of `[start, end]` went (an unmap or clear invalidation): its policy goes
    /// (`uvm_va_policy_clear`). Never fails: with no span free to split one that reaches past `end`, the part past
    /// `end` goes too.
    pub fn clear(&mut self, start: u64, end: u64) {
        if start <= end {
            self.change(start, end, |p| *p = HmmPolicy::default());
        }
    }

    /// Spans that `f` over `[start, end]` takes beyond those it frees, counted before equal neighbours merge: the parts
    /// it cuts off the spans it changes, and, where it gives `filled` holes a policy, those.
    fn needed(&self, start: u64, end: u64, filled: bool, f: &impl Fn(&mut HmmPolicy)) -> usize {
        let mut taken = 0;
        let mut freed = 0;
        for s in self.spans.iter().filter(|s| s.overlaps(start, end)) {
            let policy = changed(s.policy, f);
            if policy == s.policy {
                continue;
            }
            taken += usize::from(s.start < start) + usize::from(s.end > end);
            if policy == HmmPolicy::default() {
                freed += 1;
            }
        }
        let mut cursor = start;
        while let Some(hole_end) = self.hole(&mut cursor, end).filter(|_| filled) {
            taken += 1;
            match hole_end.checked_add(1) {
                Some(next) if hole_end < end => cursor = next,
                _ => break,
            }
        }
        taken.saturating_sub(freed)
    }

    /// From `*cursor`, skips the spans that cover it and returns the end of the first hole up to `end`, leaving
    /// `*cursor` at the hole's start; `None` once `[*cursor, end]` is covered.
    fn hole(&self, cursor: &mut u64, end: u64) -> Option<u64> {
        let mut at = *cursor;
        loop {
            if at > end {
                return None;
            }
            match self.spans.iter().find(|s| s.contains(at)) {
                Some(s) if s.end >= end => return None,
                Some(s) => at = s.end + 1,
                None => break,
            }
        }
        *cursor = at;
        let next = self
            .spans
            .iter()
            .filter(|s| s.used != 0 && s.start > at)
            .map(|s| s.start)
            .min();
        Some(next.map_or(end, |n| end.min(n - 1)))
    }

    fn free_slot(&self) -> Option<usize> {
        self.spans.iter().position(|s| s.used == 0)
    }

    /// Puts `span` into a free slot; with none free it is lost.
    fn add(&mut self, span: Span) {
        if let Some(free) = self.free_slot() {
            self.spans[free] = span;
        }
    }

    /// `f` applied to the policy of the spans over `[start, end]`, each cut at its ends where `f` changes it. Those
    /// left with the default policy go first, so that the cuts of the others find their slots.
    fn change(&mut self, start: u64, end: u64, f: impl Fn(&mut HmmPolicy)) {
        for removes in [true, false] {
            for i in 0..POLICY_SPANS {
                let s = self.spans[i];
                if !s.overlaps(start, end) {
                    continue;
                }
                let policy = changed(s.policy, &f);
                if policy == s.policy || (policy == HmmPolicy::default()) != removes {
                    continue;
                }
                self.spans[i] = Span {
                    start: s.start.max(start),
                    end: s.end.min(end),
                    used: u64::from(!removes),
                    policy,
                };
                if s.start < start {
                    self.add(Span {
                        end: start - 1,
                        ..s
                    });
                }
                if s.end > end {
                    self.add(Span {
                        start: end + 1,
                        ..s
                    });
                }
            }
        }
    }

    /// `uvm_va_policy_set_range`: `f` applied to the policy of `[start, end]`, where a hole has the default one and
    /// stays a hole if `f` leaves it that (a removal), then equal neighbours merged.
    fn update(
        &mut self,
        start: u64,
        end: u64,
        f: impl Fn(&mut HmmPolicy),
    ) -> Result<(), PolicyFull> {
        if start > end {
            return Ok(());
        }
        let hole_policy = changed(HmmPolicy::default(), &f);
        let filled = hole_policy != HmmPolicy::default();
        let free = self.spans.len() - self.len();
        if self.needed(start, end, filled, &f) > free {
            return Err(PolicyFull);
        }
        // the slots were counted: each span finds one
        self.change(start, end, f);
        let mut cursor = start;
        while let Some(hole_end) = self.hole(&mut cursor, end).filter(|_| filled) {
            self.add(Span {
                start: cursor,
                end: hole_end,
                used: 1,
                policy: hole_policy,
            });
            match hole_end.checked_add(1) {
                Some(next) if hole_end < end => cursor = next,
                _ => break,
            }
        }
        self.normalize();
        Ok(())
    }

    /// Drops spans with the default policy and merges adjacent spans with equal policies.
    fn normalize(&mut self) {
        for s in self.spans.iter_mut() {
            if s.used != 0 && s.policy == HmmPolicy::default() {
                s.used = 0;
            }
        }
        loop {
            let mut merged = false;
            let mut i = 0;
            while i < POLICY_SPANS {
                let a = self.spans[i];
                let after = a.end.checked_add(1).filter(|_| a.used != 0);
                if let Some(j) = after.and_then(|after| {
                    self.spans
                        .iter()
                        .position(|b| b.used != 0 && b.start == after && b.policy == a.policy)
                }) {
                    self.spans[i].end = self.spans[j].end;
                    self.spans[j].used = 0;
                    merged = true;
                }
                i += 1;
            }
            if !merged {
                break;
            }
        }
    }
}
