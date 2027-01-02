use super::*;
extern crate std;
use std::collections::BTreeMap;

/// Two GPCs with 1 and 2 TPCs, every SM halted.
fn halted() -> BTreeMap<u32, u32> {
    let mut regs = BTreeMap::from([
        (FECS_FS, 0x0010_0002),
        (GPC0_FS_GPC, 1),
        (GPC0_FS_GPC + 0x8000, 2),
    ]);
    for at in [0, 0x80, 0x8000, 0x8080, 0x8800, 0x8880] {
        regs.insert(SM0_DBGR_STATUS0 + at, 0x11);
    }
    regs
}

#[test]
fn sms_have_halted_only_when_each_reports_locked_down() {
    let regs = halted();
    assert_eq!(sm_running(|reg| regs.get(&reg).copied()), Some(false));
    for at in [0, 0x80, 0x8000, 0x8080, 0x8800, 0x8880] {
        let mut one_runs = regs.clone();
        one_runs.insert(SM0_DBGR_STATUS0 + at, 0x1);
        assert_eq!(
            sm_running(|reg| one_runs.get(&reg).copied()),
            Some(true),
            "{at:#x}"
        );
        for unknown in [None, Some(0xbadf_1100), Some(u32::MAX)] {
            let read = |reg| {
                if reg == SM0_DBGR_STATUS0 + at {
                    unknown
                } else {
                    regs.get(&reg).copied()
                }
            };
            assert_eq!(sm_running(read), None, "{at:#x}");
        }
    }
}

#[test]
fn one_sm_that_is_locked_down_is_found_wherever_it_is() {
    let mut regs = halted();
    for (&reg, word) in regs.iter_mut() {
        if reg != FECS_FS && reg & 0x7fff != GPC0_FS_GPC & 0x7fff {
            *word = 0x1;
        }
    }
    assert_eq!(any_sm_locked(|reg| regs.get(&reg).copied()), Some(false));
    for at in [0, 0x80, 0x8000, 0x8080, 0x8800, 0x8880] {
        let mut one_locked = regs.clone();
        one_locked.insert(SM0_DBGR_STATUS0 + at, 0x11);
        assert_eq!(
            any_sm_locked(|reg| one_locked.get(&reg).copied()),
            Some(true),
            "{at:#x}"
        );
    }
    // SM0 must be readable; a word of another SM that is not ends the walk.
    for unknown in [None, Some(0xbadf_1100), Some(u32::MAX)] {
        for (at, expected) in [(0, None), (0x80, Some(false))] {
            let read = |reg| {
                if reg == SM0_DBGR_STATUS0 + at {
                    unknown
                } else {
                    regs.get(&reg).copied()
                }
            };
            assert_eq!(any_sm_locked(read), expected, "{at:#x}");
        }
    }
}

#[test]
fn a_gpu_that_names_no_sm_is_unknown_not_halted() {
    assert_eq!(sm_running(|_| Some(0)), None);
}

#[test]
fn only_the_pbdmas_of_the_runlist_count() {
    let mut regs: BTreeMap<u32, u32> = (0..14)
        .flat_map(|p| {
            [
                (PBDMA_MAP + 4 * p, 1 << p.min(3)),
                (PBDMA_STATUS + 4 * p, 0),
            ]
        })
        .collect();
    regs.insert(PBDMA_STATUS + 4, 0x3001);
    assert_eq!(pbdma_loaded(0, |reg| regs.get(&reg).copied()), Some(false));
    assert_eq!(pbdma_loaded(1, |reg| regs.get(&reg).copied()), Some(true));
    // valid, loading, saving, switching
    for status in [0x3003, 0xb000, 0xd003, 0xf003] {
        regs.insert(PBDMA_STATUS, status);
        assert_eq!(
            pbdma_loaded(0, |reg| regs.get(&reg).copied()),
            Some(true),
            "{status:#x}"
        );
    }
    regs.remove(&PBDMA_STATUS);
    assert_eq!(pbdma_loaded(0, |reg| regs.get(&reg).copied()), None);
    // No PBDMA serves runlist 4, or none at all: nothing was checked.
    assert_eq!(pbdma_loaded(4, |reg| regs.get(&reg).copied()), None);
    assert_eq!(pbdma_loaded(0, |_| Some(0)), None);
    // A fault word is no answer, also where its bits would say "not of this runlist" or "not loaded".
    regs.insert(PBDMA_STATUS, 0);
    assert_eq!(pbdma_loaded(0, |reg| regs.get(&reg).copied()), Some(false));
    for reg in [PBDMA_MAP, PBDMA_STATUS] {
        for word in [0xbadf_1100, 0xbad0_0100, u32::MAX] {
            let read = |at| {
                if at == reg {
                    Some(word)
                } else {
                    regs.get(&at).copied()
                }
            };
            assert_eq!(pbdma_loaded(0, read), None, "{reg:#x} {word:#x}");
        }
    }
}

#[test]
fn stop_and_resume_keep_the_other_debugger_bits() {
    assert_eq!(stop_word(0x1c00), 0x8000_1c01);
    assert!(is_stopped(0x8000_1c01) && !is_stopped(0x4000_1c01));
    assert_eq!(resume_words(0x1c01), [0x1c01, 0x4000_1c01]);
    assert_eq!(resume_words(0x8000_1c01), [0x1c01, 0x4000_1c01]);
}
