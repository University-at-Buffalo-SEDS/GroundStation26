use super::*;
use std::io::{Read, Write};

fn image() -> Vec<u8> {
    raster::image()
}
fn server(
    failures: usize,
    success: bool,
    complete_bad_body: bool,
) -> (String, std::thread::JoinHandle<usize>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    listener.set_nonblocking(true).unwrap();
    let thread = std::thread::spawn(move || {
        let expected = failures + usize::from(success);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut count = 0;
        while count < expected && std::time::Instant::now() < deadline {
            match listener.accept() {
                Ok((mut socket, _)) => {
                    socket.set_nonblocking(false).unwrap();
                    socket
                        .set_read_timeout(Some(Duration::from_secs(1)))
                        .unwrap();
                    let mut request = Vec::new();
                    while !request.ends_with(b"\r\n\r\n") && request.len() < 4096 {
                        let mut chunk = [0_u8; 512];
                        let count = socket.read(&mut chunk).unwrap();
                        assert!(count != 0, "client closed before request headers");
                        request.extend_from_slice(&chunk[..count]);
                    }
                    assert!(request.ends_with(b"\r\n\r\n"));
                    let bytes = if count < failures && complete_bad_body {
                        b"<html>upstream temporarily unavailable</html>".to_vec()
                    } else {
                        image()
                    };
                    let length = bytes.len()
                        + if count < failures && !complete_bad_body {
                            100
                        } else {
                            0
                        };
                    write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: image/jpeg\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n").unwrap();
                    socket.write_all(&bytes).unwrap();
                    count += 1;
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(1))
                }
                Err(e) => panic!("test tile listener: {e}"),
            }
        }
        count
    });
    (url, thread)
}

async fn check_retry(direct: bool, recover: bool) {
    check_retry_case(direct, recover, false, false).await;
}
async fn check_retry_case(
    direct: bool,
    recover: bool,
    complete_bad_body: bool,
    corrupt_cached: bool,
) {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let root = env::temp_dir().join(format!(
        "gs-tile-retry-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir_all(root.join("0/0")).unwrap();
    let failures = if recover { 1 } else { 2 };
    let (base, thread) = server(failures, recover, complete_bad_body);
    let client = TileClient::from(
        Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap(),
    );
    let bytes = Arc::new(AtomicU64::new(0));
    if direct {
        let pool = init_direct_bundle_pool(&root.join("tiles.sqlite3"), true)
            .await
            .unwrap();
        if corrupt_cached {
            upsert_tile_to_bundle(&pool, 0, 0, 0, b"<html>previous failed body</html>")
                .await
                .unwrap();
        }
        let (writer, writer_task) = storage::spawn(pool.clone(), root.clone(), 0);
        let result =
            fetch_tile_with_retries_to_db(0, 0, 0, &client, &writer, &bytes, None, None, 2, &base)
                .await;
        assert_eq!(result == TileOutcome::Complete, recover);
        assert_eq!(bundle_has_tile(&pool, 0, 0, 0).await.unwrap(), recover);
        if recover {
            let saved: Vec<u8> = sqlx::query_scalar("SELECT b.image FROM tiles t JOIN tile_blobs b ON b.id=t.blob_id WHERE t.z=0 AND t.x=0 AND t.y=0")
                .fetch_one(&pool)
                .await
                .unwrap();
            assert_eq!(saved, image());
        }
        drop(writer);
        writer_task.await.unwrap();
        pool.close().await;
    } else {
        if corrupt_cached {
            fs::write(root.join("0/0/0.jpg"), b"<html>previous failed body</html>").unwrap();
        }
        let result = fetch_tile_with_retries(
            0,
            0,
            0,
            &root.join("0"),
            &client,
            &bytes,
            None,
            None,
            2,
            &base,
            false,
        )
        .await;
        assert_eq!(result == TileOutcome::Complete, recover);
        assert_eq!(root.join("0/0/0.jpg").exists(), recover);
        if recover {
            assert_eq!(fs::read(root.join("0/0/0.jpg")).unwrap(), image());
        }
    }
    assert_eq!(thread.join().unwrap(), 2);
    assert_eq!(
        bytes.load(Ordering::Relaxed),
        if recover { image().len() as u64 } else { 0 }
    );
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn directory_retry_recovery_is_quiet() {
    check_retry(false, true).await;
}
#[tokio::test]
async fn database_retry_recovery_is_quiet() {
    check_retry(true, true).await;
}
#[tokio::test]
async fn directory_exhaustion_reports_final_cause_once() {
    check_retry(false, false).await;
}
#[tokio::test]
async fn database_exhaustion_reports_final_cause_once() {
    check_retry(true, false).await;
}
#[tokio::test]
async fn complete_http200_html_is_retried_and_never_saved_to_directory() {
    check_retry_case(false, false, true, false).await;
}
#[tokio::test]
async fn complete_http200_html_is_retried_and_never_saved_to_database() {
    check_retry_case(true, false, true, false).await;
}
#[tokio::test]
async fn invalid_http200_body_then_real_image_recovers_directory_quietly() {
    check_retry_case(false, true, true, false).await;
}
#[tokio::test]
async fn invalid_http200_body_then_real_image_recovers_database_quietly() {
    check_retry_case(true, true, true, false).await;
}
#[tokio::test]
async fn directory_resume_replaces_only_bad_cached_tile_after_valid_response() {
    check_retry_case(false, true, true, true).await;
}
#[tokio::test]
async fn database_resume_replaces_only_bad_cached_tile_after_valid_response() {
    check_retry_case(true, true, true, true).await;
}
