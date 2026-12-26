//! Methods on the software subchannels 5 to 7 (`NV_PPBDMA_INTR_0_DEVICE`).
//!
//! No engine executes such a method. The PBDMA stops at it and raises `INTR_0` bit 23; the driver does what the method
//! asks for, replaces it with a NOP and clears the interrupt (GV100 `dev_pbdma.ref`, `INTR_0_DEVICE`; stock 580.178.04
//! `_nv028254rm` on GM107 to GV100 [A]). Until then the channel stands still, a preempt of it does not complete and
//! PFIFO does not finish an update of its runlist.
//!
//! [`take`] only moves the methods out of the PBDMA, which needs none of the RM tables. [`crate::rmapi::disp_sw`] runs
//! them.
use crate::gpu::{
    bar0_poll::is_pri_fault_word,
    gv100_irq_service::{
        PPBDMA_CHANNEL_BASE, PPBDMA_INTR_0_BASE, PPBDMA_INTR_0_DEVICE, PPBDMA_METHOD0_BASE,
        PPBDMA_METHOD_NOP, PPBDMA_STRIDE,
    },
    registers::RegisterIo,
};
use nv_rs_abi::NvStatus;

/// `NV_PPBDMA_METHOD0` to `METHOD3`: the methods that the PBDMA has decoded.
const SLOTS: usize = 4;
const METHOD_VALID: u32 = 0x8000_0000;
/// The lowest software subchannel.
const FIRST_SOFTWARE: u8 = 5;
/// Methods up to this byte address, except `SET_OBJECT` (0), are for the host itself on any subchannel.
const LAST_HOST_METHOD: u16 = 0x80;

/// One method for the software engine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Method {
    /// 5 to 7.
    pub subchannel: u8,
    /// Byte address in the class; 0 is `SET_OBJECT`.
    pub address: u16,
    pub data: u32,
}

/// The software methods that one PBDMA held.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Batch {
    /// ChID of the channel that sent them.
    pub channel: u32,
    slots: [Option<Method>; SLOTS],
}

impl Batch {
    const EMPTY: Self = Self {
        channel: 0,
        slots: [None; SLOTS],
    };

    /// At most four methods of `channel`.
    #[cfg(test)]
    pub(crate) fn of(channel: u32, methods: &[Method]) -> Self {
        let mut batch = Self::EMPTY;
        batch.channel = channel;
        for (slot, method) in batch.slots.iter_mut().zip(methods) {
            *slot = Some(*method);
        }
        batch
    }

    /// In the order the channel sent them.
    pub fn methods(&self) -> impl Iterator<Item = Method> + '_ {
        self.slots.iter().flatten().copied()
    }
}

/// Takes the software methods that stop PBDMA `pbdma` and lets it go on. `None` when it waits for none.
///
/// As stock, one pass handles those of all four slots, also behind methods for an engine, up to the first host method
/// or `SET_OBJECT` of an engine.
pub fn take(io: &mut impl RegisterIo, pbdma: u32) -> Result<Option<Batch>, NvStatus> {
    let base = pbdma * PPBDMA_STRIDE;
    let pending = io.read32(PPBDMA_INTR_0_BASE + base)?;
    if is_pri_fault_word(pending) || pending & PPBDMA_INTR_0_DEVICE == 0 {
        return Ok(None);
    }
    let mut batch = Batch::EMPTY;
    batch.channel = io.read32(PPBDMA_CHANNEL_BASE + base)? & 0xfff;
    for (index, slot) in (0..).zip(&mut batch.slots) {
        let method = PPBDMA_METHOD0_BASE + base + index * 8;
        let word = io.read32(method)?;
        if word & METHOD_VALID == 0 {
            continue;
        }
        let (subchannel, address) = ((word >> 16 & 7) as u8, (word & 0x3ffc) as u16);
        let software = subchannel >= FIRST_SOFTWARE;
        if (1..=LAST_HOST_METHOD).contains(&address) || (address == 0 && !software) {
            break;
        }
        if software {
            *slot = Some(Method {
                subchannel,
                address,
                data: io.read32(method + 4)?,
            });
            io.write32(method, PPBDMA_METHOD_NOP)?;
            io.write32(method + 4, 0)?;
        }
    }
    io.write32(PPBDMA_INTR_0_BASE + base, PPBDMA_INTR_0_DEVICE)?;
    Ok(Some(batch))
}

/// Taken methods that wait for the RM tables, oldest first.
pub struct Backlog {
    batches: [Batch; Self::ROOM],
    first: usize,
    count: usize,
}

impl Backlog {
    /// The channels of a program can send some while the driver waits for another channel.
    const ROOM: usize = 16;

    pub const fn new() -> Self {
        Self {
            batches: [Batch::EMPTY; Self::ROOM],
            first: 0,
            count: 0,
        }
    }

    pub fn clear(&mut self) {
        self.count = 0;
    }

    pub const fn is_full(&self) -> bool {
        self.count == Self::ROOM
    }

    /// The caller has made sure that there is room ([`Self::is_full`]).
    pub fn push(&mut self, batch: Batch) {
        if !self.is_full() {
            self.batches[(self.first + self.count) % Self::ROOM] = batch;
            self.count += 1;
        }
    }

    pub fn pop(&mut self) -> Option<Batch> {
        if self.count == 0 {
            return None;
        }
        let batch = self.batches[self.first];
        self.first = (self.first + 1) % Self::ROOM;
        self.count -= 1;
        Some(batch)
    }

    /// Forgets the methods of `channel`, which is gone: its ChID can be used again.
    pub fn drop_channel(&mut self, channel: u32) {
        for batch in &mut self.batches {
            if batch.channel == channel {
                *batch = Batch::EMPTY;
            }
        }
    }
}

impl Default for Backlog {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
#[path = "sw_method_tests.rs"]
mod tests;
