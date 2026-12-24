//! The link hold against fake boards: each fake answers the request the way the
//! firmware does (`UMBILICAL_STATUS` `[18, code]`), late, or not at all.
use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Each test uses its own registry key, so tests never share reports.
fn fresh_key() -> usize {
    static NEXT: AtomicUsize = AtomicUsize::new(0x7000_0000);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

#[derive(Clone, Copy)]
pub(crate) enum Fake {
    /// Answers at once with this code.
    Answers(u8),
    /// Answers after a delay.
    Late(u8, Duration),
    Silent,
}

/// Fake Valve and Actuator Boards. Every command byte sent is logged.
pub(crate) fn fake_boards(
    key: usize,
    boards: Vec<(Board, Fake)>,
) -> (Holder, Arc<Mutex<Vec<(Board, u8)>>>) {
    let sent = Arc::new(Mutex::new(Vec::new()));
    let log = sent.clone();
    let present: Vec<Board> = boards.iter().map(|(b, _)| *b).collect();
    let holder = Holder::new(
        key,
        Arc::new(move || Ok(present.clone())),
        Arc::new(move |board, code| {
            log.lock().unwrap().push((board, code));
            let behaviour = boards.iter().find(|(b, _)| *b == board).map(|(_, f)| *f);
            let answer = |reply| if code == HOLD { reply } else { NONE };
            match behaviour {
                Some(Fake::Answers(reply)) => observe(key, board, answer(reply)),
                Some(Fake::Late(reply, after)) => {
                    let reply = answer(reply);
                    tokio::spawn(async move {
                        tokio::time::sleep(after).await;
                        observe(key, board, reply);
                    });
                }
                _ => {}
            }
            Ok(())
        }),
    );
    (holder, sent)
}

#[tokio::test]
async fn every_connected_board_answers_held() {
    let key = fresh_key();
    let (holder, sent) = fake_boards(
        key,
        vec![
            (Board::ValveBoard, Fake::Answers(HELD)),
            (
                Board::ActuatorBoard,
                Fake::Late(HELD, Duration::from_millis(60)),
            ),
        ],
    );
    let held = holder.hold().await.unwrap();
    assert_eq!(held, vec![Board::ValveBoard, Board::ActuatorBoard]);
    // One request per board, no repeat, no cancel.
    assert_eq!(
        *sent.lock().unwrap(),
        vec![(Board::ValveBoard, HOLD), (Board::ActuatorBoard, HOLD)]
    );
    assert!(holder.still_held(&held).is_ok());
    let snapshot = snapshot_key(key);
    assert_eq!(snapshot.len(), 2);
    for hold in &snapshot {
        assert_eq!((hold.state, hold.code, hold.active), ("held", HELD, true));
        let end = hold.expires_at_ms.unwrap();
        assert_eq!(end, hold.reported_at_ms + LIMIT_MS);
    }
    assert!(holder.notes(&held)[0].starts_with("link hold: VB confirms rest"));
}

#[tokio::test]
async fn a_refusal_refuses_with_the_boards_reason_and_cancels_only_the_others() {
    let key = fresh_key();
    let (holder, sent) = fake_boards(
        key,
        vec![
            (Board::ValveBoard, Fake::Answers(HELD)),
            (Board::ActuatorBoard, Fake::Answers(18)),
        ],
    );
    let err = holder.hold().await.unwrap_err();
    assert_eq!(
        err,
        "the Actuator Board did not confirm rest for the link hold (refused: a valve or output is not in its rest position)"
    );
    assert_eq!(
        *sent.lock().unwrap(),
        vec![
            (Board::ValveBoard, HOLD),
            (Board::ActuatorBoard, HOLD),
            (Board::ValveBoard, CANCEL),
        ]
    );
    // The refusing board gets no cancel; its reason stays shown.
    let snapshot = snapshot_key(key);
    assert!(snapshot.iter().all(|h| !h.active));
    let ab = snapshot.iter().find(|h| h.board == "AB").unwrap();
    assert_eq!((ab.state, ab.code), ("refused", 18));
}

#[tokio::test]
async fn every_refusal_reason_reaches_the_operator() {
    for (code, text) in [
        (16, "not in Startup or Idle"),
        (17, "Abort is latched"),
        (18, "rest position"),
        (19, "Launch, sequence"),
        (4, "left rest"),
    ] {
        let (holder, _) = fake_boards(fresh_key(), vec![(Board::ValveBoard, Fake::Answers(code))]);
        let err = holder.hold().await.unwrap_err();
        assert!(err.contains("Valve Board") && err.contains(text), "{err}");
    }
}

#[tokio::test]
async fn silence_refuses_after_the_answer_time_and_cancels() {
    let key = fresh_key();
    let (holder, sent) = fake_boards(
        key,
        vec![
            (Board::ValveBoard, Fake::Answers(HELD)),
            (Board::ActuatorBoard, Fake::Silent),
        ],
    );
    let started = Instant::now();
    let err = holder.hold().await.unwrap_err();
    assert!(started.elapsed() >= ANSWER);
    assert!(err.contains("Actuator Board did not answer"), "{err}");
    assert_eq!(sent.lock().unwrap().len(), 4, "two holds, then two cancels");
    assert!(
        sent.lock()
            .unwrap()
            .contains(&(Board::ActuatorBoard, CANCEL))
    );
}

#[tokio::test]
async fn an_answer_from_before_the_request_does_not_count() {
    let key = fresh_key();
    observe(key, Board::ValveBoard, HELD);
    let (holder, _) = fake_boards(key, vec![(Board::ValveBoard, Fake::Silent)]);
    assert!(holder.hold().await.unwrap_err().contains("did not answer"));
}

#[tokio::test]
async fn no_connected_board_sends_nothing() {
    let (holder, sent) = fake_boards(fresh_key(), Vec::new());
    assert_eq!(holder.hold().await.unwrap(), Vec::<Board>::new());
    assert!(sent.lock().unwrap().is_empty());
    assert!(Holder::none().hold().await.unwrap().is_empty());
}

#[tokio::test]
async fn an_end_after_the_answer_is_seen_and_shown() {
    let key = fresh_key();
    let (holder, _) = fake_boards(key, vec![(Board::ValveBoard, Fake::Answers(HELD))]);
    let held = holder.hold().await.unwrap();
    let first = snapshot_key(key)[0].expires_at_ms;
    // A repeat keeps the first limit, as on the board.
    observe(key, Board::ValveBoard, HELD);
    assert_eq!(snapshot_key(key)[0].expires_at_ms, first);
    observe(key, Board::ValveBoard, 2);
    assert!(
        holder
            .still_held(&held)
            .unwrap_err()
            .contains("ended: the station link returned")
    );
    let shown = &snapshot_key(key)[0];
    assert_eq!(
        (shown.state, shown.active, shown.expires_at_ms),
        ("ended", false, None)
    );
    assert_eq!(serde_json::to_value(shown).unwrap()["board"], "VB");
}

#[tokio::test]
async fn hold_reports_are_taken_out_of_the_umbilical_stream() {
    let state = crate::state::tests::test_app_state().await;
    let packet = |sender: &str, payload: [u8; 2]| {
        sedsnet::packet::Packet::new(
            crate::telemetry_schema::data_type("UMBILICAL_STATUS"),
            &[crate::telemetry_schema::endpoint("GROUND_STATION")],
            sender,
            1,
            Arc::from(payload),
        )
        .unwrap()
    };
    assert!(observe_packet(&state, &packet("AB", [REPORT_ID, 17])));
    assert_eq!(snapshot(&state)[0].board, "AB");
    assert_eq!(snapshot(&state)[0].state, "refused");
    // Valve reports go on as before.
    assert!(!observe_packet(&state, &packet("VB", [0, 1])));
    assert!(!observe_packet(&state, &packet("AB", [9, 0])));
    assert_eq!(snapshot(&state).len(), 1);
}

#[tokio::test]
async fn an_end_right_before_install_is_caught_by_the_second_read() {
    let key = fresh_key();
    let (holder, _) = fake_boards(key, vec![(Board::ValveBoard, Fake::Answers(HELD))]);
    let held = holder.hold().await.unwrap();
    assert!(holder.confirm(&held).await.is_ok());
    // An end (here: a link gap) that arrives within the 200 ms refuses.
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        observe(key, Board::ValveBoard, 2);
    });
    let err = holder.confirm(&held).await.unwrap_err();
    assert!(err.contains("ended: the station link returned"), "{err}");
    assert!(Holder::none().confirm(&[]).await.is_ok());
}

#[test]
fn every_board_in_the_topology_is_asked_and_a_silent_one_refuses() {
    use Board::{ActuatorBoard as AB, ValveBoard as VB};
    let all = |_| true;
    assert_eq!(known_boards(all, all, |_| Some(1)).unwrap(), vec![VB, AB]);
    // Neither in the topology nor heard this session: not asked.
    assert_eq!(known_boards(|b| b == VB, all, |_| None).unwrap(), vec![VB]);
    let err = known_boards(all, |b| b == VB, |_| Some(31_400)).unwrap_err();
    assert!(
        err.starts_with("the Actuator Board is in the station's topology but not heard for 31 s"),
        "{err}"
    );
    let err = known_boards(all, |b| b == AB, |_| None).unwrap_err();
    assert!(
        err.contains("Valve Board is in the station's topology but has not been heard"),
        "{err}"
    );
}

#[test]
fn a_board_heard_this_session_without_a_route_refuses_the_hold() {
    use Board::{ActuatorBoard as AB, ValveBoard as VB};
    let all = |_| true;
    // Silent past the 30 s route TTL: its route is gone, the board is not.
    let err = known_boards(
        |b| b == VB,
        |b| b == VB,
        |b| Some(if b == AB { 45_000 } else { 1 }),
    )
    .unwrap_err();
    assert!(
        err.starts_with("the Actuator Board was heard this session but not heard for 45 s"),
        "{err}"
    );
    // A station restart starts with an empty topology: a board heard since
    // then but not yet announced refuses instead of being skipped.
    let err = known_boards(|_| false, all, |_| Some(500)).unwrap_err();
    assert!(
        err.starts_with(
            "the Valve Board was heard this session but the station's topology has no route to it"
        ),
        "{err}"
    );
    // Such a refusal says how the board stops counting.
    assert!(
        err.contains("counts until it is heard again or the station restarts"),
        "{err}"
    );
    // Restarted and nothing heard yet: nothing to ask.
    assert_eq!(known_boards(|_| false, all, |_| None).unwrap(), vec![]);
}

#[test]
fn no_topology_router_refuses_the_hold() {
    let err = station_boards(None, |_| true, |_| Some(1)).unwrap_err();
    assert!(err.contains("no hardware command router"), "{err}");
    let routed = |_: Board| true;
    assert_eq!(
        station_boards(Some(&routed), |_| true, |_| Some(1)).unwrap(),
        vec![Board::ValveBoard, Board::ActuatorBoard]
    );
}

#[tokio::test]
async fn a_board_list_refusal_sends_nothing() {
    let sent = Arc::new(Mutex::new(0));
    let log = sent.clone();
    let holder = Holder::new(
        fresh_key(),
        Arc::new(|| {
            Err("the Valve Board is in the station's topology but not heard for 40 s".into())
        }),
        Arc::new(move |_, _| {
            *log.lock().unwrap() += 1;
            Ok(())
        }),
    );
    assert!(
        holder
            .hold()
            .await
            .unwrap_err()
            .contains("not heard for 40 s")
    );
    assert_eq!(*sent.lock().unwrap(), 0);
}
