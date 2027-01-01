//! Generic task continuation through the real CLI, persistence and providers.

use super::automatic_compaction::continue_from_selected_summary;
use super::task_context::{
    ScriptedResponse::{ContinueSelection, InitialSelection, Response, SelectionDecision},
    selector_candidates, spawn_scripted_responses_server,
};
use super::*;

#[test]
fn compaction_effort_is_scoped_and_audited_in_real_loopback() {
    for (primary_effort, override_effort, expected) in [
        (Some("high"), Some("low"), Some("low")),
        (Some("high"), None, Some("high")),
        (None, None, None),
    ] {
        let root = TemporaryDirectory::new("compaction-effort");
        initialize_project(root.path());
        let definition = definition(root.path());
        let server = spawn_scripted_responses_server(vec![
            InitialSelection,
            Response(
                200,
                text_response(&"Observed writing progress. ".repeat(1000), "before"),
            ),
            Response(
                200,
                compaction_summary_response("Recorded writing progress.", "summary"),
            ),
            SelectionDecision(continue_from_selected_summary),
            SelectionDecision(continue_from_selected_summary),
            Response(200, text_response("Continued.", "after")),
        ]);
        let config = write_config(root.path(), &server.base_url);
        let mut config_text = fs::read_to_string(&config).unwrap();
        if let Some(effort) = primary_effort {
            config_text = config_text.replacen(
                "context_window = 32768",
                &format!("context_window = 32768\nreasoning_effort = \"{effort}\""),
                1,
            );
        }
        if let Some(effort) = override_effort {
            config_text.push_str(&format!(
                "\n[runtime]\ncompaction_reasoning_effort = \"{effort}\"\n"
            ));
        }
        fs::write(&config, config_text).unwrap();
        let output = run_chat(
            root.path(),
            &config,
            "Write a document.\n/compact\nContinue.\n/exit\n",
            &["--agent", definition.to_str().unwrap()],
        );
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("Compaction revision 1 applied"));
        let wires = (0..6)
            .map(|_| {
                request_body(
                    &server
                        .requests
                        .recv_timeout(Duration::from_secs(10))
                        .unwrap(),
                )
            })
            .collect::<Vec<_>>();
        server.join();
        assert_eq!(wires[0]["reasoning"]["effort"].as_str(), primary_effort);
        assert_eq!(wires[1]["reasoning"]["effort"].as_str(), primary_effort);
        assert_eq!(wires[2]["reasoning"]["effort"].as_str(), expected);
        for wire in &wires[3..] {
            assert_eq!(wire["reasoning"]["effort"].as_str(), primary_effort);
        }
        selector_candidates(&wires[0]);
        selector_candidates(&wires[3]);
        selector_candidates(&wires[4]);
        assert_eq!(wires[1]["tools"], wires[5]["tools"]);
        assert!(wires[2].get("tools").is_none());
        let project = Project::discover(root.path()).unwrap();
        let state = reduced_session(&project, &session_id(root.path()));
        let audits = state.request_audits();
        assert_eq!(audits.len(), 6);
        assert_eq!(
            audits[0].capability_mapping().semantic_hash(),
            audits[5].capability_mapping().semantic_hash()
        );
        assert_eq!(
            audits[0].capability_mapping().semantic_hash()
                == audits[2].capability_mapping().semantic_hash(),
            primary_effort == expected
        );
        assert_audits_reconstruct(root.path(), &state);
        for (audit, expected_effort) in audits.iter().zip([
            primary_effort,
            primary_effort,
            expected,
            primary_effort,
            primary_effort,
            primary_effort,
        ]) {
            let input = audit
                .reconstruct(|blob| {
                    fs::read(
                        root.path()
                            .join(".echidna/artifacts/blobs/sha256")
                            .join(blob.as_str()),
                    )
                })
                .unwrap();
            assert_eq!(
                serde_json::to_value(input.requirements.reasoning_effort)
                    .unwrap()
                    .as_str(),
                expected_effort
            );
        }
    }
}

#[test]
fn rejected_compaction_effort_is_visible_without_downgrade() {
    let root = TemporaryDirectory::new("compaction-effort-rejected");
    initialize_project(root.path());
    let definition = definition(root.path());
    let server = spawn_scripted_responses_server(vec![
        InitialSelection,
        Response(200, text_response(&"Prior work. ".repeat(1000), "before")),
        Response(
            400,
            "{\"error\":{\"message\":\"unsupported effort\"}}".to_owned(),
        ),
        ContinueSelection { usage: None },
        Response(200, text_response("Continued.", "after")),
    ]);
    let config = write_config(root.path(), &server.base_url);
    let text = fs::read_to_string(&config).unwrap().replacen(
        "context_window = 32768",
        "context_window = 32768\nreasoning_effort = \"high\"",
        1,
    );
    fs::write(
        &config,
        format!("{text}\n[runtime]\ncompaction_reasoning_effort = \"low\"\n"),
    )
    .unwrap();
    let output = run_chat(
        root.path(),
        &config,
        "Write a document.\n/compact\nContinue.\n/exit\n",
        &["--agent", definition.to_str().unwrap()],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let wires = (0..5)
        .map(|_| request_body(&server.requests.recv_timeout(F2A_WAIT).unwrap()))
        .collect::<Vec<_>>();
    server.join();
    assert_eq!(wires[2]["reasoning"]["effort"], "low");
    for wire in &wires[3..] {
        assert_eq!(wire["reasoning"]["effort"], "high");
    }
    selector_candidates(&wires[0]);
    selector_candidates(&wires[3]);
    assert_eq!(wires[4]["previous_response_id"], "before");
    assert!(String::from_utf8_lossy(&output.stdout).contains("Compaction deferred"));
    let project = Project::discover(root.path()).unwrap();
    assert!(
        reduced_session(&project, &session_id(root.path()))
            .latest_compaction()
            .is_none()
    );
}

fn definition(root: &std::path::Path) -> std::path::PathBuf {
    let directory = root.join("writing-agent");
    fs::create_dir(&directory).unwrap();
    fs::write(
        directory.join("persona.md"),
        "You are a technical writer. PINNED-WRITER-IDENTITY.",
    )
    .unwrap();
    fs::write(
        directory.join("work.md"),
        "Explain the supplied material clearly, preserving uncertainty.",
    )
    .unwrap();
    fs::write(
        directory.join("agent.toml"),
        r#"schema_version = 1
id = "summary-writer"
name = "Summary writer"
[instructions]
persona_file = "persona.md"
work_file = "work.md"
method_files = []
[context]
personal = "none"
project = "none"
memory = "none"
[tools]
view_image = "direct"
"#,
    )
    .unwrap();
    directory.join("agent.toml")
}

#[test]
fn generic_image_compacts_without_target_and_resumes_deleted_definition() {
    let root = TemporaryDirectory::new("generic-image-compaction");
    initialize_project(root.path());
    let definition = definition(root.path());
    fs::write(root.path().join("screen.png"), png_bytes(32, 16)).unwrap();
    let primary = spawn_scripted_responses_server(vec![
        InitialSelection,
        Response(
            200,
            text_response(&"Detailed writing notes. ".repeat(1000), "generic-first"),
        ),
        Response(
            200,
            compaction_summary_response(
                "Detailed writing notes for the supplied diagram.",
                "generic-summary",
            ),
        ),
    ]);
    let vision = spawn_responses_server(vec![(
        200,
        vision_response("A synthetic diagram.", "generic-vision"),
    )]);
    let config = write_dual_config(root.path(), &primary.base_url, &vision.base_url);
    let output = run_chat(
        root.path(),
        &config,
        "/image screen.png\nExplain this diagram.\n/compact\n/exit\n",
        &["--agent", definition.to_str().unwrap()],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("Compaction revision 1 applied"));
    selector_candidates(&f2a_request_body(
        &primary.requests,
        "generic image selection",
    ));
    let primary_wire = request_body(
        &primary
            .requests
            .recv_timeout(Duration::from_secs(10))
            .unwrap(),
    );
    let vision_wire = request_body(
        &vision
            .requests
            .recv_timeout(Duration::from_secs(10))
            .unwrap(),
    );
    let summary_wire = request_body(
        &primary
            .requests
            .recv_timeout(Duration::from_secs(10))
            .unwrap(),
    );
    assert!(
        summary_wire["tools"]
            .as_array()
            .is_none_or(|tools| tools.is_empty())
    );
    primary.join();
    vision.join();
    assert!(
        primary_wire["instructions"]
            .as_str()
            .unwrap()
            .contains("PINNED-WRITER-IDENTITY")
    );
    assert!(
        !vision_wire["instructions"]
            .as_str()
            .unwrap()
            .contains("vulnerability")
    );
    assert!(
        vision_wire["instructions"]
            .as_str()
            .unwrap()
            .contains("task_observations")
    );
    let project = Project::discover(root.path()).unwrap();
    let session = session_id(root.path());
    let state = reduced_session(&project, &session);
    let summary = serde_json::to_value(state.latest_compaction().unwrap().summary()).unwrap();
    assert_eq!(summary["schema_version"], 7);
    assert!(summary["evidence_spine"].is_null());
    assert_eq!(
        summary["task_references"]["definition"]["agent_id"],
        "summary-writer"
    );
    assert!(
        !summary["task_references"]["artifact_refs"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert!(
        !summary["task_references"]["execution_receipt_refs"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert!(
        !summary["task_references"]["history_event_refs"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(state.vision_observations()[0].schema_version, 3);
    let observation = serde_json::to_value(&state.vision_observations()[0]).unwrap();
    assert!(observation.get("security_relevant_clues").is_none());
    assert_eq!(
        observation["task_observations"],
        json!(["fixture boundary marker"])
    );
    let mut writer = project.open_writer().unwrap();
    let store = writer.open_research(None).unwrap();
    let events =
        EventSource::read_events(&store, &ProjectEventStream::Research.stream_id()).unwrap();
    assert!(
        events
            .iter()
            .all(|event| !event.event_type.as_str().contains("target_snapshot"))
    );
    drop(store);
    drop(writer);
    fs::remove_dir_all(definition.parent().unwrap()).unwrap();
    let resumed_server = spawn_scripted_responses_server(vec![
        SelectionDecision(continue_from_selected_summary),
        SelectionDecision(continue_from_selected_summary),
        Response(
            200,
            text_response(
                "Continued from the saved writer binding.",
                "generic-resumed",
            ),
        ),
    ]);
    let config = write_config(root.path(), &resumed_server.base_url);
    let resumed = run_chat(
        root.path(),
        &config,
        "Continue the document.\n/exit\n",
        &["--resume", "latest"],
    );
    assert!(
        resumed.status.success(),
        "{}",
        String::from_utf8_lossy(&resumed.stderr)
    );
    for _ in 0..2 {
        selector_candidates(&f2a_request_body(
            &resumed_server.requests,
            "resumed task summary selection",
        ));
    }
    let wire = request_body(
        &resumed_server
            .requests
            .recv_timeout(Duration::from_secs(10))
            .unwrap(),
    );
    resumed_server.join();
    assert!(wire["previous_response_id"].is_null());
    assert!(
        wire["instructions"]
            .as_str()
            .unwrap()
            .contains("PINNED-WRITER-IDENTITY")
    );
    assert!(
        serde_json::to_string(&wire)
            .unwrap()
            .contains("derived_session_summary_v7")
    );
    let resumed_state = reduced_session(&project, &session);
    assert_eq!(
        resumed_state
            .latest_compaction()
            .unwrap()
            .summary()
            .fingerprint(),
        state.latest_compaction().unwrap().summary().fingerprint()
    );
    assert_audits_reconstruct(root.path(), &resumed_state);
}

#[test]
fn generic_summary_rejects_cross_session_wrong_prefix_and_forged_references() {
    let root = TemporaryDirectory::new("generic-summary-negative");
    initialize_project(root.path());
    let definition = definition(root.path());
    let server = spawn_scripted_responses_server(vec![
        InitialSelection,
        Response(
            200,
            text_response(
                &"Durable writing progress. ".repeat(1000),
                "generic-negative",
            ),
        ),
        Response(
            200,
            compaction_summary_response("Durable writing progress.", "generic-negative-summary"),
        ),
    ]);
    let config = write_config(root.path(), &server.base_url);
    let output = run_chat(
        root.path(),
        &config,
        "Draft the document.\n/compact\n/exit\n",
        &["--agent", definition.to_str().unwrap()],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    selector_candidates(&f2a_request_body(
        &server.requests,
        "generic summary selection",
    ));
    server
        .requests
        .recv_timeout(Duration::from_secs(10))
        .unwrap();
    server
        .requests
        .recv_timeout(Duration::from_secs(10))
        .unwrap();
    server.join();
    let valid_resume = run_chat(root.path(), &config, "/exit\n", &["--resume", "latest"]);
    assert!(
        valid_resume.status.success(),
        "{}",
        String::from_utf8_lossy(&valid_resume.stderr)
    );
    let session = StreamId::new(session_id(root.path()));
    let path = root
        .path()
        .join(".echidna/sessions")
        .join(session.as_str())
        .join("events.jsonl");
    let original = fs::read_to_string(&path).unwrap();
    let events = original
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect::<Vec<_>>();
    let index = events
        .iter()
        .position(|event| event["event_type"] == "session.compaction_created")
        .unwrap();
    let config = write_config(root.path(), "http://127.0.0.1:1/v1");
    for (pointer, replacement, expected) in [
        (
            "/task_references/source/stream_id",
            json!("session:another"),
            "prefix",
        ),
        ("/task_references/source/watermark", json!(1), "prefix"),
        (
            "/task_references/source/stream_hash",
            json!("0".repeat(64)),
            "prefix",
        ),
        (
            "/task_references/source/project_stream_hash",
            json!("0".repeat(64)),
            "prefix",
        ),
        (
            "/task_references/definition/definition_digest",
            json!("0".repeat(64)),
            "provenance",
        ),
        (
            "/task_references/artifact_refs",
            json!(["artifact:absent"]),
            "reference",
        ),
        (
            "/task_references/execution_receipt_refs",
            json!(["receipt:absent"]),
            "reference",
        ),
        (
            "/task_references/history_event_refs",
            json!(["history:absent"]),
            "reference",
        ),
    ] {
        let mut changed = events.clone();
        let summary = &mut changed[index]["payload"]["summary"];
        *summary.pointer_mut(pointer).unwrap() = replacement;
        summary["fingerprint"] = json!("");
        summary["fingerprint"] = json!(
            blake3::hash(&serde_json::to_vec(summary).unwrap())
                .to_hex()
                .to_string()
        );
        let raw = changed
            .iter()
            .map(|event| serde_json::to_string(event).unwrap())
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        fs::write(&path, raw).unwrap();
        let resumed = run_chat(root.path(), &config, "/exit\n", &["--resume", "latest"]);
        let stderr = String::from_utf8_lossy(&resumed.stderr);
        assert!(!resumed.status.success(), "accepted forged {pointer}");
        assert!(
            !stderr.contains("fingerprint"),
            "hash fixture failed before semantic validation: {stderr}"
        );
        assert!(
            stderr.to_lowercase().contains(expected),
            "{pointer}: {stderr}"
        );
    }
    fs::write(path, original).unwrap();
}

#[test]
fn rejected_compaction_samples_keep_parent_delivery_and_never_execute_tools() {
    for (rejected, summary_attempts) in [
        (text_response("not valid summary JSON", "bad-summary"), 1),
        (text_response(&"x".repeat(5000), "oversized-summary"), 2),
        (
            m4_long_flow_tool_response(
                "summary-must-not-run",
                "run_command",
                json!({"argv":["/bin/sh","-c","touch summary-must-not-run"]}),
                "tool-summary",
            ),
            1,
        ),
    ] {
        let root = TemporaryDirectory::new("rejected-model-compaction");
        initialize_project(root.path());
        let definition = definition(root.path());
        let mut responses = vec![(
            200,
            text_response(
                &"ACTUAL-PARENT-PROGRESS ".repeat(500),
                "parent-before-summary",
            ),
        )];
        for _ in 0..summary_attempts {
            responses.push((200, rejected.clone()));
        }
        responses.push((
            200,
            text_response("PARENT-CONTINUED", "parent-after-summary"),
        ));
        let mut responses = responses
            .into_iter()
            .map(|(status, body)| Response(status, body))
            .collect::<Vec<_>>();
        responses.insert(summary_attempts + 1, ContinueSelection { usage: None });
        responses.insert(0, InitialSelection);
        let server = spawn_scripted_responses_server(responses);
        let config = write_config(root.path(), &server.base_url);
        let output = run_chat(
            root.path(),
            &config,
            "Write the report.\n/compact\nContinue the report.\n/exit\n",
            &["--agent", definition.to_str().unwrap()],
        );
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let wires = (0..summary_attempts + 4)
            .map(|_| request_body(&server.requests.recv_timeout(F2A_WAIT).unwrap()))
            .collect::<Vec<_>>();
        server.join();
        selector_candidates(&wires[0]);
        assert!(wires[2]["tools"].as_array().is_none_or(Vec::is_empty));
        assert!(wires[2].get("previous_response_id").is_none());
        assert!(
            wires[2..=summary_attempts + 1]
                .iter()
                .all(|wire| wire == &wires[2])
        );
        assert_eq!(
            wires[summary_attempts + 3]["previous_response_id"],
            "parent-before-summary"
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.contains("Compaction deferred"), "{stdout}");
        assert!(stdout.contains("PARENT-CONTINUED"));
        assert!(!root.path().join("summary-must-not-run").exists());
        let project = Project::discover(root.path()).unwrap();
        let state = reduced_session(&project, &session_id(root.path()));
        assert!(state.latest_compaction().is_none());
        assert_eq!(state.execution_receipt_count(), 0);
        assert_eq!(state.request_audits().len(), summary_attempts + 4);
        selector_candidates(&wires[summary_attempts + 2]);
        assert!(
            serde_json::to_string(state.history().items())
                .unwrap()
                .contains("ACTUAL-PARENT-PROGRESS")
        );
        assert_audits_reconstruct(root.path(), &state);
    }
}

#[test]
fn immediate_reload_compaction_budgets_the_new_instruction_binding() {
    let root = TemporaryDirectory::new("generic-reload-compaction");
    initialize_project(root.path());
    let original = definition(root.path());
    let revision = root.path().join("writer-revision");
    fs::create_dir(&revision).unwrap();
    fs::copy(&original, revision.join("agent.toml")).unwrap();
    fs::copy(
        original.parent().unwrap().join("work.md"),
        revision.join("work.md"),
    )
    .unwrap();
    fs::write(revision.join("persona.md"), "RELOADED WRITER. ".repeat(200)).unwrap();
    let handoff = json!({
        "concise_progress": "Completed the first two document sections.",
        "unresolved_questions": [],
        "next_step_notes": ["Continue under the revised instructions."]
    });
    let server = spawn_scripted_responses_server(vec![
        InitialSelection,
        Response(200, text_response(&"A".repeat(8_000), "before-reload-one")),
        ContinueSelection { usage: None },
        Response(200, text_response(&"B".repeat(4_000), "before-reload-two")),
        Response(200, text_response(&handoff.to_string(), "reload-summary")),
        ContinueSelection { usage: None },
        Response(
            200,
            text_response("Continue with the new definition.", "after-reload"),
        ),
    ]);
    let config = write_context_window_config(root.path(), &server.base_url, 8192);
    // The only scripted handoff must follow the reload. Preserve the older
    // prose until the revised definition can budget it explicitly.
    let configured = fs::read_to_string(&config).unwrap();
    fs::write(
        &config,
        format!("{configured}\n[runtime]\nauto_compact = false\n[runtime.context_budget]\ntarget_bps = 8000\n"),
    )
    .unwrap();
    let input = format!(
        "Draft the first part.\nDraft the second part.\n/agent reload {}\n/compact\nContinue.\n/exit\n",
        revision.join("agent.toml").display()
    );
    let output = run_chat(
        root.path(),
        &config,
        &input,
        &["--agent", original.to_str().unwrap()],
    );
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("reloaded at definition"), "{stdout}");
    assert!(stdout.contains("Compaction revision 1 applied"), "{stdout}");
    let mut wires = Vec::new();
    for _ in 0..7 {
        wires.push(request_body(
            &server
                .requests
                .recv_timeout(Duration::from_secs(10))
                .unwrap(),
        ));
    }
    server.join();
    let project = Project::discover(root.path()).unwrap();
    let state = reduced_session(&project, &session_id(root.path()));
    let compaction = state.latest_compaction().unwrap();
    let summary = serde_json::to_value(compaction.summary()).unwrap();
    assert_eq!(summary["schema_version"], 7);
    assert_eq!(summary["byte_limit"], 492);
    assert!(serde_json::to_vec(&summary["narrative"]).unwrap().len() <= 492);
    assert_eq!(
        summary["narrative"]["concise_progress"],
        handoff["concise_progress"]
    );
    assert_eq!(
        summary["narrative"]["next_step_notes"],
        handoff["next_step_notes"]
    );
    assert_eq!(
        summary["task_references"]["definition"]["definition_digest"],
        state
            .agent_definition_binding()
            .unwrap()
            .definition()
            .digest()
            .as_str()
    );
    assert!(
        serde_json::to_string(&wires[6])
            .unwrap()
            .contains(&"B".repeat(4_000)),
        "candidate retention must fit the new instruction budget without truncation"
    );
    assert!(
        wires[6]["instructions"]
            .as_str()
            .unwrap()
            .contains("RELOADED WRITER.")
    );
    assert!(
        !wires[6]["instructions"]
            .as_str()
            .unwrap()
            .contains("PINNED-WRITER-IDENTITY")
    );
    assert!(wires[6]["previous_response_id"].is_null());
    for index in [0, 2, 5] {
        selector_candidates(&wires[index]);
    }
    assert_audits_reconstruct(root.path(), &state);
}
