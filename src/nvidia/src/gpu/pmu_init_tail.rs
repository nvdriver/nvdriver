//! Stock INIT tail request builders (commands 17-38).
//!
//! `STOCK_INIT_TAIL` in `pmu_init_graph` says what each command is. This
//! module says which ones can be built **exactly** from the recovered
//! builders, which are already handled by the VOLT path, and which must stop
//! the loop because their payload is not derived yet.
//!
//! Fail-closed is deliberate: a zero-filled THERM/CLK parameter is a
//! different command from stock and can halt the PMU. `run_tail` stops at the
//! first `Blocked` step and does not mark it complete.

use crate::gpu::pmu_init_graph::InitGraph;
use crate::gpu::pmu_therm_clk;

/// Largest tail request (`CLK` func `0x0a`, `0x20`).
pub const MAX_TAIL_RPC: usize = 0x20;

/// Why a step cannot be sent yet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Blocked {
    /// Commands 17-21 are posted by `runtime_pmu_volt_init_and_scale`.
    VoltHandled,
    /// A one-byte/word parameter comes from the client object (not ported).
    ClientValue(u8),
    /// The group bytes need the stock THERM capture.
    ThermCapture(u8),
    /// The group bytes need the CLK VBIOS entry maps.
    ClkGroup(u8),
    /// The PERF func-2 payload is not recovered.
    PerfFunc2,
}

/// What the tail can do with one command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// Build and send an RPC of this length.
    Rpc { len: usize },
    /// Already posted by the VOLT path; only mark the graph.
    AlreadyPosted,
    /// Stop the loop; do not send and do not mark.
    Blocked(Blocked),
}

/// The surface and length for group-SET steps the driver can fill.
pub fn group_surface(cmd: u8) -> Option<(u32, u32)> {
    match cmd {
        24 => Some((0x3c8c0, 0x220)), // THERM class 0x25
        _ => None,
    }
}

/// Classify one tail command.
pub fn step(cmd: u8) -> Step {
    match cmd {
        17..=21 => Step::AlreadyPosted,
        23 => Step::Rpc {
            len: pmu_therm_clk::RPC_SIZE_THERM_3,
        },
        24 => Step::Rpc {
            len: crate::gpu::pmu_pmgr::RPC_SIZE_BOARDOBJGRP_CMD,
        },
        35 | 36 => Step::Rpc {
            len: pmu_therm_clk::RPC_SIZE_CLK_0A,
        },
        22 => Step::Blocked(Blocked::ClientValue(22)),
        25 => Step::Blocked(Blocked::ThermCapture(0x22)),
        26 => Step::Blocked(Blocked::ThermCapture(0x23)),
        27 => Step::Blocked(Blocked::ThermCapture(0x24)),
        28 | 29 => Step::Blocked(Blocked::ClientValue(cmd)),
        30..=34 => Step::Blocked(Blocked::ClkGroup(cmd - 29)),
        37 => Step::Blocked(Blocked::ClkGroup(6)),
        38 => Step::Blocked(Blocked::PerfFunc2),
        _ => Step::Blocked(Blocked::ClientValue(cmd)),
    }
}

/// Build the exact RPC for a ready command. `out` must hold `MAX_TAIL_RPC`.
/// Returns the length, or the blocked reason.
pub fn bytes(cmd: u8, out: &mut [u8; MAX_TAIL_RPC]) -> Result<usize, Blocked> {
    let zero = core::hint::black_box(0u8);
    for byte in out.iter_mut() {
        *byte = core::hint::black_box(zero);
    }
    match cmd {
        20 => {
            let rpc = crate::gpu::pmu_volt::build_volt_load_rpc();
            out[..rpc.len()].copy_from_slice(&rpc);
            Ok(rpc.len())
        }
        21 => {
            let rpc = crate::gpu::pmu_volt::build_volt_rail_get_voltage_rpc(0);
            out[..rpc.len()].copy_from_slice(&rpc);
            Ok(rpc.len())
        }
        23 => {
            pmu_therm_clk::init_therm_3_rpc(out);
            Ok(pmu_therm_clk::RPC_SIZE_THERM_3)
        }
        24 => {
            // Generic BOARDOBJGRP SET: unit 0x14, func 0, class 0x25.
            out[1] = pmu_therm_clk::UNIT_THERM;
            out[2] = 0;
            out[0x10] = 0x25;
            Ok(crate::gpu::pmu_pmgr::RPC_SIZE_BOARDOBJGRP_CMD)
        }
        35 => {
            let mut rpc = [0u8; pmu_therm_clk::RPC_SIZE_CLK_0A];
            pmu_therm_clk::init_clk_0a_rpc(&mut rpc, pmu_therm_clk::CLK_DOMAIN_A);
            out[..rpc.len()].copy_from_slice(&rpc);
            Ok(rpc.len())
        }
        36 => {
            let mut rpc = [0u8; pmu_therm_clk::RPC_SIZE_CLK_0A];
            pmu_therm_clk::init_clk_0a_rpc(&mut rpc, pmu_therm_clk::CLK_DOMAIN_B);
            out[..rpc.len()].copy_from_slice(&rpc);
            Ok(rpc.len())
        }
        _ => Err(match step(cmd) {
            Step::Blocked(reason) => reason,
            _ => Blocked::ClientValue(cmd),
        }),
    }
}

/// The result of driving the tail.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Complete,
    Stopped { cmd: u8, reason: Blocked },
    SendFailed { cmd: u8 },
}

/// Drive commands `from..=to` through the graph. `send` returns `Ok(())` only
/// when the PMU accepted the RPC (status 0 or the OEM `0x56` skip). A blocked
/// step stops the loop before it is marked.
pub fn run_tail<F>(graph: &mut InitGraph<3>, from: u8, to: u8, mut send: F) -> Outcome
where
    F: FnMut(u8, &[u8]) -> bool,
{
    let mut cmd = from;
    while cmd <= to {
        match step(cmd) {
            Step::AlreadyPosted => {
                let _ = graph.complete(cmd);
            }
            Step::Blocked(reason) => return Outcome::Stopped { cmd, reason },
            Step::Rpc { len } => {
                let mut buf = [0u8; MAX_TAIL_RPC];
                let Ok(n) = bytes(cmd, &mut buf) else {
                    return Outcome::Stopped {
                        cmd,
                        reason: match step(cmd) {
                            Step::Blocked(reason) => reason,
                            _ => Blocked::ClientValue(cmd),
                        },
                    };
                };
                debug_assert_eq!(n, len);
                if !send(cmd, &buf[..n]) {
                    return Outcome::SendFailed { cmd };
                }
                let _ = graph.complete(cmd);
            }
        }
        if cmd == to {
            break;
        }
        cmd += 1;
    }
    Outcome::Complete
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpu::pmu_init_graph::STOCK_THERM_NODES;

    #[test]
    fn ready_and_blocked_sets_are_exact() {
        for cmd in 17..=21 {
            assert_eq!(step(cmd), Step::AlreadyPosted, "cmd {cmd}");
        }
        for cmd in [23, 24, 35, 36] {
            assert!(matches!(step(cmd), Step::Rpc { .. }), "cmd {cmd}");
        }
        for cmd in [22, 25, 26, 27, 28, 29, 30, 31, 32, 33, 34, 37, 38] {
            assert!(
                matches!(step(cmd), Step::Blocked(_)),
                "cmd {cmd} must be blocked"
            );
        }
    }

    #[test]
    fn therm_func_three_carries_the_trace_bytes() {
        let mut out = [0xa5u8; MAX_TAIL_RPC];
        let n = bytes(23, &mut out).unwrap();
        assert_eq!(n, 0x14);
        assert_eq!(out[1], pmu_therm_clk::UNIT_THERM);
        assert_eq!(out[2], 3);
        assert_eq!(&out[0x10..0x13], &[0x6c, 0x18, 0x04]);
        for (i, &b) in out.iter().enumerate() {
            if !matches!(i, 1 | 2 | 0x10..=0x12) {
                assert_eq!(b, 0, "unexpected byte at {i:#x}");
            }
        }
    }

    #[test]
    fn class25_set_is_unit_therm_class_25() {
        let mut out = [0xa5u8; MAX_TAIL_RPC];
        let n = bytes(24, &mut out).unwrap();
        assert_eq!(n, crate::gpu::pmu_pmgr::RPC_SIZE_BOARDOBJGRP_CMD);
        assert_eq!(out[0], 0);
        assert_eq!(out[1], 0x14);
        assert_eq!(out[2], 0);
        assert_eq!(out[0x10], 0x25);
        assert_eq!(out[0x11], 0);
        assert_eq!(group_surface(24), Some((0x3c8c0, 0x220)));
    }

    #[test]
    fn clk_func_0a_carries_domains_five_and_six() {
        for (cmd, domain) in [(35u8, 5u8), (36, 6)] {
            let mut out = [0xa5u8; MAX_TAIL_RPC];
            let n = bytes(cmd, &mut out).unwrap();
            assert_eq!(n, 0x20);
            assert_eq!(out[1], pmu_therm_clk::UNIT_CLK);
            assert_eq!(out[2], pmu_therm_clk::FUNC_CLK_0A);
            assert_eq!(out[0x10], domain);
        }
    }

    #[test]
    fn run_tail_stops_at_the_first_blocked_step() {
        let mut graph = InitGraph::new(STOCK_THERM_NODES);
        let mut sent = 0usize;
        let outcome = run_tail(&mut graph, 22, 38, |_, _| {
            sent += 1;
            true
        });
        assert_eq!(
            outcome,
            Outcome::Stopped {
                cmd: 22,
                reason: Blocked::ClientValue(22)
            }
        );
        assert_eq!(sent, 0);
        assert_eq!(graph.fired(), 0);
    }

    #[test]
    fn run_tail_marks_already_posted_and_ready_steps() {
        let mut graph = InitGraph::new(STOCK_THERM_NODES);
        let mut sent = [0u8; 16];
        let mut count = 0usize;
        // 17..=21 are AlreadyPosted; 22 blocks, so the tail stops there.
        let outcome = run_tail(&mut graph, 17, 38, |cmd, _| {
            sent[count] = cmd;
            count += 1;
            true
        });
        assert_eq!(
            outcome,
            Outcome::Stopped {
                cmd: 22,
                reason: Blocked::ClientValue(22)
            }
        );
        assert_eq!(count, 0);
        for cmd in 17..=21 {
            assert_eq!(graph.completed() & (1 << cmd), 1 << cmd, "cmd {cmd}");
        }
    }
}
