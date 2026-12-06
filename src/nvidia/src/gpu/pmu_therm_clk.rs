//! GV100 PMU `THERM` (`0x14`) and `CLK` (`0x0d`) INIT function RPCs.
//!
//! Recovered from the proprietary 580.178.04 `nv-kernel.o_binary` builders
//! that post through `_nv052461rm` (`0xa06450`). The VFIO trace in issue
//! #136 places these in the stock INIT order after the VOLT groups:
//!
//! - THERM: func 6 (#22), func 3 (#23), group SETs 24-27, func 0x0a (#28),
//!   func 4 (#29).
//! - CLK: group SETs 30-34, func 0x0a x2 (#35/#36), class 6 (#37).
//!
//! The builders are simple parameterized RPCs, not board-object groups:
//!
//! | builder | unit | func | length | payload |
//! |---|---|---|---|---|
//! | `_nv059144rm` | 0x14 | 6 | `0x1c` | u32 at `+0x14` and `+0x18` |
//! | `_nv016253rm` | 0x14 | 0x0a | `0x14` | byte at `+0x10` |
//! | `_nv016256rm` | 0x14 | 4 | `0x14` | byte at `+0x10` |
//! | `_nv016252rm` | 0x14 | 0x0b | `0x14` | byte at `+0x10` |
//! | `_nv059147rm` | 0x14 | 2 | `0x14` | byte at `+0x10` |
//! | `_nv059365rm` / `_nv059364rm` | 0x14 | 5 | `0x14` | byte at `+0x10` |
//! | `_nv012583rm` / `_nv020698rm` | 0x0d | 0x0a | `0x20` | byte at `+0x10` |
//!
//! The CLK func 0xa builders hard-code the byte (`5` in `_nv012583rm`,
//! `6` in `_nv020698rm`), which matches the trace's two #35/#36 commands.
//! The THERM byte/word values come from the client object and are not
//! recovered yet; the builders here take them as parameters.

/// `RM_PMU_UNIT_THERM` (`0x14`).
pub const UNIT_THERM: u8 = 0x14;
/// `RM_PMU_UNIT_CLK` (`0x0d`).
pub const UNIT_CLK: u8 = 0x0d;

/// THERM func 6 (`_nv059144rm`).
pub const FUNC_THERM_6: u8 = 0x06;
/// THERM func 0x0a (`_nv016253rm`).
pub const FUNC_THERM_0A: u8 = 0x0a;
/// THERM func 4 (`_nv016256rm`).
pub const FUNC_THERM_4: u8 = 0x04;
/// THERM func 0x0b (`_nv016252rm`).
pub const FUNC_THERM_0B: u8 = 0x0b;
/// THERM func 2 (`_nv059147rm`).
pub const FUNC_THERM_2: u8 = 0x02;
/// THERM func 5 (`_nv059365rm` / `_nv059364rm`).
pub const FUNC_THERM_5: u8 = 0x05;
/// CLK func 0x0a (`_nv012583rm` / `_nv020698rm`).
pub const FUNC_CLK_0A: u8 = 0x0a;

/// The one-byte-parameter THERM funcs (0xa, 4, 0xb, 2, 5).
pub const RPC_SIZE_THERM_BYTE: usize = 0x14;
/// THERM func 6 carries two copies of a u32 at `+0x14`/`+0x18`.
pub const RPC_SIZE_THERM_6: usize = 0x1c;
/// THERM func 3: the trace's `#23`, `+0x10..0x12 = 6c 18 04`.
pub const RPC_SIZE_THERM_3: usize = 0x14;
/// CLK func 0xa.
pub const RPC_SIZE_CLK_0A: usize = 0x20;
/// CLK func 0x0b (NAFLL domains + rail); the builder is not recovered.
pub const FUNC_CLK_0B: u8 = 0x0b;
/// The observed controller-off payload: `03` at `+0x10`, `04` at `+0x1c`.
pub const CLK_0A_OFF: (u8, u8) = (0x03, 0x04);
/// The observed controller-on payload: `02` at `+0x14`.
pub const CLK_0A_ON: u8 = 0x02;

/// The two CLK func-0xa domain bytes the stock builders hard-code.
pub const CLK_DOMAIN_A: u8 = 5;
pub const CLK_DOMAIN_B: u8 = 6;

/// A THERM one-byte-parameter RPC (funcs 0xa, 4, 0xb, 2, 5).
///
/// The stock builders zero a 0x10-byte header area, set the unit/func,
/// store the one-byte parameter at `+0x10`, and post `0x14` bytes.
pub fn init_therm_byte_rpc(rpc: &mut [u8; RPC_SIZE_THERM_BYTE], func: u8, param: u8) {
    let zero = core::hint::black_box(0u8);
    for byte in rpc.iter_mut() {
        *byte = core::hint::black_box(zero);
    }
    rpc[1] = UNIT_THERM;
    rpc[2] = func;
    rpc[0x10] = param;
}

/// THERM func 6 (`_nv059144rm`).
///
/// Stock writes `(*(obj+0x7738) - 1) << 8` into both `+0x14` and `+0x18`
/// when `obj+0x61` is set and `obj+0x34f` is clear; otherwise both stay
/// zero. The raw value is a parameter here because the client object is
/// not ported yet.
pub fn init_therm_6_rpc(rpc: &mut [u8; RPC_SIZE_THERM_6], value: u32) {
    let zero = core::hint::black_box(0u8);
    for byte in rpc.iter_mut() {
        *byte = core::hint::black_box(zero);
    }
    rpc[1] = UNIT_THERM;
    rpc[2] = FUNC_THERM_6;
    let bytes = value.to_le_bytes();
    rpc[0x14..0x18].copy_from_slice(&bytes);
    rpc[0x18..0x1c].copy_from_slice(&bytes);
}

/// CLK func 0xa (`_nv012583rm` / `_nv020698rm`).
///
/// Both builders zero a 0x10-byte header area, store the domain byte at
/// `+0x10` (`5` or `6`), and post `0x20` bytes.
pub fn init_clk_0a_rpc(rpc: &mut [u8; RPC_SIZE_CLK_0A], domain: u8) {
    let zero = core::hint::black_box(0u8);
    for byte in rpc.iter_mut() {
        *byte = core::hint::black_box(zero);
    }
    rpc[1] = UNIT_CLK;
    rpc[2] = FUNC_CLK_0A;
    rpc[0x10] = domain;
}

/// THERM func 3 (`#23` in the stock trace): three payload bytes at
/// `+0x10..+0x12` = `6c 18 04`.
pub fn init_therm_3_rpc(rpc: &mut [u8]) {
    if rpc.len() < RPC_SIZE_THERM_3 {
        return;
    }
    let zero = core::hint::black_box(0u8);
    for byte in &mut rpc[..RPC_SIZE_THERM_3] {
        *byte = core::hint::black_box(zero);
    }
    rpc[1] = UNIT_THERM;
    rpc[2] = 3;
    rpc[0x10] = 0x6c;
    rpc[0x11] = 0x18;
    rpc[0x12] = 0x04;
}

/// CLK `0x0a` controller off: `03` at `+0x10`, `04` at `+0x1c`.
///
/// Payload observed on a stock replay (`#353`), not yet REA-matched to a
/// builder; kept separate from the INIT `0x0a` builder, whose `+0x10` field
/// is the domain byte (`5`/`6`).
pub fn init_clk_0a_off_rpc(rpc: &mut [u8; RPC_SIZE_CLK_0A]) {
    let zero = core::hint::black_box(0u8);
    for byte in rpc.iter_mut() {
        *byte = core::hint::black_box(zero);
    }
    rpc[1] = UNIT_CLK;
    rpc[2] = FUNC_CLK_0A;
    rpc[0x10] = CLK_0A_OFF.0;
    rpc[0x1c] = CLK_0A_OFF.1;
}

/// CLK `0x0a` controller on: `02` at `+0x14` (observed, `#353`).
pub fn init_clk_0a_on_rpc(rpc: &mut [u8; RPC_SIZE_CLK_0A]) {
    let zero = core::hint::black_box(0u8);
    for byte in rpc.iter_mut() {
        *byte = core::hint::black_box(zero);
    }
    rpc[1] = UNIT_CLK;
    rpc[2] = FUNC_CLK_0A;
    rpc[0x14] = CLK_0A_ON;
}

/// CLK `0x0b`: four NAFLL domains plus the rail (`_nv020896rm`, length `0xd8`).
///
/// Request layout: `+0x10` = entry count (max `0xb`), then entries of `0xc`
/// bytes at `+0x14`: u32 `a`, u32 `b`, byte `c` (`+0x08`), three pad bytes.
pub const RPC_SIZE_CLK_0B: usize = 0xd8;
/// `_nv020896rm` refuses more than eleven clock objects.
pub const CLK_0B_MAX_ENTRIES: usize = 0x0b;

/// One `CLK 0x0b` entry (`0xc` bytes).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Clk0bEntry {
    pub a: u32,
    pub b: u32,
    pub c: u8,
}

/// Build the `CLK 0x0b` NAFLL/rail request. `None` if there are too many
/// entries; the caller supplies the values from the matched clock objects
/// (`[obj+0x74]`, `[obj+0x50]`, `[obj+0x5b]`).
pub fn init_clk_0b_rpc(rpc: &mut [u8; RPC_SIZE_CLK_0B], entries: &[Clk0bEntry]) -> Option<()> {
    // A zero-entry CLK 0x0b is not the stock domain change. Refuse it so a
    // caller that has not sourced the clock objects cannot turn the SET
    // sequence into a bare SET (W2 halted the PMU at PC15 0x2455c that way).
    if entries.is_empty() || entries.len() > CLK_0B_MAX_ENTRIES {
        return None;
    }
    let zero = core::hint::black_box(0u8);
    for byte in rpc.iter_mut() {
        *byte = core::hint::black_box(zero);
    }
    rpc[1] = UNIT_CLK;
    rpc[2] = FUNC_CLK_0B;
    rpc[0x10] = entries.len() as u8;
    for (index, entry) in entries.iter().enumerate() {
        let at = 0x14 + index * 0xc;
        rpc[at..at + 4].copy_from_slice(&entry.a.to_le_bytes());
        rpc[at + 4..at + 8].copy_from_slice(&entry.b.to_le_bytes());
        rpc[at + 8] = entry.c;
    }
    Some(())
}

/// CLK `0x0b` with the live rail tail.
///
/// The 2026-12-04 BAR3 capture shows `+0xa4 = 1`, `+0xa8 = 0` (rail),
/// `+0xac = target uV`, `+0xb0 = floor uV`. The tail pair matches the VOLT
/// SET that follows the domain change.
pub fn init_clk_0b_rpc_rail(
    rpc: &mut [u8; RPC_SIZE_CLK_0B],
    entries: &[Clk0bEntry],
    target_uv: u32,
    floor_uv: u32,
) -> Option<()> {
    init_clk_0b_rpc(rpc, entries)?;
    rpc[0xa4..0xa8].copy_from_slice(&1u32.to_le_bytes());
    rpc[0xac..0xb0].copy_from_slice(&target_uv.to_le_bytes());
    rpc[0xb0..0xb4].copy_from_slice(&floor_uv.to_le_bytes());
    Some(())
}

/// One CLK (`unit 0x0d`) primary SET group. Copy-outs are not part of the
/// SET path; the stock capture resolves them separately.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClkGroup {
    pub class: u8,
    pub surface: u32,
    pub region: u32,
    pub slots: u16,
}

/// The six stock CLK primary groups in INIT order (`therm-clock-init.md`).
pub const CLK_CLASSES: [ClkGroup; 6] = [
    ClkGroup {
        class: 1,
        surface: 0x79d30,
        region: 0x3270,
        slots: 0x190,
    },
    ClkGroup {
        class: 2,
        surface: 0x7f3f0,
        region: 0xaf80,
        slots: 0xb0,
    },
    ClkGroup {
        class: 3,
        surface: 0x79500,
        region: 0x830,
        slots: 0x40,
    },
    ClkGroup {
        class: 4,
        surface: 0x7ebc0,
        region: 0x830,
        slots: 0x40,
    },
    ClkGroup {
        class: 5,
        surface: 0x8a370,
        region: 0x20220,
        slots: 0x20,
    },
    ClkGroup {
        class: 6,
        surface: 0x7cfa0,
        region: 0x1c20,
        slots: 0xe0,
    },
];

/// One THERM (`unit 0x14`) class registration: the primary SET surface and
/// its copy-out, from the 580.178.04 constructors.
///
/// `slots` is the count the constructor passes to `_nv017931rm`; that helper
/// stores `max(arg, 0x20)` for the class-0x25 primary, so the stored count is
/// `0x20` there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ThermGroup {
    pub class: u8,
    pub surface: u32,
    pub region: u32,
    pub slots: u16,
    pub copy_surface: u32,
    pub copy_region: u32,
    pub copy_slots: u16,
}

/// The four stock THERM classes in INIT order (0x25, 0x22, 0x23, 0x24).
///
/// The primary surfaces are the `0x39-0x3c` cluster; the copy-outs are the
/// `0x3d-0x43` cluster listed in `therm-clock-init.md`.
pub const THERM_CLASSES: [ThermGroup; 4] = [
    ThermGroup {
        class: 0x25,
        surface: 0x3c8c0,
        region: 0x220,
        slots: 0x20,
        copy_surface: 0x41d20,
        copy_region: 0x410,
        copy_slots: 0x20,
    },
    ThermGroup {
        class: 0x22,
        surface: 0x3c4b0,
        region: 0x410,
        slots: 0x20,
        copy_surface: 0x43850,
        copy_region: 0x210,
        copy_slots: 0x10,
    },
    ThermGroup {
        class: 0x23,
        surface: 0x394b0,
        region: 0x3000,
        slots: 0x30,
        copy_surface: 0x3dd30,
        copy_region: 0x3ff0,
        copy_slots: 0x40,
    },
    ThermGroup {
        class: 0x24,
        surface: 0x3cae0,
        region: 0x1250,
        slots: 0x90,
        copy_surface: 0x42130,
        copy_region: 0x1720,
        copy_slots: 0xb0,
    },
];

/// INIT command index `3` (Perf class `0x19`), a class-0x25 dependency.
pub const CMD_PERF_3: u8 = 3;
/// INIT command index `17` (`VOLT` DEVICE group), the copy-out's optional
/// dependency when the client requests it.
pub const CMD_VOLT_DEVICE: u8 = 17;
/// INIT command index `21` (`VOLT` GET), a class-0x24 node dependency.
pub const CMD_THERM_CLASS24_POST: u8 = 21;
/// INIT command index `34` (`CLK` class 5): when it completes the class-0x25
/// primary node fires.
pub const CMD_THERM_CLASS25_PRIMARY: u8 = 34;
/// INIT command index `35` (`CLK` func `0x0a`): the class-0x25 copy-out and
/// the class-0x24 post wait for it.
pub const CMD_THERM_CLASS25_COPY: u8 = 35;

/// Bit `cmd` in an INIT dependency bitmap.
pub const fn cmd_bit(cmd: u8) -> u64 {
    1u64 << (cmd & 63)
}

/// Class-0x25 primary node dependencies: `{3, 34}` (`_nv059142rm` sets bits
/// `0x22` and `0x3`, then registers the node with `_nv016254rm`).
pub const fn class25_primary_deps() -> u64 {
    cmd_bit(CMD_PERF_3) | cmd_bit(CMD_THERM_CLASS25_PRIMARY)
}

/// Class-0x25 copy-out dependencies. The constructor sets bit `0x23`; when
/// `_nv016254rm`'s gate is true it also sets bit `0x11` (VOLT DEVICE), and the
/// caller-supplied mask can add more (`extra`).
pub const fn class25_copy_deps(copy_after_volt: bool, extra: u64) -> u64 {
    let mut deps = cmd_bit(CMD_THERM_CLASS25_COPY) | extra;
    if copy_after_volt {
        deps |= cmd_bit(CMD_VOLT_DEVICE);
    }
    deps
}

/// Class-0x24 node dependencies: `{21, 35}` (`_nv059214rm`).
pub const fn class24_post_deps() -> u64 {
    cmd_bit(CMD_THERM_CLASS24_POST) | cmd_bit(CMD_THERM_CLASS25_COPY)
}

/// `_nv059214rm` optional bit 9: set when the client's `+0x7325` byte is
/// nonzero (path A).
pub const CMD_THERM_CLASS24_NOTIFY: u8 = 0x09;

/// `_nv059214rm` alternate node mask (`{15}`) used when `pmu+0x80b != 0`
/// (path B, callback `_nv016310rm`).
pub const CMD_THERM_CLASS24_ALT: u8 = 0x0f;

/// Class-0x24 path-A dependencies with the optional notify bit.
pub const fn class24_post_deps_with_notify(notify: bool) -> u64 {
    let deps = class24_post_deps();
    if notify {
        deps | cmd_bit(CMD_THERM_CLASS24_NOTIFY)
    } else {
        deps
    }
}

/// Class-0x24 path-B dependencies: `{15}`.
pub const fn class24_alt_deps() -> u64 {
    cmd_bit(CMD_THERM_CLASS24_ALT)
}

/// `_nv016255rm`'s gate byte on the PMU object: the class-0x25 copy node
/// posts THERM func 0x0b only when `pmu+0x976` is set.
pub const THERM_COPY_GATE: u16 = 0x976;

/// `_nv016252rm`'s suppress byte: no func-0x0b post when `pmu+0x9a2` is set.
pub const THERM_COPY_SUPPRESS_GATE: u16 = 0x09a2;

/// `_nv053004rm`'s fire test: every dependency bit has completed.
pub const fn deps_satisfied(deps: u64, completed: u64) -> bool {
    deps & !completed == 0
}

/// The stock node's `+0x08` count: the number of dependency bits.
pub const fn dependency_count(deps: u64) -> u32 {
    deps.count_ones()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn therm_byte_rpcs_match_the_builders() {
        for func in [
            FUNC_THERM_0A,
            FUNC_THERM_4,
            FUNC_THERM_0B,
            FUNC_THERM_2,
            FUNC_THERM_5,
        ] {
            let mut rpc = [0xa5u8; RPC_SIZE_THERM_BYTE];
            init_therm_byte_rpc(&mut rpc, func, 0x12);
            assert_eq!(rpc[0], 0);
            assert_eq!(rpc[1], UNIT_THERM);
            assert_eq!(rpc[2], func);
            assert_eq!(rpc[0x10], 0x12);
            for (i, &b) in rpc.iter().enumerate() {
                if !matches!(i, 1 | 2 | 0x10) {
                    assert_eq!(b, 0, "unexpected byte at {i:#x}");
                }
            }
        }
    }

    #[test]
    fn therm_6_rpc_carries_the_u32_twice() {
        let mut rpc = [0xa5u8; RPC_SIZE_THERM_6];
        init_therm_6_rpc(&mut rpc, 0x0000_1200);
        assert_eq!(rpc[0], 0);
        assert_eq!(rpc[1], UNIT_THERM);
        assert_eq!(rpc[2], FUNC_THERM_6);
        assert_eq!(
            u32::from_le_bytes(rpc[0x14..0x18].try_into().unwrap()),
            0x0000_1200
        );
        assert_eq!(
            u32::from_le_bytes(rpc[0x18..0x1c].try_into().unwrap()),
            0x0000_1200
        );
        for (i, &b) in rpc.iter().enumerate() {
            if !matches!(i, 1 | 2 | 0x14..=0x1b) {
                assert_eq!(b, 0, "unexpected byte at {i:#x}");
            }
        }
    }

    #[test]
    fn clk_0a_rpc_matches_the_two_stock_domains() {
        for domain in [CLK_DOMAIN_A, CLK_DOMAIN_B] {
            let mut rpc = [0xa5u8; RPC_SIZE_CLK_0A];
            init_clk_0a_rpc(&mut rpc, domain);
            assert_eq!(rpc[0], 0);
            assert_eq!(rpc[1], UNIT_CLK);
            assert_eq!(rpc[2], FUNC_CLK_0A);
            assert_eq!(rpc[0x10], domain);
            for (i, &b) in rpc.iter().enumerate() {
                if !matches!(i, 1 | 2 | 0x10) {
                    assert_eq!(b, 0, "unexpected byte at {i:#x}");
                }
            }
        }
        assert_eq!(CLK_DOMAIN_A, 5);
        assert_eq!(CLK_DOMAIN_B, 6);
    }

    #[test]
    fn therm_classes_match_the_constructors() {
        assert_eq!(THERM_CLASSES.map(|g| g.class), [0x25, 0x22, 0x23, 0x24]);
        assert_eq!(THERM_CLASSES[0].surface, 0x3c8c0);
        assert_eq!(THERM_CLASSES[0].region, 0x220);
        assert_eq!(THERM_CLASSES[0].slots, 0x20);
        assert_eq!(THERM_CLASSES[0].copy_surface, 0x41d20);
        assert_eq!(THERM_CLASSES[0].copy_region, 0x410);
        assert_eq!(THERM_CLASSES[1].surface, 0x3c4b0);
        assert_eq!(THERM_CLASSES[1].copy_surface, 0x43850);
        assert_eq!(THERM_CLASSES[1].copy_region, 0x210);
        assert_eq!(THERM_CLASSES[2].surface, 0x394b0);
        assert_eq!(THERM_CLASSES[2].region, 0x3000);
        assert_eq!(THERM_CLASSES[2].copy_surface, 0x3dd30);
        assert_eq!(THERM_CLASSES[2].copy_region, 0x3ff0);
        assert_eq!(THERM_CLASSES[3].surface, 0x3cae0);
        assert_eq!(THERM_CLASSES[3].copy_surface, 0x42130);
        assert_eq!(THERM_CLASSES[3].copy_region, 0x1720);
        for group in &THERM_CLASSES {
            assert_eq!(group.surface & 0xf, 0, "surface alignment");
            assert_eq!(group.region & 0xf, 0, "region alignment");
            assert_eq!(group.copy_surface & 0xf, 0, "copy alignment");
            assert!(group.copy_region >= 0x210);
        }
    }

    #[test]
    fn class25_dependencies_match_nv059142rm() {
        assert_eq!(class25_primary_deps(), (1 << 3) | (1 << 34));
        assert_eq!(class25_copy_deps(false, 0), 1 << 35);
        assert_eq!(class25_copy_deps(true, 0), (1 << 35) | (1 << 17));
        assert_eq!(
            class25_copy_deps(true, 1 << 5),
            (1 << 35) | (1 << 17) | (1 << 5)
        );
        assert_eq!(dependency_count(class25_primary_deps()), 2);
        assert_eq!(class24_post_deps(), (1 << 21) | (1 << 35));
    }

    #[test]
    fn class24_variants_match_nv059214rm() {
        assert_eq!(class24_post_deps_with_notify(false), (1 << 21) | (1 << 35));
        assert_eq!(
            class24_post_deps_with_notify(true),
            (1 << 21) | (1 << 35) | (1 << 9)
        );
        assert_eq!(class24_alt_deps(), 1 << 15);
        assert_eq!(dependency_count(class24_alt_deps()), 1);
    }

    #[test]
    fn class25_copy_posts_therm_0b_with_the_flag_byte() {
        // `_nv016255rm` -> `_nv016252rm(gpu, 1)`: unit 0x14, func 0x0b,
        // length 0x14, payload[0x10] = flag; gated on pmu+0x976 and
        // suppressed by pmu+0x9a2.
        let mut rpc = [0u8; RPC_SIZE_THERM_BYTE];
        init_therm_byte_rpc(&mut rpc, FUNC_THERM_0B, 1);
        assert_eq!(rpc[1], UNIT_THERM);
        assert_eq!(rpc[2], FUNC_THERM_0B);
        assert_eq!(rpc[0x10], 1);
        assert_eq!(THERM_COPY_GATE, 0x976);
        assert_eq!(THERM_COPY_SUPPRESS_GATE, 0x09a2);
    }

    #[test]
    fn nodes_fire_only_when_all_dependencies_complete() {
        let primary = class25_primary_deps();
        assert!(!deps_satisfied(primary, 0));
        assert!(!deps_satisfied(primary, cmd_bit(CMD_PERF_3)));
        assert!(!deps_satisfied(primary, cmd_bit(CMD_THERM_CLASS25_PRIMARY)));
        assert!(deps_satisfied(
            primary,
            cmd_bit(CMD_PERF_3) | cmd_bit(CMD_THERM_CLASS25_PRIMARY)
        ));

        let copy = class25_copy_deps(true, 0);
        assert!(!deps_satisfied(copy, cmd_bit(CMD_THERM_CLASS25_COPY)));
        assert!(!deps_satisfied(copy, cmd_bit(CMD_VOLT_DEVICE)));
        assert!(deps_satisfied(
            copy,
            cmd_bit(CMD_THERM_CLASS25_COPY) | cmd_bit(CMD_VOLT_DEVICE)
        ));

        // The no-VOLT shape is the one the constructor registers by default.
        let copy_plain = class25_copy_deps(false, 0);

        // `_nv016254rm` marks command 35 inside the callback, which is what
        // releases the copy-out node; a copy node must not fire before it.
        let mut completed = cmd_bit(CMD_PERF_3) | cmd_bit(CMD_THERM_CLASS25_PRIMARY);
        assert!(deps_satisfied(primary, completed));
        assert!(!deps_satisfied(copy_plain, completed));
        completed |= cmd_bit(CMD_THERM_CLASS25_COPY);
        assert!(deps_satisfied(copy_plain, completed));
    }

    #[test]
    fn therm_func_three_matches_the_trace() {
        let mut rpc = [0xa5u8; RPC_SIZE_THERM_3];
        init_therm_3_rpc(&mut rpc);
        assert_eq!(rpc[0], 0);
        assert_eq!(rpc[1], UNIT_THERM);
        assert_eq!(rpc[2], 3);
        assert_eq!(&rpc[0x10..0x13], &[0x6c, 0x18, 0x04]);
        for (index, &byte) in rpc.iter().enumerate() {
            if !matches!(index, 1 | 2 | 0x10..=0x12) {
                assert_eq!(byte, 0, "unexpected byte at {index:#x}");
            }
        }
    }

    #[test]
    fn clk_0a_change_payloads_match_the_observation() {
        let mut off = [0xa5u8; RPC_SIZE_CLK_0A];
        init_clk_0a_off_rpc(&mut off);
        assert_eq!(off[1], UNIT_CLK);
        assert_eq!(off[2], FUNC_CLK_0A);
        assert_eq!(off[0x10], 0x03);
        assert_eq!(off[0x1c], 0x04);
        for (index, &byte) in off.iter().enumerate() {
            if !matches!(index, 1 | 2 | 0x10 | 0x1c) {
                assert_eq!(byte, 0, "unexpected byte at {index:#x}");
            }
        }
        let mut on = [0xa5u8; RPC_SIZE_CLK_0A];
        init_clk_0a_on_rpc(&mut on);
        assert_eq!(on[1], UNIT_CLK);
        assert_eq!(on[2], FUNC_CLK_0A);
        assert_eq!(on[0x14], 0x02);
        assert_eq!(on[0x10], 0);
    }

    #[test]
    fn clk_0b_rpc_carries_up_to_eleven_entries() {
        let entries = [
            Clk0bEntry {
                a: 0x1122_3344,
                b: 0x5566_7788,
                c: 0x99,
            },
            Clk0bEntry { a: 1, b: 2, c: 3 },
        ];
        let mut rpc = [0xa5u8; RPC_SIZE_CLK_0B];
        init_clk_0b_rpc(&mut rpc, &entries).unwrap();
        assert_eq!(rpc[1], UNIT_CLK);
        assert_eq!(rpc[2], FUNC_CLK_0B);
        assert_eq!(rpc[0x10], 2);
        assert_eq!(
            u32::from_le_bytes(rpc[0x14..0x18].try_into().unwrap()),
            0x1122_3344
        );
        assert_eq!(
            u32::from_le_bytes(rpc[0x18..0x1c].try_into().unwrap()),
            0x5566_7788
        );
        assert_eq!(rpc[0x1c], 0x99);
        assert_eq!(u32::from_le_bytes(rpc[0x20..0x24].try_into().unwrap()), 1);
        assert_eq!(u32::from_le_bytes(rpc[0x24..0x28].try_into().unwrap()), 2);
        assert_eq!(rpc[0x28], 3);
        for (index, &byte) in rpc.iter().enumerate() {
            if !matches!(index, 1 | 2 | 0x10 | 0x14..=0x1c | 0x20..=0x28) {
                assert_eq!(byte, 0, "unexpected byte at {index:#x}");
            }
        }
        let many = [Clk0bEntry { a: 0, b: 0, c: 0 }; CLK_0B_MAX_ENTRIES + 1];
        assert!(init_clk_0b_rpc(&mut rpc, &many).is_none());
        assert!(init_clk_0b_rpc(&mut rpc, &[]).is_none());
    }

    #[test]
    fn clk_0b_tail_matches_the_live_rail_pair() {
        let entries = [
            Clk0bEntry {
                a: 1,
                b: 1_237_000,
                c: 0,
            },
            Clk0bEntry {
                a: 2,
                b: 1_125_000,
                c: 0,
            },
            Clk0bEntry {
                a: 4,
                b: 1_102_000,
                c: 0,
            },
            Clk0bEntry {
                a: 0x0010_0000,
                b: 1_065_000,
                c: 0,
            },
        ];
        let mut rpc = [0xa5u8; RPC_SIZE_CLK_0B];
        init_clk_0b_rpc_rail(&mut rpc, &entries, 737_500, 693_750).unwrap();
        assert_eq!(rpc[0x10], 4);
        assert_eq!(u32::from_le_bytes(rpc[0x14..0x18].try_into().unwrap()), 1);
        assert_eq!(
            u32::from_le_bytes(rpc[0x18..0x1c].try_into().unwrap()),
            1_237_000
        );
        assert_eq!(u32::from_le_bytes(rpc[0xa4..0xa8].try_into().unwrap()), 1);
        assert_eq!(u32::from_le_bytes(rpc[0xa8..0xac].try_into().unwrap()), 0);
        assert_eq!(
            u32::from_le_bytes(rpc[0xac..0xb0].try_into().unwrap()),
            737_500
        );
        assert_eq!(
            u32::from_le_bytes(rpc[0xb0..0xb4].try_into().unwrap()),
            693_750
        );
    }

    #[test]
    fn clk_classes_match_the_registrations() {
        assert_eq!(CLK_CLASSES.map(|g| g.class), [1, 2, 3, 4, 5, 6]);
        assert_eq!(CLK_CLASSES[0].surface, 0x79d30);
        assert_eq!(CLK_CLASSES[0].region, 0x3270);
        assert_eq!(CLK_CLASSES[0].slots, 0x190);
        assert_eq!(CLK_CLASSES[1].surface, 0x7f3f0);
        assert_eq!(CLK_CLASSES[1].region, 0xaf80);
        assert_eq!(CLK_CLASSES[2].surface, 0x79500);
        assert_eq!(CLK_CLASSES[3].surface, 0x7ebc0);
        assert_eq!(CLK_CLASSES[4].surface, 0x8a370);
        assert_eq!(CLK_CLASSES[4].region, 0x20220);
        assert_eq!(CLK_CLASSES[5].surface, 0x7cfa0);
        assert_eq!(CLK_CLASSES[5].region, 0x1c20);
        for group in &CLK_CLASSES {
            assert_eq!(group.surface & 0xf, 0, "surface alignment");
            assert_eq!(group.region & 0xf, 0, "region alignment");
        }
    }
}
