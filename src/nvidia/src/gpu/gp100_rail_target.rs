//! Pure validation of a requested Tesla P100 rail target and P0 clock point.
//!
//! Combines the VFE rail-limit evaluator in `gp100_vfe` with the parsed
//! `VoltageTables` devices and rails, the [`Rails`] grid check of
//! `gp100_operating_point` and the split-rail policy delta. It reads no
//! register, sends no PMU message and chooses no voltage: it validates a
//! caller's requested GPC2CLK and LOGIC/SRAM rail voltages at a live
//! temperature and fuse inputs, and refuses anything the card's own tables do
//! not establish.
//!
//! Refused rather than guessed:
//! - Temperature outside 1..=125 C, or a PRI-fault `0x20460` sensor word.
//! - Any VFE rail limit or policy delta equation that fails to evaluate
//!   (`MissingFuse`, `QuadraticFxp`, `Overflow`, `Range`, ...), or a required
//!   equation that the voltage tables do not name.
//! - A rail voltage outside its `VoltageDevice` minimum or maximum, above the
//!   caller's [`Rails`] limit, or one the regulator cannot make exactly.
//! - A rail voltage below its VFE Vmin or above its reliability or over-voltage
//!   limit.
//! - A slave-minus-master (SRAM-minus-LOGIC) delta outside the policy's
//!   evaluated minimum and maximum.
//!
//! There are no architecture or per-card voltage caps here: the limits come
//! from the card's own VBIOS devices and VFE equations. Only the 1..=125 C
//! temperature window comes from the thermal sensor contract.
//!
//! [I] Each rail's target voltage is the `VAR_VOLTAGE` input for that rail's
//! limit equations; the master (LOGIC) target voltage is the input for the
//! policy delta equations. The recorded P100 limits do not depend on voltage,
//! and the delta maximum is the fused product at the master target.
//!
//! [`FusePolicy::Defaults`] is an explicit choice: only select it after the
//! VFE defaults have been validated against the recorded stock #41 answers.
//! [`FusePolicy::Raw`] supplies per-variable raw words and refuses any reached
//! fuse variable left `None`.

use super::{
    bar0_poll::is_pri_fault_word,
    gp100_clock_plan::ClockPlan,
    gp100_operating_point::{Error as PointError, Point, Rails, RAILS},
    gp100_perf_tables::{Vfe, MAX_VARIABLES},
    gp100_vfe::{rail_limits, FuseInput, Inputs, Limits, RailLimits, Refusal as VfeRefusal},
    gp100_voltage::{VoltageTables, DOMAIN_LOGIC, DOMAIN_SRAM},
    thermal_power::{die_temperature_celsius, DieSensor},
};

pub const MIN_TEMP_C: i32 = 1;
pub const MAX_TEMP_C: i32 = 125;

const RAIL_DOMAINS: [u8; RAILS] = [DOMAIN_LOGIC, DOMAIN_SRAM];

/// The VFE rail limits that a target voltage is checked against.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Limit {
    Reliability,
    AlternateReliability,
    OverVoltage,
    Boot,
    Vmin,
    Margin,
}

/// The policy delta equations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Delta {
    Min,
    Max,
}

/// Why a requested target was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// Temperature outside 1..=125 C or a PRI-fault sensor word.
    Temperature,
    /// A VFE limit or delta equation failed to evaluate.
    Vfe(VfeRefusal),
    /// The clock plan gave a zero clock.
    Clock,
    /// The voltage tables have no device for this rail.
    MissingDevice(u8),
    /// The requested voltage is outside the device's minimum and maximum.
    OutsideDevice { rail: u8, uv: u32 },
    /// The requested voltage is above the device maximum or the caller's [`Rails`] limit.
    AboveRailsLimit { rail: u8, uv: u32, limit_uv: u32 },
    /// The requested voltage is not one the regulator can make exactly.
    NotOnGrid { rail: u8, uv: u32 },
    /// A required rail VFE limit equation is absent (`0xff`).
    MissingLimit { rail: u8, limit: Limit },
    /// A required policy delta equation is absent (`0xff`).
    MissingDelta(Delta),
    /// The requested voltage is below the rail's VFE Vmin.
    BelowVmin { rail: u8, uv: u32, vmin_uv: i64 },
    /// The requested voltage is above a rail's VFE limit.
    AboveLimit {
        rail: u8,
        uv: u32,
        limit: Limit,
        limit_uv: i64,
    },
    /// The slave-minus-master delta is below the policy minimum.
    DeltaBelow { delta_uv: i64, min_uv: i64 },
    /// The slave-minus-master delta is above the policy maximum.
    DeltaAbove { delta_uv: i64, max_uv: i64 },
}

/// A whole-degree temperature in 1..=125 C.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Temperature(i32);

impl Temperature {
    pub fn from_celsius(temp_c: i32) -> Result<Self, Refusal> {
        if (MIN_TEMP_C..=MAX_TEMP_C).contains(&temp_c) {
            Ok(Self(temp_c))
        } else {
            Err(Refusal::Temperature)
        }
    }

    /// Decode the GP100 `0x20460` die sensor word (`DieSensor::Indexed`).
    /// PRI-fault words, invalid sensor words and readings outside 1..=125 C are refused.
    pub fn from_sensor_word(raw: u32) -> Result<Self, Refusal> {
        if is_pri_fault_word(raw) {
            return Err(Refusal::Temperature);
        }
        let temp_c = die_temperature_celsius(Some(DieSensor::Indexed), |_| raw)
            .ok_or(Refusal::Temperature)?;
        Self::from_celsius(temp_c)
    }

    pub const fn celsius(self) -> i32 {
        self.0
    }
}

/// Where the values of `VAR_SENSED_FUSE` variables come from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FusePolicy {
    /// Use the default raw word stored in each VFE variable record. Only select this after
    /// validating the defaults against the recorded stock answers.
    Defaults,
    /// Raw fuse words indexed by VFE variable index; a reached variable with `None` is refused
    /// as `MissingFuse`.
    Raw([Option<u32>; MAX_VARIABLES]),
}

/// A requested P0 clock point and split-rail voltages.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Target {
    /// Requested GPC2CLK in kHz; the plan gives the other three clocks.
    pub gpc2_khz: u32,
    /// Requested LOGIC and SRAM rail voltages in microvolts, in [`RAILS`] order.
    pub rails_uv: [u32; RAILS],
}

/// A target that passed every check against the card's tables.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Validated {
    point: Point,
    limits: Limits,
}

impl Validated {
    pub fn point(&self) -> &Point {
        &self.point
    }

    pub fn limits(&self) -> &Limits {
        &self.limits
    }
}

/// Validate `target` at `temperature` with `fuses` against `voltage`, `vfe`, `rails` and `plan`.
pub fn validate(
    plan: &ClockPlan,
    vfe: &Vfe<'_>,
    voltage: &VoltageTables,
    rails: &Rails,
    temperature: Temperature,
    fuses: FusePolicy,
    target: Target,
) -> Result<Validated, Refusal> {
    let clocks_khz = plan.point_khz(target.gpc2_khz);
    if clocks_khz.contains(&0) {
        return Err(Refusal::Clock);
    }

    for (rail, domain) in RAIL_DOMAINS.into_iter().enumerate() {
        let device = voltage
            .device_for_domain(domain)
            .ok_or(Refusal::MissingDevice(rail as u8))?;
        let uv = target.rails_uv[rail];
        if uv < device.min_uv || uv > device.max_uv {
            return Err(Refusal::OutsideDevice {
                rail: rail as u8,
                uv,
            });
        }
        let limit_uv = rails
            .limit_uv(rail)
            .ok_or(Refusal::MissingDevice(rail as u8))?;
        if uv > limit_uv {
            return Err(Refusal::AboveRailsLimit {
                rail: rail as u8,
                uv,
                limit_uv,
            });
        }
    }

    let point = match Point::new(plan, target.gpc2_khz, rails, target.rails_uv) {
        Ok(point) => point,
        Err(PointError::Voltage(rail)) => {
            return Err(Refusal::NotOnGrid {
                rail,
                uv: target.rails_uv[usize::from(rail)],
            })
        }
        Err(_) => {
            return Err(Refusal::NotOnGrid {
                rail: 0,
                uv: target.rails_uv[0],
            })
        }
    };

    let mut inputs = Inputs::new(temperature.celsius(), target.rails_uv[0]);
    match fuses {
        FusePolicy::Defaults => inputs = inputs.with_vbios_defaults(vfe),
        FusePolicy::Raw(words) => {
            for (index, slot) in inputs.fuses.iter_mut().enumerate() {
                *slot = words[index].map(FuseInput::Raw);
            }
        }
    }
    let logic = rail_limits(vfe, voltage, &inputs);
    let mut sram_inputs = inputs;
    sram_inputs.volt_uv = target.rails_uv[1];
    let sram = rail_limits(vfe, voltage, &sram_inputs);
    let limits = Limits {
        rails: [logic.rails[0], sram.rails[1]],
        delta_min_uv: logic.delta_min_uv,
        delta_max_uv: logic.delta_max_uv,
    };

    for (rail, uv) in target.rails_uv.iter().enumerate() {
        check_limits(rail as u8, *uv, &limits.rails[rail])?;
    }

    let delta_uv = i64::from(target.rails_uv[1]) - i64::from(target.rails_uv[0]);
    let delta_min_uv = required_delta(Delta::Min, limits.delta_min_uv)?;
    let delta_max_uv = required_delta(Delta::Max, limits.delta_max_uv)?;
    if delta_uv < delta_min_uv {
        return Err(Refusal::DeltaBelow {
            delta_uv,
            min_uv: delta_min_uv,
        });
    }
    if delta_uv > delta_max_uv {
        return Err(Refusal::DeltaAbove {
            delta_uv,
            max_uv: delta_max_uv,
        });
    }

    Ok(Validated { point, limits })
}

fn required_limit(
    rail: u8,
    limit: Limit,
    value: Option<Result<i64, VfeRefusal>>,
) -> Result<i64, Refusal> {
    match value {
        None => Err(Refusal::MissingLimit { rail, limit }),
        Some(Err(error)) => Err(Refusal::Vfe(error)),
        Some(Ok(uv)) => Ok(uv),
    }
}

fn required_delta(delta: Delta, value: Option<Result<i64, VfeRefusal>>) -> Result<i64, Refusal> {
    match value {
        None => Err(Refusal::MissingDelta(delta)),
        Some(Err(error)) => Err(Refusal::Vfe(error)),
        Some(Ok(uv)) => Ok(uv),
    }
}

fn check_limits(rail: u8, uv: u32, limits: &RailLimits) -> Result<(), Refusal> {
    if let Some(Err(error)) = limits.alternate_reliability_uv {
        return Err(Refusal::Vfe(error));
    }
    if let Some(Err(error)) = limits.margin_uv {
        return Err(Refusal::Vfe(error));
    }
    let reliability_uv = required_limit(rail, Limit::Reliability, limits.reliability_uv)?;
    let over_voltage_uv = required_limit(rail, Limit::OverVoltage, limits.over_voltage_uv)?;
    let _boot_uv = required_limit(rail, Limit::Boot, limits.boot_uv)?;
    let vmin_uv = required_limit(rail, Limit::Vmin, limits.vmin_uv)?;
    let target = i64::from(uv);
    if target < vmin_uv {
        return Err(Refusal::BelowVmin { rail, uv, vmin_uv });
    }
    if target > reliability_uv {
        return Err(Refusal::AboveLimit {
            rail,
            uv,
            limit: Limit::Reliability,
            limit_uv: reliability_uv,
        });
    }
    if target > over_voltage_uv {
        return Err(Refusal::AboveLimit {
            rail,
            uv,
            limit: Limit::OverVoltage,
            limit_uv: over_voltage_uv,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::super::gp100_clock_plan::tests::p100_plan;
    use super::super::gp100_vbios_tables::fixture::{Image, PERF};
    use super::super::gp100_vfe::tests::{equation_at, fixture_image, with_tables};
    use super::*;
    use std::vec::Vec;

    const LOW_UV: [u32; RAILS] = [675_000, 681_250];
    const HIGH_UV: [u32; RAILS] = [800_000, 806_250];

    fn temp(temp_c: i32) -> Temperature {
        Temperature::from_celsius(temp_c).unwrap()
    }

    fn target(gpc2_khz: u32, rails_uv: [u32; RAILS]) -> Target {
        Target { gpc2_khz, rails_uv }
    }

    fn rails(voltage: &VoltageTables, highest_uv: u32) -> Rails {
        Rails::new(voltage, [highest_uv; RAILS]).unwrap()
    }

    fn perf_pointer(image: &Image, pointer: usize) -> usize {
        let at = PERF + pointer;
        u32::from_le_bytes(image.rom[at..at + 4].try_into().unwrap()) as usize
    }

    fn rail_record(image: &mut Image, rail: usize) -> usize {
        perf_pointer(image, 0x68) + 5 + rail * 11
    }

    fn policy_record(image: &mut Image) -> usize {
        perf_pointer(image, 0x70) + 5
    }

    /// A `0x20460` TSENSE word for a whole degree, with bits 30:29 nonzero.
    fn sensor_word(temp_c: u32) -> u32 {
        0x2000_0000 | ((temp_c * 32) << 3)
    }

    fn check(
        vfe: &Vfe<'_>,
        voltage: &VoltageTables,
        rails: &Rails,
        temp_c: i32,
        fuses: FusePolicy,
        rails_uv: [u32; RAILS],
    ) -> Result<(), Refusal> {
        validate(
            &p100_plan(),
            vfe,
            voltage,
            rails,
            temp(temp_c),
            fuses,
            target(810_000, rails_uv),
        )
        .map(|_| ())
    }

    #[test]
    fn gp100_rail_target_accepts_known_p100_limits() {
        let image = fixture_image();
        with_tables(&image, |vfe, voltage| {
            let rails = rails(voltage, u32::MAX);
            let validated = validate(
                &p100_plan(),
                vfe,
                voltage,
                &rails,
                temp(25),
                FusePolicy::Defaults,
                target(810_000, HIGH_UV),
            )
            .unwrap();
            assert_eq!(
                validated.point().clocks_khz(),
                [810_000, 1_544_000, 1_544_000, 1_670_000]
            );
            assert_eq!(validated.point().rails_uv(), HIGH_UV);
            let limits = validated.limits();
            for rail in &limits.rails {
                assert_eq!(rail.reliability_uv, Some(Ok(1_068_750)));
                assert_eq!(rail.alternate_reliability_uv, None);
                assert_eq!(rail.over_voltage_uv, Some(Ok(1_125_000)));
                assert_eq!(rail.vmin_uv, Some(Ok(487_500)));
                assert_eq!(rail.margin_uv, None);
            }
            assert_eq!(limits.delta_min_uv, Some(Ok(0)));
            assert_eq!(limits.delta_max_uv, Some(Ok(181_250)));

            // P0 nominal and maximum clock points validate too.
            for gpc2_khz in [0, 1_037_000, u32::MAX] {
                let validated = validate(
                    &p100_plan(),
                    vfe,
                    voltage,
                    &rails,
                    temp(25),
                    FusePolicy::Defaults,
                    target(gpc2_khz, LOW_UV),
                )
                .unwrap();
                assert_eq!(
                    validated.point().clocks_khz(),
                    p100_plan().point_khz(gpc2_khz)
                );
            }
        });
    }

    #[test]
    fn gp100_rail_target_has_no_architecture_voltage_caps() {
        let image = fixture_image();
        with_tables(&image, |vfe, voltage| {
            let rails = rails(voltage, u32::MAX);
            let check = |temp_c, uv| check(vfe, voltage, &rails, temp_c, FusePolicy::Defaults, uv);
            // Above the GV100-style 1.05 V board cap but below the P100 reliability limit.
            assert_eq!(check(25, [1_056_250, 1_062_500]), Ok(()));
            // Below the GV100-style 650 mV floor but above the P100 Vmin and device minimum.
            assert_eq!(check(25, [500_000, 500_000]), Ok(()));
            // The reliability limit, not a fabricated cap, refuses these.
            assert_eq!(
                check(25, [1_075_000, 1_075_000]),
                Err(Refusal::AboveLimit {
                    rail: 0,
                    uv: 1_075_000,
                    limit: Limit::Reliability,
                    limit_uv: 1_068_750,
                })
            );
            assert_eq!(check(85, [1_000_000, 1_000_000]), Ok(()));
            assert_eq!(
                check(85, [1_006_250, 1_006_250]),
                Err(Refusal::AboveLimit {
                    rail: 0,
                    uv: 1_006_250,
                    limit: Limit::Reliability,
                    limit_uv: 1_000_000,
                })
            );
        });
    }

    #[test]
    fn gp100_rail_target_temperature_sweep_and_refusals() {
        for temp_c in [0, 126, -1, i32::MIN, i32::MAX] {
            assert_eq!(
                Temperature::from_celsius(temp_c),
                Err(Refusal::Temperature),
                "{temp_c}"
            );
        }
        assert_eq!(Temperature::from_celsius(MIN_TEMP_C).unwrap().celsius(), 1);
        assert_eq!(
            Temperature::from_celsius(MAX_TEMP_C).unwrap().celsius(),
            125
        );
        for raw in [
            0,
            u32::MAX,
            0xbad0_0000,
            0xbadf_1234,
            sensor_word(0),
            sensor_word(126),
        ] {
            assert_eq!(
                Temperature::from_sensor_word(raw),
                Err(Refusal::Temperature),
                "{raw:#x}"
            );
        }
        assert_eq!(
            Temperature::from_sensor_word(sensor_word(25))
                .unwrap()
                .celsius(),
            25
        );
        assert_eq!(
            Temperature::from_sensor_word(sensor_word(125))
                .unwrap()
                .celsius(),
            125
        );

        let image = fixture_image();
        with_tables(&image, |vfe, voltage| {
            let rails = rails(voltage, u32::MAX);
            let mut last = i64::MAX;
            for temp_c in MIN_TEMP_C..=MAX_TEMP_C {
                let validated = validate(
                    &p100_plan(),
                    vfe,
                    voltage,
                    &rails,
                    Temperature::from_celsius(temp_c).unwrap(),
                    FusePolicy::Defaults,
                    target(810_000, [900_000, 900_000]),
                )
                .unwrap();
                let reliability = validated.limits().rails[0].reliability_uv.unwrap().unwrap();
                assert!(reliability <= last, "{temp_c}");
                last = reliability;
                if temp_c == 25 {
                    assert_eq!(reliability, 1_068_750);
                }
                if temp_c == 85 {
                    assert_eq!(reliability, 1_000_000);
                }
            }
            assert_eq!(last, 931_250);
        });
    }

    #[test]
    fn gp100_rail_target_enforces_policy_delta() {
        let image = fixture_image();
        with_tables(&image, |vfe, voltage| {
            let rails = rails(voltage, u32::MAX);
            let check = |fuses, uv| check(vfe, voltage, &rails, 25, fuses, uv);
            // At 800 mV LOGIC the delta maximum is 181_250 uV.
            assert_eq!(check(FusePolicy::Defaults, [800_000, 800_000]), Ok(()));
            assert_eq!(check(FusePolicy::Defaults, [800_000, 981_250]), Ok(()));
            assert_eq!(
                check(FusePolicy::Defaults, [800_000, 987_500]),
                Err(Refusal::DeltaAbove {
                    delta_uv: 187_500,
                    max_uv: 181_250,
                })
            );
            assert_eq!(
                check(FusePolicy::Defaults, [800_000, 793_750]),
                Err(Refusal::DeltaBelow {
                    delta_uv: -6_250,
                    min_uv: 0,
                })
            );

            // A fuse is a whole number: raw 1 with the 0.5 scale is 0, so at
            // 800 mV the delta maximum is 0 uV.
            let mut half = [None; MAX_VARIABLES];
            half[1] = Some(1);
            assert_eq!(check(FusePolicy::Raw(half), [800_000, 800_000]), Ok(()));
            assert_eq!(
                check(FusePolicy::Raw(half), [800_000, 900_000]),
                Err(Refusal::DeltaAbove {
                    delta_uv: 100_000,
                    max_uv: 0,
                })
            );

            // Raw fuse 4 gives value 2: at 700 mV the delta maximum is 317_187 uV,
            // while the defaults (raw 2, value 1) give 158_593 uV and refuse the
            // same 200_000 uV delta.
            let mut two = [None; MAX_VARIABLES];
            two[1] = Some(4);
            assert_eq!(
                check(FusePolicy::Defaults, [700_000, 900_000]),
                Err(Refusal::DeltaAbove {
                    delta_uv: 200_000,
                    max_uv: 158_593,
                })
            );
            assert_eq!(check(FusePolicy::Raw(two), [700_000, 900_000]), Ok(()));
        });
    }

    #[test]
    fn gp100_rail_target_fuse_policy_refuses_missing_inputs() {
        let image = fixture_image();
        with_tables(&image, |vfe, voltage| {
            let rails = rails(voltage, u32::MAX);
            assert_eq!(
                check(
                    vfe,
                    voltage,
                    &rails,
                    25,
                    FusePolicy::Raw([None; MAX_VARIABLES]),
                    HIGH_UV,
                ),
                Err(Refusal::Vfe(VfeRefusal::MissingFuse(1)))
            );
            let mut words = [None; MAX_VARIABLES];
            words[4] = Some(0xffff_ffff);
            assert_eq!(
                check(vfe, voltage, &rails, 25, FusePolicy::Raw(words), HIGH_UV),
                Err(Refusal::Vfe(VfeRefusal::MissingFuse(1)))
            );
            // Explicit raw word equal to the recorded default behaves like Defaults.
            let mut same_as_default = [None; MAX_VARIABLES];
            same_as_default[1] = Some(2);
            assert_eq!(
                check(
                    vfe,
                    voltage,
                    &rails,
                    25,
                    FusePolicy::Raw(same_as_default),
                    HIGH_UV,
                ),
                Ok(())
            );
        });
    }

    #[test]
    fn gp100_rail_target_refuses_non_grid_and_outside_device() {
        let image = fixture_image();
        with_tables(&image, |vfe, voltage| {
            let rails = rails(voltage, u32::MAX);
            let check = |uv| {
                validate(
                    &p100_plan(),
                    vfe,
                    voltage,
                    &rails,
                    temp(25),
                    FusePolicy::Defaults,
                    target(810_000, uv),
                )
            };
            assert_eq!(
                check([800_001, 800_000]),
                Err(Refusal::NotOnGrid {
                    rail: 0,
                    uv: 800_001,
                })
            );
            assert_eq!(
                check([800_000, 800_001]),
                Err(Refusal::NotOnGrid {
                    rail: 1,
                    uv: 800_001,
                })
            );
            assert_eq!(
                check([481_250, 800_000]),
                Err(Refusal::OutsideDevice {
                    rail: 0,
                    uv: 481_250,
                })
            );
            assert_eq!(
                check([800_000, 293_750]),
                Err(Refusal::OutsideDevice {
                    rail: 1,
                    uv: 293_750,
                })
            );
            assert_eq!(
                check([1_206_250, 800_000]),
                Err(Refusal::OutsideDevice {
                    rail: 0,
                    uv: 1_206_250,
                })
            );
            assert_eq!(
                check([800_000, 1_306_250]),
                Err(Refusal::OutsideDevice {
                    rail: 1,
                    uv: 1_306_250,
                })
            );
            // A caller's Rails cap is separate from the device maximum.
            let limited = Rails::new(voltage, [900_000; RAILS]).unwrap();
            assert_eq!(
                validate(
                    &p100_plan(),
                    vfe,
                    voltage,
                    &limited,
                    temp(25),
                    FusePolicy::Defaults,
                    target(810_000, [906_250, 906_250]),
                )
                .err(),
                Some(Refusal::AboveRailsLimit {
                    rail: 0,
                    uv: 906_250,
                    limit_uv: 900_000,
                })
            );
        });
    }

    #[test]
    fn gp100_rail_target_refuses_vfe_errors_and_missing_equations() {
        let image = fixture_image();
        with_tables(&image, |vfe, voltage| {
            let rails = rails(voltage, u32::MAX);
            assert_eq!(
                validate(
                    &p100_plan(),
                    vfe,
                    voltage,
                    &rails,
                    temp(25),
                    FusePolicy::Raw([None; MAX_VARIABLES]),
                    target(810_000, HIGH_UV),
                )
                .err(),
                Some(Refusal::Vfe(VfeRefusal::MissingFuse(1)))
            );
        });

        // Type-4 EQU_QUADRATIC_FXP reached by a rail's over-voltage equation.
        let mut fxp = fixture_image();
        let at = rail_record(&mut fxp, 0);
        fxp.rom[at + 6] = 9;
        with_tables(&fxp, |vfe, voltage| {
            let rails = rails(voltage, u32::MAX);
            assert_eq!(
                check(vfe, voltage, &rails, 25, FusePolicy::Defaults, HIGH_UV),
                Err(Refusal::Vfe(VfeRefusal::QuadraticFxp(9)))
            );
        });

        // An over-voltage answer of 2^31 or more overflows the answer range.
        let mut overflow = fixture_image();
        let at = equation_at(&overflow, 1);
        overflow.rom[at + 7..at + 11].copy_from_slice(&f32::MAX.to_le_bytes());
        overflow.rom[at + 11..at + 15].copy_from_slice(&f32::MAX.to_le_bytes());
        with_tables(&overflow, |vfe, voltage| {
            let rails = rails(voltage, u32::MAX);
            assert_eq!(
                check(vfe, voltage, &rails, 25, FusePolicy::Defaults, HIGH_UV),
                Err(Refusal::Vfe(VfeRefusal::Overflow))
            );
        });

        // An upside-down equation range.
        let mut range = fixture_image();
        let at = equation_at(&range, 1) + 7;
        range.rom[at..at + 4].copy_from_slice(&(-1.0f32).to_le_bytes());
        with_tables(&range, |vfe, voltage| {
            let rails = rails(voltage, u32::MAX);
            assert_eq!(
                check(vfe, voltage, &rails, 25, FusePolicy::Defaults, HIGH_UV),
                Err(Refusal::Vfe(VfeRefusal::Range(1)))
            );
        });

        // A policy delta equation absent (0xff).
        let mut missing = fixture_image();
        let at = policy_record(&mut missing);
        missing.rom[at + 3] = 0xff;
        with_tables(&missing, |vfe, voltage| {
            let rails = rails(voltage, u32::MAX);
            assert_eq!(
                check(vfe, voltage, &rails, 25, FusePolicy::Defaults, HIGH_UV),
                Err(Refusal::MissingDelta(Delta::Min))
            );
        });

        // Raise the reliability limit above the over-voltage limit so the latter binds.
        let mut over_voltage = fixture_image();
        let at = equation_at(&over_voltage, 0);
        over_voltage.rom[at + 7..at + 11].copy_from_slice(&2_000_000.0f32.to_le_bytes());
        over_voltage.rom[at + 11..at + 15].copy_from_slice(&2_000_000.0f32.to_le_bytes());
        with_tables(&over_voltage, |vfe, voltage| {
            let rails = rails(voltage, u32::MAX);
            assert_eq!(
                check(
                    vfe,
                    voltage,
                    &rails,
                    25,
                    FusePolicy::Defaults,
                    [1_131_250, 1_137_500],
                ),
                Err(Refusal::AboveLimit {
                    rail: 0,
                    uv: 1_131_250,
                    limit: Limit::OverVoltage,
                    limit_uv: 1_125_000,
                })
            );
        });
    }

    #[test]
    fn gp100_rail_target_covers_all_p100_clock_points() {
        let image = fixture_image();
        with_tables(&image, |vfe, voltage| {
            let rails = rails(voltage, u32::MAX);
            let plan = p100_plan();
            let mut requested: Vec<u32> = (0..=2_700_000).step_by(1_000).collect();
            requested.push(u32::MAX);
            for gpc2_khz in requested {
                let validated = validate(
                    &plan,
                    vfe,
                    voltage,
                    &rails,
                    temp(25),
                    FusePolicy::Defaults,
                    target(gpc2_khz, LOW_UV),
                )
                .unwrap();
                assert_eq!(validated.point().clocks_khz(), plan.point_khz(gpc2_khz));
            }
        });
    }
}
