use super::*;
use crate::auth::{CalibrationAccess, CommandAccess, Permissions};

fn principal(user: &str, send_commands: bool) -> AuthPrincipal {
    let mut who = principal_with(user, send_commands, false);
    // An operator here may also edit calibrations (the recalibration threshold).
    who.calibration_access.edit = send_commands;
    who.calibration_access.view = send_commands;
    who
}

fn principal_with(user: &str, send_commands: bool, calibration_edit: bool) -> AuthPrincipal {
    AuthPrincipal {
        roles: Vec::new(),
        username: Some(user.into()),
        permissions: Permissions {
            view_data: true,
            send_commands,
            ..Default::default()
        },
        expires_at_ms: None,
        anonymous: false,
        session_type: Some("session".into()),
        command_access: CommandAccess::default(),
        calibration_access: CalibrationAccess {
            view: calibration_edit,
            edit: calibration_edit,
        },
    }
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "gs-station-parameters-{name}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn put(store: &Store, who: &AuthPrincipal, body: Value) -> Result<Vec<AuditEntry>, StatusCode> {
    store
        .update(who, body.to_string().as_bytes())
        .map_err(|(status, _)| status)
}

#[test]
fn definitions_are_well_formed() {
    let mut ids = std::collections::BTreeSet::new();
    for d in DEFINITIONS {
        assert!(ids.insert(d.id), "duplicate {}", d.id);
        assert!(d.min <= d.default && d.default <= d.max, "{}", d.id);
        assert!(d.step > 0.0, "{}", d.id);
        assert!(!d.label.is_empty() && !d.help.is_empty() && !d.group.is_empty());
        assert!(validate(d, d.default).is_ok());
    }
    // Both regulators are in the list, each with its own set pressure.
    assert!(definition(N2_REGULATOR_SET_PSI).is_some());
    assert!(definition(N2O_REGULATOR_SET_PSI).is_some());
}

#[test]
fn a_change_is_validated_saved_audited_reloaded_and_published() {
    reset_for_test();
    let dir = temp_dir("save");
    let store = Store::default();
    store.load(dir.clone());
    let operator = principal("operator", true);
    let list = store.list(Some(&operator));
    assert_eq!(list.revision, 0);
    assert!(list.parameters.iter().all(|p| p.editable && !p.configured));

    // One bad value refuses the whole request.
    let bad = json!({"expected_revision": 0, "values": {N2O_REGULATOR_SET_PSI: 700, N2_REGULATOR_SET_PSI: 99999}});
    assert_eq!(
        put(&store, &operator, bad),
        Err(StatusCode::UNPROCESSABLE_ENTITY)
    );
    let unknown = json!({"expected_revision": 0, "values": {"tank_rating_psi": 1}});
    assert_eq!(
        put(&store, &operator, unknown),
        Err(StatusCode::BAD_REQUEST)
    );
    let text = json!({"expected_revision": 0, "values": {N2O_REGULATOR_SET_PSI: "700"}});
    assert_eq!(put(&store, &operator, text), Err(StatusCode::BAD_REQUEST));
    assert_eq!(store.list(None).revision, 0, "nothing saved");

    let ok = json!({"expected_revision": 0, "values": {N2O_REGULATOR_SET_PSI: 700}});
    let entries = put(&store, &operator, ok).unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!((entries[0].from, entries[0].to), (750.0, 700.0));
    assert_eq!(entries[0].by, "operator");
    assert_eq!(current().get(N2O_REGULATOR_SET_PSI), 700.0);

    // A stale revision is refused.
    let stale = json!({"expected_revision": 0, "values": {N2O_REGULATOR_SET_PSI: 650}});
    assert_eq!(put(&store, &operator, stale), Err(StatusCode::CONFLICT));

    // Reloading reads the saved value, its author and the audit.
    reset_for_test();
    let again = Store::default();
    again.load(dir.clone());
    let list = again.list(None);
    assert_eq!(list.revision, 1);
    let n2o = list
        .parameters
        .iter()
        .find(|p| p.id == N2O_REGULATOR_SET_PSI)
        .unwrap();
    assert_eq!((n2o.value, n2o.configured), (700.0, true));
    assert_eq!(n2o.updated_by.as_deref(), Some("operator"));
    assert!(!n2o.editable, "no account, no edit");
    assert_eq!(again.audit().len(), 1);
    assert_eq!(current().get(N2O_REGULATOR_SET_PSI), 700.0);

    // null returns it to the default.
    let reset = json!({"expected_revision": 1, "values": {N2O_REGULATOR_SET_PSI: null}});
    let entries = put(&again, &operator, reset).unwrap();
    assert!(entries[0].reset);
    assert_eq!(current().get(N2O_REGULATOR_SET_PSI), 750.0);
    std::fs::remove_dir_all(&dir).unwrap();
    reset_for_test();
}

#[test]
fn only_command_permission_edits() {
    reset_for_test();
    let store = Store::default();
    let viewer = principal("viewer", false);
    assert!(
        store
            .list(Some(&viewer))
            .parameters
            .iter()
            .all(|p| !p.editable)
    );
    let body = json!({"expected_revision": 0, "values": {N2_REGULATOR_SET_PSI: 900}});
    assert_eq!(put(&store, &viewer, body), Err(StatusCode::FORBIDDEN));
    assert_eq!(current(), Values::default());
}

#[test]
fn a_bad_saved_file_falls_back_to_the_defaults() {
    reset_for_test();
    let dir = temp_dir("bad");
    std::fs::write(
        dir.join(FILE),
        json!({"version": 1, "revision": 4, "values": {
            N2_REGULATOR_SET_PSI: {"value": -5.0, "updated_at_ms": 1, "updated_by": "x"},
            N2O_REGULATOR_SET_PSI: {"value": 600.0, "updated_at_ms": 1, "updated_by": "x"},
            "retired": {"value": 1.0, "updated_at_ms": 1, "updated_by": "x"}
        }})
        .to_string(),
    )
    .unwrap();
    let store = Store::default();
    store.load(dir.clone());
    assert_eq!(
        current().get(N2_REGULATOR_SET_PSI),
        1000.0,
        "out of range: default"
    );
    assert_eq!(current().get(N2O_REGULATOR_SET_PSI), 600.0);
    std::fs::write(dir.join(FILE), "not json").unwrap();
    store.load(dir.clone());
    assert_eq!(current(), Values::default());
    std::fs::remove_dir_all(&dir).unwrap();
    reset_for_test();
}

/// The served diagrams equal the files at the defaults, and follow the
/// settings: each regulator at its set pressure, never above its bottle.
#[test]
fn diagrams_draw_the_regulators_at_their_set_pressures() {
    reset_for_test();
    let dir = crate::diagrams::diagrams_dir();
    let raw = |id: &str| -> Value {
        serde_json::from_slice(&std::fs::read(dir.join(format!("{id}.json"))).unwrap()).unwrap()
    };
    let node = |d: &Value, id: &str| -> Value {
        d["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|n| n["id"] == id)
            .unwrap_or_else(|| panic!("{} has no {id}", d["id"]))
            .clone()
    };
    let served = crate::diagrams::load(&dir).diagrams;
    for id in ["flight", "test_fire", "ground_test"] {
        let file = raw(id);
        let d = served.iter().find(|d| d["id"] == id).unwrap();
        for n in ["n2_bottle", "n2_reg", "n2o_reg"] {
            let (a, b) = (node(&file, n), node(d, n));
            assert_eq!(a["sublabel"], b["sublabel"], "{id} {n}");
            assert_eq!(
                a["pressure"]["constant"].as_f64(),
                b["pressure"]["constant"].as_f64(),
                "{id} {n}"
            );
        }
    }
    let mut values = Values::default();
    values.0.insert(N2_REGULATOR_SET_PSI, 600.0);
    values.0.insert(N2O_REGULATOR_SET_PSI, 650.0);
    let mut d = raw("flight");
    crate::diagrams::apply_station_parameters(&mut d, &values);
    assert_eq!(node(&d, "n2_reg")["pressure"]["constant"], 600.0);
    assert_eq!(node(&d, "n2_reg")["sublabel"], "set ≈600 psi");
    assert_eq!(node(&d, "n2o_reg")["pressure"]["constant"], 650.0);
    assert_eq!(node(&d, "n2o_reg")["sublabel"], "set ≈650 psi");
    // Above the bottle: the bottle limits what the regulator delivers.
    values.0.insert(N2_REGULATOR_SET_PSI, 2500.0);
    values.0.insert(N2_BOTTLE_PSI, 1800.0);
    values.0.insert(N2O_REGULATOR_SET_PSI, 900.0);
    let mut d = raw("flight");
    crate::diagrams::apply_station_parameters(&mut d, &values);
    assert_eq!(node(&d, "n2_reg")["pressure"]["constant"], 1800.0);
    assert_eq!(node(&d, "n2_reg")["sublabel"], "set ≈2500 psi");
    assert_eq!(node(&d, "n2_bottle")["sublabel"], "≈1800 psi");
    assert_eq!(node(&d, "n2o_reg")["pressure"]["constant"], 745.0);
    // The N2O regulator sits between its bottle valve and the nitrous solenoid.
    let edge = |id: &str| {
        d["edges"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["id"] == id)
            .unwrap()
            .clone()
    };
    assert_eq!(edge("n2o_supply")["to"], "n2o_reg");
    assert_eq!(edge("n2o_supply")["through"], json!(["n2o_bottle_valve"]));
    assert_eq!(edge("n2o_branch")["from"], "n2o_reg");
    assert_eq!(edge("n2o_branch")["through"], json!(["nitrous"]));
}

#[test]
fn the_recalibration_threshold_needs_calibration_edit_access() {
    reset_for_test();
    let dir = temp_dir("recalibrate");
    let store = Store::default();
    store.load(dir);
    let commands_only = principal_with("commands", true, false);
    let calibration_only = principal_with("calibration", false, true);
    let editable = |who: &AuthPrincipal, id: &str| {
        store
            .list(Some(who))
            .parameters
            .iter()
            .find(|p| p.id == id)
            .unwrap()
            .editable
    };
    assert!(!editable(&commands_only, RECALIBRATE_OFFSET_KG));
    assert!(editable(&calibration_only, RECALIBRATE_OFFSET_KG));
    assert!(!editable(&calibration_only, N2_REGULATOR_SET_PSI));
    assert_eq!(current().get(RECALIBRATE_OFFSET_KG), 2.0);
    let body = json!({"expected_revision": 0, "values": {RECALIBRATE_OFFSET_KG: 3.5}});
    assert_eq!(
        put(&store, &commands_only, body.clone()),
        Err(StatusCode::FORBIDDEN)
    );
    assert!(put(&store, &calibration_only, body).is_ok());
    assert_eq!(current().get(RECALIBRATE_OFFSET_KG), 3.5);
}
