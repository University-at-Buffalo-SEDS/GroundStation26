//! The automatic DAQ launch-file fetch picks the file of its capture
//! (the 2026-12-13 16:22 fire fetched the refused 13:53 launch's file).
use super::*;
use crate::recording_store::board_sd;
use launch_match::{OwedCapture, Verdict, launch_name_ms, owed_captures, plan};

/// The 16:22 launch: acceptance (the capture's start) and the DAQ's file.
const START: i64 = 1_797_196_944_416;
const NEW: &str = "DAQ_LAUNCH_1797196943578_000.CSV";
const NEW_MS: i64 = 1_797_196_943_578;
/// The refused 13:53 launch's file.
const OLD: &str = "DAQ_LAUNCH_1797188001235_000.CSV";
const OLD_MS: i64 = 1_797_188_001_235;

fn remote(name: &str, open: bool) -> RemoteFile {
    RemoteFile {
        dir: "LAUNCH".into(),
        name: name.into(),
        size: 10,
        open,
    }
}

fn owed() -> OwedCapture {
    OwedCapture {
        folder: PathBuf::from("/x/event.hitl.2026-12-13_21-22-24_416_hitl-run"),
        id: "event.hitl.2026-12-13_21-22-24_416_hitl-run".into(),
        from_ms: START - launch_match::NAME_LEAD_MS,
        to_ms: START + 120_000 + board_sd::MATCH_SLACK_MS,
    }
}

#[test]
fn launch_file_names_carry_their_network_time() {
    assert_eq!(launch_name_ms(NEW), Some(NEW_MS));
    assert_eq!(
        launch_name_ms("daq_launch_1797188001235_007.csv"),
        Some(OLD_MS)
    );
    for name in [
        "DAQ_LAUNCH_0003.CSV",
        "DAQ_LAUNCH_17660_000.CSV",
        "DAQ_1797105812776_000.CSV",
        "DAQ_LAUNCH_1797196943578_.CSV",
        "DAQ_LAUNCH_1797196943578_000.TXT",
        "DAQ_LAUNCH_+1797196943578_000.CSV",
    ] {
        assert_eq!(launch_name_ms(name), None, "{name}");
    }
}

#[test]
fn only_the_file_named_for_the_capture_is_fetched() {
    let capture = owed();
    // The listing of the fire: only the old file (truncated listing).
    let (fetch, verdicts) = plan(&[remote(OLD, false)], std::slice::from_ref(&capture));
    assert!(fetch.is_empty(), "the 13:53 file is not the 16:22 launch's");
    assert_eq!(verdicts, [Verdict::NoneMatching]);
    // The full listing: every earlier attempt and the 16:22 file.
    let files = [
        remote(OLD, false),
        remote("DAQ_LAUNCH_1797188086283_000.CSV", false),
        remote("DAQ_LAUNCH_1797189630559_000.CSV", false),
        remote(NEW, false),
    ];
    let (fetch, verdicts) = plan(&files, std::slice::from_ref(&capture));
    assert_eq!(
        fetch.iter().map(|f| f.name.as_str()).collect::<Vec<_>>(),
        [NEW]
    );
    assert_eq!(verdicts, [Verdict::Fetch(vec![NEW.into()])]);
    // Still being written: nothing fetched, listed again later.
    let (fetch, verdicts) = plan(&[remote(OLD, false), remote(NEW, true)], &[capture.clone()]);
    assert!(fetch.is_empty());
    assert_eq!(verdicts, [Verdict::StillOpen(vec![NEW.into()])]);
    // A file of another folder never counts.
    let mut elsewhere = remote(NEW, false);
    elsewhere.dir = "UTC".into();
    assert_eq!(plan(&[elsewhere], &[capture]).1, [Verdict::NoneMatching]);
}

#[test]
fn the_verdict_says_plainly_that_no_file_matches() {
    let (state, message) =
        launch_match::describe(&owed(), &Verdict::NoneMatching, false, &[OLD.into()], false);
    assert_eq!(state, "none_matching");
    assert!(
        message.starts_with("No DAQ launch file for this launch"),
        "{message}"
    );
    assert!(
        message.contains(OLD) && message.contains("2026-12-13 21:21:24 UTC"),
        "{message}"
    );
    assert!(message.contains("lists the card again"), "{message}");
}

/// DAQ CSV rows every 100 ms over `[from, to)` in network time.
fn rows(from: i64, to: i64) -> Vec<u8> {
    let mut text = String::from(CSV_HEADER);
    let mut ts = from;
    while ts < to {
        text.push_str(&format!(
            "{ts},{},kg1000_kg,,123,0.5,1.25,network,25.0,100,{},1000,{}\n",
            ts - from,
            ts - from,
            ts - from
        ));
        ts += 100;
    }
    text.into_bytes()
}

/// The saved HITL capture of the 16:22 launch.
async fn hitl_capture(root: &FsPath) -> PathBuf {
    let capture = crate::recording_store::Capture {
        serial: 7,
        kind: crate::recording_store::EventKind::Hitl,
        key: "hitl-run".into(),
        label: "HITL run".into(),
        event_start_ms: START,
        window_start_ms: START - 600_000,
        event_end_ms: Some(START + 120_000),
        post_roll_ms: 0,
        max_end_ms: START + 7_200_000,
        result: None,
        operator: None,
        station_mode: "hitl".into(),
        provenance: None,
        details: serde_json::Value::Null,
        materializing: false,
    };
    crate::recording_store::materialize(root, &capture, START + 200_000)
        .await
        .unwrap()
        .folder
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_fire_card_yields_the_16_22_file_attached_and_the_report_recomputed() {
    let data = TestDirectory::new();
    let folder = hitl_capture(&data.0).await;
    let now = START + 600_000;
    assert_eq!(owed_captures(&data.0, now).len(), 1);
    assert!(owed_captures(&data.0, START + 2 * launch_match::OWED_MAX_AGE_MS).is_empty());

    let (gs, daq) = link();
    // The DAQ of the fire: every folder ends after its first file.
    let card = Arc::new(MockCard::new(vec![
        (0, OLD, rows(OLD_MS, OLD_MS + 30_000)),
        (
            0,
            "DAQ_LAUNCH_1797188086283_000.CSV",
            rows(OLD_MS + 85_000, OLD_MS + 95_000),
        ),
        (0, NEW, rows(NEW_MS, NEW_MS + 30_000)),
        (
            1,
            "DAQ_1797105812776_000.CSV",
            rows(NEW_MS - 90_000, NEW_MS),
        ),
    ]));
    card.filex_count_lost.store(true, Ordering::SeqCst);
    card.files.lock().unwrap()[2].3 = true; // still being written
    serve(&daq, card.clone());
    let (running, task) = pump(gs.clone(), daq);
    let manager: &'static Manager = Box::leak(Box::new(Manager::default()));

    // First round: the 16:22 file is still open. Nothing is fetched.
    let files = daq_launch_entries(manager, gs.clone(), open_gate())
        .await
        .unwrap();
    assert_eq!(files.len(), 3, "the whole /LAUNCH folder is listed");
    assert!(
        launch_match::fetch_round(
            manager,
            gs.clone(),
            &data.0,
            &files,
            open_gate(),
            START + 600_000,
            false
        )
        .await
    );
    let detail = &crate::recording_store::read_manifest(&folder)
        .unwrap()
        .details[launch_match::DETAIL];
    assert_eq!(detail["state"], "still_open", "{detail}");
    assert_eq!(card.opens.load(Ordering::SeqCst), 0);

    // The DAQ closed it: the next round fetches only the 16:22 file.
    card.files.lock().unwrap()[2].3 = false;
    let files = daq_launch_entries(manager, gs.clone(), open_gate())
        .await
        .unwrap();
    assert!(
        !launch_match::fetch_round(
            manager,
            gs.clone(),
            &data.0,
            &files,
            open_gate(),
            START + 600_000,
            false
        )
        .await,
        "nothing owed any more"
    );
    let manifest = crate::recording_store::read_manifest(&folder).unwrap();
    assert_eq!(
        manifest
            .board_sd
            .iter()
            .map(|e| e.file.as_str())
            .collect::<Vec<_>>(),
        [NEW]
    );
    assert_eq!(manifest.details[launch_match::DETAIL]["state"], "attached");
    let downloads = data.0.join("sd-downloads/DAQ/LAUNCH");
    assert!(downloads.join(NEW).is_file());
    assert!(
        !downloads.join(OLD).exists(),
        "the 13:53 file is not fetched"
    );
    assert!(board_sd::recompute_requested(&folder));
    running.store(false, Ordering::Relaxed);
    task.await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_card_without_the_capture_file_fetches_nothing_and_says_so() {
    let data = TestDirectory::new();
    let folder = hitl_capture(&data.0).await;
    let (gs, daq) = link();
    let card = Arc::new(MockCard::new(vec![(0, OLD, rows(OLD_MS, OLD_MS + 30_000))]));
    serve(&daq, card.clone());
    let (running, task) = pump(gs.clone(), daq);
    let manager: &'static Manager = Box::leak(Box::new(Manager::default()));
    let files = daq_launch_entries(manager, gs.clone(), open_gate())
        .await
        .unwrap();
    assert!(
        launch_match::fetch_round(
            manager,
            gs.clone(),
            &data.0,
            &files,
            open_gate(),
            START + 600_000,
            true
        )
        .await
    );
    let manifest = crate::recording_store::read_manifest(&folder).unwrap();
    assert!(manifest.board_sd.is_empty());
    let detail = &manifest.details[launch_match::DETAIL];
    assert_eq!(detail["state"], "none_matching");
    assert!(
        detail["message"]
            .as_str()
            .unwrap()
            .contains("No DAQ launch file for this launch")
    );
    assert_eq!(detail["listed"][0], OLD);
    assert_eq!(card.opens.load(Ordering::SeqCst), 0);
    running.store(false, Ordering::Relaxed);
    task.await.unwrap();
}

/// A launch-file job reads Complete only after its file was attached: the
/// launch fetch waits for the job to leave its active phase and then asks
/// whether the capture is still owed (the 1-in-5 "nothing owed any more"
/// flake was Complete published before the attach).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_launch_file_job_is_complete_only_once_its_file_is_attached() {
    let data = TestDirectory::new();
    let folder = hitl_capture(&data.0).await;
    let (gs, daq) = link();
    let card = Arc::new(MockCard::new(vec![(0, NEW, rows(NEW_MS, NEW_MS + 30_000))]));
    serve(&daq, card.clone());
    let (running, task) = pump(gs.clone(), daq);
    let manager: &'static Manager = Box::leak(Box::new(Manager::default()));
    let job = start_job(
        manager,
        gs.clone(),
        Board::DaqBoard,
        DIRECTORIES[0],
        NEW,
        data.0.join("sd-downloads"),
        open_gate(),
    )
    .unwrap();
    // Watch every phase change as closely as the runtime allows; the first
    // inactive phase seen must already have the capture attached.
    let phase = loop {
        let status = manager.get(job.id).unwrap();
        if !status.phase.is_active() {
            break status.phase;
        }
        tokio::task::yield_now().await;
    };
    assert_eq!(phase, Phase::Complete);
    assert!(
        owed_captures(&data.0, START + 600_000).is_empty(),
        "Complete was visible before the attach"
    );
    let manifest = crate::recording_store::read_manifest(&folder).unwrap();
    assert_eq!(
        manifest
            .board_sd
            .iter()
            .map(|e| e.file.as_str())
            .collect::<Vec<_>>(),
        [NEW]
    );
    running.store(false, Ordering::Relaxed);
    task.await.unwrap();
}
