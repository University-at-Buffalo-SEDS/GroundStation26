use base64::Engine;
use base64::engine::general_purpose::{STANDARD as B64, URL_SAFE_NO_PAD};
use ring::hmac;
use ring::pbkdf2;
use serde::{Deserialize, Serialize};
use sqlx::{Row, SqlitePool};
use std::collections::HashMap;
use std::fs;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

const USERS_FILE_VERSION: u32 = 1;
const DEFAULT_SESSION_TTL_SECONDS: u64 = 60 * 60 * 24 * 14;
const LOGIN_CHALLENGE_TTL_MS: i64 = 60_000;
/// The actor an RRLS forwards an anonymous or unnamed session's manual Abort
/// under. Reserved: no account may take this name (any letter case).
pub const ANONYMOUS_ACTOR: &str = "(anonymous)";
/// Whether `name` is the reserved anonymous actor, in any letter case.
pub fn reserved_username(name: &str) -> bool {
    name.trim().eq_ignore_ascii_case(ANONYMOUS_ACTOR)
}
const LOGIN_CHALLENGE_BYTES: usize = 32;
#[allow(dead_code)]
const DEFAULT_PBKDF2_ITERATIONS: u32 = 120_000;
#[allow(dead_code)]
const PBKDF2_OUTPUT_LEN: usize = 32;

static PENDING_LOGIN_CHALLENGES: LazyLock<Mutex<HashMap<String, PendingLoginChallenge>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Declares every grantable permission exactly once. The flag struct, the
/// `Permission` enum, `Permission::ALL` and `Permissions::all()` are all
/// generated from this one list, so an application administrator (who always
/// receives `Permissions::all()`) cannot be missing a permission added later.
macro_rules! permission_set {
    ($($field:ident => $variant:ident),+ $(,)?) => {
        #[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq)]
        pub struct Permissions {
            $(#[serde(default)] pub $field: bool,)+
        }

        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum Permission {
            $($variant,)+
        }

        impl Permission {
            /// Every permission, in declaration order.
            #[allow(dead_code)]
            pub const ALL: &'static [Permission] = &[$(Permission::$variant,)+];

            /// The stored/serialized flag name for this permission.
            #[allow(dead_code)]
            pub const fn field_name(self) -> &'static str {
                match self {
                    $(Permission::$variant => stringify!($field),)+
                }
            }
        }

        impl Permissions {
            /// Every permission granted; the only grant an administrator holds.
            pub const fn all() -> Self {
                Self { $($field: true,)+ }
            }

            /// The raw stored flag, without dependency normalization.
            #[allow(dead_code)]
            pub const fn flag(self, permission: Permission) -> bool {
                match permission {
                    $(Permission::$variant => self.$field,)+
                }
            }

            /// Grants held by both sides (paired sessions, revocation).
            pub const fn intersect(self, other: Self) -> Self {
                Self { $($field: self.$field && other.$field,)+ }
            }
        }
    };
}

mod manager;
mod session_changes;
mod upload_tokens;
mod users;
#[cfg(test)]
use manager::*;
pub use upload_tokens::*;
pub use users::*;

permission_set! {
    view_data => ViewData,
    send_commands => SendCommands,
    set_system_time => SetSystemTime,
    voice_transmit => VoiceTransmit,
    camera_publish => CameraPublish,
    sign_checklists => SignChecklists,
    upload_board_data => UploadBoardData,
    simulator_settings => SimulatorSettings,
}

impl Permissions {
    /// Effective permissions for an account. Administrators always hold every
    /// permission regardless of the stored flags; other roles use their flags.
    pub fn for_roles(self, roles: &[StreamRole]) -> Self {
        if roles.contains(&StreamRole::Admin) {
            Self::all()
        } else {
            self.normalized()
        }
    }
    pub fn normalized(mut self) -> Self {
        if self.send_commands {
            self.view_data = true;
        }
        self
    }

    pub fn allows(self, required: Permission) -> bool {
        let normalized = self.normalized();
        match required {
            Permission::ViewData => normalized.view_data,
            Permission::SendCommands => normalized.send_commands,
            Permission::SetSystemTime => normalized.set_system_time,
            Permission::VoiceTransmit => normalized.view_data && normalized.voice_transmit,
            Permission::CameraPublish => normalized.view_data && normalized.camera_publish,
            Permission::SignChecklists => normalized.view_data && normalized.sign_checklists,
            // Unattended board clients (HTFP live ingest, SD upload) need no
            // other permission; this grants no view or command access
            // (docs/integration/external-board-sd-format.md section 5.1).
            Permission::UploadBoardData => normalized.upload_board_data,
            // Simulator settings (weather sources and inputs, docs/live-prediction.md):
            // its own grant, or implied by command permission. It grants no
            // command, action or fill control.
            Permission::SimulatorSettings => {
                normalized.view_data && (normalized.simulator_settings || normalized.send_commands)
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct CommandAccess {
    #[serde(default)]
    pub allowed_commands: Vec<String>,
}

impl CommandAccess {
    pub fn normalized(mut self) -> Self {
        self.allowed_commands = self
            .allowed_commands
            .into_iter()
            .map(|cmd| cmd.trim().to_string())
            .filter(|cmd| !cmd.is_empty())
            // FC byte 19 was named EnableIMU before it was renamed ReinitIMU:
            // an account that allowed it keeps allowing it.
            .map(|cmd| {
                if cmd == "EnableIMU" {
                    "ReinitIMU".to_string()
                } else {
                    cmd
                }
            })
            .collect();
        self.allowed_commands.sort();
        self.allowed_commands.dedup();
        self
    }

    pub fn allows(&self, cmd: &str) -> bool {
        self.allowed_commands.is_empty() || self.allowed_commands.iter().any(|item| item == cmd)
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct CalibrationAccess {
    #[serde(default)]
    pub view: bool,
    #[serde(default)]
    pub edit: bool,
}

impl CalibrationAccess {
    pub fn normalized(mut self) -> Self {
        if self.edit {
            self.view = true;
        }
        self
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PasswordHashRecord {
    #[serde(default = "default_password_algorithm")]
    pub algorithm: String,
    #[serde(default)]
    pub iterations: u32,
    pub salt_b64: String,
    pub hash_b64: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum StreamRole {
    Admin,
    StreamMaster,
    StreamAdmin,
    StreamViewer,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserRecord {
    #[serde(default)]
    pub roles: Vec<StreamRole>,
    pub username: String,
    pub password: PasswordHashRecord,
    #[serde(default)]
    pub permissions: Permissions,
    #[serde(default)]
    pub command_access: CommandAccess,
    #[serde(default)]
    pub calibration_access: CalibrationAccess,
    #[serde(default)]
    pub disabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UsersFile {
    #[serde(default = "default_users_file_version")]
    pub version: u32,
    #[serde(default = "default_session_ttl_seconds")]
    pub session_ttl_seconds: u64,
    #[serde(default)]
    pub anonymous: Permissions,
    #[serde(default)]
    pub anonymous_command_access: CommandAccess,
    #[serde(default)]
    pub anonymous_calibration_access: CalibrationAccess,
    #[serde(default)]
    pub users: Vec<UserRecord>,
}

impl Default for UsersFile {
    fn default() -> Self {
        Self {
            version: USERS_FILE_VERSION,
            session_ttl_seconds: DEFAULT_SESSION_TTL_SECONDS,
            anonymous: Permissions::default(),
            anonymous_command_access: CommandAccess::default(),
            anonymous_calibration_access: CalibrationAccess::default(),
            users: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct SessionStatus {
    pub station_name: &'static str,
    pub station_role: &'static str,
    pub station_pairing: Option<crate::station_pairing::Public>,
    pub operating_mode: crate::station_mode::Snapshot,
    pub command_proxy: crate::command_proxy::Status,
    pub roles: Vec<StreamRole>,
    pub authenticated: bool,
    pub username: Option<String>,
    pub permissions: Permissions,
    pub expires_at_ms: Option<i64>,
    pub anonymous: bool,
    pub session_type: Option<String>,
    pub allowed_commands: Vec<String>,
    pub can_view_calibration: bool,
    pub can_edit_calibration: bool,
    /// May edit the simulator settings (its own grant or command permission).
    pub can_edit_simulator_settings: bool,
}

#[derive(Debug, Clone)]
pub struct AuthPrincipal {
    pub roles: Vec<StreamRole>,
    pub username: Option<String>,
    pub permissions: Permissions,
    pub expires_at_ms: Option<i64>,
    pub anonymous: bool,
    pub session_type: Option<String>,
    pub command_access: CommandAccess,
    pub calibration_access: CalibrationAccess,
}

impl AuthPrincipal {
    /// A signed-in application administrator.
    pub fn is_admin(&self) -> bool {
        !self.anonymous && self.roles.contains(&StreamRole::Admin)
    }

    /// Every authenticated principal is finished here. An administrator always
    /// holds every permission, unrestricted commands and full calibration
    /// access; no stored flag, stale session row or paired claim can narrow it.
    /// Station/mode/proxy admission rules are enforced separately and still apply.
    fn with_role_authority(mut self) -> Self {
        if self.is_admin() {
            self.permissions = Permissions::all();
            self.command_access = CommandAccess::default();
            self.calibration_access = CalibrationAccess {
                view: true,
                edit: true,
            };
            self.roles.retain(|role| *role != StreamRole::StreamViewer);
        }
        self
    }

    pub fn can_publish_camera(&self) -> bool {
        !self.anonymous
            && (self.roles.contains(&StreamRole::Admin)
                || self.permissions.allows(Permission::CameraPublish))
    }

    pub fn can_manage_stream(&self) -> bool {
        if self.roles.contains(&StreamRole::StreamViewer)
            && !self.roles.contains(&StreamRole::StreamAdmin)
            && !self.roles.contains(&StreamRole::Admin)
        {
            return false;
        }
        !self.anonymous
            && (self.roles.contains(&StreamRole::StreamMaster)
                || self.roles.contains(&StreamRole::StreamAdmin)
                || self.roles.contains(&StreamRole::Admin)
                || self
                    .command_access
                    .allowed_commands
                    .iter()
                    .any(|c| c == "StreamControl"))
    }
    pub fn session_status(&self) -> SessionStatus {
        SessionStatus {
            station_name: if crate::rrls::is_rrls() {
                "RRLS"
            } else {
                "GroundStation"
            },
            station_role: if crate::rrls::is_rrls() {
                "rrls"
            } else {
                "primary"
            },
            station_pairing: crate::station_pairing::public(),
            operating_mode: crate::station_mode::snapshot(),
            command_proxy: crate::command_proxy::status(),
            roles: self.roles.clone(),
            authenticated: !self.anonymous,
            username: self.username.clone(),
            permissions: self.permissions,
            expires_at_ms: self.expires_at_ms,
            anonymous: self.anonymous,
            session_type: self.session_type.clone(),
            allowed_commands: self.command_access.allowed_commands.clone(),
            can_view_calibration: self.calibration_access.view,
            can_edit_calibration: self.calibration_access.edit,
            can_edit_simulator_settings: !self.anonymous
                && self.permissions.allows(Permission::SimulatorSettings),
        }
    }

    pub fn allows_command_name(&self, cmd: &str) -> bool {
        self.permissions.send_commands && self.command_access.allows(cmd)
    }
}

fn configured_user_access(
    config: &UsersFile,
    username: &str,
) -> (CommandAccess, CalibrationAccess) {
    config
        .users
        .iter()
        .find(|user| user.username.eq_ignore_ascii_case(username))
        .map(|user| {
            if user.roles.contains(&StreamRole::Admin) {
                (
                    CommandAccess::default(),
                    CalibrationAccess {
                        view: true,
                        edit: true,
                    },
                )
            } else {
                (user.command_access.clone(), user.calibration_access)
            }
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod stream_role_tests {
    use super::*;
    fn principal(roles: Vec<StreamRole>, anonymous: bool) -> AuthPrincipal {
        AuthPrincipal {
            roles,
            username: Some("producer".into()),
            permissions: Permissions {
                view_data: true,
                send_commands: false,
                set_system_time: false,
                voice_transmit: false,
                camera_publish: false,
                sign_checklists: false,
                upload_board_data: false,
                simulator_settings: false,
            },
            expires_at_ms: None,
            anonymous,
            session_type: Some("session".into()),
            command_access: CommandAccess::default(),
            calibration_access: CalibrationAccess::default(),
        }
    }
    #[test]
    fn simulator_settings_is_its_own_grant_or_implied_by_commands() {
        let only = Permissions {
            view_data: true,
            simulator_settings: true,
            ..Permissions::default()
        };
        assert!(only.allows(Permission::SimulatorSettings));
        assert!(!only.allows(Permission::SendCommands));
        let operator = Permissions {
            send_commands: true,
            ..Permissions::default()
        };
        assert!(operator.allows(Permission::SimulatorSettings));
        let viewer = Permissions {
            view_data: true,
            ..Permissions::default()
        };
        assert!(!viewer.allows(Permission::SimulatorSettings));
        // Without view access the grant alone gives nothing.
        let blind = Permissions {
            simulator_settings: true,
            ..Permissions::default()
        };
        assert!(!blind.allows(Permission::SimulatorSettings));
        let mut p = principal(vec![], false);
        p.permissions = only;
        assert!(p.session_status().can_edit_simulator_settings);
        assert!(!p.allows_command_name("StartFill"));
        p.anonymous = true;
        assert!(!p.session_status().can_edit_simulator_settings);
    }
    #[test]
    fn stream_master_is_independent_of_hardware_permissions() {
        let p = principal(vec![StreamRole::StreamMaster], false);
        assert!(p.can_manage_stream());
        assert!(!p.allows_command_name("StartFill"));
        assert_eq!(p.session_status().roles, vec![StreamRole::StreamMaster]);
    }
    #[test]
    fn anonymous_and_ordinary_viewers_cannot_direct() {
        assert!(!principal(vec![], false).can_manage_stream());
        assert!(!principal(vec![StreamRole::StreamMaster], true).can_manage_stream());
    }
    #[test]
    fn explicit_viewer_revokes_legacy_grant_without_broadening_commands() {
        let mut p = principal(vec![StreamRole::StreamViewer], false);
        p.command_access.allowed_commands = vec!["StreamControl".into()];
        assert!(!p.can_manage_stream());
        assert_eq!(p.command_access.allowed_commands, vec!["StreamControl"]);
    }
}

#[cfg(test)]
mod admin_authority_tests;
#[cfg(test)]
mod token_hash_tests;

#[derive(Debug)]
pub enum AuthFailure {
    Unauthorized(String),
    Forbidden(String),
    Internal(String),
}

#[derive(Debug, Clone, Deserialize)]
pub struct LoginChallengeRequest {
    pub username: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct LoginChallengeResponse {
    pub challenge_id: String,
    pub algorithm: String,
    pub iterations: u32,
    pub salt_b64: String,
    pub server_nonce_b64: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct LoginRequest {
    pub username: String,
    pub challenge_id: String,
    pub client_nonce_b64: String,
    pub proof_b64: String,
    #[serde(default)]
    pub remember_me: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct LoginResponse {
    pub token: String,
    pub session: SessionStatus,
}

#[derive(Debug, Clone, Serialize)]
struct AuthProofPayload<'a> {
    username: &'a str,
    challenge_id: &'a str,
    server_nonce_b64: &'a str,
    client_nonce_b64: &'a str,
    remember_me: bool,
}

#[derive(Debug, Clone)]
struct PendingLoginChallenge {
    username_normalized: String,
    server_nonce_b64: String,
    issued_at_ms: i64,
}

#[derive(Debug, Clone)]
pub struct AuthManager {
    path: PathBuf,
    last_cleanup_ms: Arc<AtomicI64>,
    session_changes: Arc<session_changes::SessionChanges>,
}
