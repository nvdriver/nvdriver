//! What the driver itself writes around the steps of a memory clock switch, and the room that the steps need for their
//! results. Stock 580.178.04 does not put these writes into its script: `_nv020825rm` calls `_nv045732rm` (Maxwell) or
//! `_nv045733rm` (Pascal) before it starts the script, and again after the script is done. Without them a card runs
//! at the new clock, but its memory copies are slower.
//!
//! The rules are those of `memorder.py` of vbios-lab. This is a calculator: it writes no register.

use super::super::chip_arch::BootId;
use super::super::vbios_image::VbiosImage;
use super::control::{field, Entries, Used};
use super::switch::Step;
use super::{family, read_rows, strap_tables, Refusal, Word};

/// When stock writes a field (`_nv045883rm`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum When {
    /// A used row of the board has the field above 0.
    Used,
    /// The used rows do not all have the same value.
    Differs,
}
use When::{Differs, Used as Set};

/// A field of the clock row: register, lowest bit there, width, first byte in the row, lowest bit there, when.
type Field = (u32, u32, u32, usize, u32, When);

/// The registers in the order of stock's writes, as offsets from the FBPA broadcast base.
static REGISTERS: [u32; 7] = [0x468, 0x420, 0x430, 0x400, 0x410, 0x440, 0x444];

/// The last one is for Pascal only.
#[rustfmt::skip]
static FIELDS: [Field; 15] = [
    (0x468,  0, 9,  9, 0, Set),
    (0x468, 12, 9, 10, 1, Set),
    (0x420,  0, 1, 11, 2, Set),
    (0x430,  0, 1, 11, 3, Set),
    (0x400,  0, 5, 11, 4, Set),
    (0x410,  9, 1, 12, 1, Set),
    (0x440, 16, 4, 13, 0, Set),
    (0x440, 20, 4, 13, 4, Set),
    (0x440,  8, 4, 15, 0, Differs),
    (0x440, 12, 4, 15, 4, Differs),
    (0x444,  5, 1, 12, 2, Set),
    (0x444,  7, 1, 12, 3, Set),
    (0x444,  8, 4, 14, 0, Set),
    (0x444, 12, 4, 14, 4, Set),
    (0x440,  0, 8, 16, 0, Set),
];

/// The clock in MHz whose words stock writes **before** the script, for the present memory clock. Above 500 MHz and
/// below 50 MHz this is 162 MHz, for which a board has its lowest clock row. So on the way down the values of the low
/// clock are there before the script starts. After the script, the clock is the new one.
pub const fn clock_before(present_khz: u32) -> u32 {
    match present_khz {
        50_000..=500_000 => present_khz / 1000,
        _ => 162,
    }
}

/// Gives the words of the clock `mhz` to `emit`, in the order of stock's writes, for a board whose strap field holds
/// `strap`. The driver replaces the bits of the mask and keeps the others. A switch needs two calls: one with
/// [`clock_before`] before the script, and one with the new clock after it. A refusal comes before the first word.
pub fn host_words<R: FnMut(u32) -> Option<u32>>(
    image: &mut VbiosImage<R>,
    chip: BootId,
    (strap, mhz): (u32, u32),
    emit: &mut dyn FnMut(Word),
) -> Result<(), Refusal> {
    let family = family(chip).ok_or(Refusal::Chip)?;
    let (config, tables) = strap_tables(image, family, (strap, mhz))?;
    let (mut entries, mut used) = (Entries::EMPTY, Used::EMPTY);
    let rows = (&mut entries, &mut used);
    read_rows(image, tables, config.index, mhz, rows)?;
    let fields = match family.fbpa {
        0x10_f000 => &FIELDS[..14],
        _ => &FIELDS[..],
    };
    let bits = |row: &[u8], at, low, width| field(row, at, low, width).unwrap_or(0);
    for register in REGISTERS {
        let (mut mask, mut value) = (0, 0);
        for &(_, bit, width, at, low, when) in fields.iter().filter(|f| f.0 == register) {
            let written = match when {
                Set => bits(&used.set.row, at, low, width),
                // Both fields of this kind are in byte 15.
                Differs => bits(&[used.row_15_differs], 0, low, width),
            };
            if written != 0 {
                mask |= ((1 << width) - 1) << bit;
                value |= bits(&entries.row, at, low, width) << bit;
            }
        }
        if mask != 0 {
            emit(Word {
                address: family.fbpa + register,
                mask,
                value,
            });
        }
    }
    Ok(())
}

impl Step {
    /// The size of the result buffer that this step needs. The command that sends a script also gives the size of this
    /// buffer, which stock puts directly behind the script, and it must hold the results of each step. So the size is
    /// the largest one of the steps: 0x30 bytes for a card without a display object, 0x38 with one.
    ///
    /// `Op34` waits for nothing: it puts the time into slot N of the buffer. `Op22` puts the value there that `Op0b`
    /// read. Stock only reads the buffer back. A driver that does not want the results can leave these steps out.
    pub const fn result_bytes(self) -> u32 {
        match self {
            Self::Op22(slot) | Self::Op34(slot) => 4 * (slot + 1),
            _ => 0,
        }
    }
}

#[cfg(test)]
#[path = "host_tests.rs"]
mod tests;
