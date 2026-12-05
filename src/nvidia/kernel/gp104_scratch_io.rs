//! Checked Pascal FB PRAMIN for the GP104 scratch transaction.
//! Uses the selector/readback discipline of rmapi_engine's checked PRAMIN
//! path. The borrowed register guard covers the whole selector transaction.

use core::ops::Range;

use nv_rs_core::gpu::{
    gp104_scratch::ScratchIo,
    legacy_hal::chip::{profile_for_pmc_boot, ChipId},
};

use crate::gpu::{GpuLease, LockedGpuRegisters};

const SELECTOR: u32 = 0x1700;
const APERTURE: u32 = 0x70_0000;
// See mmu/pramin.rs: the 24-bit base is in units of 64 KiB.
const OFFSET_MASK: u64 = 0xffff;
const BASE_MASK: u32 = 0x00ff_ffff;
const TARGET_MASK: u32 = 0x0300_0000;
const ADDRESS_LIMIT: u64 = 1 << 40;

type DetachCheck = fn(&mut LockedGpuRegisters) -> Result<(), i32>;

pub(crate) struct Gp104ScratchIo<'a> {
    pramin: CheckedPramin<&'a mut LockedGpuRegisters>,
    detach: Option<DetachCheck>,
}

impl<'a> Gp104ScratchIo<'a> {
    /// # Safety
    /// The caller holds power and exclusive PRAMIN access (including exclusion
    /// of live RM window users). The range is already reserved by this GPU's
    /// caller, outside protected VRAM, within the verified framebuffer limit.
    /// A detach checker, if supplied, must verify all device references to this
    /// reservation under the borrowed guard and keep them detached through
    /// restore. It must leave the CPU selector unchanged. Without a checker,
    /// Scratch::restore fails closed.
    pub(crate) unsafe fn attach(
        lease: &GpuLease,
        registers: &'a mut LockedGpuRegisters,
        reserved: Range<u64>,
        framebuffer_end: u64,
        detach: Option<DetachCheck>,
    ) -> Result<Self, i32> {
        if !registers.matches_gpu(lease) {
            return Err(-19);
        }
        let (pci, boot) = registers.probe_inputs()?;
        if pci.is_virtfn
            || !profile_for_pmc_boot(boot.boot0, boot.boot42)
                .is_some_and(|profile| profile.id == ChipId::Gp104)
        {
            return Err(-95);
        }
        Ok(Self {
            pramin: CheckedPramin::new(registers, reserved, framebuffer_end)?,
            detach,
        })
    }

    pub(crate) fn registers(&mut self) -> &mut LockedGpuRegisters {
        self.pramin.io
    }

    /// The caller must retain this on failure instead of accepting a new
    /// session's selector as the original. This is separate from VRAM detach.
    pub(crate) fn selector_fault(&self) -> Option<SelectorFault> {
        self.pramin.fault
    }

    /// Retry the pending selector restoration under the same register guard.
    pub(crate) fn recover_selector(&mut self) -> Result<(), i32> {
        self.pramin.recover_selector()
    }
}

impl ScratchIo<GpuLease> for Gp104ScratchIo<'_> {
    fn matches_owner(&self, owner: &GpuLease) -> bool {
        self.pramin.io.matches_gpu(owner)
    }

    fn read_word(&mut self, address: u64) -> Result<u32, i32> {
        self.pramin.read_word(address)
    }

    fn read_words(&mut self, address: u64, words: &mut [u32]) -> Result<(), i32> {
        self.pramin.read_words(address, words)
    }

    fn write_words(&mut self, address: u64, words: &[u32]) -> Result<(), i32> {
        self.pramin.write_words(address, words)
    }

    fn verify_detached(&mut self) -> Result<(), i32> {
        self.pramin.check_selector_fault()?;
        self.detach.ok_or(-95)?(self.pramin.io)
    }
}

trait Registers {
    fn read(&mut self, offset: u32) -> Result<u32, i32>;
    fn write(&mut self, offset: u32, value: u32) -> Result<(), i32>;
}

impl Registers for &mut LockedGpuRegisters {
    fn read(&mut self, offset: u32) -> Result<u32, i32> {
        LockedGpuRegisters::read(self, offset)
    }
    fn write(&mut self, offset: u32, value: u32) -> Result<(), i32> {
        LockedGpuRegisters::write(self, offset, value)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct SelectorFault {
    pub(crate) saved: u32,
    pub(crate) errno: i32,
}

struct CheckedPramin<R> {
    io: R,
    reserved: Range<u64>,
    fault: Option<SelectorFault>,
}

impl<R: Registers> CheckedPramin<R> {
    fn new(io: R, reserved: Range<u64>, framebuffer_end: u64) -> Result<Self, i32> {
        if (reserved.start | reserved.end) & 3 != 0
            || reserved.start >= reserved.end
            || reserved.end > framebuffer_end.min(ADDRESS_LIMIT)
        {
            return Err(-22);
        }
        Ok(Self {
            io,
            reserved,
            fault: None,
        })
    }

    fn check_span(&self, address: u64, words: usize) -> Result<(), i32> {
        let bytes = u64::try_from(words).ok().and_then(|n| n.checked_mul(4));
        if address & 3 != 0
            || address < self.reserved.start
            || bytes
                .filter(|&bytes| bytes != 0)
                .and_then(|bytes| address.checked_add(bytes))
                .is_none_or(|end| end > self.reserved.end)
        {
            return Err(-22);
        }
        self.check_selector_fault()
    }

    fn check_selector_fault(&self) -> Result<(), i32> {
        self.fault.map_or(Ok(()), |fault| Err(fault.errno))
    }

    fn read_selector(&mut self) -> Result<u32, i32> {
        let raw = self.io.read(SELECTOR)?;
        if raw == u32::MAX || raw >> 20 == 0xbad {
            return Err(-5);
        }
        Ok(raw)
    }

    fn set_selector(&mut self, expected: u32) -> Result<(), i32> {
        self.io.write(SELECTOR, expected)?;
        if self.read_selector()? != expected {
            return Err(-5);
        }
        Ok(())
    }

    fn restore_selector(&mut self, saved: u32) -> Result<(), i32> {
        match self.set_selector(saved) {
            Ok(()) => {
                self.fault = None;
                Ok(())
            }
            Err(errno) => {
                self.fault = Some(SelectorFault { saved, errno });
                Err(errno)
            }
        }
    }

    fn recover_selector(&mut self) -> Result<(), i32> {
        if let Some(fault) = self.fault {
            self.restore_selector(fault.saved)?;
        }
        Ok(())
    }

    fn with_window<T>(
        &mut self,
        operation: impl FnOnce(&mut Self, u32) -> Result<T, i32>,
    ) -> Result<T, i32> {
        let saved = self.read_selector()?;
        if saved & TARGET_MASK != 0 {
            return Err(-95);
        }
        let outcome = operation(self, saved);
        // Even a selector write that errors may have reached the device.
        // Always attempt restoration; retain both the first errno and any
        // unverified restore through selector_fault().
        let restored = self.restore_selector(saved);
        outcome.and_then(|value| restored.map(|()| value))
    }

    fn read_word(&mut self, address: u64) -> Result<u32, i32> {
        self.check_span(address, 1)?;
        self.with_window(|pramin, saved| {
            let selected = (saved & !BASE_MASK) | (address >> 16) as u32;
            pramin.set_selector(selected)?;
            // Like upstream pramin_read32_checked, this is VRAM payload:
            // a BAR access error is distinct from a legitimate all-ones word.
            pramin.io.read(APERTURE + (address & OFFSET_MASK) as u32)
        })
    }

    fn read_words(&mut self, address: u64, words: &mut [u32]) -> Result<(), i32> {
        self.check_span(address, words.len())?;
        self.with_window(|pramin, saved| {
            let mut selected = None;
            for (index, word) in words.iter_mut().enumerate() {
                let physical = address + index as u64 * 4;
                let selector = (saved & !BASE_MASK) | (physical >> 16) as u32;
                if selected != Some(selector) {
                    pramin.set_selector(selector)?;
                    selected = Some(selector);
                }
                *word = pramin.io.read(APERTURE + (physical & OFFSET_MASK) as u32)?;
            }
            Ok(())
        })
    }

    fn write_words(&mut self, address: u64, words: &[u32]) -> Result<(), i32> {
        self.check_span(address, words.len())?;
        self.with_window(|pramin, saved| {
            let mut selected = None;
            for (index, &word) in words.iter().enumerate() {
                let physical = address + index as u64 * 4;
                let selector = (saved & !BASE_MASK) | (physical >> 16) as u32;
                if selected != Some(selector) {
                    pramin.set_selector(selector)?;
                    selected = Some(selector);
                }
                pramin
                    .io
                    .write(APERTURE + (physical & OFFSET_MASK) as u32, word)?;
            }
            Ok(())
        })
    }
}
