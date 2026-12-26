//! Tags of compressed video memory on Pascal.
//!
//! The L2 cache compresses a surface whose PTEs have a compressed kind ([`crate::mmu::pascal_kinds`]) and keeps the
//! state of each block in tags. The tags have a backing store in video memory and a cache in the L2 slices. A PTE names
//! the tag line of its 64 KiB in bits 53:36.
//!
//! As in the closed 580.178.04 driver, an allocation gets one line per 64 KiB, all of them in a row, the lowest free
//! ones from line 1 on, and its tags are cleared before it is handed out. Memory that is not mapped with its lines is
//! mapped with the uncompressed kind.

use super::pmu_level::{
    LTC_BASE, LTC_BROADCAST, LTC_COMMAND, LTC_COUNT, LTC_OBJECTS, LTC_SLICES, LTC_SLICE_STATUS,
    LTC_SLICE_STRIDE, LTC_STRIDE,
};
use super::registers::RegisterIo;
use crate::mmu::pascal_kinds::{is_compressed, uncompressed};
use crate::mmu::v2_map::{pte_tag_line, PAGE_64K};
use crate::rmapi::memory::{first_fit, Extent};
use crate::rmapi::slab::{DynVec, RmAlloc};
use crate::rmapi::status;
use nv_rs_abi::NvStatus;

/// The first and the last line that [`CLEAR`] works on.
const CLEAR_FIRST: u32 = LTC_BROADCAST + 0x270;
const CLEAR_LAST: u32 = LTC_BROADCAST + 0x274;
/// The store's address ([`CompressionStore::word`]). Only the PMU firmware can write it.
pub const STORE_BASE: u32 = LTC_BROADCAST + 0x278;
/// Bits 4:0: the LTCs that share the store.
pub const STORE_LTCS: u32 = LTC_BROADCAST + 0x27c;
/// The sizes in the store (`placement::comptag_geometry`).
pub const STORE_GEOMETRY: u32 = LTC_BROADCAST + 0x3f4;

/// Commands of [`LTC_COMMAND`]. Each slice clears the bit in its own status word when it is done.
/// Writes changed tags back to the store.
pub const CLEAN: u32 = 1 << 0;
/// Marks the memory of the lines [`CLEAR_FIRST`] to [`CLEAR_LAST`] as not compressed.
const CLEAR: u32 = 1 << 2;

/// Lines are 18 bits wide in a PTE and in the clear registers.
const LINE_BITS: u64 = 0x3_ffff;

/// Registers of the L2 cache.
pub trait CacheIo: RegisterIo {
    /// Waits until the bits of `mask` read zero in `register`.
    fn wait_clear(&mut self, register: u32, mask: u32) -> Result<(), NvStatus>;
}

/// Writes `word` with the command bit `command` to all L2 slices and waits until each of them has done it.
pub fn run(io: &mut impl CacheIo, word: u32, command: u32) -> Result<(), NvStatus> {
    let count = io.read32(LTC_COUNT)? & 0x1f;
    if count == 0 || count > LTC_OBJECTS {
        return Err(status::INVALID_STATE);
    }
    io.write32(LTC_BROADCAST + LTC_COMMAND, word)?;
    for ltc in 0..count {
        let base = LTC_BASE + ltc * LTC_STRIDE;
        let slices = io.read32(base + LTC_SLICES)? >> 28;
        for slice in 0..slices {
            io.wait_clear(base + LTC_SLICE_STATUS + slice * LTC_SLICE_STRIDE, command)?;
        }
    }
    Ok(())
}

/// Clears the tags of `lines`.
pub fn clear(io: &mut impl CacheIo, lines: Extent) -> Result<(), NvStatus> {
    io.write32(CLEAR_FIRST, (lines.base & LINE_BITS) as u32)?;
    io.write32(CLEAR_LAST, (lines.last & LINE_BITS) as u32)?;
    let word = io.read32(LTC_BROADCAST + LTC_COMMAND)? | CLEAR;
    run(io, word, CLEAR)
}

/// The kind of a mapping of video memory and, for a compressed one, the line of its first page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Surface {
    pub kind: u8,
    line: Option<u32>,
}

impl Surface {
    /// `kind` as it is: for memory without tags and for GPUs without compression.
    pub const fn plain(kind: u8) -> Self {
        Self { kind, line: None }
    }

    pub const fn is_tagged(&self) -> bool {
        self.line.is_some()
    }

    /// The tag bits of the PTE for the page `offset` bytes into the mapping.
    pub const fn pte_bits(&self, offset: u64) -> u64 {
        match self.line {
            Some(line) => pte_tag_line(line + (offset / PAGE_64K) as u32),
            None => 0,
        }
    }
}

/// Physical memory with tags: one line per 64 KiB from `line` on.
#[derive(Clone, Copy)]
struct Run {
    memory: Extent,
    line: u32,
}

impl Run {
    fn lines(&self) -> Extent {
        let base = u64::from(self.line);
        Extent {
            base,
            last: base + (self.memory.last - self.memory.base) / PAGE_64K,
        }
    }

    fn overlaps(&self, memory: Extent) -> bool {
        self.memory.base <= memory.last && memory.base <= self.memory.last
    }
}

/// The tag lines of one GPU and the memory they belong to.
pub struct TagLines<A: RmAlloc> {
    /// Lines with room in the store, line 0 included, which no memory gets.
    lines: u32,
    runs: DynVec<Run, A>,
}

impl<A: RmAlloc> TagLines<A> {
    /// `lines`: the lines of the store ([`crate::mmu::placement::CompressionStore`]).
    pub fn new(lines: u32) -> Self {
        Self {
            lines,
            runs: DynVec::new(),
        }
    }

    /// Hands out no more lines, for tags that can no longer be cleared. Memory that has lines keeps them.
    pub fn close(&mut self) {
        self.lines = 0;
    }

    /// Whether no memory has lines.
    pub fn is_empty(&self) -> bool {
        self.runs.len() == 0
    }

    /// Gives the memory in `extents`, whole 64 KiB pages, tag lines in a row and returns them. `None`: no room for
    /// them. The lines that this memory had before are free either way.
    pub fn allocate(&mut self, extents: &[Extent]) -> Option<Extent> {
        let mut count = 0;
        for &memory in extents {
            self.release(memory);
            let end = memory.last.checked_add(1)?;
            if end <= memory.base
                || !memory.base.is_multiple_of(PAGE_64K)
                || !end.is_multiple_of(PAGE_64K)
            {
                return None;
            }
            count += (end - memory.base) / PAGE_64K;
        }
        let last = u64::from(self.lines.checked_sub(1)?);
        let used = |index: usize| self.runs.as_slice().get(index).map(Run::lines);
        let base = first_fit(1, last, count, 1, &used)?;
        let before = self.runs.len();
        let mut line = base as u32;
        for &memory in extents {
            let run = Run { memory, line };
            line = run.lines().last as u32 + 1;
            if !self.runs.try_push(run) {
                while self.runs.len() > before {
                    self.runs.pop();
                }
                return None;
            }
        }
        Some(Extent {
            base,
            last: base + count - 1,
        })
    }

    /// Takes the lines of `memory` back.
    pub fn release(&mut self, memory: Extent) {
        let mut index = 0;
        while let Some(run) = self.runs.as_slice().get(index) {
            if run.overlaps(memory) {
                let last = self.runs.len() - 1;
                self.runs.as_mut_slice().swap(index, last);
                self.runs.pop();
            } else {
                index += 1;
            }
        }
    }

    /// How to map `memory` with `kind` in pages of `page` bytes. A compressed kind needs the lines of all of it and
    /// pages of 64 KiB or more; the kind without compression is only right for memory that has none. `NOT_SUPPORTED`
    /// for what is neither: such a mapping would show compressed blocks as they are.
    pub fn surface(&self, memory: Extent, kind: u8, page: u64) -> Result<Surface, NvStatus> {
        if !is_compressed(kind) {
            return Ok(Surface::plain(kind));
        }
        let mut runs = self.runs.iter().filter(|run| run.overlaps(memory));
        let Some(run) = runs.next() else {
            return Ok(Surface::plain(uncompressed(kind)));
        };
        if memory.base < run.memory.base
            || memory.last > run.memory.last
            || page < PAGE_64K
            || !memory.base.is_multiple_of(PAGE_64K)
        {
            return Err(status::NOT_SUPPORTED);
        }
        Ok(Surface {
            kind,
            line: Some(run.line + ((memory.base - run.memory.base) / PAGE_64K) as u32),
        })
    }
}

#[cfg(test)]
#[path = "cbc_compbit_tests.rs"]
mod tests;
