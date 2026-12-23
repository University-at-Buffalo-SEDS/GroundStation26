//! The motor provider with a fake FlightForge program (a shell script with
//! invented answers: no motor data, CEA table or fire result is in them).
use super::settings::{self, Chosen};
use super::*;
use crate::auth::{AuthPrincipal, CalibrationAccess, CommandAccess, Permissions};
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::AtomicBool;

const DESCRIBE: &str = r#"{"api":"flightforge.station","version":1,"minor":0,"ok":true,"op":"describe","program":{"name":"flightforge","version":"9.9.9"},"motors":[{"name":"MOTOR","use":"static fire","identity":{"sha256":"SHA"},"grains":[{"name":"star","label":"Star"},{"name":"round"}],"grain_default":null,"problem":null},{"name":"Broken","use":null,"identity":null,"grains":[],"grain_default":null,"problem":"motors/Broken/motor.json is not JSON."}],"problem":null}"#;
const PREDICT: &str = r#"{"api":"flightforge.station","version":1,"minor":0,"ok":true,"op":"predict_burn","program":{"name":"flightforge","version":"9.9.9"},"motor":{"name":"MOTOR","use":"static fire","identity":{"sha256":"SHA"}},"grain":"GRAIN","inputs":{},"summary":{"impulse_ns":1234.5,"burn_time_s":2.5,"peak_thrust_n":900.0,"termination":"fuel_burnout"},"liquid_burn_s":1.5,"vapor_burn_s":1.0,"transition_s":1.5,"curve":[[0.0,0.0],[0.05,500.0],[0.1,900.0]],"tank_curve":[[0.0,700.0]],"chamber_curve":[[0.0,300.0]]}"#;

/// A fake FlightForge's folder, removed when the test ends.
struct Fake {
    cfg: Config,
    dir: std::path::PathBuf,
}

impl std::ops::Deref for Fake {
    type Target = Config;
    fn deref(&self) -> &Config {
        &self.cfg
    }
}

impl std::ops::DerefMut for Fake {
    fn deref_mut(&mut self) -> &mut Config {
        &mut self.cfg
    }
}

impl Drop for Fake {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// A folder with a fake FlightForge whose answers are `describe` and `predict`
/// (the grain the station asked for replaces GRAIN); it logs each request.
fn fake(name: &str, motor: &str, body: &str) -> Fake {
    let dir =
        std::env::temp_dir().join(format!("gs-fake-flightforge-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("data")).unwrap();
    let program = dir.join("flightforge");
    std::fs::write(&program, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(dir.join("describe.json"), DESCRIBE.replace("MOTOR", motor)).unwrap();
    std::fs::write(dir.join("predict.json"), PREDICT.replace("MOTOR", motor)).unwrap();
    Fake {
        cfg: Config {
            program,
            data_dir: dir.join("data"),
            timeout: Duration::from_secs(5),
        },
        dir,
    }
}

/// The usual fake: reads the request, answers by its op.
fn answering(name: &str, motor: &str) -> Fake {
    fake(
        name,
        motor,
        r#"d=$(dirname "$0"); req=$(cat); printf '%s\n' "$req" >> "$d/requests.log"
[ "$1 $2" = "station --data" ] || exit 9
case "$req" in
  *'"describe"'*) cat "$d/describe.json" ;;
  *'"predict_burn"'*) g=$(printf '%s' "$req" | sed 's/.*"grain":"\([^"]*\)".*/\1/'); sed "s/GRAIN/$g/" "$d/predict.json" ;;
esac"#,
    )
}

fn requests(cfg: &Config) -> String {
    std::fs::read_to_string(cfg.program.parent().unwrap().join("requests.log")).unwrap_or_default()
}

fn query() -> BurnQuery {
    BurnQuery {
        fill_kg: 6.5,
        tank_c: 18.0,
        supercharge_psig: 0.0,
        ambient_pa: 99_000.0,
        record_grain: None,
    }
}

fn chosen(grain: Option<&str>, motor: Option<&str>) -> Chosen {
    Chosen {
        grain: grain.map(str::to_owned),
        flightforge_motor: motor.map(str::to_owned),
    }
}

#[test]
fn without_the_program_the_built_in_model_is_offered_and_nothing_mentions_flightforge() {
    let cfg = Config {
        program: "/nonexistent/flightforge".into(),
        data_dir: "/nonexistent".into(),
        timeout: Duration::from_secs(1),
    };
    let offer = check(&cfg);
    assert_eq!(offer.provider, BUILT_IN);
    assert_eq!(offer.label, "Built-in model");
    // Not installed is not a fault: no reason, warning or status to show.
    assert_eq!(offer.inactive_reason, None);
    let body = simulator_body(&offer);
    assert_eq!(body["provider"], "station");
    assert_eq!(body["motor_provider"]["provider"], "built-in");
    assert_eq!(body["motor_provider"]["label"], "Built-in model");
    assert!(body["inactive_reason"].is_null(), "{body}");
    assert!(body["motor_provider"]["reason"].is_null(), "{body}");
    let view = settings::view(&offer, None);
    assert!(view["provider"]["inactive_reason"].is_null(), "{view}");
    assert_eq!(body["label"], "Simulator");
    assert!(body["model"]["reason"].is_null(), "{body}");
    for text in [body.to_string(), view.to_string()] {
        assert!(!text.contains("FlightForge"), "{text}");
        assert!(!text.contains("/nonexistent"), "{text}");
    }
    // A prediction's provider label names the built-in model, nothing else.
    let setup = setup_for(&offer, &settings::Chosen::default(), None);
    assert_eq!(setup.provider_label, "Built-in model");
    assert!(
        !serde_json::to_string(&setup)
            .unwrap()
            .contains("FlightForge"),
        "{setup:?}"
    );
}

#[test]
fn a_motor_file_is_served_with_a_short_hash_that_is_not_read_back() {
    let file = MotorFile {
        name: "m.json".into(),
        sha256: Some("0123456789abcdef0123".into()),
        derived_from: None,
    };
    let v = serde_json::to_value(&file).unwrap();
    assert_eq!(v["sha256"], "0123456789abcdef0123");
    assert_eq!(v["sha256_short"], "0123456789ab");
    assert_eq!(serde_json::from_value::<MotorFile>(v).unwrap(), file);
    let none = serde_json::to_value(MotorFile::default()).unwrap();
    assert!(none["sha256_short"].is_null(), "{none}");
}

#[test]
fn the_built_in_file_names_the_motor_file_it_was_written_from() {
    // Synthetic spec and hash.
    let spec =
        json!({"motor_file": {"name": "MadeUpMotor", "identity_sha256": "fedcba9876543210ff"}});
    let from = builtin::derived_from(&spec).unwrap();
    assert_eq!(from.name, "MadeUpMotor");
    let file = MotorFile {
        name: "hybrid_motor.json".into(),
        sha256: None,
        derived_from: Some(Box::new(from)),
    };
    let v = serde_json::to_value(&file).unwrap();
    assert_eq!(v["derived_from"]["name"], "MadeUpMotor");
    assert_eq!(v["derived_from"]["sha256_short"], "fedcba987654");
    assert!(v["derived_from"].get("derived_from").is_none(), "{v}");
    assert_eq!(serde_json::from_value::<MotorFile>(v).unwrap(), file);
    // A spec without one names none, and the field is left out.
    assert!(builtin::derived_from(&json!({})).is_none());
    let plain = serde_json::to_value(MotorFile::default()).unwrap();
    assert!(plain.get("derived_from").is_none(), "{plain}");
}

#[test]
fn the_built_in_grains_carry_the_motor_files_labels() {
    // Synthetic spec: a grain's `label` is its plain name; blank or missing labels are left out.
    let spec = json!({"grains": {
        "made_up_star": {"label": "Star"},
        "made_up_round": {"label": " "},
        "made_up_other": {},
    }});
    let labels = builtin::grain_labels(&spec);
    assert_eq!(labels.len(), 1, "{labels:?}");
    assert_eq!(labels["made_up_star"], "Star");
}

#[test]
fn flightforge_is_offered_with_its_motors_and_grains() {
    let cfg = answering("describe", "DescribeMotor");
    let offer = check(&cfg);
    assert_eq!(offer.provider, FLIGHTFORGE, "{offer:?}");
    assert_eq!(offer.label, "FlightForge 9.9.9");
    assert_eq!(offer.api_version, Some(1));
    assert_eq!(offer.motors.len(), 2);
    let m = &offer.motors[0];
    assert_eq!(m.file.name, "DescribeMotor");
    assert_eq!(m.file.sha256.as_deref(), Some("SHA"));
    assert_eq!(m.grains, ["star", "round"]);
    // The plain name FlightForge gives a grain; one without is shown by its id.
    assert_eq!(m.grain_label("star"), "Star");
    assert_eq!(m.grain_label("round"), "round");
    assert_eq!(m.grain_default, None);
    assert!(offer.motors[1].problem.is_some());
    assert!(requests(&cfg).contains(r#""api":"flightforge.station""#));
}

#[test]
fn a_prediction_carries_provider_motor_file_and_grain() {
    let cfg = answering("predict", "PredictMotor");
    let offer = check(&cfg);
    let p = predict_with(
        &cfg,
        &offer,
        &chosen(Some("star"), Some("PredictMotor")),
        &query(),
        None,
    )
    .unwrap();
    assert_eq!(p.provider.as_deref(), Some(FLIGHTFORGE));
    assert_eq!(p.provider_label.as_deref(), Some("FlightForge 9.9.9"));
    assert_eq!(p.grain, "star");
    assert_eq!(p.grain_source.as_deref(), Some(GRAIN_FROM_SETTING));
    let file = p.motor_file.as_ref().unwrap();
    assert_eq!(
        (file.name.as_str(), file.sha256.as_deref()),
        ("PredictMotor", Some("SHA"))
    );
    assert_eq!(p.impulse_ns, 1234.5);
    assert_eq!(p.curve.len(), 3);
    assert_eq!(p.liquid_burn_s, Some(1.5));
    let log = requests(&cfg);
    assert!(log.contains(r#""grain":"star""#) && log.contains(r#""motor":"PredictMotor""#));
    assert!(log.contains(r#""fill_kg":6.5"#), "{log}");

    // A saved fire's own grain beats the setting.
    let mut q = query();
    q.record_grain = Some("round".into());
    let p = predict_with(
        &cfg,
        &offer,
        &chosen(Some("star"), Some("PredictMotor")),
        &q,
        None,
    )
    .unwrap();
    assert_eq!(
        (p.grain.as_str(), p.grain_source.as_deref()),
        ("round", Some(GRAIN_FROM_RECORD))
    );
}

#[test]
fn no_grain_and_no_default_refuses_instead_of_guessing() {
    let cfg = answering("nograin", "NoGrainMotor");
    let offer = check(&cfg);
    let why = predict_with(
        &cfg,
        &offer,
        &chosen(None, Some("NoGrainMotor")),
        &query(),
        None,
    )
    .unwrap_err();
    assert!(
        why.starts_with("No grain: the motor file NoGrainMotor has no grain default"),
        "{why}"
    );
    assert!(why.contains("star, round"), "{why}");
    let why = predict_with(
        &cfg,
        &offer,
        &chosen(Some("cylinder"), Some("NoGrainMotor")),
        &query(),
        None,
    )
    .unwrap_err();
    assert!(
        why.contains("Motor grain setting cylinder is not defined"),
        "{why}"
    );
    // Nothing was run for a refused prediction.
    assert!(!requests(&cfg).contains("predict_burn"));
}

/// The motor a prediction uses, for the station mode in force now.
fn resolve_motor<'a>(offer: &'a Offer, setting: Option<&str>) -> Result<&'a OfferedMotor, String> {
    resolve_motor_for(offer, setting, Purpose::now()).map(|(m, _)| m)
}

#[test]
fn several_motors_need_the_motor_setting_and_a_broken_one_says_why() {
    let cfg = answering("motors", "MotorsMotor");
    let mut offer = check(&cfg);
    // Broken is not usable, so the one usable motor is chosen without the setting.
    assert_eq!(
        resolve_motor(&offer, None).unwrap().file.name,
        "MotorsMotor"
    );
    let why = resolve_motor(&offer, Some("Broken")).unwrap_err();
    assert!(why.contains("is not JSON"), "{why}");
    offer.motors[1].problem = None;
    let why = resolve_motor(&offer, None).unwrap_err();
    assert!(why.contains("Choose the FlightForge motor"), "{why}");
    let why = resolve_motor(&offer, Some("Other")).unwrap_err();
    assert!(why.contains("not in FlightForge's data folder"), "{why}");
}

#[test]
fn grain_resolution_order_is_record_setting_file_default() {
    let m = OfferedMotor {
        file: MotorFile {
            name: "m.json".into(),
            sha256: None,
            derived_from: None,
        },
        grains: vec!["a".into(), "b".into()],
        grain_default: Some("a".into()),
        ..OfferedMotor::default()
    };
    assert_eq!(
        resolve_grain(&m, None, None).unwrap(),
        ("a".into(), GRAIN_FROM_MOTOR_FILE)
    );
    assert_eq!(
        resolve_grain(&m, None, Some("b")).unwrap(),
        ("b".into(), GRAIN_FROM_SETTING)
    );
    assert_eq!(
        resolve_grain(&m, Some("b"), Some("a")).unwrap(),
        ("b".into(), GRAIN_FROM_RECORD)
    );
    assert!(
        resolve_grain(&m, Some("z"), None)
            .unwrap_err()
            .contains("record's grain z")
    );
    let no_default = OfferedMotor {
        grain_default: None,
        ..m
    };
    assert!(
        resolve_grain(&no_default, None, None)
            .unwrap_err()
            .starts_with("No grain")
    );
}

#[test]
fn refusals_and_broken_answers_are_errors_that_name_the_program() {
    let cases = [
        (
            "refused",
            r#"cat >/dev/null; echo '{"api":"flightforge.station","version":1,"ok":false,"error":{"code":"input","message":"oxidizer_mass_kg must be from 1 to 50, not 0.5."}}'"#,
            "FlightForge refused (input): oxidizer_mass_kg must be",
        ),
        (
            "notjson",
            "cat >/dev/null; echo hello",
            "gave an answer that is not JSON",
        ),
        (
            "version",
            r#"cat >/dev/null; echo '{"api":"flightforge.station","version":2,"ok":true}'"#,
            "speaks station API version 2; this station needs 1",
        ),
        (
            "status",
            "cat >/dev/null; exit 3",
            "ended with exit status: 3 without an answer",
        ),
        (
            "otherapi",
            r#"cat >/dev/null; echo '{"api":"other","version":1,"ok":true}'"#,
            "does not speak the station API",
        ),
    ];
    for (name, body, want) in cases {
        let cfg = fake(name, "X", body);
        let why = flightforge::call(&cfg, &json!({}), cfg.timeout, None).unwrap_err();
        assert!(why.contains(want), "{name}: {why}");
        if name != "refused" {
            assert!(why.contains("FlightForge (flightforge)"), "{name}: {why}");
        }
        // Errors name the program by its file name, never its absolute path.
        assert!(
            !why.contains(&cfg.dir.display().to_string()),
            "{name}: {why}"
        );
    }
    // A FlightForge of another major: refused at the station's check, the built-in model with the reason.
    let other_major = check(&fake(
        "major-offer",
        "X",
        r#"cat >/dev/null; echo '{"api":"flightforge.station","version":2,"minor":0,"ok":true,"program":{"version":"2.0.0"},"motors":[]}'"#,
    ));
    assert_eq!(other_major.provider, BUILT_IN);
    let why = other_major.inactive_reason.unwrap();
    assert!(
        why.starts_with("FlightForge is installed but not usable")
            && why.contains("speaks station API version 2; this station needs 1"),
        "{why}"
    );
    // FlightForge installed but not answering: the built-in model, with the reason.
    let offer = check(&fake("broken-offer", "X", "cat >/dev/null; echo hello"));
    assert_eq!(offer.provider, BUILT_IN);
    // Its one status is the provider's own reason, never an alert.
    let reason = offer.inactive_reason.clone().unwrap();
    assert!(
        reason.starts_with("FlightForge is installed but not usable"),
        "{reason}"
    );
    let body = simulator_body(&offer);
    assert_eq!(body["motor_provider"]["reason"], reason.as_str());
    assert!(body["inactive_reason"].is_null(), "{body}");
}

#[test]
fn a_late_run_is_killed_at_the_timeout() {
    let mut cfg = fake("slow", "X", "cat >/dev/null; sleep 30; echo late");
    cfg.timeout = Duration::from_millis(500);
    let started = Instant::now();
    let why = flightforge::call(&cfg, &json!({}), cfg.timeout, None).unwrap_err();
    assert!(why.contains("did not answer within"), "{why}");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );
}

#[test]
fn a_cancelled_run_is_killed_at_once() {
    let cfg = fake("cancel", "X", "cat >/dev/null; sleep 30; echo late");
    let cancel = std::sync::Arc::new(AtomicBool::new(false));
    let flag = cancel.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        flag.store(true, std::sync::atomic::Ordering::Relaxed);
    });
    let started = Instant::now();
    let why = flightforge::call(&cfg, &json!({}), cfg.timeout, Some(&cancel)).unwrap_err();
    assert_eq!(why, "the run was cancelled");
    assert!(started.elapsed() < Duration::from_secs(3));
}

#[test]
fn an_answer_over_the_limit_is_refused() {
    let cfg = fake(
        "huge",
        "X",
        "cat >/dev/null; head -c 9000000 /dev/zero | tr '\\0' 'x'",
    );
    let why = flightforge::call(&cfg, &json!({}), cfg.timeout, None).unwrap_err();
    assert!(why.contains("more than 8 MiB"), "{why}");
}

#[test]
fn a_mismatch_with_the_stamped_setup_is_named() {
    let stamped = Setup {
        provider: FLIGHTFORGE.into(),
        provider_label: "FlightForge 9.9.9".into(),
        motor: Some(MotorFile {
            name: "M".into(),
            sha256: Some("aaaaaaaaaaaaaaaa".into()),
            derived_from: None,
        }),
        grain: Some("star".into()),
        ..Setup::default()
    };
    let mut p = Predicted {
        grain: "star".into(),
        provider: Some(FLIGHTFORGE.into()),
        motor_file: stamped.motor.clone(),
        ..Predicted::default()
    };
    assert_eq!(mismatch(&stamped, &p), None);
    p.grain = "round".into();
    p.motor_file.as_mut().unwrap().sha256 = Some("bbbbbbbbbbbbbbbb".into());
    let why = mismatch(&stamped, &p).unwrap();
    assert!(
        why.contains("grain star at the capture, round for the prediction"),
        "{why}"
    );
    assert!(why.contains("changed since the capture"), "{why}");
    p.provider = Some(BUILT_IN.into());
    assert!(
        mismatch(&stamped, &p)
            .unwrap()
            .contains("provider FlightForge 9.9.9 at the capture")
    );
}

#[test]
fn the_stamp_reads_back_from_capture_details() {
    let setup = Setup {
        provider: BUILT_IN.into(),
        grain: Some("star".into()),
        ..Setup::default()
    };
    let details = json!({"sequence": 1, "motor_setup": setup});
    assert_eq!(stamped(&details), Some(setup));
    assert_eq!(stamped(&json!({"sequence": 1})), None);
}

#[test]
fn newer_live_conditions_cancel_the_run_going() {
    let live = live::Live::default();
    let (tx, rx) = std::sync::mpsc::channel();
    let first_tx = tx.clone();
    live.request_with(query(), 1, move |_, cancel| {
        while !cancel.load(std::sync::atomic::Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(5));
        }
        first_tx.send("first cancelled").unwrap();
        Err("cancelled".into())
    });
    let mut q = query();
    q.fill_kg = 7.0;
    live.request_with(q, 2, move |_, _| {
        tx.send("second ran").unwrap();
        Ok(Predicted {
            grain: "star".into(),
            ..Predicted::default()
        })
    });
    let mut seen = vec![
        rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        rx.recv_timeout(Duration::from_secs(5)).unwrap(),
    ];
    seen.sort_unstable();
    assert_eq!(seen, ["first cancelled", "second ran"]);
    let deadline = Instant::now() + Duration::from_secs(5);
    while live.latest().computing && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    let burn = live.latest();
    assert_eq!(burn.predicted.unwrap().grain, "star");
    assert_eq!(burn.computed_ms, Some(2));
    assert!(burn.key.unwrap().starts_with("7.000|"));
}

#[test]
fn the_same_conditions_with_another_setup_are_computed_again() {
    let live = live::Live::default();
    let wait = |live: &live::Live| {
        let deadline = Instant::now() + Duration::from_secs(5);
        while (live.latest().computing || live.latest().computed_ms.is_none())
            && Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    let burn = |grain: &'static str| {
        move |_: &BurnQuery, _: &AtomicBool| {
            Ok(Predicted {
                grain: grain.into(),
                ..Predicted::default()
            })
        }
    };
    live.request_for(query(), "grain star", 1, burn("star"));
    wait(&live);
    assert_eq!(live.latest().predicted.unwrap().grain, "star");
    // The same conditions and setup: nothing runs.
    let ran = std::sync::Arc::new(AtomicBool::new(false));
    let flag = ran.clone();
    live.request_for(query(), "grain star", 2, move |_, _| {
        flag.store(true, std::sync::atomic::Ordering::Relaxed);
        Err("ran again".into())
    });
    assert!(!live.latest().computing);
    // Another grain chosen: computed again.
    live.request_for(query(), "grain round", 3, burn("round"));
    let deadline = Instant::now() + Duration::from_secs(5);
    while live.latest().computed_ms != Some(3) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(live.latest().predicted.unwrap().grain, "round");
    assert!(!ran.load(std::sync::atomic::Ordering::Relaxed));
}

fn principal(send_commands: bool) -> AuthPrincipal {
    AuthPrincipal {
        roles: vec![],
        username: Some("operator".into()),
        permissions: Permissions {
            view_data: true,
            send_commands,
            ..Permissions::default()
        },
        expires_at_ms: None,
        anonymous: false,
        session_type: Some("session".into()),
        command_access: CommandAccess::default(),
        calibration_access: CalibrationAccess::default(),
    }
}

fn ff_offer() -> Offer {
    let mut offer = builtin::offer(None);
    offer.provider = FLIGHTFORGE;
    offer.label = "FlightForge 9.9.9".into();
    offer.unavailable = None;
    offer.motors = vec![
        OfferedMotor {
            file: MotorFile {
                name: "A".into(),
                sha256: Some("s".into()),
                derived_from: None,
            },
            grains: vec!["star".into(), "round".into()],
            grain_labels: [("star".to_owned(), "Star".to_owned())].into(),
            grain_default: Some("round".into()),
            ..OfferedMotor::default()
        },
        OfferedMotor {
            file: MotorFile {
                name: "B".into(),
                sha256: None,
                derived_from: None,
            },
            problem: Some("motors/B/case.yaml cannot be read".into()),
            ..OfferedMotor::default()
        },
    ];
    offer
}

#[test]
fn the_settings_list_offers_the_motor_files_grains_as_selects() {
    let tmp = crate::recording_export::tests::TestDirectory::new();
    let dir = tmp.0.clone();
    settings::load(dir.clone());
    let offer = ff_offer();
    let view = settings::view(&offer, Some(&principal(true)));
    assert_eq!(view["provider"]["id"], FLIGHTFORGE);
    let list = view["settings"].as_array().unwrap();
    assert_eq!(list[0]["id"], settings::FLIGHTFORGE_MOTOR);
    assert_eq!(list[0]["type"], "select");
    assert_eq!(list[0]["options"][1]["disabled"], true);
    assert_eq!(
        list[0]["options"][1]["reason"],
        "motors/B/case.yaml cannot be read"
    );
    // B is broken, so A is the motor and its grains are offered.
    assert_eq!(list[1]["id"], settings::GRAIN);
    // The id is the stored value, the label the motor file's plain name (else the id) with
    // "(default)" on the default, and `is_default` marks the motor file's default.
    assert_eq!(list[1]["options"][0]["value"], "star");
    assert_eq!(list[1]["options"][0]["label"], "Star");
    assert_eq!(list[1]["options"][0]["is_default"], false);
    assert_eq!(list[1]["options"][1]["value"], "round");
    assert_eq!(list[1]["options"][1]["label"], "round (default)");
    assert_eq!(list[1]["options"][1]["is_default"], true);
    // No station default motor is set, so no motor option is the default.
    assert_eq!(list[0]["options"][0]["is_default"], false);
    assert_eq!(view["setup"]["grain"], "round");
    assert_eq!(view["setup"]["grain_source"], GRAIN_FROM_MOTOR_FILE);

    let body = |rev: u64, v: Value| json!({"expected_revision": rev, "values": v}).to_string();
    let put = |p: &AuthPrincipal, b: String| settings::update(&offer, p, b.as_bytes(), 5);
    let err = put(&principal(false), body(0, json!({"motor_grain": "star"}))).unwrap_err();
    assert_eq!(err.0, StatusCode::FORBIDDEN);
    let err = put(
        &principal(true),
        body(0, json!({"motor_grain": "cylinder"})),
    )
    .unwrap_err();
    assert_eq!(err.0, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(err.1.contains("choose one of: star, round"), "{}", err.1);
    let err = put(&principal(true), body(0, json!({"flightforge_motor": "B"}))).unwrap_err();
    assert_eq!(err.0, StatusCode::UNPROCESSABLE_ENTITY);
    let err = put(&principal(true), body(0, json!({"other": "x"}))).unwrap_err();
    assert_eq!(err.0, StatusCode::BAD_REQUEST);
    let entries = put(
        &principal(true),
        body(0, json!({"motor_grain": "star", "flightforge_motor": "A"})),
    )
    .unwrap();
    assert_eq!(entries.len(), 2);
    assert_eq!(settings::chosen(), chosen(Some("star"), Some("A")));
    let err = put(&principal(true), body(0, json!({"motor_grain": null}))).unwrap_err();
    assert_eq!(err.0, StatusCode::CONFLICT);
    // Saved beside the station database, and read again at start.
    let saved: Value =
        serde_json::from_slice(&std::fs::read(dir.join("motor_prediction_settings.json")).unwrap())
            .unwrap();
    assert_eq!(saved["chosen"]["grain"], "star");
    assert_eq!(saved["audit"][0]["by"], "operator");
    settings::load(dir.clone());
    assert_eq!(settings::chosen().grain.as_deref(), Some("star"));
    let view = settings::view(&offer, Some(&principal(false)));
    assert_eq!(view["settings"][1]["editable"], false);
    assert_eq!(view["setup"]["grain_source"], GRAIN_FROM_SETTING);
    // The built-in provider lists the grain only.
    let builtin = builtin::offer(None);
    let ids: Vec<&str> = settings::ids(&builtin);
    assert_eq!(ids, [settings::GRAIN]);
}

use axum::http::StatusCode;

#[test]
fn the_sidebar_shows_the_simulator_until_the_station_serves_flightforge_pages() {
    let offer = check(&answering("sidebar", "SidebarMotor"));
    assert_eq!(offer.provider, FLIGHTFORGE, "{offer:?}");
    let body = simulator_body(&offer);
    // FlightForge predicts the burns, but its own pages need the worker API.
    assert_eq!(body["provider"], "station", "{body}");
    // One entry, FlightForge when its burn runs the page; the page's title names both.
    assert_eq!(body["label"], "FlightForge");
    assert_eq!(body["title"], "Simulator · FlightForge");
    assert!(
        body["inactive_reason"]
            .as_str()
            .unwrap()
            .contains("does not serve FlightForge's own pages"),
        "{body}"
    );
    assert_eq!(
        body["capabilities"],
        json!(["predict_burn", "simulator_runs"])
    );
    assert_eq!(body["model"]["provider"], "flightforge");
    assert_eq!(body["model"]["label"], "FlightForge 9.9.9");
    assert!(body["model"]["reason"].is_null(), "{body}");
    assert!(!capabilities(&offer).contains(&PAGES_CAPABILITY));
    let motor = &body["motor_provider"];
    assert_eq!(motor["provider"], "flightforge");
    assert_eq!(motor["label"], "FlightForge 9.9.9");
    let reason = motor["reason"].as_str().unwrap();
    assert!(reason.contains("the Simulator page's runs"), "{reason}");
    assert!(!reason.contains("is not used"), "{reason}");
}

#[test]
fn the_offer_names_the_installed_flightforge_commit() {
    let fake = answering("commit", "CommitMotor");
    // Without a commit anywhere: unknown.
    assert_eq!(check(&fake).program_commit, None);
    // The installer's manifest beside the program.
    std::fs::write(
        fake.data_dir.join(INSTALLED_MANIFEST),
        r#"{"commit": "0123456789abcdef0123", "target": "x"}"#,
    )
    .unwrap();
    assert_eq!(check(&fake).program_commit.as_deref(), Some("0123456789ab"));
    assert_eq!(check(&fake).program_release, None, "a commit asked for");
    // The release the installer recorded, beside the commit.
    std::fs::write(
        fake.data_dir.join(INSTALLED_MANIFEST),
        r#"{"commit": "0123456789abcdef0123", "tag": "v1.4.0", "target": "x"}"#,
    )
    .unwrap();
    let offer = check(&fake);
    assert_eq!(offer.program_release.as_deref(), Some("v1.4.0"));
    let body = simulator_body(&offer);
    assert_eq!(body["model"]["program_release"], "v1.4.0");
    assert_eq!(body["motor_provider"]["program_release"], "v1.4.0");
    // The motor-prediction card names the same release and commit.
    let card = settings::view(&offer, None);
    assert_eq!(card["provider"]["program_release"], "v1.4.0", "{card}");
    assert_eq!(card["provider"]["program_commit"], "0123456789ab", "{card}");
    for (tag, want) in [
        ("v1.10.0-rc.1", Some("v1.10.0-rc.1")),
        ("dev", None),
        ("v1.4", None),
        ("v1.4.0-", None),
        ("v1.4.0 <b>", None),
    ] {
        assert_eq!(release_tag(tag).as_deref(), want, "{tag}");
    }
    // FlightForge's own answer wins when it names one.
    let dir = fake.program.parent().unwrap().to_path_buf();
    let describe = std::fs::read_to_string(dir.join("describe.json")).unwrap();
    std::fs::write(
        dir.join("describe.json"),
        describe.replace(
            r#""version":"9.9.9"}"#,
            r#""version":"9.9.9","commit":"fedcba987654"}"#,
        ),
    )
    .unwrap();
    let offer = check(&fake);
    assert_eq!(offer.program_commit.as_deref(), Some("fedcba987654"));
    assert_eq!(
        simulator_body(&offer)["model"]["program_commit"],
        "fedcba987654"
    );
    // Anything else is no commit.
    assert_eq!(short_commit("not a commit"), None);
    assert_eq!(short_commit("abc"), None);
}

#[test]
fn a_failed_run_is_not_retried_at_every_recompute() {
    let cfg = fake(
        "backoff",
        "BackoffMotor",
        r#"d=$(dirname "$0"); req=$(cat); printf '%s\n' "$req" >> "$d/requests.log"
case "$req" in
  *'"describe"'*) cat "$d/describe.json" ;;
  *) exit 3 ;;
esac"#,
    );
    let offer = check(&cfg);
    let runs = || requests(&cfg).matches("predict_burn").count();
    let choice = chosen(Some("star"), Some("BackoffMotor"));
    let first = predict_with(&cfg, &offer, &choice, &query(), None).unwrap_err();
    assert!(first.contains("without an answer"), "{first}");
    assert_eq!(runs(), 1);
    // The same conditions, and other conditions too: a crash is the program's.
    let again = predict_with(&cfg, &offer, &choice, &query(), None).unwrap_err();
    assert_eq!(again, first);
    let mut other = query();
    other.fill_kg = 7.25;
    predict_with(&cfg, &offer, &choice, &other, None).unwrap_err();
    assert_eq!(runs(), 1, "{}", requests(&cfg));
    assert_eq!(backoff(1), FAILURE_BACKOFF);
    assert_eq!(backoff(2), FAILURE_BACKOFF * 2);
    assert_eq!(backoff(40), FAILURE_BACKOFF_MAX);
}

#[test]
fn refusals_never_quote_the_motor_or_the_data_folder() {
    let body = |code: &str, message: &str| {
        format!(
            r#"cat >/dev/null; echo '{{"api":"flightforge.station","version":1,"ok":false,"error":{{"code":"{code}","message":"{message}"}}}}'"#
        )
    };
    let cfg = fake(
        "opaque",
        "X",
        &body(
            "motor_unreadable",
            "--matrix-model: not SECRET_OPTION_VALUE",
        ),
    );
    let why = flightforge::call(&cfg, &json!({}), cfg.timeout, None).unwrap_err();
    assert!(
        why.starts_with("FlightForge refused (motor_unreadable)"),
        "{why}"
    );
    assert!(!why.contains("SECRET_OPTION_VALUE"), "{why}");
    let cfg = fake("model", "X", &body("model", "SECRET_OPTION_VALUE broke"));
    let why = flightforge::call(&cfg, &json!({}), cfg.timeout, None).unwrap_err();
    assert!(!why.contains("SECRET_OPTION_VALUE"), "{why}");
    // A refusal of the request is passed on, without the data folder's path.
    let mut cfg = fake("unknown", "X", "");
    let data = cfg.data_dir.display().to_string();
    let program = body(
        "unknown_motor",
        &format!("There is no motor Y in {data}/motors."),
    );
    std::fs::write(&cfg.program, format!("#!/bin/sh\n{program}\n")).unwrap();
    cfg.timeout = Duration::from_secs(5);
    let why = flightforge::call(&cfg, &json!({}), cfg.timeout, None).unwrap_err();
    assert_eq!(
        why,
        "FlightForge refused (unknown_motor): There is no motor Y in motors."
    );
}

#[test]
fn an_output_held_open_after_exit_is_bounded_and_killed() {
    let mut cfg = fake(
        "held",
        "X",
        r#"cat >/dev/null; sleep 30 & echo '{"api":"flightforge.station","version":1,"ok":true}'"#,
    );
    cfg.timeout = Duration::from_millis(500);
    let started = Instant::now();
    let why = flightforge::call(&cfg, &json!({}), cfg.timeout, None).unwrap_err();
    assert!(why.contains("output stayed open"), "{why}");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );
}
