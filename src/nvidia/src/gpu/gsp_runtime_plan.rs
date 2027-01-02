//! Component selection and ordered split-RM initialization after successful GSP boot.
//! The caller retains the adapter lease, hardware admission, and all rollback
//! obligations. This plan never admits a new chip or certifies physical evidence.
use super::chip_arch::{ArchFamily, BootId, MmuFormat};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CopySetup {
    Legacy,
    ClassDatabase,
    Ga100ClassDatabase,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Bar1Setup {
    Turing,
    Standard,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TelemetrySetup {
    LegacyControls,
    SuppressedForGmc,
}

/// Provider invocation order of the existing kernel split-RM owner. The
/// display and events providers retain their best-effort/ownership policy.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Stage {
    Memory { v3: bool, copy: CopySetup },
    Bar1(Bar1Setup),
    SystemMemory,
    Graphics,
    DeviceInfo,
    Display,
    Telemetry(TelemetrySetup),
    CopyPceLce,
    CopyClassDatabase,
    Events,
}

/// Short-lived selection for an already booted device. It is not a cached
/// DeviceScope or a substitute for firmware/topology/board evidence in Manifest.
#[derive(Debug, Eq, PartialEq)]
pub struct StartupPlan {
    v3: bool,
    copy: CopySetup,
    bar1: Bar1Setup,
    telemetry: TelemetrySetup,
}

impl StartupPlan {
    /// Internal construction from preflight-validated provider choices.
    pub(super) const fn from_reviewed_choices(
        v3: bool,
        copy: CopySetup,
        bar1: Bar1Setup,
        telemetry: TelemetrySetup,
    ) -> Self {
        Self {
            v3,
            copy,
            bar1,
            telemetry,
        }
    }

    /// The existing GA100-specific copy mapping is not a portable provider.
    pub(super) fn ga100_copy_mapping_supported(boot: BootId) -> bool {
        boot.profile()
            .is_some_and(|p| p.family == ArchFamily::Ampere && p.boot42_impl == 0)
    }

    /// Preserve the existing family selectors exactly, including the old
    /// default for an unrecognized family. Actual admission is upstream.
    pub fn for_existing_boot(boot: BootId, gmc: bool) -> Self {
        let arch = boot.arch_family();
        let ga100 = Self::ga100_copy_mapping_supported(boot);
        Self {
            v3: matches!(arch, Some(f) if matches!(f.mmu_format(), MmuFormat::Ver3)),
            copy: match arch {
                _ if ga100 => CopySetup::Ga100ClassDatabase,
                Some(ArchFamily::Turing | ArchFamily::Ada | ArchFamily::Blackwell2) => {
                    CopySetup::ClassDatabase
                }
                _ => CopySetup::Legacy,
            },
            bar1: match arch {
                Some(ArchFamily::Turing) => Bar1Setup::Turing,
                _ => Bar1Setup::Standard,
            },
            telemetry: if gmc {
                TelemetrySetup::SuppressedForGmc
            } else {
                TelemetrySetup::LegacyControls
            },
        }
    }

    /// Diagnostic encoding of the exact selected policy (version 2).
    /// No hardware operations: bit 0 MMU v3, bit 1 copy class DB,
    /// bit 2 Turing BAR1, bit 3 suppressed GMC telemetry,
    /// bit 4 GA100 PCE-LCE setup.
    pub const fn observation_bits(&self) -> u32 {
        self.v3 as u32
            | (((!matches!(self.copy, CopySetup::Legacy)) as u32) << 1)
            | ((matches!(self.bar1, Bar1Setup::Turing) as u32) << 2)
            | ((matches!(self.telemetry, TelemetrySetup::SuppressedForGmc) as u32) << 3)
            | ((matches!(self.copy, CopySetup::Ga100ClassDatabase) as u32) << 4)
    }

    /// Invoke real owner-supplied providers in dependency order. A required
    /// provider error stops immediately, returning the unchanged error to the
    /// existing boot owner; the owner performs cleanup/retention. Do not add
    /// rollback here, which would compete with that ownership.
    pub fn execute<E>(&self, mut provider: impl FnMut(Stage) -> Result<(), E>) -> Result<(), E> {
        provider(Stage::Memory {
            v3: self.v3,
            copy: self.copy,
        })?;
        provider(Stage::Bar1(self.bar1))?;
        provider(Stage::SystemMemory)?;
        provider(Stage::Graphics)?;
        provider(Stage::DeviceInfo)?;
        provider(Stage::Display)?;
        provider(Stage::Telemetry(self.telemetry))?;
        if self.copy == CopySetup::Ga100ClassDatabase {
            provider(Stage::CopyPceLce)?;
        }
        if self.copy != CopySetup::Legacy {
            provider(Stage::CopyClassDatabase)?;
        }
        provider(Stage::Events)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    extern crate std;
    use std::vec::Vec;

    // Independent record of the previous kernel control flow, including the
    // original per-family and profile decisions. Do not change alongside a
    // new provider policy without reviewing the resulting delta.
    fn previous(boot: BootId, gmc: bool) -> Vec<Stage> {
        let arch = boot.arch_family();
        let v3 = arch.map(|f| f.mmu_format()) == Some(MmuFormat::Ver3);
        let ga100 = boot
            .profile()
            .is_some_and(|p| p.family == ArchFamily::Ampere && p.boot42_impl == 0);
        let ce = ga100
            || matches!(
                arch,
                Some(ArchFamily::Turing | ArchFamily::Ada | ArchFamily::Blackwell2)
            );
        let mut stages = std::vec![
            Stage::Memory {
                v3,
                copy: if ga100 {
                    CopySetup::Ga100ClassDatabase
                } else if ce {
                    CopySetup::ClassDatabase
                } else {
                    CopySetup::Legacy
                }
            },
            Stage::Bar1(if arch == Some(ArchFamily::Turing) {
                Bar1Setup::Turing
            } else {
                Bar1Setup::Standard
            }),
            Stage::SystemMemory,
            Stage::Graphics,
            Stage::DeviceInfo,
            Stage::Display,
            Stage::Telemetry(if gmc {
                TelemetrySetup::SuppressedForGmc
            } else {
                TelemetrySetup::LegacyControls
            }),
        ];
        if ga100 {
            stages.push(Stage::CopyPceLce);
        }
        if ce {
            stages.push(Stage::CopyClassDatabase);
        }
        stages.push(Stage::Events);
        stages
    }

    #[test]
    fn diagnostic_bits_match_executed_stage_choices() {
        for a in 0..64 {
            for i in 0..16 {
                for gmc in [false, true] {
                    let plan =
                        StartupPlan::for_existing_boot(BootId::decode(0, a << 24 | i << 20), gmc);
                    let observed = plan.observation_bits();
                    let mut bits = 0;
                    plan.execute(|stage| {
                        match stage {
                            Stage::Memory { v3, copy } => {
                                bits |= u32::from(v3) | (u32::from(copy != CopySetup::Legacy) << 1);
                            }
                            Stage::Bar1(mode) => bits |= u32::from(mode == Bar1Setup::Turing) << 2,
                            Stage::Telemetry(mode) => {
                                bits |= u32::from(mode == TelemetrySetup::SuppressedForGmc) << 3
                            }
                            Stage::CopyPceLce => bits |= 1 << 4,
                            _ => {}
                        }
                        Ok::<(), i32>(())
                    })
                    .unwrap();
                    assert_eq!(observed, bits);
                }
            }
        }
    }

    #[test]
    fn all_boot_tuples_and_abi_modes_match_previous_startup_order() {
        for a in 0..64 {
            for i in 0..16 {
                let boot = BootId::decode(0, a << 24 | i << 20);
                for gmc in [false, true] {
                    let mut actual = Vec::new();
                    StartupPlan::for_existing_boot(boot, gmc)
                        .execute(|stage| {
                            actual.push(stage);
                            Ok::<(), i32>(())
                        })
                        .unwrap();
                    assert_eq!(actual, previous(boot, gmc));
                }
            }
        }
    }

    #[test]
    fn ga100_mapping_is_before_class_database_and_not_used_by_ga102() {
        let ga100 = previous(BootId::decode(0, 0x17000000), false);
        let ga102 = previous(BootId::decode(0, 0x17200000), false);
        assert_eq!(
            ga100[0],
            Stage::Memory {
                v3: false,
                copy: CopySetup::Ga100ClassDatabase
            }
        );
        assert_eq!(
            &ga100[7..],
            &[Stage::CopyPceLce, Stage::CopyClassDatabase, Stage::Events]
        );
        assert!(!ga102.contains(&Stage::CopyPceLce));
        let mut actual = Vec::new();
        StartupPlan::for_existing_boot(BootId::decode(0, 0x17000000), false)
            .execute(|s| {
                actual.push(s);
                Ok::<(), i32>(())
            })
            .unwrap();
        assert_eq!(actual, ga100);
    }

    #[test]
    fn every_provider_failure_stops_before_dependent_stages() {
        for (arch, gmc) in [
            (0x16, false),
            (0x17, false),
            (0x19, true),
            (0x1b, false),
            (0x3f, true),
        ] {
            let boot = BootId::decode(0, arch << 24);
            let expected = previous(boot, gmc);
            for stop in 0..expected.len() {
                let mut actual = Vec::new();
                let result = StartupPlan::for_existing_boot(boot, gmc).execute(|stage| {
                    actual.push(stage);
                    if actual.len() == stop + 1 {
                        Err(-12)
                    } else {
                        Ok(())
                    }
                });
                assert_eq!(result, Err(-12));
                assert_eq!(actual, &expected[..=stop]);
            }
        }
    }

    #[test]
    fn independent_device_plans_do_not_share_policy() {
        let a = StartupPlan::for_existing_boot(BootId::decode(0, 0x16200000), false);
        let b = StartupPlan::for_existing_boot(BootId::decode(0, 0x19200000), true);
        let mut aa = Vec::new();
        let mut bb = Vec::new();
        b.execute(|s| {
            bb.push(s);
            Ok::<(), i32>(())
        })
        .unwrap();
        a.execute(|s| {
            aa.push(s);
            Ok::<(), i32>(())
        })
        .unwrap();
        assert_eq!(aa, previous(BootId::decode(0, 0x16200000), false));
        assert_eq!(bb, previous(BootId::decode(0, 0x19200000), true));
        assert_ne!(aa, bb);
    }
}
