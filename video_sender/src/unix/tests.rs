use super::*;
fn example() -> Config {
    serde_json::from_str(include_str!("../../config.example.json")).unwrap()
}

#[test]
fn automatic_and_existing_fixed_destinations_validate_without_rewriting_host() {
    let automatic = example();
    assert_eq!(automatic.host, "auto");
    assert_eq!(automatic.discovery_port, 49362);
    automatic.validate().unwrap();
    let mut fixed = automatic.clone();
    fixed.host = "192.168.7.3".into();
    fixed.validate().unwrap();
    let updated = updated_config(&automatic, "front", "fps", json!(25)).unwrap();
    assert_eq!(updated.host, "auto");
    fixed.discovery_port = 0;
    assert!(fixed.validate().is_err());
}

#[test]
fn runtime_updates_validate_without_mutating_current_config() {
    let config = example();
    let next = updated_config(&config, "front", "bitrate", json!(1_000_000)).unwrap();
    assert_eq!(next.streams[0].bitrate, 1_000_000);
    assert_eq!(config.streams[0].bitrate, 2_000_000);
    assert!(updated_config(&config, "front", "fps", json!(0)).is_err());
    assert!(updated_config(&config, "front", "width", json!(641)).is_err());
    assert!(updated_config(&config, "front", "enabled", json!("true")).is_err());
    assert!(updated_config(&config, "front", "password", json!("secret")).is_err());
    assert!(updated_config(&config, "missing", "fps", json!(20)).is_err());
}

#[test]
fn duplicate_cameras_and_paths_are_rejected() {
    let mut config = example();
    let mut second = config.streams[0].clone();
    second.id = "side".into();
    config.streams.push(second);
    assert!(config.validate().is_err());
    config.streams[1].camera = 1;
    assert!(config.validate().is_ok());
    config.streams[1].id = "../bad".into();
    assert!(config.validate().is_err());
}

#[test]
fn station_start_probe_reads_the_relay_answer() {
    assert_eq!(base64(b"camera:pw"), "Y2FtZXJhOnB3");
    assert_eq!(base64(b"a"), "YQ==");
    assert_eq!(base64(b"ab"), "YWI=");
    let request = describe_request("192.168.3.7", 8554, "camera", "pw", "front");
    assert!(request.starts_with("DESCRIBE rtsp://192.168.3.7:8554/front RTSP/1.0\r\n"));
    assert!(request.contains("Authorization: Basic Y2FtZXJhOnB3\r\n"));
    assert!(request.ends_with("\r\n\r\n"));
    assert!(started_from_status("RTSP/1.0 404 Not Found\r\n").unwrap());
    assert!(started_from_status("RTSP/1.0 200 OK\r\n").unwrap());
    assert!(!started_from_status("RTSP/1.0 401 Unauthorized\r\n").unwrap());
    assert!(started_from_status("RTSP/1.0 500 Error").is_err());
    assert!(started_from_status("HTTP/1.1 200 OK").is_err());
    assert!(started_from_status("").is_err());
}

#[tokio::test]
async fn a_stopped_stream_is_not_opened() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        for answer in ["RTSP/1.0 401 Unauthorized", "RTSP/1.0 404 Not Found"] {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = vec![0; 512];
            let n = socket.read(&mut request).await.unwrap();
            assert!(
                String::from_utf8_lossy(&request[..n]).starts_with("DESCRIBE rtsp://127.0.0.1:")
            );
            socket
                .write_all(format!("{answer}\r\nCSeq: 1\r\n\r\n").as_bytes())
                .await
                .unwrap();
        }
    });
    let probe = || {
        station_started(
            "127.0.0.1".into(),
            port,
            "camera".into(),
            "pw".into(),
            "front".into(),
        )
    };
    assert!(!probe().await.unwrap(), "stopped at the station");
    assert!(probe().await.unwrap(), "started at the station");
    server.await.unwrap();
}

#[test]
fn pipeline_copies_h264_and_escapes_credentials() {
    let config = example();
    let args = ffmpeg_args(&config, &config.streams[0], "a@b:/");
    assert!(args.windows(2).any(|pair| pair == ["-c:v", "copy"]));
    assert!(args.last().unwrap().contains("a%40b%3A%2F@"));
    let args = camera_args(&config.streams[0]);
    assert!(args.contains(&"--low-latency".into()));
    assert!(args.windows(2).any(|pair| pair == ["--intra", "30"]));
}

#[test]
fn microphone_audio_is_optional_and_keeps_hardware_video_copy() {
    let mut config = example();
    config.streams[0].audio_device = Some("plughw:1,0".into());
    config.validate().unwrap();
    let args = ffmpeg_args(&config, &config.streams[0], "fixture-only");
    for expected in [
        ["-f", "alsa"],
        ["-i", "plughw:1,0"],
        ["-map", "1:a:0"],
        ["-c:v", "copy"],
        ["-c:a", "aac"],
    ] {
        assert!(args.windows(2).any(|pair| pair == expected));
    }
    assert!(!args.contains(&"-an".to_string()));
    config.streams[0].audio_device = Some("-unsafe".into());
    assert!(config.validate().is_err());
    config.streams[0].audio_device = None;
    assert!(ffmpeg_args(&config, &config.streams[0], "fixture-only").contains(&"-an".to_string()));
}

#[test]
fn usb_link_names_map_to_stable_stream_ids() {
    assert_eq!(
        usb_stream_id("usb-Logitech_HD_Webcam_C270_A1B2-video-index0").as_deref(),
        Some("usb-Logitech_HD_Webcam_C270_A1B2")
    );
    assert_eq!(
        usb_stream_id("platform-xhci-hcd.0-usb-0:1.2:1.0-video-index0").as_deref(),
        Some("usb-port-0_1_2_1_0")
    );
    assert_eq!(usb_stream_id("usb-Cam_A1B2-video-index1"), None);
    assert_eq!(
        usb_stream_id("platform-xhci-hcd.0-usbv2-0:1:1.0-video-index0"),
        None
    );
    assert_eq!(usb_stream_id("platform-1f00128000.csi-video-index0"), None);
    let long = format!("usb-{}-video-index0", "x".repeat(100));
    assert_eq!(usb_stream_id(&long).unwrap().len(), 64);
}

#[test]
fn usb_detection_prefers_serial_names_and_falls_back_to_ports() {
    use std::os::unix::fs::symlink;
    let root = std::env::temp_dir().join(format!("gs-video-usb-{}", std::process::id()));
    let (by_id, by_path) = (root.join("by-id"), root.join("by-path"));
    std::fs::create_dir_all(&by_id).unwrap();
    std::fs::create_dir_all(&by_path).unwrap();
    for node in ["video0", "video1", "video2"] {
        std::fs::write(root.join(node), b"").unwrap();
    }
    symlink(root.join("video0"), by_id.join("usb-Cam_A1-video-index0")).unwrap();
    symlink(root.join("video0"), by_id.join("usb-Cam_A1-video-index1")).unwrap();
    symlink(
        root.join("video0"),
        by_path.join("p-usb-0:1:1.0-video-index0"),
    )
    .unwrap();
    symlink(
        root.join("video1"),
        by_path.join("p-usb-0:2:1.0-video-index0"),
    )
    .unwrap();
    symlink(root.join("video2"), by_path.join("p-csi-video-index0")).unwrap();
    // Fake sysfs: video0 and card1 share USB device 1-1; video1 (1-2) has
    // no microphone; card0 is the Pi's onboard audio.
    let sys = root.join("sys");
    let devices = sys.join("devices");
    for (link, interface) in [
        ("class/video4linux/video0", "usb1/1-1/1-1:1.0"),
        ("class/video4linux/video1", "usb1/1-2/1-2:1.0"),
        ("class/sound/card0", "platform/bcm2835_audio"),
        ("class/sound/card1", "usb1/1-1/1-1:1.2"),
    ] {
        std::fs::create_dir_all(devices.join(interface)).unwrap();
        std::fs::create_dir_all(sys.join(link)).unwrap();
        symlink(devices.join(interface), sys.join(link).join("device")).unwrap();
    }
    std::fs::write(sys.join("class/sound/card0/id"), "Headphones\n").unwrap();
    std::fs::write(sys.join("class/sound/card1/id"), "C920\n").unwrap();
    let found = detect_usb_cameras(&by_id, &by_path, &sys);
    std::fs::remove_dir_all(&root).unwrap();
    let ids: Vec<_> = found.iter().map(|c| c.id.as_str()).collect();
    assert_eq!(ids, ["usb-Cam_A1", "usb-port-0_2_1_0"]);
    assert!(found[0].device.ends_with("usb-Cam_A1-video-index0"));
    assert_eq!(
        found[0].microphone.as_deref(),
        Some("plughw:CARD=C920,DEV=0")
    );
    assert_eq!(found[1].microphone, None);
}

#[test]
fn usb_cameras_become_encoded_streams_without_overriding_configured_ids() {
    let mut config = example();
    config.validate().unwrap();
    let cameras = vec![
        UsbCamera {
            id: "front".into(),
            device: "/dev/video9".into(),
            microphone: None,
        },
        UsbCamera {
            id: "usb-Cam".into(),
            device: "/dev/v4l/by-id/usb-Cam-video-index0".into(),
            microphone: Some("plughw:CARD=Cam,DEV=0".into()),
        },
    ];
    let mut disabled = config.clone();
    disabled.usb_cameras.as_mut().unwrap().enabled = false;
    add_usb_streams(&mut disabled, cameras.clone());
    assert_eq!(disabled.streams.len(), 1);
    add_usb_streams(&mut config, cameras);
    assert_eq!(config.streams.len(), 2);
    let usb = &config.streams[1];
    assert_eq!(usb.id, "usb-Cam");
    let args = ffmpeg_args(&config, usb, "fixture-only");
    for expected in [
        ["-f", "v4l2"],
        ["-input_format", "mjpeg"],
        ["-video_size", "1280x720"],
        ["-i", "/dev/v4l/by-id/usb-Cam-video-index0"],
        ["-c:v", "libx264"],
        ["-g", "30"],
    ] {
        assert!(args.windows(2).any(|pair| pair == expected));
    }
    assert!(!args.contains(&"pipe:0".to_string()));
    assert!(args.last().unwrap().ends_with(":8554/usb-Cam"));
    for expected in [
        ["-f", "alsa"],
        ["-i", "plughw:CARD=Cam,DEV=0"],
        ["-map", "1:a:0"],
        ["-c:a", "aac"],
    ] {
        assert!(args.windows(2).any(|pair| pair == expected));
    }
    let mut muted = example();
    muted.usb_cameras.as_mut().unwrap().audio = false;
    add_usb_streams(
        &mut muted,
        vec![UsbCamera {
            id: "usb-Cam".into(),
            device: "/dev/video0".into(),
            microphone: Some("plughw:CARD=Cam,DEV=0".into()),
        }],
    );
    assert_eq!(muted.streams[1].audio_device, None);
    assert!(ffmpeg_args(&muted, &muted.streams[1], "fixture-only").contains(&"-an".into()));
    let mut bad = example();
    bad.usb_cameras.as_mut().unwrap().encoder = "h265".into();
    assert!(bad.validate().is_err());
}

#[tokio::test]
async fn control_changes_persist_and_invalid_reload_keeps_running_config() {
    let path = std::env::temp_dir().join(format!(
        "gs-video-test-{}-{}.json",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let (changes, _) = watch::channel(example());
    let daemon = Daemon {
        path: path.clone(),
        changes,
        update: Mutex::new(()),
        status: Mutex::new(BTreeMap::new()),
    };
    control(
        &daemon,
        json!({"op":"set", "stream":"front", "field":"fps", "value":15}),
    )
    .await
    .unwrap();
    assert_eq!(load_config(&path).await.unwrap().streams[0].fps, 15);
    tokio::fs::write(&path, b"invalid json").await.unwrap();
    assert!(control(&daemon, json!({"op":"reload"})).await.is_err());
    assert_eq!(daemon.changes.borrow().streams[0].fps, 15);
    tokio::fs::remove_file(path).await.unwrap();
}
