//! Valve state, GPS, layout, translation and map configuration routes.

use super::*;

/// Returns the most recent decoded valve-state row.
pub(super) async fn get_valve_state(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Err(response) = authorize_headers(&state, &headers, Permission::ViewData).await {
        return response;
    }
    // Latest valve state row: data_type = 'VALVE_STATE'
    let db = state.telemetry_read_pool();
    let row = sqlx::query(
        r#"
        SELECT timestamp_ms, values_json, payload_json
        FROM telemetry
        WHERE data_type = 'VALVE_STATE'
        ORDER BY timestamp_ms DESC
        LIMIT 1
        "#,
    )
    .fetch_optional(&db)
    .await
    .unwrap_or(None);

    let valve_state = row.map(|r| {
        let timestamp_ms: i64 = r.get::<i64, _>("timestamp_ms");
        let values = values_from_row(&r);
        let to_bool = |idx: usize| -> Option<bool> { value_at(&values, idx).map(|x| x >= 0.5) };

        ValveStateMsg {
            timestamp_ms,
            pilot_open: to_bool(0),
            normally_open_open: to_bool(1),
            dump_open: to_bool(2),
            igniter_on: to_bool(3),
            nitrogen_open: to_bool(4),
            nitrous_open: to_bool(5),
            retract_plumbing: to_bool(6),
        }
    });

    Json(valve_state).into_response()
}
pub(super) async fn get_antenna_status(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    if let Err(response) = authorize_headers(&state, &headers, Permission::ViewData).await {
        return response;
    }
    Json(crate::antenna::snapshot()).into_response()
}
/// Returns the latest GPS fix stored in telemetry history.
pub(super) async fn get_gps(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Err(response) = authorize_headers(&state, &headers, Permission::ViewData).await {
        return response;
    }
    let live_rocket = {
        let fixes = state.latest_gps_fix_by_sender.lock().unwrap();
        ["RF", "GB", "FC"]
            .iter()
            .filter_map(|sender_id| fixes.get(*sender_id))
            .chain(fixes.values())
            .find_map(|values| gps_point_from_values(values))
    };
    if live_rocket.is_some() {
        return Json(GpsResponse {
            rocket: live_rocket,
        })
        .into_response();
    }

    let db = state.telemetry_read_pool();
    // Prefer the normalized GPS stream, but keep compatibility with older row tags.
    let row = sqlx::query(
        r#"
        SELECT values_json, payload_json
        FROM telemetry
        WHERE data_type IN ('GPS_DATA', 'GPS_NAV', 'GPS', 'ROCKET_GPS')
        ORDER BY timestamp_ms DESC
        LIMIT 1
        "#,
    )
    .fetch_optional(&db)
    .await
    .unwrap_or(None);

    let rocket = row.and_then(|r| gps_point_from_values(&values_from_row(&r)));

    Json(GpsResponse { rocket }).into_response()
}
pub(super) fn gps_point_from_values(values: &[Option<f32>]) -> Option<GpsPoint> {
    // A no-fix row (zeros, NaN, or GPS_NAV fix type 0/1) is no rocket position.
    let fix = crate::gps_fix::GpsFix::from_values(values);
    let (lat, lon) =
        crate::geo_valid::checked_lat_lon_f32(value_at(values, 0), value_at(values, 1))
            .filter(|_| fix.has_fix())?;
    Some(GpsPoint { lat, lon })
}
/// Serves the current frontend layout configuration.
pub(super) async fn get_layout(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let principal = match authorize_headers(&state, &headers, Permission::ViewData).await {
        Ok(principal) => principal,
        Err(response) => return response,
    };
    match layout::load_layout() {
        Ok(mut layout) => {
            if !principal.permissions.send_commands {
                layout.actions_tab.actions.clear();
            } else if !principal.command_access.allowed_commands.is_empty() {
                layout.actions_tab.actions.retain(|action| {
                    principal
                        .command_access
                        .allowed_commands
                        .iter()
                        .any(|cmd| cmd == &action.cmd)
                });
            }
            Json(layout).into_response()
        }
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err).into_response(),
    }
}
pub(super) async fn get_translation_catalog(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<TranslationCatalogQuery>,
) -> impl IntoResponse {
    if let Err(response) = authorize_headers(&state, &headers, Permission::ViewData).await {
        return response;
    }
    Json::<TranslationCatalogResponse>(i18n::catalog_for_lang(&query.lang)).into_response()
}
pub(super) async fn post_translate_texts(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<TranslateRequest>,
) -> impl IntoResponse {
    if let Err(response) = authorize_headers(&state, &headers, Permission::ViewData).await {
        return response;
    }
    Json::<TranslateResponse>(i18n::translate_texts(req).await).into_response()
}
/// Returns the UI layout metadata for the loadcell calibration tab.
/// The calibration tab's sensors: those of paired hardware only while it is
/// paired, the HTFP PT labelled for its current `pressure_role`, each DAQ
/// load cell with its selected input's unit and capture limits.
pub(super) async fn get_calibration_config(
    State(state): State<Arc<AppState>>,
    _headers: HeaderMap,
) -> impl IntoResponse {
    let paired = crate::device_pairing::paired_kinds(&state).await;
    let role = crate::htfp_live::pressure_role();
    let mut layout = loadcell::calibration_tab_layout_for(
        loadcell::calibration_tab_layout(),
        &paired,
        role.as_str(),
    );
    let calibration = state.loadcell_calibration.lock().unwrap().clone();
    loadcell::apply_selected_inputs(&mut layout, &calibration);
    loadcell::apply_recalibrate_offset(
        &mut layout,
        crate::station_parameters::current().get(crate::station_parameters::RECALIBRATE_OFFSET_KG),
    );
    Json(layout).into_response()
}
#[derive(Serialize)]
pub(super) struct MapConfigDto {
    pub(super) max_native_zoom: u32,
    pub(super) max_display_zoom: u32,
    pub(super) default_center_lat: f64,
    pub(super) default_center_lon: f64,
    pub(super) default_zoom: f64,
    pub(super) map_title: String,
    pub(super) tracked_asset_label: String,
}
/// Returns the map configuration derived from bundled map assets.
pub(super) async fn get_map_config(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Err(response) = authorize_headers(&state, &headers, Permission::ViewData).await {
        return response;
    }
    let max_native_zoom = match detect_max_native_zoom(&selected_map_region()).await {
        Ok(Some(z)) => z,
        Ok(None) => 12,
        Err(e) => {
            eprintln!("WARNING: failed to detect max native zoom: {e:#}");
            12
        }
    };

    Json(MapConfigDto {
        max_native_zoom,
        max_display_zoom: max_native_zoom.saturating_add(1),
        default_center_lat: if crate::rrls::is_rrls() { 43.001 } else { 31.0 },
        default_center_lon: if crate::rrls::is_rrls() {
            -78.790
        } else {
            -99.0
        },
        default_zoom: if crate::rrls::is_rrls() { 12.0 } else { 7.0 },
        map_title: if crate::rrls::is_rrls() {
            "RRLS Map"
        } else {
            "Map"
        }
        .to_string(),
        tracked_asset_label: "Tracked Asset".to_string(),
    })
    .into_response()
}

#[cfg(test)]
mod gps_point_tests {
    use super::gps_point_from_values;

    /// `GET /api/gps` serves no rocket for a no-fix row, never 0, 0.
    #[test]
    fn no_fix_rows_are_no_rocket_position() {
        let row = |v: &[f32]| v.iter().copied().map(Some).collect::<Vec<_>>();
        let point = gps_point_from_values(&row(&[42.999_98, -78.791_51, 180.0])).unwrap();
        assert!((point.lat - 42.999_98).abs() < 1e-4 && (point.lon + 78.791_51).abs() < 1e-4);
        for bad in [
            row(&[0.0, 0.0, 0.0]),
            row(&[f32::NAN, -78.0, 0.0]),
            row(&[43.0, f32::INFINITY, 0.0]),
            vec![None, Some(-78.0), Some(0.0)],
            // GPS_NAV reporting fix type 0 (none).
            crate::gps_fix::nav_values(43.0, -78.0, 0.0, None, None, None, None, 0, 0)
                .iter()
                .copied()
                .map(Some)
                .collect(),
        ] {
            assert!(gps_point_from_values(&bad).is_none(), "{bad:?}");
        }
    }
}
