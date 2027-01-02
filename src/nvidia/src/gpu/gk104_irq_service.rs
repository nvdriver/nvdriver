//! Storm-guarded GK104 legacy PMC / PFIFO / PGRAPH / FECS / PDISP interrupt servicer.
//!
//! Separated from `gv100_irq_service` so Kepler's direct 2-bit master enable
//! (`NV_PMC_INTR_EN_0` = `0x140`, `0` masked / `1` hardware IRQs), FECS error
//! capture (`0x40_9c18` / `0x40_9814` / `0x40_9808` / `0x40_980c` / `0x40_9810`),
//! and `gk104_disp_super` supervisor stop acknowledgement stay isolated from the
//! Pascal+/Volta W1S/W1C (`0x160`/`0x180`) path.

use crate::gpu::bar0_poll::is_pri_fault_word;
use crate::gpu::gk104_disp_super;
use crate::gpu::gv100_irq_service::{
    PMC_BIT_PFIFO, PMC_BIT_PGRAPH, PMC_INTR_0, PMC_INTR_EN_0, XVE_EOI,
};
use crate::gpu::registers::RegisterIo;
use nv_rs_abi::NvStatus;

/// `NV_PMC_INTR_0` bit 26 (`PDISP`).
pub const NV_PMC_INTR_PDISP_BIT: u32 = 1 << 26;

const PFIFO_INTR_0: u32 = 0x0000_2100;
const PGRAPH_INTR: u32 = 0x0040_0100;
const PGRAPH_INTR_FECS_ERROR: u32 = 0x0008_0000;
const PGRAPH_FIFO: u32 = 0x0040_0500;
const PGRAPH_FIFO_ENABLE_ALL: u32 = 0x0001_0001;
const PGRAPH_FECS_POP_FWMTHD: u32 = 0x0040_0144;
const PGRAPH_FECS_IRQ_CLEAR: u32 = 0x0040_9004;
const PGRAPH_FECS_IRQ_STAT: u32 = 0x0040_9008;
const PGRAPH_FECS_CTXCTL_CLASS: u32 = 0x0040_9808;
const PGRAPH_FECS_CTXCTL_ADDR: u32 = 0x0040_980c;
const PGRAPH_FECS_CTXCTL_DATA: u32 = 0x0040_9810;
const PGRAPH_FECS_CTXCTL_CODE: u32 = 0x0040_9814;
const PGRAPH_FECS_INTR: u32 = 0x0040_9c18;
const PGRAPH_FECS_INTR_CLEAR: u32 = 0x0040_9c20;

/// FECS mailbox error code for invalid/unhandled firmware method
/// (`nouveau` `v7.0` `drivers/gpu/drm/nouveau/nvkm/engine/gr/fuc/os.h:7`).
pub const FECS_E_BAD_FWMTHD: u32 = 0x0000_0003;
/// Marker bit in [`Gk104IrqOutcome::fecs_err_info`] indicating a decoded FECS error.
pub const FECS_ERR_VALID: u32 = 1 << 31;

/// Packs `FECS_E_BAD_FWMTHD` error fields from `0x40_9814` / `0x40_9808` / `0x40_980c`
/// into `(fecs_err_info, fecs_err_mthd)`.
pub const fn pack_fecs_bad_fwmthd(code: u32, class: u32, addr: u32) -> (u32, u32) {
    let subc = (addr >> 16) & 0x7;
    let mthd = addr & 0x3ffc;
    (
        FECS_ERR_VALID | (subc << 16) | (code & 0xffff),
        ((class & 0xffff) << 16) | mthd,
    )
}

/// Result of one GK104 storm-guarded IRQ service pass.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Gk104IrqOutcome {
    pub pfifo_serviced: u32,
    pub pgraph_serviced: u32,
    /// GK104 display supervisor stops acknowledged by this pass (bits 0..3).
    pub display_stops: u32,
    pub fecs_err_info: u32,
    pub fecs_err_mthd: u32,
    pub fecs_err_data: u32,
    pub stuck_mask: u32,
    pub rearmed_mask: u32,
}

/// Stateful storm-guarded GK104 interrupt servicer using direct `NV_PMC_INTR_EN_0` (`0x140`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gk104IrqServicer {
    pub active_mask: u32,
    pub stuck_mask: u32,
    pub total_serviced: u32,
}

impl Gk104IrqServicer {
    pub const fn new(initial_mask: u32) -> Self {
        Self {
            active_mask: initial_mask,
            stuck_mask: 0,
            total_serviced: 0,
        }
    }

    /// Masks all hardware interrupts via direct `NV_PMC_INTR_EN_0 = 0` and verifies readback.
    pub fn mask_hw(io: &mut impl RegisterIo) -> Result<(), NvStatus> {
        io.write32(PMC_INTR_EN_0, 0)?;
        let en = io.read32(PMC_INTR_EN_0)?;
        if is_pri_fault_word(en) || en != 0 {
            return Err(NvStatus(0x40));
        }
        Ok(())
    }

    /// Re-enables active hardware interrupts after EOI via `NV_PMC_INTR_EN_0 = 1`.
    pub fn unmask_hw(&self, io: &mut impl RegisterIo) -> Result<(), NvStatus> {
        if self.active_mask == 0 {
            return Ok(());
        }
        io.write32(XVE_EOI, 0)?;
        io.write32(PMC_INTR_EN_0, 1)?;
        let en = io.read32(PMC_INTR_EN_0)?;
        if is_pri_fault_word(en) || (en & 1) == 0 {
            return Err(NvStatus(0x40));
        }
        Ok(())
    }

    /// Hardirq top-half: checks `NV_PMC_INTR_0 & active_mask`; masks `0x140 = 0` on match.
    pub fn top_half(&self, io: &mut impl RegisterIo) -> Result<bool, NvStatus> {
        if self.active_mask == 0 {
            return Ok(false);
        }
        let intr = io.read32(PMC_INTR_0)?;
        if is_pri_fault_word(intr) {
            return Err(NvStatus(0x40));
        }
        if (intr & self.active_mask) == 0 {
            return Ok(false);
        }
        Self::mask_hw(io)?;
        Ok(true)
    }

    /// Threaded bottom-half: acknowledges PDISP supervisor stops, PFIFO, and PGRAPH/FECS
    /// interrupts, quarantines any bits that remain asserted in `NV_PMC_INTR_0`, and re-arms
    /// `NV_PMC_INTR_EN_0 = 1` only if non-stuck sources remain.
    pub fn thread_service(
        &mut self,
        io: &mut impl RegisterIo,
    ) -> Result<Gk104IrqOutcome, NvStatus> {
        let mut outcome = Gk104IrqOutcome::default();

        if (self.active_mask & NV_PMC_INTR_PDISP_BIT) != 0 {
            outcome.display_stops |= gk104_disp_super::ack_supervisor_irq(io)?;
        }

        if (self.active_mask & PMC_BIT_PFIFO) != 0 {
            let fifo = io.read32(PFIFO_INTR_0)?;
            if is_pri_fault_word(fifo) {
                return Err(NvStatus(0x40));
            }
            if fifo != 0 {
                io.write32(PFIFO_INTR_0, fifo)?;
                outcome.pfifo_serviced |= fifo;
            }
        }

        if (self.active_mask & PMC_BIT_PGRAPH) != 0 {
            let gr_intr = io.read32(PGRAPH_INTR)?;
            if is_pri_fault_word(gr_intr) {
                return Err(NvStatus(0x40));
            }
            if gr_intr != 0 {
                outcome.pgraph_serviced |= gr_intr;
                if (gr_intr & PGRAPH_INTR_FECS_ERROR) != 0 {
                    // Capture FECS ctxctl error registers BEFORE acknowledging `0x409004`/`0x409c20`
                    // (`nouveau` `v7.0` `gr/gf100.c:1567-1589`, `gf100_gr_ctxctl_isr`).
                    let fecs_intr = io.read32(PGRAPH_FECS_INTR)?;
                    if is_pri_fault_word(fecs_intr) {
                        return Err(NvStatus(0x40));
                    }
                    if (fecs_intr & 1) != 0 {
                        let code = io.read32(PGRAPH_FECS_CTXCTL_CODE)?;
                        if code == FECS_E_BAD_FWMTHD {
                            let class = io.read32(PGRAPH_FECS_CTXCTL_CLASS)?;
                            let addr = io.read32(PGRAPH_FECS_CTXCTL_ADDR)?;
                            let data = io.read32(PGRAPH_FECS_CTXCTL_DATA)?;
                            if outcome.fecs_err_info == 0 {
                                let (info, mthd) = pack_fecs_bad_fwmthd(code, class, addr);
                                outcome.fecs_err_info = info;
                                outcome.fecs_err_mthd = mthd;
                                outcome.fecs_err_data = data;
                            }
                        } else if outcome.fecs_err_info == 0 {
                            outcome.fecs_err_info = FECS_ERR_VALID | (code & 0xffff);
                        }
                    }
                    let fecs_irq = io.read32(PGRAPH_FECS_IRQ_STAT)?;
                    if !is_pri_fault_word(fecs_irq) && fecs_irq != 0 {
                        io.write32(PGRAPH_FECS_IRQ_CLEAR, fecs_irq)?;
                    }
                    if fecs_intr != 0 {
                        io.write32(PGRAPH_FECS_INTR_CLEAR, fecs_intr)?;
                    }
                    // `nouveau` `v7.0` `gr/gf100.c:496` (`gf100_gr_init_main_0`): retained to
                    // unstall GRFIFO after FECS errors observed on live GK104 silicon.
                    io.write32(PGRAPH_FECS_POP_FWMTHD, 0)?;
                }
                io.write32(PGRAPH_INTR, gr_intr)?;
                let ctl = io.read32(PGRAPH_FIFO)?;
                if is_pri_fault_word(ctl) {
                    return Err(NvStatus(0x40));
                }
                if (ctl & PGRAPH_FIFO_ENABLE_ALL) != PGRAPH_FIFO_ENABLE_ALL {
                    io.write32(PGRAPH_FIFO, ctl | PGRAPH_FIFO_ENABLE_ALL)?;
                }
            }
        }

        let tail = io.read32(PMC_INTR_0)?;
        if is_pri_fault_word(tail) {
            return Err(NvStatus(0x40));
        }
        let remaining = tail & self.active_mask;
        if remaining != 0 {
            self.active_mask &= !remaining;
            self.stuck_mask |= remaining;
            Self::mask_hw(io)?;
        }
        outcome.stuck_mask = self.stuck_mask;
        outcome.rearmed_mask = self.active_mask;
        self.total_serviced = self.total_serviced.saturating_add(
            u32::from(outcome.pfifo_serviced != 0)
                + u32::from(outcome.pgraph_serviced != 0)
                + u32::from(outcome.display_stops != 0),
        );

        if self.active_mask != 0 {
            self.unmask_hw(io)?;
        }
        Ok(outcome)
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::collections::BTreeMap;

    struct MockGk104 {
        regs: BTreeMap<u32, u32>,
        err_reads_before_clear: u32,
        cleared: bool,
        popped_fwmthd: bool,
        stuck_pmc: u32,
    }

    impl MockGk104 {
        fn new() -> Self {
            Self {
                regs: BTreeMap::new(),
                err_reads_before_clear: 0,
                cleared: false,
                popped_fwmthd: false,
                stuck_pmc: 0,
            }
        }
    }

    impl RegisterIo for MockGk104 {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            match offset {
                PMC_INTR_0 => {
                    let mut pmc = self.stuck_pmc;
                    if self.regs.get(&PGRAPH_INTR).copied().unwrap_or(0) != 0 {
                        pmc |= PMC_BIT_PGRAPH;
                    }
                    if self.regs.get(&PFIFO_INTR_0).copied().unwrap_or(0) != 0 {
                        pmc |= PMC_BIT_PFIFO;
                    }
                    Ok(pmc)
                }
                PGRAPH_FECS_CTXCTL_CODE
                | PGRAPH_FECS_CTXCTL_CLASS
                | PGRAPH_FECS_CTXCTL_ADDR
                | PGRAPH_FECS_CTXCTL_DATA => {
                    if !self.cleared {
                        self.err_reads_before_clear += 1;
                    }
                    Ok(self.regs.get(&offset).copied().unwrap_or(0))
                }
                _ => Ok(self.regs.get(&offset).copied().unwrap_or(0)),
            }
        }

        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            match offset {
                PGRAPH_FECS_IRQ_CLEAR => {
                    self.cleared = true;
                    let cur = self.regs.get(&PGRAPH_FECS_IRQ_STAT).copied().unwrap_or(0);
                    self.regs.insert(PGRAPH_FECS_IRQ_STAT, cur & !value);
                }
                PGRAPH_FECS_INTR_CLEAR => {
                    self.cleared = true;
                    let cur = self.regs.get(&PGRAPH_FECS_INTR).copied().unwrap_or(0);
                    self.regs.insert(PGRAPH_FECS_INTR, cur & !value);
                }
                PGRAPH_FECS_POP_FWMTHD => self.popped_fwmthd = true,
                PGRAPH_INTR | PFIFO_INTR_0 => {
                    let cur = self.regs.get(&offset).copied().unwrap_or(0);
                    self.regs.insert(offset, cur & !value);
                }
                _ => {
                    self.regs.insert(offset, value);
                }
            }
            Ok(())
        }
    }

    #[test]
    fn captures_bad_fwmthd_before_ack_and_reenables_grfifo_and_pmc() {
        let mut gpu = MockGk104::new();
        gpu.regs.insert(PMC_INTR_EN_0, 1);
        gpu.regs.insert(PGRAPH_INTR, PGRAPH_INTR_FECS_ERROR);
        gpu.regs.insert(PGRAPH_FECS_IRQ_STAT, 0x0500);
        gpu.regs.insert(PGRAPH_FECS_INTR, 0x0003);
        gpu.regs.insert(PGRAPH_FECS_CTXCTL_CODE, FECS_E_BAD_FWMTHD);
        gpu.regs.insert(PGRAPH_FECS_CTXCTL_CLASS, 0xa0c0);
        gpu.regs.insert(PGRAPH_FECS_CTXCTL_ADDR, (3 << 16) | 0x0510);
        gpu.regs.insert(PGRAPH_FECS_CTXCTL_DATA, 0xdead_beef);
        gpu.regs.insert(PGRAPH_FIFO, 0x0000_0001);

        let mut svc = Gk104IrqServicer::new(PMC_BIT_PGRAPH);
        assert!(svc.top_half(&mut gpu).unwrap());
        assert_eq!(gpu.regs[&PMC_INTR_EN_0], 0);

        let outcome = svc.thread_service(&mut gpu).unwrap();
        assert_eq!(gpu.err_reads_before_clear, 4);
        assert_eq!(gpu.regs[&PGRAPH_FECS_IRQ_STAT], 0);
        assert_eq!(gpu.regs[&PGRAPH_FECS_INTR], 0);
        assert!(gpu.popped_fwmthd);
        assert_eq!(gpu.regs[&PGRAPH_INTR], 0);
        assert_eq!(gpu.regs[&PGRAPH_FIFO], PGRAPH_FIFO_ENABLE_ALL);
        assert_eq!(gpu.regs[&PMC_INTR_EN_0], 1);
        assert_eq!(outcome.pgraph_serviced, PGRAPH_INTR_FECS_ERROR);
        assert_eq!(outcome.fecs_err_info, FECS_ERR_VALID | (3 << 16) | 3);
        assert_eq!(outcome.fecs_err_mthd, 0xa0c0_0510);
        assert_eq!(outcome.fecs_err_data, 0xdead_beef);
        assert_eq!(outcome.stuck_mask, 0);
        assert_eq!(outcome.rearmed_mask, PMC_BIT_PGRAPH);
    }

    #[test]
    fn captures_non_fwmthd_fecs_error_and_quarantines_stuck_pmc_bit() {
        let mut gpu = MockGk104::new();
        gpu.regs.insert(PMC_INTR_EN_0, 1);
        gpu.regs.insert(PGRAPH_INTR, PGRAPH_INTR_FECS_ERROR);
        gpu.regs.insert(PGRAPH_FECS_INTR, 0x0001);
        gpu.regs.insert(PGRAPH_FECS_CTXCTL_CODE, 0x0002);
        gpu.regs.insert(PGRAPH_FIFO, PGRAPH_FIFO_ENABLE_ALL);
        gpu.stuck_pmc = PMC_BIT_PGRAPH;

        let mut svc = Gk104IrqServicer::new(PMC_BIT_PGRAPH);
        assert!(svc.top_half(&mut gpu).unwrap());
        let outcome = svc.thread_service(&mut gpu).unwrap();
        assert_eq!(outcome.fecs_err_info, FECS_ERR_VALID | 2);
        assert_eq!(outcome.fecs_err_mthd, 0);
        assert_eq!(outcome.fecs_err_data, 0);
        assert_eq!(outcome.stuck_mask, PMC_BIT_PGRAPH);
        assert_eq!(outcome.rearmed_mask, 0);
        assert_eq!(gpu.regs[&PMC_INTR_EN_0], 0);
    }
}
