//! Plan storage, CSV/replay documents and HTTP routes.

use super::*;

/// Stored plan ids with their creation time, oldest first.
pub(super) fn list_ids(dir: &Path) -> Vec<(String, i64)> {
    let mut out: Vec<(String, i64)> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().to_string();
            let id = name.strip_suffix(".json")?.to_string();
            let ms = id.split('-').nth(1)?.parse().ok()?;
            valid_id(&id).then_some((id, ms))
        })
        .collect();
    out.sort_by(|a, b| a.1.cmp(&b.1).then(a.0.cmp(&b.0)));
    out
}
pub(crate) fn load(dir: &Path, id: &str) -> Option<Value> {
    if !valid_id(id) {
        return None;
    }
    serde_json::from_slice(&std::fs::read(dir.join(format!("{id}.json"))).ok()?).ok()
}
pub(crate) fn summary(plan: &Value) -> Value {
    json!({
        "id": plan["id"], "label": plan["label"], "kind": plan["kind"], "created_ms": plan["created_ms"], "created_by": plan["created_by"],
        "fill_kg": plan["summary"]["fill_kg"], "supercharge_psi": plan["summary"]["supercharge_psi"], "apogee_m": plan["summary"]["apogee_m"],
        "landing": if plan["landing"].is_object() { json!({
            "lat_deg": plan["landing"]["lat_deg"], "lon_deg": plan["landing"]["lon_deg"],
            "drift_m": plan["summary"]["drift_m"], "bearing_deg": plan["summary"]["drift_bearing_deg"],
        }) } else { Value::Null },
        "dispersion_samples": plan["dispersion"]["samples"].as_u64().unwrap_or(0),
        "warnings": plan["warnings"].as_array().map_or(0, Vec::len),
    })
}
/// Newest first.
pub(crate) fn list(dir: &Path) -> Vec<Value> {
    list_ids(dir)
        .into_iter()
        .rev()
        .filter_map(|(id, _)| load(dir, &id))
        .collect()
}
// ------------------------------------------------------------ CSV

pub(super) fn csv_num(v: &Value) -> String {
    match v.as_f64() {
        Some(x) => format!("{x}"),
        None => String::new(),
    }
}
/// The trajectory as CSV (one row per point; `event` names the events that
/// happened since the previous row), or the burn curves for a burn plan.
pub(crate) fn csv(plan: &Value) -> String {
    let mut out = String::new();
    if plan["kind"] == "burn" {
        let b = &plan["burn"];
        out.push_str(
            "t_s,thrust_n,chamber_psi,tank_psi,mdot_ox_kg_s,mdot_fuel_kg_s,of_ratio,n2o_kg\n",
        );
        let cols = [
            "t_s",
            "thrust_n",
            "chamber_psi",
            "tank_psi",
            "mdot_ox_kg_s",
            "mdot_fuel_kg_s",
            "of_ratio",
            "n2o_kg",
        ];
        if b.is_object() {
            for i in 0..b["t_s"].as_array().map_or(0, Vec::len) {
                out.push_str(
                    &cols
                        .iter()
                        .map(|c| csv_num(&b[c][i]))
                        .collect::<Vec<_>>()
                        .join(","),
                );
                out.push('\n');
            }
        } else {
            out.clear();
            out.push_str("t_s,thrust_n\n");
            let t = &plan["thrust_curve"];
            for i in 0..t["t_s"].as_array().map_or(0, Vec::len) {
                out.push_str(&format!(
                    "{},{}\n",
                    csv_num(&t["t_s"][i]),
                    csv_num(&t["thrust_n"][i])
                ));
            }
        }
        return out;
    }
    out.push_str("t_s,phase,event,east_m,north_m,up_m,latitude_deg,longitude_deg,altitude_msl_m,v_east_mps,v_north_mps,v_up_mps,qw,qx,qy,qz\n");
    let events = plan["events"].as_array().cloned().unwrap_or_default();
    let mut prev_t = f64::NEG_INFINITY;
    for p in plan["points"].as_array().into_iter().flatten() {
        let t = p["t_s"].as_f64().unwrap_or(0.0);
        let names: Vec<&str> = events
            .iter()
            .filter(|e| {
                e["t_s"]
                    .as_f64()
                    .is_some_and(|et| et > prev_t && et <= t + 1e-9)
            })
            .filter_map(|e| e["kind"].as_str())
            .collect();
        prev_t = t;
        let q = &p["attitude_q"];
        let row = [
            csv_num(&p["t_s"]),
            p["phase"].as_str().unwrap_or_default().to_string(),
            names.join(" "),
            csv_num(&p["e_m"]),
            csv_num(&p["n_m"]),
            csv_num(&p["u_m"]),
            csv_num(&p["lat_deg"]),
            csv_num(&p["lon_deg"]),
            csv_num(&p["alt_msl_m"]),
            csv_num(&p["ve_mps"]),
            csv_num(&p["vn_mps"]),
            csv_num(&p["vu_mps"]),
            csv_num(&q[0]),
            csv_num(&q[1]),
            csv_num(&q[2]),
            csv_num(&q[3]),
        ];
        out.push_str(&row.join(","));
        out.push('\n');
    }
    out
}
// ------------------------------------------------------------ replay

/// FlightState codes the replay rows use (crate::types::FlightState).
pub(super) fn state_code(phase: &str) -> u8 {
    match phase {
        "pad" => 6,
        "boost" => 8,
        "coast" => 9,
        "drogue" => 11,
        "main" => 12,
        _ => 13,
    }
}
/// The plan as a portable replay document (docs/flight-plans.md): FC
/// `GPS_DATA`, `BAROMETER_DATA` and `FLIGHT_STATE` rows, ignition at
/// `created_ms`, 10 Hz in ascent and 2 Hz in descent.
pub(crate) fn replay_document(plan: &Value) -> Value {
    let t0 = plan["created_ms"].as_i64().unwrap_or(0);
    let site_alt = plan["site"]["alt_msl_m"].as_f64().unwrap_or(0.0);
    let p_sl = plan["inputs"]["weather"]["surface_pressure_pa"].as_f64();
    let temp_c = plan["inputs"]["weather"]["surface_temp_c"]
        .as_f64()
        .unwrap_or(15.0);
    let (dtk, psl) = flight::atmosphere_for_surface(site_alt, temp_c, p_sl);
    let mut samples = Vec::new();
    let mut id = 0u64;
    let mut push = |t_ms: i64, data_type: &str, values: Value, phase: Option<&str>| {
        id += 1;
        samples.push(json!({"id": id, "timestamp_ms": t_ms, "sender_id": "FC", "data_type": data_type, "values": values, "phase": phase, "source_timestamp_ms": null}));
    };
    let mut last_phase = String::new();
    let mut last_ms = i64::MIN;
    for p in plan["points"].as_array().into_iter().flatten() {
        let t_ms = t0 + (p["t_s"].as_f64().unwrap_or(0.0) * 1000.0).round() as i64;
        let phase = p["phase"].as_str().unwrap_or("pad");
        if phase != last_phase {
            let name = match phase {
                "pad" => "Armed",
                "boost" => "Ascent",
                "coast" => "Coast",
                "drogue" => "Descent",
                "main" => "Reefing",
                _ => "Landed",
            };
            push(t_ms, "FLIGHT_STATE", json!([state_code(phase)]), Some(name));
            last_phase = phase.to_string();
        }
        let step = if matches!(phase, "drogue" | "main") {
            500
        } else {
            100
        };
        if t_ms.saturating_sub(last_ms) < step && phase != "landed" {
            continue;
        }
        last_ms = t_ms;
        let alt_agl = p["u_m"].as_f64().unwrap_or(0.0);
        let (t_k, p_pa, ..) = flight::atmosphere(site_alt + alt_agl, dtk, psl);
        push(
            t_ms,
            "GPS_DATA",
            json!([p["lat_deg"], p["lon_deg"], p["alt_msl_m"]]),
            None,
        );
        push(
            t_ms,
            "BAROMETER_DATA",
            json!([round(alt_agl, 2), round(p_pa, 1), round(t_k - 273.15, 2)]),
            None,
        );
    }
    let end = samples
        .last()
        .and_then(|s| s["timestamp_ms"].as_i64())
        .unwrap_or(t0);
    let label = format!("Predicted: {}", plan["label"].as_str().unwrap_or_default());
    json!({
        "format": "seds-replay", "version": 1, "predicted": true, "label": label,
        "recording": label, "mode": "flight",
        "configuration_provenance": "Flight plan computed by the station's flight model; predicted, not recorded.",
        "replay_context": {"recorded_mode": "normal", "provenance": "predicted", "predicted": true, "flight_plan": plan["id"], "start_ms": t0, "end_ms": end, "replay": true, "read_only": true},
        "snapshot": {"start_ms": t0, "end_ms": end, "upper_id": samples.len()},
        "samples": samples,
    })
}
/// The replay rows as the station's recording CSV columns.
pub(crate) fn replay_csv(replay: &Value) -> String {
    let mut out = String::from(
        "id,received_timestamp_ms,source_timestamp_ms,sender_id,data_type,values_json,payload_json\n",
    );
    for s in replay["samples"].as_array().into_iter().flatten() {
        let values = serde_json::to_string(&s["values"])
            .unwrap_or_default()
            .replace('"', "\"\"");
        out.push_str(&format!(
            "{},{},,\"FC\",\"{}\",\"{}\",\"[]\"\n",
            s["id"],
            s["timestamp_ms"],
            s["data_type"].as_str().unwrap_or_default(),
            values
        ));
    }
    out
}
/// The track as the recording trajectory route returns it.
pub(crate) fn replay_trajectory(replay: &Value) -> Value {
    let mut first = true;
    let points: Vec<Value> = replay["samples"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|s| s["data_type"] == "GPS_DATA")
        .map(|s| {
            let v = json!({"timestamp_ms": s["timestamp_ms"], "latitude": s["values"][0], "longitude": s["values"][1], "altitude_m": s["values"][2], "break_before": first});
            first = false;
            v
        })
        .collect();
    json!({"upper_id": replay["snapshot"]["upper_id"], "source_sender_id": "FC", "points": points, "truncated": false, "sampled": false})
}
// ------------------------------------------------------------ HTTP

pub(super) fn error((status, text): (StatusCode, String)) -> Response {
    (status, Json(json!({"error": text}))).into_response()
}
pub(super) fn wall_ms() -> i64 {
    crate::telemetry_task::get_current_timestamp_ms() as i64
}
pub(super) fn may_run(p: &AuthPrincipal) -> bool {
    !p.anonymous && p.permissions.send_commands
}
pub(super) async fn get_list(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(r) = crate::web::authorize_headers(&state, &headers, Permission::ViewData).await {
        return r;
    }
    let dir = directory(&state);
    let st = state.clone();
    let (plans, defaults) = tokio::task::spawn_blocking(move || {
        (
            list(&dir).iter().map(summary).collect::<Vec<_>>(),
            defaults(&st),
        )
    })
    .await
    .unwrap_or_default();
    (
        [(header::CACHE_CONTROL, "no-store")],
        Json(json!({"plans": plans, "defaults": defaults, "limits": {"max_samples": MAX_SAMPLES, "max_plans": MAX_PLANS}})),
    )
        .into_response()
}
pub(super) async fn post_run(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let p = match crate::web::authorize_headers(&state, &headers, Permission::ViewData).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    if !may_run(&p) {
        return error((StatusCode::FORBIDDEN, "Running a flight simulation needs permission to send commands (operator or administrator).".into()));
    }
    let request: Request = if body.is_empty() {
        Request::default()
    } else {
        match serde_json::from_slice(&body) {
            Ok(r) => r,
            Err(e) => return error(bad(format!("Invalid flight simulation request: {e}"))),
        }
    };
    let st = state.clone();
    let who = p.username.clone();
    let result = tokio::task::spawn_blocking(move || {
        let plan = compute(&st, &request, who, wall_ms())?;
        save(&directory(&st), &plan).map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("The plan was not saved: {e}"),
            )
        })?;
        Ok::<Value, (StatusCode, String)>(plan)
    })
    .await;
    match result {
        Ok(Ok(plan)) => {
            log::info!(
                "Flight plan {} computed by {}: {} kg, apogee {} m, {} dispersion samples in {} ms.",
                plan["id"].as_str().unwrap_or_default(),
                p.username.as_deref().unwrap_or("unknown"),
                plan["summary"]["fill_kg"],
                plan["summary"]["apogee_m"],
                plan["dispersion"]["samples"],
                plan["compute_ms"]
            );
            Json(plan).into_response()
        }
        Ok(Err(e)) => error(e),
        Err(_) => error((
            StatusCode::INTERNAL_SERVER_ERROR,
            "The flight simulation failed.".into(),
        )),
    }
}
pub(super) async fn read_plan(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    id: &str,
) -> Result<Value, Response> {
    crate::web::authorize_headers(state, headers, Permission::ViewData).await?;
    if !valid_id(id) {
        return Err(error(bad("Invalid plan id.")));
    }
    let dir = directory(state);
    let id = id.to_string();
    tokio::task::spawn_blocking(move || load(&dir, &id))
        .await
        .ok()
        .flatten()
        .ok_or_else(|| error((StatusCode::NOT_FOUND, "No such flight plan.".into())))
}
pub(super) async fn get_plan(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    UrlPath(id): UrlPath<String>,
) -> Response {
    match read_plan(&state, &headers, &id).await {
        Ok(plan) => Json(plan).into_response(),
        Err(r) => r,
    }
}
pub(super) async fn delete_plan(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    UrlPath(id): UrlPath<String>,
) -> Response {
    let p = match crate::web::authorize_headers(&state, &headers, Permission::ViewData).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    if !may_run(&p) {
        return error((
            StatusCode::FORBIDDEN,
            "Deleting a flight plan needs permission to send commands.".into(),
        ));
    }
    if !valid_id(&id) {
        return error(bad("Invalid plan id."));
    }
    match std::fs::remove_file(directory(&state).join(format!("{id}.json"))) {
        Ok(()) => Json(json!({"deleted": id})).into_response(),
        Err(_) => error((StatusCode::NOT_FOUND, "No such flight plan.".into())),
    }
}
pub(super) async fn get_csv(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    UrlPath(id): UrlPath<String>,
) -> Response {
    match read_plan(&state, &headers, &id).await {
        Ok(plan) => (
            [
                (header::CONTENT_TYPE, "text/csv; charset=utf-8".to_string()),
                (
                    header::CONTENT_DISPOSITION,
                    format!("attachment; filename=\"{id}.csv\""),
                ),
            ],
            csv(&plan),
        )
            .into_response(),
        Err(r) => r,
    }
}
pub(super) async fn get_json(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    UrlPath(id): UrlPath<String>,
) -> Response {
    match read_plan(&state, &headers, &id).await {
        Ok(plan) => (
            [
                (header::CONTENT_TYPE, "application/json".to_string()),
                (
                    header::CONTENT_DISPOSITION,
                    format!("attachment; filename=\"{id}.json\""),
                ),
            ],
            serde_json::to_vec_pretty(&plan).unwrap_or_default(),
        )
            .into_response(),
        Err(r) => r,
    }
}
pub(super) async fn get_bundle(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    UrlPath(id): UrlPath<String>,
) -> Response {
    let plan = match read_plan(&state, &headers, &id).await {
        Ok(plan) => plan,
        Err(r) => return r,
    };
    if plan["kind"] != "flight" || plan["points"].as_array().is_none_or(Vec::is_empty) {
        return error((
            StatusCode::CONFLICT,
            "A burn plan has no trajectory to replay.".into(),
        ));
    }
    match crate::recording_bundle::build_plan(state, &headers, &plan, wall_ms()).await {
        Ok(bytes) => (
            [
                (
                    header::CONTENT_TYPE,
                    crate::recording_bundle::MEDIA_TYPE.to_owned(),
                ),
                (
                    header::CONTENT_DISPOSITION,
                    format!("attachment; filename=\"{id}.gsreplay\""),
                ),
                (header::CACHE_CONTROL, "no-store".to_owned()),
            ],
            bytes,
        )
            .into_response(),
        Err(e) => error(e),
    }
}
pub(crate) fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/flight_plans", get(get_list))
        .route("/api/flight_plans/run", post(post_run))
        .route("/api/flight_plans/{id}", get(get_plan).delete(delete_plan))
        .route("/api/flight_plans/{id}/csv", get(get_csv))
        .route("/api/flight_plans/{id}/json", get(get_json))
        .route("/api/flight_plans/{id}/bundle", get(get_bundle))
}
