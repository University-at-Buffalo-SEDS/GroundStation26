//! A report's motor setup and prediction follow the recording (its stamp and
//! its station mode), never the station's mode or setup now.
use super::tests::real_fire_inputs;
use super::*;
use crate::motor_provider::{Purpose, Setup, review_purpose};

fn meta(mode: &str, stamp: Option<Setup>) -> Meta {
    Meta {
        id: "fire".into(),
        capture_id: None,
        capture_label: "fire".into(),
        mode: mode.into(),
        simulated: false,
        created_ms: 0,
        motor_setup: stamp,
    }
}

/// A stamp no station setup equals: another provider and grain.
fn stamp() -> Setup {
    Setup {
        provider: "stamp-provider".into(),
        provider_label: "Stamp provider".into(),
        grain: Some("stamp-grain".into()),
        purpose: Some("static_fire".into()),
        ..Setup::default()
    }
}

#[test]
fn a_report_carries_the_capture_s_stamp() {
    let r = compute(&real_fire_inputs(), meta("test_fire", Some(stamp()))).unwrap();
    assert_eq!(r.motor_setup, Some(stamp()));
    // A prediction made now differs from the stamp: flagged. Without one
    // (no motor data here) there is nothing to compare.
    let flagged = r.flags.iter().any(|c| c == "motor_setup_mismatch");
    assert_eq!(
        flagged,
        r.predicted.is_some(),
        "{:?}",
        r.predicted_unavailable
    );
}

#[test]
fn without_a_stamp_the_setup_is_the_one_for_the_recording_s_mode() {
    for (mode, purpose) in [
        ("test_fire", "static_fire"),
        ("integrated_ground_test", "static_fire"),
        ("normal", "flight"),
        ("hitl", "flight"),
    ] {
        let r = compute(&real_fire_inputs(), meta(mode, None)).unwrap();
        let setup = r.motor_setup.expect("a setup");
        assert_eq!(setup.purpose.as_deref(), Some(purpose), "{mode}");
        assert!(!r.flags.iter().any(|c| c == "motor_setup_mismatch"));
    }
}

#[test]
fn the_purpose_comes_from_the_recorded_mode_then_the_stamp() {
    assert_eq!(Purpose::recorded("test_fire"), Some(Purpose::StaticFire));
    assert_eq!(Purpose::recorded("normal"), Some(Purpose::Flight));
    assert_eq!(Purpose::recorded(""), None);
    assert_eq!(Purpose::recorded("no_such_mode"), None);
    assert_eq!(Purpose::from_key("static_fire"), Some(Purpose::StaticFire));
    assert_eq!(Purpose::from_key("flight"), Some(Purpose::Flight));
    assert_eq!(Purpose::from_key("other"), None);
    let mut flight_stamp = stamp();
    flight_stamp.purpose = Some("flight".into());
    // The recorded mode wins over the stamp's purpose.
    assert_eq!(
        review_purpose(Some("test_fire"), Some(&flight_stamp)),
        Purpose::StaticFire
    );
    // No (or an unknown) recorded mode: the stamp's purpose.
    assert_eq!(review_purpose(None, Some(&stamp())), Purpose::StaticFire);
    assert_eq!(
        review_purpose(Some(""), Some(&flight_stamp)),
        Purpose::Flight
    );
    // Neither: the station mode in force now.
    assert_eq!(review_purpose(None, None), Purpose::now());
    assert_eq!(
        review_purpose(Some(""), Some(&Setup::default())),
        Purpose::now()
    );
}
