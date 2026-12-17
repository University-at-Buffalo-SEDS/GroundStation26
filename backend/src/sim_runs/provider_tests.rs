//! Simulator runs on the station's motor provider, with a fake provider
//! (invented curves: no motor file, CEA table or fire result is in them).
use super::*;
use crate::burn_report::Predicted;
use crate::contract_fixtures::station;
use crate::motor_provider::{self as mp, BurnQuery, MotorFile, Offer, OfferedMotor};
use std::sync::Mutex;

/// A FlightForge offer with one invented motor (both grains, so the
/// station's saved grain setting, whatever another test left, resolves).
fn ff_offer() -> Offer {
    let mut offer = mp::builtin::offer(None);
    offer.provider = mp::FLIGHTFORGE;
    offer.label = "FlightForge 9.9.9".into();
    offer.program_version = Some("9.9.9".into());
    offer.program_commit = Some("0123456789ab".into());
    offer.api_version = Some(1);
    offer.inactive_reason = Some(mp::FLIGHTFORGE_REASON.into());
    offer.unavailable = None;
    offer.motors = vec![OfferedMotor {
        file: MotorFile {
            name: "A".into(),
            sha256: Some("feed".into()),
            derived_from: None,
        },
        grains: vec!["star".into(), "round".into()],
        grain_default: Some("round".into()),
        ..OfferedMotor::default()
    }];
    offer
}

/// A provider that answers every burn with a flat invented curve and
/// remembers the conditions it was asked for.
struct Fake {
    offer: Offer,
    asked: Mutex<Vec<BurnQuery>>,
    fail: Option<&'static str>,
}

impl Fake {
    fn new(offer: Offer) -> Self {
        Self {
            offer,
            asked: Mutex::new(Vec::new()),
            fail: None,
        }
    }
}

impl fp::BurnSource for Fake {
    fn offer(&self) -> Offer {
        self.offer.clone()
    }
    fn burn(&self, _offer: &Offer, q: &BurnQuery) -> Result<Predicted, String> {
        self.asked.lock().unwrap().push(q.clone());
        if let Some(why) = self.fail {
            return Err(why.into());
        }
        // 2 s at 2 kN: 4 kN·s.
        let curve: Vec<[f64; 2]> = (0..=40)
            .map(|i| {
                let t = f64::from(i) * 0.05;
                [t, if i == 0 || i == 40 { 0.0 } else { 2000.0 }]
            })
            .collect();
        Ok(Predicted {
            model: "flightforge 9.9.9".into(),
            grain: "round".into(),
            fill_kg: q.fill_kg,
            tank_c: q.tank_c,
            impulse_ns: 3900.0,
            burn_time_s: 1.95,
            peak_thrust_n: 2000.0,
            curve,
            tank_curve: vec![[0.0, 600.0], [2.0, 200.0]],
            chamber_curve: vec![[0.0, 300.0], [2.0, 100.0]],
            liquid_burn_s: Some(1.2),
            vapor_burn_s: Some(0.75),
            transition_s: Some(1.2),
            motor_file: Some(MotorFile {
                name: "A".into(),
                sha256: Some("feed".into()),
                derived_from: None,
            }),
            grain_source: Some(mp::GRAIN_FROM_MOTOR_FILE.into()),
            ..Predicted::default()
        })
    }
}

fn flight(kind: &str) -> SimRequest {
    SimRequest {
        kind: Some(kind.into()),
        fill_kg: Some(6.0),
        supercharge_psi: Some(0.0),
        tank_temp_c: Some(15.0),
        dispersion_samples: Some(0),
        ..SimRequest::default()
    }
}

fn run_with(state: &AppState, req: &SimRequest, source: &Fake) -> Result<(Value, Value), Refusal> {
    engine::run_with(
        state,
        req,
        Some("operator".into()),
        1,
        &store::Settings::default(),
        &|_, _| {},
        source,
    )
}

#[tokio::test]
async fn with_flightforge_the_page_defaults_to_its_burn_and_says_so() {
    let root = crate::recording_export::tests::TestDirectory::new();
    let state = station(&root.0).await;
    let offer = ff_offer();
    let catalog = catalog_with(&state, gate(), &offer);
    let models = catalog["motor_models"].as_array().unwrap();
    let ff: Vec<&Value> = models.iter().filter(|m| m["default"] == true).collect();
    assert_eq!(ff.len(), 1, "{models:?}");
    assert_eq!(ff[0]["id"], fp::FLIGHTFORGE_MODEL);
    assert_eq!(
        ff[0]["label"],
        "Predicted curve: FlightForge 9.9.9 (A, round)"
    );
    assert_eq!(catalog["defaults"]["motor_model"], fp::FLIGHTFORGE_MODEL);
    assert_eq!(catalog["model"]["provider"], "flightforge");
    assert_eq!(catalog["model"]["program_commit"], "0123456789ab");
    assert!(catalog["model"]["reason"].is_null(), "{}", catalog["model"]);
}

#[tokio::test]
async fn without_flightforge_the_page_runs_the_built_in_model_saying_why_only_when_installed() {
    let root = crate::recording_export::tests::TestDirectory::new();
    let state = station(&root.0).await;
    let offer = mp::builtin::offer(None);
    let catalog = catalog_with(&state, gate(), &offer);
    let models = catalog["motor_models"].as_array().unwrap();
    assert!(models.iter().all(|m| m["id"] != fp::FLIGHTFORGE_MODEL));
    assert_ne!(catalog["defaults"]["motor_model"], fp::FLIGHTFORGE_MODEL);
    assert_eq!(catalog["model"]["provider"], "built-in");
    // Not installed: nothing mentions FlightForge.
    assert!(catalog["model"]["reason"].is_null(), "{}", catalog["model"]);
    assert!(!catalog.to_string().contains("FlightForge"));
    // Installed but unusable: its reason, once.
    let broken = mp::builtin::offer(Some(
        "FlightForge is installed but not usable: it gave an answer that is not JSON".into(),
    ));
    let catalog = catalog_with(&state, gate(), &broken);
    assert_eq!(
        catalog["model"]["reason"],
        "FlightForge is installed but not usable: it gave an answer that is not JSON. The Simulator runs the built-in model."
    );
    // A run that asks for FlightForge's burn is refused with that reason, never flown on another model.
    let mut req = flight("flight");
    req.motor_model = Some(fp::FLIGHTFORGE_MODEL.into());
    let (status, why) = run_with(&state, &req, &Fake::new(broken)).unwrap_err();
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(why.contains("not usable"), "{why}");
}

#[tokio::test]
async fn a_flight_run_flies_flightforges_burn_and_records_what_made_it() {
    let root = crate::recording_export::tests::TestDirectory::new();
    let state = station(&root.0).await;
    let fake = Fake::new(ff_offer());
    // No motor model named: the page's default, FlightForge's burn.
    let (plan, result) = run_with(&state, &flight("flight"), &fake).unwrap();
    assert_eq!(plan["motor_model"], fp::FLIGHTFORGE_MODEL);
    let asked = fake.asked.lock().unwrap().clone();
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].fill_kg, 6.0);
    assert_eq!(asked[0].supercharge_psig, 0.0);
    assert!(asked[0].ambient_pa > 50_000.0 && asked[0].ambient_pa < 110_000.0);
    let made = &plan["motor_provider"];
    assert_eq!(made["provider"], "flightforge");
    assert_eq!(made["label"], "FlightForge 9.9.9");
    assert_eq!(made["program_commit"], "0123456789ab");
    assert_eq!(made["motor_file"]["name"], "A");
    assert_eq!(made["grain"], "round");
    // The flight flies the provider's curve as given.
    let impulse = plan["summary"]["impulse_ns"].as_f64().unwrap();
    assert!((impulse - 3900.0).abs() < 60.0, "{impulse}");
    assert_eq!(plan["burn"]["thrust_n"][10], 2000.0);
    assert_eq!(plan["burn"]["tank_psi"][0], 600.0);
    assert!(result["series"].is_object(), "{result}");
    let summary = SimRequest::default().summary(&plan);
    assert!(
        summary.contains("FlightForge 9.9.9 motor (A, round)"),
        "{summary}"
    );
    // The run document keeps the record beside the plan the GET leaves out.
    let doc = routes::complete(
        json!({"name": "x"}),
        Ok((plan, result)),
        &flight("flight"),
        false,
    );
    assert_eq!(doc["motor_provider"]["provider"], "flightforge");
}

#[tokio::test]
async fn a_ground_test_streams_flightforges_curve_and_a_refusal_fails_the_run() {
    let root = crate::recording_export::tests::TestDirectory::new();
    let state = station(&root.0).await;
    let mut req = flight("ground_test");
    req.motor_model = Some(fp::FLIGHTFORGE_MODEL.into());
    let (plan, result) = run_with(&state, &req, &Fake::new(ff_offer())).unwrap();
    assert_eq!(plan["motor_provider"]["provider"], "flightforge");
    let series = &result["series"];
    assert_eq!(series["thrust_n"][10], 2000.0);
    assert_eq!(series["tank_psi"][0], 600.0);
    assert!(
        series["n2o_kg"][0].is_null(),
        "the provider reports no N2O mass"
    );
    let mut failing = Fake::new(ff_offer());
    failing.fail = Some("FlightForge refused (input): fill out of range");
    let (status, why) = run_with(&state, &req, &failing).unwrap_err();
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        why.starts_with("FlightForge 9.9.9 could not burn the motor: FlightForge refused (input)"),
        "{why}"
    );
}

#[tokio::test]
async fn a_built_in_run_records_the_built_in_model_with_the_reason() {
    let root = crate::recording_export::tests::TestDirectory::new();
    let state = station(&root.0).await;
    let mut req = flight("flight");
    req.motor_model = Some("curve".into());
    req.thrust_curve_csv = Some("0,0\n0.1,2000\n1.9,2000\n2,0\n".into());
    let (plan, _) = run_with(&state, &req, &Fake::new(mp::builtin::offer(None))).unwrap();
    let made = &plan["motor_provider"];
    assert_eq!(made["provider"], "built-in");
    assert_eq!(made["model"], "curve");
    assert!(
        made["reason"].is_null(),
        "not installed: nothing to say {made}"
    );
    let broken = mp::builtin::offer(Some("FlightForge is installed but not usable: x".into()));
    let (plan, _) = run_with(&state, &req, &Fake::new(broken)).unwrap();
    assert!(
        plan["motor_provider"]["reason"]
            .as_str()
            .unwrap()
            .contains("not usable"),
        "{}",
        plan["motor_provider"]
    );
    // Chosen while FlightForge is offered: the built-in model, no reason to give.
    let (plan, _) = run_with(&state, &req, &Fake::new(ff_offer())).unwrap();
    assert_eq!(plan["motor_provider"]["provider"], "built-in");
    assert!(plan["motor_provider"]["reason"].is_null());
}

/// With a real FlightForge (opt-in: `cargo test live_flightforge -- --ignored`
/// with `SEDS_FLIGHTFORGE`, `SEDS_FLIGHTFORGE_DATA_DIR` and the motor in
/// `SEDS_FLIGHTFORGE_TEST_MOTOR`): a run flies its burn. Prints no value.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a FlightForge install"]
async fn live_flightforge_flies_the_simulator_run() {
    let Ok(motor) = std::env::var("SEDS_FLIGHTFORGE_TEST_MOTOR") else {
        return;
    };
    let root = crate::recording_export::tests::TestDirectory::new();
    std::fs::write(
        root.0.join("motor_prediction_settings.json"),
        json!({"chosen": {"flightforge_motor": motor}}).to_string(),
    )
    .unwrap();
    mp::settings::load(root.0.clone());
    let state = station(&root.0).await;
    let offer = mp::status();
    assert_eq!(
        offer.provider,
        mp::FLIGHTFORGE,
        "{:?}",
        offer.inactive_reason
    );
    let catalog = catalog_with(&state, gate(), &offer);
    assert_eq!(
        catalog["defaults"]["motor_model"],
        fp::FLIGHTFORGE_MODEL,
        "{}",
        catalog["motor_models"]
    );
    for kind in ["flight", "ground_test"] {
        let (plan, result) = engine::run_with(
            &state,
            &flight(kind),
            Some("operator".into()),
            1,
            &store::Settings::default(),
            &|_, _| {},
            &fp::Station,
        )
        .unwrap();
        let made = &plan["motor_provider"];
        assert_eq!(made["provider"], "flightforge");
        assert_eq!(made["motor_file"]["name"], motor.as_str());
        assert!(made["program_commit"].is_string(), "{made}");
        assert!(
            result["series"]["thrust_n"]
                .as_array()
                .is_some_and(|t| t.len() > 10)
        );
        println!(
            "{kind}: {} (commit {})",
            made["label"], made["program_commit"]
        );
    }
}
