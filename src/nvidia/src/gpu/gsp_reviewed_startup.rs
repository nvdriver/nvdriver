use super::capability_contract::{ComponentId, ComponentKind as K, InterfaceVersion, Requirement};
use super::component_manifest::{
    BindError, BoundPlan, DeviceScope, Firmware, Implementation, Manifest, Policy,
};
use super::gsp_runtime_plan::{CopySetup, Stage, StartupPlan};

/// Exact interface identity for the existing startup execution seam.
/// Multiple memory instances distinguish the ordered providers, not GPU engines.
pub const fn requirement(stage: Stage) -> Requirement {
    let (kind, instance) = match stage {
        Stage::Memory { .. } => (K::Memory, 0),
        Stage::Bar1(_) => (K::Memory, 1),
        Stage::SystemMemory => (K::Memory, 2),
        Stage::Graphics => (K::Graphics, 0),
        Stage::DeviceInfo => (K::Scheduler, 0),
        Stage::Display => (K::Display, 0),
        Stage::Telemetry(_) => (K::PowerThermal, 0),
        Stage::CopyClassDatabase => (K::Copy, 0),
        Stage::CopyPceLce => (K::Copy, 1),
        Stage::Events => (K::InterruptReset, 0),
    };
    Requirement {
        component: ComponentId { kind, instance },
        version: InterfaceVersion { major: 1, minor: 0 },
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum ReviewedError<E> {
    EvidenceMissing,
    Binding(BindError),
    InvalidStartup,
    StaleScope,
    Provider(E),
}

/// A single-use prepared selection. The plan is owned, with no borrowed
/// provider pointers or mutable manifest entries surviving preflight.
/// The owner must hold the device lease and supply independently verified
/// current scope at execution. This type does not authenticate evidence.
pub struct PreparedStartup {
    scope: DeviceScope,
    plan: StartupPlan,
}

impl PreparedStartup {
    /// Compare to the legacy selector without invoking hardware providers.
    /// A difference is a review finding, never an implicit fallback.
    pub fn matches_existing(
        &self,
        current: DeviceScope,
        gmc: bool,
    ) -> Result<bool, ReviewedError<core::convert::Infallible>> {
        if self.scope != current {
            return Err(ReviewedError::StaleScope);
        }
        Ok(self.plan == StartupPlan::for_existing_boot(current.chip, gmc))
    }

    /// Consume the prepared selection, rechecking exact scope before any
    /// provider call. The original owner still controls cleanup on error.
    pub fn execute<E>(
        self,
        current: DeviceScope,
        invoke: impl FnMut(Stage) -> Result<(), E>,
    ) -> Result<(), ReviewedError<E>> {
        if self.scope != current {
            return Err(ReviewedError::StaleScope);
        }
        self.plan.execute(invoke).map_err(ReviewedError::Provider)
    }
}

/// Preflight the entire startup without invoking any provider.
/// Post-startup observations cannot authorize earlier stages. The caller
/// must establish complete, current scope BEFORE preparation and execution.
/// No new hardware admission or independent qualification is implied.
pub fn prepare_reviewed<E>(
    scope: DeviceScope,
    manifest: &Manifest<'_>,
    order: &[Requirement],
    providers: &[Implementation<'_, Stage>],
) -> Result<PreparedStartup, ReviewedError<E>> {
    // A split-RM startup necessarily follows firmware boot. Reject missing
    // digest sentinels; nonzero hashes are not by themselves proof.
    let Firmware::Verified {
        image_digest,
        abi_digest,
    } = scope.firmware
    else {
        return Err(ReviewedError::EvidenceMissing);
    };
    if image_digest == [0; 32]
        || abi_digest == [0; 32]
        || scope.topology_digest == [0; 32]
        || scope.board_limits_digest == [0; 32]
    {
        return Err(ReviewedError::EvidenceMissing);
    }
    let bound = BoundPlan::new(
        manifest,
        scope,
        order,
        order,
        Policy::PhysicallyQualified,
        providers,
    )
    .map_err(ReviewedError::Binding)?;
    let stage = |index: usize| -> Result<Stage, ReviewedError<E>> {
        let r = *order.get(index).ok_or(ReviewedError::InvalidStartup)?;
        let s = *bound.provider(scope, r).map_err(ReviewedError::Binding)?;
        if requirement(s) != r {
            return Err(ReviewedError::InvalidStartup);
        }
        Ok(s)
    };
    let Stage::Memory { v3, copy } = stage(0)? else {
        return Err(ReviewedError::InvalidStartup);
    };
    let Stage::Bar1(bar1) = stage(1)? else {
        return Err(ReviewedError::InvalidStartup);
    };
    let Stage::Telemetry(telemetry) = stage(6)? else {
        return Err(ReviewedError::InvalidStartup);
    };
    // Physical qualification and matching provider identities do not extend
    // a stage beyond its existing architecture-specific scope.
    let ga100 = StartupPlan::ga100_copy_mapping_supported(scope.chip);
    if (copy == CopySetup::Ga100ClassDatabase) != ga100 {
        return Err(ReviewedError::InvalidStartup);
    }
    let plan = StartupPlan::from_reviewed_choices(v3, copy, bar1, telemetry);
    let mut i = 0;
    plan.execute(|expected| {
        if stage(i)? != expected {
            return Err(ReviewedError::InvalidStartup);
        }
        i += 1;
        Ok(())
    })?;
    if i != order.len() {
        return Err(ReviewedError::InvalidStartup);
    }
    Ok(PreparedStartup { scope, plan })
}

/// Immediate prepare-and-execute convenience path. No legacy fallback on
/// validation or provider failure.
pub fn execute_reviewed<E>(
    scope: DeviceScope,
    manifest: &Manifest<'_>,
    order: &[Requirement],
    providers: &[Implementation<'_, Stage>],
    invoke: impl FnMut(Stage) -> Result<(), E>,
) -> Result<(), ReviewedError<E>> {
    prepare_reviewed(scope, manifest, order, providers)?.execute(scope, invoke)
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::super::gsp_runtime_plan::{Bar1Setup, TelemetrySetup};
    use super::super::{
        capability_contract::{Activation, Capability, Contract, Qualification},
        chip_arch::BootId,
        component_manifest::Candidate,
        gv100::load::access::PciAddress,
    };
    use super::*;
    use core::num::NonZeroU64;
    use std::vec::Vec;

    fn scope() -> DeviceScope {
        DeviceScope {
            pci: PciAddress {
                domain: 0,
                bus: 1,
                slot: 0,
                function: 0,
            },
            generation: NonZeroU64::new(1).unwrap(),
            chip: BootId::decode(0, 0x3f100000),
            product: 0xffff,
            subsystem_vendor: 0xffff,
            subsystem_device: 0xffff,
            firmware: Firmware::Verified {
                image_digest: [1; 32],
                abi_digest: [2; 32],
            },
            topology_digest: [3; 32],
            board_limits_digest: [4; 32],
        }
    }
    fn fixture(
        s: DeviceScope,
        stages: &[Stage],
        q: Qualification,
        order: &[Requirement],
        actual: DeviceScope,
        fail: Option<usize>,
    ) -> (Result<(), ReviewedError<i32>>, Vec<Stage>) {
        let entries = stages
            .iter()
            .enumerate()
            .map(|(i, st)| {
                let r = requirement(*st);
                // Explicit dependency on the preceding stage.
                Candidate {
                    scope: s,
                    contract: Contract {
                        component: r.component,
                        version: r.version,
                        requires: if i == 0 { &[] } else { &order[i - 1..i] },
                    },
                    capability: Capability::Compatible {
                        activation: Activation::Disabled,
                        qualification: q,
                    },
                }
            })
            .collect::<Vec<_>>();
        let m = Manifest::new(s, &entries).unwrap();
        let providers = stages
            .iter()
            .map(|st| Implementation {
                scope: s,
                requirement: requirement(*st),
                provider: st,
            })
            .collect::<Vec<_>>();
        let mut calls = Vec::new();
        let result = execute_reviewed(actual, &m, order, &providers, |st| {
            calls.push(st);
            if fail == Some(calls.len()) {
                Err(-12)
            } else {
                Ok(())
            }
        });
        (result, calls)
    }
    const STAGES: [Stage; 9] = [
        Stage::Memory {
            v3: true,
            copy: CopySetup::ClassDatabase,
        },
        Stage::Bar1(Bar1Setup::Standard),
        Stage::SystemMemory,
        Stage::Graphics,
        Stage::DeviceInfo,
        Stage::Display,
        Stage::Telemetry(TelemetrySetup::SuppressedForGmc),
        Stage::CopyClassDatabase,
        Stage::Events,
    ];
    #[test]
    fn prepared_plan_rechecks_scope_and_compares_without_dispatch() {
        // Synthetic reviewed scope; a compatible choice is not physical evidence.
        let s = DeviceScope {
            chip: BootId::decode(0, 0x1b210100),
            ..scope()
        };
        let order = STAGES.map(requirement);
        let entries = STAGES
            .iter()
            .enumerate()
            .map(|(i, st)| {
                let r = requirement(*st);
                Candidate {
                    scope: s,
                    contract: Contract {
                        component: r.component,
                        version: r.version,
                        requires: if i == 0 { &[] } else { &order[i - 1..i] },
                    },
                    capability: Capability::Compatible {
                        activation: Activation::Disabled,
                        qualification: Qualification::Physical,
                    },
                }
            })
            .collect::<Vec<_>>();
        let manifest = Manifest::new(s, &entries).unwrap();
        let providers = STAGES
            .iter()
            .map(|st| Implementation {
                scope: s,
                requirement: requirement(*st),
                provider: st,
            })
            .collect::<Vec<_>>();
        let prepared = || prepare_reviewed::<i32>(s, &manifest, &order, &providers).unwrap();
        let stale = DeviceScope {
            generation: NonZeroU64::new(2).unwrap(),
            ..s
        };
        assert_eq!(
            prepared().matches_existing(stale, true),
            Err(ReviewedError::StaleScope)
        );
        let matching = StartupPlan::for_existing_boot(s.chip, true);
        let mut expected = Vec::new();
        matching
            .execute(|st| {
                expected.push(st);
                Ok::<(), i32>(())
            })
            .unwrap();
        assert_eq!(expected, STAGES);
        assert_eq!(prepared().matches_existing(s, true), Ok(true));
        assert_eq!(prepared().matches_existing(s, false), Ok(false));
        for changed in [
            stale,
            DeviceScope {
                board_limits_digest: [9; 32],
                ..s
            },
            DeviceScope {
                topology_digest: [8; 32],
                ..s
            },
        ] {
            let mut calls = 0;
            assert_eq!(
                prepared().execute(changed, |_| {
                    calls += 1;
                    Ok::<(), i32>(())
                }),
                Err(ReviewedError::StaleScope)
            );
            assert_eq!(calls, 0);
        }
        let mut calls = Vec::new();
        assert_eq!(
            prepared().execute(s, |stage| {
                calls.push(stage);
                Ok::<(), i32>(())
            }),
            Ok(())
        );
        assert_eq!(calls, STAGES);
    }

    #[test]
    fn reviewed_plan_uses_shared_executor_and_propagates_failure() {
        let s = scope();
        let order = STAGES.map(requirement);
        // Synthetic caller-attested Physical flag tests the policy boundary;
        // this is not actual hardware qualification.
        let (result, calls) = fixture(s, &STAGES, Qualification::Physical, &order, s, None);
        assert_eq!(result, Ok(()));
        assert_eq!(calls, STAGES);
        for i in 1..=STAGES.len() {
            let (result, calls) = fixture(s, &STAGES, Qualification::Physical, &order, s, Some(i));
            assert_eq!(result, Err(ReviewedError::Provider(-12)));
            assert_eq!(calls, &STAGES[..i]);
        }
    }
    #[test]
    fn ga100_copy_mapping_requires_its_own_ordered_provider() {
        let s = DeviceScope {
            chip: BootId::decode(0, 0x17000000),
            ..scope()
        };
        let mut stages = Vec::new();
        StartupPlan::for_existing_boot(s.chip, false)
            .execute(|stage| {
                stages.push(stage);
                Ok::<(), i32>(())
            })
            .unwrap();
        assert_eq!(
            &stages[7..],
            &[Stage::CopyPceLce, Stage::CopyClassDatabase, Stage::Events]
        );
        let order = stages.iter().copied().map(requirement).collect::<Vec<_>>();
        assert_ne!(order[7], order[8]);
        let (result, calls) = fixture(s, &stages, Qualification::Physical, &order, s, None);
        assert_eq!(result, Ok(()));
        assert_eq!(calls, stages);
        let (result, calls) = fixture(s, &stages, Qualification::Physical, &order, s, Some(8));
        assert_eq!(result, Err(ReviewedError::Provider(-12)));
        assert_eq!(calls, &stages[..8]);
        stages.remove(7);
        let order = stages.iter().copied().map(requirement).collect::<Vec<_>>();
        let (result, calls) = fixture(s, &stages, Qualification::Physical, &order, s, None);
        assert_eq!(result, Err(ReviewedError::InvalidStartup));
        assert!(calls.is_empty());

        // Rebind the entire sequence with generic class DB memory and no Copy 1.
        stages[0] = Stage::Memory {
            v3: false,
            copy: CopySetup::ClassDatabase,
        };
        let order = stages.iter().copied().map(requirement).collect::<Vec<_>>();
        let (result, calls) = fixture(s, &stages, Qualification::Physical, &order, s, None);
        assert_eq!(result, Err(ReviewedError::InvalidStartup));
        assert!(calls.is_empty());
    }

    #[test]
    fn ga100_copy_mapping_rejects_non_ga100_scope_before_dispatch() {
        let ga100 = BootId::decode(0, 0x17000000);
        let mut stages = Vec::new();
        StartupPlan::for_existing_boot(ga100, false)
            .execute(|stage| {
                stages.push(stage);
                Ok::<(), i32>(())
            })
            .unwrap();
        let order = stages.iter().copied().map(requirement).collect::<Vec<_>>();
        // Exact matching scope, providers and physical qualification are
        // insufficient to authorize an architecture-specific provider.
        for boot42 in [0x17200000, 0x16600000, 0x19200000, 0x1b200000, 0x3f100000] {
            let s = DeviceScope {
                chip: BootId::decode(0, boot42),
                ..scope()
            };
            let (result, calls) = fixture(s, &stages, Qualification::Physical, &order, s, None);
            assert_eq!(result, Err(ReviewedError::InvalidStartup), "{boot42:#x}");
            assert!(calls.is_empty());
        }
    }

    #[test]
    fn legacy_copy_policy_requires_no_copy_stage() {
        let s = scope();
        let mut stages = STAGES.to_vec();
        stages[0] = Stage::Memory {
            v3: false,
            copy: CopySetup::Legacy,
        };
        let order = stages.iter().copied().map(requirement).collect::<Vec<_>>();
        let (result, calls) = fixture(s, &stages, Qualification::Physical, &order, s, None);
        assert_eq!(result, Err(ReviewedError::InvalidStartup));
        assert!(calls.is_empty());
        stages.remove(7);
        let order = stages.iter().copied().map(requirement).collect::<Vec<_>>();
        let (result, calls) = fixture(s, &stages, Qualification::Physical, &order, s, None);
        assert_eq!(result, Ok(()));
        assert_eq!(calls, stages);
    }

    #[test]
    fn exact_identity_and_version_are_required_before_dispatch() {
        let s = scope();
        let mut order = STAGES.map(requirement);
        let other_firmware = DeviceScope {
            firmware: Firmware::Verified {
                image_digest: [5; 32],
                abi_digest: [2; 32],
            },
            ..s
        };
        let no_firmware = DeviceScope {
            firmware: Firmware::VerifiedNoFirmware,
            ..s
        };
        let other_board = DeviceScope {
            board_limits_digest: [6; 32],
            ..s
        };
        for actual in [other_firmware, no_firmware, other_board] {
            let (result, calls) =
                fixture(s, &STAGES, Qualification::Physical, &order, actual, None);
            assert!(result.is_err());
            assert!(calls.is_empty());
        }
        order[0].version.minor = 1;
        let (result, calls) = fixture(s, &STAGES, Qualification::Physical, &order, s, None);
        assert!(result.is_err());
        assert!(calls.is_empty());
    }

    #[test]
    fn incomplete_offline_foreign_and_wrong_order_never_invoke_provider() {
        let s = scope();
        let order = STAGES.map(requirement);
        let stale = DeviceScope {
            generation: NonZeroU64::new(2).unwrap(),
            ..s
        };
        let missing = DeviceScope {
            topology_digest: [0; 32],
            ..s
        };
        for (actual, q) in [
            (s, Qualification::Offline),
            (stale, Qualification::Physical),
            (missing, Qualification::Physical),
        ] {
            let (result, calls) = fixture(s, &STAGES, q, &order, actual, None);
            assert!(result.is_err());
            assert!(calls.is_empty());
        }
        let mut wrong = STAGES;
        wrong.swap(3, 4);
        let (result, calls) = fixture(
            s,
            &wrong,
            Qualification::Physical,
            &wrong.map(requirement),
            s,
            None,
        );
        assert_eq!(result, Err(ReviewedError::InvalidStartup));
        assert!(calls.is_empty());
        let short = &STAGES[..8];
        let (result, calls) = fixture(s, short, Qualification::Physical, &order[..8], s, None);
        assert_eq!(result, Err(ReviewedError::InvalidStartup));
        assert!(calls.is_empty());
    }
}
