//! Per-account WebSocket hints after a successful local access change.
use super::{
    AuthManager, AuthPrincipal, CalibrationAccess, CommandAccess, Permissions, StreamRole,
    UsersFile,
};
use std::collections::HashMap;
use std::sync::Mutex;
use tokio::sync::watch;

#[derive(Default)]
pub(super) struct SessionChanges(Mutex<HashMap<String, watch::Sender<()>>>);

// AuthManager implements Debug. Keep subscriber names out of its diagnostics.
impl std::fmt::Debug for SessionChanges {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SessionChanges")
    }
}

#[derive(PartialEq, Eq)]
pub(super) struct Access {
    roles: Vec<StreamRole>,
    permissions: Permissions,
    command_access: CommandAccess,
    calibration_access: CalibrationAccess,
    disabled: bool,
}

pub(super) fn access_snapshot(config: &UsersFile) -> HashMap<String, Access> {
    config
        .users
        .iter()
        .map(|user| {
            let mut roles = user.roles.clone();
            roles.sort_unstable_by_key(|role| *role as u8);
            roles.dedup();
            (
                user.username.to_ascii_lowercase(),
                Access {
                    roles,
                    permissions: user.permissions.normalized(),
                    command_access: user.command_access.clone().normalized(),
                    calibration_access: user.calibration_access.normalized(),
                    disabled: user.disabled,
                },
            )
        })
        .collect()
}

impl SessionChanges {
    fn subscribe(&self, username: &str) -> watch::Receiver<()> {
        let mut senders = self.0.lock().unwrap_or_else(|p| p.into_inner());
        senders.retain(|_, tx| tx.receiver_count() != 0);
        senders
            .entry(username.to_ascii_lowercase())
            .or_insert_with(|| watch::channel(()).0)
            .subscribe()
    }

    pub(super) fn publish(
        &self,
        before: &HashMap<String, Access>,
        after: &HashMap<String, Access>,
    ) {
        let mut senders = self.0.lock().unwrap_or_else(|p| p.into_inner());
        senders.retain(|name, tx| {
            if tx.receiver_count() == 0 {
                return false;
            }
            if before.get(name) != after.get(name) {
                tx.send_replace(());
            }
            true
        });
    }
}

impl AuthManager {
    pub(crate) fn subscribe_session_changes(
        &self,
        principal: &AuthPrincipal,
    ) -> Option<watch::Receiver<()>> {
        // A scoped watch or service can also carry the issuing account's name.
        if principal.anonymous
            || !matches!(
                principal.session_type.as_deref(),
                Some("session" | "remembered")
            )
        {
            return None;
        }
        let username = principal.username.as_deref()?;
        Some(self.session_changes.subscribe(username))
    }
}
