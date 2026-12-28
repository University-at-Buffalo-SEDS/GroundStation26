//! Viewer program uses retained HLS; live previews remain WebRTC.
use super::*;
use crate::auth::StreamRole;
use axum::Json;

pub(super) fn routes() -> Router<Arc<MediaState>> {
    Router::new()
        .route(
            "/assets/stay-awake.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript")],
                    gs_browser_assets::STAY_AWAKE_JS,
                )
            }),
        )
        .route("/api/media-assets/program", get(page))
        .route(
            "/assets/program-map.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript")],
                    gs_browser_assets::PROGRAM_MAP_JS,
                )
            }),
        )
        .route(
            "/assets/maplibre-gl.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript")],
                    gs_browser_assets::MAPLIBRE_JS,
                )
            }),
        )
        .route(
            "/assets/maplibre-gl.css",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/css")],
                    gs_browser_assets::MAPLIBRE_CSS,
                )
            }),
        )
        .route(
            "/assets/program-art.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript")],
                    gs_browser_assets::PROGRAM_ART_JS,
                )
            }),
        )
        .route(
            "/assets/stream-sequence-visuals.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript")],
                    gs_browser_assets::STREAM_SEQUENCE_VISUALS_JS,
                )
            }),
        )
        .route(
            "/assets/program-diagram.js",
            get(|| async {
                // Optional asset: an older frontend checkout has no diagram script.
                match gs_browser_assets::asset_bytes("PROGRAM_DIAGRAM_JS") {
                    Some(bytes) => {
                        ([(header::CONTENT_TYPE, "text/javascript")], bytes).into_response()
                    }
                    None => StatusCode::NOT_FOUND.into_response(),
                }
            }),
        )
        .route(
            "/assets/program-studio.js",
            get(|| async {
                // Optional asset: an older frontend checkout has no studio script.
                match gs_browser_assets::asset_bytes("PROGRAM_STUDIO_JS") {
                    Some(bytes) => {
                        ([(header::CONTENT_TYPE, "text/javascript")], bytes).into_response()
                    }
                    None => StatusCode::NOT_FOUND.into_response(),
                }
            }),
        )
        .route("/api/media-assets/program/state", get(program_state))
        .route(
            "/api/media-assets/program/vehicle-geometry",
            get(program_vehicle_geometry),
        )
        .route("/api/media-assets/program/audio", get(program_audio))
        .route(
            "/assets/program-audio.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript")],
                    gs_browser_assets::PROGRAM_AUDIO_JS,
                )
            }),
        )
        .route("/api/media-assets/hls/{id}/{file}", get(hls))
        .route("/api/stream-roles", get(roles).post(set_role))
        .route("/api/dashboard_status", get(dashboard_status))
        .route(
            "/assets/hls.min.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript")],
                    gs_browser_assets::HLS_JS,
                )
            }),
        )
}
#[expect(
    clippy::result_large_err,
    reason = "Axum HTTP helpers retain the explicit Response rejection API without boxing or changing endpoint behavior"
)]
async fn page(
    State(state): State<Arc<MediaState>>,
    Query(query): Query<MediaQuery>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    audience_access(&state, &headers, &query, "program", "program").await?;
    Ok((
        [
            (header::CACHE_CONTROL, "no-store"),
            (header::REFERRER_POLICY, "no-referrer"),
        ],
        Html(gs_browser_assets::PROGRAM_HTML),
    )
        .into_response())
}
pub(super) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}
fn program_t_clock(clock: &crate::telemetry_db::LaunchClockMsg, now: i64) -> Option<String> {
    use crate::telemetry_db::LaunchClockKind;
    let (before_t0, delta) = match clock.kind {
        LaunchClockKind::Idle => (
            true,
            clock
                .duration_ms
                .unwrap_or(crate::state::LAUNCH_COUNTDOWN_DURATION_MS),
        ),
        LaunchClockKind::TMinus => (
            true,
            match (clock.anchor_timestamp_ms, clock.duration_ms) {
                (Some(anchor), Some(duration)) => {
                    duration.saturating_sub(now.saturating_sub(anchor))
                }
                (Some(target), None) => target.saturating_sub(now),
                (None, Some(duration)) => duration,
                _ => return None,
            },
        ),
        LaunchClockKind::TPlus => (false, now.saturating_sub(clock.anchor_timestamp_ms?)),
    };
    // Nearest hundredth, as the dashboard header shows it.
    let magnitude = delta.max(0).unsigned_abs().saturating_add(5);
    Some(crate::tclock::format_tclock(before_t0, magnitude, 2))
}
const PROGRAM_HISTORY_MS: u64 = 90_000;
const PROGRAM_SAMPLE_MS: u64 = 250;
const MAX_PROGRAM_SNAPSHOTS: usize = 364;

fn retain_program_snapshot(
    history: &mut std::collections::VecDeque<(u64, serde_json::Value)>,
    now: u64,
    mut snapshot: serde_json::Value,
) {
    // A UTC correction cannot leave future frames or unbounded retained data.
    if history.back().is_some_and(|(time, _)| *time > now) {
        history.clear();
    }
    if history
        .back()
        .is_none_or(|(time, _)| now.saturating_sub(*time) >= PROGRAM_SAMPLE_MS)
    {
        let previous = history
            .back()
            .filter(|(at, _)| now.saturating_sub(*at) <= 2000)
            .map(|(_, value)| value);
        crate::sequence_stream::observe_clock_progress(previous, &mut snapshot);
        history.push_back((now, snapshot));
    }
    while history.len() > MAX_PROGRAM_SNAPSHOTS
        || history
            .front()
            .is_some_and(|(time, _)| now.saturating_sub(*time) > PROGRAM_HISTORY_MS)
    {
        history.pop_front();
    }
}

fn delayed_program_snapshot(
    history: &std::collections::VecDeque<(u64, serde_json::Value)>,
    target: u64,
) -> Option<serde_json::Value> {
    history
        .iter()
        .rev()
        .find(|(time, _)| *time <= target)
        .filter(|(time, _)| target.saturating_sub(*time) < 2000)
        .map(|(_, value)| value.clone())
}

pub(super) async fn capture_history(state: Arc<MediaState>) {
    let mut shutdown = state.app.shutdown_subscribe();
    let mut timer = tokio::time::interval(Duration::from_millis(PROGRAM_SAMPLE_MS));
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = shutdown.recv() => break,
            _ = timer.tick() => {},
        }
        let Ok(presentation) = read_presentation(&state).await else {
            continue;
        };
        let now = now_ms();
        let snapshot = telemetry_snapshot(&state.app, &presentation, now);
        trajectory::observe(
            &mut state.program_trajectory.lock().unwrap(),
            &state.app,
            &presentation,
            now,
        );
        retain_program_snapshot(&mut *state.program_history.lock().await, now, snapshot);
    }
}

#[expect(
    clippy::result_large_err,
    reason = "Axum HTTP helpers retain the explicit Response rejection API without boxing or changing endpoint behavior"
)]
async fn program_state(
    State(state): State<Arc<MediaState>>,
    Query(query): Query<MediaQuery>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let access = audience_access(&state, &headers, &query, "program", "program").await?;
    let mut presentation = read_presentation(&state).await?;
    // The manager's Preview monitor (`scene=`) and a single-source browser
    // source (`source=`) draw live, whatever the programme is replaying.
    let studio_override = match (&query.source, &query.scene) {
        (Some(source), _) => Some(
            super::super::studio::single_source(source)
                .ok_or_else(|| error(StatusCode::NOT_FOUND, "Unknown source"))?,
        ),
        (None, Some(scene)) => {
            let studio = &presentation.broadcast.studio;
            let scene = studio
                .scene(scene)
                .ok_or_else(|| error(StatusCode::NOT_FOUND, "Unknown scene"))?;
            let layout = studio
                .layouts
                .iter()
                .find(|l| l.id == scene.layout_id)
                .ok_or_else(|| error(StatusCode::NOT_FOUND, "Unknown layout"))?;
            Some((scene.clone(), layout.clone()))
        }
        (None, None) => None,
    };
    if studio_override.is_some() {
        // Unaired scenes and single sources are the stream manager's.
        access.authorize_preview(&state).await?;
        presentation.broadcast.replay = None;
    }
    let now = now_ms();
    let history = state.program_history.lock().await;
    let target = presentation
        .broadcast
        .replay
        .as_ref()
        .map(|p| p.target(now))
        .unwrap_or_else(|| {
            now.saturating_sub(presentation.broadcast.delay_seconds as u64 * 1000 + 2500)
        });
    let target = query
        .playback_ms
        .filter(|at| *at <= target && target - *at <= 30_000)
        .unwrap_or(target);
    let live_telemetry = delayed_program_snapshot(&history, target);
    drop(history);
    let telemetry = if let Some(plan) = &presentation.broadcast.replay {
        super::replay::telemetry(&state, &plan.id, target).await
    } else {
        live_telemetry
    };
    let mut streams = Vec::new();
    // A taken studio scene owns the programme; the rundown's per-phase scene
    // applies to the classic layouts only.
    let effective_scene = if studio_override.is_some() || presentation.broadcast.layout == "studio"
    {
        "studio"
    } else {
        telemetry
            .as_ref()
            .and_then(|v| v.get("scene"))
            .and_then(serde_json::Value::as_str)
            .filter(|s| *s != "inherit")
            .unwrap_or(&presentation.broadcast.layout)
    };
    let studio_scene = (effective_scene == "studio")
        .then(|| {
            studio_override.clone().or_else(|| {
                let studio = &presentation.broadcast.studio;
                let scene = studio.scene(&studio.program_scene_id)?;
                let layout = studio.layouts.iter().find(|l| l.id == scene.layout_id)?;
                Some((scene.clone(), layout.clone()))
            })
        })
        .flatten();
    let no_video = presentation.broadcast.replay.is_none()
        && (matches!(effective_scene, "map" | "recorded-replay")
            || studio_scene.as_ref().is_some_and(|(scene, _)| {
                !scene.sources.values().any(|id| id.starts_with("camera"))
            }));
    // Maps, saved flight scenes and cached camera replays must not wait on a
    // disconnected live camera relay before updating telemetry/coordinates.
    let available = if no_video || presentation.broadcast.replay.is_some() {
        Vec::new()
    } else {
        fetch_streams(&state).await.unwrap_or_default().0
    };
    let resolved = studio_scene.as_ref().map(|(scene, layout)| {
        super::super::studio::resolve(scene, layout, &available, &presentation)
    });
    let chosen: Vec<String> = if no_video {
        Vec::new()
    } else if let Some(replay) = &presentation.broadcast.replay {
        replay.cameras.iter().map(|c| c.id.clone()).collect()
    } else if let Some(resolved) = &resolved {
        // Exactly the scene's cameras (a hidden camera named in a scene shows).
        available
            .iter()
            .filter(|s| {
                s.live
                    && resolved
                        .cameras
                        .iter()
                        .any(|id| id == s.id.strip_prefix("transcoded-").unwrap_or(&s.id))
            })
            .take(8)
            .map(|s| s.id.clone())
            .collect()
    } else {
        available
            .iter()
            .filter(|s| {
                s.live
                    && !presentation
                        .broadcast
                        .hidden_stream_ids
                        .iter()
                        .any(|id| id == s.id.strip_prefix("transcoded-").unwrap_or(&s.id))
                    && (effective_scene != "interview"
                        || s.id.strip_prefix("transcoded-").unwrap_or(&s.id)
                            == presentation.broadcast.interview.main_stream_id
                        || s.id.strip_prefix("transcoded-").unwrap_or(&s.id)
                            == presentation.broadcast.interview.pip_stream_id)
            })
            .take(8)
            .map(|s| s.id.clone())
            .collect()
    };
    let obs_resource = |id: &str| match &presentation.broadcast.replay {
        Some(plan) => format!("replay:{}:{id}", plan.id),
        None => format!("hls:{id}"),
    };
    // A camera or clip that left the programme is closed to the OBS source
    // now, not when its child ticket would lapse.
    let on_air: Vec<String> = chosen.iter().map(|id| obs_resource(id)).collect();
    access.retire_other_children(&state, &on_air).await;
    for id in chosen {
        let obs_resource = obs_resource(&id);
        let access = access
            .asset_ticket(&state, &format!("stream:{id}"), &obs_resource)
            .await?;
        let url = if let Some(replay) = &presentation.broadcast.replay {
            format!(
                "/api/media-assets/replay/{}/{id}/index.m3u8?ticket={access}",
                replay.id
            )
        } else {
            format!("/api/media-assets/hls/{id}/index.m3u8?ticket={access}")
        };
        let logical = id.strip_prefix("transcoded-").unwrap_or(&id);
        let fallback = available
            .iter()
            .find(|s| s.id == id)
            .map(|s| s.name.as_str())
            .unwrap_or(logical);
        streams.push(serde_json::json!({"id":logical,"label":presentation.stream_labels.get(logical).map(String::as_str).unwrap_or(fallback),"url":url}));
    }
    // Live diagram scenes carry their (static) topology; the delayed inputs
    // ride in the snapshot (`telemetry.diagram`).
    let diagram_scene = match resolved.as_ref().and_then(|r| r.diagram.as_ref()) {
        Some(id) => format!("diagram-{id}"),
        None => effective_scene.to_owned(),
    };
    let diagram_topology = crate::diagrams::is_scene(&diagram_scene)
        .then(|| crate::diagrams::scene_topology(&diagram_scene))
        .flatten();
    let studio_mode = match (&query.source, &query.scene) {
        (Some(_), _) => "source",
        (None, Some(_)) => "preview",
        _ => "program",
    };
    let studio = resolved.map(|r| {
        let mut value = r.value;
        value["mode"] = studio_mode.into();
        value["take_seq"] = presentation.broadcast.studio.take_seq.into();
        value["transition"] =
            serde_json::to_value(&presentation.broadcast.studio.transition).unwrap_or_default();
        value
    });
    // The page fetches the vehicle geometry (program_vehicle_geometry) only when this hash changes.
    let vehicle_geometry_hash = crate::vehicle_geometry::current(&state.app)
        .source
        .hash
        .clone();
    // The flight's track, events and prediction up to the programme's time
    // (docs/backend/program-trajectory.md); a replay has none.
    // Only a page that asks (`trajectory_after`, empty at first) gets it: monitors never do.
    let trajectory = if presentation.broadcast.replay.is_some() || query.trajectory_after.is_none()
    {
        serde_json::Value::Null
    } else {
        let config = trajectory::config(&state.app, &presentation);
        let pad = crate::antenna::snapshot().pad;
        trajectory::reply(
            &state.program_trajectory.lock().unwrap(),
            config,
            pad,
            target,
            query.trajectory_after.as_deref(),
        )
    };
    Ok(([(header::CACHE_CONTROL,"no-store")],Json(serde_json::json!({"broadcast":presentation.broadcast,"streams":streams,"server_now_ms":now,"telemetry":telemetry,"diagram_topology":diagram_topology,"studio":studio,"vehicle_geometry_hash":vehicle_geometry_hash,"trajectory":trajectory}))).into_response())
}

/// The station's vehicle geometry for the programme page (its silhouettes);
/// the same reply as `GET /api/vehicle/geometry`, under the programme ticket.
#[expect(
    clippy::result_large_err,
    reason = "Axum HTTP helpers retain the explicit Response rejection API without boxing or changing endpoint behavior"
)]
async fn program_vehicle_geometry(
    State(state): State<Arc<MediaState>>,
    Query(query): Query<MediaQuery>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    audience_access(&state, &headers, &query, "program", "program").await?;
    let geometry = crate::vehicle_geometry::current(&state.app);
    Ok((
        [(header::CACHE_CONTROL, "no-cache")],
        Json(geometry.as_ref().clone()),
    )
        .into_response())
}

#[derive(Deserialize)]
struct AudioCursor {
    #[serde(default)]
    after: u64,
}

#[expect(
    clippy::result_large_err,
    reason = "Axum HTTP helpers retain the explicit Response rejection API without boxing or changing endpoint behavior"
)]
async fn program_audio(
    State(state): State<Arc<MediaState>>,
    Query(query): Query<MediaQuery>,
    Query(cursor): Query<AudioCursor>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let access = audience_access(&state, &headers, &query, "program", "program").await?;
    let broadcast = read_presentation(&state).await?.broadcast;
    let audio_delay = query
        .playback_ms
        .filter(|at| *at <= now_ms() && now_ms() - *at <= 90_000)
        .map(|at| ((now_ms() - at).div_ceil(1000) as u32).max(broadcast.delay_seconds))
        .unwrap_or(broadcast.delay_seconds);
    let batch = if (broadcast.comms_audio_enabled || broadcast.commentary_audio_enabled)
        && broadcast.replay.is_none()
    {
        // A deafened account hears no crew audio here either (`voice`,
        // "Moderation"); the OBS programme output is not an account.
        let crew = match &access {
            super::audience::AudienceAccess::Session(_, principal) => {
                state.voice.crew_audible(principal).await
            }
            super::audience::AudienceAccess::Obs { .. } => true,
        };
        state
            .voice
            .audience_batch(
                cursor.after,
                audio_delay,
                crew,
                crate::voice::stream_gain::MixGain {
                    comms_db: broadcast.comms_audio_gain_db,
                    commentary_db: broadcast.commentary_audio_gain_db,
                },
            )
            .await
    } else {
        serde_json::json!({"enabled":false,"generation":0,"cursor":0,"frames":[]})
    };
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(batch)).into_response())
}

#[expect(
    clippy::result_large_err,
    reason = "Axum HTTP helpers retain the explicit Response rejection API without boxing or changing endpoint behavior"
)]
async fn dashboard_status(
    State(state): State<Arc<MediaState>>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    authorize(&state, &headers, Permission::ViewData).await?;
    let presentation = read_presentation(&state).await?;
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        Json(telemetry_snapshot(&state.app, &presentation, now_ms())),
    )
        .into_response())
}
pub(in crate::media) fn telemetry_snapshot(
    app: &AppState,
    presentation: &Presentation,
    now: u64,
) -> serde_json::Value {
    let phase = *app.state.lock().unwrap();
    let (profile_id, profile) = presentation.broadcast.rundown.profile_with_fc(
        phase,
        app.fc_phase.snapshot().map(|seen| seen.phase),
        crate::runtime_mode::is_test_fire(),
    );
    let fill_source = app.fill_targets.lock().unwrap().fill_source;
    let stats: Vec<_> = {
        let rows = app.recent_telemetry_cache.lock().unwrap();
        profile.stats.iter().map(|stat| {
            let (binding, absolute) = stat.binding_for_fill(fill_source);
            let value = rows.iter().rev().find(|r|r.data_type==binding.data_type && binding.sender_id.as_ref().is_none_or(|s|s==&r.sender_id))
                // Keep the existing programme row/now timestamp domain. A future
                // row must be unknown, never saturating-subtracted to age zero.
                .filter(|r| u64::try_from(r.timestamp_ms).ok()
                    .and_then(|at| now.checked_sub(at)).is_some_and(|age| age < 5000))
                .and_then(|r|r.values.get(binding.index).copied().flatten())
                .map(|v|if absolute {v.abs()}else{v}).map(|v|v*binding.scale+binding.offset).filter(|v|v.is_finite());
            serde_json::json!({"label":stat.label,"value":value,"unit":stat.unit,"precision":stat.precision,"format":stat.format,"binding":binding})
        }).collect()
    };
    let procedure = crate::telemetry_task::procedure_clock::for_wall(now);
    let clock = app.launch_clock_snapshot();
    let sampled = procedure.timestamp_ms();
    let remaining = if clock.kind == crate::telemetry_db::LaunchClockKind::TMinus {
        match (clock.anchor_timestamp_ms, clock.duration_ms) {
            (Some(anchor), Some(duration)) => {
                Some(duration.saturating_sub(sampled.saturating_sub(anchor)))
            }
            (Some(target), None) => Some(target.saturating_sub(sampled)),
            (None, Some(duration)) => Some(duration),
            _ => None,
        }
    } else {
        None
    };
    let stream_clock = crate::sequence_stream::Clock {
        kind: match clock.kind {
            crate::telemetry_db::LaunchClockKind::Idle => "idle",
            crate::telemetry_db::LaunchClockKind::TMinus => "t_minus",
            crate::telemetry_db::LaunchClockKind::TPlus => "t_plus",
        }
        .into(),
        source_kind: if procedure.model_monotonic_ms().is_some() {
            "model_procedure"
        } else {
            "host_wall"
        }
        .into(),
        sampled_timestamp_ms: sampled,
        anchor_timestamp_ms: clock.anchor_timestamp_ms,
        duration_ms: clock.duration_ms,
        remaining_ms: remaining,
        advancing: false,
    };
    let sequence_visuals = crate::sequence_stream::project(
        stream_clock,
        Some(crate::gse::progress::stream_observation(app)),
        app.umbilical_stream_outputs(),
        app.umbilical_stream_commands(),
    );
    // Diagram inputs only while a diagram scene can be shown (no cost otherwise).
    let diagram_wanted = crate::diagrams::is_scene(&presentation.broadcast.layout)
        || presentation
            .broadcast
            .rundown
            .profiles
            .values()
            .any(|p| crate::diagrams::is_scene(&p.scene))
        || presentation.broadcast.studio.wants_diagram();
    let diagram = diagram_wanted.then(|| crate::diagrams::program_inputs(app, now));
    serde_json::json!({"phase":format!("{phase:?}"),"test_fire_mode":crate::runtime_mode::is_test_fire(),"stats":stats,"profile":profile_id,"cycle_seconds":profile.cycle_seconds,"stats_per_page":profile.stats_per_page,"scene":profile.scene,"positions":crate::antenna::snapshot(),"t_clock":program_t_clock(&clock,sampled),"sequence_visuals":sequence_visuals,"diagram":diagram})
}

fn valid_hls_file(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 180
        && !name.contains("..")
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
        && [".m3u8", ".mp4", ".m4s", ".ts"]
            .iter()
            .any(|s| name.ends_with(s))
}
pub(super) fn rewrite_playlist(text: &str, ticket: &str) -> Result<String, ()> {
    let uri = |v: &str| -> Result<String, ()> {
        parse_hls_uri(v)?;
        Ok(format!(
            "{v}{}ticket={ticket}",
            if v.contains('?') { "&" } else { "?" }
        ))
    };
    text.lines()
        .map(|line| {
            if line.starts_with('#') {
                if let Some((prefix, rest)) = line.split_once("URI=\"") {
                    let (name, suffix) = rest.split_once('"').ok_or(())?;
                    Ok(format!("{prefix}URI=\"{}\"{suffix}", uri(name)?))
                } else {
                    Ok(line.into())
                }
            } else if line.is_empty() {
                Ok(String::new())
            } else {
                uri(line)
            }
        })
        .collect::<Result<Vec<_>, _>>()
        .map(|v| v.join("\n") + "\n")
}
pub(super) fn parse_hls_uri(uri: &str) -> Result<&str, ()> {
    let (file, query) = uri
        .split_once('?')
        .map_or((uri, None), |(f, q)| (f, Some(q)));
    if !valid_hls_file(file) {
        return Err(());
    }
    if let Some(query) = query {
        let mut seen = std::collections::HashSet::new();
        for pair in query.split('&') {
            let (k, v) = pair.split_once('=').ok_or(())?;
            if !seen.insert(k)
                || !match k {
                    "session" => valid_id(v),
                    "cookieCheck" => v == "1",
                    _ => false,
                }
            {
                return Err(());
            }
        }
    }
    Ok(file)
}
/// Retain only complete segments older than the audience delay. This is enforced
/// again on segment fetch, not merely a seek instruction in a viewer's browser.
pub(super) fn delayed_playlist(
    text: &str,
    cutoff: u64,
) -> Result<(String, Vec<(String, u64)>), ()> {
    if !text.contains("#EXTINF:") {
        return Ok((text.into(), Vec::new()));
    }
    // MediaMTX dates only the last few segments. Back-propagate its first anchor
    // over preceding EXTINF durations, then emit that anchor in our shortened list.
    let mut preceding = 0.0_f64;
    let mut initial = None;
    for line in text.lines() {
        if let Some(date) = line.strip_prefix("#EXT-X-PROGRAM-DATE-TIME:") {
            let anchor =
                time::OffsetDateTime::parse(date, &time::format_description::well_known::Rfc3339)
                    .map_err(|_| ())?
                    .unix_timestamp_nanos()
                    / 1_000_000;
            initial =
                Some(u64::try_from(anchor - (preceding * 1000.0).round() as i128).map_err(|_| ())?);
            break;
        }
        if line == "#EXT-X-DISCONTINUITY" {
            return Err(());
        }
        if let Some(value) = line.strip_prefix("#EXTINF:") {
            let d: f64 = value.split(',').next().ok_or(())?.parse().map_err(|_| ())?;
            if !d.is_finite() || d <= 0.0 || d > 30.0 {
                return Err(());
            }
            preceding += d;
        }
    }
    let mut result = Vec::new();
    let mut pending = Vec::new();
    let mut end_ms = Some(initial.ok_or(())?);
    let mut first = true;
    let mut duration = 0.0_f64;
    let mut segments = Vec::new();
    let mut count = 0;
    for line in text.lines() {
        if let Some(date) = line.strip_prefix("#EXT-X-PROGRAM-DATE-TIME:") {
            let date =
                time::OffsetDateTime::parse(date, &time::format_description::well_known::Rfc3339)
                    .map_err(|_| ())?;
            end_ms = Some(
                (date.unix_timestamp_nanos() / 1_000_000)
                    .try_into()
                    .map_err(|_| ())?,
            );
            pending.push(line.to_string());
        } else if let Some(value) = line.strip_prefix("#EXTINF:") {
            if first {
                first = false;
                if !pending
                    .iter()
                    .any(|l: &String| l.starts_with("#EXT-X-PROGRAM-DATE-TIME:"))
                {
                    let date = time::OffsetDateTime::from_unix_timestamp_nanos(
                        end_ms.ok_or(())? as i128 * 1_000_000,
                    )
                    .map_err(|_| ())?
                    .format(&time::format_description::well_known::Rfc3339)
                    .map_err(|_| ())?;
                    pending.push(format!("#EXT-X-PROGRAM-DATE-TIME:{date}"));
                }
            }
            duration = value.split(',').next().ok_or(())?.parse().map_err(|_| ())?;
            if !duration.is_finite() || duration <= 0.0 || duration > 30.0 {
                return Err(());
            }
            pending.push(line.to_string());
        } else if line.starts_with("#EXT-X-MAP:") {
            let (_, rest) = line.split_once("URI=\"").ok_or(())?;
            let (name, _) = rest.split_once('"').ok_or(())?;
            segments.push((parse_hls_uri(name)?.into(), 0));
            result.push(line.to_string());
        } else if !line.is_empty() && !line.starts_with('#') {
            let end = end_ms.ok_or(())? + (duration * 1000.0).ceil() as u64;
            segments.push((parse_hls_uri(line)?.into(), end));
            if end <= cutoff {
                result.append(&mut pending);
                result.push(line.to_string());
                count += 1;
            } else {
                pending.clear();
            }
            end_ms = Some(end);
        } else if line.starts_with("#EXT-X-DISCONTINUITY") {
            pending.push(line.to_string());
        } else {
            result.push(line.to_string());
        }
    }
    if count == 0 {
        return Err(());
    }
    Ok((result.join("\n") + "\n", segments))
}
#[expect(
    clippy::result_large_err,
    reason = "Axum HTTP helpers retain the explicit Response rejection API without boxing or changing endpoint behavior"
)]
async fn hls(
    State(state): State<Arc<MediaState>>,
    Path((id, file)): Path<(String, String)>,
    Query(query): Query<MediaQuery>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    hls_impl(state, id, file, query, headers, false).await
}
#[expect(
    clippy::result_large_err,
    reason = "Axum HTTP helpers retain the explicit Response rejection API without boxing or changing endpoint behavior"
)]
pub(crate) async fn raw_hls(
    State(state): State<Arc<MediaState>>,
    Path((id, file)): Path<(String, String)>,
    Query(query): Query<MediaQuery>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    hls_impl(state, id, file, query, headers, true).await
}
#[expect(
    clippy::result_large_err,
    reason = "Axum HTTP helpers retain the explicit Response rejection API without boxing or changing endpoint behavior"
)]
async fn hls_impl(
    state: Arc<MediaState>,
    id: String,
    file: String,
    query: MediaQuery,
    headers: HeaderMap,
    raw: bool,
) -> ApiResult<Response> {
    check_id(&id)?;
    if !valid_hls_file(&file) {
        return Err(error(StatusCode::BAD_REQUEST, "Invalid HLS path"));
    }
    // A clean OBS source reads only the cameras the programme handed it
    // (`hls:` child tickets); raw inputs stay the stream manager's.
    let (resource, obs_resource) = if raw {
        (format!("raw-stream:{id}"), format!("raw-stream:{id}"))
    } else {
        (format!("stream:{id}"), format!("hls:{id}"))
    };
    let reader = audience_access(&state, &headers, &query, &resource, &obs_resource).await?;
    if raw {
        reader.authorize_preview(&state).await?;
    }
    let broadcast = read_presentation(&state).await?.broadcast;
    if !raw
        && broadcast
            .hidden_stream_ids
            .iter()
            .any(|hidden| hidden == id.strip_prefix("transcoded-").unwrap_or(&id))
    {
        return Err(error(StatusCode::FORBIDDEN, "Camera removed from program"));
    }
    let cutoff = now_ms().saturating_sub(broadcast.delay_seconds as u64 * 1000);
    if !raw && !file.ends_with(".m3u8") {
        let segments = state.hls_segments.lock().await;
        if !segments
            .get(&(id.clone(), file.clone()))
            .is_some_and(|end| *end <= cutoff)
        {
            return Err(error(
                StatusCode::FORBIDDEN,
                "Segment is not yet released to the audience",
            ));
        }
    }
    if query.session.as_ref().is_some_and(|s| !valid_id(s)) {
        return Err(error(StatusCode::BAD_REQUEST, "Invalid HLS session"));
    }
    let suffix = query
        .session
        .as_ref()
        .map(|s| format!("&session={s}"))
        .unwrap_or_default();
    let request = state
        .client
        .get(format!(
            "{}/{id}/{file}?cookieCheck=1{suffix}",
            state.hls_url.trim_end_matches('/')
        ))
        .basic_auth("groundstation", Some(&state.relay_password));
    let response = request.send().await.map_err(upstream_error)?;
    if !response.status().is_success() {
        return Err(error(
            StatusCode::BAD_GATEWAY,
            "Delayed video not yet available",
        ));
    }
    if response
        .content_length()
        .is_some_and(|n| n > 8 * 1024 * 1024)
    {
        return Err(error(StatusCode::BAD_GATEWAY, "HLS segment too large"));
    }
    let mut response = response;
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(upstream_error)? {
        if bytes.len() + chunk.len() > 8 * 1024 * 1024 {
            return Err(error(StatusCode::BAD_GATEWAY, "HLS segment too large"));
        }
        bytes.extend_from_slice(&chunk);
    }
    let content = if file.ends_with(".m3u8") {
        let access = reader.playlist_ticket(&state, &resource).await?;
        let (delayed, entries) = if raw {
            (
                std::str::from_utf8(&bytes)
                    .map_err(|_| error(StatusCode::BAD_GATEWAY, "Invalid playlist"))?
                    .to_owned(),
                Vec::new(),
            )
        } else {
            delayed_playlist(
                std::str::from_utf8(&bytes)
                    .map_err(|_| error(StatusCode::BAD_GATEWAY, "Invalid playlist"))?,
                cutoff,
            )
            .map_err(|_| {
                error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "Building delayed video buffer",
                )
            })?
        };
        {
            let mut segments = state.hls_segments.lock().await;
            segments.retain(|_, end| *end == 0 || *end >= now_ms().saturating_sub(120000));
            if segments.len() > 20000 {
                segments.clear();
            }
            for (name, end) in entries {
                segments.insert((id.clone(), name), end);
            }
        }
        bytes = rewrite_playlist(&delayed, &access)
            .map_err(|_| error(StatusCode::BAD_GATEWAY, "Unsafe playlist URI"))?
            .into_bytes();
        "application/vnd.apple.mpegurl"
    } else {
        "video/mp4"
    };
    Ok((
        [
            (header::CONTENT_TYPE, content),
            (header::CACHE_CONTROL, "no-store"),
        ],
        bytes,
    )
        .into_response())
}

#[expect(
    clippy::result_large_err,
    reason = "Axum HTTP helpers retain the explicit Response rejection API without boxing or changing endpoint behavior"
)]
async fn roles(State(state): State<Arc<MediaState>>, headers: HeaderMap) -> ApiResult<Response> {
    let p = crate::web::authorize_headers(&state.app, &headers, Permission::ViewData).await?;
    if p.anonymous
        || !p
            .roles
            .iter()
            .any(|role| matches!(role, StreamRole::StreamAdmin | StreamRole::Admin))
    {
        return Err(error(
            StatusCode::FORBIDDEN,
            "Stream administrator required",
        ));
    }
    let config = state
        .app
        .auth
        .load_users_file()
        .map_err(|_| error(StatusCode::INTERNAL_SERVER_ERROR, "Cannot read accounts"))?;
    Ok(Json(config.users.into_iter().map(|u|serde_json::json!({"username":u.username,"roles":u.roles,"disabled":u.disabled})).collect::<Vec<_>>()).into_response())
}
#[derive(Deserialize)]
struct RoleChange {
    username: String,
    stream_master: bool,
}
#[expect(
    clippy::result_large_err,
    reason = "Axum HTTP helpers retain the explicit Response rejection API without boxing or changing endpoint behavior"
)]
async fn set_role(
    State(state): State<Arc<MediaState>>,
    headers: HeaderMap,
    Json(change): Json<RoleChange>,
) -> ApiResult<Response> {
    let _guard = state.presentation_write.lock().await;
    let p = crate::web::authorize_headers(&state.app, &headers, Permission::ViewData).await?;
    if p.anonymous
        || !p
            .roles
            .iter()
            .any(|role| matches!(role, StreamRole::StreamAdmin | StreamRole::Admin))
    {
        return Err(error(
            StatusCode::FORBIDDEN,
            "Stream administrator required",
        ));
    }
    let close_previews = state
        .app
        .auth
        .update_users(|config| {
            let user = config
                .users
                .iter_mut()
                .find(|u| u.username == change.username)
                .ok_or("Unknown user")?;
            user.roles.retain(|role| {
                *role != StreamRole::StreamMaster && *role != StreamRole::StreamViewer
            });
            if change.stream_master {
                user.roles.push(StreamRole::StreamMaster);
                user.permissions.view_data = true;
            } else if !user.roles.contains(&StreamRole::Admin) {
                // Administrators keep every capability; never store a
                // viewer restriction on them.
                user.roles.push(StreamRole::StreamViewer);
            }
            Ok(!change.stream_master
                && !user.permissions.send_commands
                && !user
                    .roles
                    .iter()
                    .any(|role| matches!(role, StreamRole::StreamAdmin | StreamRole::Admin)))
        })
        .map_err(|_| error(StatusCode::CONFLICT, "Cannot update stream role"))?;
    if close_previews {
        let mut sessions = state.preview_sessions.lock().await;
        let closing: Vec<_> = sessions
            .iter()
            .filter(|(owner, _, _)| owner == &change.username)
            .cloned()
            .collect();
        sessions.retain(|(owner, _, _)| owner != &change.username);
        drop(sessions);
        let state = state.clone();
        tokio::spawn(async move {
            for (_, id, session) in closing {
                let result = state
                    .client
                    .delete(format!(
                        "{}/{id}/whep/{session}",
                        state.webrtc_url.trim_end_matches('/')
                    ))
                    .timeout(Duration::from_secs(3))
                    .basic_auth("groundstation", Some(&state.relay_password))
                    .send()
                    .await;
                if !result
                    .is_ok_and(|r| r.status().is_success() || r.status() == StatusCode::NOT_FOUND)
                {
                    log::warn!(
                        "Stream role revoked but a live preview could not be closed; check video relay"
                    );
                }
            }
        });
    }
    log::info!(
        "Stream master role changed by {:?} for {:?}: {}",
        p.username,
        change.username,
        change.stream_master
    );
    Ok(Json(serde_json::json!({"saved":true})).into_response())
}
#[cfg(test)]
#[path = "program/tests.rs"]
mod tests;
#[path = "program/trajectory.rs"]
pub(in crate::media) mod trajectory;
