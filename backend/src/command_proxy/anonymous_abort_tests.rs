//! Anonymous manual Abort on the RRLS (GroundStation26 row 993, Rylan
//! 2026-12-30): when the station's anonymous command access allows Abort, an
//! anonymous or unnamed session's Abort is admitted on the RRLS exactly as on
//! the primary. Every other command still needs a named operator.

use super::handler_tests::{child, clients, configure};
use super::*;
use crate::auth::{AuthPrincipal, CalibrationAccess, CommandAccess, Permission, Permissions};

/// The station's accounts: one named operator, and anonymous access with
/// `anonymous_send` command permission limited to `anonymous_commands`.
fn accounts(state: &crate::state::AppState, anonymous_send: bool, anonymous_commands: &[&str]) {
    std::fs::write(
        state.auth.path(),
        serde_json::to_vec(&serde_json::json!({
            "version": 1,
            "anonymous": {"view_data": true, "send_commands": anonymous_send},
            "anonymous_command_access": {"allowed_commands": anonymous_commands},
            "users": [{
                "username": "operator",
                "password": {"salt_b64": "", "hash_b64": ""},
                "permissions": {"view_data": true, "send_commands": true},
                "command_access": {"allowed_commands": ["Abort", "ToggleAvBayUnderglow"]}
            }]
        }))
        .unwrap(),
    )
    .unwrap();
}

/// An RRLS that hears its primary, with the proxy available.
async fn listening_rrls() -> (
    crate::recording_export::tests::TestDirectory,
    Arc<crate::state::AppState>,
) {
    let (root, _, _) = super::tests::fixtures();
    let mesh = configure();
    let mut health = 7u32.to_le_bytes().to_vec();
    health.extend(20u32.to_le_bytes());
    health.push(1);
    let health = crate::rrls::encode(0, &health);
    {
        let mut mesh = mesh.lock().unwrap();
        let now = mesh.now();
        mesh.incoming(true, &health, now);
    }
    let state = crate::recording_export::tests::export_state(&root.0, false).await;
    {
        let mut broker = broker().lock().unwrap();
        broker.status.available = true;
        broker.status.supported_commands = vec!["ToggleAvBayUnderglow".into(), "Abort".into()];
    }
    (root, state)
}

fn abort() -> Operation {
    Operation::Command("Abort".into())
}

/// A session with no name that is not anonymous (no username on the row).
fn unnamed() -> AuthPrincipal {
    AuthPrincipal {
        roles: Vec::new(),
        username: None,
        permissions: Permissions {
            view_data: true,
            send_commands: true,
            ..Permissions::default()
        },
        expires_at_ms: None,
        anonymous: false,
        session_type: None,
        command_access: CommandAccess::default(),
        calibration_access: CalibrationAccess::default(),
    }
}

#[tokio::test]
async fn rrls_admits_an_anonymous_abort_when_anonymous_access_allows_it() {
    if !child(
        "command_proxy::anonymous_abort_tests::rrls_admits_an_anonymous_abort_when_anonymous_access_allows_it",
        "rrls",
    ) {
        return;
    }
    let (_root, state) = listening_rrls().await;
    accounts(&state, true, &[]);
    let anonymous = state
        .auth
        .authorize_token(&state.auth_db, None, Permission::SendCommands)
        .await
        .unwrap();
    assert!(anonymous.anonymous);
    assert_eq!(
        submit(&state, &anonymous, None, abort()).await.status(),
        StatusCode::ACCEPTED
    );
    assert!(
        state.manual_abort_intent.pending_epoch().is_some(),
        "the local stop is retained at once"
    );
    {
        let broker = broker().lock().unwrap();
        let pending = broker.pending.as_ref().expect("forwarded to the primary");
        assert_eq!(pending.operation, abort());
        assert_eq!(pending.actor, wire::ANONYMOUS_ACTOR, "marked anonymous");
        assert!(pending.token.is_empty(), "no credential is carried");
    }
    assert!(
        !serde_json::to_string(&status())
            .unwrap()
            .contains("operator")
    );
    // An unnamed session follows the same anonymous rule.
    broker().lock().unwrap().pending = None;
    let before = state.manual_abort_intent.pending_epoch().unwrap();
    assert_eq!(
        submit(&state, &unnamed(), Some("unnamed-token"), abort())
            .await
            .status(),
        StatusCode::ACCEPTED
    );
    assert!(state.manual_abort_intent.pending_epoch().unwrap() > before);
    assert_eq!(
        broker().lock().unwrap().pending.as_ref().unwrap().actor,
        wire::ANONYMOUS_ACTOR
    );
    // An allow-list naming Abort admits it too.
    accounts(&state, true, &["Abort"]);
    assert!(state.auth.anonymous_abort_refusal().is_none());
    // The HTTP command endpoint with no token reaches the same admission.
    let before = state.manual_abort_intent.pending_epoch().unwrap();
    let response = crate::web::send_command_entry(
        axum::extract::State(state.clone()),
        axum::http::HeaderMap::new(),
        Json(serde_json::json!("Abort")),
    )
    .await;
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    assert!(state.manual_abort_intent.pending_epoch().unwrap() > before);
    state.request_shutdown();
}

#[tokio::test]
async fn rrls_refuses_an_anonymous_abort_when_anonymous_access_does_not_allow_it() {
    if !child(
        "command_proxy::anonymous_abort_tests::rrls_refuses_an_anonymous_abort_when_anonymous_access_does_not_allow_it",
        "rrls",
    ) {
        return;
    }
    let (_root, state) = listening_rrls().await;
    // Anonymous command access off: the HTTP endpoint asks for a sign-in.
    accounts(&state, false, &[]);
    let response = crate::web::send_command_entry(
        axum::extract::State(state.clone()),
        axum::http::HeaderMap::new(),
        Json(serde_json::json!("Abort")),
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    // An unnamed session still needs a named operator.
    assert_eq!(
        submit(&state, &unnamed(), Some("unnamed-token"), abort())
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    // Anonymous commands on, but the allow-list leaves Abort out.
    accounts(&state, true, &["ToggleAvBayUnderglow"]);
    let anonymous = state
        .auth
        .authorize_token(&state.auth_db, None, Permission::SendCommands)
        .await
        .unwrap();
    assert_eq!(
        state.auth.anonymous_abort_refusal().as_deref(),
        Some("this station's anonymous command access does not allow Abort")
    );
    assert_eq!(
        submit(&state, &anonymous, None, abort()).await.status(),
        StatusCode::FORBIDDEN
    );
    assert!(state.manual_abort_intent.pending_epoch().is_none());
    assert!(broker().lock().unwrap().pending.is_none());
    state.request_shutdown();
}

#[tokio::test]
async fn rrls_anonymous_access_widens_no_other_command_and_named_sessions_are_unchanged() {
    if !child(
        "command_proxy::anonymous_abort_tests::rrls_anonymous_access_widens_no_other_command_and_named_sessions_are_unchanged",
        "rrls",
    ) {
        return;
    }
    let (_root, state) = listening_rrls().await;
    accounts(&state, true, &[]);
    let anonymous = state
        .auth
        .authorize_token(&state.auth_db, None, Permission::SendCommands)
        .await
        .unwrap();
    for principal in [&anonymous, &unnamed()] {
        assert!(
            submit(
                &state,
                principal,
                None,
                Operation::Command("ToggleAvBayUnderglow".into())
            )
            .await
            .status()
            .is_client_error(),
            "a non-Abort command still needs a named operator"
        );
    }
    assert!(broker().lock().unwrap().pending.is_none());
    // A named operator's Abort carries the operator and the session token.
    sqlx::query("INSERT INTO auth_sessions(token,username,session_type,can_view_data,can_send_commands,allowed_commands_json,created_at_ms,expires_at_ms) VALUES (?,'operator','password',1,1,'[]',0,9223372036854775807)").bind(crate::auth::session_row_key("fixture-token"))
        .execute(&state.auth_db).await.unwrap();
    let named = state
        .auth
        .authorize_token(
            &state.auth_db,
            Some("fixture-token"),
            Permission::SendCommands,
        )
        .await
        .unwrap();
    assert_eq!(
        submit(&state, &named, Some("wrong-token"), abort())
            .await
            .status(),
        StatusCode::FORBIDDEN,
        "a named session is still re-checked against its own token"
    );
    assert!(state.manual_abort_intent.pending_epoch().is_none());
    assert_eq!(
        submit(&state, &named, Some("fixture-token"), abort())
            .await
            .status(),
        StatusCode::ACCEPTED
    );
    {
        let broker = broker().lock().unwrap();
        let pending = broker.pending.as_ref().unwrap();
        assert_eq!(pending.actor, "operator");
        assert_eq!(pending.token, "fixture-token");
    }
    state.request_shutdown();
}

#[tokio::test]
async fn primary_runs_an_anonymous_rrls_abort_only_under_its_own_anonymous_access() {
    if !child(
        "command_proxy::anonymous_abort_tests::primary_runs_an_anonymous_rrls_abort_only_under_its_own_anonymous_access",
        "primary",
    ) {
        return;
    }
    let (root, p, r) = super::tests::fixtures();
    let mesh = configure();
    let pv = {
        let m = mesh.lock().unwrap();
        m.command_proxy_transport(m.now()).unwrap()
    };
    let (mut primary, rr, rv) = clients(&p, &r, pv);
    let mut seal = |id: u8, name: &str| {
        let bytes = rr
            .request(
                &r,
                rv,
                crate::station_mode::local_mode(),
                [id; 16],
                wire::ANONYMOUS_ACTOR.into(),
                Operation::Command(name.into()),
            )
            .unwrap();
        let Ok(Received::Execute(work)) =
            primary.receive(&p, pv, crate::station_mode::local_mode(), &bytes)
        else {
            panic!("signed execution")
        };
        work
    };
    let mut state = crate::recording_export::tests::export_state(&root.0, false).await;
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    Arc::get_mut(&mut state).unwrap().cmd_tx = tx;
    state.action_policy.lock().unwrap().software_buttons_enabled = true;
    // Off here: the anonymous Abort is denied and nothing is retained.
    accounts(&state, false, &[]);
    assert_eq!(
        execute_primary(state.clone(), &seal(1, "Abort")).await,
        Outcome::Denied
    );
    accounts(&state, true, &["ToggleAvBayUnderglow"]);
    assert_eq!(
        execute_primary(state.clone(), &seal(2, "Abort")).await,
        Outcome::Denied
    );
    assert!(state.manual_abort_intent.pending_epoch().is_none());
    // The marker never runs another command, whatever anonymous access allows.
    assert_eq!(
        execute_primary(state.clone(), &seal(3, "ToggleAvBayUnderglow")).await,
        Outcome::Denied
    );
    assert!(rx.try_recv().is_err());
    // On here: the Abort is retained as the primary's manual stop.
    accounts(&state, true, &["Abort"]);
    assert_eq!(
        execute_primary(state.clone(), &seal(4, "Abort")).await,
        Outcome::Queued
    );
    assert!(state.manual_abort_intent.pending_epoch().is_some());
    // A real account under the reserved name is skipped at load: the marker
    // never runs as that account, and a refusal is reported to the operators.
    reserved_accounts(&state, false);
    assert!(
        state
            .auth
            .paired_proxy_actor(wire::ANONYMOUS_ACTOR, Permission::SendCommands)
            .is_err()
    );
    let mut warnings = state.warnings_tx.subscribe();
    assert_eq!(
        execute_primary(state.clone(), &seal(5, "Abort")).await,
        Outcome::Denied
    );
    assert!(
        warnings
            .try_recv()
            .unwrap()
            .message
            .contains(
                "Primary refused an Abort the RRLS sent for an anonymous session: anonymous access on this station has no command permission"
            )
    );
    // The notice gives the real reason: here, users.json cannot be loaded.
    std::fs::write(state.auth.path(), b"{ not json").unwrap();
    assert_eq!(
        execute_primary(state.clone(), &seal(6, "Abort")).await,
        Outcome::Denied
    );
    assert!(
        warnings
            .try_recv()
            .unwrap()
            .message
            .contains("failed to load users.json")
    );
    state.request_shutdown();
}

/// Accounts that include real entries under the reserved anonymous name, with
/// anonymous command access `anonymous_send` (every command allowed).
fn reserved_accounts(state: &crate::state::AppState, anonymous_send: bool) {
    let account = |name: &str| {
        serde_json::json!({
            "username": name,
            "password": {"salt_b64": "", "hash_b64": ""},
            "permissions": {"view_data": true, "send_commands": true},
            "command_access": {"allowed_commands": ["Abort"]}
        })
    };
    std::fs::write(
        state.auth.path(),
        serde_json::to_vec(&serde_json::json!({
            "version": 1,
            "anonymous": {"view_data": true, "send_commands": anonymous_send},
            "users": [account("(anonymous)"), account("(ANONYMOUS)"), account("operator")]
        }))
        .unwrap(),
    )
    .unwrap();
}

fn messages(warnings: &mut tokio::sync::broadcast::Receiver<crate::web::WarningMsg>) -> String {
    let mut all = String::new();
    while let Ok(warning) = warnings.try_recv() {
        all.push_str(&warning.message);
        all.push('\n');
    }
    all
}

#[tokio::test]
async fn an_admitted_anonymous_abort_is_never_dropped_and_a_named_abort_replaces_it() {
    if !child(
        "command_proxy::anonymous_abort_tests::an_admitted_anonymous_abort_is_never_dropped_and_a_named_abort_replaces_it",
        "rrls",
    ) {
        return;
    }
    let (_root, state) = listening_rrls().await;
    let mut warnings = state.warnings_tx.subscribe();
    accounts(&state, true, &[]);
    assert_eq!(
        submit(&state, &unnamed(), None, abort()).await.status(),
        StatusCode::ACCEPTED
    );
    assert!(
        messages(&mut warnings).contains("RRLS admitted an Abort from an anonymous session"),
        "the admission is reported to the operators"
    );
    let anonymous = broker().lock().unwrap().pending.clone().unwrap();
    assert_eq!(anonymous.actor, wire::ANONYMOUS_ACTOR);
    // The setting flipped after admission: the forward still goes out.
    accounts(&state, false, &[]);
    assert!(super::start::copy_authorized(&state, &anonymous).await);
    // users.json unreadable after admission (mid-write, parse error): still.
    std::fs::write(state.auth.path(), b"{ not json").unwrap();
    assert!(super::start::copy_authorized(&state, &anonymous).await);
    // A named Abort's copies are not re-checked either (row 1011); any other
    // named request still re-checks its session, which fails here.
    let named_copy = Pending {
        actor: "operator".into(),
        token: "fixture-token".into(),
        ..anonymous.clone()
    };
    assert!(super::start::copy_authorized(&state, &named_copy).await);
    let named_toggle = Pending {
        operation: Operation::Command("ToggleAvBayUnderglow".into()),
        ..named_copy.clone()
    };
    assert!(!super::start::copy_authorized(&state, &named_toggle).await);
    // A refused anonymous Abort is reported too.
    accounts(&state, false, &[]);
    assert_eq!(
        submit(&state, &unnamed(), None, abort()).await.status(),
        StatusCode::FORBIDDEN
    );
    assert!(messages(&mut warnings).contains("RRLS refused an Abort from an anonymous session"));
    assert_eq!(
        broker().lock().unwrap().pending.as_ref().unwrap().id,
        anonymous.id,
        "the admitted anonymous Abort is still pending"
    );
    // A named operator's Abort replaces the pending anonymous one, so the
    // primary decides it under the named account.
    sqlx::query("INSERT INTO auth_sessions(token,username,session_type,can_view_data,can_send_commands,allowed_commands_json,created_at_ms,expires_at_ms) VALUES (?,'operator','password',1,1,'[]',0,9223372036854775807)").bind(crate::auth::session_row_key("fixture-token"))
        .execute(&state.auth_db).await.unwrap();
    let named = state
        .auth
        .authorize_token(
            &state.auth_db,
            Some("fixture-token"),
            Permission::SendCommands,
        )
        .await
        .unwrap();
    assert_eq!(
        submit(&state, &named, Some("fixture-token"), abort())
            .await
            .status(),
        StatusCode::ACCEPTED
    );
    let replaced = broker().lock().unwrap().pending.clone().unwrap();
    assert_eq!(replaced.actor, "operator");
    assert_eq!(replaced.token, "fixture-token");
    assert_ne!(
        replaced.id, anonymous.id,
        "a new request: the contents differ"
    );
    assert_eq!(status().last.unwrap().phase, "superseded_by_abort");
    assert!(super::start::copy_authorized(&state, &replaced).await);
    // A later anonymous press keeps the named request.
    accounts(&state, true, &[]);
    assert_eq!(
        submit(&state, &unnamed(), None, abort()).await.status(),
        StatusCode::ACCEPTED
    );
    assert_eq!(
        broker().lock().unwrap().pending.as_ref().unwrap().id,
        replaced.id
    );
    state.request_shutdown();
}

#[tokio::test]
async fn a_reserved_name_account_is_skipped_at_load_and_its_abort_still_goes_through() {
    if !child(
        "command_proxy::anonymous_abort_tests::a_reserved_name_account_is_skipped_at_load_and_its_abort_still_goes_through",
        "rrls",
    ) {
        return;
    }
    let (_root, state) = listening_rrls().await;
    reserved_accounts(&state, false);
    let users = state.auth.load_users_file().unwrap().users;
    assert_eq!(
        users
            .iter()
            .map(|user| user.username.as_str())
            .collect::<Vec<_>>(),
        ["operator"],
        "the reserved entries are skipped, the rest of the file loads"
    );
    assert!(
        state
            .auth
            .paired_proxy_actor("(Anonymous)", Permission::SendCommands)
            .is_err()
    );
    // Belt and braces: a session that still carries the reserved name has its
    // Abort admitted (forwarded as the anonymous actor), even with anonymous
    // command access off; its other commands are still refused.
    let reserved = AuthPrincipal {
        username: Some("(Anonymous)".into()),
        ..unnamed()
    };
    assert_eq!(
        submit(&state, &reserved, Some("reserved-token"), abort())
            .await
            .status(),
        StatusCode::ACCEPTED
    );
    assert!(state.manual_abort_intent.pending_epoch().is_some());
    assert_eq!(
        broker().lock().unwrap().pending.as_ref().unwrap().actor,
        wire::ANONYMOUS_ACTOR
    );
    broker().lock().unwrap().pending = None;
    assert!(
        submit(
            &state,
            &reserved,
            Some("reserved-token"),
            Operation::Command("ToggleAvBayUnderglow".into())
        )
        .await
        .status()
        .is_client_error()
    );
    assert!(broker().lock().unwrap().pending.is_none());
    state.request_shutdown();
}

/// The RRLS worker's authorization step before the next radio copy of the
/// pending request (start.rs): a revoked request ends via `finish_revoked_at`.
async fn copy_step(state: &crate::state::AppState) {
    let pending = broker().lock().unwrap().pending.clone().unwrap();
    if !super::start::copy_authorized(state, &pending).await {
        finish_revoked_at(
            &pending,
            ResumeAt {
                session: pending.session,
                sequence: pending.sequence,
                created_at: pending.created_at,
            },
        );
    }
}

async fn named_session(state: &crate::state::AppState) -> AuthPrincipal {
    sqlx::query("INSERT INTO auth_sessions(token,username,session_type,can_view_data,can_send_commands,allowed_commands_json,created_at_ms,expires_at_ms) VALUES (?,'operator','password',1,1,'[]',0,9223372036854775807)").bind(crate::auth::session_row_key("fixture-token"))
        .execute(&state.auth_db).await.unwrap();
    state
        .auth
        .authorize_token(
            &state.auth_db,
            Some("fixture-token"),
            Permission::SendCommands,
        )
        .await
        .unwrap()
}

async fn revoke_session(state: &crate::state::AppState) {
    sqlx::query("DELETE FROM auth_sessions")
        .execute(&state.auth_db)
        .await
        .unwrap();
}

/// After the named request ended, the held anonymous Abort is the one
/// pending request: a fresh id, nothing sent yet, nothing held any more, and
/// its copies always authorized.
async fn anonymous_resumed(state: &crate::state::AppState, named: [u8; 16]) {
    let (pending, held) = {
        let broker = broker().lock().unwrap();
        (broker.pending.clone(), broker.abort_fallback.is_some())
    };
    let pending = pending.expect("the anonymous Abort resumed");
    assert_eq!(pending.actor, wire::ANONYMOUS_ACTOR);
    assert_eq!(pending.operation, abort());
    assert_ne!(pending.id, named);
    assert_eq!(pending.attempts, 0);
    assert!(!held, "never two active requests");
    assert_eq!(status().pending.unwrap().request_id, hex(&pending.id));
    assert!(super::start::copy_authorized(state, &pending).await);
    copy_step(state).await;
    assert_eq!(
        broker().lock().unwrap().pending.as_ref().unwrap().id,
        pending.id,
        "the resumed forward keeps going"
    );
}

/// Accounts where the named operator can no longer send Abort: disabled, or
/// its allow-list without Abort.
fn operator_revoked(state: &crate::state::AppState, disabled: bool) {
    std::fs::write(
        state.auth.path(),
        serde_json::to_vec(&serde_json::json!({
            "version": 1,
            "anonymous": {"view_data": true, "send_commands": true},
            "users": [{
                "username": "operator",
                "password": {"salt_b64": "", "hash_b64": ""},
                "permissions": {"view_data": true, "send_commands": true},
                "command_access": {"allowed_commands": if disabled { vec!["Abort"] } else { vec!["ToggleAvBayUnderglow"] }},
                "disabled": disabled
            }]
        }))
        .unwrap(),
    )
    .unwrap();
}

/// Every revocation after admission: the named Abort is still the pending
/// request after each copy step, and its copies are always authorized.
async fn named_abort_survives_revocation(state: &crate::state::AppState, named: [u8; 16]) {
    for step in 0..4 {
        match step {
            0 => revoke_session(state).await,
            1 => operator_revoked(state, true),
            2 => operator_revoked(state, false),
            _ => std::fs::write(state.auth.path(), b"{ not json").unwrap(),
        }
        let pending = broker().lock().unwrap().pending.clone().unwrap();
        assert!(super::start::copy_authorized(state, &pending).await);
        copy_step(state).await;
        assert_eq!(
            broker().lock().unwrap().pending.as_ref().unwrap().id,
            named,
            "the named Abort keeps every copy (step {step})"
        );
    }
}

#[tokio::test]
async fn a_named_abort_revoked_after_admission_keeps_every_copy() {
    if !child(
        "command_proxy::anonymous_abort_tests::a_named_abort_revoked_after_admission_keeps_every_copy",
        "rrls",
    ) {
        return;
    }
    let (_root, state) = listening_rrls().await;
    accounts(&state, true, &[]);
    let named = named_session(&state).await;
    assert_eq!(
        submit(&state, &named, Some("fixture-token"), abort())
            .await
            .status(),
        StatusCode::ACCEPTED
    );
    let first = broker().lock().unwrap().pending.clone().unwrap();
    assert_eq!(first.actor, "operator");
    named_abort_survives_revocation(&state, first.id).await;
    assert!(broker().lock().unwrap().abort_fallback.is_none());
    finish_pending(first.id, "accepted_by_primary", true, None);
    assert!(broker().lock().unwrap().pending.is_none());
    // A named request other than Abort is still re-checked and ends.
    accounts(&state, true, &[]);
    let named = named_session(&state).await;
    assert_eq!(
        submit(
            &state,
            &named,
            Some("fixture-token"),
            Operation::Command("ToggleAvBayUnderglow".into())
        )
        .await
        .status(),
        StatusCode::ACCEPTED
    );
    revoke_session(&state).await;
    copy_step(&state).await;
    assert!(broker().lock().unwrap().pending.is_none());
    assert_eq!(status().last.unwrap().phase, "denied");
    state.request_shutdown();
}

#[tokio::test]
async fn a_named_abort_refused_at_admission_is_still_refused() {
    if !child(
        "command_proxy::anonymous_abort_tests::a_named_abort_refused_at_admission_is_still_refused",
        "rrls",
    ) {
        return;
    }
    let (_root, state) = listening_rrls().await;
    accounts(&state, false, &[]);
    let named = named_session(&state).await;
    for revoke in 0..3 {
        match revoke {
            0 => revoke_session(&state).await,
            1 => operator_revoked(&state, true),
            _ => operator_revoked(&state, false),
        }
        assert_eq!(
            submit(&state, &named, Some("fixture-token"), abort())
                .await
                .status(),
            StatusCode::FORBIDDEN,
            "refused at admission (case {revoke})"
        );
        if revoke == 0 {
            accounts(&state, false, &[]);
            named_session(&state).await;
        }
    }
    assert!(state.manual_abort_intent.pending_epoch().is_none());
    assert!(broker().lock().unwrap().pending.is_none());
    state.request_shutdown();
}

#[tokio::test]
async fn a_held_anonymous_abort_stays_held_while_the_named_one_keeps_going() {
    if !child(
        "command_proxy::anonymous_abort_tests::a_held_anonymous_abort_stays_held_while_the_named_one_keeps_going",
        "rrls",
    ) {
        return;
    }
    let (_root, state) = listening_rrls().await;
    // Anonymous first, then the named operator supersedes it; and the
    // reverse order. Revocation never ends the named Abort, so the held
    // anonymous one stays held, never sent alongside it.
    for anonymous_first in [true, false] {
        accounts(&state, true, &[]);
        let named = named_session(&state).await;
        if anonymous_first {
            let _ = submit(&state, &unnamed(), None, abort()).await;
        }
        let _ = submit(&state, &named, Some("fixture-token"), abort()).await;
        if !anonymous_first {
            let _ = submit(&state, &unnamed(), None, abort()).await;
        }
        let pending = broker().lock().unwrap().pending.clone().unwrap();
        assert_eq!(pending.actor, "operator");
        named_abort_survives_revocation(&state, pending.id).await;
        assert_eq!(
            broker()
                .lock()
                .unwrap()
                .abort_fallback
                .as_ref()
                .unwrap()
                .actor,
            wire::ANONYMOUS_ACTOR
        );
        finish_pending(pending.id, "accepted_by_primary", true, None);
        let broker = broker().lock().unwrap();
        assert!(broker.pending.is_none() && broker.abort_fallback.is_none());
    }
    // `finish_revoked_at` itself still hands over to a held Abort, should a
    // re-checked request ever end with one behind it.
    accounts(&state, true, &[]);
    let named = named_session(&state).await;
    let first = press_both(&state, &named).await;
    finish_revoked_at(
        &first,
        ResumeAt {
            session: first.session,
            sequence: first.sequence,
            created_at: first.created_at,
        },
    );
    anonymous_resumed(&state, first.id).await;
    state.request_shutdown();
}

#[tokio::test]
async fn the_primary_still_authorizes_a_named_rrls_abort_on_receipt() {
    if !child(
        "command_proxy::anonymous_abort_tests::the_primary_still_authorizes_a_named_rrls_abort_on_receipt",
        "primary",
    ) {
        return;
    }
    let (root, p, r) = super::tests::fixtures();
    let mesh = configure();
    let pv = {
        let m = mesh.lock().unwrap();
        m.command_proxy_transport(m.now()).unwrap()
    };
    let (mut primary, rr, rv) = clients(&p, &r, pv);
    let mut seal = |id: u8| {
        let bytes = rr
            .request(
                &r,
                rv,
                crate::station_mode::local_mode(),
                [id; 16],
                "operator".into(),
                abort(),
            )
            .unwrap();
        let Ok(Received::Execute(work)) =
            primary.receive(&p, pv, crate::station_mode::local_mode(), &bytes)
        else {
            panic!("signed execution")
        };
        work
    };
    let mut state = crate::recording_export::tests::export_state(&root.0, false).await;
    let (tx, _rx) = tokio::sync::mpsc::channel(1);
    Arc::get_mut(&mut state).unwrap().cmd_tx = tx;
    // The primary's own account check: disabled, or without Abort, refuses.
    operator_revoked(&state, true);
    assert_eq!(
        execute_primary(state.clone(), &seal(1)).await,
        Outcome::Denied
    );
    operator_revoked(&state, false);
    assert_eq!(
        execute_primary(state.clone(), &seal(2)).await,
        Outcome::Denied
    );
    assert!(state.manual_abort_intent.pending_epoch().is_none());
    accounts(&state, false, &[]);
    assert_eq!(
        execute_primary(state.clone(), &seal(3)).await,
        Outcome::Queued
    );
    assert!(state.manual_abort_intent.pending_epoch().is_some());
    state.request_shutdown();
}

/// An anonymous Abort, then a named one: the named one pending, the other held.
async fn press_both(state: &Arc<crate::state::AppState>, named: &AuthPrincipal) -> Pending {
    let _ = submit(state, &unnamed(), None, abort()).await;
    let _ = submit(state, named, Some("fixture-token"), abort()).await;
    let pending = broker().lock().unwrap().pending.clone().unwrap();
    assert_eq!(pending.actor, "operator");
    assert!(broker().lock().unwrap().abort_fallback.is_some());
    pending
}

#[tokio::test]
async fn a_primary_refusal_of_the_named_abort_resumes_the_held_anonymous_one() {
    if !child(
        "command_proxy::anonymous_abort_tests::a_primary_refusal_of_the_named_abort_resumes_the_held_anonymous_one",
        "rrls",
    ) {
        return;
    }
    let (_root, state) = listening_rrls().await;
    accounts(&state, true, &[]);
    let named = named_session(&state).await;
    // The primary's signed "Denied" for the named Abort, through the same
    // result handling the RRLS worker runs: the held anonymous one takes
    // over, restamped from the current link view (a full reply window).
    let first = press_both(&state, &named).await;
    let at = ResumeAt {
        session: first.session,
        sequence: first.sequence.wrapping_add(40),
        created_at: first.created_at + 5_000,
    };
    finish_result(first.id, &Outcome::Denied, at);
    let last = status().last.unwrap();
    assert_eq!(last.request_id, hex(&first.id));
    assert_eq!(last.phase, "rejected_by_primary");
    let resumed = broker().lock().unwrap().pending.clone().unwrap();
    assert_eq!(resumed.sequence, at.sequence);
    assert_eq!(resumed.created_at, at.created_at);
    anonymous_resumed(&state, first.id).await;
    let id = broker().lock().unwrap().pending.as_ref().unwrap().id;
    finish_result(id, &Outcome::Queued, at);
    assert!(broker().lock().unwrap().pending.is_none());
    // Accepted, or ended any other way: the held one is discarded.
    for outcome in [Outcome::Queued, Outcome::Stale, Outcome::Unavailable] {
        let named_request = press_both(&state, &named).await;
        finish_result(named_request.id, &outcome, at);
        let broker = broker().lock().unwrap();
        assert!(broker.pending.is_none() && broker.abort_fallback.is_none());
    }
    // The Abort always wins: a non-Abort request found pending when the held
    // Abort resumes is superseded, never the Abort.
    let held = {
        let _ = submit(&state, &unnamed(), None, abort()).await;
        let mut broker = broker().lock().unwrap();
        let held = broker.pending.take().unwrap();
        broker.pending = Some(Pending {
            operation: Operation::Command("ToggleAvBayUnderglow".into()),
            actor: "operator".into(),
            ..held.clone()
        });
        held
    };
    {
        let mut broker = broker().lock().unwrap();
        super::execute::resume_held_abort(&mut broker, held.clone(), at);
        let pending = broker.pending.as_ref().unwrap();
        assert_eq!(pending.operation, abort());
        assert_eq!(pending.actor, wire::ANONYMOUS_ACTOR);
        assert_eq!(
            broker.status.last.as_ref().unwrap().phase,
            "superseded_by_abort"
        );
        // An Abort already pending behind a named one keeps the held one held.
        let named_abort = Pending {
            actor: "operator".into(),
            ..pending.clone()
        };
        broker.pending = Some(named_abort.clone());
        super::execute::resume_held_abort(&mut broker, held, at);
        assert_eq!(broker.pending.as_ref().unwrap().id, named_abort.id);
        assert!(broker.abort_fallback.is_some());
    }
    state.request_shutdown();
}

#[tokio::test]
async fn an_unknown_named_abort_visibly_discards_the_held_anonymous_press() {
    if !child(
        "command_proxy::anonymous_abort_tests::an_unknown_named_abort_visibly_discards_the_held_anonymous_press",
        "rrls",
    ) {
        return;
    }
    let (_root, state) = listening_rrls().await;
    accounts(&state, true, &[]);
    for anonymous_first in [true, false] {
        let named = named_session(&state).await;
        if anonymous_first {
            let _ = submit(&state, &unnamed(), None, abort()).await;
        }
        let _ = submit(&state, &named, Some("fixture-token"), abort()).await;
        // The held press already did its local stop and radio egress at
        // admission: the manual stop intent is raised by every press.
        let before = state.manual_abort_intent.epoch();
        if !anonymous_first {
            let _ = submit(&state, &unnamed(), None, abort()).await;
            assert!(state.manual_abort_intent.epoch() > before);
        }
        let named_request = broker().lock().unwrap().pending.clone().unwrap();
        assert_eq!(named_request.actor, "operator");
        let held = status().held.expect("the held press is shown");
        assert_eq!(held.phase, "held_behind_named_abort");
        assert!(
            held.error
                .unwrap()
                .contains("resumes if the primary refuses the named one")
        );
        // The worker's lost-reply end of the named Abort (start.rs).
        finish_pending(
            named_request.id,
            "unknown",
            false,
            Some(
                "Primary response was not confirmed; inspect actual state before retrying.".into(),
            ),
        );
        let now = status();
        let discarded = now.held.expect("the discard is shown");
        assert_eq!(discarded.phase, "discarded");
        assert_eq!(discarded.request_id, held.request_id);
        let text = discarded.error.unwrap();
        assert!(text.contains("unknown outcome"), "{text}");
        assert!(text.contains("was not sent"), "{text}");
        assert!(text.contains("press ABORT again"), "{text}");
        let last = now.last.unwrap();
        assert_eq!(last.request_id, hex(&named_request.id));
        assert_eq!(last.phase, "unknown");
        let text = last.error.unwrap();
        assert!(
            text.starts_with("Primary response was not confirmed"),
            "{text}"
        );
        assert!(
            text.contains("An anonymous ABORT press held behind it was discarded and not sent"),
            "{text}"
        );
        {
            let broker = broker().lock().unwrap();
            assert!(broker.pending.is_none() && broker.abort_fallback.is_none());
        }
        revoke_session(&state).await;
    }
    // An accepted named Abort discards the held press without a notice.
    let named = named_session(&state).await;
    let first = press_both(&state, &named).await;
    finish_pending(first.id, "accepted_by_primary", true, None);
    let now = status();
    assert!(now.held.is_none());
    assert!(now.last.unwrap().error.is_none());
    // A notice left by a discard clears with the next request.
    let second = press_both(&state, &named).await;
    finish_pending(second.id, "unknown", false, None);
    assert_eq!(status().held.unwrap().phase, "discarded");
    assert_eq!(
        submit(
            &state,
            &named,
            Some("fixture-token"),
            Operation::Command("ToggleAvBayUnderglow".into())
        )
        .await
        .status(),
        StatusCode::ACCEPTED
    );
    assert!(status().held.is_none());
    state.request_shutdown();
}
