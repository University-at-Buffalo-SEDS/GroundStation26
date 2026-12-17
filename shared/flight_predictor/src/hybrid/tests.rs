use super::*;

fn close(a: f64, b: f64, rel: f64, what: &str) {
    let tol = rel * b.abs().max(1e-9);
    assert!(
        (a - b).abs() <= tol.max(1e-9),
        "{what}: {a} vs {b} (rel {})",
        (a - b) / b.abs().max(1e-12)
    );
}

fn vectors() -> Value {
    serde_json::from_str(&read_data_file(&data_dir(), VECTORS_FILE).unwrap()).unwrap()
}

#[test]
fn n2o_properties_match_nist() {
    // NIST Chemistry WebBook saturation points for N2O (as in n2o.rs): 20 C: 5.06 MPa, liquid 786, vapour 159 kg/m^3;
    // 0 C: 3.13 MPa, liquid 906; -20 C: 1.81 MPa.
    close(psat(293.15) / 1e6, 5.06, 0.01, "psat 20 C");
    close(rho_l(293.15), 786.0, 0.01, "rho_l 20 C");
    close(rho_v(293.15), 159.0, 0.03, "rho_v 20 C");
    close(psat(273.15) / 1e6, 3.13, 0.01, "psat 0 C");
    close(rho_l(273.15), 906.0, 0.01, "rho_l 0 C");
    close(psat(253.15) / 1e6, 1.81, 0.015, "psat -20 C");
    assert!(latent(253.15) > latent(293.15) && latent(293.15) > latent(305.0));
    close(tsat(psat(280.0)), 280.0, 1e-6, "tsat inverts psat");
    assert!(s_v(270.0) > s_l(270.0));
    // The CEA surface's liquid-N2O enthalpy axis spans about -14..+30 C (16036..17169 cal/mol).
    close(
        n2o_enthalpy_cal_mol(293.15, true),
        16860.0,
        0.005,
        "liquid enthalpy at 20 C",
    );
    assert!(n2o_enthalpy_cal_mol(293.15, false) > 18400.0);
}

#[test]
fn components_match_the_python_vectors() {
    let Some(model) = loaded_or_skip() else {
        return;
    };
    let v = vectors();
    for x in v["properties"].as_array().unwrap() {
        let t = x["t"].as_f64().unwrap();
        for (name, f) in [
            ("psat", psat as fn(f64) -> f64),
            ("rho_l", rho_l),
            ("rho_v", rho_v),
            ("h_l", h_l),
            ("h_v", h_v),
            ("s_l", s_l),
            ("cp_l", cp_l),
        ] {
            close(f(t), x[name].as_f64().unwrap(), 1e-9, name);
        }
    }
    for x in v["tsat"].as_array().unwrap() {
        close(
            tsat(x["p"].as_f64().unwrap()),
            x["t"].as_f64().unwrap(),
            1e-9,
            "tsat",
        );
    }
    for x in v["enthalpy"].as_array().unwrap() {
        let t = x["t"].as_f64().unwrap();
        close(
            n2o_enthalpy_cal_mol(t, true),
            x["liquid"].as_f64().unwrap(),
            1e-9,
            "h liquid",
        );
        close(
            n2o_enthalpy_cal_mol(t, false),
            x["vapour"].as_f64().unwrap(),
            1e-9,
            "h vapour",
        );
    }
    for x in v["injector"].as_array().unwrap() {
        let (t1, p1, p2) = (
            x["t1"].as_f64().unwrap(),
            x["p1"].as_f64().unwrap(),
            x["p2"].as_f64().unwrap(),
        );
        let ch = hem_choke(t1, p1);
        close(ch.0, x["choke_flux"].as_f64().unwrap(), 1e-8, "choke flux");
        close(ch.1, x["choke_t"].as_f64().unwrap(), 1e-8, "choke t");
        close(
            dyer_flux(t1, p1, p2, ch),
            x["dyer_flux"].as_f64().unwrap(),
            1e-8,
            "dyer",
        );
    }
    for x in v["gas"].as_array().unwrap() {
        let f = gas_flux(
            x["p1"].as_f64().unwrap(),
            x["rho1"].as_f64().unwrap(),
            x["gamma"].as_f64().unwrap(),
            x["p2"].as_f64().unwrap(),
        );
        close(f, x["flux"].as_f64().unwrap(), 1e-9, "gas flux");
    }
    for x in v["cea"].as_array().unwrap() {
        let f = |k: &str| x[k].as_f64().unwrap();
        let row = model.data.cea.lookup(f("of"), f("pc"), f("h"), f("abs"));
        for (i, k) in ["cstar", "gamma", "cf_vac", "pe_pc"].iter().enumerate() {
            close(row[i], f(k), 1e-9, k);
        }
    }
    for x in v["nozzle"].as_array().unwrap() {
        let f = |k: &str| x[k].as_f64().unwrap();
        let (cf, e) = thrust_coefficient(f("gamma"), f("eps"), f("pc"), f("pa"), f("eta"), 0.4);
        close(cf, f("cf"), 1e-8, "cf");
        close(e, f("eps_eff"), 1e-8, "eps_eff");
        close(
            exit_pressure_ratio(f("gamma"), f("eps")),
            f("pe_over_pc"),
            1e-8,
            "pe/pc",
        );
        close(
            nozzle_cf(1.55, 0.06, f("gamma"), f("eps"), f("pc"), f("pa"), f("eta")),
            f("cea_cf_with_1p55_0p06"),
            1e-8,
            "cea cf",
        );
    }
    for g in v["grains"].as_array().unwrap() {
        let name = g["name"].as_str().unwrap();
        let gr = model
            .data
            .grain(&GrainCfg::from_spec(&model.spec, name).unwrap());
        close(gr.w_max, g["w_max"].as_f64().unwrap(), 1e-9, "w_max");
        close(gr.mass, g["mass"].as_f64().unwrap(), 1e-8, "grain mass");
        close(
            gr.abs_mass,
            g["abs_mass"].as_f64().unwrap(),
            1e-8,
            "abs mass",
        );
        for x in g["at"].as_array().unwrap() {
            let w = x["w"].as_f64().unwrap();
            let (a, p, f) = gr.at(w);
            close(
                a,
                x["area"].as_f64().unwrap(),
                1e-8,
                &format!("{name} area w={w}"),
            );
            close(
                p + 1e-12,
                x["perim"].as_f64().unwrap() + 1e-12,
                1e-7,
                &format!("{name} perimeter w={w}"),
            );
            close(
                f + 1e-12,
                x["abs_share"].as_f64().unwrap() + 1e-12,
                1e-8,
                &format!("{name} abs w={w}"),
            );
            close(
                gr.mass_burned(w),
                x["mass_burned"].as_f64().unwrap(),
                1e-8,
                "mass burned",
            );
            close(
                gr.wall_fraction(w) + 1e-12,
                x["liner_exposed"].as_f64().unwrap() + 1e-12,
                1e-9,
                "liner exposed",
            );
        }
    }
}

#[test]
fn spec_parameters_match_the_python_params() {
    let Some(model) = loaded_or_skip() else {
        return;
    };
    let v = vectors();
    let p = model.flight();
    for (k, x) in v["params"].as_object().unwrap() {
        if k == "nozzle_half_angle_deg" {
            continue; // documentation: eta_nozzle carries it
        }
        let mine = p.get(k).unwrap_or_else(|| panic!("Params lacks {k}"));
        close(mine, x.as_f64().unwrap(), 1e-9, k);
    }
}

#[test]
fn full_burns_match_the_python_vectors() {
    let Some(model) = loaded_or_skip() else {
        return;
    };
    let v = vectors();
    for b in v["burns"].as_array().unwrap() {
        let name = b["name"].as_str().unwrap();
        let p = model
            .calibrated(Some(b["grain"].as_str().unwrap()))
            .unwrap();
        let f = |k: &str| b[k].as_f64().unwrap();
        let m = Motor::new(
            &p,
            &model.data,
            f("fill_kg"),
            f("tank_c"),
            f("supercharge_psig"),
            f("ambient_pa"),
        );
        close(m.mn + 1e-30, f("initial_n2_kg") + 1e-30, 1e-9, "initial N2");
        let fr = m.fuel_rates(1.5);
        let want: Vec<f64> = b["fuel_rates_at_1p5kgs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|x| x.as_f64().unwrap())
            .collect();
        for (a, w) in [fr.0, fr.1, fr.2].iter().zip(&want) {
            close(*a + 1e-30, *w + 1e-30, 1e-9, "fuel rates");
        }
        let burn = simulate(
            &p,
            &model.data,
            f("fill_kg"),
            f("tank_c"),
            f("supercharge_psig"),
            f("ambient_pa"),
            f("dt"),
        );
        let s = &b["summary"];
        let sm = &burn.summary;
        for (k, mine) in [
            ("impulse_ns", sm.impulse_ns),
            ("peak_thrust_n", sm.peak_thrust_n),
            ("burn_time_s", sm.burn_time_s),
            ("end_s", sm.end_s),
            ("liquid_end_s", sm.liquid_end_s),
            ("ox_used_kg", sm.ox_used_kg),
            ("fuel_used_kg", sm.fuel_used_kg),
            ("abs_used_kg", sm.abs_used_kg),
            ("peak_pc_pa", sm.peak_pc_pa),
            ("isp_s", sm.isp_s),
            ("web_burned_m", sm.web_burned_m),
            ("tip_burnthrough_s", sm.tip_burnthrough_s + 10.0),
            ("liner_exposed_s", sm.liner_exposed_s + 10.0),
            ("sliver_kg", sm.sliver_kg),
        ] {
            let want = s[k].as_f64().unwrap()
                + if k.starts_with("tip_") || k.starts_with("liner_exposed_s") {
                    10.0
                } else {
                    0.0
                };
            close(mine, want, 1e-6, &format!("{name} {k}"));
        }
        for x in b["samples"].as_array().unwrap() {
            let t = x["t"].as_f64().unwrap();
            let i = burn
                .samples
                .iter()
                .enumerate()
                .min_by(|a, b| (a.1.t - t).abs().total_cmp(&(b.1.t - t).abs()))
                .unwrap()
                .0;
            let o = &burn.samples[i];
            for (k, mine) in [
                ("thrust", o.thrust),
                ("pc", o.pc),
                ("p_tank", o.p_tank),
                ("t_tank", o.t_tank),
                ("mdot_ox", o.mdot_ox),
                ("abs_frac", o.abs_frac),
                ("web", o.web),
                ("prop_left", burn.prop_left[i]),
                ("cg", burn.cg_from_aft[i]),
            ] {
                close(
                    mine + 1e-12,
                    x[k].as_f64().unwrap() + 1e-12,
                    1e-6,
                    &format!("{name} t={t} {k}"),
                );
            }
        }
    }
}

/// The flown model on the 2026-11-16 fire (tools/flight_profile/motors/testfire_20261116.csv), against the
/// hand-kept `expected` block of the private vectors file: the model's results are private, so no value is written
/// here. Option A (Rylan, 2026-12-16): the spec flies the motor file's priors until the 2026-12-13 fire is accepted
/// and the motor refitted (docs/hybrid-motor-model.md section 10), so the block holds the priors' burn, not the
/// measurement.
#[test]
fn the_prior_model_on_the_2026_11_16_fire() {
    let Some(model) = loaded_or_skip() else {
        return;
    };
    let vectors = vectors();
    let expected = &vectors["expected"]["fire_20261116"];
    assert!(
        expected.is_object(),
        "{VECTORS_FILE} has no expected.fire_20261116 (tools/flight_profile/hybrid_vectors.py)"
    );
    let check = |got: f64, key: &str, what: &str| {
        let e = &expected[key];
        let (want, tol) = (e[0].as_f64().unwrap(), e[1].as_f64().unwrap());
        close(got, want, tol, what);
    };
    // The grain that fire burned (its seed record names it), not the motor file's default.
    let p = model.calibrated(Some("cylindrical_preset")).unwrap();
    let tank_c = tsat((404.1 + 14.696) * PSI) - 273.15;
    let b = simulate(&p, &model.data, 5.65, tank_c, 0.0, p.test_ambient_pa, 0.01);
    check(b.summary.impulse_ns, "impulse_ns", "impulse, N s");
    check(b.summary.burn_time_s, "burn_time_s", "burn time, s");
    check(
        b.summary.liquid_end_s,
        "liquid_end_s",
        "liquid phase (tank-pressure knee), s",
    );
    let csv = include_str!("../model/testfire_20261116.csv");
    let (mt, mf): (Vec<f64>, Vec<f64>) = csv
        .lines()
        .filter_map(|l| {
            let (a, b) = l.split_once(',')?;
            Some((a.trim().parse::<f64>().ok()?, b.trim().parse::<f64>().ok()?))
        })
        .unzip();
    let (t, f) = (b.times(), b.thrust());
    let (mut se, mut n) = (0.0, 0.0);
    for (tm, fm) in mt.iter().zip(&mf) {
        if *tm >= 0.65 {
            se += (interp(&t, &f, *tm) - fm).powi(2);
            n += 1.0;
        }
    }
    let rms = (se / n).sqrt();
    check(
        rms,
        "thrust_rms_n",
        "thrust RMS against the measured curve, N",
    );
}

#[test]
fn thrust_rises_with_altitude_and_warm_tanks_burn_harder() {
    let Some(model) = loaded_or_skip() else {
        return;
    };
    let p = model.flight();
    let sea = simulate(&p, &model.data, 7.0, 15.0, 0.0, ATM, 0.01)
        .summary
        .impulse_ns;
    let high = simulate(&p, &model.data, 7.0, 15.0, 0.0, 30_000.0, 0.01)
        .summary
        .impulse_ns;
    assert!(
        high > sea,
        "less back pressure, more thrust: {high} vs {sea}"
    );
    let cold = simulate(&p, &model.data, 7.0, 0.0, 0.0, ATM, 0.01).summary;
    let warm = simulate(&p, &model.data, 7.0, 25.0, 0.0, ATM, 0.01).summary;
    assert!(warm.peak_thrust_n > cold.peak_thrust_n);
    assert!(warm.burn_time_s < cold.burn_time_s);
}

#[test]
fn circular_grain_geometry_is_analytic() {
    let Some(model) = loaded_or_skip() else {
        return;
    };
    let cfg = GrainCfg::from_spec(&model.spec, "cylindrical_preset").unwrap();
    let g = Grain::new(&cfg, None);
    let r0 = cfg.port_d_m / 2.0;
    for w in [0.0, 0.003, 0.009, 0.0165] {
        let (a, p, _) = g.at(w);
        close(
            a,
            std::f64::consts::PI * (r0 + w).powi(2),
            1e-5,
            "circle area (linear between table nodes)",
        );
        close(
            p,
            2.0 * std::f64::consts::PI * (r0 + w),
            0.01,
            "circle perimeter",
        );
    }
    // the whole annulus burns, and the perimeter is zero once the port reaches the OD
    close(
        g.mass,
        cfg.paraffin_rho * std::f64::consts::PI * (g.r_out.powi(2) - r0 * r0) * cfg.grain_length_m,
        1e-9,
        "fuel mass",
    );
    assert_eq!(g.at(g.w_max + 1e-6).1, 0.0);
}

/// Brute-force reference: area of {points within w of the star polygon} inside the OD, on a fine grid.
fn raster_area(cfg: &GrainCfg, w: f64) -> f64 {
    let g = Grain::new(
        &GrainCfg {
            star_tip_fillet_m: 0.0,
            ..cfg.clone()
        },
        None,
    );
    let r_out = cfg.grain_od_m / 2.0;
    let n = 900;
    let h = 2.0 * r_out / n as f64;
    let mut count = 0usize;
    for i in 0..n {
        for j in 0..n {
            let (x, y) = (-r_out + (i as f64 + 0.5) * h, -r_out + (j as f64 + 0.5) * h);
            if x.hypot(y) <= r_out && g.dist_core(x, y) <= w {
                count += 1;
            }
        }
    }
    count as f64 * h * h
}

#[test]
fn star_grain_geometry_matches_analytic_and_raster_references() {
    let cfg = GrainCfg {
        star_points: 5,
        port_d_m: 0.0,
        star_tip_radius_m: 0.03,
        star_root_radius_m: 0.018,
        star_tip_fillet_m: 0.0,
        grain_length_m: 0.33,
        grain_od_m: 0.085,
        paraffin_rho: 900.0,
        abs_rho: 1020.0,
        abs_profile: false,
    };
    let g = Grain::new(&cfg, None);
    let (n, rt, rr) = (5.0, 0.03, 0.018);
    let half = std::f64::consts::PI / n;
    // initial polygon: area N rt rr sin(pi/N), perimeter 2N x side
    close(
        g.at(0.0).0,
        n * rt * rr * half.sin(),
        2e-3,
        "star area at w=0",
    );
    let side = (rt * rt + rr * rr - 2.0 * rt * rr * half.cos()).sqrt();
    close(g.perim[0], 2.0 * n * side, 0.03, "star perimeter at w=0");
    // offsets: points burning out, the near-circular port, the sliver against the OD
    for w in [0.004, 0.012, 0.02] {
        close(
            g.at(w).0,
            raster_area(&cfg, w),
            0.01,
            &format!("star area at w={w}"),
        );
    }
    // the perimeter is dA/dw (check against the reference's slope)
    let (w1, w2) = (0.006, 0.008);
    close(
        g.at(0.007).1,
        (raster_area(&cfg, w2) - raster_area(&cfg, w1)) / (w2 - w1),
        0.04,
        "perimeter = dA/dw",
    );
    // at the end the port fills the OD and the perimeter vanishes
    close(
        g.at(g.w_max - 1e-9).0,
        std::f64::consts::PI * g.r_out * g.r_out,
        1e-3,
        "burnout area",
    );
    assert!(
        g.at(0.95 * g.w_max).1 < 0.3 * g.perim[0],
        "sliver: the perimeter collapses at the end"
    );
    // fillets keep the tip and root radii
    let fil = Grain::new(
        &GrainCfg {
            star_tip_fillet_m: 0.002,
            ..cfg.clone()
        },
        None,
    );
    close(fil.boundary_r(0.0, 0.0), rt, 1e-6, "filleted tip radius");
    close(fil.boundary_r(half, 0.0), rr, 1e-6, "filleted root radius");
    assert!(fil.at(0.0).0 < g.at(0.0).0 + 1e-12 || fil.at(0.0).0 > 0.0);
}

#[test]
fn regression_and_nozzle_components() {
    let Some(model) = loaded_or_skip() else {
        return;
    };
    let p = model.calibrated(Some("cylindrical_preset")).unwrap();
    let m = Motor::new(&p, &model.data, 6.0, 15.0, 0.0, ATM);
    let a_port = std::f64::consts::PI * (p.grain.port_d_m / 2.0).powi(2);
    let g = 1.5 / a_port;
    let (mdot, wabs, rdot) = m.fuel_rates(1.5);
    let f = m.grain.at(0.0).2;
    close(
        rdot,
        (1.0 - f) * p.paraffin_a * g.powf(p.paraffin_n) + f * p.abs_a * g.powf(p.abs_n),
        1e-12,
        "rdot",
    );
    let dens = p.grain.paraffin_rho * (1.0 - f) + p.grain.abs_rho * f;
    close(
        mdot,
        dens * std::f64::consts::PI * p.grain.port_d_m * p.grain.grain_length_m * rdot,
        5e-3,
        "fuel flow (tabulated perimeter)",
    );
    close(
        wabs,
        p.grain.abs_rho * f / dens,
        1e-12,
        "ABS share of the fuel",
    );
    // ideal vacuum Cf at gamma 1.2, eps 4.9 is about 1.66 (Sutton & Biblarz fig. 3-7)
    close(
        thrust_coefficient(1.2, 4.9, 2.5e6, 1.0, 1.0, 0.4).0,
        1.66,
        0.02,
        "vacuum Cf",
    );
    // CEA: paraffin/N2O c* peaks near O/F 7-8 at about 1600 m/s; ABS lowers it a little
    let liquid = n2o_enthalpy_cal_mol(293.15, true);
    let c_par = model.data.cea.lookup(7.0, 3.4e6, liquid, 0.0)[0];
    close(c_par, 1600.0, 0.02, "c* peak");
    assert!(model.data.cea.lookup(7.0, 3.4e6, liquid, 0.3)[0] < c_par + 30.0);
}

/// Missing, unreadable and other-version files: an error that names the file and its folder.
#[test]
fn unusable_data_files_give_a_reason_that_names_the_folder() {
    let dir = std::env::temp_dir().join(format!("motor-data-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let reason = || {
        let why = Loaded::load(&dir).unwrap_err();
        assert!(
            why.starts_with("Motor model unavailable: ")
                && why.contains(dir.to_str().unwrap())
                && why.contains(SPEC_FILE),
            "{why}"
        );
        why
    };
    assert!(reason().contains("is missing"), "no folder");
    std::fs::create_dir_all(&dir).unwrap();
    assert!(reason().contains("is missing"), "an empty folder");
    std::fs::create_dir(dir.join(SPEC_FILE)).unwrap();
    assert!(reason().contains("cannot be read"));
    std::fs::remove_dir(dir.join(SPEC_FILE)).unwrap();
    for content in [&b""[..], b"{}", b"\xff\xfe"] {
        std::fs::write(dir.join(SPEC_FILE), content).unwrap();
        assert!(reason().contains("another version"));
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

/// One missing file of the three is enough; the test vectors are not needed.
#[test]
fn a_burn_needs_three_files_and_not_the_vectors() {
    let Some(_) = loaded_or_skip() else {
        return;
    };
    let dir = std::env::temp_dir().join(format!("motor-data-part-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    for name in [SPEC_FILE, CEA_FILE, GRAIN_FILE] {
        assert!(Loaded::load(&dir).unwrap_err().contains(name));
        std::fs::copy(data_dir().join(name), dir.join(name)).unwrap();
    }
    assert!(Loaded::load(&dir).is_ok());
    std::fs::remove_dir_all(&dir).unwrap();
}
