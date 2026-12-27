//! The Flight Computer reporting a post-launch phase (live, or seeded at
//! station start) refuses every overpressure action that would START: a new
//! latch's relief, the main-valve window, board adoption, the untrusted
//! closes and the relief reassert. Only the end of a window the station
//! opened itself goes by the station's own record (overpressure_tests.rs).
use super::*;

#[derive(Clone, Copy, Debug)]
enum Hold {
    Live,
    Seeded,
}
const HOLDS: [Hold; 2] = [Hold::Live, Hold::Seeded];

/// The holds this mode has: no seeded hold without a Flight Computer (test
/// fire).
fn holds() -> Vec<Hold> {
    HOLDS
        .into_iter()
        .filter(|hold| !matches!(hold, Hold::Seeded) || !crate::runtime_mode::is_test_fire())
        .collect()
}

fn hold(f: &Fixture, hold: Hold) {
    match hold {
        Hold::Live => crate::fc_phase::observe(
            &f.state,
            FlightState::InFlight as u8,
            crate::fc_phase::Source::FcFlightState,
            1,
        ),
        Hold::Seeded => f
            .state
            .fc_phase
            .seed_hold_for_test(crate::gse::automatic_generation(&f.state)),
    }
    assert!(crate::gse::automatic_abort::fc_reports_post_launch(
        &f.state
    ));
}

#[tokio::test]
async fn an_fc_hold_refuses_a_new_relief_and_main_valve_window() {
    for kind in holds() {
        let mut f = Fixture::new().await;
        hold(&f, kind);
        f.lead(960.0);
        f.sample(990.0);
        f.advance(4_000);
        assert!(f.commands().is_empty(), "{kind:?}: {:?}", f.commands());
        assert!(!f.state.abort_indicator_latched(), "{kind:?}");
        assert!(
            !f.latch().expect("alarm latched").relief_commanded,
            "{kind:?}"
        );
    }
}

#[tokio::test]
async fn an_fc_hold_refuses_escalating_a_relief_to_the_main_valve_window() {
    for kind in holds() {
        let mut f = Fixture::new().await;
        f.lead(870.0);
        f.sample(880.0);
        assert!(f.latch().is_some_and(|l| l.relief_commanded), "{kind:?}");
        let before = f.commands().len();
        hold(&f, kind);
        f.lead(955.0);
        f.sample(960.0);
        f.advance(4_000);
        assert!(!f.has(PILOT_OPEN), "{kind:?}: {:?}", f.commands());
        assert_eq!(f.commands().len(), before, "{kind:?}: {:?}", f.commands());
        assert!(!f.state.abort_indicator_latched(), "{kind:?}");
    }
}

#[tokio::test]
async fn an_fc_hold_refuses_adopting_a_valve_board_relief() {
    for kind in holds() {
        let mut f = Fixture::new().await;
        hold(&f, kind);
        f.board("Valve Board overpressure relief: 912 psi [R3]");
        f.advance(1_000);
        assert!(f.commands().is_empty(), "{kind:?}: {:?}", f.commands());
        assert_eq!(f.ab_aborts(), 0, "{kind:?}");
        assert!(
            !f.latch().expect("alarm latched").relief_commanded,
            "{kind:?}"
        );
    }
}

#[tokio::test]
async fn an_fc_hold_refuses_the_untrusted_supply_closes() {
    for kind in holds() {
        let mut f = Fixture::boot().await;
        hold(&f, kind);
        for _ in 0..30 {
            f.sample(1_000.0);
        }
        assert!(f.commands().is_empty(), "{kind:?}: {:?}", f.commands());
        assert!(f.latch().is_none(), "{kind:?}");
    }
}

#[tokio::test]
async fn an_fc_hold_refuses_the_relief_reassert() {
    for kind in holds() {
        let mut f = Fixture::new().await;
        f.lead(870.0);
        f.sample(880.0);
        assert!(f.latch().is_some_and(|l| l.relief_commanded), "{kind:?}");
        // Without the hold the reassert commands the relief again.
        let before = f.commands().len();
        overpressure::reassert_for_test(&f.state);
        pump_test_link(&f.state, &f.peer);
        let reasserted = f.commands().len();
        assert!(reasserted > before, "{kind:?}: control");
        hold(&f, kind);
        overpressure::reassert_for_test(&f.state);
        pump_test_link(&f.state, &f.peer);
        assert_eq!(
            f.commands().len(),
            reasserted,
            "{kind:?}: {:?}",
            f.commands()
        );
    }
}

/// A window the station opened on the pad ends as usual with the FC hold
/// active (seeded here; live in overpressure_tests.rs): PILOT closes.
#[tokio::test]
async fn a_seeded_fc_hold_does_not_leave_a_pad_window_open() {
    if crate::runtime_mode::is_test_fire() {
        return;
    }
    let mut f = Fixture::new().await;
    f.lead(960.0);
    f.sample(965.0);
    assert!(f.has(PILOT_OPEN), "main valve opened");
    hold(&f, Hold::Seeded);
    f.advance(3_000);
    assert!(
        f.position(PILOT_CLOSE) > f.position(PILOT_OPEN),
        "PILOT closed at the end of the window: {:?}",
        f.commands()
    );
}
