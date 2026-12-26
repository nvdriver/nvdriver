//! GP10x SOR bring-up phases against the shared BAR0 mock. Register contents and board values
//! are synthetic.
extern crate std;
use super::*;
use crate::gpu::test_mmio::MockBar0;
use crate::rmapi::status::TIMEOUT;
use std::vec;
use std::vec::Vec;

const SOR: u32 = 2;
const SOFF: u32 = 0x1000;

#[test]
fn addresses_codes_and_masks() {
    assert_eq!(soff(SOR), SOFF);
    assert_eq!(sublink_off(0, 1), 0x80);
    assert_eq!(sublink_off(2, 1), 0x1080);
    assert_eq!(linkctl_reg(0, 0), 0x0061_c10c);
    assert_eq!(linkctl_reg(0, 1), 0x0061_c18c);
    assert_eq!(linkctl_reg(1, 0), 0x0061_c90c);
    assert_eq!(linkctl_reg(1, 1), 0x0061_c98c);
    let rates: Vec<u32> = [LinkRate::Rbr, LinkRate::Hbr, LinkRate::Hbr2, LinkRate::Hbr3]
        .into_iter()
        .map(rate_code)
        .collect();
    assert_eq!(rates, vec![0xa0, 0xa1, 0xa2, 0xa3]);
    let masks: Vec<Option<u8>> = (0..=4).map(lanes_mask).collect();
    assert_eq!(masks, vec![None, Some(0x1), Some(0x3), None, Some(0xf)]);
    assert_eq!(padctl_value(0xffff_ffff, 5, 5, 3), 0xf5f5_f3ff);
    assert_eq!(padctl_value(0, 0x1e, 0x21, 0x3f), 0x0e01_0f00);
    assert_eq!(check_indices(7, 1), Ok(()));
    assert_eq!(check_indices(8, 0), Err(INVALID_ARGUMENT));
    assert_eq!(check_indices(0, 2), Err(INVALID_ARGUMENT));
}

#[test]
fn power_up_runs_the_stock_sequence_and_waits_for_the_trigger() {
    let mut m = MockBar0::new();
    let pwr = REG_PDISP_SOR0_PWR + SOFF;
    m.set(SOR_PAD_CTL + SOFF, 0xfffe_ffff);
    // Left off by the GOP, then the trigger reads set twice.
    m.push_reads(pwr, &[0x1001_0000, 0x9000_0001, 0x9000_0001, 0x0000_0001]);
    let mut d = Vec::new();
    sor_power_up(&mut m, SOR, G_POWER_POLL, |us| d.push(us)).unwrap();
    assert_eq!(
        m.writes,
        vec![
            (0x0061_c040 + SOFF, 0x0000_8000),
            (0x0061_c060 + SOFF, 0x0002_8000),
            (SOR_PAD_CTL + SOFF, 0xbffe_880f),
            (pwr, 0x9000_0001),
        ]
    );
    assert_eq!(d, vec![5, 5]);
}

#[test]
fn power_up_stops_on_a_lost_bus_or_a_stuck_trigger() {
    let pwr = REG_PDISP_SOR0_PWR + SOFF;
    let mut m = MockBar0::new();
    m.push_reads(pwr, &[0, 0xffff_ffff]);
    assert_eq!(
        sor_power_up(&mut m, SOR, G_POWER_POLL, |_| {}),
        Err(RESOURCE_LOST)
    );
    // A faulted read-back before a read-modify-write: refused before that write.
    for (reg, writes) in [(SOR_PAD_CTL + SOFF, 2usize), (pwr, 3)] {
        let mut m = MockBar0::new();
        m.set(reg, 0xbad0_0100);
        assert_eq!(
            sor_power_up(&mut m, SOR, G_POWER_POLL, |_| {}),
            Err(RESOURCE_LOST)
        );
        assert_eq!(m.writes.len(), writes, "{reg:#x}");
        assert!(m.writes_to(reg).is_empty());
    }
    let mut m = MockBar0::new();
    let mut d = Vec::new();
    let poll = Poll {
        iters: 3,
        step_us: 2,
    };
    assert_eq!(
        sor_power_up(&mut m, SOR, poll, |us| d.push(us)),
        Err(TIMEOUT)
    );
    assert_eq!(d, vec![2, 2]);
    let mut m = MockBar0::new();
    assert_eq!(
        sor_power_up(&mut m, 8, G_POWER_POLL, |_| {}),
        Err(INVALID_ARGUMENT)
    );
    assert!(m.writes.is_empty());
}

#[test]
fn clock_and_link_rate_select_dp_and_the_rate_code() {
    let mut m = MockBar0::new();
    m.set(REG_PDISP_CLK_REM_SOR0 + SOFF, 0x0001_0000 | 0x55);
    m.set(LINK_RATE + 3 * LINK_RATE_STRIDE, 0x1234_56ff);
    m.set(SOR_LINK_CFG + SOFF, 0x0000_00f3);
    clock_and_link_rate(&mut m, SOR, 3, LinkRate::Hbr).unwrap();
    assert_eq!(
        m.writes,
        vec![
            (REG_PDISP_CLK_REM_SOR0 + SOFF, 0x0002_0055),
            (0x0065_3364, 0x1234_56e1),
            (SOR_LINK_CFG + SOFF, 0x0000_00f0),
        ]
    );
}

#[test]
fn pad_defaults_step_pll2_then_set_the_default_drive_and_tx_bit27() {
    let mut m = MockBar0::new();
    m.set(REG_PDISP_SOR0_PLL2 + SOFF, 0x1020_0001);
    m.set(REG_PDISP_SOR0_PLL0 + SOFF, 0xffff_ffff);
    m.set(SOR_TX_CTL + SOFF, 0xffff_ffff);
    m.set(SOR_LANE_CFG + SOFF, 0x1234_5678);
    let mut d = Vec::new();
    pad_defaults(&mut m, SOR, |us| d.push(us)).unwrap();
    assert_eq!(
        m.writes,
        vec![
            (REG_PDISP_SOR0_PLL2 + SOFF, 0x1040_0004),
            (REG_PDISP_SOR0_PLL2 + SOFF, 0x1040_000c),
            (REG_PDISP_SOR0_PLL0 + SOFF, 0xf5f5_f3ff),
            (SOR_TX_CTL + SOFF, 0x893f_ffff),
            (SOR_LANE_CFG + SOFF, 0),
        ]
    );
    assert_eq!(d, vec![PLL2_STEP_US]);
}

const TX: TxEnable = TxEnable {
    drive_current: 0xa,
    pre_emphasis: 0xb,
    post_cursor2: 0xc,
    tx_current: 5,
    tx_mode: 3,
    tx_field_23_22: 2,
    lane_cfg: 0x1234_5678,
    alt_commit: false,
};

#[test]
fn tx_enable_loads_the_board_values_commits_and_waits_for_ready() {
    let mut m = MockBar0::new();
    m.set(SOR_TX_CTL + SOFF, 0x8000_0000);
    let status = SOR_TX_STATUS + SOFF + 0x80;
    m.push_reads(status, &[0, 0, 1]);
    let mut d = Vec::new();
    assert_eq!(
        tx_enable(&mut m, SOR, 1, &TX, G_TX_READY_POLL, |us| d.push(us)),
        Ok(TxReady::Ready)
    );
    assert_eq!(
        m.writes,
        vec![
            (REG_PDISP_SOR0_PLL0 + SOFF, 0x0a0b_0c00),
            (SOR_TX_CTL + SOFF, 0xd680_0000),
            (SOR_LANE_CFG + SOFF, 0x1234_5678),
            (REG_PDISP_SOR0_PLL2 + SOFF, 0x0dc2_0001),
            (REG_PDISP_SOR0_PLL2 + SOFF, 0x0d82_0001),
        ]
    );
    assert_eq!(d, vec![PLL2_STEP_US, TX_READY_DELAY_US, 10, 10]);
}

#[test]
fn tx_enable_alternative_commit() {
    let mut m = MockBar0::new();
    m.set(REG_PDISP_SOR0_PLL2 + SOFF, 0x0024_000c);
    m.push_reads(SOR_TX_STATUS + SOFF, &[1]);
    let tx = TxEnable {
        alt_commit: true,
        ..TX
    };
    tx_enable(&mut m, SOR, 0, &tx, G_TX_READY_POLL, |_| {}).unwrap();
    // The alternative keep mask clears bit 18 and bits 3:2.
    assert_eq!(
        m.writes_to(REG_PDISP_SOR0_PLL2 + SOFF),
        vec![0x0de2_0001, 0x0da2_0001]
    );
}

#[test]
fn tx_enable_skips_the_wait_for_a_tx_already_on_and_times_out_without_ready() {
    let mut m = MockBar0::new();
    m.set(SOR_TX_CTL + SOFF, 0x0000_2000);
    let mut d = Vec::new();
    assert_eq!(
        tx_enable(&mut m, SOR, 0, &TX, G_TX_READY_POLL, |us| d.push(us)),
        Ok(TxReady::AlreadyOn)
    );
    // The PLL commit still ran; only the ready wait is skipped.
    assert_eq!(m.writes_to(REG_PDISP_SOR0_PLL2 + SOFF).len(), 2);
    assert!(!m.reads.contains(&(SOR_TX_STATUS + SOFF)));
    assert_eq!(d, vec![PLL2_STEP_US, TX_ALREADY_ON_DELAY_US]);
    let mut m = MockBar0::new();
    let poll = Poll {
        iters: 4,
        step_us: 3,
    };
    let mut d = Vec::new();
    assert_eq!(
        tx_enable(&mut m, SOR, 0, &TX, poll, |us| d.push(us)),
        Err(TIMEOUT)
    );
    assert_eq!(d, vec![PLL2_STEP_US, TX_READY_DELAY_US, 3, 3, 3]);
    let mut m = MockBar0::new();
    assert_eq!(
        tx_enable(&mut m, SOR, 2, &TX, poll, |_| {}),
        Err(INVALID_ARGUMENT)
    );
    assert!(m.writes.is_empty());
}

#[test]
fn lane_mask_goes_to_linkctl_and_its_mirror_before_the_enable() {
    let mut m = MockBar0::new();
    let lc = linkctl_reg(SOR, 1);
    let mirror = LANE_MASK_MIRROR + SOFF + 0x80;
    m.set(lc, 0x000f_4003);
    m.set(mirror, 0x0040_440f);
    lane_mask_and_linkctl(&mut m, SOR, 1, 2).unwrap();
    assert_eq!(
        m.writes,
        vec![(lc, 0x0003_4003), (mirror, 0x0040_4403), (lc, 0x0003_4001),]
    );
    m.writes.clear();
    assert_eq!(lane_mask_and_linkctl(&mut m, SOR, 1, 3), Err(NOT_SUPPORTED));
    assert!(m.writes.is_empty());
}

#[test]
fn the_running_link_bw_is_bits_22_to_18_of_the_sor_clock() {
    // The GP106 readback with the GOP's HBR2 link up.
    assert_eq!(running_link_bw(0x03d1_0040), LinkRate::Hbr2.bw_code());
    assert_eq!(running_link_bw(0x0a << 18), LinkRate::Hbr.bw_code());
    assert_eq!(running_link_bw(!(0x1f << 18)), 0);
}

#[test]
fn link_bw_is_written_only_when_it_changes() {
    use crate::gpu::evo_v0205::REG_PDISP_CLK_REM_SOR0;
    let reg = REG_PDISP_CLK_REM_SOR0 + SOFF;
    let mut m = MockBar0::new();
    m.set(reg, 0x03d1_0040);
    assert_eq!(set_link_bw(&mut m, SOR, LinkRate::Hbr2), Ok(false));
    assert!(m.writes.is_empty());
    assert_eq!(set_link_bw(&mut m, SOR, LinkRate::Hbr), Ok(true));
    // Only bits 22:18 change: 0x14 -> 0x0a.
    assert_eq!(m.writes, vec![(reg, 0x03a9_0040)]);
    assert_eq!(set_link_bw(&mut m, SOR, LinkRate::Rbr), Ok(true));
    assert_eq!(m.last_write(reg), Some(0x0399_0040));
    assert_eq!(set_link_bw(&mut m, 8, LinkRate::Rbr), Err(INVALID_ARGUMENT));
}

#[test]
fn lane_count_touches_only_the_linkctl_lane_mask() {
    let lc = linkctl_reg(SOR, 0);
    let mut m = MockBar0::new();
    m.set(lc, 0x000f_4001);
    assert_eq!(set_lane_count(&mut m, SOR, 0, 2), Ok(0x3));
    assert_eq!(m.writes, vec![(lc, 0x0003_4001)]);
    m.writes.clear();
    assert_eq!(set_lane_count(&mut m, SOR, 0, 3), Err(NOT_SUPPORTED));
    assert!(m.writes.is_empty());
}
