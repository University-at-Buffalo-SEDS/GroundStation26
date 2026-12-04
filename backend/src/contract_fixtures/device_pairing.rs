//! Pair extra hardware (docs/integration/device-pairing.md): the kinds, a
//! code and its states, the device's claim and its refusals.

use super::*;

/// A placeholder in the shown format (the real code is random).
const CODE: &str = "7Q4M-K2XD";
const CODE_ID: &str = "0123456789abcdef";
const TOKEN_ID: &str = "fedcba9876543210";

pub(super) async fn device_pairing(app: &axum::Router, out: &mut Fixtures) {
    let admin = Some("administrator");
    out.add(
        "pairing/device-kinds",
        get_ok(app, "/api/pairing/device-kinds", admin).await,
    );
    let (status, mut created) = call(
        app.clone(),
        "POST",
        "/api/pairing/device-codes",
        admin,
        Some(json!({"kind": "HTFP", "label": "Test stand laptop"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{created}");
    let code = created["code"].as_str().unwrap().to_owned();
    let id = created["id"].as_str().unwrap().to_owned();
    let path = format!("/api/pairing/device-codes/{id}");
    let pin = |mut value: Value, token_id: Option<&str>| {
        let mut pairs = vec![(id.clone(), CODE_ID)];
        if let Some(token_id) = token_id {
            pairs.push((token_id.to_owned(), TOKEN_ID));
        }
        replace_text(&mut value, &pairs);
        pin_fields(
            &mut value,
            &[
                "expires_at_ms",
                "claimed_at_ms",
                "created_ms",
                "expires_in_ms",
            ],
        );
        value
    };
    created["code"] = json!(CODE);
    out.add("pairing/device-code-created", pin(created, None));
    out.add(
        "pairing/device-code-waiting",
        pin(get_ok(app, &path, admin).await, None),
    );
    let claim = |code: &str| json!({"code": code, "kind": "HTFP", "device_name": "HTFP test stand", "device_id": "htfp-ui-6c1e0b"});
    out.add("pairing/claim-request", claim(CODE));
    let (status, invalid) = call(
        app.clone(),
        "POST",
        "/api/pairing/claim",
        None,
        Some(claim("0000-0000")),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{invalid}");
    out.add("pairing/claim-invalid", invalid);
    let (status, mut claimed) = call(
        app.clone(),
        "POST",
        "/api/pairing/claim",
        None,
        Some(claim(&code.to_lowercase())),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{claimed}");
    assert!(claimed["token"].as_str().unwrap().starts_with("gsu1."));
    claimed["token"] = json!("gsu1.TOKEN");
    let token_id = claimed["token_id"].as_str().unwrap().to_owned();
    out.add("pairing/claim-ok", pin(claimed, Some(&token_id)));
    out.add(
        "pairing/device-code-claimed",
        pin(get_ok(app, &path, admin).await, Some(&token_id)),
    );
    let tokens = get_ok(app, "/api/admin/upload-tokens", admin).await;
    let paired: Vec<Value> = tokens
        .as_array()
        .unwrap()
        .iter()
        .filter(|t| !t["paired"].is_null())
        .cloned()
        .collect();
    assert_eq!(paired.len(), 1);
    out.add(
        "pairing/paired-upload-tokens",
        pin(json!(paired), Some(&token_id)),
    );
    // Cancelled.
    let (_, other) = call(
        app.clone(),
        "POST",
        "/api/pairing/device-codes",
        admin,
        Some(json!({"kind": "HTFP"})),
    )
    .await;
    let other_id = other["id"].as_str().unwrap().to_owned();
    let (status, mut cancelled) = call(
        app.clone(),
        "DELETE",
        &format!("/api/pairing/device-codes/{other_id}"),
        admin,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{cancelled}");
    replace_text(&mut cancelled, &[(other_id, CODE_ID)]);
    out.add("pairing/device-code-cancelled", pin(cancelled, None));
    // The same client keeps claiming: refused for a while.
    let mut limited = None;
    for _ in 0..crate::device_pairing::CLAIMS_PER_ADDRESS {
        let (status, value) = call(
            app.clone(),
            "POST",
            "/api/pairing/claim",
            None,
            Some(claim("0000-0000")),
        )
        .await;
        if status == StatusCode::TOO_MANY_REQUESTS {
            limited = Some(value);
            break;
        }
        assert_eq!(status, StatusCode::FORBIDDEN, "{value}");
    }
    let mut limited = limited.expect("the claim limit answers 429");
    pin_fields(&mut limited, &["retry_after_ms"]);
    out.add("pairing/claim-rate-limited", limited);
}
