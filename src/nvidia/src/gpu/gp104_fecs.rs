//! GP104 FECS liveness request with a retained private WPR.
//! The archived P104 SEC2/PMU payload does not supply the #358 bootstrap
//! provider. This method requires an already-running FECS/GPCCS pair.

use super::{
    gr_golden::{FECS_MAILBOX0, FECS_METHOD_DATA, FECS_METHOD_PUSH},
    legacy_hal::pre_gsp_boot::FECS_METHOD_DISCOVER_IMAGE_SIZE,
    registers::RegisterIo,
};
use nv_rs_abi::NvStatus;

// P104 stock 580.178.04 GR queue state and #358 graphics Falcon start.
const FECS_CPUCTL: u32 = 0x409100;
const GPCCS_CPUCTL: u32 = 0x41a100;
const FECS_BOOTVEC: u32 = 0x409104;
const FECS_CURRENT_CONTEXT: u32 = 0x409b00;
const FECS_HOST_PENDING: u32 = 0x409c18;
const GR_STATUS: u32 = 0x400700;
const FALCON_RUNNING: u32 = 0x60;
const P104_BOOTVEC: u32 = 0x5e00;
const READY: u32 = 1;
const VALID_CONTEXT: u32 = 1 << 31;
const MAX_CONTEXT_BYTES: u32 = 0x18_0000; // #358 GP104/GP106 context bound
const POLLS: usize = 1000; // archived GP104 method 0x10 probe

pub trait HeldIo: RegisterIo {
    /// Prove the same live private generation and active WPR still own the
    /// reserved memory under this operation guard.
    fn verify_hold(&mut self) -> Result<(), i32>;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct State {
    pub fecs_control: u32,
    pub gpccs_control: u32,
    pub mailbox: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Failure {
    HoldBefore(i32),
    HoldAfter(i32),
    State(State),
    Frontend(u32, u32),
    Register(u32, NvStatus),
    Unavailable(u32, u32),
    Reply(u32),
    Timeout,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Receipt {
    pub main_context_bytes: u32,
}

fn read(io: &mut impl RegisterIo, offset: u32) -> Result<u32, Failure> {
    let value = io
        .read32(offset)
        .map_err(|status| Failure::Register(offset, status))?;
    if value == u32::MAX || value >> 20 == 0xbad {
        return Err(Failure::Unavailable(offset, value));
    }
    Ok(value)
}

fn frontend_idle(io: &mut impl RegisterIo) -> Result<(), Failure> {
    expect_register(io, FECS_BOOTVEC, u32::MAX, P104_BOOTVEC)?;
    expect_register(io, FECS_CURRENT_CONTEXT, VALID_CONTEXT, 0)?;
    expect_register(io, FECS_HOST_PENDING, u32::MAX, 0)?;
    expect_register(io, GR_STATUS, u32::MAX, 0)
}

fn expect_register(
    io: &mut impl RegisterIo,
    offset: u32,
    mask: u32,
    expected: u32,
) -> Result<(), Failure> {
    let value = read(io, offset)?;
    if value & mask != expected {
        return Err(Failure::Frontend(offset, value));
    }
    Ok(())
}

pub fn discover(io: &mut impl HeldIo, mut wait: impl FnMut()) -> Result<Receipt, Failure> {
    io.verify_hold().map_err(Failure::HoldBefore)?;
    let state = State {
        fecs_control: read(io, FECS_CPUCTL)?,
        gpccs_control: read(io, GPCCS_CPUCTL)?,
        mailbox: read(io, FECS_MAILBOX0)?,
    };
    if state.fecs_control != FALCON_RUNNING
        || state.gpccs_control != FALCON_RUNNING
        || state.mailbox != READY
    {
        return Err(Failure::State(state));
    }
    frontend_idle(io)?;

    let result = (|| {
        let receipt = query(io, &mut wait)?;
        expect_register(io, FECS_CPUCTL, u32::MAX, state.fecs_control)?;
        expect_register(io, GPCCS_CPUCTL, u32::MAX, state.gpccs_control)?;
        frontend_idle(io)?;
        Ok(receipt)
    })();
    // Keep ownership even when a write may have reached the device or the
    // reply is missing. No second command or restoration follows a failure.
    io.verify_hold().map_err(Failure::HoldAfter)?;
    result
}

fn query(io: &mut impl RegisterIo, wait: &mut impl FnMut()) -> Result<Receipt, Failure> {
    // The legacy encoder on this base uses 0x409040. P104 method replies
    // use 0x409800, as verified in #358 and the archived P104 mailbox probe.
    for (offset, value) in [
        (FECS_MAILBOX0, 0),
        (FECS_METHOD_DATA, 0),
        (FECS_METHOD_PUSH, FECS_METHOD_DISCOVER_IMAGE_SIZE),
    ] {
        io.write32(offset, value)
            .map_err(|status| Failure::Register(offset, status))?;
        if offset == FECS_MAILBOX0 {
            let value = read(io, offset)?;
            if value != 0 {
                return Err(Failure::Reply(value));
            }
        }
    }
    for _ in 0..POLLS {
        let reply = read(io, FECS_MAILBOX0)?;
        if reply != 0 {
            if !(0x1000..=MAX_CONTEXT_BYTES).contains(&reply) || reply & 3 != 0 {
                return Err(Failure::Reply(reply));
            }
            return Ok(Receipt {
                main_context_bytes: reply,
            });
        }
        wait();
    }
    Err(Failure::Timeout)
}

#[cfg(test)]
#[path = "gp104_fecs_tests.rs"]
mod tests;
