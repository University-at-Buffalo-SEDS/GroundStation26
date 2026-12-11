use super::*;

const MODES: [PhaseMode; 3] = [PhaseMode::Flight, PhaseMode::TestFire, PhaseMode::Hitl];
const PREVIOUS: [Option<MissionPhase>; 7] = [
    None,
    Some(MissionPhase::Startup),
    Some(MissionPhase::Idle),
    Some(MissionPhase::Fill),
    Some(MissionPhase::Launch),
    Some(MissionPhase::InFlight),
    Some(MissionPhase::Landed),
];

fn all_states() -> Vec<FlightState> {
    (0..16)
        .map(|wire| crate::types::u8_to_flight_state(wire).unwrap())
        .collect()
}

/// Independent restatement of the documented table, written per mode.
fn expected(i: &PhaseInputs) -> MissionPhase {
    use FlightState as S;
    use MissionPhase as P;
    let aborted_phase = match i.previous {
        Some(P::InFlight) => P::InFlight,
        Some(P::Landed) => P::Landed,
        _ => P::Idle,
    };
    match i.mode {
        PhaseMode::Hitl => match i.detailed {
            S::Startup => P::Startup,
            S::Idle => P::Idle,
            S::PreFill | S::FillTest | S::NitrogenFill | S::NitrousFill | S::Armed => P::Fill,
            S::Launch => P::Launch,
            S::Ascent | S::Coast | S::Apogee | S::Descent | S::Reefing | S::InFlight => P::InFlight,
            S::Landed | S::Recovery => P::Landed,
            S::Aborted => aborted_phase,
        },
        PhaseMode::Flight | PhaseMode::TestFire => {
            let tf = i.mode == PhaseMode::TestFire;
            let lost = !tf && i.fc_contact_lost;
            let flown = |p| match p {
                _ if tf => P::Launch,
                P::InFlight if lost => P::Landed,
                other => other,
            };
            match i.detailed {
                S::Startup => P::Startup,
                S::Idle if !i.required_boards_seen => P::Startup,
                S::Idle if i.fill_activity => P::Fill,
                S::Idle => P::Idle,
                S::PreFill | S::FillTest | S::NitrogenFill | S::NitrousFill | S::Armed => P::Fill,
                S::Launch if lost => P::Landed,
                S::Launch => P::Launch,
                S::Ascent | S::Coast | S::Apogee | S::Descent | S::Reefing | S::InFlight => {
                    flown(P::InFlight)
                }
                S::Landed | S::Recovery => flown(P::Landed),
                S::Aborted => match aborted_phase {
                    P::Idle if !i.required_boards_seen => P::Startup,
                    P::Idle => P::Idle,
                    other => flown(other),
                },
            }
        }
    }
}

#[test]
fn mapping_matches_the_documented_table_for_every_input() {
    let mut checked = 0;
    for mode in MODES {
        for detailed in all_states() {
            for required_boards_seen in [false, true] {
                for fill_activity in [false, true] {
                    for previous in PREVIOUS {
                        for fc_contact_lost in [false, true] {
                            let inputs = PhaseInputs {
                                mode,
                                detailed,
                                required_boards_seen,
                                fill_activity,
                                previous,
                                fc_contact_lost,
                            };
                            assert_eq!(mission_phase(&inputs), expected(&inputs), "{inputs:?}");
                            checked += 1;
                        }
                    }
                }
            }
        }
    }
    assert_eq!(checked, 3 * 16 * 2 * 2 * 7 * 2);
}

#[test]
fn hitl_is_manual_only() {
    for detailed in all_states() {
        let base = PhaseInputs {
            mode: PhaseMode::Hitl,
            detailed,
            required_boards_seen: false,
            fill_activity: false,
            previous: None,
            fc_contact_lost: false,
        };
        let context = PhaseInputs {
            fc_contact_lost: true,
            required_boards_seen: true,
            fill_activity: true,
            ..base
        };
        assert_eq!(mission_phase(&base), mission_phase(&context));
        assert!(!MissionPhaseMsg::from_inputs(&context, 1).disconnect_aborts_armed);
        assert!(MissionPhaseMsg::from_inputs(&context, 1).manual_only);
    }
}

#[test]
fn test_fire_never_reports_flight() {
    for detailed in all_states() {
        for previous in PREVIOUS {
            let phase = mission_phase(&PhaseInputs {
                mode: PhaseMode::TestFire,
                detailed,
                required_boards_seen: true,
                fill_activity: false,
                previous,
                fc_contact_lost: true,
            });
            assert!(!matches!(
                phase,
                MissionPhase::InFlight | MissionPhase::Landed
            ));
        }
    }
}

#[test]
fn disconnect_aborts_arm_from_idle_until_launch() {
    for detailed in all_states() {
        let armed = safety_phase(detailed).disconnect_aborts_armed();
        let wire = detailed as u8;
        // Idle (1) through Armed (6) are armed; Aborted (15) maps to Idle
        // but the safety task's detailed-state suppression still applies.
        assert_eq!(armed, (1..=6).contains(&wire) || wire == 15, "{detailed:?}");
    }
    let msg = MissionPhaseMsg::from_inputs(
        &PhaseInputs {
            mode: PhaseMode::Flight,
            detailed: FlightState::Aborted,
            required_boards_seen: true,
            fill_activity: false,
            previous: None,
            fc_contact_lost: false,
        },
        1,
    );
    assert!(msg.aborted && !msg.disconnect_aborts_armed);
}

#[test]
fn comms_loss_landed_needs_t_plus_5_then_150_s_of_fc_silence() {
    const MIN: u64 = 60_000;
    let lost = |t, s| fc_contact_lost_after_flight(Some(t), Some(s));
    // Before T+5 min comms loss never changes the phase.
    assert!(!lost(4 * MIN, 4 * MIN));
    assert!(!lost(5 * MIN - 1, 10 * MIN));
    // Silence that began before T+5 counts only from T+5.
    assert!(!lost(5 * MIN + 149_999, 10 * MIN));
    assert!(lost(5 * MIN + 150_000, 10 * MIN));
    // Silence that began after T+5 must last 2.5 continuous minutes.
    assert!(!lost(9 * MIN, 149_999));
    assert!(lost(9 * MIN, 150_000));
    // No T clock or an FC never seen: no inference.
    assert!(!fc_contact_lost_after_flight(None, Some(10 * MIN)));
    assert!(!fc_contact_lost_after_flight(Some(10 * MIN), None));
}

#[test]
fn fc_reported_state_wins_when_contact_returns() {
    let flying = PhaseInputs {
        mode: PhaseMode::Flight,
        detailed: FlightState::Descent,
        required_boards_seen: true,
        fill_activity: false,
        previous: Some(MissionPhase::InFlight),
        fc_contact_lost: true,
    };
    let msg = MissionPhaseMsg::from_inputs(&flying, 1);
    assert_eq!(msg.phase, MissionPhase::Landed);
    assert!(msg.comms_loss_landed);
    // Contact returns, FC still reports descent: back to In flight.
    let back = PhaseInputs {
        fc_contact_lost: false,
        previous: Some(MissionPhase::Landed),
        ..flying
    };
    assert_eq!(mission_phase(&back), MissionPhase::InFlight);
    // FC reports Landed: stays Landed, and not because of the fallback.
    let landed = PhaseInputs {
        detailed: FlightState::Landed,
        ..back
    };
    assert_eq!(mission_phase(&landed), MissionPhase::Landed);
    let msg = MissionPhaseMsg::from_inputs(
        &PhaseInputs {
            fc_contact_lost: true,
            ..landed
        },
        1,
    );
    assert!(!msg.comms_loss_landed);
    // Prelaunch phases are never changed by the fallback.
    for detailed in [FlightState::Idle, FlightState::Armed, FlightState::Startup] {
        let i = PhaseInputs { detailed, ..flying };
        assert_ne!(mission_phase(&i), MissionPhase::Landed);
    }
}

#[tokio::test]
async fn shared_automatic_abort_boundary_is_closed_after_launch() {
    let state = crate::state::tests::test_app_state().await;
    for wire in 7..=14u8 {
        let detailed = crate::types::u8_to_flight_state(wire).unwrap();
        state.set_preexisting_flight_state_for_test(detailed);
        assert!(!safety_phase(detailed).automatic_aborts_allowed());
        assert!(!crate::gse::automatic_abort_allowed(&state), "{detailed:?}");
        assert!(
            crate::gse::claim_automatic_abort_for_generation(
                &state,
                crate::gse::automatic_generation(&state)
            )
            .is_none(),
            "{detailed:?}"
        );
    }
}

fn every_input() -> Vec<PhaseInputs> {
    let mut out = Vec::new();
    for mode in MODES {
        for detailed in all_states() {
            for required_boards_seen in [false, true] {
                for fill_activity in [false, true] {
                    for previous in PREVIOUS {
                        for fc_contact_lost in [false, true] {
                            out.push(PhaseInputs {
                                mode,
                                detailed,
                                required_boards_seen,
                                fill_activity,
                                previous,
                                fc_contact_lost,
                            });
                        }
                    }
                }
            }
        }
    }
    out
}

#[test]
fn detail_never_contradicts_the_phase() {
    for inputs in every_input() {
        let phase = mission_phase(&inputs);
        let detail = phase_detail(&inputs, phase);
        let own = detailed_phase(inputs.detailed, inputs.previous);
        let text = detail.clone().unwrap_or_default();
        let names_overlay = [
            DETAIL_WAITING_FOR_BOARDS,
            DETAIL_GSE_FILL_ACTIVE,
            DETAIL_FC_CONTACT_LOST,
        ]
        .iter()
        .any(|overlay| text.starts_with(overlay));
        // A phase that differs from the detailed state's own phase always
        // names its overlay, except the documented test-fire collapse of
        // flight states into Launch.
        let test_fire_collapse = inputs.mode == PhaseMode::TestFire
            && phase == MissionPhase::Launch
            && matches!(own, MissionPhase::InFlight | MissionPhase::Landed);
        assert!(
            phase == own || names_overlay || test_fire_collapse,
            "{inputs:?} -> {phase:?} {detail:?}"
        );
        // The detail never repeats the phase and never shows a second
        // phase label for a state that maps to the same phase.
        assert_ne!(detail.as_deref(), Some(phase.label()), "{inputs:?}");
        if phase == own && !names_overlay {
            let expected = (detailed_label(inputs.detailed) != phase.label())
                .then(|| detailed_label(inputs.detailed).to_string());
            assert_eq!(detail, expected, "{inputs:?}");
        }
        // Aborted is always visible.
        if inputs.detailed == FlightState::Aborted {
            assert!(text.ends_with("Aborted"), "{inputs:?}");
        }
    }
}

#[test]
fn detail_examples_match_the_documented_table() {
    let base = PhaseInputs {
        mode: PhaseMode::Flight,
        detailed: FlightState::Idle,
        required_boards_seen: true,
        fill_activity: false,
        previous: None,
        fc_contact_lost: false,
    };
    let shown = |i: PhaseInputs| {
        let msg = MissionPhaseMsg::from_inputs(&i, 1);
        match msg.detail {
            Some(detail) => format!("{} · {detail}", msg.label),
            None => msg.label,
        }
    };
    assert_eq!(shown(base), "Idle");
    assert_eq!(
        shown(PhaseInputs {
            required_boards_seen: false,
            ..base
        }),
        "Startup · Waiting for boards"
    );
    assert_eq!(
        shown(PhaseInputs {
            fill_activity: true,
            ..base
        }),
        "Fill · GSE fill active"
    );
    assert_eq!(
        shown(PhaseInputs {
            detailed: FlightState::NitrousFill,
            ..base
        }),
        "Fill · Nitrous fill"
    );
    assert_eq!(
        shown(PhaseInputs {
            detailed: FlightState::Coast,
            ..base
        }),
        "In flight · Coast"
    );
    assert_eq!(
        shown(PhaseInputs {
            detailed: FlightState::Launch,
            ..base
        }),
        "Launch"
    );
    assert_eq!(
        shown(PhaseInputs {
            detailed: FlightState::Aborted,
            ..base
        }),
        "Idle · Aborted"
    );
    assert_eq!(
        shown(PhaseInputs {
            detailed: FlightState::Aborted,
            previous: Some(MissionPhase::InFlight),
            ..base
        }),
        "In flight · Aborted"
    );
    assert_eq!(
        shown(PhaseInputs {
            detailed: FlightState::Descent,
            fc_contact_lost: true,
            ..base
        }),
        "Landed · FC contact lost · Descent"
    );
    assert_eq!(
        shown(PhaseInputs {
            mode: PhaseMode::Hitl,
            detailed: FlightState::Armed,
            ..base
        }),
        "Fill · Armed"
    );
    assert_eq!(
        shown(PhaseInputs {
            mode: PhaseMode::TestFire,
            detailed: FlightState::Coast,
            ..base
        }),
        "Launch · Coast"
    );
}

#[tokio::test]
async fn phase_follows_a_flight_state_publication_without_waiting_for_the_tick() {
    let state = crate::state::tests::test_app_state().await;
    let (shutdown_tx, shutdown_rx) = tokio::sync::broadcast::channel(1);
    let mut rx = subscribe();
    let task = tokio::spawn(service(state.clone(), shutdown_rx));
    // Let the first periodic refresh run, then publish well inside the
    // 250 ms tick: only the flight-state subscription can meet 150 ms.
    tokio::time::sleep(std::time::Duration::from_millis(40)).await;
    state.set_preexisting_flight_state_for_test(FlightState::NitrousFill);
    let seen = tokio::time::timeout(std::time::Duration::from_millis(150), async {
        loop {
            if rx.borrow_and_update().fill_phase == Some(FlightState::NitrousFill) {
                return;
            }
            rx.changed().await.unwrap();
        }
    })
    .await;
    let _ = shutdown_tx.send(());
    let _ = task.await;
    assert!(seen.is_ok(), "phase did not follow the flight state");
    let msg = rx.borrow().clone();
    assert_eq!(msg.phase, MissionPhase::Fill);
    assert_eq!(msg.detail.as_deref(), Some("Nitrous fill"));
}

#[test]
fn phase_serializes_as_snake_case_labels() {
    let names: Vec<String> = MissionPhase::ALL
        .iter()
        .map(|p| {
            serde_json::to_value(p)
                .unwrap()
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect();
    assert_eq!(
        names,
        ["startup", "idle", "fill", "launch", "in_flight", "landed"]
    );
    assert_eq!(MissionPhase::InFlight.label(), "In flight");
}
