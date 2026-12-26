#![allow(unused_unsafe)]
use std::{cell::Cell, mem::MaybeUninit};

use nv_rs_abi::NvStatus;
use nv_rs_core::gpu::{hbm_clock::*, registers::RegisterIo};

#[derive(Default)]
struct LockedGpuRegisters {
    late: bool,
    masked: bool,
    sbe: bool,
}

impl LockedGpuRegisters {
    fn pci_token(&self) -> u32 {
        1
    }
}

impl RegisterIo for LockedGpuRegisters {
    fn read32(&mut self, reg: u32) -> Result<u32, NvStatus> {
        let counter = if self.sbe {
            FBPA_ECC_SEC_COUNT_OFF
        } else {
            FBPA_ECC_DED_COUNT_OFF
        };
        let first = FBPA_ECC_BASE;
        let second = first + FBPA_ECC_STRIDE;
        Ok(
            if self.masked && self.late && reg == first + FBPA_ECC_STATUS_OFF {
                0xbadf_2010
            } else if (self.masked && reg == first + counter)
                || (self.late && reg == second + counter)
            {
                1
            } else {
                0
            },
        )
    }

    fn write32(&mut self, _: u32, _: u32) -> Result<(), NvStatus> {
        panic!("ECC sampling writes no register")
    }
}

thread_local! {
    static BACKOFF: Cell<Option<HbmBackoffReason>> = const { Cell::new(None) };
    static XID: Cell<(u64, u32)> = const { Cell::new((0, 0)) };
}

fn nv_rs_ecc_dbe_xid_log(_: u32, delta: u64, _: u64, _: u64, _: u32, places: u32) {
    XID.set((delta, places));
}

mod rmapi_node {
    use super::*;
    pub fn live_ecc_needs_expected_mask(_: u32) -> bool {
        false
    }
    pub fn ensure_live_ecc_expected_mask_for_pci(_: u32, _: u32) {}
    pub fn update_live_ecc(_: u32, _: &FbpaEccSnapshot) {}
    pub fn signal_hbm_instability(_: u32, reason: HbmBackoffReason) {
        BACKOFF.set(Some(reason));
    }
}

/* POLL */

const SEED_BEFORE_RAISE: bool = /* PRESEED */ false;

#[test]
fn a_new_dbe_is_visible_when_another_subpartition_is_unreadable() {
    let mut regs = LockedGpuRegisters {
        masked: true,
        ..Default::default()
    };
    let mut storage = MaybeUninit::uninit();
    let history = init_hbm_ecc(&mut storage);
    let seed = poll_and_publish_ecc(&mut regs, history);
    assert_eq!(seed.dbe, 1);
    regs.late = true;
    report_hbm_ecc_backoff(&mut regs, history, 0x400, 78);
    assert_eq!(XID.get(), (1, 1 << 2));
    assert_eq!(BACKOFF.get(), Some(HbmBackoffReason::EccDbe));
    assert_eq!(history.dbe[0][0], 1);
    BACKOFF.set(None);
    report_hbm_ecc_backoff(&mut regs, history, 0x400, 78);
    assert_eq!(BACKOFF.get(), None);
}

#[test]
fn a_new_sbe_is_visible_when_another_subpartition_is_unreadable() {
    let mut regs = LockedGpuRegisters {
        masked: true,
        sbe: true,
        ..Default::default()
    };
    let mut storage = MaybeUninit::uninit();
    let history = init_hbm_ecc(&mut storage);
    assert_eq!(poll_and_publish_ecc(&mut regs, history).sbe, 1);
    regs.late = true;
    report_hbm_ecc_backoff(&mut regs, history, 0x400, 78);
    assert_eq!(BACKOFF.get(), Some(HbmBackoffReason::EccSbe));
    assert_eq!(XID.get(), (0, 0));
    assert_eq!(history.sbe[0][0], 1);
}

#[test]
fn the_first_dbe_from_a_raised_clock_is_not_part_of_the_seed() {
    let mut regs = LockedGpuRegisters {
        late: !SEED_BEFORE_RAISE,
        ..Default::default()
    };
    let mut storage = MaybeUninit::uninit();
    let history = init_hbm_ecc(&mut storage);
    poll_and_publish_ecc(&mut regs, history);
    regs.late = true;
    report_hbm_ecc_backoff(&mut regs, history, 0x400, 78);
    assert_eq!(XID.get(), (1, 1 << 2));
    assert_eq!(BACKOFF.get(), Some(HbmBackoffReason::EccDbe));
}
