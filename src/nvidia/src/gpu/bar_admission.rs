//! Read-only resource admission for the prepared TU106/GA104 native runtimes.
//! This proves consistent PCI advertisement/allocation, never physical decoding
//! or DMA retirement. No configuration write or automatic restoration exists.

const INVALID: i32 = -22;
const IO: i32 = -5;
pub const OFFSETS: [u16; 14] = [
    0, 4, 8, 12, 0x10, 0x14, 0x18, 0x1c, 0x20, 0x2c, 0x600, 0x604, 0x60c, 0x610,
];

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Range {
    pub start: u64,
    pub bus: u64,
    pub bytes: u64,
    pub flags: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Resources {
    /// Linux resources 0, 1 and 3, followed by the BAR1/BAR3 parent windows.
    pub bars: [Range; 3],
    pub parents: [Range; 2],
    pub domain: u32,
    pub bdf: u32,
    pub identity: u32,
    pub subsystem: u32,
    /// Original physical address/extent retained when the BAR0 mapping opened.
    pub mapped_bar0: [u64; 2],
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Snapshot {
    pub resources: Resources,
    pub config: [u32; 14],
    /// Partial failed captures remain evidence, never readiness.
    pub read_mask: u32,
    pub rebar_offset: u32,
    pub rebar_header: u32,
    pub control_offset: u32,
    pub capability: u32,
    pub control: u32,
    pub complete: bool,
}

pub trait Reader {
    fn config(&mut self, offset: u16) -> Result<u32, i32>;
    fn resources(&mut self, out: &mut Resources) -> Result<(), i32>;
}

fn read(reader: &mut impl Reader, offset: u16) -> Result<u32, i32> {
    let v = reader.config(offset)?;
    if v == u32::MAX {
        Err(IO)
    } else {
        Ok(v)
    }
}

/// Fill durable caller-owned storage. A missing, cyclic, duplicate or unreadable
/// capability is an error; a short read never silently becomes an absent BAR.
pub fn capture(reader: &mut impl Reader, out: &mut Snapshot) -> Result<(), i32> {
    out.complete = false;
    out.read_mask = 0;
    reader.resources(&mut out.resources)?;
    for (i, off) in OFFSETS.iter().enumerate() {
        out.config[i] = read(reader, *off)?;
        out.read_mask |= 1 << i;
    }
    let mut seen = [0u64; 16];
    let mut off = 0x100u16;
    let mut found = false;
    while off != 0 {
        if !(0x100..=0xffc).contains(&off) || off & 3 != 0 {
            return Err(INVALID);
        }
        let index = usize::from(off / 4);
        let bit = 1u64 << (index % 64);
        if seen[index / 64] & bit != 0 {
            return Err(INVALID);
        }
        seen[index / 64] |= bit;
        let h = read(reader, off)?;
        if h == 0 {
            break;
        }
        if off == 0x600 && h != out.config[10] {
            return Err(IO);
        }
        if h & 0xffff == 0x15 {
            if found || off > 0xff4 {
                return Err(INVALID);
            }
            found = true;
            out.rebar_offset = u32::from(off);
            out.rebar_header = h;
            let n = (read(reader, off + 8)? >> 5) & 7;
            if !(1..=6).contains(&n) || u32::from(off) + 8 * n + 4 > 4096 {
                return Err(INVALID);
            }
            let mut bar1 = false;
            for entry in 0..n {
                let ctl = off + 8 + 8 * entry as u16;
                let value = read(reader, ctl)?;
                if value & 7 == 1 {
                    if bar1 {
                        return Err(INVALID);
                    }
                    bar1 = true;
                    out.control_offset = u32::from(ctl);
                    out.control = value;
                    out.capability = read(reader, ctl - 4)?;
                }
            }
            if !bar1 {
                return Err(INVALID);
            }
        }
        off = (h >> 20) as u16;
    }
    if !found {
        return Err(INVALID);
    }
    if out.config[0] == 0x1f42_10de && seen[6] & 1 == 0 {
        return Err(INVALID);
    }
    // Same exact PCI owner throughout the capture, not just a matching vendor.
    // Each scalar is opaque to the optimizer: preserve explicit initialized
    // stores without an unsupported memset relocation or unsafe core code.
    fn blank_range() -> Range {
        Range {
            start: core::hint::black_box(0),
            bus: core::hint::black_box(0),
            bytes: core::hint::black_box(0),
            flags: core::hint::black_box(0),
        }
    }
    let mut after = Resources {
        bars: [blank_range(), blank_range(), blank_range()],
        parents: [blank_range(), blank_range()],
        domain: core::hint::black_box(0),
        bdf: core::hint::black_box(0),
        identity: core::hint::black_box(0),
        subsystem: core::hint::black_box(0),
        mapped_bar0: [core::hint::black_box(0), core::hint::black_box(0)],
    };
    reader.resources(&mut after)?;
    if after != out.resources {
        return Err(IO);
    }
    for (i, off) in OFFSETS.iter().enumerate() {
        let mask = if i == 1 { 0xffff } else { u32::MAX };
        if read(reader, *off)? & mask != out.config[i] & mask {
            return Err(IO);
        }
    }
    for (off, value) in [
        (out.rebar_offset, out.rebar_header),
        (out.control_offset - 4, out.capability),
        (out.control_offset, out.control),
    ] {
        if read(reader, off as u16)? != value {
            return Err(IO);
        }
    }
    out.complete = true;
    validate(out)
}

fn valid_range(r: &Range, prefetch: bool) -> bool {
    r.start != 0
        && r.bytes.is_power_of_two()
        && r.start.is_multiple_of(r.bytes)
        && r.start.checked_add(r.bytes).is_some()
        && r.bus.checked_add(r.bytes).is_some()
        && r.flags & 0x300 == 0x200
        && r.flags & 0x3000_0000 == 0
        && (!prefetch || r.flags & 0x2000 != 0)
}

pub fn validate(s: &Snapshot) -> Result<(), i32> {
    let c = &s.config;
    let r = &s.resources;
    if !s.complete
        || s.read_mask != (1 << OFFSETS.len()) - 1
        || !matches!(c[0], 0x1f42_10de | 0x2489_10de)
        || c[0] != r.identity
        || c[9] != r.subsystem
        || c[2] >> 8 != 0x030000
        || (c[3] >> 16) & 0x7f != 0
        || c[1] & 2 == 0
        || r.mapped_bar0 != [r.bars[0].start, r.bars[0].bytes]
    {
        return Err(INVALID);
    }
    for (i, low_index) in [4, 5, 7].into_iter().enumerate() {
        let low = c[low_index];
        let is64 = low & 6 == 4;
        let addr = u64::from(low & !15)
            | if is64 {
                u64::from(c[low_index + 1]) << 32
            } else {
                0
            };
        if low & 1 != 0
            || (i == 0 && low & 6 != 0)
            || !valid_range(&r.bars[i], i != 0)
            || addr != r.bars[i].bus
            || (i != 0 && (!is64 || low & 8 == 0))
        {
            return Err(INVALID);
        }
        if i != 0 {
            let p = &r.parents[i - 1];
            let end = r.bars[i]
                .start
                .checked_add(r.bars[i].bytes)
                .ok_or(INVALID)?;
            let pend = p.start.checked_add(p.bytes).ok_or(INVALID)?;
            if p.bytes == 0
                || p.flags & 0x2200 != 0x2200
                || p.flags & 0x3000_0000 != 0
                || p.start > r.bars[i].start
                || end > pend
            {
                return Err(INVALID);
            }
        }
        for prior in &r.bars[..i] {
            if prior.start < r.bars[i].start + r.bars[i].bytes
                && r.bars[i].start < prior.start + prior.bytes
            {
                return Err(INVALID);
            }
        }
    }
    let index = (s.control >> 8) & 0x3f;
    if index > 27
        || s.control & 7 != 1
        || s.capability >> 4 & (1 << index) == 0
        || r.bars[1].bytes != 1u64 << (20 + index)
    {
        return Err(INVALID);
    }
    if c[0] == 0x1f42_10de {
        if c[10] & 0xfffff != 0x1000b
            || c[11] != 0x0241_0001
            || c[12] & 0x800 == 0
            || c[12] & 0xffff_e7f8 != 0
            || c[13] & 0xffff_e07c != 0
            || (c[13] & 0xf80 != 0 && c[13] & 0x800 == 0)
            || s.rebar_offset != 0xbb0
            || s.control_offset != 0xbc0
        {
            return Err(INVALID);
        }
    }
    Ok(())
}

/// Only BME may become enabled during startup; all allocated ranges, identities,
/// BAR encodings, ReBAR size/support and TU override bits must remain unchanged.
pub fn retained(before: &Snapshot, after: &Snapshot) -> Result<(), i32> {
    validate(before)?;
    validate(after)?;
    if before.resources != after.resources
        || before.rebar_offset != after.rebar_offset
        || before.rebar_header != after.rebar_header
        || before.control_offset != after.control_offset
        || before.capability != after.capability
        || before.control != after.control
        || after.config[1] & 6 != 6
        || before.config[1] as u16 & !4 != after.config[1] as u16 & !4
    {
        return Err(INVALID);
    }
    for i in [0, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12] {
        if before.config[i] != after.config[i] {
            return Err(INVALID);
        }
    }
    if before.config[0] == 0x1f42_10de && before.config[13] & 0xf80 != after.config[13] & 0xf80 {
        return Err(INVALID);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    struct Fake {
        config: [u32; 1024],
        resources: Resources,
        fail: Option<u16>,
        resource_reads: u32,
        drift: bool,
    }
    impl Reader for Fake {
        fn config(&mut self, offset: u16) -> Result<u32, i32> {
            if self.fail == Some(offset) {
                return Err(IO);
            }
            Ok(self.config[usize::from(offset / 4)])
        }
        fn resources(&mut self, out: &mut Resources) -> Result<(), i32> {
            self.resource_reads += 1;
            *out = self.resources;
            if self.drift && self.resource_reads > 1 {
                out.bdf += 1;
            }
            Ok(())
        }
    }
    fn fake(turing: bool) -> Fake {
        let mut f = Fake {
            config: [0; 1024],
            resources: Resources::default(),
            fail: None,
            resource_reads: 0,
            drift: false,
        };
        let identity = if turing { 0x1f42_10de } else { 0x2489_10de };
        let base = if turing {
            0x16_0000_0000
        } else {
            0x4c_0000_0000
        };
        f.resources.identity = identity;
        f.resources.subsystem = 0x871d_1043;
        f.resources.bdf = 0xc00;
        for (i, start, bytes, flags) in [
            (0, 0xf600_0000, 0x100_0000, 0x200),
            (1, base, 1 << 33, 0x2200),
            (2, base + (1 << 33), 0x200_0000, 0x2200),
        ] {
            f.resources.bars[i] = Range {
                start,
                bus: start,
                bytes,
                flags,
            };
        }
        f.resources.parents = [Range {
            start: base,
            bus: 0,
            bytes: 1 << 34,
            flags: 0x2200,
        }; 2];
        f.resources.mapped_bar0 = [f.resources.bars[0].start, f.resources.bars[0].bytes];
        for (off, val) in [
            (0, identity),
            (4, 2),
            (8, 0x0300_00a1),
            (0x2c, 0x871d_1043),
            (0x10, 0xf600_0000),
            (0x14, base as u32 | 12),
            (0x18, (base >> 32) as u32),
            (0x1c, (base + (1 << 33)) as u32 | 12),
            (0x20, ((base + (1 << 33)) >> 32) as u32),
            (0x100, 0x6001_0001),
            (0x600, 0xbb01_000b),
            (0x604, 0x0241_0001),
            (0x60c, 0x800),
            (0x610, if turing { 0xb80 } else { 0x1001 }),
            (0xbb0, 0x10015),
            (0xbb4, 0x100),
            (0xbb8, 0x20),
            (0xbbc, 0x3fc00),
            (0xbc0, 0xd01),
        ] {
            f.config[off / 4] = val;
        }
        // Two entries: the first is BAR0, the second BAR1.
        f.config[0xbb8 / 4] = 2 << 5;
        f
    }
    fn snap(f: &mut Fake) -> Snapshot {
        let mut s = Snapshot::default();
        capture(f, &mut s).unwrap();
        s
    }
    #[test]
    fn target_pre_post_preserves_resources_without_requiring_ga_override() {
        for turing in [false, true] {
            let mut f = fake(turing);
            let pre = snap(&mut f);
            f.config[1] |= 4;
            // Link-generation control is unrelated to the TU size-override bits.
            f.config[0x610 / 4] |= 0x1001;
            let post = snap(&mut f);
            assert_eq!(retained(&pre, &post), Ok(()));
            assert_eq!(post.resources.bars[1].bytes, 1 << 33);
        }
    }
    #[test]
    fn lost_advertisement_and_allocation_mismatches_refuse() {
        let mut f = fake(true);
        let pre = snap(&mut f);
        f.config[1] |= 4;
        f.config[0x610 / 4] = 0x1001;
        f.config[0xbbc / 4] = 0x1c00;
        let mut out = Snapshot::default();
        assert!(capture(&mut f, &mut out).is_err());
        assert!(retained(&pre, &out).is_err());
        for which in 0..12 {
            let mut f = fake(true);
            f.config[1] |= 4;
            let mut post = snap(&mut f);
            match which {
                0 => post.resources.bdf ^= 8,
                1 => post.resources.domain += 1,
                2 => post.resources.identity ^= 1,
                3 => post.resources.bars[1].bytes >>= 1,
                4 => post.resources.bars[1].start += 1 << 33,
                5 => post.resources.bars[1].flags |= 0x1000_0000,
                6 => post.resources.parents[0].flags |= 0x2000_0000,
                7 => post.config[1] &= !2,
                8 => post.config[1] |= 0x100,
                9 => post.config[13] = 0x1001,
                10 => post.capability ^= 0x40,
                _ => post.control ^= 0x100,
            }
            assert!(retained(&pre, &post).is_err(), "case {which}");
        }
    }
    #[test]
    fn errors_all_ones_cycles_duplicate_bar_and_mid_capture_identity_refuse() {
        for off in OFFSETS
            .into_iter()
            .chain([0x100, 0xbb0, 0xbb8, 0xbbc, 0xbc0])
        {
            for all_ones in [false, true] {
                let mut f = fake(true);
                if all_ones {
                    f.config[usize::from(off / 4)] = u32::MAX;
                } else {
                    f.fail = Some(off);
                }
                assert!(
                    capture(&mut f, &mut Snapshot::default()).is_err(),
                    "offset {off:x}"
                );
            }
        }
        for case in 0..5 {
            let mut f = fake(true);
            match case {
                0 => f.config[0xbb0 / 4] |= 0x600 << 20,
                1 => f.config[0xbb8 / 4] |= 1,
                2 => f.config[0xbb8 / 4] = 7 << 5,
                3 => f.config[0x100 / 4] = 0xbb01_0001,
                _ => f.drift = true,
            }
            assert!(
                capture(&mut f, &mut Snapshot::default()).is_err(),
                "case {case}"
            );
        }
    }
    #[test]
    fn range_overflow_and_partial_capture_never_authorize() {
        let mut f = fake(false);
        let good = snap(&mut f);
        for case in 0..5 {
            let mut bad = good;
            match case {
                0 => bad.resources.bars[1].start = u64::MAX - 1,
                1 => bad.resources.parents[0].bytes = u64::MAX,
                2 => bad.control = 63 << 8 | 1,
                3 => bad.complete = false,
                _ => bad.read_mask &= !(1 << 13),
            }
            assert!(validate(&bad).is_err());
        }
    }
}
