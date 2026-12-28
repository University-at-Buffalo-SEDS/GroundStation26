use super::*;
#[tokio::test]
async fn shared_checklist_routes_answer_like_a_missing_route_in_hitl() {
    use tower::ServiceExt;
    let _mode = crate::runtime_mode::test_support::thread_mode(crate::station_mode::Mode::Hitl);
    let state = crate::state::tests::test_app_state().await;
    let app = routes().with_state(state);
    for (method, uri, status) in [
        ("GET", "/api/checklists/sync", StatusCode::NOT_FOUND),
        (
            "POST",
            "/api/checklists/resolve",
            StatusCode::METHOD_NOT_ALLOWED,
        ),
    ] {
        let request = axum::http::Request::builder()
            .method(method)
            .uri(uri)
            .body(axum::body::Body::empty())
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), status, "{method} {uri}");
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        assert_eq!(body, "Shared checklists is unavailable in HITL mode.");
    }
}
fn temp() -> PathBuf {
    std::env::temp_dir()
        .join(format!("gs-checklists-{}", rand::random::<u64>()))
        .join("checklists.json")
}
#[test]
fn serialized_file_limit_rejects_escaped_templates_without_mutation() {
    let path = temp();
    let mut store = Store::open(path.clone()).unwrap();
    store.update(|_| Ok(())).unwrap();
    let before = store.document.clone();
    let bytes = std::fs::read(&path).unwrap();
    let mut large = Document::default();
    large.checklists.clear();
    for list in 0..8 {
        large.checklists.push(Checklist {
            id: format!("list-{list}"),
            title: "Escaped content".into(),
            required_before_launch: false,
            items: (0..128)
                .map(|item| Item {
                    id: format!("item-{item}"),
                    text: "\u{1}".repeat(500),
                    checked: false,
                    complete_on: None,
                    completion_source: None,
                    completed_by: None,
                    completed_at_ms: None,
                })
                .collect(),
        });
    }
    large.validate().unwrap();
    let error = store
        .update(|next| {
            *next = large;
            Ok(())
        })
        .unwrap_err();
    assert!(error.contains(FILE_LIMIT_ERROR), "{error}");
    assert_eq!(store.document, before);
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
    assert_eq!(Store::open(path.clone()).unwrap().document, before);
    assert_eq!(
        std::fs::read_dir(path.parent().unwrap()).unwrap().count(),
        1
    );
    std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
}
#[test]
fn serialized_writer_accepts_exact_limit_and_refuses_extra_byte() {
    use std::io::Write;
    let mut writer = DocumentWriter::default();
    for _ in 0..128 {
        writer.write_all(&[b' '; 8192]).unwrap();
    }
    assert_eq!(writer.0.len(), MAX_FILE_BYTES);
    assert!(writer.write_all(b"x").is_err());
    assert_eq!(writer.0.len(), MAX_FILE_BYTES);
}
#[test]
fn read_accepts_exact_limit_and_rejects_larger_file_without_overwrite() {
    let path = temp();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let original = Document::default();
    let mut data = serialize_document(&original).unwrap();
    data.resize(MAX_FILE_BYTES, b' ');
    std::fs::write(&path, &data).unwrap();
    assert_eq!(Store::open(path.clone()).unwrap().document, original);
    data.push(b' ');
    std::fs::write(&path, &data).unwrap();
    assert!(
        Store::open(path.clone())
            .err()
            .unwrap()
            .contains(FILE_LIMIT_ERROR)
    );
    assert_eq!(
        std::fs::metadata(&path).unwrap().len(),
        (MAX_FILE_BYTES + 1) as u64
    );
    std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
}
#[test]
fn concurrent_item_updates_survive_restart_and_record_actors() {
    let path = temp();
    let mut store = Store::open(path.clone()).unwrap();
    for (i, user) in [(0, "alice"), (1, "bob")] {
        store
            .update(|d| {
                d.check(
                    &Check {
                        checklist_id: "setup".into(),
                        item_id: format!("setup-{i}"),
                        checked: true,
                    },
                    user,
                    123,
                )
            })
            .unwrap();
    }
    let recovered = Store::open(path.clone()).unwrap();
    assert!(
        recovered.document.checklists[0]
            .items
            .iter()
            .all(|i| i.checked)
    );
    assert_eq!(
        recovered.document.checklists[0].items[1]
            .completed_by
            .as_deref(),
        Some("bob")
    );
    assert_eq!(recovered.document.revision, 2);
    std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
}
#[test]
fn launch_requirements_are_modular_and_recovery_does_not_block() {
    let mut d = Document {
        enforce_before_launch: true,
        ..Document::default()
    };
    assert!(d.launch_block().is_some());
    for l in &mut d.checklists {
        if l.required_before_launch {
            for i in &mut l.items {
                i.checked = true
            }
        }
    }
    assert!(
        d.launch_block().is_some(),
        "completed items still need approval"
    );
    let required: Vec<_> = d
        .checklists
        .iter()
        .filter(|list| list.required_before_launch)
        .map(|list| list.id.clone())
        .collect();
    for checklist_id in required {
        d.sign(
            &Sign {
                checklist_id,
                revision: d.revision,
            },
            "reviewer",
            100,
        )
        .unwrap();
    }
    assert!(d.launch_block().is_none());
    assert!(!d.checklists[3].items[0].checked);
    let mut extra = d.checklists[0].clone();
    extra.id = "extra".into();
    extra.title = "Extra procedure".into();
    extra.items[0].checked = false;
    d.checklists.push(extra);
    assert!(d.launch_block().unwrap().contains("Extra procedure"));
}
#[test]
fn stale_admin_edits_cannot_erase_checkmarks_and_changed_text_invalidates_completion() {
    let mut d = Document::default();
    let stale = d.clone();
    d.check(
        &Check {
            checklist_id: "setup".into(),
            item_id: "setup-0".into(),
            checked: true,
        },
        "alice",
        1,
    )
    .unwrap();
    d.revision += 1;
    assert!(d.edit(stale).is_err());
    let mut next = d.clone();
    next.checklists[0].items[0].text = "Different safety check".into();
    d.edit(next).unwrap();
    assert!(!d.checklists[0].items[0].checked);
    assert!(d.checklists[0].items[0].completed_by.is_none());
}
#[test]
fn invalid_templates_and_corrupt_store_are_not_overwritten() {
    let mut d = Document::default();
    d.checklists.push(d.checklists[0].clone());
    assert!(d.validate().is_err());
    let path = temp();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, b"invalid").unwrap();
    assert!(Store::open(path.clone()).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), b"invalid");
    std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
}
#[test]
fn failed_persistence_does_not_change_memory() {
    let path = temp();
    std::fs::create_dir_all(&path).unwrap();
    let mut store = Store {
        path: path.clone(),
        document: Document::default(),
    };
    assert!(
        store
            .update(|d| {
                d.enforce_before_launch = true;
                Ok(())
            })
            .is_err()
    );
    assert_eq!(store.document, Document::default());
    std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
}
#[test]
fn approvals_are_revision_bound_durable_and_cannot_be_forged_or_resurrected() {
    let path = temp();
    let mut store = Store::open(path.clone()).unwrap();
    assert!(store.document.signoffs.is_empty());
    assert!(
        store
            .update(|doc| doc.sign(
                &Sign {
                    checklist_id: "setup".into(),
                    revision: 0
                },
                "reviewer",
                10
            ))
            .is_err()
    );
    store
        .update(|doc| {
            for item in &mut doc.checklists[0].items {
                item.checked = true;
            }
            Ok(())
        })
        .unwrap();
    let stale = Sign {
        checklist_id: "setup".into(),
        revision: 0,
    };
    assert!(
        store
            .update(|doc| doc.sign(&stale, "reviewer", 11))
            .is_err()
    );
    let request = Sign {
        checklist_id: "setup".into(),
        revision: store.document.revision,
    };
    let approved = store
        .update(|doc| doc.sign(&request, "reviewer", 123456))
        .unwrap();
    assert!(approved.signed_off(&approved.checklists[0]));
    let reopened = Store::open(path.clone()).unwrap();
    assert_eq!(reopened.document.signoffs[0].signed_by, "reviewer");
    assert_eq!(reopened.document.signoffs[0].signed_at_ms, 123456);
    assert_eq!(
        reopened.document.signoffs[0].signed_revision,
        request.revision
    );
    let export: serde_json::Value =
        serde_json::from_slice(&serialize_document(&reopened.document).unwrap()).unwrap();
    assert_eq!(export["signoffs"][0]["signed_by"], "reviewer");
    assert_eq!(export["signoffs"][0]["signed_at_ms"], 123456);
    let csv = signoff_csv(&reopened.document);
    assert!(csv.contains("reviewer") && csv.contains("123456") && csv.contains("signed_off"));
    let mut forged = approved.clone();
    forged.signoffs[0].signed_by = "forged administrator".into();
    forged.checklists[0].title = "Revised safety procedure".into();
    store.update(|doc| doc.edit(forged)).unwrap();
    assert!(!store.document.signed_off(&store.document.checklists[0]));
    assert_eq!(store.document.signoffs[0].signed_by, "reviewer");
    assert!(store.document.signoffs[0].invalidated_at_ms.is_some());
    store
        .update(|doc| {
            doc.checklists[0].title = approved.checklists[0].title.clone();
            Ok(())
        })
        .unwrap();
    assert!(
        !store.document.signed_off(&store.document.checklists[0]),
        "restoring content cannot resurrect an old approval"
    );
    assert!(serde_json::from_value::<Sign>(serde_json::json!({"checklist_id":"setup","revision":1,"signed_by":"forged","signed_at_ms":1})).is_err());
    std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
}

#[test]
fn csv_audit_quotes_cells_and_neutralizes_spreadsheet_formulas() {
    let mut document = Document::default();
    for item in &mut document.checklists[0].items {
        item.checked = true;
    }
    document
        .sign(
            &Sign {
                checklist_id: "setup".into(),
                revision: 0,
            },
            "=FORMULA,\"user\"",
            10,
        )
        .unwrap();
    let csv = signoff_csv(&document);
    assert!(csv.contains("\"'=FORMULA,\"\"user\"\"\""));
    assert!(csv.contains("\"setup\",\"Setup\",\"signed_off\""));
}
#[test]
fn any_progress_change_invalidates_only_affected_checklist_approval() {
    let path = temp();
    let mut store = Store::open(path.clone()).unwrap();
    store
        .update(|doc| {
            for list in &mut doc.checklists {
                for item in &mut list.items {
                    item.checked = true;
                }
            }
            Ok(())
        })
        .unwrap();
    for checklist_id in ["setup", "pre-launch"] {
        let request = Sign {
            checklist_id: checklist_id.into(),
            revision: store.document.revision,
        };
        store
            .update(|doc| doc.sign(&request, "reviewer", 100))
            .unwrap();
    }
    let request = Check {
        checklist_id: "setup".into(),
        item_id: "setup-0".into(),
        checked: false,
    };
    store
        .update(|doc| doc.check(&request, "operator", 200))
        .unwrap();
    assert!(!store.document.signed_off(&store.document.checklists[0]));
    assert!(store.document.signed_off(&store.document.checklists[1]));
    let mut legacy = serde_json::to_value(Document::default()).unwrap();
    legacy.as_object_mut().unwrap().remove("signoffs");
    assert!(
        serde_json::from_value::<Document>(legacy)
            .unwrap()
            .signoffs
            .is_empty()
    );
    std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
}
#[tokio::test]
async fn signed_in_collaborators_can_check_but_only_admins_can_edit_templates() {
    use crate::recording_export::tests::{TestDirectory, export_state};
    let root = TestDirectory::new();
    let state = export_state(&root.0, true).await;
    std::fs::write(root.0.join("auth.json"),serde_json::json!({"users":[
        {"username":"administrator","roles":["admin"],"password":{"salt_b64":"","hash_b64":""},"permissions":{"view_data":true}},
        {"username":"collaborator","roles":[],"password":{"salt_b64":"","hash_b64":""},"permissions":{"view_data":true}},
        {"username":"reviewer","roles":[],"password":{"salt_b64":"","hash_b64":""},"permissions":{"view_data":true,"sign_checklists":true}}
    ]}).to_string()).unwrap();
    for (token, name) in [
        ("checklist-admin", "administrator"),
        ("checklist-crew", "collaborator"),
        ("checklist-reviewer", "reviewer"),
    ] {
        sqlx::query("INSERT INTO auth_sessions(token,username,session_type,can_view_data,can_send_commands,created_at_ms,expires_at_ms) VALUES(?,?,'session',1,0,0,9999999999999)").bind(crate::auth::session_row_key(&token)).bind(name).execute(&state.auth_db).await.unwrap();
    }
    let mut headers = HeaderMap::new();
    headers.insert(
        axum::http::header::AUTHORIZATION,
        "Bearer checklist-crew".parse().unwrap(),
    );
    assert!(principal(&state, &headers, false).await.is_ok());
    assert_eq!(
        crate::web::authorize_headers(&state, &headers, Permission::SignChecklists)
            .await
            .err()
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        sign_list(
            State(state.clone()),
            headers.clone(),
            Json(Sign {
                checklist_id: "setup".into(),
                revision: 0
            })
        )
        .await
        .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        principal(&state, &headers, true)
            .await
            .err()
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    headers.insert(
        axum::http::header::AUTHORIZATION,
        "Bearer checklist-admin".parse().unwrap(),
    );
    assert!(principal(&state, &headers, true).await.is_ok());
    assert!(
        crate::web::authorize_headers(&state, &headers, Permission::SignChecklists)
            .await
            .is_ok()
    );
    headers.insert(
        axum::http::header::AUTHORIZATION,
        "Bearer checklist-reviewer".parse().unwrap(),
    );
    let reviewer = crate::web::authorize_headers(&state, &headers, Permission::SignChecklists)
        .await
        .unwrap();
    assert_eq!(reviewer.username.as_deref(), Some("reviewer"));
    assert!(!reviewer.roles.contains(&StreamRole::Admin));
    assert!(!reviewer.permissions.send_commands);
    let mut accounts: serde_json::Value =
        serde_json::from_slice(&std::fs::read(root.0.join("auth.json")).unwrap()).unwrap();
    accounts["users"][2]["permissions"]["sign_checklists"] = serde_json::Value::Bool(false);
    std::fs::write(
        root.0.join("auth.json"),
        serde_json::to_vec(&accounts).unwrap(),
    )
    .unwrap();
    assert_eq!(
        crate::web::authorize_headers(&state, &headers, Permission::SignChecklists)
            .await
            .err()
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN,
        "revocation must apply to an existing session"
    );

    assert!(
        crate::web::authorize_headers(&state, &HeaderMap::new(), Permission::SignChecklists)
            .await
            .is_err()
    );
    assert!(principal(&state, &HeaderMap::new(), false).await.is_err());
}
