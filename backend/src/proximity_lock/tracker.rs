//! The proximity `Tracker`: refusals, admission and periodic refresh.

use super::*;

/// Builds the status at `now` from the tracker's state.
pub(super) fn status_of(inner: &Inner, now: Instant, pad: Option<Pad>) -> Status {
    let settings = inner.settings;
    let timeout = settings.timeout();
    let mut devices: Vec<(&String, &Device)> = inner.devices.iter().collect();
    devices.sort_by(|a, b| {
        a.1.name
            .to_lowercase()
            .cmp(&b.1.name.to_lowercase())
            .then(a.0.cmp(b.0))
    });
    let mut in_range = Vec::new();
    let mut unknown = Vec::new();
    let mut opted_out = Vec::new();
    let mut reporting = 0;
    let mut views = Vec::new();
    for (key, device) in &devices {
        let state = device.state(now, timeout);
        match state {
            DeviceState::InRange => {
                reporting += 1;
                in_range.push(*device);
            }
            DeviceState::OutOfRange => reporting += 1,
            DeviceState::Unknown => unknown.push(*device),
            DeviceState::OptedOut => opted_out.push(*device),
        }
        views.push(DeviceView {
            id: public_id(key),
            name: device.name.clone(),
            user: device.username.clone(),
            platform: device.platform,
            state,
            accuracy: device.accuracy.filter(|_| device.participating),
            reference: device.reference.filter(|_| device.participating),
            background: device.background,
            opt_out: device.opt_out.filter(|_| !device.participating),
            cannot_tell: device.cannot_tell_now(now, timeout),
            unknown_reason: device.unknown_detail(now, timeout),
            last_report_ms: device.last_seen_ms,
        });
    }
    let enabled = settings.enabled;
    let radius = settings.radius_m;
    let mut reasons = Vec::new();
    let mut warnings = Vec::new();
    if enabled && !in_range.is_empty() {
        reasons.push(format!(
            "Proximity lock: {} within {radius} m of the rocket ({})",
            plural(in_range.len(), "person", "people"),
            names(&in_range)
        ));
    }
    if enabled && !unknown.is_empty() {
        let text = format!(
            "{} not reporting or cannot tell ({})",
            plural(
                unknown.len(),
                "participating device",
                "participating devices"
            ),
            unknown_names(&unknown, now, timeout)
        );
        match settings.stale_policy {
            StalePolicy::Block => {
                reasons.push(format!("Proximity lock: {text}; unknown devices block"))
            }
            StalePolicy::Warn => {
                warnings.push(format!("Proximity lock: {text}; unknown devices only warn"))
            }
        }
    }
    let condition = !reasons.is_empty();
    let override_view = inner
        .override_
        .as_ref()
        .filter(|o| enabled && o.until > now)
        .map(|o| OverrideView {
            by: o.by.clone(),
            reason: o.reason.clone(),
            expires_ms: o.until_ms,
            remaining_s: o.until.saturating_duration_since(now).as_secs(),
        });
    let active = condition && override_view.is_none();
    if condition && let Some(o) = &override_view {
        warnings.insert(
            0,
            format!(
                "{}. Overridden by {} for {} more s: {}",
                reasons.join("; "),
                o.by,
                o.remaining_s,
                o.reason
            ),
        );
    }
    let counts = Counts {
        reporting,
        in_range: in_range.len(),
        unknown: unknown.len(),
        opted_out: opted_out.len(),
    };
    let summary = if !enabled {
        "Proximity lock off".to_owned()
    } else {
        let mut text = format!(
            "Proximity lock: {} reporting",
            plural(reporting, "device", "devices")
        );
        if !in_range.is_empty() {
            text.push_str(&format!(
                ", {} in range ({})",
                in_range.len(),
                names(&in_range)
            ));
        }
        if !unknown.is_empty() {
            text.push_str(&format!(
                ", {} unknown ({})",
                unknown.len(),
                names(&unknown)
            ));
        }
        text.push_str(&format!(", {} opted out", opted_out.len()));
        text
    };
    let blocked_commands = if enabled {
        CLASSIFIED
            .iter()
            .copied()
            .filter(|name| classify(name, |_| true).is_some_and(|class| settings.blocks(class)))
            .collect()
    } else {
        Vec::new()
    };
    Status {
        settings,
        heartbeat_interval_s: HEARTBEAT_INTERVAL_S,
        active,
        condition,
        reason: (!reasons.is_empty()).then(|| reasons.join("; ")),
        warning: (!warnings.is_empty()).then(|| warnings.join("; ")),
        summary,
        counts,
        devices: views,
        override_view,
        pad,
        blocked_commands,
    }
}
/// Two statuses that differ only in times (report times, override seconds)
/// are the same for subscribers.
pub(super) fn same_shape(a: &Status, b: &Status) -> bool {
    let strip = |s: &Status| {
        let mut s = s.clone();
        for d in &mut s.devices {
            d.last_report_ms = 0;
        }
        if let Some(o) = &mut s.override_view {
            o.remaining_s = 0;
        }
        s.warning = None;
        s
    };
    strip(a) == strip(b) && a.warning.is_some() == b.warning.is_some()
}
impl Tracker {
    pub fn subscribe(&self) -> watch::Receiver<Status> {
        self.tx.subscribe()
    }

    pub fn status_at(&self, now: Instant, pad: Option<Pad>) -> Status {
        status_of(&self.inner.lock().unwrap(), now, pad)
    }

    /// The lock refuses the blocked classes now: the reason and settings.
    pub(super) fn blocking(&self, now: Instant) -> Option<Blocking> {
        let inner = self.inner.lock().unwrap();
        if !inner.settings.enabled {
            return None;
        }
        let status = status_of(&inner, now, None);
        status.active.then(|| Blocking {
            reason: status.reason.unwrap_or_default(),
            settings: inner.settings,
        })
    }

    pub fn audit(&self) -> Vec<AuditEvent> {
        self.inner.lock().unwrap().audit.iter().cloned().collect()
    }

    pub(super) fn record(inner: &mut Inner, kind: AuditKind, text: String) -> AuditEvent {
        let event = AuditEvent {
            at_ms: now_ms(),
            kind,
            text,
        };
        inner.audit.push_back(event.clone());
        while inner.audit.len() > AUDIT_CAP {
            inner.audit.pop_front();
        }
        event
    }
}
/// The refusal for `cmd` now, or None. Used at every operator admission.
pub(crate) fn refusal(state: &AppState, cmd: &TelemetryCommand) -> Option<String> {
    refusal_at(state, cmd, Instant::now())
}
pub(crate) fn refusal_at(state: &AppState, cmd: &TelemetryCommand, now: Instant) -> Option<String> {
    refusal_for_name(
        state,
        admission_name(cmd)?,
        |name| primary_opens(state, name),
        now,
    )
}
/// The name the lock classifies. The explicit supply closes share their
/// toggle's control name ("Nitrogen"), so they are named here: never refused.
pub(super) fn admission_name(cmd: &TelemetryCommand) -> Option<&'static str> {
    match cmd {
        TelemetryCommand::NitrogenClose
        | TelemetryCommand::NitrousClose
        | TelemetryCommand::AutomaticNitrogenClose { .. }
        | TelemetryCommand::AutomaticNitrousClose { .. } => None,
        TelemetryCommand::QueuedOperator { command, .. } => admission_name(command),
        other => Some(crate::sequences::command_name(other)),
    }
}
pub(super) fn refusal_for_name(
    state: &AppState,
    name: &str,
    opens: impl Fn(&str) -> bool,
    now: Instant,
) -> Option<String> {
    let blocking = state.proximity.blocking(now)?;
    let class = classify(name, opens)?;
    blocking.settings.blocks(class).then_some(blocking.reason)
}
pub(super) fn refuse(
    state: &AppState,
    name: &str,
    actor: Option<&str>,
    reason: String,
) -> Option<String> {
    let message = format!("{name} refused. {reason}.");
    {
        let mut inner = state.proximity.inner.lock().unwrap();
        let text = format!(
            "{name} from {} refused: {reason}",
            actor.unwrap_or("an operator")
        );
        Tracker::record(&mut inner, AuditKind::Refused, text);
    }
    crate::web::emit_notification_warning(state, message.clone());
    Some(message)
}
// ---------------------------------------------------------------------------
// Changes

pub(super) fn configured_pad(state: &AppState) -> Option<Pad> {
    crate::launch_site::configured(state).map(|site| Pad {
        lat_deg: site.lat_deg,
        lon_deg: site.lon_deg,
    })
}
pub(crate) fn status(state: &AppState) -> Status {
    state
        .proximity
        .status_at(Instant::now(), configured_pad(state))
}
/// The vehicle may hold pressure: a fill phase, Armed, or Turbocharge.
pub(super) fn pressurized_phase(state: &AppState) -> Option<FlightState> {
    let phase = state.local_flight_state_snapshot();
    let filling = matches!(
        phase,
        FlightState::PreFill
            | FlightState::FillTest
            | FlightState::NitrogenFill
            | FlightState::NitrousFill
            | FlightState::Armed
    );
    (filling || crate::gse::turbocharge_active_nowait(state)).then_some(phase)
}
/// Audit the state transitions since the last call, warn about entries,
/// expire the override, and publish when anything shown changed. Runs after
/// every report and change, and every second.
pub(crate) fn refresh(state: &AppState) {
    refresh_at(state, Instant::now());
}
