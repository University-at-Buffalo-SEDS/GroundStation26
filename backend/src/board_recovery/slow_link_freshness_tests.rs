use super::*;
fn status(state: &AppState, sender: &str, nonce: u64) -> Packet {
    let mut wire = [0u8; 40];
    wire[0] = 1;
    wire[2] = 1;
    wire[3] = 0x3e;
    wire[4..12].copy_from_slice(&nonce.to_le_bytes());
    wire[12..20].copy_from_slice(&42u64.to_le_bytes());
    wire[20..24].copy_from_slice(&9u32.to_le_bytes());
    wire[28..32].copy_from_slice(&6u32.to_le_bytes());
    wire[32..40].copy_from_slice(&issuer(&state.board_recovery.identity.unwrap()).to_le_bytes());
    Packet::new(
        crate::telemetry_schema::data_type(STATUS_TYPE),
        &[crate::telemetry_schema::endpoint("GROUND_STATION")],
        sender,
        1,
        Arc::from(wire),
    )
    .unwrap()
}
/// Bench fault: replies arrive a few seconds late, after the next
/// background re-query, so every reply named a superseded nonce and was
/// rejected ("Expired or different recovery query"), and the 5 s launch
/// proof was valid only now and then. The reply to the superseded query now
/// still counts (from its own send time) and the proof outlasts the cycle.
#[tokio::test]
async fn a_late_reply_to_the_superseded_query_still_proves_the_board() {
    crate::telemetry_schema::initialize().unwrap();
    let state = crate::state::tests::test_app_state().await;
    let board = Board::ValveBoard;
    let at = index(board).unwrap();
    let revision = state.board_abort.query_revision(board);
    let old_sent = Stamp::now() - Duration::from_secs(4);
    {
        let mut inner = state.board_recovery.inner.lock().unwrap();
        inner.previous[at] = Some(Query {
            abort_revision: revision,
            nonce: 1,
            sent: old_sent,
            received: false,
        });
        inner.queries[at] = Some(Query {
            abort_revision: revision,
            nonce: 2,
            sent: Stamp::now(),
            received: false,
        });
    }
    assert_eq!(
        observe(&state, &status(&state, "VB", 1)),
        Ok(()),
        "the superseded query's late reply counts"
    );
    {
        let inner = state.board_recovery.inner.lock().unwrap();
        let row = inner.values[at].as_ref().unwrap();
        assert_eq!(row.value.nonce, 1);
        assert!(
            row.observed_after == old_sent,
            "proof dates from the old query's send time"
        );
        assert!(
            !inner.queries[at].as_ref().unwrap().received,
            "the current query is still pending"
        );
    }
    assert!(
        state.board_abort.masks().1
            & (1 << crate::board_abort::BOARDS
                .iter()
                .position(|b| *b == board)
                .unwrap())
            != 0,
        "a 4 s old proof is still within the launch proof window"
    );
    // A duplicate of the old reply never slides freshness; the current reply also counts.
    assert_eq!(observe(&state, &status(&state, "VB", 1)), Ok(()));
    assert_eq!(observe(&state, &status(&state, "VB", 2)), Ok(()));
    assert_eq!(
        state.board_recovery.inner.lock().unwrap().values[at]
            .as_ref()
            .unwrap()
            .value
            .nonce,
        2
    );
    // Once the current query is answered, an older reply is never taken.
    state.board_recovery.inner.lock().unwrap().previous[at] = Some(Query {
        abort_revision: revision,
        nonce: 3,
        sent: old_sent,
        received: false,
    });
    assert!(observe(&state, &status(&state, "VB", 3)).is_err());
    assert!(
        observe(&state, &status(&state, "VB", 99)).is_err(),
        "an unknown nonce is rejected"
    );
}
/// A board whose reply was lost is asked again well inside the launch
/// proof window, instead of after the whole QUERY_TTL.
/// Faithful bench run (S5=10, downlink lost): background readback
/// queries to RF/PB/FC were retransmitted about every 3 s and exhausted
/// their ordered retries every 5-7 s (197 BOARD_RECOVERY_REQUEST in 75 s)
/// while no reply ever arrived. Unanswered background queries now back
/// off per board, 3 -> 6 -> 12 -> 24 -> 30 s, and reset on any reply.
#[test]
fn unanswered_background_queries_back_off_per_board_and_reset_on_reply() {
    let start = WallInstant::now();
    let at = |s: u64| start + Duration::from_secs(s);
    // No unanswered queries: the normal two-second cadence.
    assert!(readonly_backoff_due(Some(start), at(2), 0));
    for (misses, wait) in [(1u8, 3u64), (2, 6), (3, 12), (4, 24), (5, 30), (9, 30)] {
        assert!(
            !readonly_backoff_due(Some(start), at(wait) - Duration::from_millis(1), misses),
            "{misses}"
        );
        assert!(
            readonly_backoff_due(Some(start), at(wait), misses),
            "{misses}"
        );
    }
    let sent = Stamp::now();
    let pending = Query {
        abort_revision: 0,
        nonce: 1,
        sent,
        received: false,
    };
    let answered = Query {
        received: true,
        ..pending
    };
    assert_eq!(next_readonly_misses(Some(&pending), 0), 1);
    assert_eq!(next_readonly_misses(Some(&pending), 3), 4);
    assert_eq!(next_readonly_misses(Some(&pending), 200), 200, "bounded");
    assert_eq!(
        next_readonly_misses(Some(&answered), 4),
        0,
        "a reply resets it"
    );
    assert_eq!(next_readonly_misses(None, 4), 0);
}
/// accept3-hitl (fadfdbc): VB/GB/DAQ background queries queued behind an
/// AV-bay query in the one ordered BOARD_RECOVERY_REQUEST stream and were
/// dropped with it when the radio exhausted its retries. Each loss counted
/// as a miss, so the boards were asked only every 12-30 s and their
/// readback expired while they kept sending heartbeats; an Abort then
/// showed 33-36 s late. An umbilical board the station plainly hears never
/// backs off; an AV-bay board, or an umbilical board gone quiet, still does.
#[test]
fn a_healthy_umbilical_board_never_backs_off() {
    for at in 3..7 {
        assert_eq!(effective_readonly_misses(at, true, false, 4), 0, "{at}");
        assert_eq!(effective_readonly_misses(at, false, false, 4), 4, "{at}");
    }
    for at in 0..3 {
        assert_eq!(effective_readonly_misses(at, true, false, 4), 4, "{at}");
    }
    assert_eq!(
        effective_readonly_misses(0, true, true, 4),
        0,
        "a reply resets it"
    );
}
#[test]
fn only_the_av_bay_link_is_held_after_an_abort() {
    for at in 0..7 {
        assert!(!link_held(at, false));
        assert_eq!(link_held(at, true), at < 3, "{at}");
    }
}
#[test]
fn an_unanswered_query_is_retried_inside_the_launch_proof_window() {
    assert!(QUERY_RETRY < crate::board_abort::PROOF_TTL);
    assert!(crate::board_abort::PROOF_TTL < READBACK_TTL);
}
