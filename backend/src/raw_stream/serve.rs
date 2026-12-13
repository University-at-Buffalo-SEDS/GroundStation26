//! Starting the feed, framing and the NDJSON/WebSocket endpoints.

use super::*;

/// Starts the station-wide catalog task once per process.
pub fn start(state: &Arc<AppState>) {
    static STARTED: OnceLock<()> = OnceLock::new();
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    if STARTED.set(()).is_err() {
        return;
    }
    let catalog = global_catalog().clone();
    let state = state.clone();
    let mut rx = state.ws_tx.subscribe();
    handle.spawn(async move {
        loop {
            match rx.recv().await {
                Ok(row) => {
                    if denied(&row.data_type) {
                        continue;
                    }
                    catalog.observe(&row_out(&state, &row), Instant::now());
                }
                Err(RecvError::Lagged(_)) => continue,
                Err(RecvError::Closed) => break,
            }
        }
    });
}
pub(super) fn station_provenance_json(state: &AppState) -> serde_json::Value {
    serde_json::json!({
        "station": if station_simulated() { "sim" } else { "live" },
        "igt_replay": !station_simulated() && state.igt.simulated(),
        "mode": crate::runtime_mode::label(crate::runtime_mode::current()),
    })
}
pub(super) async fn catalog(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<BTreeMap<String, String>>,
) -> Response {
    let viewer =
        match authorize_viewer(&state, &headers, query.get("token").map(String::as_str)).await {
            Ok(viewer) => viewer,
            Err(err) => return auth_failure(err),
        };
    let filter = match Filter::from_query(&query, viewer.scope()) {
        Ok(filter) => filter,
        Err(msg) => return (StatusCode::BAD_REQUEST, msg).into_response(),
    };
    Json(serde_json::json!({
        "schema": SCHEMA,
        "server_time_ms": now_ms(),
        "network_time_ms": network_now(&state),
        "provenance": station_provenance_json(&state),
        "viewer": viewer.hello_json(),
        "streams": global_catalog().snapshot(&filter, Instant::now()),
    }))
    .into_response()
}
// ---------------------------------------------------------------------------
// Feed sessions

pub(super) fn hello(state: &AppState, viewer: &Viewer, filter: &Filter) -> serde_json::Value {
    serde_json::json!({
        "ty": "hello",
        "schema": SCHEMA,
        "server_time_ms": now_ms(),
        "viewer": viewer.hello_json(),
        "filters": {
            "types": filter.types,
            "senders": filter.senders,
            "scope_types": filter.scope_types,
            "scope_senders": filter.scope_senders,
        },
        "limits": {
            "max_hz": filter.max_hz,
            "max_rows_per_s": filter.max_rows_per_s,
            "queue_rows": QUEUE_ROWS,
            "flush_ms": FLUSH_MS,
            "status_ms": STATUS_MS,
        },
        "provenance": station_provenance_json(state),
    })
}
pub(super) fn status(feed: &Feed) -> serde_json::Value {
    let c = feed.counters();
    serde_json::json!({
        "ty": "status",
        "sent": c.sent,
        "dropped_rate_cap": c.dropped_rate_cap,
        "dropped_backpressure": c.dropped_backpressure,
        "lagged": c.lagged,
        "queued": feed.queued(),
        "server_time_ms": now_ms(),
    })
}
pub(super) fn bye(reason: &str) -> serde_json::Value {
    serde_json::json!({"ty": "bye", "reason": reason})
}
pub(super) fn bye_reason(err: &AuthFailure) -> &'static str {
    match err {
        AuthFailure::Unauthorized(msg) if msg.contains("expired") => "expired",
        AuthFailure::Unauthorized(msg) if msg.contains("administrator") => "issuer_removed",
        AuthFailure::Unauthorized(_) | AuthFailure::Forbidden(_) => "revoked",
        AuthFailure::Internal(_) => "server_error",
    }
}
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Framing {
    /// One `{"ty":"rows","rows":[...]}` message per flush.
    Batches,
    /// One JSON object per line, rows as `{"ty":"row",...}`.
    Lines,
}
/// Reads the live fan-out into `feed` until `stop` fires.
pub(super) fn spawn_reader(
    state: Arc<AppState>,
    feed: Arc<Feed>,
    stop: tokio::sync::watch::Receiver<bool>,
) {
    let mut rx = state.ws_tx.subscribe();
    let mut stop = stop;
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = stop.changed() => break,
                received = rx.recv() => match received {
                    Ok(row) => {
                        if feed.admits(&row.data_type, &row.sender_id) {
                            feed.offer(row_out(&state, &row), Instant::now());
                        }
                    }
                    Err(RecvError::Lagged(missed)) => feed.note_lagged(missed),
                    Err(RecvError::Closed) => break,
                },
            }
        }
    });
}
/// Drives one feed: hello, rows, status, revocation. `send` returns false
/// when the client is gone.
pub(super) async fn run_feed<S, Fut>(
    state: Arc<AppState>,
    viewer: Viewer,
    filter: Filter,
    framing: Framing,
    mut send: S,
) where
    S: FnMut(String) -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let line = |value: serde_json::Value| match framing {
        Framing::Lines => format!("{value}\n"),
        Framing::Batches => value.to_string(),
    };
    let feed = Arc::new(Feed::new(filter.clone(), QUEUE_ROWS));
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    spawn_reader(state.clone(), feed.clone(), stop_rx);
    let deliver = |text: String| {
        let fut = send(text);
        async move { matches!(tokio::time::timeout(SEND_TIMEOUT, fut).await, Ok(true)) }
    };
    let mut deliver = deliver;
    if deliver(line(hello(&state, &viewer, &filter))).await {
        let mut tick = tokio::time::interval(Duration::from_millis(FLUSH_MS));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut last_status = Instant::now();
        let mut last_auth = Instant::now();
        let token = token_of(&viewer);
        loop {
            tick.tick().await;
            let now = Instant::now();
            if now.duration_since(last_auth) >= Duration::from_millis(AUTH_RECHECK_MS) {
                last_auth = now;
                if let Err(err) = recheck(&state, token.clone()).await {
                    let _ = deliver(line(bye(bye_reason(&err)))).await;
                    break;
                }
            }
            feed.release(now);
            let rows = feed.take();
            if !rows.is_empty() {
                let text = match framing {
                    Framing::Batches => serde_json::json!({"ty": "rows", "rows": rows}).to_string(),
                    Framing::Lines => rows
                        .iter()
                        .map(|row| serde_json::to_string(row).unwrap_or_default() + "\n")
                        .collect(),
                };
                if !deliver(text).await {
                    break;
                }
            }
            if now.duration_since(last_status) >= Duration::from_millis(STATUS_MS) {
                last_status = now;
                if !deliver(line(status(&feed))).await {
                    break;
                }
            }
        }
    }
    let _ = stop_tx.send(true);
}
pub(super) async fn ndjson_feed(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<BTreeMap<String, String>>,
) -> Response {
    let viewer =
        match authorize_viewer(&state, &headers, query.get("token").map(String::as_str)).await {
            Ok(viewer) => viewer,
            Err(err) => return auth_failure(err),
        };
    let filter = match Filter::from_query(&query, viewer.scope()) {
        Ok(filter) => filter,
        Err(msg) => return (StatusCode::BAD_REQUEST, msg).into_response(),
    };
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, Infallible>>(8);
    tokio::spawn(run_feed(
        state,
        viewer,
        filter,
        Framing::Lines,
        move |text: String| {
            let tx = tx.clone();
            async move { tx.send(Ok(Bytes::from(text))).await.is_ok() }
        },
    ));
    let body = futures::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    });
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/x-ndjson")
        .header(header::CACHE_CONTROL, "no-store")
        .header("X-Accel-Buffering", "no")
        .body(Body::from_stream(body))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}
pub(super) async fn ws_feed(
    ws: WebSocketUpgrade,
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<BTreeMap<String, String>>,
) -> Response {
    let viewer =
        match authorize_viewer(&state, &headers, query.get("token").map(String::as_str)).await {
            Ok(viewer) => viewer,
            Err(err) => return auth_failure(err),
        };
    let filter = match Filter::from_query(&query, viewer.scope()) {
        Ok(filter) => filter,
        Err(msg) => return (StatusCode::BAD_REQUEST, msg).into_response(),
    };
    ws.on_upgrade(move |socket| handle_ws(socket, state, viewer, filter))
}
pub(super) async fn handle_ws(
    socket: WebSocket,
    state: Arc<AppState>,
    viewer: Viewer,
    filter: Filter,
) {
    let (sink, mut incoming) = socket.split();
    let sink = Arc::new(tokio::sync::Mutex::new(sink));
    let (closed_tx, closed_rx) = tokio::sync::watch::channel(false);
    // The feed is read-only: incoming messages are ignored apart from close.
    let reader = tokio::spawn(async move {
        while let Some(Ok(message)) = incoming.next().await {
            if matches!(message, Message::Close(_)) {
                break;
            }
        }
        let _ = closed_tx.send(true);
    });
    let writer = sink.clone();
    run_feed(
        state,
        viewer,
        filter,
        Framing::Batches,
        move |text: String| {
            let writer = writer.clone();
            let closed = *closed_rx.borrow();
            async move {
                !closed
                    && writer
                        .lock()
                        .await
                        .send(Message::Text(text.into()))
                        .await
                        .is_ok()
            }
        },
    )
    .await;
    let mut sink = sink.lock().await;
    let _ = sink.send(Message::Close(None)).await;
    let _ = sink.close().await;
    reader.abort();
}
pub(super) fn now_ms() -> i64 {
    crate::telemetry_task::get_current_timestamp_ms() as i64
}
// ---------------------------------------------------------------------------
// Field names and units per data type (docs/data-pipeline.md section 2)

pub(super) const NONE: &[&str] = &[];
/// Field names and units of a data type; empty for unknown types and for
/// raw payload rows that carry no values (health words, SD status).
pub(crate) fn schema(data_type: &str) -> (&'static [&'static str], &'static [&'static str]) {
    match data_type {
        // DAQ
        "KG1000" => (&["kg1000_pin"], &["V"]),
        "KG50" => (&["kg50_pin"], &["V"]),
        "DAQ_KG50_SELECTED" => (&["source", "kg50_pin"], &["", "V"]),
        "DAQ_LOADCELL_CHAMBER" => (
            &["kg1000_pin", "chamber_pressure", "chamber_connector"],
            &["V", "psig", "V"],
        ),
        "DAQ_KG1000_SELECTED" => (
            &[
                "source",
                "kg1000_pin",
                "chamber_pressure",
                "chamber_connector",
            ],
            &["", "V", "psig", "V"],
        ),
        "LOADCELL_WEIGHT_KG" => (&["kg1000_mass"], &["kg"]),
        "LOADCELL_50_WEIGHT_KG" => (&["kg50_mass"], &["kg"]),
        "LOADCELL_FILL_PERCENT" => (&["fill"], &["%"]),
        "COMBUSTION_CHAMBER_PRESSURE" => (&["chamber_pressure"], &["psig"]),
        "COMBUSTION_CHAMBER_VOLTAGE" => (&["chamber_connector"], &["V"]),
        "COMBUSTION_CHAMBER_RANGE_STATUS" => (&["out_of_range"], &["0/1"]),
        "COMBUSTION_CHAMBER_PT_INSTALLED" => (&["installed"], &["0/1"]),
        "COMBUSTION_CHAMBER_SENSOR_STATUS" => (&["no_sensor"], &["0/1"]),
        "DAQ_ADC_TEMPERATURE" => (&["adc_die_temperature"], &["°C"]),
        "DAQ_SDADC_VOLTAGES" => (
            &["ch2", "ch3", "ch4", "ch5", "hvain1", "hvain2"],
            &["V", "V", "V", "V", "V", "V"],
        ),
        "DAQ_SAR_VOLTAGES" => (
            &[
                "sar_in1", "sar_in2", "sar_in3", "sar_in4", "sar_in5", "sar_in6", "sar_in7",
                "sar_in8",
            ],
            &["V", "V", "V", "V", "V", "V", "V", "V"],
        ),
        "DAQ_CURRENT_SENSE" => (
            &["j7", "j8", "j7_current", "j8_current"],
            &["V", "V", "A", "A"],
        ),
        "DAQ_POWER_MONITOR" => (
            &["vmon", "imon", "vmain", "input_current"],
            &["V", "V", "V", "A"],
        ),
        // Valve board, actuator board, gateway
        "OX_TANK_PRESSURE" | "FUEL_TANK_PRESSURE" => (&["tank_pressure_raw"], &["psi"]),
        "PRESSURE_TRANSDUCER_CALIBRATED" => (&["tank_pressure"], &["psi"]),
        "VALVE_STATE" => (
            &[
                "pilot",
                "normally_open_vent",
                "dump",
                "igniter",
                "nitrogen",
                "nitrous",
                "plumbing_retracted",
                "reserved",
            ],
            &[
                "open",
                "open",
                "open",
                "on",
                "open",
                "open",
                "retracted",
                "",
            ],
        ),
        "IGNITER_SENSE_SIGNAL" => (&["raw_counts", "signal", "current"], &["counts", "V", "A"]),
        "BATTERY_VOLTAGE" => (&["voltage"], &["V"]),
        "BATTERY_CURRENT" => (&["current"], &["A"]),
        // Flight computer
        "ACCEL_DATA" | "SIM_ACCEL_DATA" => (&["x", "y", "z"], &["m/s²", "m/s²", "m/s²"]),
        "GYRO_DATA" | "SIM_GYRO_DATA" => (&["x", "y", "z"], &["deg/s", "deg/s", "deg/s"]),
        "IMU_DATA" | "SIM_IMU_DATA" => (
            &[
                "accel_x", "accel_y", "accel_z", "gyro_x", "gyro_y", "gyro_z",
            ],
            &["m/s²", "m/s²", "m/s²", "deg/s", "deg/s", "deg/s"],
        ),
        "BAROMETER_DATA" | "SIM_BAROMETER_DATA" => (
            &["altitude", "pressure", "temperature"],
            &["m", "hPa", "°C"],
        ),
        "ASCENT_STATE" | "SIM_ASCENT_STATE" => (
            &["q0", "q1", "q2", "q3", "altitude", "velocity"],
            &["", "", "", "", "m", "m/s"],
        ),
        "DESCENT_STATE" | "SIM_DESCENT_STATE" => (
            &["latitude", "longitude", "altitude", "velocity"],
            &["deg", "deg", "m", "m/s"],
        ),
        "GPS_DATA" | "SIM_GPS_DATA" => {
            (&["latitude", "longitude", "altitude"], &["deg", "deg", "m"])
        }
        // The RF board's navigation fix.
        "GPS_NAV" => (
            &[
                "latitude",
                "longitude",
                "altitude",
                "vel_north",
                "vel_east",
                "vel_down",
                "h_accuracy",
                "v_accuracy",
                "speed_accuracy",
                "fix_type",
                "satellites",
            ],
            &[
                "deg",
                "deg",
                "m",
                "m/s",
                "m/s",
                "m/s",
                "m (-1 unknown)",
                "m (-1 unknown)",
                "m/s (-1 unknown)",
                "0 none/2 2D/3 3D/4 GNSS+DR",
                "count",
            ],
        ),
        "GPS_SATELLITE_NUMBER" => (&["satellites"], &["count"]),
        "GPS_STATUS" => (
            &["module", "satellites", "last_byte_age", "last_fix_age"],
            &["0 none/1 silent/2 no fix/3 fix", "count", "s", "s"],
        ),
        "VEHICLE_SPEED" => (&["speed"], &["m/s"]),
        "VEHICLE_ATTITUDE" => (
            &["q_w", "q_x", "q_y", "q_z", "heading", "tilt"],
            &["", "", "", "", "deg", "deg"],
        ),
        "LAUNCH_SITE" => (&["latitude", "longitude", "altitude"], &["deg", "deg", "m"]),
        "FLIGHT_STATE" => (&["state"], &["enum"]),
        "SIM_SAMPLE" => (
            &["w0", "w1", "w2", "w3", "w4", "w5", "w6", "w7"],
            &["", "", "", "", "", "", "", ""],
        ),
        other => derived_battery_schema(other).unwrap_or((NONE, NONE)),
    }
}
/// Derived battery rows (`emit_derived_battery_rows`) share suffixes.
pub(super) fn derived_battery_schema(
    data_type: &str,
) -> Option<(&'static [&'static str], &'static [&'static str])> {
    const TABLE: &[(&str, &[&str], &[&str])] = &[
        ("_PERCENT", &["percent"], &["%"]),
        ("_DROP_RATE_V_PER_MIN", &["drop_rate"], &["V/min"]),
        ("_REMAINING_MINUTES", &["remaining"], &["min"]),
        ("_REMAINING_DAYS", &["days"], &["d"]),
        ("_REMAINING_HOURS", &["hours"], &["h"]),
        ("_REMAINING_MINUTES_PART", &["minutes"], &["min"]),
    ];
    if !(data_type.contains("BATTERY") || data_type.contains("POWER")) {
        return None;
    }
    TABLE
        .iter()
        .find(|(suffix, _, _)| data_type.ends_with(suffix))
        .map(|(_, fields, units)| (*fields, *units))
}
