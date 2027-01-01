//! Required source bytes must remain valid through adoption and graph replay.
use super::*;
use echidna::domain::model::ContentItem;

#[test]
fn legacy_omitted_followup_sources_are_verified_during_adoption_and_replay() {
    for (secondary, after_adoption, audit_component) in [
        (false, false, false),
        (true, false, false),
        (false, true, false),
        (true, true, false),
        (true, false, true),
        (true, true, true),
    ] {
        let root = TemporaryDirectory::new("legacy-followup-source");
        let harness = TemporaryDirectory::new("legacy-followup-config");
        let id = load_pre_task_context_fixture(
            root.path(),
            if secondary { "secondary" } else { "direct" },
        );
        let project = Project::discover(root.path()).unwrap();
        let target = TargetSnapshotId::new("snapshot-legacy-followup-source");
        let png = fs::read(root.path().join("screen.png")).unwrap();
        let mut legacy = session_events(root.path(), &id);
        let original_event_count = legacy.len();
        let blob_id = if audit_component {
            let audit_id = legacy
                .iter()
                .find_map(|event| {
                    event["payload"]["request_audit_event_id"]
                        .as_str()
                        .filter(|_| event["event_type"] == "vision.observation_recorded")
                })
                .unwrap();
            let audit = legacy
                .iter()
                .find(|event| event["event_id"] == audit_id)
                .unwrap();
            audit["payload"]["components"]
                .as_array()
                .unwrap()
                .iter()
                .find_map(|component| {
                    let id = component["blob_id"].as_str().unwrap();
                    let bytes =
                        fs::read(root.path().join(".echidna/artifacts/blobs/sha256").join(id))
                            .unwrap();
                    String::from_utf8_lossy(&bytes)
                        .contains("vision_image_geometry")
                        .then(|| id.to_owned())
                })
                .expect("the real Vision geometry audit component")
        } else if secondary {
            legacy
                .iter()
                .find_map(|event| {
                    event["payload"]["raw_observation_blob_id"]
                        .as_str()
                        .map(str::to_owned)
                })
                .expect("a real secondary observation Blob")
        } else {
            format!("{:x}", Sha256::digest(&png))
        };
        let blob = root
            .path()
            .join(".echidna/artifacts/blobs/sha256")
            .join(blob_id);
        let original = fs::read(&blob).unwrap();
        let expected_error = if audit_component {
            "protected Vision observation verification failed"
        } else {
            "required Compaction source Blob"
        };
        legacy.retain(|event| {
            !matches!(
                event["event_type"].as_str(),
                Some(
                    "session.operator_turn_boundary_recorded" | "session.model_delivery_committed"
                )
            )
        });
        let removed_event_count = original_event_count - legacy.len();
        for (index, event) in legacy.iter_mut().enumerate() {
            event["sequence"] = json!(index + 1);
        }
        fs::write(
            root.path()
                .join(".echidna/sessions")
                .join(&id)
                .join("events.jsonl"),
            legacy
                .iter()
                .map(|event| format!("{event}\n"))
                .collect::<String>(),
        )
        .unwrap();
        append_v2_compaction_with_progress(&project, &id, target, &"Legacy progress. ".repeat(250));
        let before = reduced_session(&project, &id);
        assert!(
            before
                .latest_compaction()
                .unwrap()
                .retained_history()
                .is_empty()
        );
        let original_receipts = before.execution_receipt_count();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let changed = blob.clone();
        let server = thread::spawn(move || {
            let mut socket = f3_context::accept_before_deadline(&listener, "legacy source handoff");
            let wire = request_body(&read_http_request(&mut socket));
            assert!(wire.get("tools").is_none());
            if !after_adoption {
                if secondary && !audit_component {
                    fs::write(&changed, b"corrupt observation").unwrap();
                } else {
                    fs::remove_file(&changed).unwrap();
                }
            }
            f3_context::write_sse_response(
                &mut socket,
                &compaction_summary_response(
                    "Preparation complete; keep the image batch.",
                    "legacy-summary",
                ),
            );
        });
        let config = if secondary {
            write_dual_config(harness.path(), &url, "http://127.0.0.1:1/v1")
        } else {
            write_direct_config(harness.path(), &url)
        };
        // Preserve original audit IDs, whose generated suffixes contain the
        // former sequence, while advancing the fixture with real Resume events.
        for _ in 0..removed_event_count {
            let resumed = run_chat(root.path(), &config, "/exit\n", &["--resume", &id]);
            assert!(
                resumed.status.success(),
                "{}",
                String::from_utf8_lossy(&resumed.stderr)
            );
        }
        let compacted = run_chat(
            root.path(),
            &config,
            "/compact\n/exit\n",
            &["--resume", &id],
        );
        server.join().unwrap_or_else(|error| {
            panic!(
                "secondary={secondary} after_adoption={after_adoption}: {error:?}; stdout={} stderr={}",
                String::from_utf8_lossy(&compacted.stdout),
                String::from_utf8_lossy(&compacted.stderr)
            )
        });
        if after_adoption {
            assert!(
                compacted.status.success(),
                "{}",
                String::from_utf8_lossy(&compacted.stderr)
            );
            assert_eq!(
                reduced_session(&project, &id)
                    .latest_compaction()
                    .unwrap()
                    .summary()
                    .schema_version(),
                6
            );
            fs::write(&blob, b"corrupt restored source after adoption").unwrap();
            let before_replay = session_events(root.path(), &id);
            let replay = run_chat(root.path(), &config, "/exit\n", &["--resume", &id]);
            assert!(!replay.status.success());
            assert!(
                String::from_utf8_lossy(&replay.stderr).contains(expected_error),
                "{}",
                String::from_utf8_lossy(&replay.stderr)
            );
            assert_eq!(session_events(root.path(), &id), before_replay);
        } else {
            assert!(!compacted.status.success());
            assert!(
                String::from_utf8_lossy(&compacted.stderr).contains(expected_error),
                "{}",
                String::from_utf8_lossy(&compacted.stderr)
            );
            assert_eq!(
                reduced_session(&project, &id).latest_compaction(),
                before.latest_compaction()
            );
        }
        fs::write(&blob, original).unwrap();
        let after = reduced_session(&project, &id);
        assert_eq!(after.execution_receipt_count(), original_receipts);
        assert_eq!(after.history().items(), before.history().items());
    }
}

#[test]
fn missing_or_corrupt_image_capture_or_result_page_blocks_adoption_and_replay() {
    for stage in [
        "missing-during-sample",
        "corrupt-during-sample",
        "missing-capture-during-sample",
        "after-adoption",
        "missing-page-during-sample",
        "corrupt-page-after-adoption",
    ] {
        let after_adoption = stage.ends_with("after-adoption");
        let page = stage.contains("page");
        let root = TemporaryDirectory::new(stage);
        initialize_project(root.path());
        let png = png_bytes(12, 9);
        fs::write(root.path().join("original.png"), &png).unwrap();
        fs::write(root.path().join("large.txt"), "payload ".repeat(15_000)).unwrap();
        let original = if page {
            let data = "\0".repeat(100_000);
            fs::write(root.path().join("control.bin"), &data).unwrap();
            serde_json::to_vec(&json!({
                "path":"control.bin", "content":data, "original_bytes":data.len(), "selected_bytes":data.len(),
                "truncated":false, "start_line":null, "end_line":null
            })).unwrap()
        } else {
            png
        };
        let blob_id = format!("{:x}", Sha256::digest(&original));
        let blob = root
            .path()
            .join(".echidna/artifacts/blobs/sha256")
            .join(blob_id);
        let definition = root.path().join("blob-agent");
        fs::create_dir(&definition).unwrap();
        fs::write(
            definition.join("persona.md"),
            "A precise offline assistant.",
        )
        .unwrap();
        fs::write(
            definition.join("work.md"),
            "Preserve the original task and image.",
        )
        .unwrap();
        fs::write(
            definition.join("agent.toml"),
            r#"schema_version = 1
id = "blob-agent"
name = "Blob source fixture"
[instructions]
persona_file = "persona.md"
work_file = "work.md"
method_files = []
[context]
personal = "none"
project = "none"
memory = "none"
[tools]
read_file = "direct"
read_output = "direct"
"#,
        )
        .unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let (sender, requests) = mpsc::channel();
        let changed_blob = blob.clone();
        let fixture_root = root.path().to_path_buf();
        let thread = thread::spawn(move || {
            let count = if after_adoption { 6 } else { 5 };
            for index in 0..count {
                let mut socket =
                    f3_context::accept_before_deadline(&listener, "source Blob request");
                socket
                    .set_read_timeout(Some(Duration::from_secs(10)))
                    .unwrap();
                let request = request_body(&read_http_request(&mut socket));
                if index == 0 {
                    let response = super::task_context::initial_selection_response(
                        &request,
                        "blob-initial-selection",
                    );
                    sender.send(request).unwrap();
                    f3_context::write_sse_response(&mut socket, &response);
                    continue;
                }
                let index = index - 1;
                if index == 3 {
                    assert!(
                        request.get("tools").is_none(),
                        "expected a tool-free handoff"
                    );
                    match stage {
                        "missing-during-sample" | "missing-page-during-sample" => {
                            fs::remove_file(&changed_blob).unwrap()
                        }
                        "corrupt-during-sample" => {
                            fs::write(&changed_blob, b"corrupt source").unwrap()
                        }
                        "missing-capture-during-sample" => {
                            let session = session_id(&fixture_root);
                            let events = session_events(&fixture_root, &session);
                            let id = events
                                .iter()
                                .find(|event| {
                                    event["event_type"] == "session.compaction_context_captured"
                                })
                                .unwrap()["payload"]["blob_id"]
                                .as_str()
                                .unwrap();
                            fs::remove_file(
                                fixture_root
                                    .join(".echidna/artifacts/blobs/sha256")
                                    .join(id),
                            )
                            .unwrap();
                        }
                        _ => {}
                    }
                }
                sender.send(request).unwrap();
                let response = match index {
                    0..=2 => m4_long_flow_tool_response(
                        &format!("read-{index}"),
                        "read_file",
                        json!({"path":if page && index == 2 {"control.bin"} else {"large.txt"}}),
                        &format!("read-response-{index}"),
                    ),
                    3 => compaction_summary_response(
                        "Earlier reads completed; preserve the original input.",
                        "blob-summary",
                    ),
                    _ => text_response("COMPLETE", "blob-final"),
                };
                f3_context::write_sse_response(&mut socket, &response);
            }
        });
        let config = write_direct_config(root.path(), &url);
        // Three reads cross 40% of the usable 272K window. The last
        // result may be an escaped JSON page rather than inline text.
        let fixture = fs::read_to_string(&config)
            .unwrap()
            .replace("context_window = 32768", "context_window = 272000");
        fs::write(
            &config,
            format!(
                "{fixture}\n[runtime]\nauto_compact = true\n[runtime.context_budget]\npressure_bps = 4000\ntarget_bps = 2500\n"
            ),
        )
        .unwrap();
        let output = run_chat(
            root.path(),
            &config,
            "/image original.png\nPerform the neutral reads and retain the image.\n/exit\n",
            &["--agent", definition.to_str().unwrap()],
        );
        thread.join().unwrap();
        let wires = requests.try_iter().collect::<Vec<_>>();
        assert_eq!(wires.len(), if after_adoption { 6 } else { 5 });
        super::task_context::selector_candidates(&wires[0]);
        let id = session_id(root.path());
        let events = session_events(root.path(), &id);
        let compactions = events
            .iter()
            .filter(|event| event["event_type"] == "session.compaction_created")
            .count();
        if after_adoption {
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(compactions, 1);
            assert_eq!(fs::read(&blob).unwrap(), original);
            fs::write(&blob, b"corrupt after successful adoption").unwrap();
            let resumed = run_chat(root.path(), &config, "/exit\n", &["--resume", "latest"]);
            assert!(!resumed.status.success());
            assert!(
                String::from_utf8_lossy(&resumed.stderr)
                    .contains("required Compaction source Blob")
            );
            assert_eq!(session_events(root.path(), &id), events);
        } else {
            assert!(!output.status.success());
            let expected = if stage == "missing-capture-during-sample" {
                "Compaction context Blob read failed"
            } else {
                "required Compaction source Blob"
            };
            assert!(
                String::from_utf8_lossy(&output.stderr).contains(expected),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(compactions, 0, "a root sample is not durable adoption");
        }
        assert_eq!(
            events
                .iter()
                .filter(|event| event["event_type"] == "tool.execution_outcome_recorded")
                .count(),
            3
        );
        fs::write(blob, &original).unwrap();
        let state = reduced_session(&Project::discover(root.path()).unwrap(), &id);
        assert_eq!(state.history().ensure_all_tool_calls_paired(), Ok(()));
        assert_eq!(
            state
                .history()
                .items()
                .iter()
                .filter(|item| matches!(item, ContentItem::ToolCall { .. }))
                .count(),
            3
        );
    }
}
