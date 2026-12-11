//! Proposed pure software tank plant; independent of GSE controller targets.
//! Defaults are provisional training parameters, not measured hardware fits,
//! except the run tank volume (measured 15.85 L, `apogee_planner::DEFAULT_TANK_VOLUME_L`
//! from tools/flight_profile/vehicle.json) and the burn: with the pilot open the
//! liquid leaves at the hybrid motor model's flow for the tank pressure
//! (`apogee_planner::hybrid::ox_flow_at`), the same model the planner and the
//! firmware simulator fly.
//! Nothing here admits a command, acknowledges it, changes a flight state,
//! grants qualification or opens a physical transport.
#[derive(Clone, Copy, Debug)]
pub(super) struct Parameters {
    /// The N2O bottle's vapour pressure.
    pub nitrous_supply_psi: f64,
    /// The N2O bottle regulator's set pressure (station parameter
    /// `n2o_regulator_set_psi`): liquid flows in only below it and below the
    /// bottle's vapour pressure.
    pub nitrous_regulator_psi: f64,
    /// The N2 regulator's delivered pressure (station parameters
    /// `n2_regulator_set_psi`, at most `n2_bottle_psi`).
    pub nitrogen_supply_psi: f64,
    pub tank_volume_m3: f64,
    pub liquid_density_kg_m3: f64,
    pub max_liquid_kg: f64,
    pub liquid_fill_kg_s: f64,
    pub nitrogen_rise_psi_s: f64,
    pub vapor_response_psi_s: f64,
    pub dump_liquid_kg_s: f64,
    pub pilot_liquid_kg_s: f64,
    /// Pilot flow from the hybrid motor model (true) or the fixed `pilot_liquid_kg_s`
    /// (also without the model's data files, docs/motor-data.md).
    pub pilot_from_motor_model: bool,
    pub dump_pressure_psi_s: f64,
    pub vent_pressure_psi_s: f64,
    pub sealed_leak_psi_s: f64,
}
impl Default for Parameters {
    fn default() -> Self {
        Self {
            nitrous_supply_psi: 745.0,
            nitrous_regulator_psi: 750.0,
            nitrogen_supply_psi: 1000.0,
            tank_volume_m3: crate::apogee_planner::DEFAULT_TANK_VOLUME_L / 1000.0,
            liquid_density_kg_m3: 750.0,
            // 11 kg of liquid at 750 kg/m^3 is 14.7 L of the 15.85 L tank (the 95 % rule below)
            max_liquid_kg: 11.0,
            liquid_fill_kg_s: 8.0 / 18.0,
            nitrogen_rise_psi_s: 20.0,
            vapor_response_psi_s: 26.0,
            dump_liquid_kg_s: 0.55,
            pilot_liquid_kg_s: 1.0,
            pilot_from_motor_model: true,
            dump_pressure_psi_s: 80.0,
            vent_pressure_psi_s: 0.25,
            sealed_leak_psi_s: 0.0,
        }
    }
}
impl Parameters {
    pub fn validate(&self) -> bool {
        let positive = [
            self.nitrous_supply_psi,
            self.tank_volume_m3,
            self.liquid_density_kg_m3,
            self.max_liquid_kg,
            self.liquid_fill_kg_s,
            self.nitrogen_rise_psi_s,
            self.vapor_response_psi_s,
            self.dump_liquid_kg_s,
            self.pilot_liquid_kg_s,
            self.dump_pressure_psi_s,
            self.vent_pressure_psi_s,
        ];
        // A regulator may be set to zero (closed).
        let non_negative = [
            self.nitrous_regulator_psi,
            self.nitrogen_supply_psi,
            self.sealed_leak_psi_s,
        ];
        positive.iter().all(|v| v.is_finite() && *v > 0.0)
            && non_negative.iter().all(|v| v.is_finite() && *v >= 0.0)
            && self.max_liquid_kg / self.liquid_density_kg_m3 < self.tank_volume_m3 * 0.95
    }
}
#[derive(Clone, Copy, Default, Debug)]
pub(super) struct Valves {
    pub nitrogen: bool,
    pub nitrous: bool,
    pub vent: bool,
    pub dump: bool,
    pub pilot: bool,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum StepError {
    InvalidParameters,
    ClockBackwards,
    ClockGap,
}
#[derive(Clone, Debug)]
pub(super) struct Plant {
    pub liquid_kg: f64,
    pub nitrogen_partial_psi: f64,
    pub vapor_partial_psi: f64,
    last_ms: Option<u64>,
}
impl Plant {
    pub fn empty() -> Self {
        Self {
            liquid_kg: 0.0,
            nitrogen_partial_psi: 0.0,
            vapor_partial_psi: 0.0,
            last_ms: None,
        }
    }
    pub fn pressure_psi(&self) -> f64 {
        self.nitrogen_partial_psi + self.vapor_partial_psi
    }
    pub fn mass_kg(&self, p: Parameters) -> f64 {
        let headspace = (p.tank_volume_m3 - self.liquid_kg / p.liquid_density_kg_m3)
            .max(p.tank_volume_m3 * 0.05);
        // Ideal-gas N2 inventory at24C; liquid and gas are never overwritten
        // by the user's fill/nitrogen target. Geometry remains provisional.
        self.liquid_kg + self.nitrogen_partial_psi * 6894.757293 * headspace / (296.8 * 297.15)
    }
    pub fn step(&mut self, now: u64, v: Valves, p: Parameters) -> Result<(), StepError> {
        if !p.validate() {
            return Err(StepError::InvalidParameters);
        }
        let Some(before) = self.last_ms else {
            self.last_ms = Some(now);
            return Ok(());
        };
        if now < before {
            return Err(StepError::ClockBackwards);
        }
        let mut remaining = now - before;
        if remaining > 10_000 {
            // Do not invent flow during an unobserved interval. Reject this
            // observation and anchor a new integration epoch; the next normal
            // interval may resume from the last known inventory. Caller exposes
            // this discontinuity, never a fresh sample for the missing interval.
            self.last_ms = Some(now);
            return Err(StepError::ClockGap);
        }
        // Equal-clock emissions integrate ZERO time. Different sensor counts
        // or UI subscribers therefore cannot change the trajectory.
        while remaining > 0 {
            let elapsed = remaining.min(20);
            self.integrate(elapsed as f64 / 1000.0, v, p);
            remaining -= elapsed;
        }
        self.last_ms = Some(now);
        Ok(())
    }
    /// The hybrid motor's liquid flow for this plant's gauge pressures (psi); None without the model's data.
    fn motor_ox_flow(tank_psig: f64, vapour_psig: f64) -> Option<f64> {
        use crate::apogee_planner::hybrid;
        let model = hybrid::loaded().ok()?;
        let atm = hybrid::ATM;
        Some(hybrid::ox_flow_at(
            &model.flight(),
            &model.data,
            tank_psig * hybrid::PSI + atm,
            vapour_psig.max(1.0) * hybrid::PSI + atm,
            atm,
        ))
    }
    fn integrate(&mut self, dt: f64, v: Valves, p: Parameters) {
        let old_headspace = (p.tank_volume_m3 - self.liquid_kg / p.liquid_density_kg_m3)
            .max(p.tank_volume_m3 * 0.05);
        let nitrous_delivered = p.nitrous_supply_psi.min(p.nitrous_regulator_psi);
        if v.nitrous && !v.dump && self.pressure_psi() < nitrous_delivered {
            self.liquid_kg = (self.liquid_kg + p.liquid_fill_kg_s * dt).min(p.max_liquid_kg);
        }
        let pilot = if !v.pilot || self.liquid_kg <= 0.0 {
            0.0
        } else if p.pilot_from_motor_model {
            Self::motor_ox_flow(self.pressure_psi(), self.vapor_partial_psi)
                .unwrap_or(p.pilot_liquid_kg_s)
        } else {
            p.pilot_liquid_kg_s
        };
        let loss = if v.dump { p.dump_liquid_kg_s } else { 0.0 } + pilot;
        self.liquid_kg = (self.liquid_kg - loss * dt).max(0.0);
        let headspace = (p.tank_volume_m3 - self.liquid_kg / p.liquid_density_kg_m3)
            .max(p.tank_volume_m3 * 0.05);
        self.nitrogen_partial_psi *= old_headspace / headspace;
        let vapor_target = p.nitrous_supply_psi * (self.liquid_kg / 0.5).clamp(0.0, 1.0);
        self.vapor_partial_psi += (vapor_target - self.vapor_partial_psi)
            .clamp(-p.vapor_response_psi_s * dt, p.vapor_response_psi_s * dt);
        if v.nitrogen && !v.dump {
            let room = (p.nitrogen_supply_psi - self.pressure_psi()).max(0.0);
            self.nitrogen_partial_psi += (p.nitrogen_rise_psi_s * dt).min(room);
        }
        let bleed = (if v.dump {
            p.dump_pressure_psi_s
        } else if v.vent {
            p.vent_pressure_psi_s
        } else {
            p.sealed_leak_psi_s
        }) * dt;
        let pressure = self.pressure_psi();
        if pressure > 0.0 {
            let retained = (pressure - bleed).max(0.0) / pressure;
            self.nitrogen_partial_psi *= retained;
            self.vapor_partial_psi *= retained;
        }
    }
}
#[cfg(test)]
mod motor_tests {
    use super::*;

    #[test]
    fn the_tank_is_the_measured_one_and_holds_about_11_kg_of_liquid() {
        let p = Parameters::default();
        assert!((p.tank_volume_m3 * 1000.0 - 15.8537).abs() < 1e-9);
        assert!(p.validate());
        assert!(
            !Parameters {
                max_liquid_kg: 12.0,
                ..p
            }
            .validate(),
            "12 kg would overfill 15.85 L at 95 %"
        );
    }

    #[test]
    fn the_pilot_drains_at_the_motor_model_flow() {
        let p = Parameters::default();
        let mut a = Plant::empty();
        a.liquid_kg = 8.0;
        a.vapor_partial_psi = 745.0;
        let Some(_) = crate::apogee_planner::hybrid::loaded_or_skip() else {
            return;
        };
        let flow = Plant::motor_ox_flow(745.0, 745.0).unwrap();
        assert!(flow > 1.0 && flow < 5.0, "about 2 kg/s at 745 psi: {flow}");
        a.step(0, Valves::default(), p).unwrap();
        a.step(
            1000,
            Valves {
                pilot: true,
                ..Default::default()
            },
            p,
        )
        .unwrap();
        assert!(
            (8.0 - a.liquid_kg - flow).abs() < 0.3 * flow,
            "drained {} in 1 s",
            8.0 - a.liquid_kg
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn nitrogen_adds_inventory_without_erasing_existing_liquid() {
        crate::mode_suite!(Testing);
        let p = Parameters::default();
        let mut plant = Plant::empty();
        plant.liquid_kg = 8.0;
        plant.vapor_partial_psi = 745.0;
        plant.step(1000, Valves::default(), p).unwrap();
        let before = plant.mass_kg(p);
        plant
            .step(
                2000,
                Valves {
                    nitrogen: true,
                    ..Default::default()
                },
                p,
            )
            .unwrap();
        assert_eq!(plant.liquid_kg, 8.0);
        assert!(plant.mass_kg(p) > before);
        assert!(plant.pressure_psi() > 745.0);
    }
    #[test]
    fn repeated_equal_clock_is_physically_inert() {
        crate::mode_suite!(Testing);
        let p = Parameters::default();
        let mut a = Plant::empty();
        let v = Valves {
            nitrogen: true,
            nitrous: true,
            ..Default::default()
        };
        a.step(1000, v, p).unwrap();
        let before = (a.mass_kg(p), a.pressure_psi());
        for _ in 0..100 {
            a.step(1000, v, p).unwrap();
        }
        assert_eq!((a.mass_kg(p), a.pressure_psi()), before);
    }
    #[test]
    fn frozen_closed_valve_cannot_fill_and_dump_lowers_pressure() {
        crate::mode_suite!(Testing);
        let p = Parameters::default();
        let mut a = Plant::empty();
        a.step(1000, Valves::default(), p).unwrap();
        a.step(2000, Valves::default(), p).unwrap();
        assert_eq!((a.mass_kg(p), a.pressure_psi()), (0.0, 0.0));
        a.nitrogen_partial_psi = 500.0;
        let before = a.pressure_psi();
        a.step(
            3000,
            Valves {
                dump: true,
                ..Default::default()
            },
            p,
        )
        .unwrap();
        assert!(a.pressure_psi() < before);
    }
    #[test]
    fn actual_vent_only_releases_nitrogen_inventory() {
        crate::mode_suite!(Testing);
        let p = Parameters::default();
        let mut a = Plant::empty();
        a.nitrogen_partial_psi = 500.0;
        a.step(1000, Valves::default(), p).unwrap();
        let before = a.mass_kg(p);
        a.step(
            2000,
            Valves {
                vent: true,
                ..Default::default()
            },
            p,
        )
        .unwrap();
        assert!(a.pressure_psi() < 500.0);
        assert!(a.mass_kg(p) < before);
        assert_eq!(a.liquid_kg, 0.0);
    }
    #[test]
    fn above_nitrous_supply_a_stuck_open_inlet_cannot_add_liquid() {
        crate::mode_suite!(Testing);
        let p = Parameters::default();
        let mut a = Plant::empty();
        a.liquid_kg = 8.0;
        a.nitrogen_partial_psi = 900.0;
        a.step(1000, Valves::default(), p).unwrap();
        a.step(
            2000,
            Valves {
                nitrous: true,
                ..Default::default()
            },
            p,
        )
        .unwrap();
        assert_eq!(a.liquid_kg, 8.0);
        assert!(a.pressure_psi() > p.nitrous_supply_psi);
    }
    #[test]
    fn the_n2o_regulator_limits_the_nitrous_fill_below_the_vapour_pressure() {
        crate::mode_suite!(Testing);
        let p = Parameters {
            nitrous_regulator_psi: 300.0,
            ..Parameters::default()
        };
        let fill = Valves {
            nitrous: true,
            ..Default::default()
        };
        // Tank above the regulator: no liquid comes in.
        let mut a = Plant::empty();
        a.liquid_kg = 1.0;
        a.nitrogen_partial_psi = 400.0;
        a.step(1000, Valves::default(), p).unwrap();
        a.step(1100, fill, p).unwrap();
        assert_eq!(a.liquid_kg, 1.0);
        // Below it: liquid flows in.
        let mut b = Plant::empty();
        b.nitrogen_partial_psi = 100.0;
        b.step(1000, Valves::default(), p).unwrap();
        b.step(1100, fill, p).unwrap();
        assert!(b.liquid_kg > 0.0);
        // A regulator set above the bottle leaves the bottle in charge.
        let open = Parameters {
            nitrous_regulator_psi: 1500.0,
            ..Parameters::default()
        };
        assert!(open.validate());
        let mut c = Plant::empty();
        c.liquid_kg = 1.0;
        c.nitrogen_partial_psi = 760.0;
        c.step(1000, Valves::default(), open).unwrap();
        c.step(1100, fill, open).unwrap();
        assert_eq!(c.liquid_kg, 1.0, "745 psi bottle, 760 psi tank");
        // A closed regulator (0 psi) is a valid setting.
        assert!(
            Parameters {
                nitrous_regulator_psi: 0.0,
                nitrogen_supply_psi: 0.0,
                ..Parameters::default()
            }
            .validate()
        );
    }
    #[test]
    fn the_plant_takes_the_regulators_from_the_station_parameters() {
        use crate::station_parameters as sp;
        let defaults = super::super::physics::plant_parameters(&sp::Values::default());
        assert_eq!(
            defaults.nitrogen_supply_psi,
            Parameters::default().nitrogen_supply_psi
        );
        assert_eq!(
            defaults.nitrous_regulator_psi,
            Parameters::default().nitrous_regulator_psi
        );
        sp::reset_for_test();
        let store = sp::Store::default();
        let dir = std::env::temp_dir().join(format!("gs-plant-regulators-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("station_parameters.json"),
            r#"{"version":1,"revision":1,"values":{"n2_regulator_set_psi":{"value":450.0,"updated_at_ms":1,"updated_by":"t"},"n2o_regulator_set_psi":{"value":600.0,"updated_at_ms":1,"updated_by":"t"}}}"#,
        )
        .unwrap();
        store.load(dir.clone());
        let p = super::super::physics::plant_parameters(&sp::current());
        assert_eq!(
            (p.nitrogen_supply_psi, p.nitrous_regulator_psi),
            (450.0, 600.0)
        );
        sp::reset_for_test();
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn finite_supply_cannot_satisfy_an_unreachable_pressure_goal() {
        crate::mode_suite!(Testing);
        let p = Parameters {
            nitrogen_supply_psi: 100.0,
            ..Parameters::default()
        };
        let mut a = Plant::empty();
        let v = Valves {
            nitrogen: true,
            ..Default::default()
        };
        for now in (1000..=21000).step_by(1000) {
            a.step(now, v, p).unwrap();
        }
        assert!(a.pressure_psi() <= 100.0);
        assert!(
            a.pressure_psi() < 500.0,
            "a controller goal is not a plant override"
        );
    }
    #[test]
    fn backwards_or_excessive_clock_gap_cannot_synthesize_data() {
        crate::mode_suite!(Testing);
        let p = Parameters::default();
        let mut a = Plant::empty();
        a.step(1000, Valves::default(), p).unwrap();
        assert_eq!(
            a.step(999, Valves::default(), p),
            Err(StepError::ClockBackwards)
        );
        assert_eq!(
            a.step(12000, Valves::default(), p),
            Err(StepError::ClockGap)
        );
        assert_eq!((a.liquid_kg, a.pressure_psi()), (0.0, 0.0));
        a.step(13000, Valves::default(), p).unwrap();
        assert_eq!((a.liquid_kg, a.pressure_psi()), (0.0, 0.0));
    }
}
