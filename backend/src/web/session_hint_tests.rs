//! Synthetic saved account fixtures exercise the WebSocket's own event source and frame.
use super::next_session_hint;
use crate::auth::{AuthManager, AuthPrincipal, StreamRole, UserRecord};
use crate::recording_export::tests::TestDirectory;
use futures::FutureExt;
use std::path::Path;
use tokio::sync::watch;

fn fixture(directory: &Path) -> AuthManager {
    let auth = AuthManager::new(directory.join("session-hint-fixture.json"));
    let user = |name: &str| -> UserRecord {
        // The update API requires a record. These placeholders cannot authenticate.
        serde_json::from_value(serde_json::json!({
            "username": name, "password": {"salt_b64": "", "hash_b64": ""}
        }))
        .unwrap()
    };
    auth.update_users(|config| {
        config.users = vec![user("paper"), user("index")];
        Ok(())
    })
    .unwrap();
    auth
}

fn principal(username: Option<&str>, session_type: &str) -> AuthPrincipal {
    AuthPrincipal {
        username: username.map(str::to_owned),
        session_type: Some(session_type.to_owned()),
        roles: Vec::new(),
        permissions: Default::default(),
        expires_at_ms: None,
        anonymous: false,
        command_access: Default::default(),
        calibration_access: Default::default(),
    }
}

fn take_hint(subscription: &mut Option<watch::Receiver<()>>) {
    let wire = next_session_hint(subscription)
        .now_or_never()
        .expect("a saved change should already be visible")
        .expect("the subscribed channel should remain open");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&wire).unwrap(),
        serde_json::json!({"ty": "SessionChanged"})
    );
    assert!(next_session_hint(subscription).now_or_never().is_none());
}

#[test]
fn saved_role_permission_and_removal_signal_only_the_affected_app_sessions() {
    let directory = TestDirectory::new();
    let auth = fixture(&directory.0);
    let mut app = auth.subscribe_session_changes(&principal(Some("paper"), "session"));
    let mut remembered = auth.subscribe_session_changes(&principal(Some("PAPER"), "remembered"));
    let mut other = auth.subscribe_session_changes(&principal(Some("index"), "session"));

    auth.clone()
        .update_users(|config| {
            config.users[0].roles.push(StreamRole::StreamViewer);
            Ok(())
        })
        .unwrap();
    let saved = AuthManager::new(auth.path().into())
        .load_users_file()
        .unwrap();
    assert_eq!(saved.users[0].roles, [StreamRole::StreamViewer]);
    take_hint(&mut app);
    take_hint(&mut remembered);
    assert!(next_session_hint(&mut other).now_or_never().is_none());

    auth.update_users(|config| {
        config.users[1].permissions.view_data = true;
        Ok(())
    })
    .unwrap();
    assert!(
        auth.load_users_file().unwrap().users[1]
            .permissions
            .view_data
    );
    take_hint(&mut other);
    assert!(next_session_hint(&mut app).now_or_never().is_none());
    assert!(next_session_hint(&mut remembered).now_or_never().is_none());

    auth.update_users(|config| {
        config.users.remove(0);
        Ok(())
    })
    .unwrap();
    take_hint(&mut app);
    take_hint(&mut remembered);
    assert!(next_session_hint(&mut other).now_or_never().is_none());
}

#[test]
fn anonymous_unnamed_and_scoped_peers_never_subscribe() {
    let directory = TestDirectory::new();
    let auth = fixture(&directory.0);
    let mut anonymous = principal(Some("paper"), "session");
    anonymous.anonymous = true;
    for peer in [
        anonymous,
        principal(None, "session"),
        principal(Some("paper"), "watch"),
        principal(Some("paper"), "other"),
    ] {
        let mut receiver = auth.subscribe_session_changes(&peer);
        assert!(receiver.is_none());
        assert!(next_session_hint(&mut receiver).now_or_never().is_none());
    }
}

#[test]
fn unchanged_or_rejected_edits_leave_subscribers_quiet() {
    let directory = TestDirectory::new();
    let auth = fixture(&directory.0);
    auth.update_users(|config| {
        config.users[0].roles = vec![StreamRole::StreamMaster, StreamRole::StreamViewer];
        Ok(())
    })
    .unwrap();
    let mut app = auth.subscribe_session_changes(&principal(Some("paper"), "session"));
    auth.update_users(|_| Ok(())).unwrap();
    auth.update_users(|config| {
        config.users[0].roles.reverse();
        Ok(())
    })
    .unwrap();
    let result = auth.update_users(|config| {
        config.users[0].disabled = true;
        Err::<(), _>("synthetic edit rejected".to_owned())
    });
    assert!(result.is_err());
    assert!(!auth.load_users_file().unwrap().users[0].disabled);
    assert!(next_session_hint(&mut app).now_or_never().is_none());
}

#[test]
fn failed_save_preserves_the_stored_record_and_sends_no_hint() {
    let directory = TestDirectory::new();
    let source = directory.0.join("working");
    let moved = directory.0.join("relocated");
    let auth = fixture(&source);
    let mut app = auth.subscribe_session_changes(&principal(Some("paper"), "session"));
    let result = auth.update_users(|config| {
        config.users[0].disabled = true;
        // Remove the save destination after the manager has read its fixture.
        std::fs::rename(&source, &moved).unwrap();
        Ok(())
    });
    assert!(result.is_err());
    std::fs::rename(&moved, &source).unwrap();
    assert!(!auth.load_users_file().unwrap().users[0].disabled);
    assert!(next_session_hint(&mut app).now_or_never().is_none());
}
