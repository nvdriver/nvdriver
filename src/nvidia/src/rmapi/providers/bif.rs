//! PCIe atomics capability words of the bus-interface object: OBJBIF (GPU+0x1e88) +0xbf0,
//! thirteen records of a byte and a word, eight bytes apart. 0x2080182a
//! (`_nv057446rm` -> `_nv057447rm`) copies them for the GPU itself (first parameter word
//! 0); any other first word is NOT_SUPPORTED, as is a GPU without OBJBIF and KernelBif or
//! whose bus type (GPU+0x200) is not 3.
//!
//! After the original's constructors every record is zero, and the capture of an
//! initialized V100 shows zero records too; no writer was searched for.
//!
//! The bus-type gate is [`gpu_atomics_on_bus`]: an integrated GPU off PCIe (GV11B on
//! Tegra194) gets NOT_SUPPORTED whatever bus-type value its GPU+0x200 holds, because only
//! the value 3 passes. Which value 580 stores there for a Tegra iGPU, and whether it
//! constructs OBJBIF/KernelBif at all, is not recorded here.
use crate::le::idx::{put_u16, put_u32};
use crate::rmapi::status;
use nv_rs_abi::NvStatus;

pub const ATOMICS_RECORDS: usize = 13;
pub const ATOMICS_PARAMS: usize = 112;
/// GPU+0x200 value that `_nv057446rm` accepts: PCI Express.
pub const BUS_TYPE_PCI_EXPRESS: u32 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Atomics {
    pub records: [(u8, u32); ATOMICS_RECORDS],
}

impl Atomics {
    pub const fn new() -> Self {
        Self {
            records: [(0, 0); ATOMICS_RECORDS],
        }
    }
}

impl Default for Atomics {
    fn default() -> Self {
        Self::new()
    }
}

/// `_nv057447rm` on a PCIe GPU with both bus-interface objects.
pub fn supported_gpu_atomics(atomics: &Atomics, params: &mut [u8]) -> NvStatus {
    gpu_atomics_on_bus(BUS_TYPE_PCI_EXPRESS, atomics, params)
}

/// `_nv057446rm` -> `_nv057447rm` for a GPU with both bus-interface objects whose GPU+0x200
/// holds `bus_type`. The bus-type and first-word refusals return the same status and
/// write nothing, so their order is not observable.
pub fn gpu_atomics_on_bus(bus_type: u32, atomics: &Atomics, params: &mut [u8]) -> NvStatus {
    if params.len() < ATOMICS_PARAMS {
        return status::INVALID_ARGUMENT;
    }
    if bus_type != BUS_TYPE_PCI_EXPRESS || params[..4] != [0; 4] {
        return status::NOT_SUPPORTED;
    }
    for (index, (flag, word)) in atomics.records.iter().enumerate() {
        params[8 + 8 * index] = *flag;
        params[12 + 8 * index..16 + 8 * index].copy_from_slice(&word.to_le_bytes());
    }
    status::OK
}

/// `0x8d400`: PEX lane error status. The original reads it as a 32-bit register and
/// stores only the low 16 bits (`mov word ptr [R13], AX` in `_nv017526rm`).
pub const PEX_LANE_ERROR_STATUS: u32 = 0x8d400;
/// `0x8d40c`, `0x8d410`, `0x8d414`, `0x8d418`: the four lane-group error counters,
/// each stored as a 32-bit word in that order.
pub const PEX_LANE_ERROR_COUNTS: [u32; 4] = [0x8d40c, 0x8d410, 0x8d414, 0x8d418];
/// `NV2080_CTRL_CMD_BUS_GET_PEX_LANE_COUNTERS` parameter size: a `u16` status and four
/// `u32` counters packed with no padding (the counters start at byte 2).
pub const PEX_LANE_PARAMS: usize = 18;

/// `0x20801816` `NV2080_CTRL_CMD_BUS_GET_PEX_LANE_COUNTERS` (`_nv057450rm` ->
/// `OBJBIF+0x418` `_nv017526rm`): writes the PEX lane error status to `params[0..2]` and
/// the four lane error counters to `params[2..18]`. `read32` is the GPU's BAR0 read; the
/// original reads exactly these five registers, in this order, through its GPU register
/// object.
///
/// `_nv017526rm` is bound to slot `0x418` on every chip tag from GM107 to GV100
/// (stock_hal), so nothing here depends on the chip. Stock answers `0x56` when the
/// bus-interface object is missing; when nvdriver has no active engine for the GPU the
/// kernel call is not made and the control dispatch answers `NOT_SUPPORTED`.
///
/// A failed BAR0 read returns that read's status (stock divergence SD-63). Stock's
/// register-read helper has no error return - it hands back a value for a failed access
/// and the handler still returns 0 - so the difference is only reachable on a failing GPU.
pub fn pex_lane_counters(
    mut read32: impl FnMut(u32) -> Result<u32, NvStatus>,
    params: &mut [u8],
) -> NvStatus {
    if params.len() < PEX_LANE_PARAMS {
        return status::INVALID_PARAM_STRUCT;
    }
    let lane_status = match read32(PEX_LANE_ERROR_STATUS) {
        Ok(value) => value,
        // stock divergence SD-63: `_nv017526rm` always returns 0; the checked read keeps its error.
        Err(status) => return status,
    };
    let mut counts = [0u32; PEX_LANE_ERROR_COUNTS.len()];
    for (index, &register) in PEX_LANE_ERROR_COUNTS.iter().enumerate() {
        match read32(register) {
            Ok(value) => counts[index] = value,
            Err(status) => return status,
        }
    }
    put_u16(params, 0, lane_status as u16);
    for (index, &count) in counts.iter().enumerate() {
        put_u32(params, 2 + 4 * index, count);
    }
    status::OK
}

#[cfg(test)]
mod tests {
    use super::*;

    fn filled() -> Atomics {
        let mut atomics = Atomics::new();
        atomics.records[0] = (1, 0x1234_5678);
        atomics
    }

    #[test]
    fn a_pcie_gpu_gets_its_records() {
        let mut params = [0u8; ATOMICS_PARAMS];
        assert_eq!(supported_gpu_atomics(&filled(), &mut params), status::OK);
        assert_eq!(params[8], 1);
        assert_eq!(params[12..16], 0x1234_5678u32.to_le_bytes());
    }

    #[test]
    fn a_gpu_off_pcie_is_refused_untouched() {
        let mut params = [0u8; ATOMICS_PARAMS];
        for bus_type in [0, 1, 2, 4, 8] {
            assert_eq!(
                gpu_atomics_on_bus(bus_type, &filled(), &mut params),
                status::NOT_SUPPORTED
            );
            assert_eq!(params, [0u8; ATOMICS_PARAMS]);
        }
    }

    #[test]
    fn a_short_buffer_is_an_invalid_argument_on_any_bus() {
        let mut params = [0u8; ATOMICS_PARAMS - 1];
        assert_eq!(
            gpu_atomics_on_bus(8, &filled(), &mut params),
            status::INVALID_ARGUMENT
        );
    }

    #[test]
    fn lane_counters_read_the_five_pex_registers_in_order() {
        let mut reads = [0u32; 5];
        let mut read_count = 0;
        let mut params = [0u8; PEX_LANE_PARAMS];
        let status = pex_lane_counters(
            |register| {
                reads[read_count] = register;
                read_count += 1;
                Ok(match register {
                    PEX_LANE_ERROR_STATUS => 0xabcd_1234,
                    0x8d40c => 1,
                    0x8d410 => 2,
                    0x8d414 => 3,
                    0x8d418 => 4,
                    _ => return Err(status::INVALID_ARGUMENT),
                })
            },
            &mut params,
        );
        assert_eq!(status, status::OK);
        assert_eq!(
            reads,
            [PEX_LANE_ERROR_STATUS, 0x8d40c, 0x8d410, 0x8d414, 0x8d418]
        );
        assert_eq!(crate::le::idx::u16(&params, 0), 0x1234);
        assert_eq!(crate::le::idx::u32(&params, 2), 1);
        assert_eq!(crate::le::idx::u32(&params, 6), 2);
        assert_eq!(crate::le::idx::u32(&params, 10), 3);
        assert_eq!(crate::le::idx::u32(&params, 14), 4);
    }

    #[test]
    fn a_failed_lane_counter_read_returns_its_status_and_stops() {
        let mut reads = 0;
        let mut params = [0xa5u8; PEX_LANE_PARAMS];
        let status = pex_lane_counters(
            |register| {
                reads += 1;
                if register == 0x8d410 {
                    Err(status::INVALID_STATE)
                } else {
                    Ok(7)
                }
            },
            &mut params,
        );
        assert_eq!(status, status::INVALID_STATE);
        assert_eq!(reads, 3);
        assert_eq!(params, [0xa5u8; PEX_LANE_PARAMS]);
    }

    #[test]
    fn a_short_lane_counter_buffer_is_refused_before_any_read() {
        let mut reads = 0;
        let mut params = [0u8; PEX_LANE_PARAMS - 1];
        assert_eq!(
            pex_lane_counters(
                |_| {
                    reads += 1;
                    Ok(0)
                },
                &mut params
            ),
            status::INVALID_PARAM_STRUCT
        );
        assert_eq!(reads, 0);
    }
}
