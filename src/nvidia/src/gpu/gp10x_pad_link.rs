//! Power of the seven pad links of a Pascal (GP10x) display: links A and B of pad macros 0 to 2
//! and link A of macro 3, in the order of the routing registers `0x612308 + 0x80 * n`.
//!
//! `[S]` (580.178.04) `_nv022772rm` keeps one bit per pad link, **set = powered down**:
//! `0xe808` bits 25:22 for pad links 0 to 3, `0xe828` bits 24:22 for 4 to 6. Stock powers every
//! unused one down when it loads its display state (`_nv024900rm`), powers up those of a DP
//! output as the first step of lighting its link and down again after the link-disable script
//! (both `_nv026557rm`). The Pascal TMDS attach does not touch them.
//!
//! `[R]` On a GTX 1070 a DP link whose pad link is powered down reads like a lit one in every
//! SOR register, and its sink sees no signal at all.

use crate::gpu::gp10x_sor_bringup::{check_indices, linkctl_reg, read_unfaulted, LINKCTL_ENABLE};
use crate::gpu::registers::RegisterIo;
use crate::rmapi::status::INVALID_ARGUMENT;
use nv_rs_abi::NvStatus;

/// `[S]` The display object's pad link count; `[T]` a P400 trace powers down seven.
pub const PAD_LINKS: u32 = 7;
/// Routing register of pad link 0: SOR + 1 in bits 3:0 (0 = none), SOR link in bit 4 `[S]`
/// (`_nv024877rm`, `_nv024921rm`).
const ROUTE: u32 = 0x0061_2308;
const ROUTE_STRIDE: u32 = 0x80;

/// The pad link of link A or B of `pad_macro`.
pub const fn pad_link(pad_macro: u32, link_b: bool) -> u32 {
    pad_macro * 2 + link_b as u32
}

/// The power-down register and bit of `link`.
const fn power_bit(link: u32) -> Result<(u32, u32), NvStatus> {
    match link {
        0..=3 => Ok((0xe808, 1 << (22 + link))),
        4..PAD_LINKS => Ok((0xe828, 1 << (18 + link))),
        _ => Err(INVALID_ARGUMENT),
    }
}

fn set_down<R: RegisterIo + ?Sized>(regs: &mut R, link: u32, down: bool) -> Result<(), NvStatus> {
    let (reg, bit) = power_bit(link)?;
    let cur = read_unfaulted(regs, reg)?;
    let new = if down { cur | bit } else { cur & !bit };
    if new == cur {
        return Ok(());
    }
    regs.write32(reg, new)
}

/// `[S]` `_nv023907rm`: no SOR is routed to `link`, or that SOR's link is not enabled.
fn unused<R: RegisterIo + ?Sized>(regs: &mut R, link: u32) -> Result<bool, NvStatus> {
    let route = read_unfaulted(regs, ROUTE + link * ROUTE_STRIDE)?;
    let Some(sor) = (route & 0xf).checked_sub(1) else {
        return Ok(true);
    };
    let sublink = route >> 4 & 1;
    check_indices(sor, sublink)?;
    Ok(read_unfaulted(regs, linkctl_reg(sor, sublink))? & LINKCTL_ENABLE == 0)
}

/// Powers pad link `link` up. Link B needs its macro's link A too, and link A of macro 0 its
/// link B.
pub fn power_up<R: RegisterIo + ?Sized>(regs: &mut R, link: u32) -> Result<(), NvStatus> {
    if matches!(link, 0 | 1 | 3 | 5) {
        set_down(regs, link ^ 1, false)?;
    }
    set_down(regs, link, false)
}

/// Powers pad link `link` down, and the other link of its macro when that one is unused. While
/// the other one is in use, `link` stays up, except link B of macros 1 and 2.
pub fn power_down<R: RegisterIo + ?Sized>(regs: &mut R, link: u32) -> Result<(), NvStatus> {
    if link < PAD_LINKS - 1 {
        if unused(regs, link ^ 1)? {
            set_down(regs, link ^ 1, true)?;
        } else if !matches!(link, 3 | 5) {
            return Ok(());
        }
    }
    set_down(regs, link, true)
}

/// `[S]` `_nv024900rm`: powers down every pad link that is unused.
pub fn power_down_unused<R: RegisterIo + ?Sized>(regs: &mut R) -> Result<(), NvStatus> {
    let mut link = 0;
    while link < PAD_LINKS {
        if unused(regs, link)? {
            power_down(regs, link)?;
        }
        link += 1;
    }
    Ok(())
}

#[cfg(test)]
#[path = "gp10x_pad_link_tests.rs"]
mod tests;
