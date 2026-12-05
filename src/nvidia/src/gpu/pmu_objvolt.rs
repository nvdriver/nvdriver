//! The OBJVOLT object state the OEM builds before it posts the VOLT groups.
//!
//! `_nv060808rm` sets `obj+0x152 = 1` only after the five constructors succeed
//! (`_nv060704rm`, `_nv060971rm`, `_nv060941rm`, `_nv060945rm`,
//! `_nv060977rm`); `_nv060700rm` then posts the groups only when `+0x152` is
//! set.
//!
//! 580.178.04 registers **two** surfaces per rail/policy group with
//! `_nv017931rm(hdr, group, entry, fb)`:
//!
//! | group | class | primary `CMD_SET` | PMU copy-out |
//! |---|---|---|---|
//! | DEVICE (`_nv060941rm`) | 0x13 | `0x1e4b50`, hdr 0x10, entry 0x40, fb 0x810 | - |
//! | RAIL (`_nv060968rm`) | 0x12 | `0x1e5770`, hdr 0x20, entry 0x50, fb 0xa20 | `0x1e6da0`, hdr 0x10, entry 0x60, fb 0xc10 |
//! | POLICY (`_nv060945rm`) | 0x14 | `0x1e5360`, hdr 0x10, entry 0x20, fb 0x410 | `0x1e6190`, hdr 0x10, entry 0x60, fb 0xc10 |
//!
//! The second descriptor is the **copy-out** target, not a second group to
//! fill. `_nv012207rm` flushes the primary with `_nv052565rm(addr, size, 0)`,
//! submits the group RPC and, when `bCopyOut` is set, calls
//! `_nv052565rm(..., 1)` to invalidate/read the copy-out region; `_nv060700rm`
//! posts all three groups with `bCopyOut = 1`. The driver never writes the
//! copy-out regions: it only has to map them.
//!
//! The `+0x152` gate therefore needs at least one active VBIOS VOLT device,
//! the primary layouts the entry writers produce, and all five registered
//! regions inside the mapped super surface. The GV100 super surface is
//! `0x207a00` bytes, which covers the last copy-out end (`0x1e79b0`).

use crate::gpu::pmu_volt::{self, parse_vbios_volt_devices, VbiosVoltDevice};

/// One `_nv017931rm` registration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Descriptor {
    pub class_id: u8,
    pub header_bytes: usize,
    pub entry_bytes: usize,
    pub fb_bytes: u32,
    /// Super-surface offset passed as `_nv017931rm`'s first stack argument.
    pub surface: u32,
}

pub const DEVICE: Descriptor = Descriptor {
    class_id: 0x13,
    header_bytes: 0x10,
    entry_bytes: 0x40,
    fb_bytes: 0x810,
    surface: pmu_volt::SS_OFF_VOLT_DEVICE_SET,
};

pub const RAIL_PRIMARY: Descriptor = Descriptor {
    class_id: 0x12,
    header_bytes: 0x20,
    entry_bytes: 0x50,
    fb_bytes: 0xa20,
    surface: pmu_volt::SS_OFF_VOLT_RAIL_SET,
};
pub const RAIL_COPYOUT: Descriptor = Descriptor {
    class_id: 0x12,
    header_bytes: 0x10,
    entry_bytes: 0x60,
    fb_bytes: 0xc10,
    surface: 0x001e_6da0,
};

pub const POLICY_PRIMARY: Descriptor = Descriptor {
    class_id: 0x14,
    header_bytes: 0x10,
    entry_bytes: 0x20,
    fb_bytes: 0x410,
    surface: pmu_volt::SS_OFF_VOLT_POLICY_SET,
};
pub const POLICY_COPYOUT: Descriptor = Descriptor {
    class_id: 0x14,
    header_bytes: 0x10,
    entry_bytes: 0x60,
    fb_bytes: 0xc10,
    surface: 0x001e_6190,
};

/// All five registrations, in the OEM constructor order.
pub const REGIONS: [Descriptor; 5] = [
    DEVICE,
    RAIL_PRIMARY,
    RAIL_COPYOUT,
    POLICY_PRIMARY,
    POLICY_COPYOUT,
];

/// The primary surfaces must agree with the existing entry writers.
pub fn primary_layouts_match() -> bool {
    DEVICE.entry_bytes == pmu_volt::VOLT_DEVICE_ENTRY_BYTES
        && RAIL_PRIMARY.header_bytes == pmu_volt::VOLT_RAIL_HDR_BYTES
        && RAIL_PRIMARY.entry_bytes == pmu_volt::VOLT_RAIL_ENTRY_BYTES
        && POLICY_PRIMARY.header_bytes == pmu_volt::VOLT_POLICY_HDR_BYTES
        && POLICY_PRIMARY.entry_bytes == pmu_volt::VOLT_POLICY_ENTRY_BYTES
}

/// Every registered region must fit the mapped super surface (`_nv017933rm`
/// resolves `surface_base + group+4`; an unmapped offset would make the PMU
/// read or write outside the allocated area).
pub fn regions_within(surface_bytes: u32) -> bool {
    REGIONS.iter().all(|region| {
        region
            .surface
            .checked_add(region.fb_bytes)
            .is_some_and(|end| end <= surface_bytes)
    })
}

/// The constructor result. `constructed` is the `+0x152` gate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ObjVoltState {
    pub vbios_devices: usize,
    pub primary_layouts_match: bool,
    pub regions_mapped: bool,
    pub constructed: bool,
}

/// Evaluate the OBJVOLT state from a P[20] table and the mapped surface size.
/// The gate requires at least one active VOLT device, matching primary
/// layouts and all five registered regions inside the super surface.
pub fn evaluate(p20: &[u8], surface_bytes: u32) -> ObjVoltState {
    let mut devices = [VbiosVoltDevice {
        index: 0,
        dev_type: 0,
        pwm_period_raw: 0,
        volt_step_uv: 0,
        min_uv: 0,
        max_uv: 0,
    }; 4];
    let vbios_devices = parse_vbios_volt_devices(p20, &mut devices);
    let primary_layouts_match = primary_layouts_match();
    let regions_mapped = regions_within(surface_bytes);
    ObjVoltState {
        vbios_devices,
        primary_layouts_match,
        regions_mapped,
        constructed: vbios_devices != 0 && primary_layouts_match && regions_mapped,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p20_fixture() -> [u8; 10 + 2 * 28] {
        let mut table = [0u8; 10 + 2 * 28];
        table[..10].copy_from_slice(&[0x10, 0x0a, 0x1c, 0x02, 0xff, 0xff, 0x01, 0xe0, 0x01, 0x00]);
        for (index, step) in [5_000u16, 6_250].into_iter().enumerate() {
            let entry = 10 + index * 28;
            table[entry] = 0x01;
            table[entry + 24..entry + 26].copy_from_slice(&step.to_le_bytes());
        }
        table
    }

    #[test]
    fn descriptors_match_the_two_surface_layouts() {
        assert_eq!(
            (DEVICE.class_id, DEVICE.entry_bytes, DEVICE.fb_bytes),
            (0x13, 0x40, 0x810)
        );
        assert_eq!(DEVICE.surface, 0x001e_4b50);
        assert_eq!(
            (
                RAIL_PRIMARY.class_id,
                RAIL_PRIMARY.header_bytes,
                RAIL_PRIMARY.entry_bytes,
                RAIL_PRIMARY.fb_bytes,
                RAIL_PRIMARY.surface
            ),
            (0x12, 0x20, 0x50, 0xa20, 0x001e_5770)
        );
        assert_eq!(
            (
                RAIL_COPYOUT.header_bytes,
                RAIL_COPYOUT.entry_bytes,
                RAIL_COPYOUT.fb_bytes,
                RAIL_COPYOUT.surface
            ),
            (0x10, 0x60, 0xc10, 0x001e_6da0)
        );
        assert_eq!(
            (
                POLICY_PRIMARY.class_id,
                POLICY_PRIMARY.header_bytes,
                POLICY_PRIMARY.entry_bytes,
                POLICY_PRIMARY.fb_bytes,
                POLICY_PRIMARY.surface
            ),
            (0x14, 0x10, 0x20, 0x410, 0x001e_5360)
        );
        assert_eq!(
            (
                POLICY_COPYOUT.header_bytes,
                POLICY_COPYOUT.entry_bytes,
                POLICY_COPYOUT.fb_bytes,
                POLICY_COPYOUT.surface
            ),
            (0x10, 0x60, 0xc10, 0x001e_6190)
        );
    }

    #[test]
    fn regions_are_contiguous_in_the_super_surface() {
        assert_eq!(
            POLICY_PRIMARY.surface + POLICY_PRIMARY.fb_bytes,
            RAIL_PRIMARY.surface
        );
        assert_eq!(
            RAIL_PRIMARY.surface + RAIL_PRIMARY.fb_bytes,
            POLICY_COPYOUT.surface
        );
        assert_eq!(
            POLICY_COPYOUT.surface + POLICY_COPYOUT.fb_bytes,
            RAIL_COPYOUT.surface
        );
        assert_eq!(RAIL_COPYOUT.surface + RAIL_COPYOUT.fb_bytes, 0x001e_79b0);
        assert!(regions_within(0x0020_7a00));
    }

    #[test]
    fn a_short_surface_keeps_the_gate_closed() {
        assert!(!regions_within(0x001e_4b50));
        let state = evaluate(&p20_fixture(), 0x001e_4b50);
        assert_eq!(state.vbios_devices, 2);
        assert!(state.primary_layouts_match);
        assert!(!state.regions_mapped);
        assert!(!state.constructed);
    }

    #[test]
    fn the_real_surface_opens_the_gate() {
        let state = evaluate(&p20_fixture(), 0x0020_7a00);
        assert_eq!(state.vbios_devices, 2);
        assert!(state.primary_layouts_match);
        assert!(state.regions_mapped);
        assert!(state.constructed);
    }

    #[test]
    fn empty_vbios_is_not_constructed() {
        let state = evaluate(&[], 0x0020_7a00);
        assert_eq!(state.vbios_devices, 0);
        assert!(!state.constructed);
    }
}
