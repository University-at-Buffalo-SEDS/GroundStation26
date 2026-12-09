use super::*;

/// The module keeps one process-wide episode: these steps run in one test.
#[test]
fn only_this_abort_stamps_confirm_and_the_first_confirmation_counts() {
    begin_at_for_test(7, 1_000);
    note_token(0);
    note_token(111);
    note_token(222);
    note_token(111);
    assert!(is_token(111) && is_token(222));
    assert!(!is_token(0), "a plain push (nonce 0) never confirms");
    assert!(!is_token(333), "a stamp of no write of this Abort");
    // The same epoch again (a refused publish retried) keeps the stamps.
    begin_at(7, 5_000);
    assert!(is_token(111));
    assert_eq!(press_ms(), Some(1_000));
    // Acknowledged, then confirmed by the board's own report.
    assert!(update(Board::FlightComputer, 1_300, |row, after| {
        row.acknowledged_ms.get_or_insert(after);
    }));
    assert!(update(Board::FlightComputer, 1_900, |row, after| {
        if row.confirmed_ms.is_none() {
            row.confirmed_ms = Some(after);
            row.by_readback = false;
        }
    }));
    // A later readback does not move the first confirmation.
    assert!(!update(Board::FlightComputer, 2_500, |row, after| {
        if row.confirmed_ms.is_none() {
            row.confirmed_ms = Some(after);
            row.by_readback = true;
        }
    }));
    assert_eq!(confirmed_mask(), 0b010);
    let snap = snapshot(0b111).unwrap();
    assert_eq!((snap.epoch, snap.sent_ms), (7, 1_000));
    let fc = snap.boards.iter().find(|row| row.board == "FC").unwrap();
    assert_eq!(fc.stage, "confirmed");
    assert_eq!(
        (fc.acknowledged_ms, fc.confirmed_ms),
        (Some(300), Some(900))
    );
    assert_eq!(fc.confirmed_by.as_deref(), Some("board_report"));
    let rf = snap.boards.iter().find(|row| row.board == "RF").unwrap();
    assert_eq!((rf.stage.as_str(), rf.confirmed_ms), ("sent", None));
    assert_eq!(snap.boards.len(), 3, "only the boards in scope");
    // A new press: the old stamps no longer confirm anything.
    begin_at(8, 9_000);
    assert!(!is_token(111) && !is_token(222));
    assert_eq!(confirmed_mask(), 0);
    for i in 0..(MAX_TOKENS as u64 + 4) {
        note_token(1_000 + i);
    }
    assert!(!is_token(1_000), "the oldest stamp goes first");
    assert!(is_token(1_000 + MAX_TOKENS as u64 + 3));
}
