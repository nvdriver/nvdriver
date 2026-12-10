//! Which video memory each 64 KiB page of a short BAR1 window shows.
//!
//! The kernel side puts video memory 1:1 into BAR1. When BAR1 is shorter than video memory, that reaches only the memory
//! below BAR1's size: with a 256 MiB BAR1 and two CUDA processes running, the next `cuCtxCreate` fails as soon as its
//! memory lies higher. So the pages of a short window point wherever a mapping needs them. NVIDIA's driver does the same
//! with its BAR1 address space: a range per mapping, 64 KiB pages when BAR1 is 256 MiB or less, and a second mapping of
//! the same memory shares the first one's range.
//!
//! Beyond that:
//! * A page keeps showing its memory after its last user is gone, and a later mapping of the same memory takes it again
//!   without touching the page tables. The window starts out 1:1, so the low video memory is found that way until its
//!   pages are needed elsewhere. New ranges are placed round-robin, so pages given back long ago go first.
//! * A 2 MiB region whose pages show one aligned 2 MiB of video memory in order is a single 2 MiB page in the directory;
//!   any other region has a table of 64 KiB pages. A range that covers a whole aligned 2 MiB of video memory is placed so
//!   that piece fills a region.
//!
//! A page is in use as long as a file holds a mapping through it. The caller gives it back when that file is released,
//! i.e. when no VMA of it is left, so a page never moves under a mapping. Pure bookkeeping: the page tables are the
//! caller's, and `render` says what to write to them.

pub const PAGE_SHIFT: u32 = 16;
pub const REGION_SHIFT: u32 = 21;
const PER_REGION: usize = 1 << (REGION_SHIFT - PAGE_SHIFT);
/// Regions of 2 MiB: a 256 MiB window, which one PD0 covers.
pub const REGIONS: usize = 128;
pub const PAGES: usize = REGIONS * PER_REGION;
/// The frame of a page whose memory is not known: it is not taken again without being pointed.
const UNKNOWN: u32 = u32::MAX;

const MODE_UNKNOWN: u8 = 0;
const MODE_BIG: u8 = 1;
const MODE_TABLE: u8 = 2;

impl Page {
    /// All-zeroed backing is a valid "no page" entry.
    const UNKNOWN: Self = Self {
        frame: UNKNOWN,
        refs: 0,
    };
}

impl Region {
    const UNKNOWN: Self = Self {
        dirty: 0,
        mode: MODE_UNKNOWN,
    };
}

#[derive(Clone, Copy)]
struct Page {
    /// Video memory address >> 16.
    frame: u32,
    refs: u32,
}

#[derive(Clone, Copy)]
struct Region {
    /// Bit i: page i was pointed elsewhere since the region was last rendered.
    dirty: u32,
    /// What its directory entry is: unknown, a 2 MiB page or the table.
    mode: u8,
}

/// Valid all-zero: no pages. `N` is the number of 64 KiB pages of the window; the
/// hardware geometry is `REGIONS` 2 MiB regions of `PER_REGION` pages each.
pub struct Bar1Pages<const N: usize> {
    page: [Page; N],
    region: [Region; REGIONS],
    len: usize,
    /// Where the search for free pages starts.
    next: usize,
    /// Where the pages start in BAR1, and the video memory they show at first (`init`).
    first: u64,
}

/// What `get` took: from page `page` on, `pages` of them. `pointed`: some of them were pointed elsewhere, so their
/// regions need `render`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Taken {
    pub page: usize,
    pub pages: usize,
    pub pointed: bool,
}

/// How to write a region's directory entry and table after `get` pointed pages in it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Render {
    /// Nothing to write.
    Same,
    /// The entry becomes a 2 MiB page of video memory at this address.
    Big(u64),
    /// The table entries of these pages (bit i: page i of the region) are written first, from `address`. Then, if
    /// `point`, the directory entry is pointed at the table.
    Table { entries: u32, point: bool },
}

impl<const N: usize> Default for Bar1Pages<N> {
    /// Like [`Bar1Pages::new`], this asserts `N == PAGES`: the window geometry is
    /// fixed by the hardware, not chosen at runtime.
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> Bar1Pages<N> {
    /// A window whose `N` pages all start unknown. The const assertion is the hardware
    /// geometry check: the page array must describe exactly `REGIONS` regions.
    pub const fn new() -> Self {
        assert!(N == PAGES);
        Self {
            page: [Page::UNKNOWN; N],
            region: [Region::UNKNOWN; REGIONS],
            len: 0,
            next: 0,
            first: 0,
        }
    }

    /// Bytes of BAR1 the whole window covers.
    pub const fn capacity_bytes() -> u64 {
        (N as u64) << PAGE_SHIFT
    }

    /// Number of 64 KiB pages in the window.
    pub const fn pages() -> usize {
        N
    }

    /// The window has `pages` pages, which show the video memory from `first` (a multiple of 2 MiB) on 1:1 as 2 MiB
    /// pages. Once, before the first `get`. Rounded down to whole regions.
    pub fn init(&mut self, pages: usize, first: u64) {
        let len = pages.min(N) / PER_REGION * PER_REGION;
        let frame = u32::try_from(first >> PAGE_SHIFT).ok().filter(|f| {
            f.is_multiple_of(PER_REGION as u32)
                && f.checked_add(len as u32).is_some_and(|end| end < UNKNOWN)
        });
        for (i, p) in self.page[..len].iter_mut().enumerate() {
            p.frame = frame.map_or(UNKNOWN, |f| f + i as u32);
            p.refs = 0;
        }
        let mode = if frame.is_some() {
            MODE_BIG
        } else {
            MODE_UNKNOWN
        };
        for r in &mut self.region[..len / PER_REGION] {
            *r = Region { dirty: 0, mode };
        }
        self.len = len;
        self.next = 0;
        self.first = first;
    }

    /// Whether `init(pages, first)` made this window: as many pages, at the same place.
    pub fn fits(&self, pages: usize, first: u64) -> bool {
        self.len != 0 && self.len == pages.min(N) / PER_REGION * PER_REGION && self.first == first
    }

    /// The page tables were made anew (GSP-RM started again): `render` writes every region in full, so that each page
    /// shows what it showed before. Uses stay as they were.
    pub fn redraw(&mut self) {
        for r in &mut self.region[..self.len / PER_REGION] {
            r.mode = MODE_UNKNOWN;
        }
    }

    /// Bytes of BAR1 the pages cover.
    pub fn bytes(&self) -> u64 {
        (self.len as u64) << PAGE_SHIFT
    }

    /// Where the tracked pages start in BAR1: `[0, first)` is the identity extent.
    pub fn first(&self) -> u64 {
        self.first
    }

    /// Pages in use.
    pub fn used(&self) -> usize {
        self.page[..self.len].iter().filter(|p| p.refs != 0).count()
    }

    /// Takes consecutive pages that show the video memory `[phys, phys + bytes)`: pages that already show it, or else
    /// free ones, which are pointed there. `None`: nothing to map, or no room.
    pub fn get(&mut self, phys: u64, bytes: u64) -> Option<Taken> {
        let last = phys.checked_add(bytes.checked_sub(1)?)? >> PAGE_SHIFT;
        let first = u32::try_from(phys >> PAGE_SHIFT).ok()?;
        u32::try_from(last).ok().filter(|&l| l != UNKNOWN)?;
        let n = usize::try_from(last - u64::from(first))
            .ok()?
            .checked_add(1)?;
        if n > self.len {
            return None;
        }
        let (at, pointed) = match self.find_shown(first, n) {
            Some(at) => (at, false),
            None => (self.find_free(first, n)?, true),
        };
        for (i, frame) in (at..at + n).zip(first..) {
            let p = &mut self.page[i];
            if p.frame != frame {
                p.frame = frame;
                self.region[i / PER_REGION].dirty |= 1 << (i % PER_REGION);
            }
            p.refs += 1;
        }
        if pointed {
            self.next = (at + n) % self.len;
        }
        Some(Taken {
            page: at,
            pages: n,
            pointed,
        })
    }

    /// Gives back what `get` took for a mapping that starts `offset` bytes into the pages. Ignores what is behind them.
    pub fn put(&mut self, offset: u64, bytes: u64) {
        let Some(last) = bytes.checked_sub(1).and_then(|b| offset.checked_add(b)) else {
            return;
        };
        for i in offset >> PAGE_SHIFT..=last >> PAGE_SHIFT {
            match usize::try_from(i) {
                Ok(i) if i < self.len => self.page[i].refs = self.page[i].refs.saturating_sub(1),
                _ => return,
            }
        }
    }

    /// `put` for a mapping that starts at BAR1 `bar1_offset`. Ignores one that starts before the pages.
    pub fn put_at(&mut self, bar1_offset: u64, bytes: u64) {
        if let Some(offset) = bar1_offset.checked_sub(self.first) {
            self.put(offset, bytes);
        }
    }

    /// The pages from `page` on, `pages` of them, may not show what `get` recorded: writing their tables failed. They
    /// are not found by later requests, and their regions are written in full the next time.
    pub fn forget(&mut self, page: usize, pages: usize) {
        let end = page.saturating_add(pages).min(self.len);
        for i in page.min(end)..end {
            self.page[i].frame = UNKNOWN;
            self.region[i / PER_REGION].mode = MODE_UNKNOWN;
        }
    }

    /// The video memory page `page` is to show (0 for one that is not known).
    pub fn address(&self, page: usize) -> u64 {
        match self.page.get(page).map(|p| p.frame) {
            Some(frame) if frame != UNKNOWN => u64::from(frame) << PAGE_SHIFT,
            _ => 0,
        }
    }

    /// What to write for region `r`, which is then taken as written.
    pub fn render(&mut self, r: usize) -> Render {
        if r >= self.len / PER_REGION {
            return Render::Same;
        }
        let pages = &self.page[r * PER_REGION..(r + 1) * PER_REGION];
        let f0 = pages[0].frame;
        let big = f0.is_multiple_of(PER_REGION as u32)
            && f0
                .checked_add(PER_REGION as u32)
                .is_some_and(|end| end < UNKNOWN)
            && pages.iter().zip(f0..).all(|(p, f)| p.frame == f);
        let region = &mut self.region[r];
        let render = match (big, region.mode) {
            (true, MODE_BIG) if region.dirty == 0 => Render::Same,
            (true, _) => Render::Big(u64::from(f0) << PAGE_SHIFT),
            (false, MODE_TABLE) if region.dirty == 0 => Render::Same,
            (false, MODE_TABLE) => Render::Table {
                entries: region.dirty,
                point: false,
            },
            // The table was not kept up to date while the entry was a 2 MiB page.
            (false, _) => Render::Table {
                entries: u32::MAX,
                point: true,
            },
        };
        region.mode = if big { MODE_BIG } else { MODE_TABLE };
        region.dirty = 0;
        render
    }

    /// The first of `n` pages in a row that show the frames from `first` on and can take one more user.
    fn find_shown(&self, first: u32, n: usize) -> Option<usize> {
        let pages = &self.page[..self.len];
        let shows = |at: usize| {
            pages[at..at + n]
                .iter()
                .zip(first..)
                .all(|(p, f)| p.frame == f && p.refs != u32::MAX)
        };
        (0..=self.len - n).find(|&at| pages[at].frame == first && shows(at))
    }

    /// The first of `n` free pages in a row, searched from `next` on and then from the start. When the range covers a
    /// whole aligned 2 MiB of video memory, a place where that fills a region comes first.
    fn find_free(&self, first: u32, n: usize) -> Option<usize> {
        let want = first as usize % PER_REGION;
        let whole = (n + want) / PER_REGION > usize::from(want != 0);
        let aligned = [true, false];
        for &align in &aligned[usize::from(!whole)..] {
            for (from, below) in [(self.next, self.len), (0, self.next)] {
                if let Some(at) = self.find_run(n, from, below, align.then_some(want)) {
                    return Some(at);
                }
            }
        }
        None
    }

    /// The first start in `[from, below)` of `n` free pages in a row, at `want` into a region if that is given.
    fn find_run(&self, n: usize, from: usize, below: usize, want: Option<usize>) -> Option<usize> {
        let mut run = from;
        let mut i = from;
        while i < self.len {
            if self.page[i].refs != 0 {
                run = i + 1;
            } else {
                let start = match want {
                    Some(w) => run + (w + PER_REGION - run % PER_REGION) % PER_REGION,
                    None => run,
                };
                if start >= below {
                    return None;
                }
                if start + n == i + 1 {
                    return Some(start);
                }
            }
            i += 1;
        }
        None
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    const MIB: u64 = 1 << 20;
    const K64: u64 = 1 << 16;

    fn window(bytes: u64, first: u64) -> std::boxed::Box<Bar1Pages<PAGES>> {
        let mut w = std::boxed::Box::new(Bar1Pages::<PAGES>::new());
        w.init((bytes >> PAGE_SHIFT) as usize, first);
        w
    }

    fn taken(page: u64, pages: usize, pointed: bool) -> Option<Taken> {
        Some(Taken {
            page: page as usize,
            pages,
            pointed,
        })
    }

    #[test]
    fn the_window_starts_1_to_1_and_finds_low_memory_there() {
        let mut w = window(254 * MIB, 0);
        assert_eq!(w.bytes(), 254 * MIB);
        // No page is pointed and no table written.
        assert_eq!(w.get(3 * MIB + 0x1000, 0x1000), taken(48, 1, false));
        assert_eq!(w.get(100 * MIB, 50 * MIB), taken(1600, 800, false));
        assert_eq!(w.render(0), Render::Same);
        assert_eq!(w.used(), 801);
        // Beyond the window: free pages, region-aligned.
        assert_eq!(w.get(300 * MIB, 4 * MIB), taken(64, 64, true));
    }

    #[test]
    fn a_range_is_shared_kept_after_use_and_found_again() {
        let mut w = window(16 * MIB, 64 * MIB);
        assert_eq!(w.get(900 * MIB, 3 * K64), taken(0, 3, true));
        assert_eq!(w.get(900 * MIB + K64, K64), taken(1, 1, false));
        w.put(0, 3 * K64);
        w.put(K64, K64);
        assert_eq!(w.used(), 0);
        // Given back but still pointed there: found without writing anything.
        assert_eq!(w.get(900 * MIB, 3 * K64), taken(0, 3, false));
    }

    #[test]
    fn new_ranges_go_round_robin_so_old_ones_are_reused_last() {
        let mut w = window(4 * MIB, 64 * MIB);
        assert_eq!(w.get(900 * MIB, K64), taken(0, 1, true));
        assert_eq!(w.get(901 * MIB, K64), taken(1, 1, true));
        w.put(0, K64);
        w.put(K64, K64);
        assert_eq!(w.get(902 * MIB, K64), taken(2, 1, true));
        // The first two still show their memory.
        assert_eq!(w.get(900 * MIB, K64), taken(0, 1, false));
    }

    #[test]
    fn whole_aligned_2_mib_pieces_become_2_mib_pages() {
        let mut w = window(16 * MIB, 64 * MIB);
        // Behind a small range, an aligned 4 MiB one is placed so that it fills two regions.
        assert_eq!(w.get(700 * MIB, K64), taken(0, 1, true));
        assert_eq!(w.get(900 * MIB, 4 * MIB), taken(32, 64, true));
        assert_eq!(w.render(1), Render::Big(900 * MIB));
        assert_eq!(w.render(2), Render::Big(902 * MIB));
        // The first region has one page pointed elsewhere: its table, written in full, then pointed at.
        assert_eq!(
            w.render(0),
            Render::Table {
                entries: u32::MAX,
                point: true
            }
        );
        assert_eq!(w.address(0), 700 * MIB);
        assert_eq!(w.address(1), 64 * MIB + K64);
        // Once a region has its table, a change writes only the entry that changed.
        assert_eq!(w.get(800 * MIB, K64), taken(96, 1, true));
        assert!(matches!(w.render(3), Render::Table { point: true, .. }));
        assert_eq!(w.get(801 * MIB, K64), taken(97, 1, true));
        assert_eq!(
            w.render(3),
            Render::Table {
                entries: 2,
                point: false
            }
        );
        assert_eq!(w.render(3), Render::Same);
        // A range of 2 MiB that is not aligned stays in tables of 64 KiB pages.
        assert_eq!(w.get(1001 * MIB, 2 * MIB), taken(98, 32, true));
        assert!(matches!(w.render(4), Render::Table { point: true, .. }));
    }

    #[test]
    fn a_region_pointed_back_in_order_becomes_a_2_mib_page_again() {
        let mut w = window(4 * MIB, 0);
        assert_eq!(w.get(10 * MIB, K64), taken(0, 1, true));
        assert!(matches!(w.render(0), Render::Table { .. }));
        w.put(0, K64);
        assert_eq!(w.get(30 * MIB, 2 * MIB), taken(32, 32, true));
        w.put(2 * MIB, 2 * MIB);
        assert_eq!(w.get(0, 2 * MIB), taken(0, 32, true));
        assert_eq!(w.render(0), Render::Big(0));
    }

    #[test]
    fn one_mapping_can_take_the_whole_window() {
        let mut w = window(254 * MIB, 0);
        assert_eq!(w.get(4096 * MIB, 254 * MIB), taken(0, 4064, true));
        assert_eq!(w.get(8192 * MIB, K64), None);
        w.put(0, 254 * MIB);
        assert_eq!(w.get(8192 * MIB, 254 * MIB + 1), None);
        assert_eq!(w.get(8192 * MIB, 254 * MIB), taken(0, 4064, true));
    }

    #[test]
    fn free_pages_between_used_ones_are_found() {
        let mut w = window(4 * MIB, 64 * MIB);
        for i in 0..64 {
            assert_eq!(w.get((900 + i) * MIB, K64), taken(i, 1, true));
        }
        for i in [10u64, 11, 12, 40, 41] {
            w.put(i * K64, K64);
        }
        assert_eq!(w.get(2000 * MIB, 3 * K64), taken(10, 3, true));
        assert_eq!(w.get(2001 * MIB, 3 * K64), None);
        assert_eq!(w.get(2001 * MIB, 2 * K64), taken(40, 2, true));
    }

    #[test]
    fn forgotten_pages_are_not_found_and_rewritten_in_full() {
        let mut w = window(4 * MIB, 0);
        assert_eq!(w.get(10 * MIB, K64), taken(0, 1, true));
        w.forget(0, 1);
        w.put(0, K64);
        assert_eq!(w.address(0), 0);
        assert_eq!(w.get(10 * MIB, K64), taken(1, 1, true));
        assert_eq!(
            w.render(0),
            Render::Table {
                entries: u32::MAX,
                point: true
            }
        );
    }

    #[test]
    fn a_redrawn_window_is_written_in_full_and_keeps_its_uses() {
        let mut w = window(4 * MIB, 64 * MIB);
        assert_eq!(w.get(900 * MIB, K64), taken(0, 1, true));
        assert_eq!(w.get(65 * MIB, K64), taken(16, 1, false));
        for r in 0..2 {
            let _ = w.render(r);
            assert_eq!(w.render(r), Render::Same);
        }
        w.redraw();
        assert_eq!(
            w.render(0),
            Render::Table {
                entries: u32::MAX,
                point: true
            }
        );
        assert_eq!(w.render(1), Render::Big(66 * MIB));
        assert_eq!(w.render(2), Render::Same);
        assert_eq!(w.used(), 2);
        // Still shown where they were, and still in use.
        assert_eq!(w.get(900 * MIB, K64), taken(0, 1, false));
        assert_eq!(w.address(0), 900 * MIB);
    }

    #[test]
    fn only_the_same_window_fits_and_ranges_go_back_by_bar1_offset() {
        let mut w = window(4 * MIB, 64 * MIB);
        assert!(w.fits(((4 * MIB) >> PAGE_SHIFT) as usize, 64 * MIB));
        assert!(w.fits(((5 * MIB) >> PAGE_SHIFT) as usize, 64 * MIB));
        assert!(!w.fits(((6 * MIB) >> PAGE_SHIFT) as usize, 64 * MIB));
        assert!(!w.fits(((4 * MIB) >> PAGE_SHIFT) as usize, 66 * MIB));
        assert!(!window(0, 0).fits(0, 0));
        assert_eq!(w.get(900 * MIB, 2 * K64), taken(0, 2, true));
        w.put_at(64 * MIB + K64, K64);
        assert_eq!(w.used(), 1);
        w.put_at(63 * MIB, 2 * MIB);
        assert_eq!(w.used(), 1);
        w.put_at(64 * MIB, K64);
        assert_eq!(w.used(), 0);
    }

    #[test]
    fn nothing_out_of_range_is_taken_or_given_back() {
        let mut w = window(4 * MIB, 0);
        assert_eq!(w.get(0, 0), None);
        assert_eq!(w.get(u64::MAX, 2), None);
        assert_eq!(w.get(1 << 60, 0x1000), None);
        assert_eq!(w.get(0, 10 * MIB), None);
        assert_eq!(window(0, 0).get(0, 0x1000), None);
        assert_eq!(window(1 << 40, 0).bytes(), (PAGES as u64) << PAGE_SHIFT);
        assert_eq!(window(3 * MIB, 0).bytes(), 2 * MIB);
        w.put(0, 0);
        w.put(u64::MAX, 2);
        w.put(1 << 60, 0x1000);
        w.put(4 * MIB, K64);
        w.forget(usize::MAX, 2);
        assert_eq!(w.render(2), Render::Same);
        assert_eq!(w.address(PAGES), 0);
        // Not 2 MiB aligned: nothing is taken as shown.
        let mut w = window(4 * MIB, K64);
        assert_eq!(w.get(K64, K64), taken(0, 1, true));
    }
}
