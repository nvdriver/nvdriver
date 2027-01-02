//! Live GP100 LTC ECC counters and the volatile nonzero-entry list encoder
//! (`0xc0e1010a`, 520 = 0x208 bytes).
//!
//! 580.178.04 `_nv045001rm` @ 0x48aa80 returns LTC base `0x0014_0000`, stride `0x2000` and
//! `_nv044962rm`/`_nv044954rm` select slices with stride `0x200`. GP100 reports two slices per
//! LTC (`_nv045664rm`/`_nv045662rm`, `0xc0e10101` `sliceCount = 2`). The per-slice registers are:
//!
//! - `0x0014_040c + partition*0x2000 + slice*0x200`: LTC ECC status. `_nv045663rm` @ 0x488390
//!   decodes paired interrupt masks and `_nv044949rm` @ 0x4793b0 tests bit 8 (SBE) and bit 9
//!   (DBE). `_nv044369rm` @ 0x479480 acknowledges those two bits by writing `0x100`/`0x200` back
//!   to the same status address.
//! - `0x0014_051c + partition*0x2000 + slice*0x200`: LTC ECC count. `_nv044954rm` @ 0x486520
//!   reads bits `[7:0]` as SBE and bits `[23:16]` as DBE; `0xff` marks stock's sentinel/new-event
//!   value (`event+0x0c`), which `_nv044627rm` @ 0x477840 and `_nv044630rm` @ 0x4795c0 treat as
//!   one event rather than 255.
//!
//! The poll acknowledges only the two status bits and returns raw sample fields. The accumulator
//! baselines the first sample like the FBPA DRAM path, adds byte deltas, and counts a `0xff`
//! sentinel as one event (resetting its baseline to the sentinel) so repeated polling neither
//! fabricates 255 events nor loses an overflow event. The status event bit is paired with that
//! counted sentinel: a delayed event bit acknowledges the same event instead of adding a second
//! one, while a later event bit with the count still at `0xff` counts a genuine second event. A
//! status event bit that arrives without a count change does not invent a count; counts come from
//! the `+0x51c` fields. Fault-address FIFOs and the latest-address ring remain unwired and fail
//! closed in `nvml_ctrl.rs` (SD-148).

use crate::gpu::bar0_poll::is_pri_fault_word;
use crate::gpu::registers::RegisterIo;
use crate::le;
use crate::rmapi::status;
use nv_rs_abi::NvStatus;

/// LTC instance base, per-partition stride and per-slice stride [D] (`_nv045001rm`,
/// `_nv044962rm`, `_nv044954rm`).
pub const LTC_BASE: u32 = 0x0014_0000;
pub const LTC_STRIDE: u32 = 0x2000;
pub const LTC_SLICE_STRIDE: u32 = 0x200;
/// Per-slice LTC ECC status and count offsets [D].
pub const LTC_ECC_STATUS_OFF: u32 = 0x040c;
pub const LTC_ECC_COUNT_OFF: u32 = 0x051c;
/// Status bits 8 (SBE event) and 9 (DBE event), and the matching acknowledge bits [D].
pub const LTC_ECC_STATUS_SBE: u32 = 1 << 8;
pub const LTC_ECC_STATUS_DBE: u32 = 1 << 9;
pub const LTC_ECC_ACK_SBE: u32 = 0x100;
pub const LTC_ECC_ACK_DBE: u32 = 0x200;
/// Count register byte fields: SBE in bits `[7:0]`, DBE in bits `[23:16]` [D].
pub const LTC_COUNTER_LOW_MASK: u32 = 0x0000_00ff;
pub const LTC_COUNTER_HIGH_MASK: u32 = 0x00ff_0000;
pub const LTC_COUNTER_HIGH_SHIFT: u32 = 16;
/// Stock's sentinel/new-event byte in the count fields [D].
pub const LTC_COUNTER_SENTINEL: u8 = 0xff;
/// GP100 LTC partitions and slices per partition [D].
pub const LTC_MAX_PARTITIONS: usize = 16;
pub const LTC_MAX_SLICES: usize = 2;

/// Raw BAR0 sample of the active GP100 LTC partitions and slices.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gp100LtcEccSnapshot {
    /// Every selected partition/slice read and acknowledged cleanly.
    pub valid: bool,
    /// Bit `2 * partition + slice`: that slice read and acknowledged cleanly.
    pub valid_slice_mask: u32,
    /// Raw SBE byte field (`+0x51c` bits `[7:0]`) per physical partition and slice.
    pub sbe: [[u8; LTC_MAX_SLICES]; LTC_MAX_PARTITIONS],
    /// Raw DBE byte field (`+0x51c` bits `[23:16]`) per physical partition and slice.
    pub dbe: [[u8; LTC_MAX_SLICES]; LTC_MAX_PARTITIONS],
    /// Bit `2 * partition + slice`: status bit 8 was set on that slice.
    pub sbe_event_mask: u32,
    /// Bit `2 * partition + slice`: status bit 9 was set on that slice.
    pub dbe_event_mask: u32,
}

impl Gp100LtcEccSnapshot {
    pub fn zero() -> Self {
        Self {
            valid: false,
            valid_slice_mask: 0,
            // hygiene-allow: black_box (prevent LLVM memset lowering in forbid(unsafe_code) core)
            sbe: [[core::hint::black_box(0u8); LTC_MAX_SLICES]; LTC_MAX_PARTITIONS],
            // hygiene-allow: black_box (prevent LLVM memset lowering in forbid(unsafe_code) core)
            dbe: [[core::hint::black_box(0u8); LTC_MAX_SLICES]; LTC_MAX_PARTITIONS],
            sbe_event_mask: 0,
            dbe_event_mask: 0,
        }
    }
}

/// Polls GP100 LTC ECC status and count registers for the partitions in `partition_mask`
/// (physical partition bits) and slices in `slice_mask` (bits 0 and 1).
///
/// Reads status, reads count, and writes back only the observed bits 8/9 (`0x100`/`0x200`) to
/// the same status address. A bus/PRI-fault word, read error, or acknowledge write error leaves
/// that slice out of [`Gp100LtcEccSnapshot::valid_slice_mask`] and makes `valid` false.
pub fn poll_gp100_ltc_ecc(
    io: &mut impl RegisterIo,
    partition_mask: u16,
    slice_mask: u16,
) -> Gp100LtcEccSnapshot {
    let mut snap = Gp100LtcEccSnapshot::zero();
    let mut requested = 0u32;
    let mut p = 0usize;
    while p < LTC_MAX_PARTITIONS {
        if (partition_mask & (1u16 << p)) == 0 {
            p += 1;
            continue;
        }
        let mut s = 0usize;
        while s < LTC_MAX_SLICES {
            if (slice_mask & (1u16 << s)) == 0 {
                s += 1;
                continue;
            }
            let bit = 1u32 << (p * LTC_MAX_SLICES + s);
            requested |= bit;
            let base = LTC_BASE + (p as u32) * LTC_STRIDE + (s as u32) * LTC_SLICE_STRIDE;
            let status_addr = base + LTC_ECC_STATUS_OFF;
            let Ok(status) = io.read32(status_addr) else {
                s += 1;
                continue;
            };
            if is_pri_fault_word(status) {
                s += 1;
                continue;
            }
            let Ok(count) = io.read32(base + LTC_ECC_COUNT_OFF) else {
                s += 1;
                continue;
            };
            if is_pri_fault_word(count) {
                s += 1;
                continue;
            }
            let ack = status & (LTC_ECC_STATUS_SBE | LTC_ECC_STATUS_DBE);
            if ack != 0 && io.write32(status_addr, ack).is_err() {
                s += 1;
                continue;
            }
            snap.sbe[p][s] = (count & LTC_COUNTER_LOW_MASK) as u8;
            snap.dbe[p][s] = ((count & LTC_COUNTER_HIGH_MASK) >> LTC_COUNTER_HIGH_SHIFT) as u8;
            if (status & LTC_ECC_STATUS_SBE) != 0 {
                snap.sbe_event_mask |= bit;
            }
            if (status & LTC_ECC_STATUS_DBE) != 0 {
                snap.dbe_event_mask |= bit;
            }
            snap.valid_slice_mask |= bit;
            s += 1;
        }
        p += 1;
    }
    snap.valid = requested != 0 && (snap.valid_slice_mask & requested) == requested;
    snap
}

/// Published GP100 per-slice LTC ECC counts and their baselines.
///
/// Mirrors the FBPA DRAM accumulator: the first readable sample of a slice seeds its baseline
/// without publishing pre-existing counts, a `0xff` byte included; later samples add positive
/// byte deltas. A later `0xff` count byte is stock's sentinel/new-event value and adds one event,
/// then becomes the baseline so a persistent sentinel is not counted on every poll. The status
/// event bit is paired with the sentinel: if it arrives on the next sample it acknowledges the
/// event already counted or baselined, and only a further event bit while the count stays at
/// `0xff` adds a genuine second event. A byte below the baseline (clear or wrap) contributes the
/// new byte.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gp100LtcEccAccumulator {
    pub valid: bool,
    pub valid_slice_mask: u32,
    pub sbe: [[u32; LTC_MAX_SLICES]; LTC_MAX_PARTITIONS],
    pub dbe: [[u32; LTC_MAX_SLICES]; LTC_MAX_PARTITIONS],
    pub base_sbe: [[u8; LTC_MAX_SLICES]; LTC_MAX_PARTITIONS],
    pub base_dbe: [[u8; LTC_MAX_SLICES]; LTC_MAX_PARTITIONS],
    pub established_mask: u32,
    /// Expected slices that missed their initial baseline (stock divergence SD-148).
    pub missing_baseline_mask: u32,
    /// Bit `2 * partition + slice`: a sentinel was counted or baselined without its status event
    /// bit, so an event bit on the next sample is the delayed acknowledgement of that event.
    pub sbe_pending_ack_mask: u32,
    pub dbe_pending_ack_mask: u32,
}

impl Gp100LtcEccAccumulator {
    pub const EMPTY: Self = Self {
        valid: false,
        valid_slice_mask: 0,
        sbe: [[0; LTC_MAX_SLICES]; LTC_MAX_PARTITIONS],
        dbe: [[0; LTC_MAX_SLICES]; LTC_MAX_PARTITIONS],
        base_sbe: [[0; LTC_MAX_SLICES]; LTC_MAX_PARTITIONS],
        base_dbe: [[0; LTC_MAX_SLICES]; LTC_MAX_PARTITIONS],
        established_mask: 0,
        missing_baseline_mask: 0,
        sbe_pending_ack_mask: 0,
        dbe_pending_ack_mask: 0,
    };

    pub fn new() -> Self {
        Self {
            valid: false,
            valid_slice_mask: 0,
            // hygiene-allow: black_box (prevent LLVM memset/memcpy lowering in forbid(unsafe_code) core)
            sbe: [[core::hint::black_box(0u32); LTC_MAX_SLICES]; LTC_MAX_PARTITIONS],
            // hygiene-allow: black_box (prevent LLVM memset/memcpy lowering in forbid(unsafe_code) core)
            dbe: [[core::hint::black_box(0u32); LTC_MAX_SLICES]; LTC_MAX_PARTITIONS],
            // hygiene-allow: black_box (prevent LLVM memset/memcpy lowering in forbid(unsafe_code) core)
            base_sbe: [[core::hint::black_box(0u8); LTC_MAX_SLICES]; LTC_MAX_PARTITIONS],
            // hygiene-allow: black_box (prevent LLVM memset/memcpy lowering in forbid(unsafe_code) core)
            base_dbe: [[core::hint::black_box(0u8); LTC_MAX_SLICES]; LTC_MAX_PARTITIONS],
            established_mask: 0,
            missing_baseline_mask: 0,
            sbe_pending_ack_mask: 0,
            dbe_pending_ack_mask: 0,
        }
    }

    fn normalize_expected(expected_slice_mask: u32) -> u32 {
        if expected_slice_mask == 0 {
            u32::MAX
        } else {
            expected_slice_mask
        }
    }

    fn has_all_expected(expected_slice_mask: u32, effective_valid: u32) -> bool {
        effective_valid != 0
            && (expected_slice_mask == 0 || (expected_slice_mask & !effective_valid) == 0)
    }

    /// Clears published counts and baselines on teardown. Not inlined so its zero loops stay
    /// scalar stores in the kernel object rather than merging with the caller's arrays.
    #[inline(never)]
    pub fn clear(&mut self) {
        // hygiene-allow: black_box prevents LLVM from lowering this zero loop to memset
        let zero = core::hint::black_box(0u32);
        // hygiene-allow: black_box prevents LLVM from lowering this zero loop to memset
        let zero_base = core::hint::black_box(0u8);
        let mut p = 0usize;
        while p < LTC_MAX_PARTITIONS {
            let mut s = 0usize;
            while s < LTC_MAX_SLICES {
                self.sbe[p][s] = zero;
                self.dbe[p][s] = zero;
                self.base_sbe[p][s] = zero_base;
                self.base_dbe[p][s] = zero_base;
                s += 1;
            }
            p += 1;
        }
        self.valid_slice_mask = 0;
        self.established_mask = 0;
        self.missing_baseline_mask = 0;
        self.sbe_pending_ack_mask = 0;
        self.dbe_pending_ack_mask = 0;
        self.valid = false;
    }

    /// Prunes established slices and counts outside `expected_slice_mask` when the active
    /// partition mask narrows, then recomputes `valid`.
    pub fn reconcile_expected_mask(&mut self, expected_slice_mask: u32) {
        if expected_slice_mask == 0 {
            return;
        }
        self.established_mask &= expected_slice_mask;
        self.missing_baseline_mask &= expected_slice_mask;
        self.valid_slice_mask &= expected_slice_mask;
        self.sbe_pending_ack_mask &= expected_slice_mask;
        self.dbe_pending_ack_mask &= expected_slice_mask;
        let mut p = 0usize;
        while p < LTC_MAX_PARTITIONS {
            let mut s = 0usize;
            while s < LTC_MAX_SLICES {
                let bit = 1u32 << (p * LTC_MAX_SLICES + s);
                if (expected_slice_mask & bit) == 0 {
                    self.sbe[p][s] = 0;
                    self.dbe[p][s] = 0;
                    self.base_sbe[p][s] = 0;
                    self.base_dbe[p][s] = 0;
                }
                s += 1;
            }
            p += 1;
        }
        self.valid = self.missing_baseline_mask == 0
            && Self::has_all_expected(expected_slice_mask, self.valid_slice_mask);
    }

    /// Applies one raw poll sample. Slices outside `snap.valid_slice_mask` or outside
    /// `expected_slice_mask` keep their last published counts and baselines; `valid` requires
    /// every expected slice to be readable in this sample.
    pub fn update_from_snapshot(&mut self, snap: &Gp100LtcEccSnapshot, expected_slice_mask: u32) {
        let expected = Self::normalize_expected(expected_slice_mask);
        self.reconcile_expected_mask(expected);
        let effective_valid = snap.valid_slice_mask & expected;
        // A later byte cannot distinguish pre-existing counts from events during the gap.
        self.missing_baseline_mask |= expected & !self.established_mask & !effective_valid;
        let mut p = 0usize;
        while p < LTC_MAX_PARTITIONS {
            let mut s = 0usize;
            while s < LTC_MAX_SLICES {
                let bit = 1u32 << (p * LTC_MAX_SLICES + s);
                if (effective_valid & bit) != 0 {
                    let established = (self.established_mask & bit) != 0;
                    let sbe = self.sbe[p][s];
                    let base_sbe = &mut self.base_sbe[p][s];
                    let mut sbe_pending_ack = (self.sbe_pending_ack_mask & bit) != 0;
                    self.sbe[p][s] = update_ltc_counter(
                        sbe,
                        base_sbe,
                        &mut sbe_pending_ack,
                        established,
                        snap.sbe[p][s],
                        (snap.sbe_event_mask & bit) != 0,
                    );
                    if sbe_pending_ack {
                        self.sbe_pending_ack_mask |= bit;
                    } else {
                        self.sbe_pending_ack_mask &= !bit;
                    }
                    let dbe = self.dbe[p][s];
                    let base_dbe = &mut self.base_dbe[p][s];
                    let mut dbe_pending_ack = (self.dbe_pending_ack_mask & bit) != 0;
                    self.dbe[p][s] = update_ltc_counter(
                        dbe,
                        base_dbe,
                        &mut dbe_pending_ack,
                        established,
                        snap.dbe[p][s],
                        (snap.dbe_event_mask & bit) != 0,
                    );
                    if dbe_pending_ack {
                        self.dbe_pending_ack_mask |= bit;
                    } else {
                        self.dbe_pending_ack_mask &= !bit;
                    }
                    self.established_mask |= bit;
                }
                s += 1;
            }
            p += 1;
        }
        self.valid_slice_mask = effective_valid;
        self.valid = self.missing_baseline_mask == 0
            && Self::has_all_expected(expected, effective_valid)
            && ((self.established_mask & expected) & !effective_valid) == 0;
    }

    /// Copies published counts and baselines from `src` for the expected slices, without
    /// `memcpy`, mirroring `rmapi::gpu::LiveEccState::copy_outputs_from`.
    pub fn copy_outputs_from(&mut self, src: &Self, expected_slice_mask: u32) {
        let expected = Self::normalize_expected(expected_slice_mask);
        self.reconcile_expected_mask(expected);
        self.missing_baseline_mask = src.missing_baseline_mask & expected;
        let effective_valid = src.valid_slice_mask & expected;
        let copy_mask = (src.valid_slice_mask | src.established_mask) & expected;
        let mut p = 0usize;
        while p < LTC_MAX_PARTITIONS {
            let mut s = 0usize;
            while s < LTC_MAX_SLICES {
                let bit = 1u32 << (p * LTC_MAX_SLICES + s);
                if (copy_mask & bit) != 0 {
                    self.sbe[p][s] = src.sbe[p][s];
                    self.dbe[p][s] = src.dbe[p][s];
                    if (src.established_mask & bit) != 0 {
                        self.base_sbe[p][s] = src.base_sbe[p][s];
                        self.base_dbe[p][s] = src.base_dbe[p][s];
                        self.established_mask |= bit;
                    } else {
                        self.established_mask &= !bit;
                    }
                    if (src.sbe_pending_ack_mask & bit) != 0 {
                        self.sbe_pending_ack_mask |= bit;
                    } else {
                        self.sbe_pending_ack_mask &= !bit;
                    }
                    if (src.dbe_pending_ack_mask & bit) != 0 {
                        self.dbe_pending_ack_mask |= bit;
                    } else {
                        self.dbe_pending_ack_mask &= !bit;
                    }
                } else {
                    self.established_mask &= !bit;
                    self.sbe_pending_ack_mask &= !bit;
                    self.dbe_pending_ack_mask &= !bit;
                }
                s += 1;
            }
            p += 1;
        }
        self.valid_slice_mask = effective_valid;
        self.valid = src.valid
            && Self::has_all_expected(expected, effective_valid)
            && ((self.established_mask & expected) & !effective_valid) == 0;
    }
}

impl Default for Gp100LtcEccAccumulator {
    fn default() -> Self {
        Self::new()
    }
}

fn update_ltc_counter(
    mut count: u32,
    base: &mut u8,
    pending_ack: &mut bool,
    established: bool,
    raw: u8,
    event: bool,
) -> u32 {
    if !established {
        // Baseline only, the sentinel included: its event predates the baseline, so a status event
        // bit still owed for it must not count on the next sample either.
        *base = raw;
        *pending_ack = raw == LTC_COUNTER_SENTINEL && !event;
        return count;
    }
    if raw == LTC_COUNTER_SENTINEL {
        if *base != LTC_COUNTER_SENTINEL {
            // First sample of the sentinel event: count it once and remember whether its
            // status event bit is still owed as a delayed acknowledgement.
            count = count.saturating_add(1);
            *pending_ack = !event;
        } else {
            // A status bit while the count stays at 0xff is a genuine second event, unless it is
            // the delayed acknowledgement of the sentinel first seen on the previous sample. That
            // acknowledgement must show on the very next sample, so the owed state ends here
            // either way.
            if event && !*pending_ack {
                count = count.saturating_add(1);
            }
            *pending_ack = false;
        }
        *base = LTC_COUNTER_SENTINEL;
    } else if raw >= *base {
        count = count.saturating_add(u32::from(raw - *base));
        *base = raw;
        *pending_ack = false;
    } else {
        count = count.saturating_add(u32::from(raw));
        *base = raw;
        *pending_ack = false;
    }
    count
}

/// Expands an active FBPA subpartition mask (`i * 2 + s`) into the expected LTC slice mask
/// (`2 * partition + slice`): each active partition expects both of its LTC slices. `0` means
/// no mask was known and yields all slices expected, matching the FBPA path's `u32::MAX`.
pub fn ltc_slice_mask_from_subp_mask(subp_mask: u32) -> u32 {
    if subp_mask == 0 {
        return u32::MAX;
    }
    let mut slices = 0u32;
    let mut p = 0usize;
    while p < LTC_MAX_PARTITIONS {
        if (subp_mask & (0b11u32 << (p * 2))) != 0 {
            slices |= 0b11u32 << (p * 2);
        }
        p += 1;
    }
    slices
}

/// Total reply size expected by `0xc0e1010a`.
pub const LIST_BYTES: usize = 520;
/// Offset of the first entry.
pub const ENTRY_BASE: usize = 4;
/// Size of one `(partition, slice, sbe, dbe)` entry.
pub const ENTRY_BYTES: usize = 16;
/// Largest number of entries the reply holds.
pub const MAX_ENTRIES: usize = 32;
/// Status word when entries beyond [`MAX_ENTRIES`] exist.
pub const OVERFLOW_FLAG: u32 = 2;
/// Offset of the returned entry count.
pub const COUNT_OFFSET: usize = 0x204;

/// One nonzero LTC slice ECC counter pair.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Entry {
    pub partition: u32,
    pub slice: u32,
    pub sbe: u32,
    pub dbe: u32,
}

/// Writes a stock-shaped volatile LTC ECC list when live LTC state is available and valid.
///
/// Stock 580.178.04 `_nv045005rm` @ 0x486080 zeroes the 520-byte reply, writes `params[0] = 0`,
/// appends up to 32 entries at `params + 4 + 16 * count` with four little-endian u32 fields
/// `(partition, slice, sbe, dbe)`, sets `params[0] = 2` when more entries exist, and writes the
/// entry count at `params[0x204]`. `_nv045004rm` returns `NV_ERR_NOT_SUPPORTED` for non-GP100
/// Pascal. With `valid == false`, returns [`status::NOT_SUPPORTED`] and leaves `params`
/// untouched so an unwired runtime cannot fabricate an empty error list.
pub fn encode_volatile_ltc_list<I>(valid: bool, entries: I, params: &mut [u8]) -> NvStatus
where
    I: IntoIterator<Item = Entry>,
{
    if params.len() < LIST_BYTES {
        return status::INVALID_PARAM_STRUCT;
    }
    if !valid {
        return status::NOT_SUPPORTED;
    }
    le::idx::zero(&mut params[..LIST_BYTES]);
    let mut count = 0usize;
    let mut overflow = false;
    for entry in entries {
        if count < MAX_ENTRIES {
            let base = ENTRY_BASE + count * ENTRY_BYTES;
            le::idx::put_u32(params, base, entry.partition);
            le::idx::put_u32(params, base + 4, entry.slice);
            le::idx::put_u32(params, base + 8, entry.sbe);
            le::idx::put_u32(params, base + 12, entry.dbe);
            count += 1;
        } else {
            overflow = true;
            break;
        }
    }
    le::idx::put_u32(params, 0, if overflow { OVERFLOW_FLAG } else { 0 });
    le::idx::put_u32(params, COUNT_OFFSET, count as u32);
    status::OK
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;
    use crate::gpu::registers::RegisterIo;
    use std::vec;
    use std::vec::Vec;

    struct FakeLtcIo {
        words: Vec<(u32, u32)>,
        ack_writes: Vec<(u32, u32)>,
        fail_read: Option<u32>,
        fail_write: Option<u32>,
    }

    impl FakeLtcIo {
        fn new() -> Self {
            Self {
                words: Vec::new(),
                ack_writes: Vec::new(),
                fail_read: None,
                fail_write: None,
            }
        }

        fn with_word(mut self, addr: u32, value: u32) -> Self {
            self.words.push((addr, value));
            self
        }

        fn word(&self, addr: u32) -> u32 {
            self.words
                .iter()
                .find(|(at, _)| *at == addr)
                .map_or(0, |(_, value)| *value)
        }
    }

    impl RegisterIo for FakeLtcIo {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            if self.fail_read == Some(offset) {
                return Err(NvStatus(0x51));
            }
            Ok(self.word(offset))
        }

        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            if self.fail_write == Some(offset) {
                return Err(NvStatus(0x51));
            }
            self.ack_writes.push((offset, value));
            Ok(())
        }
    }

    fn ltc_addr(partition: u32, slice: u32, offset: u32) -> u32 {
        LTC_BASE + partition * LTC_STRIDE + slice * LTC_SLICE_STRIDE + offset
    }

    #[test]
    fn poll_reads_partition_and_slice_strides_and_acks_only_bits_8_and_9() {
        let mut io = FakeLtcIo::new()
            .with_word(
                ltc_addr(0, 0, LTC_ECC_STATUS_OFF),
                LTC_ECC_STATUS_SBE | (1 << 2),
            )
            .with_word(ltc_addr(0, 0, LTC_ECC_COUNT_OFF), 0x0000_0007)
            .with_word(ltc_addr(0, 1, LTC_ECC_STATUS_OFF), LTC_ECC_STATUS_DBE)
            .with_word(ltc_addr(0, 1, LTC_ECC_COUNT_OFF), 0x0003_0005)
            .with_word(ltc_addr(2, 1, LTC_ECC_COUNT_OFF), 0x00ff_00ff);
        let snap = poll_gp100_ltc_ecc(&mut io, 0b0101, 0x3);
        assert!(snap.valid);
        assert_eq!(snap.valid_slice_mask, 0x33);
        assert_eq!(snap.sbe[0][0], 7);
        assert_eq!(snap.dbe[0][0], 0);
        assert_eq!(snap.sbe[0][1], 5);
        assert_eq!(snap.dbe[0][1], 3);
        assert_eq!(snap.sbe[2][0], 0);
        assert_eq!(snap.dbe[2][0], 0);
        assert_eq!(snap.sbe[2][1], LTC_COUNTER_SENTINEL);
        assert_eq!(snap.dbe[2][1], LTC_COUNTER_SENTINEL);
        assert_eq!(snap.sbe_event_mask, 1);
        assert_eq!(snap.dbe_event_mask, 1 << 1);
        assert_eq!(
            io.ack_writes,
            vec![
                (ltc_addr(0, 0, LTC_ECC_STATUS_OFF), LTC_ECC_ACK_SBE),
                (ltc_addr(0, 1, LTC_ECC_STATUS_OFF), LTC_ECC_ACK_DBE),
            ]
        );
    }

    #[test]
    fn poll_fails_closed_on_pri_fault_read_and_ack_failure() {
        let mut io = FakeLtcIo::new()
            .with_word(ltc_addr(0, 0, LTC_ECC_STATUS_OFF), 0xbad0_0001)
            .with_word(ltc_addr(0, 1, LTC_ECC_STATUS_OFF), LTC_ECC_STATUS_SBE)
            .with_word(ltc_addr(0, 1, LTC_ECC_COUNT_OFF), 0xffff_ffff)
            .with_word(ltc_addr(1, 0, LTC_ECC_STATUS_OFF), LTC_ECC_STATUS_SBE)
            .with_word(ltc_addr(1, 1, LTC_ECC_COUNT_OFF), 0x0002_0004);
        io.fail_write = Some(ltc_addr(1, 0, LTC_ECC_STATUS_OFF));
        let snap = poll_gp100_ltc_ecc(&mut io, 0b11, 0x3);
        assert!(!snap.valid);
        assert_eq!(snap.valid_slice_mask, 1 << 3);
        assert_eq!(snap.sbe[1][1], 4);
        assert_eq!(snap.dbe[1][1], 2);
        assert!(io.ack_writes.is_empty());

        io.fail_read = Some(ltc_addr(1, 1, LTC_ECC_COUNT_OFF));
        let snap = poll_gp100_ltc_ecc(&mut io, 0b11, 0x3);
        assert!(!snap.valid);
        assert_eq!(snap.valid_slice_mask, 0);
    }

    #[test]
    fn accumulator_baselines_deltas_sentinel_and_clear() {
        let mut acc = Gp100LtcEccAccumulator::new();
        let mut snap = Gp100LtcEccSnapshot::zero();
        snap.valid = true;
        snap.valid_slice_mask = 0x3;
        snap.sbe[0][0] = 10;
        snap.dbe[0][0] = 0;
        acc.update_from_snapshot(&snap, 0x3);
        assert!(acc.valid);
        assert_eq!(acc.sbe[0][0], 0);
        assert_eq!(acc.base_sbe[0][0], 10);
        assert_eq!(acc.established_mask, 0x3);

        snap.sbe[0][0] = 13;
        snap.dbe[0][0] = 2;
        acc.update_from_snapshot(&snap, 0x3);
        assert_eq!(acc.sbe[0][0], 3);
        assert_eq!(acc.dbe[0][0], 2);

        snap.sbe[0][0] = LTC_COUNTER_SENTINEL;
        snap.sbe_event_mask = 0x1;
        snap.dbe[0][0] = 1;
        acc.update_from_snapshot(&snap, 0x3);
        assert_eq!(acc.sbe[0][0], 4);
        assert_eq!(acc.dbe[0][0], 3);
        assert_eq!(acc.base_sbe[0][0], LTC_COUNTER_SENTINEL);

        snap.sbe_event_mask = 0;
        snap.dbe[0][0] = 3;
        acc.update_from_snapshot(&snap, 0x3);
        assert_eq!(acc.sbe[0][0], 4);
        assert_eq!(acc.dbe[0][0], 5);

        snap.sbe[0][0] = 4;
        acc.update_from_snapshot(&snap, 0x3);
        assert_eq!(acc.sbe[0][0], 8);

        acc.clear();
        assert!(!acc.valid);
        assert_eq!(acc.valid_slice_mask, 0);
        assert_eq!(acc.established_mask, 0);
        assert_eq!(acc.sbe[0][0], 0);
        assert_eq!(acc.dbe[0][0], 0);
        assert_eq!(acc.base_sbe[0][0], 0);
        assert_eq!(acc.base_dbe[0][0], 0);
    }

    #[test]
    fn accumulator_pairs_delayed_sentinel_ack_and_counts_second_event() {
        let mut acc = Gp100LtcEccAccumulator::new();
        let mut snap = Gp100LtcEccSnapshot::zero();
        snap.valid = true;
        snap.valid_slice_mask = 0x3;
        snap.sbe[0][0] = 10;
        snap.dbe[0][0] = 4;
        acc.update_from_snapshot(&snap, 0x3);
        assert_eq!(acc.sbe[0][0], 0);
        assert_eq!(acc.dbe[0][0], 0);

        // Event timing 1: the count sentinel is polled before its status event bit.
        snap.sbe[0][0] = LTC_COUNTER_SENTINEL;
        snap.dbe[0][0] = 5;
        snap.sbe_event_mask = 0;
        snap.dbe_event_mask = 0;
        acc.update_from_snapshot(&snap, 0x3);
        assert_eq!(acc.sbe[0][0], 1);
        assert_eq!(acc.dbe[0][0], 1);
        assert_ne!(acc.sbe_pending_ack_mask & 1, 0);

        // The delayed event bit acknowledges the sentinel event already counted.
        snap.sbe_event_mask = 0x1;
        acc.update_from_snapshot(&snap, 0x3);
        assert_eq!(acc.sbe[0][0], 1);
        assert_eq!(acc.sbe_pending_ack_mask & 1, 0);

        // A genuine second event while the count stays at 0xff adds one more.
        acc.update_from_snapshot(&snap, 0x3);
        assert_eq!(acc.sbe[0][0], 2);

        // Event timing 2: the status event bit and sentinel are sampled together, then a
        // second event arrives with the count still at 0xff.
        snap.sbe_event_mask = 0;
        snap.sbe[0][0] = 0x20;
        acc.update_from_snapshot(&snap, 0x3);
        assert_eq!(acc.sbe[0][0], 2 + 0x20);
        snap.sbe[0][0] = LTC_COUNTER_SENTINEL;
        snap.sbe_event_mask = 0x1;
        acc.update_from_snapshot(&snap, 0x3);
        assert_eq!(acc.sbe[0][0], 2 + 0x20 + 1);
        assert_eq!(acc.sbe_pending_ack_mask & 1, 0);
        acc.update_from_snapshot(&snap, 0x3);
        assert_eq!(acc.sbe[0][0], 2 + 0x20 + 2);

        // DBE uses the same delayed-acknowledgement pairing.
        snap.sbe_event_mask = 0;
        snap.dbe[0][0] = LTC_COUNTER_SENTINEL;
        snap.dbe_event_mask = 0;
        acc.update_from_snapshot(&snap, 0x3);
        assert_eq!(acc.dbe[0][0], 2);
        assert_ne!(acc.dbe_pending_ack_mask & 1, 0);
        snap.dbe_event_mask = 0x1;
        acc.update_from_snapshot(&snap, 0x3);
        assert_eq!(acc.dbe[0][0], 2);
        assert_eq!(acc.dbe_pending_ack_mask & 1, 0);
        acc.update_from_snapshot(&snap, 0x3);
        assert_eq!(acc.dbe[0][0], 3);
    }

    #[test]
    fn accumulator_baselines_initial_sentinel_with_event_bit() {
        let mut acc = Gp100LtcEccAccumulator::new();
        let mut snap = Gp100LtcEccSnapshot::zero();
        snap.valid = true;
        snap.valid_slice_mask = 0x3;
        snap.sbe[0][0] = LTC_COUNTER_SENTINEL;
        snap.dbe[0][0] = LTC_COUNTER_SENTINEL;
        snap.sbe_event_mask = 0x1;
        snap.dbe_event_mask = 0x1;
        acc.update_from_snapshot(&snap, 0x3);
        assert!(acc.valid);
        assert_eq!((acc.sbe[0][0], acc.dbe[0][0]), (0, 0));
        assert_eq!(acc.base_sbe[0][0], LTC_COUNTER_SENTINEL);
        assert_eq!(acc.base_dbe[0][0], LTC_COUNTER_SENTINEL);
        assert_eq!((acc.sbe_pending_ack_mask, acc.dbe_pending_ack_mask), (0, 0));

        // A later event bit with the count still at 0xff is a new event.
        acc.update_from_snapshot(&snap, 0x3);
        assert_eq!((acc.sbe[0][0], acc.dbe[0][0]), (1, 1));
    }

    #[test]
    fn accumulator_baselines_initial_sentinel_with_delayed_event_bit() {
        let mut acc = Gp100LtcEccAccumulator::new();
        let mut snap = Gp100LtcEccSnapshot::zero();
        snap.valid = true;
        snap.valid_slice_mask = 0x3;
        snap.sbe[0][0] = LTC_COUNTER_SENTINEL;
        snap.dbe[0][0] = LTC_COUNTER_SENTINEL;
        acc.update_from_snapshot(&snap, 0x3);
        assert_eq!((acc.sbe[0][0], acc.dbe[0][0]), (0, 0));
        assert_eq!((acc.sbe_pending_ack_mask, acc.dbe_pending_ack_mask), (1, 1));

        // The delayed event bit belongs to the baselined sentinel.
        snap.sbe_event_mask = 0x1;
        snap.dbe_event_mask = 0x1;
        acc.update_from_snapshot(&snap, 0x3);
        assert_eq!((acc.sbe[0][0], acc.dbe[0][0]), (0, 0));
        assert_eq!((acc.sbe_pending_ack_mask, acc.dbe_pending_ack_mask), (0, 0));

        // A later event bit with the count still at 0xff is a new event.
        acc.update_from_snapshot(&snap, 0x3);
        assert_eq!((acc.sbe[0][0], acc.dbe[0][0]), (1, 1));
    }

    #[test]
    fn accumulator_expires_owed_sentinel_ack_that_never_arrives() {
        let mut acc = Gp100LtcEccAccumulator::new();
        let mut snap = Gp100LtcEccSnapshot::zero();
        snap.valid = true;
        snap.valid_slice_mask = 0x3;
        acc.update_from_snapshot(&snap, 0x3);

        // Sentinel sampled without its status bit: counted once, acknowledgement owed.
        snap.sbe[0][0] = LTC_COUNTER_SENTINEL;
        acc.update_from_snapshot(&snap, 0x3);
        assert_eq!(acc.sbe[0][0], 1);
        assert_ne!(acc.sbe_pending_ack_mask & 1, 0);

        // The next sample has no status bit, so the owed acknowledgement is dropped.
        acc.update_from_snapshot(&snap, 0x3);
        assert_eq!(acc.sbe[0][0], 1);
        assert_eq!(acc.sbe_pending_ack_mask & 1, 0);

        // A genuine event bit with the count still at 0xff counts a second event.
        snap.sbe_event_mask = 0x1;
        acc.update_from_snapshot(&snap, 0x3);
        assert_eq!(acc.sbe[0][0], 2);
    }

    #[test]
    fn accumulator_fails_closed_on_incomplete_poll_and_keeps_baseline() {
        let mut acc = Gp100LtcEccAccumulator::new();
        let mut snap = Gp100LtcEccSnapshot::zero();
        snap.valid_slice_mask = 0x3;
        snap.sbe[0][0] = 100;
        snap.sbe[0][1] = 200;
        acc.update_from_snapshot(&snap, 0x0f);
        assert!(!acc.valid);
        assert_eq!(acc.established_mask, 0x3);
        assert_eq!(acc.base_sbe[0][0], 100);

        snap.valid_slice_mask = 0x0f;
        snap.sbe[0][0] = 105;
        snap.sbe[1][0] = 77;
        snap.dbe[1][1] = LTC_COUNTER_SENTINEL;
        snap.dbe_event_mask = 0x08;
        acc.update_from_snapshot(&snap, 0x0f);
        assert!(!acc.valid);
        assert_eq!(acc.sbe[0][0], 5);
        assert_eq!(acc.base_sbe[1][0], 77);

        snap.dbe_event_mask = 0;
        acc.update_from_snapshot(&snap, 0x0f);
        assert!(!acc.valid);
        let mut copy = Gp100LtcEccAccumulator::new();
        copy.copy_outputs_from(&acc, 0x0f);
        copy.reconcile_expected_mask(0x0f);
        assert!(!copy.valid);
        copy.reconcile_expected_mask(0x3);
        assert!(copy.valid);
        copy.clear();
        copy.update_from_snapshot(&snap, 0x0f);
        assert!(copy.valid);

        snap.valid_slice_mask = 0x3;
        snap.sbe[0][0] = 106;
        acc.update_from_snapshot(&snap, 0x0f);
        assert!(!acc.valid);
        assert_eq!(acc.sbe[0][0], 6);
        assert_eq!(acc.sbe[1][0], 0);
        assert_eq!(acc.base_sbe[1][0], 77);
    }

    #[test]
    fn accumulator_reconciles_narrowing_mask_and_copies_outputs() {
        let mut acc = Gp100LtcEccAccumulator::new();
        let mut snap = Gp100LtcEccSnapshot::zero();
        snap.valid_slice_mask = 0x0f;
        snap.sbe[0][0] = 10;
        snap.sbe[1][1] = 20;
        acc.update_from_snapshot(&snap, 0x0f);
        assert!(acc.valid);
        snap.sbe[0][0] = 12;
        snap.sbe[1][1] = 25;
        acc.update_from_snapshot(&snap, 0x0f);
        assert_eq!(acc.sbe[0][0], 2);
        assert_eq!(acc.sbe[1][1], 5);

        acc.reconcile_expected_mask(0x3);
        assert_eq!(acc.established_mask, 0x3);
        assert_eq!(acc.valid_slice_mask, 0x3);
        assert_eq!(acc.sbe[1][1], 0);
        assert_eq!(acc.base_sbe[1][1], 0);
        assert!(acc.valid);

        let mut copy = Gp100LtcEccAccumulator::new();
        copy.copy_outputs_from(&acc, 0x3);
        assert!(copy.valid);
        assert_eq!(copy.sbe[0][0], 2);
        assert_eq!(copy.base_sbe[0][0], 12);
        assert_eq!(copy.established_mask, 0x3);
        assert_eq!(copy.sbe[1][1], 0);
    }

    #[test]
    fn slice_mask_expansion_requires_both_slices_of_active_partitions() {
        assert_eq!(ltc_slice_mask_from_subp_mask(0), u32::MAX);
        assert_eq!(ltc_slice_mask_from_subp_mask(0xf3), 0xf3);
        assert_eq!(ltc_slice_mask_from_subp_mask(0x7f), 0xff);
        assert_eq!(ltc_slice_mask_from_subp_mask(u32::MAX), u32::MAX);
    }

    #[test]
    fn valid_empty_list_is_zeroed_ok() {
        let mut params = [0xa5u8; LIST_BYTES];
        assert_eq!(
            encode_volatile_ltc_list(true, core::iter::empty(), &mut params),
            status::OK
        );
        assert!(params.iter().all(|&byte| byte == 0));
    }

    #[test]
    fn entries_are_little_endian_u32_quadruples() {
        let entries = [
            Entry {
                partition: 1,
                slice: 0,
                sbe: 7,
                dbe: 0,
            },
            Entry {
                partition: 2,
                slice: 1,
                sbe: 0,
                dbe: 3,
            },
        ];
        let mut params = [0u8; LIST_BYTES];
        assert_eq!(
            encode_volatile_ltc_list(true, entries.iter().copied(), &mut params),
            status::OK
        );
        assert_eq!(params[0..4], 0u32.to_le_bytes());
        assert_eq!(params[4..8], 1u32.to_le_bytes());
        assert_eq!(params[8..12], 0u32.to_le_bytes());
        assert_eq!(params[12..16], 7u32.to_le_bytes());
        assert_eq!(params[16..20], 0u32.to_le_bytes());
        assert_eq!(params[20..24], 2u32.to_le_bytes());
        assert_eq!(params[24..28], 1u32.to_le_bytes());
        assert_eq!(params[28..32], 0u32.to_le_bytes());
        assert_eq!(params[32..36], 3u32.to_le_bytes());
        assert_eq!(params[COUNT_OFFSET..COUNT_OFFSET + 4], 2u32.to_le_bytes());
        assert!(params[36..COUNT_OFFSET].iter().all(|&byte| byte == 0));
    }

    #[test]
    fn caps_at_32_entries_and_sets_overflow_flag() {
        let entries: Vec<Entry> = (0..33)
            .map(|index| Entry {
                partition: index,
                slice: 0,
                sbe: index + 1,
                dbe: 0,
            })
            .collect();
        let mut params = [0u8; LIST_BYTES];
        assert_eq!(
            encode_volatile_ltc_list(true, entries.iter().copied(), &mut params),
            status::OK
        );
        assert_eq!(params[0..4], OVERFLOW_FLAG.to_le_bytes());
        assert_eq!(params[COUNT_OFFSET..COUNT_OFFSET + 4], 32u32.to_le_bytes());
        let last = ENTRY_BASE + 31 * ENTRY_BYTES;
        assert_eq!(params[last..last + 4], 31u32.to_le_bytes());
        assert_eq!(params[last + 8..last + 12], 32u32.to_le_bytes());
    }

    #[test]
    fn invalid_or_short_buffers_do_not_fabricate_or_modify() {
        let entries = [Entry {
            partition: 1,
            slice: 0,
            sbe: 1,
            dbe: 0,
        }];
        let mut params = [0xa5u8; LIST_BYTES];
        assert_eq!(
            encode_volatile_ltc_list(false, entries.iter().copied(), &mut params),
            status::NOT_SUPPORTED
        );
        assert!(params.iter().all(|&byte| byte == 0xa5));

        let mut short = [0x5au8; LIST_BYTES - 1];
        assert_eq!(
            encode_volatile_ltc_list(true, entries.iter().copied(), &mut short),
            status::INVALID_PARAM_STRUCT
        );
        assert!(short.iter().all(|&byte| byte == 0x5a));
    }
}
