//! Starting and stopping a search, settings and target areas.

use super::*;

pub(super) fn valid_source(source: &str) -> bool {
    (1..=32).contains(&source.len()) && source.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
}
pub(super) fn make_target(input: TargetInput, actor: &str, now_ms: i64) -> Result<Target, Refusal> {
    valid_polygon(&input.polygon)
        .map_err(|e| refusal(StatusCode::BAD_REQUEST, "invalid_target", e))?;
    let source = input.source.unwrap_or_else(|| SOURCE_MANUAL.into());
    if !valid_source(&source) {
        return Err(refusal(
            StatusCode::BAD_REQUEST,
            "invalid_target",
            "source is 1–32 lowercase letters or '_'.",
        ));
    }
    let label = match input.label {
        Some(l) => Some(clean_text(&l, 80).ok_or_else(|| {
            refusal(
                StatusCode::BAD_REQUEST,
                "invalid_target",
                "label is 1–80 characters.",
            )
        })?),
        None => None,
    };
    let polygon = input
        .polygon
        .iter()
        .map(|p| [(p[0] * 1e7).round() / 1e7, (p[1] * 1e7).round() / 1e7])
        .collect();
    Ok(Target {
        polygon,
        source,
        label,
        set_ms: now_ms,
        set_by: actor.to_owned(),
    })
}
pub(super) fn require_commands(principal: &AuthPrincipal) -> Result<String, Refusal> {
    match signed_in(principal) {
        Some(user) if principal.permissions.send_commands || principal.is_admin() => Ok(user),
        _ => Err(refusal(
            StatusCode::FORBIDDEN,
            "forbidden",
            "Command permission is required to run a recovery search.",
        )),
    }
}
/// A user's colour: the one their other devices already have, else the
/// first palette slot no other user holds (cycling once all are taken).
pub(super) fn user_color(session: &Session, username: &str) -> usize {
    let lower = username.to_lowercase();
    if let Some(s) = session
        .searchers
        .values()
        .find(|s| s.username.to_lowercase() == lower)
    {
        return s.color;
    }
    let taken: std::collections::BTreeSet<usize> = session
        .searchers
        .values()
        .map(|s| s.color % COLORS.len())
        .collect();
    (0..COLORS.len())
        .find(|c| !taken.contains(c))
        .unwrap_or(session.searchers.len())
}
pub(super) fn audit(state: &AppState, text: String, notify: bool) {
    log::info!("{text}");
    if notify {
        crate::web::emit_notification_warning(state, text);
    } else {
        crate::web::persist_message_db_only(state, text);
    }
}
// ---------------------------------------------------------------------------
// Operations (each takes the clock so tests are deterministic)

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct StartRequest {
    #[serde(default)]
    pub(super) swath_width_m: Option<f64>,
    #[serde(default)]
    pub(super) target: Option<TargetInput>,
}
pub(crate) fn start(
    state: &AppState,
    principal: &AuthPrincipal,
    body: &[u8],
    now_ms: i64,
) -> Result<(), Refusal> {
    let actor = require_commands(principal)?;
    let request: StartRequest = if body.iter().all(u8::is_ascii_whitespace) {
        StartRequest::default()
    } else {
        serde_json::from_slice(body).map_err(|e| {
            refusal(
                StatusCode::BAD_REQUEST,
                "invalid",
                format!("Invalid start request: {e}"),
            )
        })?
    };
    if let Some(w) = request.swath_width_m
        && !SWATH_RANGE_M.contains(&w)
    {
        return Err(refusal(
            StatusCode::BAD_REQUEST,
            "invalid",
            "The swath width must be 2–500 m.",
        ));
    }
    let target = request
        .target
        .map(|t| make_target(t, &actor, now_ms))
        .transpose()?;
    {
        let mut inner = state.recovery_search.inner.lock().unwrap();
        peer_sync::refuse_while_following(&inner)?;
        if inner.session.active {
            return Err(refusal(
                StatusCode::CONFLICT,
                "already_active",
                "A recovery search is already running.",
            ));
        }
        // A new session keeps the configured swath and area, never the old tracks.
        let previous = std::mem::take(&mut inner.session);
        inner.session = Session {
            session_id: Some(format!("rs-{now_ms}-{}", random_hex(4))),
            active: true,
            started_ms: Some(now_ms),
            started_by: Some(actor.clone()),
            settings: Settings {
                swath_width_m: request
                    .swath_width_m
                    .unwrap_or(previous.settings.swath_width_m),
            },
            target: target.or(previous.target),
            ..Session::default()
        };
        inner.session.header_changed();
        inner.session.target_rev = inner.session.header_rev;
        Store::bump(&mut inner);
    }
    save_now(state);
    audit(
        state,
        format!("Recovery search started by {actor}. Searchers may opt in to share their track."),
        true,
    );
    Ok(())
}
pub(crate) fn stop(
    state: &AppState,
    principal: &AuthPrincipal,
    now_ms: i64,
) -> Result<(), Refusal> {
    let actor = require_commands(principal)?;
    {
        let mut inner = state.recovery_search.inner.lock().unwrap();
        peer_sync::refuse_while_following(&inner)?;
        if !inner.session.active {
            return Err(refusal(
                StatusCode::CONFLICT,
                "not_active",
                "No recovery search is running.",
            ));
        }
        inner.session.active = false;
        inner.session.stopped_ms = Some(now_ms);
        inner.session.stopped_by = Some(actor.clone());
        for s in inner.session.searchers.values_mut() {
            s.sharing = false;
        }
        inner.session.header_changed();
        // An RRLS that changed the primary's search here (in a takeover)
        // takes the primary's state again once it is back.
        if inner.forward {
            inner.session.peer.resync = true;
        }
        Store::bump(&mut inner);
    }
    save_now(state);
    audit(
        state,
        format!("Recovery search stopped by {actor}. Devices stop sharing their track."),
        true,
    );
    Ok(())
}
pub(crate) fn update_settings(
    state: &AppState,
    principal: &AuthPrincipal,
    body: &[u8],
    now_ms: i64,
) -> Result<(), Refusal> {
    let actor = require_commands(principal)?;
    let update: SettingsUpdate = serde_json::from_slice(body).map_err(|e| {
        refusal(
            StatusCode::BAD_REQUEST,
            "invalid",
            format!("Invalid recovery search settings: {e}"),
        )
    })?;
    if let Some(w) = update.swath_width_m
        && !SWATH_RANGE_M.contains(&w)
    {
        return Err(refusal(
            StatusCode::BAD_REQUEST,
            "invalid",
            "The swath width must be 2–500 m.",
        ));
    }
    let target = match update.target {
        None => None,
        Some(None) => Some(None),
        Some(Some(t)) => Some(Some(make_target(t, &actor, now_ms)?)),
    };
    let mut changes = Vec::new();
    {
        let mut inner = state.recovery_search.inner.lock().unwrap();
        peer_sync::refuse_while_following(&inner)?;
        if let Some(w) = update.swath_width_m
            && w != inner.session.settings.swath_width_m
        {
            changes.push(format!(
                "swath {} m → {w} m",
                inner.session.settings.swath_width_m
            ));
            inner.session.settings.swath_width_m = w;
        }
        if let Some(target) = target {
            changes.push(match &target {
                Some(t) => format!("search area set from {}", t.source),
                None => "search area removed".to_owned(),
            });
            inner.session.target = target;
            inner.session.target_rev = inner.session.next_rev();
        }
        if changes.is_empty() {
            return Ok(());
        }
        inner.session.header_changed();
        // An RRLS that changed the primary's search here (in a takeover)
        // takes the primary's state again once it is back.
        if inner.forward {
            inner.session.peer.resync = true;
        }
        Store::bump(&mut inner);
    }
    save_now(state);
    audit(
        state,
        format!(
            "Recovery search settings changed by {actor}: {}.",
            changes.join(", ")
        ),
        false,
    );
    Ok(())
}
/// Sets the predicted landing area from an automatic source (the
/// loss-of-signal prediction, a flight plan). `polygon` is `[lat, lon]`
/// points, a closed ring without the first point repeated. Returns
/// `Ok(false)` when an operator's manual area is kept instead.
pub(crate) fn set_target_area(
    state: &AppState,
    polygon: &[[f64; 2]],
    source: &str,
) -> Result<bool, String> {
    set_target_area_at(state, polygon, source, now_ms())
}
pub(crate) fn set_target_area_at(
    state: &AppState,
    polygon: &[[f64; 2]],
    source: &str,
    now_ms: i64,
) -> Result<bool, String> {
    if !valid_source(source) || source == SOURCE_MANUAL {
        return Err("An automatic source is a lowercase name other than manual.".into());
    }
    let target = make_target(
        TargetInput {
            polygon: polygon.to_vec(),
            source: Some(source.into()),
            label: None,
        },
        "station",
        now_ms,
    )
    .map_err(|(_, _, text)| text)?;
    {
        let mut inner = state.recovery_search.inner.lock().unwrap();
        // An RRLS following the primary's search shows the primary's area.
        if peer_sync::refuse_while_following(&inner).is_err() {
            return Ok(false);
        }
        match &inner.session.target {
            Some(current) if current.source == SOURCE_MANUAL => return Ok(false),
            Some(current)
                if current.polygon == target.polygon && current.source == target.source =>
            {
                return Ok(true);
            }
            _ => {}
        }
        inner.session.target = Some(target);
        inner.session.target_rev = inner.session.next_rev();
        Store::bump(&mut inner);
    }
    save_now(state);
    Ok(true)
}
pub(crate) fn opt_in(
    state: &AppState,
    principal: &AuthPrincipal,
    body: &[u8],
    now_ms: i64,
) -> Result<Value, Refusal> {
    let username = signed_in(principal).ok_or_else(|| {
        refusal(
            StatusCode::FORBIDDEN,
            "sign_in",
            "Sign in to share a search track.",
        )
    })?;
    let request: OptInRequest = serde_json::from_slice(body).map_err(|e| {
        refusal(
            StatusCode::BAD_REQUEST,
            "invalid",
            format!("Invalid opt-in request: {e}"),
        )
    })?;
    if !valid_device_id(&request.device_id) {
        return Err(refusal(
            StatusCode::BAD_REQUEST,
            "invalid",
            "device_id must be 1–64 letters, digits, '-' or '_'.",
        ));
    }
    let name = clean_text(&request.device_name, NAME_MAX).ok_or_else(|| {
        refusal(
            StatusCode::BAD_REQUEST,
            "invalid",
            format!("device_name is 1–{NAME_MAX} characters."),
        )
    })?;
    let platform = request
        .platform
        .as_deref()
        .and_then(|p| clean_text(p, 16))
        .unwrap_or_else(|| "web".into());
    if let Some(width) = request.swath_width_m
        && !(width.is_finite() && SWATH_RANGE_M.contains(&width))
    {
        return Err(refusal(
            StatusCode::BAD_REQUEST,
            "invalid",
            format!(
                "swath_width_m must be {}–{} m.",
                SWATH_RANGE_M.start(),
                SWATH_RANGE_M.end()
            ),
        ));
    }
    let key = key_of(&username, &request.device_id);
    let mut inner = state.recovery_search.inner.lock().unwrap();
    let session_id = inner.session.session_id.clone();
    let text;
    if request.sharing {
        if !inner.session.active {
            return Err(refusal(
                StatusCode::CONFLICT,
                "search_off",
                "Recovery search is off: nothing is shared.",
            ));
        }
        if !inner.session.searchers.contains_key(&key) {
            let lower = username.to_lowercase();
            let mine = inner
                .session
                .searchers
                .values()
                .filter(|s| s.username.to_lowercase() == lower)
                .count();
            if mine >= MAX_DEVICES_PER_USER || inner.session.searchers.len() >= MAX_DEVICES {
                return Err(refusal(
                    StatusCode::TOO_MANY_REQUESTS,
                    "too_many_devices",
                    "Too many search devices.",
                ));
            }
        }
        let color = user_color(&inner.session, &username);
        let searcher = inner
            .session
            .searchers
            .entry(key.clone())
            .or_insert_with(|| Searcher {
                username: username.clone(),
                device_id: request.device_id.clone(),
                name: name.clone(),
                platform: platform.clone(),
                color,
                sharing: false,
                opt_in_id: None,
                opted_in_ms: None,
                opted_out_ms: None,
                swath_width_m: None,
                points: BTreeMap::new(),
                last_upload_ms: None,
                recent: VecDeque::new(),
                meta_rev: 0,
                peer: false,
                cleared_before_ms: None,
            });
        searcher.name = name.clone();
        searcher.platform = platform;
        searcher.swath_width_m = request.swath_width_m;
        if !searcher.sharing {
            searcher.sharing = true;
            searcher.opt_in_id = Some(random_hex(12));
            searcher.opted_in_ms = Some(now_ms);
            searcher.opted_out_ms = None;
            text = Some(format!(
                "{name} ({username}) is sharing a recovery search track."
            ));
        } else {
            text = None;
        }
        searcher.peer = false;
        let rev = inner.session.next_rev();
        if let Some(s) = inner.session.searchers.get_mut(&key) {
            s.meta_rev = rev;
        }
    } else {
        // Opting out is always accepted, in or out of a session.
        let rev = inner.session.rev + 1;
        text = match inner.session.searchers.get_mut(&key) {
            Some(searcher) => {
                let was = searcher.sharing;
                searcher.sharing = false;
                searcher.opt_in_id = None;
                searcher.opted_out_ms = Some(now_ms);
                searcher.meta_rev = rev;
                inner.session.rev = rev;
                if request.delete_my_track {
                    let scope = clear::Scope::Device(key.clone());
                    clear::record(
                        &mut inner.session,
                        scope.clone(),
                        i64::MAX,
                        now_ms,
                        &username,
                    );
                    peer_sync::forward_clear(&mut inner, &scope, i64::MAX, &username);
                    Some(format!(
                        "{name} ({username}) stopped sharing and deleted their search track."
                    ))
                } else {
                    was.then(|| format!("{name} ({username}) stopped sharing their search track."))
                }
            }
            None => None,
        };
    }
    let searcher = inner.session.searchers.get(&key);
    let reply = json!({
        "session_id": session_id,
        "device_id": request.device_id,
        "sharing": searcher.is_some_and(|s| s.sharing),
        "opt_in_id": searcher.and_then(|s| s.opt_in_id.clone()),
        "opted_in_ms": searcher.and_then(|s| s.opted_in_ms),
        "points": searcher.map_or(0, |s| s.points.len()),
        "max_seq": searcher.and_then(|s| s.points.keys().next_back().copied()),
    });
    Store::bump(&mut inner);
    drop(inner);
    if let Some(text) = text {
        save_now(state);
        audit(state, text, false);
    }
    Ok(reply)
}
