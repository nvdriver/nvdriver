//! UVM PTE batch (`uvm_pte_batch.c`): collect page-table-entry writes and flush them as copy-engine
//! transfers.
//!
//! A batch exists because a bracket write is not one write. Stock queues up to [`PTE_BATCH_MAX_PTES`]
//! consecutive PTEs and flushes them as one `memset_8` per entry, because a CE memset can write the 64
//! PTE bits straight into vidmem, while switching to inline data (the PTEs go into the pushbuffer and
//! one CE memcopy reads them back from sysmem) costs a round trip. Past the queue, or when the PTEs are
//! not consecutive, the batch switches to the inline form: one memcopy of `count * entry_size` bytes.
//!
//! Behaviour ported from stock, function by function:
//!
//! * [`PteBatch::write_ptes`] flushes, opens an inline fragment, and adds
//!   `min(PUSH_INLINE_DATA_MAX_SIZE / entry_size, entry_count)` entries per pass, so a run larger than
//!   one inline fragment becomes several memcopies rather than one oversized method.
//! * [`PteBatch::write_pte`] flushes only when the next PTE is not the address the queue implies, when
//!   `entry_size` changes, or when the fragment would exceed the inline limit; the queue carries at most
//!   four entries and the fifth opens the inline fragment, re-emitting the four queued PTEs there.
//! * [`PteBatch::clear_ptes`] never queues: it flushes, then clears the whole run with a single memset.
//! * `membar` starts at [`Membar::Gpu`] and is promoted to [`Membar::Sys`] by any PTE in the sysmem
//!   aperture; [`PteBatch::end`] flushes and then issues `wait_for_idle` + membar, which is why a batch
//!   can be followed immediately by a TLB invalidate.
//! * `UVM_APERTURE_SYS_NON_COHERENT` is refused: stock asserts that UVM's own PTEs are never there.
//!
//! `uvm_pte_batch.c` and `uvm_pte_batch.h` are byte-identical in 580.178.04 and 620.73.04 (`cmp`), so
//! this is one 580 behaviour with no `DriverProfile` gate.
//!
//! Deviations, all at the module boundary:
//!
//! * The push is [`PushSink`], not a `uvm_push_t`: the batch only ever reaches the push through
//!   `uvm_push_set_flag`, `ce_hal->memcopy`/`memset_8`, the four `uvm_push_inline_data_*` calls it makes
//!   and `uvm_hal_wfi_membar`, and this is exactly that surface, in the same order. The push chunk
//!   (#1230) owns the encoders; this module owns the batching policy and is testable against a recorder.
//! * The `UVM_ASSERT`s that state a caller contract are the [`PteBatchError`] variants instead; the ones
//!   that state an internal invariant (`pte_count != 0` in a flush, the inlining pair) stay
//!   `debug_assert!`s, unreachable through this API.
//! * [`PteBatch::clear_ptes`] checks the aperture before it emits, so a refused clear has no side
//!   effects, where stock memsets first and asserts after.
//! * A `pte_bits` array too short for `entry_count` is [`PteBatchError::ShortPteBits`]; stock reads past
//!   the caller's array.
//! * An entry size the arithmetic cannot express is [`PteBatchError::InvalidEntrySize`]. Stock has the
//!   same premises unchecked, and they break where the port refuses: an entry larger than
//!   `UVM_PUSH_INLINE_DATA_MAX_SIZE` makes `max_entries` zero and `write_ptes` loop without progress, an
//!   entry that is not a whole number of words makes the source pointer advance `entry_size / 8` per
//!   entry while copying `entry_size` bytes, and an entry below eight bytes wraps the `extra_size`
//!   subtraction of `uvm_pte_batch_write_consecutive_inline`. UVM's own PTEs are 8 or 16 bytes.
//! * [`PteBatch`] is neither `Copy` nor `Clone`: the inline fragment belongs to the sink, so a copy holding
//!   an open fragment would check its own size against another batch's bytes.

/// `UVM_PTE_BATCH_MAX_PTES` (`uvm_pte_batch.h:60`): PTEs queued for memsets before switching to inline.
pub const PTE_BATCH_MAX_PTES: usize = 4;

/// `UVM_PUSH_INLINE_DATA_MAX_SIZE` (`uvm_push.h:36`) = `UVM_METHOD_COUNT_MAX * UVM_METHOD_SIZE` =
/// `HWMASK(C46F, DMA, INCR_COUNT)` x 4. The field is bits 28:16 (`clc46f.h:310`), so 0x1fff x 4 = 32,764.
pub const PUSH_INLINE_DATA_MAX_SIZE: usize = 0x1fff * 4;

/// `uvm_membar_t` (`uvm_hal_types.h:275`), in stock order: the strongest of several wins.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Membar {
    /// `UVM_MEMBAR_NONE`.
    None,
    /// `UVM_MEMBAR_GPU`, the batch default.
    Gpu,
    /// `UVM_MEMBAR_SYS`, required once any written PTE is in sysmem.
    Sys,
}

/// `uvm_push_flag_t` (`uvm_push.h:39`), in stock order. Only the first two are set by a PTE batch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PushFlag {
    /// `UVM_PUSH_FLAG_CE_NEXT_PIPELINED`: do not wait for the previous CE transfer.
    CeNextPipelined,
    /// `UVM_PUSH_FLAG_NEXT_MEMBAR_NONE`: the batch issues its own membar at the end.
    NextMembarNone,
    /// `UVM_PUSH_FLAG_NEXT_MEMBAR_GPU`.
    NextMembarGpu,
}

/// `uvm_aperture_t` (`uvm_hal_types.h:33-105`), in stock order. A PTE batch only discriminates
/// [`Aperture::Sys`] (membar promotion) and [`Aperture::SysNonCoherent`] (refused).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Aperture {
    /// `UVM_APERTURE_PEER_0`..`PEER_7`.
    Peer(u8),
    /// `UVM_APERTURE_EGM_PEER_0`..`EGM_PEER_7`.
    EgmPeer(u8),
    /// `UVM_APERTURE_SYS`: coherent system memory, also how UVM denotes a sysmem location.
    Sys,
    /// `UVM_APERTURE_SYS_NON_COHERENT`: only external mappings use it, never UVM's own PTEs.
    SysNonCoherent,
    /// `UVM_APERTURE_VID`: local vidmem.
    Vid,
    /// `UVM_APERTURE_DEFAULT`.
    Default,
    /// `UVM_APERTURE_MAX`: what `uvm_gpu_address_virtual` stores in a virtual address's aperture.
    Max,
}

/// `uvm_gpu_phys_address_t` (`uvm_hal_types.h:168`): physical address + aperture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PhysAddr {
    pub address: u64,
    pub aperture: Aperture,
}

impl PhysAddr {
    /// The all-zero state `uvm_pte_batch_begin` memsets, which is `UVM_APERTURE_PEER_0`. The first
    /// `write_pte` therefore always looks like a discontinuity, flushes a batch of zero PTEs (a no-op)
    /// and adopts the caller's address — the reason the zero aperture is observable and kept.
    pub const ZERO: Self = Self {
        address: 0,
        aperture: Aperture::Peer(0),
    };
}

/// `uvm_gpu_address_t` (`uvm_hal_types.h:190`): the address a CE method or inline fragment is reached by.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GpuAddress {
    pub address: u64,
    pub aperture: Aperture,
    pub is_virtual: bool,
}

/// The two `gpu->parent` facts `uvm_mmu_gpu_address` reads (`uvm_mmu.c:2958-2964`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GpuMmu {
    /// `ce_phys_vidmem_write_supported`: can a CE transfer take a vidmem physical address?
    pub ce_phys_vidmem_write_supported: bool,
    /// `flat_vidmem_va_base`: where vidmem is mapped in the GPU's flat virtual space.
    pub flat_vidmem_va_base: u64,
}

/// `uvm_mmu_gpu_address` (`uvm_mmu.c:2958-2964`): vidmem PTEs become virtual when the CE cannot write
/// physical vidmem; every other aperture stays physical.
pub fn mmu_gpu_address(mmu: GpuMmu, phys: PhysAddr) -> GpuAddress {
    if phys.aperture == Aperture::Vid && !mmu.ce_phys_vidmem_write_supported {
        return GpuAddress {
            address: mmu.flat_vidmem_va_base.wrapping_add(phys.address),
            aperture: Aperture::Max,
            is_virtual: true,
        };
    }
    GpuAddress {
        address: phys.address,
        aperture: phys.aperture,
        is_virtual: false,
    }
}

/// Every push and HAL call `uvm_pte_batch.c` makes, in the order it makes them.
pub trait PushSink {
    /// `uvm_push_get_gpu(push)->parent`: the MMU facts the address conversion needs.
    fn mmu(&self) -> GpuMmu;
    /// `uvm_push_set_flag`.
    fn set_flag(&mut self, flag: PushFlag);
    /// `gpu->parent->ce_hal->memcopy`.
    fn ce_memcopy(&mut self, dst: GpuAddress, src: GpuAddress, size: u64);
    /// `gpu->parent->ce_hal->memset_8`.
    fn ce_memset_8(&mut self, dst: GpuAddress, value: u64, size: u64);
    /// `uvm_push_inline_data_begin`: opens a fragment, discarding any previous one.
    fn inline_begin(&mut self);
    /// `uvm_push_inline_data_size`: bytes added to the current fragment.
    fn inline_size(&self) -> usize;
    /// `uvm_push_inline_data_get`: reserves `size` bytes at the end of the fragment.
    fn inline_reserve(&mut self, size: usize) -> &mut [u8];
    /// `uvm_push_inline_data_end`: closes the fragment and returns its GPU address.
    fn inline_end(&mut self) -> GpuAddress;
    /// `uvm_hal_wfi_membar`: `host_hal->wait_for_idle` then membar.
    fn wfi_membar(&mut self, membar: Membar);
}

/// Why a batch operation was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PteBatchError {
    /// `UVM_APERTURE_SYS_NON_COHERENT`: stock asserts UVM's PTEs are never non-coherent.
    NonCoherentPte,
    /// The entry size is 0, below 8 bytes, not a multiple of 8, or larger than one inline fragment:
    /// stock divides, subtracts and loops on those premises unchecked. See the module header.
    InvalidEntrySize,
    /// `pte_bits` holds fewer words than `entry_count * entry_size` needs; stock reads past the array.
    ShortPteBits,
}

/// One PTE batch: `struct uvm_pte_batch_struct` without the push and the inline fragment, which the
/// sink owns. Deliberately not `Copy`: see the module header.
#[derive(Debug)]
pub struct PteBatch {
    inlining: bool,
    pte_first_address: PhysAddr,
    pte_entry_size: u32,
    pte_bits_queue: [u64; PTE_BATCH_MAX_PTES],
    pte_count: u32,
    membar: Membar,
}

impl Default for PteBatch {
    /// The state `uvm_pte_batch_begin` leaves: zeroed fields, `membar` at [`Membar::Gpu`].
    fn default() -> Self {
        Self {
            inlining: false,
            pte_first_address: PhysAddr::ZERO,
            pte_entry_size: 0,
            pte_bits_queue: [0; PTE_BATCH_MAX_PTES],
            pte_count: 0,
            membar: Membar::Gpu,
        }
    }
}

impl PteBatch {
    /// `uvm_pte_batch_begin`. The push lives in the sink the later calls take, so it is not an argument.
    pub fn begin(&mut self) {
        *self = Self::default();
    }

    /// `uvm_pte_batch_write_ptes`: every PTE of `pte_bits` written at `first_pte`, `entry_size` apart.
    pub fn write_ptes<S: PushSink>(
        &mut self,
        sink: &mut S,
        first_pte: PhysAddr,
        pte_bits: &[u64],
        entry_size: u32,
        entry_count: u32,
    ) -> Result<(), PteBatchError> {
        if first_pte.aperture == Aperture::SysNonCoherent {
            return Err(PteBatchError::NonCoherentPte);
        }
        if !valid_entry_size(entry_size) {
            return Err(PteBatchError::InvalidEntrySize);
        }
        // Checked up front so a short array leaves the sink untouched; stock would read past it.
        if (pte_bits.len() as u64).saturating_mul(8)
            < (entry_count as u64).saturating_mul(entry_size as u64)
        {
            return Err(PteBatchError::ShortPteBits);
        }
        let max_entries = PUSH_INLINE_DATA_MAX_SIZE / entry_size as usize;

        // Sysmem PTEs need a sysmembar after the writes and before any TLB invalidate.
        if first_pte.aperture == Aperture::Sys {
            self.membar = Membar::Sys;
        }

        let mut first = first_pte;
        let mut word = 0usize;
        let mut remaining = entry_count;
        while remaining > 0 {
            self.flush(sink);
            self.inline_begin(sink);

            let entries = (remaining as usize).min(max_entries) as u32;
            let bytes = entries as usize * entry_size as usize;
            debug_assert!(word + bytes.div_ceil(8) <= pte_bits.len());
            let dst = sink.inline_reserve(bytes);
            copy_words(dst, pte_bits, word);

            self.pte_entry_size = entry_size;
            self.pte_first_address = first;
            self.pte_count = entries;

            // Stock advances the pointer by `entries * (entry_size / sizeof(u64))` and the address by
            // `entries * entry_size` in 32-bit arithmetic, which cannot overflow for these counts.
            word += entries as usize * (entry_size as usize / 8);
            first.address = first
                .address
                .wrapping_add(entries.wrapping_mul(entry_size) as u64);
            remaining -= entries;
        }
        Ok(())
    }

    /// `uvm_pte_batch_write_pte`: one PTE, queued with the ones it continues.
    pub fn write_pte<S: PushSink>(
        &mut self,
        sink: &mut S,
        pte: PhysAddr,
        pte_bits: u64,
        pte_size: u32,
    ) -> Result<(), PteBatchError> {
        if pte.aperture == Aperture::SysNonCoherent {
            return Err(PteBatchError::NonCoherentPte);
        }
        if !valid_entry_size(pte_size) {
            return Err(PteBatchError::InvalidEntrySize);
        }
        if pte.aperture == Aperture::Sys {
            self.membar = Membar::Sys;
        }

        // The address the queue implies. `pte_count` and `pte_entry_size` are both zero for the first
        // PTE, so it compares against `PhysAddr::ZERO` and always takes the flush path, as in stock.
        let mut consecutive = self.pte_first_address;
        consecutive.address = consecutive
            .address
            .wrapping_add(self.pte_count.wrapping_mul(pte_size) as u64);

        let mut needs_flush = false;
        if self
            .pte_count
            .wrapping_add(1)
            .wrapping_mul(self.pte_entry_size) as usize
            > PUSH_INLINE_DATA_MAX_SIZE
        {
            needs_flush = true;
        }
        if pte != consecutive {
            needs_flush = true;
        }
        if self.pte_entry_size != pte_size {
            needs_flush = true;
        }

        if needs_flush {
            self.flush(sink);
            self.pte_first_address = pte;
            self.pte_entry_size = pte_size;
        }

        if !self.inlining && self.pte_count == PTE_BATCH_MAX_PTES as u32 {
            self.inline_begin(sink);
        }
        self.write_consecutive(sink, pte_bits);
        Ok(())
    }

    /// `uvm_pte_batch_clear_ptes`: clear `entry_count` entries with one memset, never queueing.
    pub fn clear_ptes<S: PushSink>(
        &mut self,
        sink: &mut S,
        first_pte: PhysAddr,
        empty_pte_bits: u64,
        entry_size: u32,
        entry_count: u32,
    ) -> Result<(), PteBatchError> {
        if first_pte.aperture == Aperture::SysNonCoherent {
            return Err(PteBatchError::NonCoherentPte);
        }

        // Stock computes the address first, then flushes, so the clear lands after the queued writes.
        let dst = mmu_gpu_address(sink.mmu(), first_pte);
        self.flush(sink);

        sink.set_flag(PushFlag::CeNextPipelined);
        sink.set_flag(PushFlag::NextMembarNone);
        sink.ce_memset_8(
            dst,
            empty_pte_bits,
            entry_size.wrapping_mul(entry_count) as u64,
        );

        if first_pte.aperture == Aperture::Sys {
            self.membar = Membar::Sys;
        }
        Ok(())
    }

    /// `uvm_pte_batch_end`: flush what is queued, then wait for idle and membar.
    pub fn end<S: PushSink>(&mut self, sink: &mut S) {
        self.flush(sink);
        sink.wfi_membar(self.membar);
    }

    /// `uvm_pte_batch_flush_ptes`.
    fn flush<S: PushSink>(&mut self, sink: &mut S) {
        if self.pte_count == 0 {
            return;
        }
        if self.inlining {
            self.flush_inline(sink);
        } else {
            self.flush_memset(sink);
        }
        self.pte_count = 0;
    }

    /// `uvm_pte_batch_flush_ptes_inline`: one memcopy of the fragment into the page table.
    fn flush_inline<S: PushSink>(&mut self, sink: &mut S) {
        let ptes_size = self.pte_count.wrapping_mul(self.pte_entry_size) as u64;
        debug_assert_ne!(self.pte_count, 0);
        debug_assert!(self.inlining);
        debug_assert_eq!(ptes_size as usize, sink.inline_size());

        self.inlining = false;
        let src = sink.inline_end();
        sink.set_flag(PushFlag::NextMembarNone);
        sink.set_flag(PushFlag::CeNextPipelined);
        let dst = mmu_gpu_address(sink.mmu(), self.pte_first_address);
        sink.ce_memcopy(dst, src, ptes_size);
    }

    /// `uvm_pte_batch_flush_ptes_memset`: one memset per queued PTE.
    fn flush_memset<S: PushSink>(&mut self, sink: &mut S) {
        let count = self.pte_count;
        debug_assert_ne!(count, 0);
        debug_assert!(!self.inlining);

        let mut dst = mmu_gpu_address(sink.mmu(), self.pte_first_address);
        let mut i = 0;
        while i < count as usize {
            sink.set_flag(PushFlag::NextMembarNone);
            sink.set_flag(PushFlag::CeNextPipelined);
            sink.ce_memset_8(dst, self.pte_bits_queue[i], 8);
            dst.address = dst.address.wrapping_add(self.pte_entry_size as u64);
            i += 1;
        }
    }

    /// `pte_batch_begin_inline`: switch the queued PTEs into an inline fragment they are copied into.
    fn inline_begin<S: PushSink>(&mut self, sink: &mut S) {
        debug_assert!(!self.inlining);
        self.inlining = true;
        sink.inline_begin();

        let mut i = 0;
        while i < self.pte_count as usize {
            self.write_consecutive_inline(sink, self.pte_bits_queue[i]);
            i += 1;
        }
    }

    /// `uvm_pte_batch_write_consecutive_inline`: the PTE bits plus the tail zeroed to `entry_size`.
    fn write_consecutive_inline<S: PushSink>(&mut self, sink: &mut S, pte_bits: u64) {
        let extra = (self.pte_entry_size as usize).wrapping_sub(8);
        debug_assert!(extra < self.pte_entry_size as usize);
        debug_assert!(self.inlining);

        let dst = sink.inline_reserve(8);
        let mut i = 0;
        while i < 8 {
            dst[i] = (pte_bits >> (8 * i)) as u8;
            i += 1;
        }
        if extra != 0 {
            for byte in sink.inline_reserve(extra).iter_mut() {
                *byte = 0;
            }
        }
    }

    /// `uvm_pte_batch_write_consecutive`.
    fn write_consecutive<S: PushSink>(&mut self, sink: &mut S, pte_bits: u64) {
        if self.inlining {
            self.write_consecutive_inline(sink, pte_bits);
        } else if let Some(slot) = self.pte_bits_queue.get_mut(self.pte_count as usize) {
            debug_assert!((self.pte_count as usize) < PTE_BATCH_MAX_PTES);
            *slot = pte_bits;
        }
        self.pte_count = self.pte_count.wrapping_add(1);
    }
}

/// `uvm_pte_batch_single_write_ptes` (`uvm_pte_batch.h:88-95`): one `write_ptes` in its own batch.
pub fn single_write_ptes<S: PushSink>(
    sink: &mut S,
    first_pte: PhysAddr,
    pte_bits: &[u64],
    entry_size: u32,
    entry_count: u32,
) -> Result<(), PteBatchError> {
    let mut batch = PteBatch::default();
    batch.begin();
    batch.write_ptes(sink, first_pte, pte_bits, entry_size, entry_count)?;
    batch.end(sink);
    Ok(())
}

/// Whether `entry_size` is one the batch arithmetic can express: at least the 8-byte PTE value, a whole
/// number of source words, and small enough that one entry fits an inline fragment (`max_entries >= 1`).
fn valid_entry_size(entry_size: u32) -> bool {
    entry_size >= 8
        && entry_size.is_multiple_of(8)
        && entry_size as usize <= PUSH_INLINE_DATA_MAX_SIZE
}

/// Copies `dst.len()` bytes of `bits` from word `start`, low byte first. A loop, not `copy_from_slice`,
/// so the kernel object links no `memcpy` (AGENTS.md §1 validation gate).
fn copy_words(dst: &mut [u8], bits: &[u64], start: usize) {
    let mut i = 0;
    while i < dst.len() {
        dst[i] = (bits[start + i / 8] >> (8 * (i % 8))) as u8;
        i += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    extern crate std;
    use std::vec::Vec;

    const FLAT_VIDMEM: u64 = 0x1000_0000;
    const INLINE_VA: u64 = 0x8000_0000;

    /// One push/CE operation, in the order the batch issued it.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Op {
        Flag(PushFlag),
        Memcopy {
            dst: GpuAddress,
            src: GpuAddress,
            size: u64,
        },
        Memset8 {
            dst: GpuAddress,
            value: u64,
            size: u64,
        },
        InlineBegin,
        InlineEnd(GpuAddress),
        Wfi(Membar),
    }

    /// A sink that records the calls and models an inline fragment as a byte buffer.
    struct Recorder {
        ce_phys: bool,
        ops: Vec<Op>,
        inline: Vec<u8>,
    }

    impl Recorder {
        fn new(ce_phys: bool) -> Self {
            Self {
                ce_phys,
                ops: Vec::new(),
                inline: Vec::new(),
            }
        }
    }

    impl PushSink for Recorder {
        fn mmu(&self) -> GpuMmu {
            GpuMmu {
                ce_phys_vidmem_write_supported: self.ce_phys,
                flat_vidmem_va_base: FLAT_VIDMEM,
            }
        }
        fn set_flag(&mut self, flag: PushFlag) {
            self.ops.push(Op::Flag(flag));
        }
        fn ce_memcopy(&mut self, dst: GpuAddress, src: GpuAddress, size: u64) {
            self.ops.push(Op::Memcopy { dst, src, size });
        }
        fn ce_memset_8(&mut self, dst: GpuAddress, value: u64, size: u64) {
            self.ops.push(Op::Memset8 { dst, value, size });
        }
        fn inline_begin(&mut self) {
            self.inline.clear();
            self.ops.push(Op::InlineBegin);
        }
        fn inline_size(&self) -> usize {
            self.inline.len()
        }
        fn inline_reserve(&mut self, size: usize) -> &mut [u8] {
            let start = self.inline.len();
            self.inline.resize(start + size, 0);
            &mut self.inline[start..]
        }
        fn inline_end(&mut self) -> GpuAddress {
            let at = inline_va();
            self.ops.push(Op::InlineEnd(at));
            at
        }
        fn wfi_membar(&mut self, membar: Membar) {
            self.ops.push(Op::Wfi(membar));
        }
    }

    fn vid(at: u64) -> PhysAddr {
        PhysAddr {
            address: at,
            aperture: Aperture::Vid,
        }
    }

    fn gpu(at: u64, aperture: Aperture) -> GpuAddress {
        GpuAddress {
            address: at,
            aperture,
            is_virtual: false,
        }
    }

    /// `uvm_gpu_address_virtual`: aperture `UVM_APERTURE_MAX`, `is_virtual` set.
    fn virtual_at(at: u64) -> GpuAddress {
        GpuAddress {
            address: at,
            aperture: Aperture::Max,
            is_virtual: true,
        }
    }

    fn inline_va() -> GpuAddress {
        virtual_at(INLINE_VA)
    }

    /// The two flags and the memset that one queued PTE flushes as.
    fn push_memset(out: &mut Vec<Op>, dst: GpuAddress, value: u64, size: u64) {
        out.push(Op::Flag(PushFlag::NextMembarNone));
        out.push(Op::Flag(PushFlag::CeNextPipelined));
        out.push(Op::Memset8 { dst, value, size });
    }

    /// The end, the two flags and the memcopy that one inline fragment flushes as.
    fn push_memcopy(out: &mut Vec<Op>, dst: GpuAddress, size: u64) {
        out.push(Op::InlineEnd(inline_va()));
        out.push(Op::Flag(PushFlag::NextMembarNone));
        out.push(Op::Flag(PushFlag::CeNextPipelined));
        out.push(Op::Memcopy {
            dst,
            src: inline_va(),
            size,
        });
    }

    #[test]
    fn four_consecutive_ptes_become_one_memset_each() {
        let mut sink = Recorder::new(true);
        let mut batch = PteBatch::default();
        batch.begin();
        for i in 0..4u64 {
            batch
                .write_pte(&mut sink, vid(0x2000 + i * 8), 0xa000 + i, 8)
                .unwrap();
        }
        batch.end(&mut sink);

        let mut want = Vec::new();
        for i in 0..4u64 {
            push_memset(&mut want, gpu(0x2000 + i * 8, Aperture::Vid), 0xa000 + i, 8);
        }
        want.push(Op::Wfi(Membar::Gpu));
        assert_eq!(sink.ops, want);
    }

    #[test]
    fn a_discontinuous_address_flushes_the_queue() {
        let mut sink = Recorder::new(true);
        let mut batch = PteBatch::default();
        batch.begin();
        batch.write_pte(&mut sink, vid(0x2000), 1, 8).unwrap();
        batch.write_pte(&mut sink, vid(0x4000), 2, 8).unwrap();
        batch.end(&mut sink);

        // 0x2000 is flushed before 0x4000 is adopted; the second flush carries 0x4000.
        let mut want = Vec::new();
        push_memset(&mut want, gpu(0x2000, Aperture::Vid), 1, 8);
        push_memset(&mut want, gpu(0x4000, Aperture::Vid), 2, 8);
        want.push(Op::Wfi(Membar::Gpu));
        assert_eq!(sink.ops, want);
    }

    #[test]
    fn the_fifth_queued_pte_switches_to_inline_data() {
        let mut sink = Recorder::new(true);
        let mut batch = PteBatch::default();
        batch.begin();
        for i in 0..5u64 {
            batch
                .write_pte(&mut sink, vid(0x2000 + i * 8), 0xb000 + i, 8)
                .unwrap();
        }
        assert_eq!(sink.ops, std::vec![Op::InlineBegin]);
        batch.end(&mut sink);

        // One memcopy of 5 x 8 bytes from the fragment into the page table.
        let mut want = std::vec![Op::InlineBegin];
        push_memcopy(&mut want, gpu(0x2000, Aperture::Vid), 40);
        want.push(Op::Wfi(Membar::Gpu));
        assert_eq!(sink.ops, want);

        // Each 8-byte entry holds its PTE bits, low byte first.
        assert_eq!(sink.inline.len(), 40);
        assert_eq!(&sink.inline[..2], &[0x00, 0xb0]);
        assert_eq!(&sink.inline[32..34], &[0x04, 0xb0]);
    }

    #[test]
    fn a_16_byte_entry_zeroes_the_tail_of_each_inline_pte() {
        let mut sink = Recorder::new(true);
        let mut batch = PteBatch::default();
        batch.begin();
        for i in 0..5u64 {
            batch
                .write_pte(&mut sink, vid(0x2000 + i * 16), 0xabcd, 16)
                .unwrap();
        }
        batch.end(&mut sink);

        // Every entry is the 8 PTE bytes then eight zeros, for the four queued and the fifth.
        assert_eq!(sink.inline.len(), 80);
        assert_eq!(&sink.inline[..8], &[0xcd, 0xab, 0, 0, 0, 0, 0, 0]);
        assert_eq!(&sink.inline[8..16], &[0; 8]);
        assert_eq!(&sink.inline[64..66], &[0xcd, 0xab]);
        assert!(sink.inline[66..80].iter().all(|byte| *byte == 0));
    }

    #[test]
    fn sysmem_ptes_promote_the_membar_to_sys() {
        let mut sink = Recorder::new(true);
        let mut batch = PteBatch::default();
        batch.begin();
        batch
            .write_pte(
                &mut sink,
                PhysAddr {
                    address: 0x9000,
                    aperture: Aperture::Sys,
                },
                7,
                8,
            )
            .unwrap();
        batch.end(&mut sink);

        let mut want = Vec::new();
        push_memset(&mut want, gpu(0x9000, Aperture::Sys), 7, 8);
        want.push(Op::Wfi(Membar::Sys));
        assert_eq!(sink.ops, want);
    }

    #[test]
    fn vidmem_ptes_are_virtual_when_the_ce_cannot_write_physically() {
        let mut sink = Recorder::new(false);
        let mut batch = PteBatch::default();
        batch.begin();
        batch.write_pte(&mut sink, vid(0x2000), 1, 8).unwrap();
        batch.end(&mut sink);

        let mut want = Vec::new();
        push_memset(&mut want, virtual_at(FLAT_VIDMEM + 0x2000), 1, 8);
        want.push(Op::Wfi(Membar::Gpu));
        assert_eq!(sink.ops, want);
    }

    #[test]
    fn clear_ptes_is_one_memset_and_leaves_no_queue() {
        let mut sink = Recorder::new(true);
        let mut batch = PteBatch::default();
        batch.begin();
        batch.write_pte(&mut sink, vid(0x2000), 1, 8).unwrap();
        batch.clear_ptes(&mut sink, vid(0x3000), 0, 8, 3).unwrap();
        batch.end(&mut sink);

        let mut want = Vec::new();
        push_memset(&mut want, gpu(0x2000, Aperture::Vid), 1, 8);
        // The clear itself: CE_PIPELINED first, then MEMBAR_NONE, as stock orders them.
        want.push(Op::Flag(PushFlag::CeNextPipelined));
        want.push(Op::Flag(PushFlag::NextMembarNone));
        want.push(Op::Memset8 {
            dst: gpu(0x3000, Aperture::Vid),
            value: 0,
            size: 24,
        });
        want.push(Op::Wfi(Membar::Gpu));
        assert_eq!(sink.ops, want);
    }

    #[test]
    fn write_ptes_splits_a_run_at_the_inline_limit() {
        let mut sink = Recorder::new(true);
        let bits = [0x55u64; 4096];
        single_write_ptes(&mut sink, vid(0x1000), &bits, 8, 4096).unwrap();

        let copys: Vec<u64> = sink
            .ops
            .iter()
            .filter_map(|op| match op {
                Op::Memcopy { size, .. } => Some(*size),
                _ => None,
            })
            .collect();
        // 32,764 / 8 = 4,095 entries per fragment, then the single remaining entry.
        assert_eq!(copys, std::vec![4095 * 8, 8]);
    }

    #[test]
    fn contracts_are_refused_before_anything_is_emitted() {
        let mut sink = Recorder::new(true);
        let mut batch = PteBatch::default();
        batch.begin();

        let noncoherent = PhysAddr {
            address: 0x1000,
            aperture: Aperture::SysNonCoherent,
        };
        assert_eq!(
            batch.write_pte(&mut sink, noncoherent, 1, 8),
            Err(PteBatchError::NonCoherentPte)
        );
        assert_eq!(
            batch.write_ptes(&mut sink, noncoherent, &[1], 8, 1),
            Err(PteBatchError::NonCoherentPte)
        );
        assert_eq!(
            batch.clear_ptes(&mut sink, noncoherent, 0, 8, 1),
            Err(PteBatchError::NonCoherentPte)
        );
        // 0 divides, 4 wraps `extra_size`, 12 is not a whole number of words, 32,768 leaves no room
        // for even one entry in an inline fragment.
        for size in [0, 4, 12, 32768] {
            assert_eq!(
                batch.write_ptes(&mut sink, vid(0x1000), &[1], size, 1),
                Err(PteBatchError::InvalidEntrySize)
            );
            assert_eq!(
                batch.write_pte(&mut sink, vid(0x1000), 1, size),
                Err(PteBatchError::InvalidEntrySize)
            );
        }
        assert_eq!(
            batch.write_ptes(&mut sink, vid(0x1000), &[1], 8, 2),
            Err(PteBatchError::ShortPteBits)
        );
        assert!(sink.ops.is_empty());
    }

    #[test]
    fn a_full_queue_of_large_entries_flushes_instead_of_inlining() {
        let mut sink = Recorder::new(true);
        let mut batch = PteBatch::default();
        batch.begin();
        // Five consecutive 8 KiB entries: the fifth would make the fragment 40 KiB, past the inline
        // limit, so it flushes the four queued entries instead of switching to inline data.
        for i in 0..5u64 {
            batch
                .write_pte(&mut sink, vid(i * 0x2000), 0xc000 + i, 8192)
                .unwrap();
        }
        batch.end(&mut sink);

        assert!(!sink
            .ops
            .iter()
            .any(|op| matches!(op, Op::InlineBegin | Op::Memcopy { .. })));
        let mut want = Vec::new();
        for i in 0..5u64 {
            push_memset(&mut want, gpu(i * 0x2000, Aperture::Vid), 0xc000 + i, 8);
        }
        want.push(Op::Wfi(Membar::Gpu));
        assert_eq!(sink.ops, want);
    }
}
