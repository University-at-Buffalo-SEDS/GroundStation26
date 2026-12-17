//! Each point keeps the zero it was captured against: re-zeros and automatic
//! zeros move only `zero_raw`, readings never change, and a refit keeps the
//! calibration's slope (point_reference.rs).
use super::*;

const M: f64 = 14693.906;
const REZERO: f32 = 0.0023790319;

/// The Pi's 50 kg P6 channel as `GET /api/calibration` served it on 17 Dec
/// (station 474e9dad): re-zeroed to 2.379 mV, no `zero_changed_ms`, no point
/// references.
fn pi_file() -> LoadcellCalibrationFile {
    let raw = serde_json::json!({
        "version": 2, "kg50_input": "p6_differential", "mcp_vref_v": 2.4,
        "extra_channels": {"kg50": {
            "linear": {"m": 14693.906, "b": -28.686523}, "zero_raw": 0.0023790319,
            "points": [
                {"expected": 24.005638, "raw": 0.0036034803},
                {"expected": 25.139618, "raw": 0.0036043602},
                {"expected": 22.871656, "raw": 0.0035247714},
                {"expected": 18.335733, "raw": 0.0032226066},
                {"expected": 13.799809, "raw": 0.0029090384},
                {"expected": 2.46, "raw": 0.0021049397}
            ],
            "fit": {"type": "linear", "a": null, "b": null, "c": null, "d": null, "e": null, "x0": null},
            "fitted_mcp_vref_v": 2.4, "zero_changed_ms": null
        }}
    });
    let mut cfg: LoadcellCalibrationFile = serde_json::from_value(raw).unwrap();
    cfg.thermal.clear();
    normalize_calibration(&mut cfg);
    cfg
}

fn kg50(cfg: &LoadcellCalibrationFile) -> &GenericCalibrationChannel {
    &cfg.extra_channels["kg50"]
}

fn refit(cfg: &mut LoadcellCalibrationFile, key: &str) -> f64 {
    refit_channel(cfg, CalibrationChannel::from_str(key), FitMode::Linear).unwrap();
    f64::from(cfg.extra_channels[key].linear.m.unwrap())
}

fn live(cfg: &LoadcellCalibrationFile, v: f32) -> f32 {
    calibrated_weight_kg(cfg, "KG50", v).unwrap()
}

const VOLTS: [f32; 5] = [0.0015, REZERO, 0.0029090384, 0.0036043602, 0.0042];

#[test]
fn the_pi_file_refits_at_its_calibration_slope_without_being_rewritten() {
    let cfg = pi_file();
    let channel = kg50(&cfg);
    // Loading rewrites nothing: no reference is stored.
    assert!(channel.points.iter().all(|p| p.zero_raw_ref.is_none()));
    // The points are relative to where the fit reads 0: 1.9523 mV, 0.4268 mV
    // (6.271 kg) below the zero.
    let root = f64::from(fit_root(channel).unwrap());
    assert!((root - 0.0019522735).abs() < 1e-9, "{root}");
    let shift = f64::from(REZERO) - root;
    assert!((shift * M - 6.2707).abs() < 1e-3);
    for p in &channel.points {
        let moved = f64::from(mapped_raw(channel, p)) - f64::from(p.raw);
        assert!((moved - shift).abs() < 1e-9);
    }
    // Before: a refit put the zero next to points 6.27 kg away, 16578 kg/V.
    let mut cfg = cfg;
    let before: Vec<f32> = VOLTS.iter().map(|v| live(&cfg, *v)).collect();
    let m = refit(&mut cfg, "kg50");
    assert!((m - M).abs() < 0.05, "{m}");
    // The refit is a new fit of the same points in the zero's reference:
    // readings within the fit's own error, 0 at the zero.
    for (v, b) in VOLTS.iter().zip(&before) {
        assert!((live(&cfg, *v) - b).abs() < 0.01, "{v}");
    }
    // The points were stamped with the reference they had (the old root),
    // so a second refit does not move them to the new fit's root.
    for p in &kg50(&cfg).points {
        assert!((f64::from(p.zero_raw_ref.unwrap()) - root).abs() < 1e-9);
    }
    let again = refit(&mut cfg, "kg50");
    assert!((again - m).abs() < 1e-3, "{again}");
}

#[test]
fn a_rezero_changes_only_the_zero_for_every_fit_type() {
    for fit in [
        serde_json::json!({"type": "linear"}),
        serde_json::json!({"type": "poly2", "a": 2.0e5, "b": 14000.0, "c": -27.0}),
    ] {
        let mut cfg = pi_file();
        cfg.extra_channels.get_mut("kg50").unwrap().fit = serde_json::from_value(fit).unwrap();
        let before = kg50(&cfg).clone();
        set_zero(&mut cfg, "kg50", Some(0.0025), 1);
        let after = kg50(&cfg);
        assert_eq!(
            serde_json::to_value(&after.points).unwrap(),
            serde_json::to_value(&before.points).unwrap()
        );
        assert_eq!(
            serde_json::to_value(&after.fit).unwrap(),
            serde_json::to_value(&before.fit).unwrap()
        );
        assert_eq!(after.linear.b, before.linear.b);
        // Readings: base(V) - base(new zero), as before this change.
        for v in VOLTS {
            let expected = eval_channel_base(&after.linear, after.fit.as_ref(), v).unwrap()
                - eval_channel_base(&after.linear, after.fit.as_ref(), 0.0025).unwrap();
            assert_eq!(eval_generic_channel(after, v), Some(expected));
        }
        // Undo is the old zero back, bit for bit.
        set_zero(&mut cfg, "kg50", Some(REZERO), 2);
        let undone = kg50(&cfg);
        assert_eq!(undone.zero_raw, before.zero_raw);
        assert_eq!(
            serde_json::to_value(&undone.points).unwrap(),
            serde_json::to_value(&before.points).unwrap()
        );
    }
}

/// A KG1000 calibration captured here: zero 0.1 V, then 50/100/250 kg at
/// 500 kg/V, each point stamped with the zero it was captured against.
fn captured_kg1000() -> LoadcellCalibrationFile {
    let mut cfg = LoadcellCalibrationFile::default();
    cfg.thermal.clear();
    capture_zero(&mut cfg, "ch1", 0.1);
    for kg in [50.0_f32, 100.0, 250.0] {
        capture_span(&mut cfg, "ch1", 0.1 + kg / 500.0, kg);
    }
    cfg
}

#[test]
fn rezeros_and_automatic_zeros_in_any_order_keep_the_refit_slope() {
    let mut cfg = captured_kg1000();
    let ch1 = &cfg.extra_channels["ch1"];
    assert!(ch1.points.iter().all(|p| p.zero_raw_ref == Some(0.1)));
    assert!((refit(&mut cfg, "ch1") - 500.0).abs() < 1e-2);

    // An automatic zero (tare) moves the zero by +0.004 V (2 kg) ...
    capture_zero(&mut cfg, "ch1", 0.104);
    assert!((refit(&mut cfg, "ch1") - 500.0).abs() < 1e-2);
    // ... a re-zero by +0.012 V, another automatic zero by -0.002 V.
    set_zero(&mut cfg, "ch1", Some(0.116), 1);
    capture_zero(&mut cfg, "ch1", 0.114);
    let m = refit(&mut cfg, "ch1");
    assert!((m - 500.0).abs() < 1e-2, "{m}");
    // The refit line reads 0 at the zero and the loads from it.
    let ch1 = &cfg.extra_channels["ch1"];
    for kg in [0.0_f32, 50.0, 250.0] {
        let reading = eval_generic_channel(ch1, 0.114 + kg / 500.0).unwrap();
        assert!((reading - kg).abs() < 1e-2, "{kg}: {reading}");
    }
    // The points still say where they were captured.
    assert!(ch1.points.iter().all(|p| p.zero_raw_ref == Some(0.1)));
}

#[test]
fn legacy_and_new_points_refit_together() {
    let mut cfg = pi_file();
    // A 30 kg point captured now, against the current zero.
    let raw = (f64::from(REZERO) + 30.0 / M) as f32;
    upsert_point(&mut cfg, CalibrationChannel::from_str("kg50"), 30.0, raw);
    let channel = kg50(&cfg);
    let new = channel.points.iter().find(|p| p.expected == 30.0).unwrap();
    assert_eq!(new.zero_raw_ref, Some(REZERO));
    assert_eq!(mapped_raw(channel, new), raw);
    // The six old ones keep the fit's root.
    let root = fit_root(&pi_file().extra_channels["kg50"]).unwrap();
    assert_eq!(
        channel
            .points
            .iter()
            .filter(|p| p.zero_raw_ref == Some(root))
            .count(),
        6
    );
    let m = refit(&mut cfg, "kg50");
    assert!((m - M).abs() < 5.0, "{m}");
}

#[test]
fn an_editor_save_keeps_the_references_of_points_it_did_not_change() {
    let current = pi_file();
    let root = fit_root(kg50(&current)).unwrap();
    // A client refits (new b) and sends the points without references.
    let mut incoming = current.clone();
    incoming.extra_channels.get_mut("kg50").unwrap().linear.b = Some(-34.957);
    let mut added = kg50(&current).points[0].clone();
    added.expected = 40.0;
    added.raw = 0.005;
    incoming
        .extra_channels
        .get_mut("kg50")
        .unwrap()
        .points
        .push(added);
    let update = CalibrationUpdate {
        channel: "kg50".into(),
        calibration: incoming,
        revision: Some(current.revision),
        fitted_mcp_vref_v: Some(current.mcp_vref_v),
    };
    let saved = merge_channel_update(&current, &update).unwrap();
    let points = &kg50(&saved).points;
    assert!(points[..6].iter().all(|p| p.zero_raw_ref == Some(root)));
    assert_eq!(points[6].zero_raw_ref, None);
}

#[test]
fn a_polynomial_root_is_the_crossing_nearest_the_zero() {
    let channel: GenericCalibrationChannel = serde_json::from_value(serde_json::json!({
        "fit": {"type": "poly2", "a": 2.0, "b": 250.0, "c": -125.0}, "zero_raw": 0.52,
        "points": [{"expected": 50.0, "raw": 0.7}, {"expected": 200.0, "raw": 1.3}]
    }))
    .unwrap();
    // 2x^2 + 250x - 125 = 0 at x = 0.498016; the other root is far away.
    let root = fit_root(&channel).unwrap();
    assert!((root - 0.498_016).abs() < 1e-5, "{root}");
    // A curve that does not cross 0 near its points: no reference, the
    // points are used as stored.
    let mut flat = channel.clone();
    flat.fit.as_mut().unwrap().c = Some(1000.0);
    assert!(fit_root(&flat).is_none());
    assert_eq!(mapped_raw(&flat, &flat.points[0]), 0.7);
}

#[test]
fn a_reference_change_scales_point_references_with_the_points() {
    let mut channel = captured_kg1000().extra_channels["ch1"].clone();
    migrate_channel(&mut channel, 0.5);
    for p in &channel.points {
        assert_eq!(p.zero_raw_ref, Some(0.05));
    }
    assert_eq!(channel.zero_raw, Some(0.05));
}

#[test]
fn an_htfp_channel_maps_its_legacy_points_and_its_editor_save_keeps_them() {
    use crate::htfp_live::calibration::{EditorDocument, EditorSave, Store, merge};
    // htfp_kg50 at 2000 kg/V, calibrated with its zero at 0.001 V (where the
    // fit reads 0), re-zeroed to 0.0012 V (0.4 kg).
    let channel: GenericCalibrationChannel = serde_json::from_value(serde_json::json!({
        "linear": {"m": 2000.0, "b": -2.0}, "zero_raw": 0.0012,
        "points": [{"expected": 10.0, "raw": 0.006}, {"expected": 20.0, "raw": 0.011},
                   {"expected": 40.0, "raw": 0.021}],
        "fit": {"type": "linear"}
    }))
    .unwrap();
    assert!((mapped_raw(&channel, &channel.points[0]) - 0.0062).abs() < 1e-8);
    let mut current = Store::default();
    current.revision = 3;
    current.channels.insert("htfp_kg50".into(), channel.clone());
    let mut edited = channel.clone();
    edited.linear.b = Some(-2.4);
    let save = EditorSave {
        channel: "htfp_kg50".into(),
        calibration: EditorDocument {
            extra_channels: [("htfp_kg50".to_string(), edited)].into_iter().collect(),
        },
        revision: Some(3),
    };
    let merged = merge(&current, &save).unwrap();
    for p in &merged.channels["htfp_kg50"].points {
        assert!((p.zero_raw_ref.unwrap() - 0.001).abs() < 1e-9);
    }
    // Its reading is unchanged by the zero's history: 2000 * (V - 0.0012).
    let saved = &merged.channels["htfp_kg50"];
    assert!((eval_generic_channel(saved, 0.0112).unwrap() - 20.0).abs() < 1e-3);
}
