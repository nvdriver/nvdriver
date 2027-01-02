//! Page tables of the address space that the PMU of a GM107 uses, as 580.178.04 makes them.
//!
//! A GM107 has 128 KiB big pages and two levels of tables. The space of the PMU (`_nv052643rm`)
//! is 512 MiB long and starts at the big page size times 1024, which is what one entry of the
//! root covers. The driver puts the program, the super surface and its buffers one after the
//! other at the start, so entry 1 of the root and one table of 4 KiB pages are enough.
//!
//! The order is: fill the root and the table with zeros, write [`Tables::root_entry`], then for
//! each mapping write its entries and send the TLB invalidate of the space
//! (`mmu_v1::encode_tlb_invalidate_mmio`).
//!
//! The table can be smaller than what the entry covers. NVIDIA's open source
//! (`_gmmuWalkCBLevelAlloc`) halves it as often as the mapping allows, at most three times.
use super::legacy_hal::chip::ChipId;
use super::legacy_hal::mmu_v1::{
    encode_inst_pdb, plain_page_entry, small_table_entry, InstBlkPdbV1, PdeAperture, PdeSize,
    PteAperture,
};
use super::pmu_bar2::{Memory, VA_EXTENT};

const PAGE: u64 = 0x1000;
/// The first address of the space: 128 KiB * 1024.
pub const START: u64 = 0x800_0000;
pub const LIMIT: u64 = START + VA_EXTENT - 1;
/// The root takes one page. Only its entries 0 to 4 are in the space.
pub const ROOT_BYTES: u64 = PAGE;
/// The 4 KiB pages that one entry of the root covers.
const FULL_TABLE: u64 = START / PAGE;

/// The table in video memory that the space needs for `pages` pages: its size in bytes, and how
/// the root says it.
pub fn table_for(pages: u64) -> Option<(u64, PdeSize)> {
    if pages == 0 || pages > FULL_TABLE {
        return None;
    }
    let halvings = (FULL_TABLE / pages).ilog2().min(3);
    Some((
        (FULL_TABLE * 8) >> halvings,
        PdeSize::from_bits(halvings as u8),
    ))
}

/// The tables of one space and the pages that are in use.
#[derive(Debug)]
pub struct Tables {
    root: u64,
    table: u64,
    size: PdeSize,
    free: core::ops::Range<u64>,
}

impl Tables {
    /// Tables for `pages` pages, with the root at `root` and the table of [`table_for`] at
    /// `table`, both in video memory.
    pub fn new(root: u64, table: u64, pages: u64) -> Option<Self> {
        let (bytes, size) = table_for(pages)?;
        let apart = root.abs_diff(table) >= if root < table { ROOT_BYTES } else { bytes };
        let usable = |at, bytes| at != 0 && fits(Memory::Framebuffer, at, bytes);
        (apart && usable(root, ROOT_BYTES) && usable(table, bytes)).then_some(Self {
            root,
            table,
            size,
            free: 0..bytes / 8,
        })
    }

    /// The root and the limit for the instance block of the PMU (`_nv040835rm`, `_nv040839rm`).
    pub const fn instance_words(&self) -> InstBlkPdbV1 {
        let video = PdeAperture::VideoMemory;
        encode_inst_pdb(ChipId::Gm107, self.root, video, false, false, 0, LIMIT)
    }

    /// Offset and value of the one entry in the root.
    pub const fn root_entry(&self) -> (u64, u64) {
        (8, small_table_entry(self.table, self.size))
    }

    /// Maps `bytes` at `address` behind the mappings that exist, if the table has room.
    pub fn map(&mut self, memory: Memory, address: u64, bytes: u64) -> Option<Mapping> {
        if bytes == 0 || !fits(memory, address, bytes) {
            return None;
        }
        let first = self.free.start;
        let end = first + bytes.div_ceil(PAGE);
        if end > self.free.end {
            return None;
        }
        self.free.start = end;
        Some(Mapping {
            va: START + first * PAGE,
            address,
            memory,
            pages: first..end,
        })
    }
}

/// A mapping: the address that the PMU uses, and an iterator over the offsets and values of its
/// entries in the table.
#[derive(Debug)]
pub struct Mapping {
    pub va: u64,
    address: u64,
    memory: Memory,
    pages: core::ops::Range<u64>,
}

impl Iterator for Mapping {
    type Item = (u64, u64);

    fn next(&mut self) -> Option<(u64, u64)> {
        let page = self.pages.next()?;
        // System memory is volatile and not coherent, as in `pmu_bar2::page_entry`.
        let (aperture, volatile) = match self.memory {
            Memory::Framebuffer => (PteAperture::VideoMemory, false),
            Memory::System => (PteAperture::SysMemNcoh, true),
        };
        let entry = plain_page_entry(self.address, aperture, volatile);
        self.address += PAGE;
        Some((page * 8, entry))
    }
}

/// Whether the entries can hold the address: 25 bits of page number for video memory, 28 bits
/// for system memory.
const fn fits(memory: Memory, address: u64, bytes: u64) -> bool {
    let end: u64 = match memory {
        Memory::Framebuffer => PAGE << 25,
        Memory::System => PAGE << 28,
    };
    address.is_multiple_of(PAGE) && address < end && bytes <= end - address
}

#[cfg(test)]
#[path = "pmu_space_gm107_tests.rs"]
mod tests;
