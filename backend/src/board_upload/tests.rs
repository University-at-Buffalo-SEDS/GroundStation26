use super::*;
use crate::burn_report::merge::{self, Channel};
use crate::burn_report::tests::{T0, manifest, temp_root};

/// The example in docs/integration/external-board-sd-format.md.
const EXAMPLE: &str = include_str!("../../../docs/integration/examples/HTFP_LAUNCH_0001.CSV");
/// The same fire with the HTFP PT as the chamber PT, exactly as the HTFP writes
/// it (`tank_pressure_disabled=1,pressure_role=chamber`, `chamber_pressure_v` rows).
const CHAMBER_EXAMPLE: &str =
    include_str!("../../../docs/integration/examples/chamber/HTFP_LAUNCH_0001.CSV");
const DOC: &str = include_str!("../../../docs/integration/external-board-sd-format.md");
const NAME: &str = "HTFP_LAUNCH_0001.CSV";

fn capture(root: &Path, kind: EventKind, folder: &str, start: i64, end: i64) -> PathBuf {
    let path = events_dir(root).join(kind.id()).join(folder);
    std::fs::create_dir_all(&path).unwrap();
    let mut m = manifest(folder, "test_fire", serde_json::json!({}));
    m.id = RecordingId::event_id(kind, folder);
    m.event_type = kind;
    m.label = format!("{} {folder}", kind.title());
    m.window_start_ms = start;
    m.window_end_ms = end;
    std::fs::write(
        path.join(crate::recording_store::MANIFEST_FILE),
        serde_json::to_vec_pretty(&m).unwrap(),
    )
    .unwrap();
    path
}

fn staged(root: &Path, text: &str) -> (PathBuf, String) {
    let dir = queue_dir(root);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!(".incoming-{}.partial", rand::random::<u64>()));
    std::fs::write(&path, text).unwrap();
    let sha = board_sd::sha256_hex(&path).unwrap();
    (path, sha)
}

fn upload(
    root: &Path,
    open: &[OpenCapture],
    name: &str,
    text: &str,
    capture: Option<&str>,
) -> UploadResult {
    let (path, sha) = staged(root, text);
    let out = place_upload(
        root,
        open,
        &path,
        name,
        text.len() as u64,
        &sha,
        Some("htfp".into()),
        capture,
    )
    .unwrap();
    let _ = std::fs::remove_file(path);
    out
}

#[test]
fn the_documented_example_is_this_file_and_the_station_accepts_it() {
    assert!(
        DOC.contains(EXAMPLE),
        "the doc's example block must be docs/integration/examples/{NAME} verbatim"
    );
    let root = temp_root("upload-example");
    let (path, _) = staged(&root, EXAMPLE);
    let file = validate(&path, NAME).expect("example accepted");
    assert_eq!(
        (
            file.board,
            file.launch,
            file.first_utc,
            file.last_utc,
            file.rows
        ),
        ("HTFP", true, T0 - 1_000, T0 + 1_001, 20)
    );
    let format = validate_external(&path, "HTFP").unwrap();
    assert_eq!(
        (
            format.format.as_str(),
            format.version,
            format.board.as_str()
        ),
        ("external", 1, "HTFP")
    );
    assert!(!format.tank_pressure_disabled);
    let rows = merge::read_external_csv(&path).unwrap();
    for channel in [Channel::Kg1000, Channel::Kg50, Channel::Tank] {
        assert_eq!(rows.iter().filter(|(c, _)| *c == channel).count(), 5);
    }
    assert!(
        rows.iter().all(|(_, s)| s.source == merge::Source::HtfpSd),
        "HTFP rows keep their own provenance"
    );
    // load_kg is informational: the burn report never reads it.
    assert!(!rows.iter().any(|(_, s)| s.value == 223.5));
    let kg50 = rows
        .iter()
        .filter(|(c, _)| *c == Channel::Kg50)
        .map(|(_, s)| s.value)
        .collect::<Vec<_>>();
    assert_eq!(kg50, vec![8.3, 8.3, 4.86, -0.5, -0.5]);
}

#[test]
fn the_documented_chamber_example_is_accepted_as_the_chamber_pt() {
    use crate::chamber_source::PressureRole;
    assert!(
        DOC.contains("docs/integration/examples/chamber/HTFP_LAUNCH_0001.CSV"),
        "the doc names the chamber example"
    );
    let root = temp_root("upload-chamber-example");
    capture(&root, EventKind::Launch, "fire", T0 - 60_000, T0 + 90_000);
    let out = upload(&root, &[], NAME, CHAMBER_EXAMPLE, None);
    assert_eq!(out.status, "matched", "{}", out.message);
    let m = read_manifest(&events_dir(&root).join("launch/fire")).unwrap();
    let format = m.board_sd[0].sd_format.clone().unwrap();
    assert!(format.tank_pressure_disabled);
    assert_eq!(format.pressure_role(), Ok(PressureRole::Chamber));
    let (path, _) = staged(&root, CHAMBER_EXAMPLE);
    let rows = merge::read_external_csv(&path).unwrap();
    let chamber = rows
        .iter()
        .filter(|(c, _)| *c == Channel::Chamber)
        .map(|(_, s)| s.value)
        .collect::<Vec<_>>();
    assert_eq!(chamber, vec![0.0, 0.0, 310.0, 325.0, 325.2]);
    assert_eq!(rows.iter().filter(|(c, _)| *c == Channel::Tank).count(), 0);
    assert!(
        rows.iter().all(|(_, s)| s.source == merge::Source::HtfpSd),
        "HTFP chamber rows keep their own provenance"
    );
}

#[test]
fn the_tank_pressure_disabled_flag_is_read_from_the_format_line() {
    let line = "# seds-sd,format=external,version=1,board=HTFP,tank_pressure_disabled=1";
    assert!(
        board_sd::parse_sd_format_line(line)
            .unwrap()
            .tank_pressure_disabled
    );
    let text = EXAMPLE
        .replace("tick_hz=1000", "tick_hz=1000,tank_pressure_disabled=1")
        .lines()
        .filter(|l| !l.contains("tank_pressure_v,"))
        .collect::<Vec<_>>()
        .join("\n");
    let root = temp_root("upload-disabled");
    capture(&root, EventKind::Launch, "fire", T0 - 60_000, T0 + 90_000);
    let out = upload(&root, &[], NAME, &text, None);
    assert_eq!(out.status, "matched", "{}", out.message);
    let m = read_manifest(&events_dir(&root).join("launch/fire")).unwrap();
    assert!(
        m.board_sd[0]
            .sd_format
            .as_ref()
            .unwrap()
            .tank_pressure_disabled
    );
}

/// The example with its PT as the chamber PT (or off): `pressure_role` on the
/// format line and the tank rows renamed (or dropped).
fn with_role(role: &str, sensor: Option<&str>) -> String {
    EXAMPLE
        .replace(
            "tick_hz=1000",
            &format!("tick_hz=1000,pressure_role={role}"),
        )
        .lines()
        .filter_map(|l| match sensor {
            _ if !l.contains("tank_pressure_v,") => Some(l.to_string()),
            Some(sensor) => Some(l.replace("tank_pressure_v,", &format!("{sensor},"))),
            None => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn the_pressure_role_decides_which_pt_rows_a_file_may_hold() {
    use crate::chamber_source::PressureRole;
    let role = |line: &str| {
        board_sd::parse_sd_format_line(line)
            .unwrap()
            .pressure_role()
    };
    let base = "# seds-sd,format=external,version=1,board=HTFP";
    assert_eq!(role(base), Ok(PressureRole::OxTank));
    assert_eq!(
        role(&format!("{base},tank_pressure_disabled=1")),
        Ok(PressureRole::Off)
    );
    assert_eq!(
        role(&format!("{base},pressure_role=chamber")),
        Ok(PressureRole::Chamber)
    );
    assert_eq!(
        role(&format!(
            "{base},pressure_role=chamber,tank_pressure_disabled=1"
        )),
        Ok(PressureRole::Chamber)
    );
    assert!(
        role(&format!(
            "{base},pressure_role=chamber,tank_pressure_disabled=0"
        ))
        .is_err()
    );
    assert!(
        role(&format!(
            "{base},pressure_role=ox_tank,tank_pressure_disabled=1"
        ))
        .is_err()
    );
    assert!(role(&format!("{base},pressure_role=cc")).is_err());

    let root = temp_root("upload-role");
    capture(&root, EventKind::Launch, "fire", T0 - 60_000, T0 + 90_000);
    // The chamber PT: chamber_pressure_v rows, attached and merged.
    let chamber = with_role("chamber", Some("chamber_pressure_v"));
    let out = upload(&root, &[], NAME, &chamber, None);
    assert_eq!(out.status, "matched", "{}", out.message);
    let m = read_manifest(&events_dir(&root).join("launch/fire")).unwrap();
    let format = m.board_sd[0].sd_format.clone().unwrap();
    assert_eq!(format.pressure_role, "chamber");
    assert_eq!(format.pressure_role(), Ok(PressureRole::Chamber));
    let path = queue_dir(&root).join("chamber.csv");
    std::fs::write(&path, &chamber).unwrap();
    let rows = merge::read_external_csv(&path).unwrap();
    assert_eq!(
        rows.iter().filter(|(c, _)| *c == Channel::Chamber).count(),
        5
    );
    assert_eq!(rows.iter().filter(|(c, _)| *c == Channel::Tank).count(), 0);
    // Off: neither PT's rows.
    assert!(validate(&path, NAME).is_ok());
    for (text, why) in [
        (with_role("chamber", None), None),
        (with_role("off", None), None),
        (
            with_role("off", Some("tank_pressure_v")),
            Some("tank_pressure_v"),
        ),
        (
            with_role("off", Some("chamber_pressure_v")),
            Some("chamber_pressure_v"),
        ),
        (
            with_role("chamber", Some("tank_pressure_v")),
            Some("tank_pressure_v"),
        ),
        (
            with_role("ox_tank", Some("chamber_pressure_v")),
            Some("chamber_pressure_v"),
        ),
        (
            EXAMPLE.replace(
                "tick_hz=1000",
                "tick_hz=1000,pressure_role=chamber,tank_pressure_disabled=0",
            ),
            Some("contradicts"),
        ),
        (
            EXAMPLE.replace("tick_hz=1000", "tick_hz=1000,pressure_role=tank"),
            Some("not one of"),
        ),
    ] {
        std::fs::write(&path, &text).unwrap();
        match (validate(&path, NAME), why) {
            (Ok(_), None) => {}
            (Err(message), Some(why)) => assert!(message.contains(why), "{message}"),
            (other, why) => panic!("{why:?}: {other:?}"),
        }
    }
    // The upload answers invalid with the reason.
    let out = upload(
        &root,
        &[],
        "HTFP_LAUNCH_0002.CSV",
        &with_role("off", Some("tank_pressure_v")),
        None,
    );
    assert_eq!(out.status, "invalid");
    assert!(out.message.contains("pressure_role=off"), "{}", out.message);
    let _ = std::fs::remove_file(path);
}

#[test]
fn an_upload_attaches_to_the_fire_it_overlaps_and_a_repeat_changes_nothing() {
    let root = temp_root("upload-match");
    capture(
        &root,
        EventKind::Launch,
        "earlier",
        T0 - 7_200_000,
        T0 - 7_000_000,
    );
    let fire = capture(&root, EventKind::Launch, "fire", T0 - 60_000, T0 + 90_000);
    // A ground test overlapping the fire ranks below it.
    capture(
        &root,
        EventKind::GroundTest,
        "igt",
        T0 - 600_000,
        T0 + 600_000,
    );
    let out = upload(&root, &[], NAME, EXAMPLE, None);
    assert_eq!(out.status, "matched", "{}", out.message);
    assert_eq!(out.matched_by.as_deref(), Some("utc_window"));
    assert!(!out.already);
    let capture_ref = out.capture.clone().unwrap();
    assert_eq!(
        capture_ref.id.as_deref(),
        Some("event.launch.fire.db"),
        "the recording id the UI and the replay use"
    );
    assert_eq!(capture_ref.burn_report_id.as_deref(), Some("launch.fire"));
    assert_eq!(
        std::fs::read_to_string(fire.join("board_sd/HTFP").join(NAME)).unwrap(),
        EXAMPLE,
        "saved unchanged"
    );
    let m = read_manifest(&fire).unwrap();
    assert_eq!(m.board_sd.len(), 1);
    let entry = &m.board_sd[0];
    assert_eq!(
        (entry.board.as_str(), entry.source.as_str(), entry.rows),
        ("HTFP", "upload", 20)
    );
    assert_eq!(entry.sd_format.as_ref().unwrap().format, "external");
    assert!(
        board_sd::attached_path(
            &fire.join(crate::recording_store::CAPTURE_FILE),
            "HTFP",
            NAME
        )
        .is_some(),
        "served by /api/recordings/{{id}}/board_sd/HTFP/{{name}}"
    );
    // Same bytes again: the existing match, nothing new.
    let again = upload(&root, &[], NAME, EXAMPLE, None);
    assert_eq!(again.status, "matched");
    assert!(again.already);
    assert_eq!(again.capture.unwrap().id, capture_ref.id);
    assert_eq!(read_manifest(&fire).unwrap().board_sd.len(), 1);
    assert!(list_waiting(&root).is_empty());
}

#[test]
fn a_file_for_a_capture_still_recording_waits_and_attaches_when_it_is_saved() {
    let root = temp_root("upload-pending");
    let open = [OpenCapture {
        kind: EventKind::Launch,
        label: "Launch".into(),
        window_start_ms: T0 - 60_000,
        window_end_ms: T0 + 90_000,
    }];
    let out = upload(&root, &open, NAME, EXAMPLE, None);
    assert_eq!(out.status, "pending", "{}", out.message);
    assert_eq!(out.capture.as_ref().map(|c| c.open), Some(true));
    assert_eq!(UploadResult::http(&out), StatusCode::ACCEPTED);
    // A retry while it waits is the same upload.
    let again = upload(&root, &open, NAME, EXAMPLE, None);
    assert_eq!((again.status, again.already), ("pending", true));
    assert_eq!(list_waiting(&root).len(), 1);
    // Still recording: nothing moves.
    process_waiting(&root, &open);
    assert_eq!(list_waiting(&root)[0].status, "pending");
    // The capture is saved.
    let fire = capture(&root, EventKind::Launch, "fire", T0 - 60_000, T0 + 90_000);
    process_waiting(&root, &[]);
    assert!(list_waiting(&root).is_empty());
    let m = read_manifest(&fire).unwrap();
    assert_eq!(m.board_sd.len(), 1);
    assert_eq!(m.board_sd[0].matched_by, "utc_window");
    let id = out.upload_id.unwrap();
    assert!(!waiting_csv(&root, &id).exists());
}

#[test]
fn several_candidate_fires_are_left_to_the_operator() {
    let root = temp_root("upload-ambiguous");
    let a = capture(&root, EventKind::Launch, "a", T0 - 60_000, T0 + 90_000);
    capture(&root, EventKind::Hitl, "b", T0 - 30_000, T0 + 30_000);
    let out = upload(&root, &[], NAME, EXAMPLE, None);
    assert_eq!(out.status, "ambiguous", "{}", out.message);
    assert_eq!(out.candidates.len(), 2);
    assert!(out.candidates.iter().all(|c| c.covers_file && !c.open));
    let id = out.upload_id.clone().unwrap();
    // Waiting for the operator: never placed automatically.
    process_waiting(&root, &[]);
    assert_eq!(list_waiting(&root)[0].status, "ambiguous");
    // The operator chooses.
    let w = read_waiting(&root, &id).unwrap();
    let chosen = resolve(&root, &[], w, Some("event.launch.a.db")).unwrap();
    assert_eq!(chosen.status, "matched");
    assert_eq!(chosen.matched_by.as_deref(), Some("operator"));
    assert_eq!(
        read_manifest(&a).unwrap().board_sd[0].matched_by,
        "operator"
    );
    assert!(list_waiting(&root).is_empty());
    // An unknown capture is refused.
    let (path, sha) = staged(&root, &EXAMPLE.replace("htfp-1.0.0", "htfp-1.0.1"));
    let out = place_upload(&root, &[], &path, NAME, 1, &sha, None, None).unwrap();
    assert_eq!(out.status, "ambiguous");
    let w = read_waiting(&root, &sha).unwrap();
    assert_eq!(
        resolve(&root, &[], w, Some("event.launch.nope.db"))
            .unwrap_err()
            .0,
        StatusCode::NOT_FOUND
    );
}

#[test]
fn of_two_overlapping_fires_the_one_holding_the_whole_file_matches() {
    let root = temp_root("upload-covering");
    capture(
        &root,
        EventKind::Launch,
        "partial",
        T0 - 600_000,
        T0 - 6_000 + 500,
    );
    capture(&root, EventKind::Launch, "whole", T0 - 60_000, T0 + 90_000);
    let out = upload(&root, &[], NAME, EXAMPLE, None);
    assert_eq!(out.status, "matched", "{}", out.message);
    assert_eq!(
        out.capture.unwrap().id.as_deref(),
        Some("event.launch.whole.db")
    );
}

#[test]
fn a_file_no_capture_covers_lists_the_nearest_captures() {
    let root = temp_root("upload-none");
    capture(
        &root,
        EventKind::Launch,
        "old",
        T0 - 7_200_000,
        T0 - 7_000_000,
    );
    capture(
        &root,
        EventKind::Manual,
        "manual",
        T0 - 300_000,
        T0 + 300_000,
    );
    capture(&root, EventKind::Fill, "fill", T0 - 300_000, T0 + 300_000);
    let out = upload(&root, &[], NAME, EXAMPLE, None);
    assert_eq!(out.status, "no_capture", "{}", out.message);
    let ids: Vec<_> = out.candidates.iter().filter_map(|c| c.id.clone()).collect();
    assert_eq!(
        ids,
        vec!["event.manual.manual.db", "event.launch.old.db"],
        "a manual capture covering the time is offered first; fills are not fires"
    );
    // The operator can assign it to the manual capture without re-uploading.
    let w = read_waiting(&root, out.upload_id.as_deref().unwrap()).unwrap();
    let chosen = resolve(&root, &[], w, Some("event.manual.manual.db")).unwrap();
    assert_eq!(chosen.status, "matched");
}

#[test]
fn malformed_files_are_invalid_with_the_reason() {
    let root = temp_root("upload-invalid");
    capture(&root, EventKind::Launch, "fire", T0 - 60_000, T0 + 90_000);
    let cases = [
        ("notes.csv", EXAMPLE.to_string(), "unknown board file name"),
        (
            NAME,
            EXAMPLE.replacen("timestamp_ms,monotonic_ms", "time,mono", 1),
            "line 1 must be the column header",
        ),
        (
            NAME,
            EXAMPLE.replace("format=external", "format=daq"),
            "format=daq version=1 is not supported",
        ),
        (
            NAME,
            EXAMPLE.replace("board=HTFP", "board=DAQ"),
            "its # seds-sd line says board=DAQ",
        ),
        (
            NAME,
            EXAMPLE.replace(",network,", ",local,"),
            "no data row on network UTC",
        ),
        (
            NAME,
            EXAMPLE
                .lines()
                .filter(|l| !l.starts_with("# seds-sd,"))
                .collect::<Vec<_>>()
                .join("\n"),
            "no '# seds-sd,format=external",
        ),
    ];
    for (name, text, expected) in cases {
        let out = upload(&root, &[], name, &text, None);
        assert_eq!(out.status, "invalid", "{name}: {}", out.message);
        assert!(out.message.contains(expected), "{}", out.message);
        assert_eq!(UploadResult::http(&out), StatusCode::UNPROCESSABLE_ENTITY);
    }
    assert!(list_waiting(&root).is_empty(), "nothing invalid is kept");
}

#[test]
fn daq_launch_files_go_through_the_same_path() {
    // The DAQ file carries the Valve Board PT (valve_pressure_psi,
    // VALVE_PRESSURE_SD_V1): uploading it reconciles that PT with the fire.
    let root = temp_root("upload-daq");
    let fire = capture(&root, EventKind::Launch, "fire", T0 - 60_000, T0 + 90_000);
    let daq = format!(
        "{SD_CSV_HEADER}\n# seds-sd,format=daq,version=4,board=DAQ\n{T0},5,valve_pressure_psi,\"650.5\",2900,2900,650.5,network,,,5,1000,1\n{},6,valve_pressure_psi,\"640.0\",2850,2850,640.0,network,,,6,1000,2\n",
        T0 + 4
    );
    let out = upload(&root, &[], "DAQ_LAUNCH_0003.CSV", &daq, None);
    assert_eq!(out.status, "matched", "{}", out.message);
    let m = read_manifest(&fire).unwrap();
    assert_eq!(m.board_sd[0].board, "DAQ");
    let rows = crate::burn_report::daq_rows(&fire, &m);
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|(c, _)| *c == Channel::Tank));
}

#[test]
fn upload_tokens_reach_only_the_upload_endpoints() {
    use axum::http::Method;
    assert!(upload_token_allowed(&Method::POST, UPLOADS_PATH));
    assert!(upload_token_allowed(
        &Method::GET,
        "/api/board_sd/uploads/abc"
    ));
    assert!(upload_token_allowed(&Method::POST, "/api/auth/logout"));
    // The HTFP live ingest takes the same token: batches and stream status.
    assert!(upload_token_allowed(&Method::POST, "/api/ingest/live/HTFP"));
    assert!(upload_token_allowed(&Method::GET, "/api/ingest/live/HTFP"));
    assert!(!upload_token_allowed(
        &Method::DELETE,
        "/api/ingest/live/HTFP"
    ));
    assert!(!upload_token_allowed(
        &Method::POST,
        "/api/ingest/live/HTFP/x"
    ));
    // The station HTFP calibration: fetched, and uploaded by the HTFP; the
    // calibration tab's editor endpoint is not the token's.
    assert!(upload_token_allowed(
        &Method::GET,
        "/api/ingest/live/HTFP/calibration"
    ));
    assert!(upload_token_allowed(
        &Method::POST,
        "/api/ingest/live/HTFP/calibration"
    ));
    assert!(!upload_token_allowed(
        &Method::DELETE,
        "/api/ingest/live/HTFP/calibration"
    ));
    assert!(!upload_token_allowed(&Method::GET, "/api/calibration/htfp"));
    assert!(!upload_token_allowed(
        &Method::POST,
        "/api/calibration/htfp"
    ));
    for path in [
        "/api/command",
        "/api/recordings/store",
        "/api/launch_clock",
        "/api/admin/upload-tokens",
        "/api/burn_reports",
    ] {
        assert!(!upload_token_allowed(&Method::GET, path), "{path}");
        assert!(!upload_token_allowed(&Method::POST, path), "{path}");
    }
}

#[test]
fn only_csv_like_content_types_are_accepted() {
    let with = |v: &str| {
        let mut h = HeaderMap::new();
        h.insert(header::CONTENT_TYPE, v.parse().unwrap());
        content_type_ok(&h)
    };
    assert!(with("text/csv"));
    assert!(with("text/csv; charset=utf-8"));
    assert!(with("application/octet-stream"));
    assert!(!with("application/json"));
    assert!(!with("multipart/form-data; boundary=x"));
    assert!(!content_type_ok(&HeaderMap::new()));
}

#[tokio::test]
async fn an_unattended_client_uploads_with_a_narrow_token_over_http() {
    use crate::recording_export::tests::{TestDirectory, export_state};
    use axum::body::{Body, to_bytes};
    use tower::ServiceExt;
    // The live ingest part below uses the process-wide ingest state.
    let _live = crate::htfp_live::tests::TEST_LOCK.lock().await;
    crate::htfp_live::reset_for_test();
    let dir = TestDirectory::new();
    let mut state = export_state(&dir.0, false).await;
    // Room in the recorder queue for the live samples.
    let (db_tx, _db_rx) = tokio::sync::mpsc::channel(4_096);
    std::sync::Arc::get_mut(&mut state).unwrap().db_queue_tx = db_tx;
    std::fs::write(
        dir.0.join("auth.json"),
        serde_json::json!({"version":1,"anonymous":{"view_data":false},"users":[
            {"username":"administrator","roles":["admin"],"password":{"salt_b64":"","hash_b64":""},
             "permissions":{"view_data":true}},
            {"username":"viewer","roles":[],"password":{"salt_b64":"","hash_b64":""},
             "permissions":{"view_data":true}}]})
        .to_string(),
    )
    .unwrap();
    for (token, name) in [
        ("admin-session", "administrator"),
        ("viewer-session", "viewer"),
    ] {
        sqlx::query("INSERT INTO auth_sessions(token,username,session_type,can_view_data,can_send_commands,created_at_ms,expires_at_ms) VALUES(?,?,'session',1,0,0,9999999999999)")
            .bind(crate::auth::session_row_key(&token)).bind(name).execute(&state.auth_db).await.unwrap();
    }
    let root = crate::recording_export::directory(&state);
    capture(&root, EventKind::Launch, "fire", T0 - 60_000, T0 + 90_000);
    let app = Router::new()
        .route("/api/recordings/store", get(|| async { "reached" }))
        .merge(routes())
        .merge(crate::htfp_live::routes())
        .layer(axum::middleware::from_fn(scope_upload_tokens))
        .with_state(state.clone());
    let call = |method: &str, uri: &str, token: &str, ty: Option<&str>, body: Body| {
        let mut request = axum::http::Request::builder()
            .method(method)
            .uri(uri)
            .header(header::AUTHORIZATION, format!("Bearer {token}"));
        if let Some(ty) = ty {
            request = request.header(header::CONTENT_TYPE, ty);
        }
        let app = app.clone();
        let request = request.body(body).unwrap();
        async move {
            let response = app.oneshot(request).await.unwrap();
            let status = response.status();
            let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
            (status, String::from_utf8_lossy(&bytes).into_owned())
        }
    };
    // An administrator issues a token; a viewer cannot.
    let issue = serde_json::json!({"label": "HTFP UI", "ttl_hours": 24}).to_string();
    let (status, _) = call(
        "POST",
        TOKENS_PATH,
        "viewer-session",
        Some("application/json"),
        Body::from(issue.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, text) = call(
        "POST",
        TOKENS_PATH,
        "admin-session",
        Some("application/json"),
        Body::from(issue),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let grant: serde_json::Value = serde_json::from_str(&text).unwrap();
    let token = grant["token"].as_str().unwrap().to_owned();
    assert!(token.starts_with("gsu1."));
    assert_eq!(
        grant["permissions"],
        serde_json::json!(["upload_board_data"])
    );
    // A viewer session has no upload permission.
    let uri = format!("{UPLOADS_PATH}?filename={NAME}");
    let (status, _) = call(
        "POST",
        &uri,
        "viewer-session",
        Some("text/csv"),
        Body::from(EXAMPLE),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    // The token: wrong content type, then the file.
    let (status, _) = call(
        "POST",
        &uri,
        &token,
        Some("application/json"),
        Body::from(EXAMPLE),
    )
    .await;
    assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
    let (status, text) = call("POST", &uri, &token, Some("text/csv"), Body::from(EXAMPLE)).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let out: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(out["status"], "matched");
    assert_eq!(out["capture"]["id"], "event.launch.fire.db");
    let id = out["upload_id"].as_str().unwrap().to_owned();
    // Idempotent.
    let (status, text) = call("POST", &uri, &token, Some("text/csv"), Body::from(EXAMPLE)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(text.contains("\"already\":true"), "{text}");
    let (status, text) = call(
        "GET",
        &format!("{UPLOADS_PATH}/{id}"),
        &token,
        None,
        Body::empty(),
    )
    .await;
    assert_eq!(
        (status, text.contains("\"matched\"")),
        (StatusCode::OK, true),
        "{text}"
    );
    // Invalid content is 422 with the reason.
    let (status, text) = call(
        "POST",
        &uri,
        &token,
        Some("text/csv"),
        Body::from(EXAMPLE.replace("format=external", "format=x")),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(text.contains("\"invalid\""), "{text}");
    // The token reaches nothing else, not even the token list.
    let (status, _) = call("GET", "/api/recordings/store", &token, None, Body::empty()).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = call("GET", TOKENS_PATH, &token, None, Body::empty()).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    // The same token streams HTFP live samples and reads the stream status.
    let now = crate::telemetry_task::displayed_network_utc_ms();
    let live = crate::htfp_live::tests::batch(
        "token-test",
        (0..3)
            .map(|i| crate::htfp_live::tests::sample(now - 10 + i))
            .collect(),
    );
    let (status, text) = call(
        "POST",
        crate::htfp_live::ROUTE,
        &token,
        Some("application/json"),
        Body::from(serde_json::to_string(&live).unwrap()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert!(text.contains("\"accepted\":3"), "{text}");
    let (status, text) = call("GET", crate::htfp_live::ROUTE, &token, None, Body::empty()).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert!(text.contains("\"stream_id\":\"token-test\""), "{text}");
    // Revoked: refused.
    let revoke = format!(
        "/api/admin/upload-tokens/{}/revoke",
        grant["id"].as_str().unwrap()
    );
    let (status, _) = call("POST", &revoke, "admin-session", None, Body::empty()).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = call("GET", UPLOADS_PATH, &token, None, Body::empty()).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    // Over the size limit by Content-Length.
    let response = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri(&uri)
                .header(header::AUTHORIZATION, "Bearer admin-session")
                .header(header::CONTENT_TYPE, "text/csv")
                .header(header::CONTENT_LENGTH, (max_bytes() + 1).to_string())
                .body(Body::from(EXAMPLE))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
}

/// A real HTFP export (analog_tears f272f7e, gs_sd_export.py): 40 AD7193
/// conversions at about 600/s alternating ch0 (kg50_v) and ch1 (kg1000_v,
/// with tank_pressure_v and load_kg), fractional monotonic_ms, empty raw
/// fields on the derived load_kg rows.
#[test]
fn a_real_htfp_export_is_accepted_merged_and_replayed_as_written() {
    const REAL: &str = include_str!("fixtures/HTFP_LAUNCH_0001_f272f7e.CSV");
    let root = temp_root("upload-real");
    let fire = capture(&root, EventKind::Launch, "fire", T0 - 60_000, T0 + 90_000);
    let (path, _) = staged(&root, REAL);
    let file = validate(&path, NAME).expect("accepted");
    assert_eq!(
        (
            file.board,
            file.launch,
            file.first_utc,
            file.last_utc,
            file.rows
        ),
        ("HTFP", true, T0, T0 + 65, 80),
        "every data row is on network time"
    );
    let format = validate_external(&path, "HTFP").unwrap();
    assert_eq!(format.tick_hz, Some(1_000_000));
    assert!(!format.tank_pressure_disabled);
    // The burn report reads the three sensors, never load_kg.
    let rows = merge::read_external_csv(&path).unwrap();
    let of = |c: Channel| {
        rows.iter()
            .filter(|(ch, _)| *ch == c)
            .map(|(_, s)| s.value)
            .collect::<Vec<_>>()
    };
    assert_eq!(of(Channel::Kg1000), vec![223.0; 20]);
    assert_eq!(of(Channel::Kg50), vec![-0.5; 20]);
    assert_eq!(of(Channel::Tank), vec![600.0; 20]);
    assert_eq!(rows.len(), 60);
    // The replay shows every row, load_kg as HTFP_SD_LOAD_KG.
    let (replay, local) =
        crate::recording_replay::sources::read_sd_file("HTFP", &path, 1_000).unwrap();
    assert_eq!((replay.len(), local), (80, 0));
    let count = |t: &str| replay.iter().filter(|r| r.data_type == t).count();
    for t in [
        "HTFP_SD_KG1000_V",
        "HTFP_SD_KG50_V",
        "HTFP_SD_TANK_PRESSURE_V",
        "HTFP_SD_LOAD_KG",
    ] {
        assert_eq!(count(t), 20, "{t}");
    }
    assert!(
        replay
            .iter()
            .filter(|r| r.data_type == "HTFP_SD_LOAD_KG")
            .all(|r| r.values == vec![229.15_f32] && r.sender_id == "HTFP_SD")
    );
    // Uploaded: matched to the fire, saved unchanged.
    let out = upload(&root, &[], NAME, REAL, None);
    assert_eq!(out.status, "matched", "{}", out.message);
    assert_eq!(
        std::fs::read_to_string(fire.join("board_sd/HTFP").join(NAME)).unwrap(),
        REAL
    );
    let m = read_manifest(&fire).unwrap();
    assert_eq!(
        m.board_sd[0].sd_format.as_ref().unwrap().firmware,
        "htfp-2.0"
    );
}

/// `text` with every row moved by `delta_ms` (comment and header lines kept).
fn shifted(text: &str, delta_ms: i64) -> String {
    text.lines()
        .map(|line| match line.split_once(',') {
            Some((ts, rest)) if !line.starts_with('#') => match ts.parse::<i64>() {
                Ok(ts) => format!("{},{rest}\n", ts + delta_ms),
                Err(_) => format!("{line}\n"),
            },
            _ => format!("{line}\n"),
        })
        .collect()
}

/// Capture of a launch with no Flight Computer, ended as the station ends it.
#[derive(Clone, Copy, Debug)]
enum Ending {
    /// Ignition (Valve Board pilot open, T+), then a T-clock reset.
    IgnitionThenReset,
    /// No Valve Board: the clock stays T- past T0; ResetTClock ends it.
    StuckAtTMinusThenReset,
    /// Stays T- and nobody resets it: the capture task ends it after T0.
    StuckAtTMinusNeverReset,
    /// HITL: the accepted Launch press opens the capture, the countdown joins
    /// it, stays T- (no Valve Board pilot report) and ResetTClock ends it.
    PressedThenReset,
}

/// The 2026-12 end-to-end test: a test fire (or HITL run) with no Flight
/// Computer. Its Launch starts only the station's countdown (no FLIGHT_STATE
/// Launch from an FC); the countdown opens the launch capture, an HTFP launch
/// file uploaded at T0+20 s waits for it, and attaches once it is saved.
#[tokio::test]
async fn a_launch_with_no_fc_captures_its_launch_and_the_htfp_file_attaches() {
    use crate::station_mode::Mode;
    for (mode, kind, ending) in [
        (Mode::TestFire, EventKind::Launch, Ending::IgnitionThenReset),
        (
            Mode::TestFire,
            EventKind::Launch,
            Ending::StuckAtTMinusThenReset,
        ),
        (Mode::Hitl, EventKind::Hitl, Ending::StuckAtTMinusThenReset),
        (Mode::Hitl, EventKind::Hitl, Ending::StuckAtTMinusNeverReset),
        (Mode::Hitl, EventKind::Hitl, Ending::PressedThenReset),
    ] {
        launch_with_no_fc(mode, kind, ending).await;
    }
}

async fn launch_with_no_fc(mode: crate::station_mode::Mode, kind: EventKind, ending: Ending) {
    use crate::telemetry_db::{LaunchClockKind, LaunchClockMsg};
    let what = format!("{mode:?} {ending:?}");
    let _mode = crate::runtime_mode::test_support::thread_mode(mode);
    let state = crate::state::tests::test_app_state().await;
    state.recording_store.enable_rolling();
    let root = temp_root("upload-launch-no-fc");
    let now = crate::telemetry_task::get_current_timestamp_ms() as i64;
    // The countdown started 30 s ago: now is T0+20 s.
    let t0 = match ending {
        Ending::StuckAtTMinusNeverReset => {
            now - crate::recording_store::LAUNCH_CLOCK_CAPTURE_AFTER_T0_MS
        }
        _ => now - 20_000,
    };
    if matches!(ending, Ending::PressedThenReset) {
        crate::recording_store::observe_launch_press(&state);
        assert_eq!(
            open_captures(&state).len(),
            1,
            "{what}: the press opened it"
        );
    }
    state.set_launch_clock(crate::state::launch_countdown_clock(
        t0 - crate::state::LAUNCH_COUNTDOWN_DURATION_MS,
    ));
    let open = open_captures(&state);
    assert_eq!(
        open.len(),
        1,
        "{what}: the countdown opened the launch capture"
    );
    assert_eq!(open[0].kind, kind, "{what}");
    // The HTFP's file of this fire (the documented example, moved to this T0).
    let file = shifted(EXAMPLE, t0 - T0);
    let out = upload(&root, &open, NAME, &file, None);
    assert_eq!(out.status, "pending", "{what}: {}", out.message);
    assert_eq!(out.capture.as_ref().map(|c| c.open), Some(true));
    match ending {
        Ending::IgnitionThenReset => {
            state.set_launch_clock(LaunchClockMsg {
                kind: LaunchClockKind::TPlus,
                anchor_timestamp_ms: Some(t0),
                duration_ms: None,
            });
            state.reset_launch_clock();
        }
        Ending::StuckAtTMinusThenReset | Ending::PressedThenReset => {
            crate::recording_store::resume_launch_clock_capture(&state);
            assert_eq!(state.launch_clock_snapshot().kind, LaunchClockKind::TMinus);
            assert!(
                open_captures(&state)[0].window_end_ms > now,
                "{what}: still open"
            );
            state.reset_launch_clock();
        }
        Ending::StuckAtTMinusNeverReset => {
            crate::recording_store::resume_launch_clock_capture(&state);
            assert_eq!(state.launch_clock_snapshot().kind, LaunchClockKind::TMinus);
        }
    }
    let capture = state.recording_store.captures().remove(0);
    let expected = match ending {
        Ending::StuckAtTMinusNeverReset => "5 minutes after T0 (no flight state to end it)",
        _ => "Launch clock reset",
    };
    assert_eq!(capture.result.as_deref(), Some(expected), "{what}");
    // Still recording its post-roll: the file keeps waiting.
    process_waiting(&root, &open_captures(&state));
    assert_eq!(list_waiting(&root)[0].status, "pending", "{what}");
    // The capture task saves it from the ring.
    let segment = crate::recording_store::new_segment_path(
        &crate::recording_store::rolling_dir(&root),
        capture.window_start_ms - 1_000,
    );
    std::fs::create_dir_all(segment.parent().unwrap()).unwrap();
    let (db, _) = crate::telemetry_db::open_telemetry_db(&segment)
        .await
        .unwrap();
    sqlx::query("INSERT INTO telemetry(timestamp_ms,data_type,sender_id,values_json,payload_json) VALUES(?,'FUEL_TANK_PRESSURE','DAQ','[700.0]','[0]')")
        .bind(t0)
        .execute(&db)
        .await
        .unwrap();
    crate::telemetry_db::close_and_finalize_sqlite(db, &segment.to_string_lossy()).await;
    let end = capture.event_end_ms.unwrap();
    let saved = crate::recording_store::materialize(&root, &capture, end + capture.post_roll_ms)
        .await
        .unwrap();
    state.recording_store.finish(capture.serial);
    process_waiting(&root, &open_captures(&state));
    assert!(
        list_waiting(&root).is_empty(),
        "{what}: matched and attached"
    );
    let m = read_manifest(&saved.folder).unwrap();
    assert_eq!(m.event_type, kind);
    let trigger = match ending {
        Ending::PressedThenReset => "launch_press",
        _ => "launch_clock",
    };
    assert_eq!(m.details["trigger"], trigger, "{what}");
    assert!(m.details["launch_clock_t0_ms"].is_i64(), "{what}");
    // Saved where the burn report looks for flight captures.
    assert_eq!(
        saved.folder.parent().unwrap(),
        crate::recording_store::events_dir(&root).join(kind.id())
    );
    assert_eq!(m.board_sd.len(), 1, "{what}");
    assert_eq!(m.board_sd[0].board, "HTFP");
    assert_eq!(m.board_sd[0].matched_by, "utc_window");
    assert_eq!(
        std::fs::read_to_string(saved.folder.join("board_sd/HTFP").join(NAME)).unwrap(),
        file
    );
}
