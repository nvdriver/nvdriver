//! GM107/GM108 PGRAPH setup before the context controllers start, over
//! [`gr_golden::Io`](super::gr_golden::Io).
//!
//! [`init`] does what 580.178.04 does on GM107 between the GR reset and the FECS load, as far as
//! compute needs it. Each step is a stock GR HAL function (the HAL tables are built by
//! `_nv005887rm` and `_nv005888rm` for chip bits 0x18..=0x1c):
//!
//! - `sw_nonctx` (netlist region 6) is replayed in order, one `(register, value)` record at a
//!   time: `_nv033396rm` (slot `+0xce0`), over the list `_nv033231rm` decodes.
//! - The FBP count (`0x12_0074` bits 4:0, read by `_nv045245rm`) goes to `0x41_88ac`
//!   (`_nv033289rm`, slot `+0xfb8`) and into bits 3:0 of `0x40_8850` and `0x40_8958`
//!   (`_nv033280rm`, slot `+0xfc0`). Both run from `_nv033278rm` (slot `+0xc20`).
//! - PGRAPH FIFO access is set to `0x1_0001` at the end (`_nv033298rm`).
//!
//! Its caller has just reset GR (`reset_gm107_gr_and_wait_scrub`) and loads FECS and GPCCS right
//! after (`load_and_start_gm107_fecs_gpccs`); no channel reaches GR in between. What stock does
//! beyond this (zcull, exception enables, the GPC MMU debug pages) is stock divergence SD-5665.
use super::gp100_gr_init::{read, sw_nonctx_ok, wait_quiet};
use super::gr_golden::Io;
use crate::le::idx;
use nv_rs_abi::NvStatus;

const FIFO_ACCESS: u32 = 0x40_0500;
const FIFO_ACCESS_ENABLE: u32 = 0x0001_0001;
/// The FBP count (`_nv045245rm`: `0x12_0074 & 0x1f`).
const FBP_COUNT: u32 = 0x12_0074;
/// Where `_nv033289rm` writes the count: offset `0x8ac` of the GPC broadcast window.
const GPC_BROADCAST_FBP_COUNT: u32 = 0x41_88ac;
/// The two words `_nv033280rm` puts the count in, in bits 3:0.
const FBP_COUNT_NIBBLES: [u32; 2] = [0x40_8850, 0x40_8958];

/// What [`init`] found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Setup {
    /// The FBP count it programmed.
    pub fbps: u8,
    /// The number of `sw_nonctx` records it replayed.
    pub records: u16,
}

impl Setup {
    /// One word for a bring-up note: the FBP count in bits 7:0, the record count in 31:16.
    pub fn note(&self) -> u32 {
        u32::from(self.fbps) | u32::from(self.records) << 16
    }
}

/// `_nv033396rm`, `_nv033278rm` and the FIFO access write of `_nv033298rm`.
fn init_steps<I: Io>(io: &mut I, sw_nonctx: &[u8]) -> Result<Setup, NvStatus> {
    let records = sw_nonctx.as_chunks::<8>().0;
    for record in records {
        io.write32(idx::u32(record, 0), idx::u32(record, 4));
    }
    wait_quiet(io)?;
    let fbps = read(io, FBP_COUNT)? & 0x1f;
    io.write32(GPC_BROADCAST_FBP_COUNT, fbps);
    for register in FBP_COUNT_NIBBLES {
        let value = read(io, register)?;
        io.write32(register, value & !0xf | fbps & 0xf);
    }
    io.write32(FIFO_ACCESS, FIFO_ACCESS_ENABLE);
    Ok(Setup {
        fbps: fbps as u8,
        records: records.len() as u16,
    })
}

/// Brings a freshly reset GM107 PGRAPH to the state FECS and GPCCS start from, with PGRAPH FIFO
/// access enabled at the end. FIFO access is off while the list is replayed. On an error the FIFO
/// access word is as it was found; the caller resets GR again before anything else uses it. The
/// caller keeps channels off GR for the whole setup.
pub fn init<I: Io>(io: &mut I, sw_nonctx: &[u8]) -> Result<Setup, NvStatus> {
    if !sw_nonctx_ok(sw_nonctx) {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    let fifo_access = read(io, FIFO_ACCESS)?;
    io.write32(FIFO_ACCESS, fifo_access & !FIFO_ACCESS_ENABLE);
    let result = init_steps(io, sw_nonctx);
    if result.is_err() {
        io.write32(FIFO_ACCESS, fifo_access);
    }
    result
}

#[cfg(test)]
#[path = "gm107_gr_init_tests.rs"]
mod tests;
