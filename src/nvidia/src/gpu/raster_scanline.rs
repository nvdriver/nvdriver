//! Live raster position behind `NV0073_CTRL_CMD_SYSTEM_GET_SCANLINE` (`0x00730104`).
//!
//! Stock 580.178.04: `_nv025650rm` checks the head, then stores the result of the head slot
//! `+0x188` in `currentScanline`. That slot is `_nv035366rm`, which gets the raw line from the
//! display slot `+0x868` (`_nv024332rm` on display IP 2.x, `_nv024334rm` on 3.0 and later) and
//! rebases it. `tools/check_raster_scanline_binary.py` runs those functions and records the
//! vectors the tests below replay.
//!
//! No control handler calls this yet: [`HeadRasterState`] has no source in the modeset model.
use crate::gpu::bar0_poll::is_pri_fault_word;
use crate::gpu::chip_arch::ArchFamily;
use crate::gpu::registers::RegisterIo;
use crate::gpu::stage::GPU_IS_LOST;
use crate::rmapi::status;
use nv_rs_abi::NvStatus;

/// BAR0 distance between two heads' raster generator registers.
const RG_HEAD_STRIDE: u32 = 0x800;

/// The per-head fields `_nv035366rm` takes from the display's shared state (`0x178` bytes per head
/// at `+0xb70`, plus the `u32` per head at `+0x2110`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HeadRasterState {
    /// `+0x2110 + 4 * head` is non-zero. Stock answers line 0 without a register read otherwise.
    pub valid: bool,
    /// `+0x24`. Non-zero: the line is returned without rebasing. On display IP 2.x the value 1 also
    /// makes the raw line a field line, which is converted to a frame line first.
    pub mode: u32,
    /// `+0x54`: lines per frame, the modulus. Zero is handled like `valid == false`.
    pub v_total: u32,
    /// `+0x64`: the raw line directly before scanline 0.
    pub line_before_active: u32,
}

/// The scanline stock reports for `head`, read live from the raster generator.
///
/// Stock has no check for a failed register read. Here a PRI fault word is
/// [`GPU_IS_LOST`], as in the other display readers. Families without a traced display
/// answer [`status::NOT_SUPPORTED`].
pub fn read_current_scanline(
    io: &mut impl RegisterIo,
    family: ArchFamily,
    num_heads: u32,
    head: u32,
    state: &HeadRasterState,
) -> Result<u32, NvStatus> {
    // (status register, line register) of head 0, in stock's read order.
    let (status_reg, line_reg, field_lines) = match family {
        ArchFamily::Maxwell1 | ArchFamily::Maxwell2 | ArchFamily::Pascal => {
            (0x0061_630c, 0x0061_6340, state.mode == 1)
        }
        ArchFamily::Volta
        | ArchFamily::Turing
        | ArchFamily::Ampere
        | ArchFamily::Ada
        | ArchFamily::Blackwell2 => (0x0061_6314, 0x0061_6330, false),
        // Not traced (stock divergence SD-3812b).
        _ => return Err(status::NOT_SUPPORTED),
    };
    if head >= num_heads {
        return Err(status::INVALID_ARGUMENT);
    }
    if !state.valid || state.v_total == 0 {
        return Ok(0);
    }
    let base = head * RG_HEAD_STRIDE;
    // Stock reads this first for a flag the scanline does not use.
    let flags = io.read32(base + status_reg)?;
    let raw = io.read32(base + line_reg)?;
    // Stock has no such check (stock divergence SD-3812b).
    if is_pri_fault_word(flags) || is_pri_fault_word(raw) {
        return Err(GPU_IS_LOST);
    }
    let mut line = raw & 0xffff;
    if field_lines {
        let field = state.v_total >> 1;
        line = if line <= field {
            line * 2
        } else {
            (line - field) * 2 - 1
        };
    }
    if state.mode != 0 {
        return Ok(line);
    }
    // 32-bit wrapping arithmetic, as in the original, also for a state that makes it underflow.
    Ok(line
        .wrapping_add(state.v_total)
        .wrapping_sub(1)
        .wrapping_sub(state.line_before_active)
        % state.v_total)
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::vec::Vec;

    const VECTORS: &str = include_str!("../../../../tests/oracles/raster-scanline-580.txt");

    struct Raster {
        line: u32,
        flags: u32,
        reads: Vec<u32>,
    }

    impl RegisterIo for Raster {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            self.reads.push(offset);
            Ok(match offset & 0x7ff {
                0x330 | 0x340 => self.line,
                _ => self.flags,
            })
        }
        fn write32(&mut self, offset: u32, _value: u32) -> Result<(), NvStatus> {
            panic!("the scanline path wrote {offset:#x}");
        }
    }

    fn raster(line: u32) -> Raster {
        Raster {
            line,
            flags: 0,
            reads: Vec::new(),
        }
    }

    const STATE: HeadRasterState = HeadRasterState {
        valid: true,
        mode: 0,
        v_total: 1125,
        line_before_active: 40,
    };

    fn number(text: &str) -> u32 {
        match text.strip_prefix("0x") {
            Some(hex) => u32::from_str_radix(hex, 16).unwrap(),
            None => text.parse().unwrap(),
        }
    }

    #[test]
    fn matches_the_original_handler_vectors() {
        let mut replayed = 0;
        for row in VECTORS.lines().filter(|row| !row.starts_with('#')) {
            let parts: Vec<&str> = row.split(" | ").collect();
            let input: Vec<&str> = parts[0].split(' ').collect();
            let family = match input[0] {
                "Maxwell1" => ArchFamily::Maxwell1,
                "Maxwell2" => ArchFamily::Maxwell2,
                "Pascal" => ArchFamily::Pascal,
                "Volta" => ArchFamily::Volta,
                "Turing" => ArchFamily::Turing,
                "Ampere" => ArchFamily::Ampere,
                "Ada" => ArchFamily::Ada,
                "Blackwell2" => ArchFamily::Blackwell2,
                // Stock answers line 0 without a display; such a GPU never gets here.
                "NoDisplay" => continue,
                other => panic!("unknown family {other}"),
            };
            let state = HeadRasterState {
                valid: number(input[2]) != 0,
                mode: number(input[3]),
                v_total: number(input[4]),
                line_before_active: number(input[5]),
            };
            let mut io = raster(number(input[6]));
            let got = read_current_scanline(&mut io, family, 4, number(input[1]), &state);
            let (want_status, want_line) = parts[1].split_once(' ').unwrap();
            let want = match number(want_status) {
                0 => Ok(number(want_line)),
                error => Err(NvStatus(error)),
            };
            assert_eq!(got, want, "{row}");
            let want_reads: Vec<u32> = match parts[2] {
                "-" => Vec::new(),
                reads => reads.split(' ').map(number).collect(),
            };
            assert_eq!(io.reads, want_reads, "{row}");
            replayed += 1;
        }
        assert_eq!(replayed, 8 * 17);
    }

    /// With the mode fixed, only the raster moves the answer (issue #3407).
    #[test]
    fn follows_a_moving_raster() {
        let mut io = raster(41);
        let mut read = |line| {
            io.line = line;
            read_current_scanline(&mut io, ArchFamily::Volta, 4, 0, &STATE)
        };
        assert_eq!(read(41), Ok(0));
        assert_eq!(read(141), Ok(100));
        assert_eq!(read(40), Ok(1124));
    }

    #[test]
    fn rejects_lost_gpus_and_untraced_families() {
        for (line, flags) in [(u32::MAX, 0), (0xbad0_0100, 0), (41, u32::MAX)] {
            let mut io = Raster {
                flags,
                ..raster(line)
            };
            assert_eq!(
                read_current_scanline(&mut io, ArchFamily::Volta, 4, 0, &STATE),
                Err(GPU_IS_LOST)
            );
        }
        for family in [ArchFamily::Kepler, ArchFamily::Hopper, ArchFamily::Rubin] {
            let mut io = raster(41);
            assert_eq!(
                read_current_scanline(&mut io, family, 4, 0, &STATE),
                Err(status::NOT_SUPPORTED)
            );
            assert!(io.reads.is_empty());
        }
    }
}
