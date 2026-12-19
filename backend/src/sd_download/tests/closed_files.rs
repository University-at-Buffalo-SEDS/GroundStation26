use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn background_directory_read_leaves_other_folders_and_full_listing_alone() {
    let (gs, daq) = link();
    let card = Arc::new(MockCard::new(vec![
        (0, "first.csv", vec![1]),
        (0, "second.csv", vec![2, 2]),
        (0, "in-progress.csv", vec![3]),
        (1, "ordinary-a.csv", vec![4]),
        (2, "ordinary-b.csv", vec![5]),
    ]));
    card.files.lock().unwrap()[2].3 = true;
    serve(&daq, card.clone());
    let (running, task) = pump(gs.clone(), daq);
    let manager: &'static Manager = Box::leak(Box::new(Manager::default()));

    let first = daq_launch_entries(manager, gs.clone(), open_gate())
        .await
        .unwrap();
    assert_eq!(
        first
            .iter()
            .map(|file| (file.name.as_str(), file.open))
            .collect::<Vec<_>>(),
        [
            ("first.csv", false),
            ("second.csv", false),
            ("in-progress.csv", true)
        ]
    );
    // The end is asked once more after a cursor restart in folder 1 (DAQ
    // firmware that ends every folder after its first file, see list_dir);
    // nothing of folder 1 is listed.
    assert_eq!(
        card.list_requests.lock().unwrap().as_slice(),
        [(0, 0), (0, 1), (0, 2), (0, 3), (1, 0), (0, 3)]
    );
    assert!(manager.listings.lock().unwrap().is_empty());
    let full = refresh_listing(manager, gs.clone(), Board::DaqBoard, open_gate())
        .await
        .unwrap();
    assert_eq!(full.files.len(), 5);
    assert!(full.files.iter().any(|file| file.name == "ordinary-b.csv"));
    card.files
        .lock()
        .unwrap()
        .push((0, "third.csv".into(), vec![6], false));
    card.list_requests.lock().unwrap().clear();
    let next = daq_launch_entries(manager, gs, open_gate()).await.unwrap();
    assert_eq!(next.len(), 4);
    {
        let listings = manager.listings.lock().unwrap();
        let saved = &listings["DAQ"];
        assert_eq!(saved.files, full.files);
        assert_eq!(saved.listed_at_ms, full.listed_at_ms);
    }
    assert!(
        card.list_requests
            .lock()
            .unwrap()
            .iter()
            .all(|request| request.0 == 0 || *request == (1, 0))
    );
    assert_eq!(card.opens.load(Ordering::Relaxed), 0);
    running.store(false, Ordering::Relaxed);
    task.await.unwrap();
}

#[test]
fn completed_copy_uses_the_finished_leaf_and_the_published_byte_count() {
    let root = TestDirectory::new();
    let dir = root.0.join("DAQ/LAUNCH");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("paper.csv.part"), b"pa").unwrap();
    let mut entry = RemoteFile {
        dir: "LAUNCH".into(),
        name: "paper.csv".into(),
        size: 5,
        open: false,
    };
    assert!(!has_completed_copy(&root.0, "DAQ", &entry));
    std::fs::write(dir.join("paper.csv"), b"paper").unwrap();
    assert!(has_completed_copy(&root.0, "DAQ", &entry));
    entry.size = 4;
    assert!(!has_completed_copy(&root.0, "DAQ", &entry));
    entry.size = 6;
    assert!(!has_completed_copy(&root.0, "DAQ", &entry));
    entry.size = 5;
    entry.open = true;
    assert!(!has_completed_copy(&root.0, "DAQ", &entry));
    entry.open = false;
    entry.name = "../paper.csv".into();
    assert!(!has_completed_copy(&root.0, "DAQ", &entry));
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(dir.join("paper.csv"), dir.join("linked.csv")).unwrap();
        entry.name = "linked.csv".into();
        assert!(!has_completed_copy(&root.0, "DAQ", &entry));
    }
}
