//! INIT client-loop dependency graph (580.178.04).
//!
//! The loop is an event-driven sequencer, not a flat command list:
//!
//! - `_nv052999rm(container, callback, mask, out)` registers a node. `mask`
//!   is a 64-bit set of command indices; the helper stores `popcount(mask)`
//!   at `+0x08`, the callback at `+0x18`, and the node waits on the
//!   container list at `+0x58`.
//! - `_nv053004rm(container, N)` sets bit `N` in the completed mask and fires
//!   every node whose mask is a subset; the callback runs as
//!   `fn(container+0x80, 1)`.
//! - `_nv017901rm` tests a bit, `_nv017889rm` popcounts, `_nv017897rm` sets,
//!   `_nv017882rm` ANDs, `_nv017883rm` clears.
//!
//! The known stock nodes (`analysis/closed-driver-580/init-client-loop.md`):
//!
//! | node | deps | marks |
//! |---|---|---|
//! | THERM `0x25` primary `_nv016254rm` | `{3, 34}` | `35` |
//! | THERM `0x25` copy `_nv016255rm` | `{35}` (+`17` when gated) | — |
//! | THERM `0x24` post `_nv059214rm` | `{21, 35}` | — |
//!
//! The primary's callback runs the clock apply (`[clock+0x2f8]`) and then
//! `_nv053004rm(container, 0x23)`, which is what releases the copy-out. This
//! is why a flat "post groups in order" sequence cannot reproduce the stock
//! release points.

use crate::gpu::{pmu_init_groups, pmu_therm_clk, pmu_volt};

/// `_nv053004rm` accepts command indices `<= 0x3f`.
pub const MAX_COMMAND: u8 = 0x3f;

/// A side effect a fired node performs on the completed mask.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    /// The callback calls `_nv053004rm(container, N)`.
    Mark(u8),
    /// The callback marks two commands in sequence (VOLT groups then LOAD).
    Mark2(u8, u8),
    /// The callback has no further command side effect.
    None,
}

/// One node in the INIT graph.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Node {
    pub deps: u64,
    pub action: Action,
}

/// Fixed-capacity graph; `N <= 64` so the fired set fits a `u64`.
pub struct InitGraph<const N: usize> {
    completed: u64,
    nodes: [Node; N],
    fired: u64,
}

impl<const N: usize> InitGraph<N> {
    pub const fn new(nodes: [Node; N]) -> Self {
        Self {
            completed: 0,
            nodes,
            fired: 0,
        }
    }

    pub const fn completed(&self) -> u64 {
        self.completed
    }

    pub const fn fired(&self) -> u64 {
        self.fired
    }

    fn set(&mut self, cmd: u8) {
        self.completed |= 1u64 << (cmd & 63);
    }

    /// Mark `cmd` complete and fire every newly satisfied node, including
    /// nodes released by a fired node's `Mark` action. Returns the fired
    /// mask, or `None` if `cmd` is outside the 0..=0x3f range.
    pub fn complete(&mut self, cmd: u8) -> Option<u64> {
        if cmd > MAX_COMMAND {
            return None;
        }
        self.set(cmd);
        loop {
            let mut changed = false;
            for index in 0..N {
                let bit = 1u64 << index;
                if self.fired & bit != 0 {
                    continue;
                }
                if self.nodes[index].deps & !self.completed != 0 {
                    continue;
                }
                self.fired |= bit;
                match self.nodes[index].action {
                    Action::Mark(next) => self.set(next),
                    Action::Mark2(first, second) => {
                        self.set(first);
                        self.set(second);
                    }
                    Action::None => {}
                }
                changed = true;
            }
            if !changed {
                break;
            }
        }
        Some(self.fired)
    }
}

/// The three THERM client nodes, in registration order.
pub const STOCK_THERM_NODES: [Node; 3] = [
    Node {
        deps: pmu_therm_clk::class25_primary_deps(),
        action: Action::Mark(pmu_therm_clk::CMD_THERM_CLASS25_COPY),
    },
    Node {
        deps: pmu_therm_clk::class25_copy_deps(false, 0),
        action: Action::None,
    },
    Node {
        deps: pmu_therm_clk::class24_post_deps(),
        action: Action::None,
    },
];

/// `STOCK_THERM_NODES` indices.
pub const CLASS25_PRIMARY: u32 = 0;
pub const CLASS25_COPY: u32 = 1;
pub const CLASS24_POST: u32 = 2;

/// The VOLT client node is released by the client walk's command **47**
/// (`_nv060690rm` sets bit `0x2f`), not by the nine Perf/Pmgr groups.
pub const CMD_VOLT_NODE: u8 = 47;
/// `_nv060700rm` marks command 6 after posting DEVICE/RAIL/POLICY.
pub const CMD_VOLT_GROUPS_MARK: u8 = 6;
/// The VOLT LOAD pass marks command 7.
pub const CMD_VOLT_LOAD_MARK: u8 = 7;

/// The VOLT release: one node `{47}` whose callback posts the three groups,
/// then LOAD, and marks 6 and 7.
///
/// A direct post at commands 17-19 does not satisfy `{47}`, which is the
/// executable statement of the early-VOLT ordering bug.
pub const STOCK_VOLT_NODES: [Node; 1] = [Node {
    deps: pmu_therm_clk::cmd_bit(CMD_VOLT_NODE),
    action: Action::Mark2(CMD_VOLT_GROUPS_MARK, CMD_VOLT_LOAD_MARK),
}];

/// The client-walk drain that releases the VOLT node (`0x2f`).
pub const VOLT_CLIENT_DRAIN: u8 = 0x2f;

/// The kind of a client-loop command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepKind {
    /// `BOARDOBJ_GRP_CMD` SET for `class`.
    GroupSet,
    /// A unit function command (`func`).
    Func(u8),
}

/// One command in the stock INIT tail.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InitStep {
    pub cmd: u8,
    pub unit: u8,
    pub class: u8,
    pub kind: StepKind,
    /// The one-byte payload for the few funcs that carry one (CLK `0x0a`).
    pub arg: u8,
}

/// Commands 17-38 from the stock trace, after the nine Perf/Pmgr groups
/// (`therm-clock-init.md`, trace `#17-#38`).
///
/// `17-19` VOLT groups, `20` LOAD, `21` GET, `22-29` THERM, `30-37` CLK,
/// `38` PERF func 2. The four THERM group classes are in stock order
/// (`0x25, 0x22, 0x23, 0x24`); CLK classes `1..5` then `6`.
pub const STOCK_INIT_TAIL: [InitStep; 22] = [
    InitStep {
        cmd: 17,
        unit: pmu_volt::UNIT_VOLT,
        class: pmu_volt::CLASS_VOLT_DEVICE,
        kind: StepKind::GroupSet,
        arg: 0,
    },
    InitStep {
        cmd: 18,
        unit: pmu_volt::UNIT_VOLT,
        class: pmu_volt::CLASS_VOLT_RAIL,
        kind: StepKind::GroupSet,
        arg: 0,
    },
    InitStep {
        cmd: 19,
        unit: pmu_volt::UNIT_VOLT,
        class: pmu_volt::CLASS_VOLT_POLICY,
        kind: StepKind::GroupSet,
        arg: 0,
    },
    InitStep {
        cmd: 20,
        unit: pmu_volt::UNIT_VOLT,
        class: 0,
        kind: StepKind::Func(pmu_volt::FUNC_VOLT_LOAD),
        arg: 0,
    },
    InitStep {
        cmd: 21,
        unit: pmu_volt::UNIT_VOLT,
        class: 0,
        kind: StepKind::Func(pmu_volt::FUNC_VOLT_RAIL_GET_VOLTAGE),
        arg: 0,
    },
    InitStep {
        cmd: 22,
        unit: pmu_therm_clk::UNIT_THERM,
        class: 0,
        kind: StepKind::Func(pmu_therm_clk::FUNC_THERM_6),
        arg: 0,
    },
    InitStep {
        cmd: 23,
        unit: pmu_therm_clk::UNIT_THERM,
        class: 0,
        kind: StepKind::Func(3),
        arg: 0,
    },
    InitStep {
        cmd: 24,
        unit: pmu_therm_clk::UNIT_THERM,
        class: 0x25,
        kind: StepKind::GroupSet,
        arg: 0,
    },
    InitStep {
        cmd: 25,
        unit: pmu_therm_clk::UNIT_THERM,
        class: 0x22,
        kind: StepKind::GroupSet,
        arg: 0,
    },
    InitStep {
        cmd: 26,
        unit: pmu_therm_clk::UNIT_THERM,
        class: 0x23,
        kind: StepKind::GroupSet,
        arg: 0,
    },
    InitStep {
        cmd: 27,
        unit: pmu_therm_clk::UNIT_THERM,
        class: 0x24,
        kind: StepKind::GroupSet,
        arg: 0,
    },
    InitStep {
        cmd: 28,
        unit: pmu_therm_clk::UNIT_THERM,
        class: 0,
        kind: StepKind::Func(pmu_therm_clk::FUNC_THERM_0A),
        arg: 0,
    },
    InitStep {
        cmd: 29,
        unit: pmu_therm_clk::UNIT_THERM,
        class: 0,
        kind: StepKind::Func(pmu_therm_clk::FUNC_THERM_4),
        arg: 0,
    },
    InitStep {
        cmd: 30,
        unit: pmu_therm_clk::UNIT_CLK,
        class: 1,
        kind: StepKind::GroupSet,
        arg: 0,
    },
    InitStep {
        cmd: 31,
        unit: pmu_therm_clk::UNIT_CLK,
        class: 2,
        kind: StepKind::GroupSet,
        arg: 0,
    },
    InitStep {
        cmd: 32,
        unit: pmu_therm_clk::UNIT_CLK,
        class: 3,
        kind: StepKind::GroupSet,
        arg: 0,
    },
    InitStep {
        cmd: 33,
        unit: pmu_therm_clk::UNIT_CLK,
        class: 4,
        kind: StepKind::GroupSet,
        arg: 0,
    },
    InitStep {
        cmd: 34,
        unit: pmu_therm_clk::UNIT_CLK,
        class: 5,
        kind: StepKind::GroupSet,
        arg: 0,
    },
    InitStep {
        cmd: 35,
        unit: pmu_therm_clk::UNIT_CLK,
        class: 0,
        kind: StepKind::Func(pmu_therm_clk::FUNC_CLK_0A),
        arg: pmu_therm_clk::CLK_DOMAIN_A,
    },
    InitStep {
        cmd: 36,
        unit: pmu_therm_clk::UNIT_CLK,
        class: 0,
        kind: StepKind::Func(pmu_therm_clk::FUNC_CLK_0A),
        arg: pmu_therm_clk::CLK_DOMAIN_B,
    },
    InitStep {
        cmd: 37,
        unit: pmu_therm_clk::UNIT_CLK,
        class: 6,
        kind: StepKind::GroupSet,
        arg: 0,
    },
    InitStep {
        cmd: 38,
        unit: pmu_init_groups::UNIT_PERF,
        class: 0,
        kind: StepKind::Func(2),
        arg: 0,
    },
];

/// The stock tail step for `cmd`, if it is in `17..=38`.
pub fn stock_init_tail(cmd: u8) -> Option<InitStep> {
    STOCK_INIT_TAIL.iter().copied().find(|step| step.cmd == cmd)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn class25_primary_releases_the_copy_out_inside_its_own_fire() {
        let mut graph = InitGraph::new(STOCK_THERM_NODES);
        assert_eq!(graph.complete(pmu_therm_clk::CMD_PERF_3), Some(0));
        assert_eq!(graph.fired(), 0);

        let fired = graph
            .complete(pmu_therm_clk::CMD_THERM_CLASS25_PRIMARY)
            .unwrap();
        assert_eq!(fired, (1 << CLASS25_PRIMARY) | (1 << CLASS25_COPY));
        assert_eq!(
            graph.completed() & (1 << pmu_therm_clk::CMD_THERM_CLASS25_COPY),
            1 << pmu_therm_clk::CMD_THERM_CLASS25_COPY,
            "primary marks command 35"
        );
        assert_eq!(graph.fired() & (1 << CLASS24_POST), 0);

        let fired = graph
            .complete(pmu_therm_clk::CMD_THERM_CLASS24_POST)
            .unwrap();
        assert_eq!(fired, 0b111);
    }

    #[test]
    fn command_35_alone_releases_only_the_copy_out() {
        let mut graph = InitGraph::new(STOCK_THERM_NODES);
        let fired = graph
            .complete(pmu_therm_clk::CMD_THERM_CLASS25_COPY)
            .unwrap();
        assert_eq!(fired, 1 << CLASS25_COPY);
    }

    #[test]
    fn class24_variants_fire_on_their_own_masks() {
        // `_nv059214rm` path A: `{21, 35}` plus bit 9 when client+0x7325.
        let path_a = [
            Node {
                deps: pmu_therm_clk::class25_primary_deps(),
                action: Action::Mark(pmu_therm_clk::CMD_THERM_CLASS25_COPY),
            },
            Node {
                deps: pmu_therm_clk::class25_copy_deps(false, 0),
                action: Action::None,
            },
            Node {
                deps: pmu_therm_clk::class24_post_deps_with_notify(true),
                action: Action::None,
            },
        ];
        let mut graph = InitGraph::new(path_a);
        graph.complete(pmu_therm_clk::CMD_PERF_3);
        graph.complete(pmu_therm_clk::CMD_THERM_CLASS25_PRIMARY);
        graph.complete(pmu_therm_clk::CMD_THERM_CLASS24_POST);
        assert_eq!(
            graph.fired() & (1 << CLASS24_POST),
            0,
            "bit 9 still missing"
        );
        graph.complete(pmu_therm_clk::CMD_THERM_CLASS24_NOTIFY);
        assert_ne!(graph.fired() & (1 << CLASS24_POST), 0);

        // Path B is the alternate single-bit `{15}` node.
        let path_b = [Node {
            deps: pmu_therm_clk::class24_alt_deps(),
            action: Action::None,
        }];
        let mut graph = InitGraph::new(path_b);
        assert_eq!(
            graph.complete(pmu_therm_clk::CMD_THERM_CLASS24_ALT),
            Some(1)
        );
    }

    #[test]
    fn out_of_range_commands_are_rejected() {
        let mut graph = InitGraph::new(STOCK_THERM_NODES);
        assert_eq!(graph.complete(MAX_COMMAND + 1), None);
        assert_eq!(graph.completed(), 0);
    }

    #[test]
    fn stock_init_tail_covers_17_to_38() {
        for (index, step) in STOCK_INIT_TAIL.iter().enumerate() {
            assert_eq!(usize::from(step.cmd), 17 + index);
            assert_eq!(stock_init_tail(step.cmd), Some(*step));
        }
        assert_eq!(stock_init_tail(16), None);
        assert_eq!(stock_init_tail(39), None);
    }

    #[test]
    fn stock_init_tail_matches_the_trace_units_and_classes() {
        let therm: [u8; 4] = [24, 25, 26, 27].map(|cmd| stock_init_tail(cmd).unwrap().class);
        assert_eq!(therm, [0x25, 0x22, 0x23, 0x24]);
        let clk: [u8; 6] = [30, 31, 32, 33, 34, 37].map(|cmd| stock_init_tail(cmd).unwrap().class);
        assert_eq!(clk, [1, 2, 3, 4, 5, 6]);
        assert!(matches!(
            stock_init_tail(20).unwrap().kind,
            StepKind::Func(3)
        ));
        assert!(matches!(
            stock_init_tail(21).unwrap().kind,
            StepKind::Func(4)
        ));
        assert!(matches!(
            stock_init_tail(22).unwrap().kind,
            StepKind::Func(6)
        ));
        assert!(matches!(
            stock_init_tail(23).unwrap().kind,
            StepKind::Func(3)
        ));
        assert!(matches!(
            stock_init_tail(28).unwrap().kind,
            StepKind::Func(0x0a)
        ));
        assert!(matches!(
            stock_init_tail(29).unwrap().kind,
            StepKind::Func(4)
        ));
        assert_eq!(stock_init_tail(35).unwrap().arg, 5);
        assert_eq!(stock_init_tail(36).unwrap().arg, 6);
        assert_eq!(
            stock_init_tail(38).unwrap().unit,
            pmu_init_groups::UNIT_PERF
        );
        assert!(matches!(
            stock_init_tail(38).unwrap().kind,
            StepKind::Func(2)
        ));
    }

    #[test]
    fn running_the_tail_fires_the_therm_nodes_at_command_34() {
        let mut graph = InitGraph::new(STOCK_THERM_NODES);
        for cmd in 1..=9 {
            graph.complete(cmd);
        }
        for cmd in 17..=33 {
            let fired = graph.complete(cmd).unwrap();
            assert_eq!(fired, 0, "no node may fire before command 34");
        }
        let fired = graph.complete(34).unwrap();
        assert_eq!(fired, 0b111, "primary, copy-out and class-0x24 all fire");
    }

    #[test]
    fn volt_node_is_released_by_command_47_not_by_the_early_groups() {
        let mut graph = InitGraph::new(STOCK_VOLT_NODES);
        for cmd in 1..=46 {
            let _ = graph.complete(cmd);
        }
        assert_eq!(graph.fired(), 0, "nothing before command 47");
        let fired = graph.complete(CMD_VOLT_NODE).unwrap();
        assert_eq!(fired, 0b1, "one node posts groups + LOAD");
        assert_eq!(
            graph.completed() & pmu_therm_clk::cmd_bit(CMD_VOLT_GROUPS_MARK),
            pmu_therm_clk::cmd_bit(CMD_VOLT_GROUPS_MARK)
        );
        assert_eq!(
            graph.completed() & pmu_therm_clk::cmd_bit(CMD_VOLT_LOAD_MARK),
            pmu_therm_clk::cmd_bit(CMD_VOLT_LOAD_MARK)
        );
        assert_eq!(VOLT_CLIENT_DRAIN, 0x2f);
    }

    #[test]
    fn early_volt_post_at_17_to_19_does_not_release_the_node() {
        let mut graph = InitGraph::new(STOCK_VOLT_NODES);
        for cmd in 1..=9 {
            let _ = graph.complete(cmd);
        }
        for cmd in 17..=19 {
            let _ = graph.complete(cmd);
        }
        assert_eq!(
            graph.fired(),
            0,
            "direct 17-19 post is not the stock release"
        );
    }
}
