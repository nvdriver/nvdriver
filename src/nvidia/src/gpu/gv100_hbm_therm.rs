//! GV100 HBM2 temperature via the signed PMU THERM device and channel groups.
//! 580.178.04 RM _nv059036rm, _nv058901rm and PMU LS image 0x1143718.
//! Temperatures are sampled by the firmware. No host FBPA writes.
use super::pmu_volt as v;
use crate::le;

pub const STACKS: usize = 4;
pub const DEV_FIRST: usize = 11;
pub const DEV_MAX: usize = 15;
pub const CH_FIRST: usize = 24;
pub const CH_MAX: usize = 28;
pub const STATUS_OFFSET: u32 = 0x3dd30;
pub const STATUS_BYTES: u32 = (v::THERM_CHANNEL_HDR_BYTES + (CH_MAX + 1) * STATUS_ENTRY) as u32;
pub const STATUS_ENTRY: usize = 0x40;
pub const STATUS_START: u32 = STATUS_OFFSET + v::THERM_CHANNEL_HDR_BYTES as u32;
pub const DEVICE_MASK: u32 = 0xf801;
pub const CORE_MASK: u32 = (1 << v::THERM_CHANNEL_SLOTS) - 1;
pub const SENSOR_MASK: u32 = 0x1f00_0000;
pub const CHANNEL_MASK: u32 = CORE_MASK | SENSOR_MASK;

// The owner polls once per second. Publish Celsius and the sample time
// together, so RM cannot observe a new timestamp with an old temperature.
pub fn pack(celsius: u8, now_ns: u64) -> u64 {
    (now_ns & !0xff) | u64::from(celsius)
}

pub fn fresh(sample: u64, now_ns: u64) -> u8 {
    let age = now_ns.wrapping_sub(sample & !0xff);
    let c = sample as u8;
    if age < 3_000_000_000 && valid(c) {
        c
    } else {
        0
    }
}

pub fn valid(celsius: u8) -> bool {
    (1..=125).contains(&celsius)
}

/// Class 0x10 selects one stack (PMU 0x9248); class 0x11 takes the maximum
/// over four stack representatives (0x9276, 0x8b65). Preserve GPU TSENSE.
pub fn device_entry(slot: usize, out: &mut [u8; v::THERM_DEVICE_ENTRY_BYTES]) -> bool {
    if slot == 0 {
        v::write_therm_device_gpu_entry(out);
        return true;
    }
    le::idx::zero(out);
    match slot {
        DEV_FIRST..=14 => {
            out[0] = 0x10;
            out[6] = (slot - DEV_FIRST) as u8;
        }
        DEV_MAX => out[0] = 0x11,
        _ => return false,
    }
    true
}
/// PMU 0x8ed2/0x8ef2 select the provider by device and provider index.
pub fn channel_entry(slot: usize, out: &mut [u8; v::THERM_CHANNEL_ENTRY_BYTES]) -> bool {
    let dev = match slot {
        0..v::THERM_CHANNEL_SLOTS => 0,
        CH_FIRST..=CH_MAX => slot - CH_FIRST + DEV_FIRST,
        _ => return false,
    };
    v::write_therm_channel_device_entry(out, dev as u8);
    true
}
/// GET_STATUS uses the status record type at +0 and S24.8 at +0xc.
/// 0x17b40 stamps the timestamp at +4. Zeroed or non-integral samples
/// cannot originate from the seven-bit GV100 HBM device reader (0x86e3).
pub fn decode(entry: &[u8]) -> Option<u8> {
    if entry.len() < STATUS_ENTRY || entry[0] != 1 {
        return None;
    }
    let raw = le::get::u32(entry, 0xc)?;
    if raw & !0xff00 != 0 || !valid((raw >> 8) as u8) {
        return None;
    }
    Some((raw >> 8) as u8)
}
pub fn validate(values: [u8; STACKS + 1]) -> Option<u8> {
    let max = *values[..STACKS].iter().max()?;
    if values.iter().any(|&x| !valid(x)) || values[STACKS] != max {
        return None;
    }
    Some(max)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_stale_or_missing_samples() {
        let at = 20_000_000_000u64;
        let sample = pack(55, at);
        assert_eq!(fresh(sample, at + 2_000_000_000), 55);
        assert_eq!(fresh(sample, at + 3_000_000_000), 0);
        assert_eq!(fresh(sample, at - 1000), 0);
        for c in [0, 126, 255] {
            assert_eq!(fresh(pack(c, at), at), 0);
        }
    }

    #[test]
    fn devices_and_channels() {
        let mut td = [0; v::THERM_DEVICE_ENTRY_BYTES];
        let mut tc = [0; v::THERM_CHANNEL_ENTRY_BYTES];
        for i in 0..32 {
            assert_eq!(device_entry(i, &mut td), DEVICE_MASK & (1 << i) != 0);
            if (11..15).contains(&i) {
                assert_eq!((td[0], td[6]), (16, (i - 11) as u8));
            }
            if i == 15 {
                assert_eq!(td[0], 17);
            }
            assert_eq!(channel_entry(i, &mut tc), CHANNEL_MASK & (1 << i) != 0);
            if (24..=28).contains(&i) {
                assert_eq!((tc[0], tc[0x24], tc[0x25]), (1, (i - 13) as u8, 0));
            }
        }
        const { assert!(STATUS_BYTES <= 0x3ff0) };
        let mut hdr = [0; v::THERM_CHANNEL_HDR_BYTES];
        v::write_therm_channel_grp_hdr(&mut hdr, SENSOR_MASK);
        assert_eq!(&hdr[..12], &[2, 255, 35, 0, 29, 0, 0, 0, 0, 0, 0, 31]);
    }
    #[test]
    fn rejects_missing_partial_or_invalid() {
        let mut rec = [0; STATUS_ENTRY];
        assert_eq!(decode(&rec), None);
        rec[0] = 1;
        for raw in [0, 0xffff_ffff, 0x10000, 0x3701, 126 << 8] {
            le::set::u32(&mut rec, 12, raw);
            assert_eq!(decode(&rec), None);
        }
        le::set::u32(&mut rec, 12, 61 << 8);
        assert_eq!(decode(&rec), Some(61));
        assert_eq!(decode(&rec[..63]), None);
        assert_eq!(validate([50, 61, 60, 58, 61]), Some(61));
        assert_eq!(validate([50, 0, 60, 58, 60]), None);
        assert_eq!(validate([50, 61, 60, 58, 59]), None);
    }
}
