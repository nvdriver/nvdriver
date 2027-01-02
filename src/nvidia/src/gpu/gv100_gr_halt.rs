//! Brings a GV100's GR engine to rest before its reset: every SM halted, no PBDMA with a context loaded.
//!
//! Registers and order are those of NVIDIA's nvgpu (`hw_gr_gv100.h`, `hw_fifo_gv100.h`):
//! `gv11b_gr_suspend_all_sms` raises the stop trigger of all SMs and waits until each reports
//! `LOCKED_DOWN`, and `gv11b_fifo_teardown_ch_tsg` preempts the runlist before the engine reset "to kick all
//! work off, and cancel any context load which may be pending".
use super::bar0_poll::is_pri_fault_word;

/// `NV_PGRAPH_PRI_GPC0_TPC0_SM0_DBGR_CONTROL0`; the SMs of a GPU all have the same value.
pub const SM0_DBGR_CONTROL0: u32 = 0x50_4704;
/// `NV_PGRAPH_PRI_GPCS_TPCS_SMS_DBGR_CONTROL0`: a write goes to every SM.
pub const SMS_DBGR_CONTROL0: u32 = 0x41_9e84;
/// `NV_PGRAPH_PRI_GPC0_TPC0_SM0_DBGR_STATUS0`.
pub const SM0_DBGR_STATUS0: u32 = 0x50_4700;
const DEBUGGER_MODE_ON: u32 = 1;
const RUN_TRIGGER: u32 = 1 << 30;
const STOP_TRIGGER: u32 = 1 << 31;
const LOCKED_DOWN: u32 = 1 << 4;
/// `gr_fecs_fs`, bits 4:0: number of GPCs.
pub const FECS_FS: u32 = 0x40_9604;
/// `gr_gpc0_fs_gpc`, bits 4:0: number of TPCs in the GPC.
pub const GPC0_FS_GPC: u32 = 0x50_2608;
const GPC_STRIDE: u32 = 0x8000;
const TPC_STRIDE: u32 = 0x800;
const SM_STRIDE: u32 = 0x80;
const SMS_PER_TPC: u32 = 2;
/// `fifo_pbdma_map`: the runlists a PBDMA serves, one bit each.
pub const PBDMA_MAP: u32 = 0x2390;
/// `fifo_pbdma_status`; `CHAN_STATUS` (bits 15:13) is 0 while no channel is loaded.
pub const PBDMA_STATUS: u32 = 0x3080;
const PBDMA_CHAN_STATUS: u32 = 7 << 13;
const PBDMAS: u32 = 14;

/// The `DBGR_CONTROL0` word that halts the SMs, from the present one.
pub const fn stop_word(control: u32) -> u32 {
    (control & !RUN_TRIGGER) | STOP_TRIGGER | DEBUGGER_MODE_ON
}

/// Whether `DBGR_CONTROL0` has the stop trigger set.
pub const fn is_stopped(control: u32) -> bool {
    control & STOP_TRIGGER != 0
}

/// The two words that let halted SMs run again, from the word that was there before the halt.
pub const fn resume_words(control: u32) -> [u32; 2] {
    let idle = control & !(STOP_TRIGGER | RUN_TRIGGER);
    [idle, idle | RUN_TRIGGER]
}

/// The word for [`resume_words`] when a halt was left behind, from what the SMs report while no one uses the
/// GPU. A set stop trigger is of [`stop_word`], which also turned debugger mode on. Without it, an SM that is
/// still locked down (`locked`) waits for the run trigger. `None` when no SM is halted.
pub const fn left_halted(control: u32, locked: bool) -> Option<u32> {
    if is_stopped(control) {
        Some(control & !(STOP_TRIGGER | DEBUGGER_MODE_ON))
    } else if locked {
        Some(control)
    } else {
        None
    }
}

/// Whether an SM is locked down. SM0 alone does not tell: with an MMU fault pending it never halts, while the
/// others may have. `None` when SM0's word could not be read. Of the other SMs, the walk ends at the first
/// word that could not be read, and what was seen up to there counts.
pub fn any_sm_locked(mut read: impl FnMut(u32) -> Option<u32>) -> Option<bool> {
    let mut read = |reg| read(reg).filter(|&word| !is_pri_fault_word(word));
    if read(SM0_DBGR_STATUS0)? & LOCKED_DOWN != 0 {
        return Some(true);
    }
    let mut walk = || {
        for gpc in 0..read(FECS_FS)? & 0x1f {
            for tpc in 0..read(GPC0_FS_GPC + gpc * GPC_STRIDE)? & 0x1f {
                for sm in 0..SMS_PER_TPC {
                    let at = gpc * GPC_STRIDE + tpc * TPC_STRIDE + sm * SM_STRIDE;
                    if read(SM0_DBGR_STATUS0 + at)? & LOCKED_DOWN != 0 {
                        return Some(());
                    }
                }
            }
        }
        None
    };
    Some(walk().is_some())
}

/// Whether an SM has not halted yet. `None` when a word could not be read or the GPU names no SM.
pub fn sm_running(mut read: impl FnMut(u32) -> Option<u32>) -> Option<bool> {
    let mut read = |reg| read(reg).filter(|&word| !is_pri_fault_word(word));
    let gpcs = read(FECS_FS)? & 0x1f;
    let mut sms = 0u32;
    for gpc in 0..gpcs {
        let tpcs = read(GPC0_FS_GPC + gpc * GPC_STRIDE)? & 0x1f;
        for tpc in 0..tpcs {
            for sm in 0..SMS_PER_TPC {
                let at = gpc * GPC_STRIDE + tpc * TPC_STRIDE + sm * SM_STRIDE;
                if read(SM0_DBGR_STATUS0 + at)? & LOCKED_DOWN == 0 {
                    return Some(true);
                }
                sms += 1;
            }
        }
    }
    (sms != 0).then_some(false)
}

/// Whether a PBDMA that serves `runlist` has a channel loaded, or is loading or saving one. `None` when a word
/// could not be read or no PBDMA serves the runlist.
pub fn pbdma_loaded(runlist: u32, mut read: impl FnMut(u32) -> Option<u32>) -> Option<bool> {
    let mut read = |reg| read(reg).filter(|&word| !is_pri_fault_word(word));
    let bit = 1u32.checked_shl(runlist)?;
    let mut serves = false;
    for pbdma in 0..PBDMAS {
        if read(PBDMA_MAP + 4 * pbdma)? & bit == 0 {
            continue;
        }
        if read(PBDMA_STATUS + 4 * pbdma)? & PBDMA_CHAN_STATUS != 0 {
            return Some(true);
        }
        serves = true;
    }
    serves.then_some(false)
}

#[cfg(test)]
#[path = "gv100_gr_halt_tests.rs"]
mod tests;
