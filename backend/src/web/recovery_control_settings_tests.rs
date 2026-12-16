use super::*;
use futures::FutureExt;
use std::sync::atomic::Ordering;
#[derive(Clone)]
enum Desired {
    Automatic(crate::auto_zero::Settings),
    Fill(FillTargetsConfig),
}
async fn request(
    state: Arc<AppState>,
    headers: HeaderMap,
    desired: Desired,
) -> axum::response::Response {
    match desired {
        Desired::Automatic(value) => set_auto_zero(State(state), headers, Json(value.into()))
            .await
            .into_response(),
        Desired::Fill(value) => set_fill_targets(
            State(state),
            headers,
            Json(serde_json::to_value(value).unwrap()),
        )
        .await
        .into_response(),
    }
}
fn snapshot(state: &AppState, kind: usize) -> serde_json::Value {
    match kind {
        0 => serde_json::to_value(state.auto_zero.lock().unwrap().settings()).unwrap(),
        _ => serde_json::to_value(&*state.fill_targets.lock().unwrap()).unwrap(),
    }
}
#[tokio::test]
async fn real_control_settings_keep_preauth_origin_across_new_run_only_for_fill_targets() {
    if crate::operator_queue::isolated_case(
        module_path!(),
        "real_control_settings_keep_preauth_origin_across_new_run_only_for_fill_targets",
    ) {
        return;
    }
    let mut observations = Vec::new();
    for kind in 0..2 {
        let (_root, state, headers, _network, _) = recovery_direct_ingress_tests::fixture().await;
        let desired = match kind {
            0 => Desired::Automatic(crate::auto_zero::Settings {
                enabled: !state.auto_zero.lock().unwrap().settings().enabled,
                before_launch: false,
            }),
            _ => {
                let mut value = state.fill_targets.lock().unwrap().clone();
                value.nitrous.target_mass_kg += 1.0;
                Desired::Fill(value)
            }
        };
        let path = match kind {
            0 => std::path::PathBuf::from(std::env::var_os("GS_AUTO_ZERO_CONFIG").unwrap()),
            _ => fill_targets::config_path(),
        };
        let before = snapshot(&state, kind);
        let file_before = std::fs::read(&path).ok();
        let held = state.auth_db.acquire().await.unwrap();
        let future = request(state.clone(), headers.clone(), desired.clone());
        tokio::pin!(future);
        assert!(future.as_mut().now_or_never().is_none());
        state
            .operator_admission_barrier
            .store(77, Ordering::Release);
        state.automatic_generation.fetch_add(1, Ordering::AcqRel);
        state.operator_admission_barrier.store(0, Ordering::Release);
        drop(held);
        let stale = future.await.status();
        let same_ram = snapshot(&state, kind) == before;
        let same_file = std::fs::read(&path).ok() == file_before;
        let fresh = request(state.clone(), headers, desired).await.status();
        let changed = snapshot(&state, kind) != before;
        if let Some(bytes) = file_before {
            std::fs::write(&path, bytes).unwrap();
        } else {
            let _ = std::fs::remove_file(&path);
        }
        observations.push((kind, stale, fresh, same_ram, same_file, changed));
    }
    eprintln!("actual control-settings observations: {observations:?}");
    for (kind, stale, fresh, same_ram, same_file, changed) in observations {
        if kind == 1 {
            // A fill-target change keeps the operator admission: a request
            // that crossed a reset is refused and changes nothing.
            assert!(
                same_ram && same_file,
                "old settings request changed new run kind={kind}"
            );
            assert_eq!(stale, StatusCode::CONFLICT);
            assert!(changed);
        } else {
            // Automatic zero is a station setting with
            // no operator admission (settings_admission_tests): the reset does
            // not fence them, so the first request saves and the second
            // (the same value) leaves it as saved.
            assert_eq!(stale, StatusCode::OK, "kind={kind}");
            assert!(!same_ram, "kind={kind}");
        }
        assert_eq!(fresh, StatusCode::OK);
    }
}
