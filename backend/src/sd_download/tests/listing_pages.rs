//! Listings on DAQ firmware that lost FileX's folder count between LIST
//! requests (d4ac670 lineage, the 2026-12-13 test fire): every folder ended
//! after its first file.
use super::*;

/// The card of the 2026-12-13 16:22 fire: five launch files, the first from
/// the refused 13:53 launch, the last from 16:22.
fn fire_card() -> Arc<MockCard> {
    let card = Arc::new(MockCard::new(vec![
        (0, "DAQ_LAUNCH_1797188001235_000.CSV", vec![1; 12]),
        (0, "DAQ_LAUNCH_1797188086283_000.CSV", vec![2; 3]),
        (0, "DAQ_LAUNCH_1797188121584_000.CSV", vec![3; 3]),
        (0, "DAQ_LAUNCH_1797189630559_000.CSV", vec![4; 5]),
        (0, "DAQ_LAUNCH_1797196943578_000.CSV", vec![5; 13]),
        (1, "DAQ_1797105812776_000.CSV", vec![6; 2]),
        (1, "DAQ_1797196963000_000.CSV", vec![7; 2]),
        (2, "DAQ_17660_000.CSV", vec![8; 9]),
        (2, "DAQ_17661_000.CSV", vec![9; 9]),
    ]));
    card.filex_count_lost.store(true, Ordering::SeqCst);
    card
}

fn names(files: &[RemoteFile]) -> Vec<String> {
    files
        .iter()
        .map(|f| format!("{}/{}", f.dir, f.name))
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_daq_that_ends_every_folder_after_its_first_file_is_listed_completely() {
    let (gs, daq) = link();
    let card = fire_card();
    serve(&daq, card.clone());
    let (running, task) = pump(gs.clone(), daq);
    let manager: &'static Manager = Box::leak(Box::new(Manager::default()));

    let full = refresh_listing(manager, gs.clone(), Board::DaqBoard, open_gate())
        .await
        .unwrap();
    let expected: Vec<String> = card
        .files
        .lock()
        .unwrap()
        .iter()
        .map(|f| format!("{}/{}", DIRECTORIES[usize::from(f.0)], f.1))
        .collect();
    assert_eq!(names(&full.files), expected, "every file of every folder");

    // The automatic launch-directory read sees the 16:22 file too.
    let launch = daq_launch_entries(manager, gs.clone(), open_gate())
        .await
        .unwrap();
    assert_eq!(launch.len(), 5);
    assert_eq!(launch[4].name, "DAQ_LAUNCH_1797196943578_000.CSV");
    assert_eq!(launch[4].size, 13);
    running.store(false, Ordering::Relaxed);
    task.await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_board_that_lists_correctly_costs_one_check_per_folder() {
    let (gs, daq) = link();
    let card = fire_card();
    card.filex_count_lost.store(false, Ordering::SeqCst);
    serve(&daq, card.clone());
    let (running, task) = pump(gs.clone(), daq);
    let manager: &'static Manager = Box::leak(Box::new(Manager::default()));

    let launch = daq_launch_entries(manager, gs.clone(), open_gate())
        .await
        .unwrap();
    assert_eq!(launch.len(), 5);
    // Six sequential requests, then one cursor restart (folder 1) and the
    // end asked again.
    assert_eq!(
        card.list_requests.lock().unwrap().as_slice(),
        [
            (0, 0),
            (0, 1),
            (0, 2),
            (0, 3),
            (0, 4),
            (0, 5),
            (1, 0),
            (0, 5)
        ]
    );
    // An empty folder ends at once: no check.
    card.files.lock().unwrap().retain(|f| f.0 != 0);
    card.list_requests.lock().unwrap().clear();
    assert!(
        daq_launch_entries(manager, gs.clone(), open_gate())
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(card.list_requests.lock().unwrap().as_slice(), [(0, 0)]);
    running.store(false, Ordering::Relaxed);
    task.await.unwrap();
}
