//! Temperature limits of the thermal events on Maxwell, for controls `0x20808540` and `0x20808546`
//! (580.178.04 `_nv058648rm`/`_nv058647rm`, `_nv016237rm`). `libnvidia-ml` shows event 3 as "GPU
//! Shutdown Temp" and the lowest answer of events 4 to 8 as "GPU Slowdown Temp".
use super::status;
use crate::gpu::bar0_poll::is_pri_fault_word;
use crate::le::idx::put_u32;
use nv_rs_abi::NvStatus;

pub(super) const EVENT_USE: u64 = 0x2_0798; // One bit for each event: 1 = enabled (`_nv059319rm`)
const EVENT_0: u64 = 0x2_0700; // One word for each event (`_nv059340rm`)
const FIRST: u8 = 3;
const COUNT: usize = 6; // Events 3 to 8

/// The enable word and the words of events 3 to 8, read after devinit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MaxwellThermalLimits {
    enabled: u32,
    events: [Option<u32>; COUNT],
}

impl MaxwellThermalLimits {
    /// `None` on other chips than GM10x (`0x110`) and GM20x (`0x120`), and when the enable word
    /// cannot be read. An event word that cannot be read removes only that event.
    pub fn read(architecture: u32, try_rd: impl Fn(u64) -> Option<u32>) -> Option<Self> {
        if !matches!(architecture, 0x110 | 0x120) {
            return None;
        }
        let rd = |offset| try_rd(offset).filter(|v| !is_pri_fault_word(*v));
        let enabled = rd(EVENT_USE)?;
        let mut events = [None; COUNT];
        for (event, word) in (u64::from(FIRST)..).zip(&mut events) {
            *word = rd(EVENT_0 + 4 * event);
        }
        Some(Self { enabled, events })
    }

    /// Temperature in degrees C and slowdown factor (`0x100` = full clock) of an enabled event.
    fn event(&self, event: u8) -> Option<[u32; 2]> {
        let word = (*self.events.get(usize::from(event.checked_sub(FIRST)?))?)?;
        let [temperature, divider] = [word & 0xff, (word >> 8 & 0x3f) + 2];
        // Factor: `_nv059330rm` and `_nv059081rm`.
        (self.enabled >> event & 1 != 0 && temperature != 0)
            .then_some([temperature, (0x200 + (divider >> 1)) / divider])
    }

    /// Enabled shutdown temperature threshold (event 3) in degrees C.
    pub fn shutdown_temp_c(&self) -> Option<u32> {
        self.event(3).map(|[temp, _]| temp)
    }

    /// Lowest enabled slowdown temperature threshold (events 4..=8) in degrees C.
    pub fn slowdown_temp_c(&self) -> Option<u32> {
        (4..=8)
            .filter_map(|event| self.event(event).map(|[temp, _]| temp))
            .min()
    }

    /// Returns `(slowdown_c, shutdown_c)` for hwmon publication, or `None` when both are zero.
    pub fn hwmon_limits_c(&self) -> Option<(u32, u32)> {
        let limits = (
            self.slowdown_temp_c().unwrap_or(0),
            self.shutdown_temp_c().unwrap_or(0),
        );
        (limits.0 != 0 || limits.1 != 0).then_some(limits)
    }
}

/// `0x20808540` and `0x20808546` on Maxwell. Stock refuses an event that is not enabled with
/// `NOT_SUPPORTED` and writes nothing. Only the request without a sensor offset is answered (byte
/// `0x8` and byte `0x14` are 0): stock divergence SD-147.
pub fn event_temperature(limits: Option<&MaxwellThermalLimits>, params: &mut [u8]) -> NvStatus {
    if params.len() < 24 {
        return status::INVALID_PARAM_STRUCT;
    }
    let limit = limits.and_then(|limits| limits.event(params[0]));
    let Some([temperature, factor]) = limit.filter(|_| params[8] == 0 && params[0x14] == 0) else {
        return status::NOT_SUPPORTED;
    };
    put_u32(params, 0x4, temperature << 8);
    put_u32(params, 0xc, factor);
    put_u32(params, 0x10, 0x100);
    status::OK
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_k2200_shutdown_and_slowdown_temps() {
        let words = [0x1e65u32, 0x00f7, 0x0e63, 0x0260, 0x005d, 0x0058];
        let limits = MaxwellThermalLimits::read(0x110, |off| {
            if off == EVENT_USE {
                Some(0x0000_0268)
            } else {
                let idx = off.checked_sub(EVENT_0 + 4 * u64::from(FIRST))? / 4;
                words.get(idx as usize).copied()
            }
        })
        .unwrap();
        assert_eq!(limits.shutdown_temp_c(), Some(101));
        assert_eq!(limits.slowdown_temp_c(), Some(96));
        assert_eq!(limits.hwmon_limits_c(), Some((96, 101)));

        let none_enabled = MaxwellThermalLimits::read(0x110, |off| {
            if off == EVENT_USE {
                Some(0)
            } else {
                Some(0x0000_0260)
            }
        })
        .unwrap();
        assert_eq!(none_enabled.shutdown_temp_c(), None);
        assert_eq!(none_enabled.slowdown_temp_c(), None);
        assert_eq!(none_enabled.hwmon_limits_c(), None);
    }
}
