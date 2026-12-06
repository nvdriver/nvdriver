//! The Perf/Pmgr INIT group surfaces posted before OBJVOLT.
//!
//! The OEM INIT client list posts commands 1-4 (Perf), command 5 and
//! commands 6-9 (Pmgr) before the three OBJVOLT groups 17-19. The class IDs,
//! units, super-surface offsets and sizes are from the 580.178.04
//! constructors (`perf-dump.txt` and `pwr-dump.txt`):
//!
//! - `_nv050927rm` / `_nv050923rm`: unit `0x13`, class `0x1c`,
//!   header `0x10`, entry `0x420`, fb `0x8410`, surfaces `0x1d1130` /
//!   `0x1c0200`.
//! - `_nv051081rm`: unit `0x13`, class `0x1b`, `0x40` / `0x110` / `0x10f30`,
//!   surface `0x1a23b0`.
//! - `_nv060328rm`: unit `0x13`, class `0x19`, `0x30` / `0x1e0` / `0x1de50`,
//!   surface `0x15a2a0`.
//! - `_nv060134rm`: unit `0x18`, class `0x2a`, `0x10` / `0x10` / `0x210`,
//!   surface `0x1b6e0`.
//! - `_nv053467rm` / `_nv053437rm` / `_nv051697rm` / `_nv053485rm`:
//!   classes `0x26` / `0x27` / `0x28` / `0x29`, surfaces `0x1b0d0` /
//!   `0x132b0` / `0x203b0` / `0x1bcf0`.
//!
//! The OEM fills the entries from the VBIOS; this scaffold posts the group
//! headers with an empty object mask so the ordering can be exercised
//! independently of the entry writers.

use crate::gpu::pmu_pmgr;

/// `RM_PMU_UNIT_PERF` in the PMU RPC (the constructors store it at group `+0xa0`).
pub const UNIT_PERF: u8 = 0x13;
/// Largest group header in this sequence (`_nv060263rm`'s `0x110`).
pub const MAX_HEADER: usize = 0x110;
/// `BOARDOBJ_GRP_CMD` request size (`_nv012207rm`).
pub const RPC_BYTES: usize = 0x14;

/// One INIT group surface.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Group {
    pub unit: u8,
    pub class_id: u8,
    pub surface: u32,
    pub header_bytes: usize,
    pub entry_bytes: usize,
    pub entries: u8,
    pub obj_mask: u32,
}

impl Group {
    const fn new(
        unit: u8,
        class_id: u8,
        surface: u32,
        header_bytes: usize,
        entry_bytes: usize,
    ) -> Self {
        Self {
            unit,
            class_id,
            surface,
            header_bytes,
            entry_bytes,
            entries: 0,
            obj_mask: 0,
        }
    }
}

/// Commands 1-9 in the OEM order (Perf 1-4, command 5, Pmgr 6-9). OBJVOLT
/// 17-19 is posted by `runtime_pmu_volt_init_and_scale` after this list.
pub const PERF_PMGR_SEQUENCE: [Group; 9] = [
    Group::new(UNIT_PERF, 0x1c, 0x001d_1130, 0x10, 0x420),
    Group::new(UNIT_PERF, 0x1b, 0x001c_0200, 0x10, 0x110),
    Group::new(UNIT_PERF, 0x19, 0x001a_23b0, 0x40, 0x1e0),
    Group::new(UNIT_PERF, 0x1a, 0x0015_a2a0, 0x30, 0x110),
    Group::new(pmu_pmgr::UNIT_PMGR, 0x2a, 0x0001_b6e0, 0x10, 0x10),
    Group::new(
        pmu_pmgr::UNIT_PMGR,
        pmu_pmgr::CLASS_PWR_EQUATION,
        0x0001_b0d0,
        0x10,
        0x30,
    ),
    Group::new(
        pmu_pmgr::UNIT_PMGR,
        pmu_pmgr::CLASS_PWR_POLICY,
        0x0001_32b0,
        0x20,
        0x3f0,
    ),
    Group::new(
        pmu_pmgr::UNIT_PMGR,
        pmu_pmgr::CLASS_PWR_DEVICE,
        0x0002_03b0,
        0x30,
        0x150,
    ),
    Group::new(
        pmu_pmgr::UNIT_PMGR,
        pmu_pmgr::CLASS_PWR_CHANNEL,
        0x0001_bcf0,
        0xa0,
        0x1e0,
    ),
];

/// Serialize the group header: the E32 super-header followed by the
/// class-specific bytes the constructor leaves zero for an empty group.
pub fn write_header(group: &Group, buf: &mut [u8; MAX_HEADER]) -> usize {
    let zero = core::hint::black_box(0u8);
    for byte in buf.iter_mut() {
        *byte = core::hint::black_box(zero);
    }
    let length = group.header_bytes.min(MAX_HEADER);
    pmu_pmgr::write_boardobjgrp_e32_header(buf, group.class_id, 0, group.obj_mask);
    length
}

/// `RM_PMU_<unit>_BOARD_OBJ_GRP_CMD` for this group (`_nv012207rm`).
pub fn build_set_rpc(group: &Group) -> [u8; RPC_BYTES] {
    let mut rpc = [0u8; RPC_BYTES];
    rpc[0] = 0x00;
    rpc[1] = group.unit;
    rpc[2] = pmu_pmgr::FUNC_BOARDOBJ_GRP_CMD;
    rpc[0x10] = group.class_id;
    rpc[0x11] = 0x00; // bCopyOut = false (CMD_SET)
    rpc
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sequence_is_in_oem_order_and_covers_perf_and_pmgr() {
        assert_eq!(PERF_PMGR_SEQUENCE.len(), 9);
        assert_eq!(PERF_PMGR_SEQUENCE[0].unit, UNIT_PERF);
        assert_eq!(PERF_PMGR_SEQUENCE[0].class_id, 0x1c);
        assert_eq!(PERF_PMGR_SEQUENCE[0].surface, 0x001d_1130);
        assert_eq!(PERF_PMGR_SEQUENCE[1].class_id, 0x1b);
        assert_eq!(PERF_PMGR_SEQUENCE[1].surface, 0x001c_0200);
        assert_eq!(PERF_PMGR_SEQUENCE[2].class_id, 0x19);
        assert_eq!(PERF_PMGR_SEQUENCE[2].surface, 0x001a_23b0);
        assert_eq!(PERF_PMGR_SEQUENCE[3].class_id, 0x1a);
        assert_eq!(PERF_PMGR_SEQUENCE[3].surface, 0x0015_a2a0);
        // The recorded stock stream is the source of truth; the legacy
        // scaffold must not drift from the VBIOS-built tables.
        for (index, group) in PERF_PMGR_SEQUENCE.iter().enumerate() {
            assert_eq!(
                group.class_id,
                crate::gpu::gv100_pmu_tables::GROUPS[index].class,
                "class {index}"
            );
            assert_eq!(
                group.surface,
                crate::gpu::gv100_pmu_tables::GROUPS[index].surface,
                "surface {index}"
            );
        }
        assert_eq!(PERF_PMGR_SEQUENCE[4].unit, pmu_pmgr::UNIT_PMGR);
        assert_eq!(PERF_PMGR_SEQUENCE[4].class_id, 0x2a);
        assert_eq!(PERF_PMGR_SEQUENCE[5].class_id, pmu_pmgr::CLASS_PWR_EQUATION);
        assert_eq!(PERF_PMGR_SEQUENCE[6].class_id, pmu_pmgr::CLASS_PWR_POLICY);
        assert_eq!(PERF_PMGR_SEQUENCE[7].class_id, pmu_pmgr::CLASS_PWR_DEVICE);
        assert_eq!(PERF_PMGR_SEQUENCE[8].class_id, pmu_pmgr::CLASS_PWR_CHANNEL);
        assert_eq!(PERF_PMGR_SEQUENCE[8].surface, 0x0001_bcf0);
    }

    #[test]
    fn header_writes_the_group_class_and_length() {
        let mut buf = [0xa5u8; MAX_HEADER];
        let length = write_header(&PERF_PMGR_SEQUENCE[7], &mut buf);
        assert_eq!(length, 0x30);
        assert_eq!(buf[0], 0x01); // RM_PMU_BOARDOBJGRP_TYPE_E32
        assert_eq!(buf[1], 0xff); // stock group-header byte 1
        assert_eq!(buf[2], pmu_pmgr::CLASS_PWR_DEVICE);
        for byte in &buf[12..length] {
            assert_eq!(*byte, 0);
        }
    }

    #[test]
    fn rpc_carries_unit_function_and_class() {
        let rpc = build_set_rpc(&PERF_PMGR_SEQUENCE[8]);
        assert_eq!(rpc[1], pmu_pmgr::UNIT_PMGR);
        assert_eq!(rpc[2], pmu_pmgr::FUNC_BOARDOBJ_GRP_CMD);
        assert_eq!(rpc[0x10], pmu_pmgr::CLASS_PWR_CHANNEL);
        assert_eq!(rpc[0x11], 0);
    }
}
