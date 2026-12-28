//! The station's default FlightForge motor per purpose (`DEFAULTS_FILE`) and
//! who may change the motor prediction settings. Motor names are invented.
use super::settings::{self, Chosen};
use super::*;
use crate::station_mode::Mode;
use std::collections::BTreeMap;

fn motor(name: &str, purpose: &str, grains: &[&str], default: &str) -> OfferedMotor {
    OfferedMotor {
        file: MotorFile {
            name: name.into(),
            sha256: Some(format!("sha-{name}")),
            derived_from: None,
        },
        purpose: purpose.into(),
        grains: grains.iter().map(|g| (*g).to_owned()).collect(),
        grain_default: Some(default.into()),
        grain_labels: BTreeMap::from([
            ("star-x".to_owned(), "Star".to_owned()),
            ("cyl-x".to_owned(), "Cylindrical".to_owned()),
        ]),
        ..OfferedMotor::default()
    }
}

/// FlightForge with two motors, one for each purpose, and the given defaults.
fn offer(static_fire: Option<&str>, flight: Option<&str>) -> Offer {
    let mut offer = builtin::offer(None);
    offer.provider = FLIGHTFORGE;
    offer.label = "FlightForge 9.9.9".into();
    offer.unavailable = None;
    offer.motors = vec![
        motor("StandMotorX", "static fire", &["star-x", "cyl-x"], "star-x"),
        motor("FlyMotorY", "flight", &["star-x"], "star-x"),
    ];
    offer.motor_defaults = MotorDefaults {
        static_fire: static_fire.map(str::to_owned),
        flight: flight.map(str::to_owned),
        problem: None,
    };
    offer
}

fn chosen(motor: Option<&str>) -> Chosen {
    Chosen {
        grain: None,
        flightforge_motor: motor.map(str::to_owned),
    }
}

#[test]
fn the_station_mode_picks_the_purpose() {
    assert_eq!(Purpose::for_mode(Mode::TestFire), Purpose::StaticFire);
    assert_eq!(
        Purpose::for_mode(Mode::IntegratedGroundTest),
        Purpose::StaticFire
    );
    for mode in [Mode::Normal, Mode::Hitl, Mode::Testing] {
        assert_eq!(Purpose::for_mode(mode), Purpose::Flight, "{mode:?}");
    }
    assert_eq!(Purpose::StaticFire.key(), "static_fire");
    assert_eq!(Purpose::Flight.key(), "flight");
}

#[test]
fn unset_the_default_for_the_purpose_is_used_and_said() {
    let offer = offer(Some("StandMotorX"), Some("FlyMotorY"));
    let s = setup_for_purpose(&offer, &chosen(None), None, Purpose::StaticFire);
    assert_eq!(s.refusal, None, "{s:?}");
    assert_eq!(s.motor.as_ref().unwrap().name, "StandMotorX");
    assert_eq!(s.motor_source.as_deref(), Some(MOTOR_FROM_DEFAULT));
    assert_eq!(s.motor_reason.as_deref(), Some("default for static fire"));
    assert_eq!(s.purpose.as_deref(), Some("static_fire"));
    // The motor file's grain default, with its plain label.
    assert_eq!(s.grain.as_deref(), Some("star-x"));
    assert_eq!(s.grain_label.as_deref(), Some("Star"));
    assert_eq!(s.grain_source.as_deref(), Some(GRAIN_FROM_MOTOR_FILE));

    let s = setup_for_purpose(&offer, &chosen(None), None, Purpose::Flight);
    assert_eq!(s.motor.as_ref().unwrap().name, "FlyMotorY");
    assert_eq!(s.motor_reason.as_deref(), Some("default for flight"));
    // Stamped into captures as before: the setup serializes with its source.
    let stamp = serde_json::to_value(&s).unwrap();
    assert_eq!(stamp["motor"]["name"], "FlyMotorY");
    assert_eq!(stamp["motor_source"], MOTOR_FROM_DEFAULT);
    assert_eq!(stamped(&json!({"motor_setup": stamp})), Some(s));
}

#[test]
fn a_set_value_always_wins_over_the_default() {
    let offer = offer(Some("StandMotorX"), Some("FlyMotorY"));
    let (m, source) = resolve_motor_for(&offer, Some("FlyMotorY"), Purpose::StaticFire).unwrap();
    assert_eq!(
        (m.file.name.as_str(), source),
        ("FlyMotorY", MOTOR_FROM_SETTING)
    );
    let s = setup_for_purpose(
        &offer,
        &chosen(Some("FlyMotorY")),
        None,
        Purpose::StaticFire,
    );
    assert_eq!(s.motor_source.as_deref(), Some(MOTOR_FROM_SETTING));
    assert!(s.motor_reason.unwrap().starts_with("set "));
    // A set value that is gone refuses; it does not fall back to the default.
    let why = resolve_motor_for(&offer, Some("GoneMotor"), Purpose::StaticFire).unwrap_err();
    assert!(why.contains("GoneMotor"), "{why}");
}

#[test]
fn without_a_default_several_motors_still_refuse() {
    let offer = offer(None, Some("FlyMotorY"));
    // Flight has a default, static fire has none: the plain refusal stays.
    let why = resolve_motor_for(&offer, None, Purpose::StaticFire).unwrap_err();
    assert!(
        why.starts_with("Choose the FlightForge motor in Settings"),
        "{why}"
    );
    assert!(
        why.contains("No station default is set for static fire"),
        "{why}"
    );
    let s = setup_for_purpose(&offer, &chosen(None), None, Purpose::StaticFire);
    assert_eq!(s.motor, None);
    assert_eq!(s.motor_source, None);
    assert!(s.refusal.is_some());
    // No grain is offered without a motor.
    assert!(
        settings::choices_for(&offer, &chosen(None), settings::GRAIN, Purpose::StaticFire)
            .is_empty()
    );
}

#[test]
fn a_default_naming_a_missing_or_broken_motor_refuses_instead_of_switching() {
    let mut offer = offer(Some("GoneMotor"), None);
    // Even with only one other usable motor, the default is not replaced.
    offer.motors.truncate(1);
    let why = resolve_motor_for(&offer, None, Purpose::StaticFire).unwrap_err();
    assert!(why.contains("GoneMotor"), "{why}");
    assert!(why.contains(DEFAULTS_FILE), "{why}");
    let mut offer = super::default_tests::offer(Some("StandMotorX"), None);
    offer.motors[0].problem = Some("motors/StandMotorX/case.yaml cannot be read".into());
    let why = resolve_motor_for(&offer, None, Purpose::StaticFire).unwrap_err();
    assert!(why.contains("case.yaml"), "{why}");
}

#[test]
fn the_built_in_model_ignores_the_defaults() {
    let mut offer = builtin::offer(None);
    if offer.motors.is_empty() {
        offer.unavailable = None;
        offer.motors = vec![motor(
            "hybrid.json",
            "built-in model",
            &["star-x"],
            "star-x",
        )];
    }
    offer.motor_defaults.static_fire = Some("StandMotorX".into());
    let (_, source) = resolve_motor_for(&offer, None, Purpose::StaticFire).unwrap();
    assert_eq!(source, MOTOR_FROM_ONLY);
}

#[test]
fn the_defaults_file_is_read_from_flightforges_data_folder() {
    let tmp = crate::recording_export::tests::TestDirectory::new();
    let cfg = Config {
        program: tmp.0.join("flightforge"),
        data_dir: tmp.0.clone(),
        timeout: Duration::from_secs(1),
    };
    assert_eq!(read_defaults(&cfg), MotorDefaults::default());
    let file = tmp.0.join(DEFAULTS_FILE);
    std::fs::write(&file, r#"{"static_fire": " StandMotorX ", "flight": ""}"#).unwrap();
    let d = read_defaults(&cfg);
    assert_eq!(d.static_fire.as_deref(), Some("StandMotorX"));
    assert_eq!(d.flight, None);
    assert_eq!(d.problem, None);
    // A misspelt key is a problem, never a silent default.
    std::fs::write(&file, r#"{"static-fire": "StandMotorX"}"#).unwrap();
    let d = read_defaults(&cfg);
    assert_eq!(d.static_fire, None);
    let problem = d.problem.unwrap();
    assert!(problem.contains(DEFAULTS_FILE), "{problem}");
    assert!(!problem.contains(&tmp.0.display().to_string()), "{problem}");
    std::fs::write(&file, "not json").unwrap();
    assert!(read_defaults(&cfg).problem.is_some());
    // With the problem, several motors refuse and say why.
    let mut o = offer(None, None);
    o.motor_defaults = read_defaults(&cfg);
    let why = resolve_motor_for(&o, None, Purpose::Flight).unwrap_err();
    assert!(why.contains(DEFAULTS_FILE), "{why}");
}

#[test]
fn the_card_marks_the_default_and_lists_the_motors_grains_with_plain_labels() {
    let tmp = crate::recording_export::tests::TestDirectory::new();
    settings::load(tmp.0.clone());
    let offer = offer(Some("StandMotorX"), Some("FlyMotorY"));
    let view = settings::view_for(&offer, None, Purpose::StaticFire);
    let list = view["settings"].as_array().unwrap();
    assert_eq!(list[0]["id"], settings::FLIGHTFORGE_MOTOR);
    assert_eq!(list[0]["value"], Value::Null);
    assert_eq!(list[0]["configured"], false);
    assert_eq!(list[0]["default"], "StandMotorX");
    assert_eq!(
        list[0]["options"][0]["label"],
        "StandMotorX (static fire, default for static fire)"
    );
    assert_eq!(list[0]["options"][1]["label"], "FlyMotorY (flight)");
    assert_eq!(list[1]["id"], settings::GRAIN);
    assert_eq!(list[1]["default"], "star-x");
    let options: Vec<(&str, &str)> = list[1]["options"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| (o["value"].as_str().unwrap(), o["label"].as_str().unwrap()))
        .collect();
    assert_eq!(
        options,
        [("star-x", "Star (default)"), ("cyl-x", "Cylindrical")]
    );
    assert_eq!(view["setup"]["motor"]["name"], "StandMotorX");
    assert_eq!(view["setup"]["motor_reason"], "default for static fire");
    assert_eq!(
        view["provider"]["motor_defaults"]["static_fire"],
        "StandMotorX"
    );
    // In flight mode the flight motor is the default.
    let view = settings::view_for(&offer, None, Purpose::Flight);
    assert_eq!(view["settings"][0]["default"], "FlyMotorY");
    assert_eq!(view["setup"]["motor"]["name"], "FlyMotorY");
}

#[test]
fn the_card_says_who_set_the_motor() {
    let tmp = crate::recording_export::tests::TestDirectory::new();
    settings::load(tmp.0.clone());
    let offer = offer(Some("StandMotorX"), None);
    let principal = crate::auth::AuthPrincipal {
        roles: vec![],
        username: Some("chief".into()),
        permissions: crate::auth::Permissions {
            view_data: true,
            send_commands: true,
            ..Default::default()
        },
        expires_at_ms: None,
        anonymous: false,
        session_type: Some("session".into()),
        command_access: Default::default(),
        calibration_access: Default::default(),
    };
    let body = json!({"expected_revision": 0, "values": {"flightforge_motor": "FlyMotorY"}});
    settings::update(&offer, &principal, body.to_string().as_bytes(), 5).unwrap();
    let view = settings::view_for(&offer, Some(&principal), Purpose::StaticFire);
    assert_eq!(view["setup"]["motor"]["name"], "FlyMotorY");
    assert_eq!(view["setup"]["motor_source"], MOTOR_FROM_SETTING);
    assert_eq!(view["setup"]["motor_reason"], "set by chief");
    assert_eq!(view["settings"][0]["configured"], true);
    assert_eq!(view["settings"][0]["default"], "StandMotorX");
}

/// The station's auth fixture: an administrator whose stored flags hold view
/// access only, and a view-only operator, each with a bearer session.
async fn auth_fixture() -> (
    crate::recording_export::tests::TestDirectory,
    std::sync::Arc<crate::state::AppState>,
) {
    let root = crate::recording_export::tests::TestDirectory::new();
    let state = crate::recording_export::tests::export_state(&root.0, true).await;
    std::fs::write(
        root.0.join("auth.json"),
        json!({"version": 1,
        "anonymous": {"view_data": true, "send_commands": false},
        "users": [
            {"username": "boss", "roles": ["admin"], "password": {"salt_b64": "", "hash_b64": ""},
             "permissions": {"view_data": true}},
            {"username": "watcher", "roles": [], "password": {"salt_b64": "", "hash_b64": ""},
             "permissions": {"view_data": true}}
        ]})
        .to_string(),
    )
    .unwrap();
    for (token, name, send) in [("boss-token", "boss", 0), ("watcher-token", "watcher", 0)] {
        sqlx::query("INSERT INTO auth_sessions(token,username,session_type,can_view_data,can_send_commands,created_at_ms,expires_at_ms) VALUES(?,?,'session',1,?,0,9999999999999)")
            .bind(crate::auth::session_row_key(&token)).bind(name).bind(send).execute(&state.auth_db).await.unwrap();
    }
    (root, state)
}

async fn card_for(state: &std::sync::Arc<crate::state::AppState>, token: Option<&str>) -> Value {
    let mut headers = axum::http::HeaderMap::new();
    if let Some(token) = token {
        headers.insert(
            axum::http::header::AUTHORIZATION,
            format!("Bearer {token}").parse().unwrap(),
        );
    }
    let principal =
        crate::web::authorize_headers(state, &headers, crate::auth::Permission::ViewData)
            .await
            .unwrap_or_else(|_| panic!("{token:?} may view"));
    settings::view_for(
        &offer(Some("StandMotorX"), None),
        Some(&principal),
        Purpose::StaticFire,
    )
}

#[tokio::test]
async fn an_admin_session_may_edit_the_card_and_a_view_only_one_says_why_not() {
    let (_root, state) = auth_fixture().await;
    let tmp = crate::recording_export::tests::TestDirectory::new();
    settings::load(tmp.0.clone());
    // The administrator's session row and stored flags lack send_commands: the role grants it.
    let card = card_for(&state, Some("boss-token")).await;
    for s in card["settings"].as_array().unwrap() {
        assert_eq!(s["editable"], true, "{s}");
        assert_eq!(s["edit_reason"], Value::Null, "{s}");
    }
    let card = card_for(&state, Some("watcher-token")).await;
    for s in card["settings"].as_array().unwrap() {
        assert_eq!(s["editable"], false, "{s}");
        assert!(
            s["edit_reason"]
                .as_str()
                .unwrap()
                .contains("command permission"),
            "{s}"
        );
    }
    // No Authorization header: the anonymous viewer, told to sign in.
    let card = card_for(&state, None).await;
    let s = &card["settings"][0];
    assert_eq!(s["editable"], false, "{s}");
    assert!(
        s["edit_reason"].as_str().unwrap().starts_with("Sign in"),
        "{s}"
    );
}
