use super::*;
use crate::gpu::test_mmio::MockBar0;
use crate::rmapi::status::RESOURCE_LOST;

const LO: u32 = 0xe808;
const HI: u32 = 0xe828;

struct Bar(MockBar0);

impl RegisterIo for Bar {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.0.rd32(offset)
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.0.wr32(offset, value)
    }
}

/// Every pad link unrouted; the power words as given.
fn bar(lo: u32, hi: u32) -> Bar {
    let mut m = MockBar0::new();
    m.set(LO, lo).set(HI, hi);
    for link in 0..PAD_LINKS {
        m.set(ROUTE + link * ROUTE_STRIDE, 0x800);
    }
    Bar(m)
}

/// Routes `sor` / `sublink` to `link`, its LINKCTL enable as given.
fn routed(b: &mut Bar, link: u32, sor: u32, sublink: u32, enabled: bool) {
    b.0.set(
        ROUTE + link * ROUTE_STRIDE,
        0x700 | sublink << 4 | (sor + 1),
    );
    b.0.set(linkctl_reg(sor, sublink), 0x0003_4000 | u32::from(enabled));
}

#[test]
fn init_makes_the_writes_of_stocks_p400_trace() {
    let mut b = bar(0, 0);
    power_down_unused(&mut b).unwrap();
    assert_eq!(
        b.0.writes,
        [
            (LO, 0x0080_0000),
            (LO, 0x00c0_0000),
            (LO, 0x02c0_0000),
            (LO, 0x03c0_0000),
            (HI, 0x0080_0000),
            (HI, 0x00c0_0000),
            (HI, 0x01c0_0000),
        ]
    );
}

#[test]
fn a_lit_dp_link_leaves_the_power_words_stock_leaves() {
    // `[R]` GTX 1070, stock's lit link on pad macro 1 link B: 0x90c0_0000 / 0x91c0_0000.
    let mut b = bar(0x93c0_0000, 0x91c0_0000);
    power_up(&mut b, pad_link(1, true)).unwrap();
    assert_eq!((b.0.get(LO), b.0.get(HI)), (0x90c0_0000, 0x91c0_0000));
    // A display state load over that lit link keeps its pad links up.
    routed(&mut b, 3, 0, 1, true);
    b.0.set(LO, 0x9000_0000);
    power_down_unused(&mut b).unwrap();
    assert_eq!(b.0.get(LO) & 1 << 25, 0);
    // Off again: both links of the macro.
    routed(&mut b, 3, 0, 1, false);
    power_down(&mut b, 3).unwrap();
    assert_eq!(b.0.get(LO), 0x93c0_0000);
}

#[test]
fn power_up_wakes_the_partner_stock_wakes() {
    for (link, lo, hi) in [
        (0, 0x0300_0000, 0x01c0_0000),
        (1, 0x0300_0000, 0x01c0_0000),
        (2, 0x02c0_0000, 0x01c0_0000),
        (3, 0x00c0_0000, 0x01c0_0000),
        (4, 0x03c0_0000, 0x0180_0000),
        (5, 0x03c0_0000, 0x0100_0000),
        (6, 0x03c0_0000, 0x00c0_0000),
    ] {
        let mut b = bar(0x03c0_0000, 0x01c0_0000);
        power_up(&mut b, link).unwrap();
        assert_eq!((b.0.get(LO), b.0.get(HI)), (lo, hi), "{link}");
        // Again: nothing left to do.
        b.0.writes.clear();
        power_up(&mut b, link).unwrap();
        assert!(b.0.writes.is_empty());
    }
}

#[test]
fn power_down_spares_a_partner_in_use() {
    // Link off, partner in use: only link B of macros 1 and 2 goes down.
    for (link, lo, hi) in [
        (0, 0, 0),
        (1, 0, 0),
        (2, 0, 0),
        (3, 0x0200_0000, 0),
        (4, 0, 0),
        (5, 0, 0x0080_0000),
    ] {
        let mut b = bar(0, 0);
        routed(&mut b, link ^ 1, 2, 0, true);
        power_down(&mut b, link).unwrap();
        assert_eq!((b.0.get(LO), b.0.get(HI)), (lo, hi), "{link}");
        // A partner whose SOR has no enabled DP link (TMDS) counts as unused, as in stock.
        routed(&mut b, link ^ 1, 2, 0, false);
        power_down(&mut b, link).unwrap();
        let both = 3 << (2 * (link / 2 % 2) + 22);
        assert_eq!(b.0.get(if link < 4 { LO } else { HI }), both, "{link}");
    }
    let mut b = bar(0, 0);
    power_down(&mut b, 6).unwrap();
    assert_eq!((b.0.get(LO), b.0.get(HI)), (0, 0x0100_0000));
}

#[test]
fn nothing_is_written_from_a_faulted_read_or_for_a_link_that_is_not_there() {
    let mut b = bar(0xbadf_5040, 0);
    assert_eq!(power_up(&mut b, 2), Err(RESOURCE_LOST));
    assert_eq!(power_down_unused(&mut b), Err(RESOURCE_LOST));
    let mut b = bar(0, 0);
    b.0.set(ROUTE, u32::MAX);
    assert_eq!(power_down_unused(&mut b), Err(RESOURCE_LOST));
    // A SOR number no display has.
    b.0.set(ROUTE, 0xf);
    assert_eq!(power_down_unused(&mut b), Err(INVALID_ARGUMENT));
    assert_eq!(power_up(&mut b, PAD_LINKS), Err(INVALID_ARGUMENT));
    assert_eq!(power_down(&mut b, PAD_LINKS), Err(INVALID_ARGUMENT));
    assert!(b.0.writes.is_empty());
}
