# Linux synthetic camera recording acceptance

This is a Linux developer acceptance runner: it uses `statvfs`, Unix process groups, Docker host networking and the receiver’s `/proc` file descriptors. Its paths and artifact inputs work across Linux checkouts; this is not Windows/macOS or native GUI acceptance.

Run this manual developer test only with test executables from the current checkout. It uses isolated loopback services and synthetic FFmpeg cameras, never real hardware or a production backend. It checks actual growing-file download refusal, natural one-minute rollover, finalized original and processed H.264/AAC MP4 downloads, HTTP ranges, decoded camera audio/video and current permission revocation. It does not record voice chat, commentary or the composite programme.

Install FFmpeg/FFprobe and Docker. Have `bluenviron/mediamtx:1.21.0` and `debian:bookworm-slim` available. The receiver image digest is checked. A read-only, network-none inspector shares only the receiver PID namespace and uses `SYS_PTRACE` to observe its open file descriptors. The receiver itself binds exactly five random loopback sockets.

Build fresh test executables, retaining Cargo's actual JSON artifact records:

```sh
cargo test --locked -p groundstation_backend --bin groundstation_backend --no-run --message-format=json > backend-test-build.jsonl
cargo test --locked --manifest-path video_transcoder/Cargo.toml --no-run --message-format=json > helper-test-build.jsonl
```

Do not edit source or rebuild either executable between these commands and the test. Rebuild and regenerate the JSON after any source change; Cargo JSON does not retain historical source contents, so a newly recorded source snapshot cannot prove what an older executable compiled. The driver selects only Cargo `profile.test` executables whose package manifests belong to this checkout, records their hashes and source inputs, and refuses ambiguous records. Run with a fresh absolute evidence directory whose parent exists:

```sh
python3 tests/media_recording_roundtrip.py --backend-build-json backend-test-build.jsonl --helper-build-json helper-test-build.jsonl --output /absolute/private/camera-recording-test --check-only
python3 tests/media_recording_roundtrip.py --backend-build-json backend-test-build.jsonl --helper-build-json helper-test-build.jsonl --output /absolute/private/camera-recording-test
```

Trusted pre-existing test artifacts can alternatively use `--backend-proof` and `--helper-proof`: each JSON receipt must contain `path`, `sha256`, `test_target` and the complete current `source_snapshot` produced by this driver. Never substitute a production application or an untrusted executable.

Allow about 90 seconds, with at least 6 GiB free. The runner samples a 512 MiB evidence guard and bounds subprocess work; a small bounded overshoot between checks is possible, so this is not a hard storage quota. The test preserves the current one-minute segment, one-second part and unlimited-retention settings. It never deletes existing recordings or changes station retention. Recordings remain in the chosen directory; remove that test directory yourself when no longer needed.

`RESULT.json` requires the old receiver file descriptor to close, a new segment to open and the existing five-second recent-write guard to elapse. It does not merely infer finalization from an old timestamp. The test deliberately revokes a synthetic producer role and may interrupt its helper afterward; this is not another uninterrupted 100-second encoding run. Expected post-revocation or cleanup FFmpeg errors remain in the logs. Cleanup waits for direct child process groups and removes the receiver container; it does not claim an arbitrary-descendant census.

### Archived video on the selected replay

`GET /api/recordings/{id}/replay/video` checks the same data-view and stream-manager grants as camera recordings. For a primary station capture it returns its `recording`, window `start_ms`, `end_ms`, and `clips`. Each closed clip has `stream`, `file`, `role`, `bytes`, its original UTC `start_ms` and exclusive `end_ms`, and the archive’s `timing` method. Only a regular file overlapping this capture is eligible. Imported captures have no inferred association with this station’s cameras. Consumers use the existing authenticated recording asset route and keep the original segment start when seeking.

A source is labeled `program` only when this capture’s saved `details.recorded_program_files` explicitly lists the same `stream` and `file` as an existing closed archive segment. Ordinary archives contain cameras. The camera recorder does not create or identify a composited Program. An absent entry leaves the composite unavailable.

The selected recording's video index accepts optional inclusive network-time
`start_ms` and `end_ms` bounds. It intersects those bounds with the capture
window. The top-level bounds still identify the capture; each clip retains
its original start and exclusive end. For example, if a saved clip spans
1000–2000 ms, a request for 1500 ms returns the original endpoints and the
player seeks to 500 ms. At 2000 ms that clip has ended.

Under the current archive convention the index accepts
`name_local_time_and_last_write` timing. A nominal `name_as_utc` fallback,
a file without a usable start, an unsettled file, or an empty interval
contributes no coverage. For the synthetic capture above, a request entirely
inside a gap returns the same capture bounds and `"clips":[]`. A player
treats overlapping spans for the same source as ambiguous at the shared
instant; it cannot pick one by filename or list order. Access is checked
again on the existing media asset route. A capture without an explicitly
identified saved program clip has no program coverage.
