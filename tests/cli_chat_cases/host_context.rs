use super::task_context::{ScriptedResponse, definition, spawn_scripted_responses_server};
use super::*;

fn records(bytes: &[u8]) -> Vec<Value> {
    String::from_utf8_lossy(bytes)
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[test]
fn automatic_chat_skips_only_a_vacant_first_selection_and_links_real_audits() {
    let root = TemporaryDirectory::new("host-automatic-selection");
    initialize_project(root.path());
    let agent = definition(root.path(), None);
    let server = spawn_scripted_responses_server(vec![
        ScriptedResponse::Response(200, text_response("First", "a1")),
        ScriptedResponse::ContinueSelection {
            usage: Some(json!({"input_tokens":30,"output_tokens":7})),
        },
        ScriptedResponse::Response(200, text_response("Second", "a2")),
    ]);
    let config = write_context_window_config(root.path(), &server.base_url, 272_000);
    let output = run_chat(
        root.path(),
        &config,
        "/host context {\"text\":\"Current instructions\"}\n/paste --auto-context\nTask one.\n/end\n/paste --auto-context\nTask two.\n/end\n/exit\n",
        &[
            "--agent",
            agent.to_str().unwrap(),
            "--output-format",
            "jsonl",
        ],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    let first = f2a_request_body(&server.requests, "first");
    assert!(first.to_string().contains("Task one."));
    assert!(!first.to_string().contains("TASK_CONTEXT_CANDIDATES_V1"));
    let selector = f2a_request_body(&server.requests, "selection with history");
    assert!(selector.to_string().contains("TASK_CONTEXT_CANDIDATES_V1"));
    f2a_request_body(&server.requests, "second");
    server.join();
    let rows = records(&output.stdout);
    let samples = rows
        .iter()
        .filter(|r| r["type"] == "sample" && r["state"] == "completed")
        .collect::<Vec<_>>();
    assert_eq!(samples.len(), 3);
    assert_eq!(samples[1]["role"], "task selection");
    assert!(samples.iter().all(|s| s["audit_id"].is_string()));
    let usage: Vec<_> = rows.iter().filter(|r| r["type"] == "usage").collect();
    assert_eq!(usage.len(), 1, "only the selector returned usage");
    assert_eq!(usage[0]["audit_id"], samples[1]["audit_id"]);
    let id = session_id(root.path());
    let resumed = run_chat(
        root.path(),
        &config,
        "/exit\n",
        &["--resume", &id, "--output-format", "jsonl"],
    );
    assert!(
        resumed.status.success(),
        "{}",
        String::from_utf8_lossy(&resumed.stdout)
    );
}

#[test]
fn automatic_chat_preserves_current_image_and_replay_with_separate_selector_effort() {
    let root = TemporaryDirectory::new("host-auto-image");
    initialize_project(root.path());
    let agent = definition(root.path(), None);
    fs::write(root.path().join("screen.png"), png_bytes(4, 4)).unwrap();
    let server = spawn_scripted_responses_server(vec![ScriptedResponse::Response(
        200,
        text_response("IMAGE RECEIVED", "image"),
    )]);
    let config = write_direct_config(root.path(), &server.base_url);
    fs::write(
        &config,
        format!(
            "{}\n[runtime]\ntask_selection_reasoning_effort = \"medium\"\n",
            fs::read_to_string(&config).unwrap()
        ),
    )
    .unwrap();
    let output = run_chat(
        root.path(),
        &config,
        "/host context {\"text\":\"Describe the recorded input\"}\n/image screen.png\n/paste --auto-context\nRead this.\n/end\n/exit\n",
        &[
            "--agent",
            agent.to_str().unwrap(),
            "--output-format",
            "jsonl",
        ],
    );
    assert!(
        output.status.success(),
        "{} {}",
        String::from_utf8_lossy(&output.stderr),
        String::from_utf8_lossy(&output.stdout)
    );
    let wire = f2a_request_body(&server.requests, "direct image");
    assert!(wire.to_string().contains("input_image"));
    assert_ne!(wire["reasoning"]["effort"], "medium");
    assert!(server.requests.try_recv().is_err());
    server.join();
    let id = session_id(root.path());
    let resumed = run_chat(
        root.path(),
        &config,
        "/exit\n",
        &["--resume", &id, "--output-format", "jsonl"],
    );
    assert!(
        resumed.status.success(),
        "{} {}",
        String::from_utf8_lossy(&resumed.stderr),
        String::from_utf8_lossy(&resumed.stdout)
    );
}

#[test]
fn host_context_reused_text_keeps_the_current_event_provenance() {
    let root = TemporaryDirectory::new("host-context-a-b-a");
    initialize_project(root.path());
    let agent = definition(root.path(), None);
    let server = spawn_scripted_responses_server(vec![
        ScriptedResponse::InitialSelection,
        ScriptedResponse::Response(200, text_response("A1", "a1")),
        ScriptedResponse::NewSelection,
        ScriptedResponse::Response(200, text_response("B", "b")),
        ScriptedResponse::NewSelection,
        ScriptedResponse::Response(200, text_response("A2", "a2")),
    ]);
    let config = write_context_window_config(root.path(), &server.base_url, 272_000);
    let output = run_chat(
        root.path(),
        &config,
        "/host context {\"text\":\"HOST_A\"}\nTask one.\n/host context {\"text\":\"HOST_B\"}\nTask two.\n/host context {\"text\":\"HOST_A\"}\nTask three.\n/exit\n",
        &[
            "--agent",
            agent.to_str().unwrap(),
            "--output-format",
            "jsonl",
        ],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    for _ in 0..6 {
        f2a_request_body(&server.requests, "host A B A");
    }
    server.join();
    let id = session_id(root.path());
    let durable = session_events(root.path(), &id);
    let host_ids: Vec<Value> = durable
        .iter()
        .filter(|event| event["event_type"] == "session.host_context_applied")
        .map(|event| event["event_id"].clone())
        .collect();
    assert_eq!(host_ids.len(), 3);
    assert_ne!(host_ids[0], host_ids[2]);
    let audit_ids: Vec<Value> = durable
        .iter()
        .filter(|event| event["event_type"] == "session.request_audit_recorded")
        .flat_map(|event| {
            event["payload"]["full_context_delivery_map"]["instruction_spans"]
                .as_array()
                .into_iter()
                .flatten()
        })
        .filter(|span| {
            span["fragment_id"]
                .as_str()
                .is_some_and(|id| id.starts_with("prompt:host:1:"))
        })
        .map(|span| span["provenance"]["references"]["source_event_refs"][0].clone())
        .collect();
    assert_eq!(audit_ids, host_ids);
    let shown = Command::new(env!("CARGO_BIN_EXE_echidna"))
        .current_dir(root.path())
        .args(["session", "show", &id])
        .output()
        .unwrap();
    assert!(
        shown.status.success(),
        "{}",
        String::from_utf8_lossy(&shown.stderr)
    );
}

#[test]
fn host_context_replays_first_and_changed_turns() {
    for changed in [false, true] {
        let root = TemporaryDirectory::new("host-context-audit-step");
        initialize_project(root.path());
        let agent = definition(root.path(), None);
        let mut responses = vec![
            ScriptedResponse::InitialSelection,
            ScriptedResponse::Response(200, text_response("First.", "first")),
        ];
        if changed {
            responses.push(ScriptedResponse::ContinueSelection { usage: None });
            responses.push(ScriptedResponse::Response(
                200,
                text_response("Second.", "second"),
            ));
        }
        let server = spawn_scripted_responses_server(responses);
        let config = write_context_window_config(root.path(), &server.base_url, 272_000);
        let commands = if changed {
            "/host context {\"text\":\"HOST A\"}\nInitial task.\n/host context {\"text\":\"HOST B\"}\nContinue task.\n/exit\n"
        } else {
            "/host context {\"text\":\"HOST A\"}\nInitial task.\n/exit\n"
        };
        let output = run_chat(
            root.path(),
            &config,
            commands,
            &["--agent", agent.to_str().unwrap()],
        );
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        for _ in 0..if changed { 4 } else { 2 } {
            f2a_request_body(&server.requests, "host audit stage");
        }
        server.join();
        let shown = Command::new(env!("CARGO_BIN_EXE_echidna"))
            .current_dir(root.path())
            .args(["session", "show", &session_id(root.path())])
            .output()
            .unwrap();
        assert!(
            shown.status.success(),
            "changed={changed}: {}",
            String::from_utf8_lossy(&shown.stderr)
        );
    }
}

#[test]
fn host_context_is_durable_once_per_change_and_replays_across_compaction() {
    let root = TemporaryDirectory::new("host-context-replay");
    initialize_project(root.path());
    let agent = definition(root.path(), None);
    let server = spawn_scripted_responses_server(vec![
        ScriptedResponse::InitialSelection,
        ScriptedResponse::Response(200, text_response("FIRST ANSWER", "first")),
        ScriptedResponse::ContinueSelection { usage: None },
        ScriptedResponse::Response(
            200,
            text_response(
                &format!("SECOND ANSWER {}", "continued detail ".repeat(3000)),
                "second",
            ),
        ),
        ScriptedResponse::Response(
            200,
            compaction_summary_response("Synthetic task summary.", "summary"),
        ),
        ScriptedResponse::NewSelection,
        ScriptedResponse::Response(200, text_response("AFTER COMPACTION", "after")),
    ]);
    let config = write_context_window_config(root.path(), &server.base_url, 272_000);
    let initial_base_url = server.base_url.clone();
    let input = concat!(
        "/agent\n",
        "/host context {\"text\":\"HOST_GUIDE_ALPHA\"}\n",
        "/host context {\"text\":\"HOST_GUIDE_ALPHA\"}\n",
        "First synthetic task.\n",
        "/host context {\"text\":\"HOST_GUIDE_BETA\"}\n",
        "Continue the synthetic task.\n",
        "/compact\n",
        "Continue after compaction.\n",
        "/host context {\"text\":\"HOST_GUIDE_GAMMA\"}\n",
        "/exit\n"
    );
    let output = run_chat(
        root.path(),
        &config,
        input,
        &[
            "--agent",
            agent.to_str().unwrap(),
            "--output-format",
            "jsonl",
        ],
    );
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("Compaction revision"),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    let wires: Vec<Value> = (0..7)
        .map(|_| f2a_request_body(&server.requests, "host replay"))
        .collect();
    assert!(server.requests.try_recv().is_err());
    server.join();
    assert!(wires[1].to_string().contains("HOST_GUIDE_ALPHA"));
    assert!(!wires[1].to_string().contains("HOST_GUIDE_BETA"));
    assert!(wires[3].to_string().contains("HOST_GUIDE_BETA"));
    assert!(wires[6].to_string().contains("HOST_GUIDE_BETA"));
    let events = records(&output.stdout);
    let binding = events
        .iter()
        .filter(|row| row["type"] == "message")
        .find_map(|row| serde_json::from_str::<Value>(row["text"].as_str().unwrap()).ok())
        .unwrap();
    assert_eq!(binding["host_context"], true);
    let acknowledgements: Vec<_> = events
        .iter()
        .filter(|row| row["type"] == "host_context")
        .collect();
    assert_eq!(acknowledgements.len(), 4);
    assert!(
        acknowledgements
            .iter()
            .all(|row| row["status"] == "applied")
    );
    assert_eq!(
        acknowledgements[0]["revision"],
        acknowledgements[1]["revision"]
    );
    assert_ne!(
        acknowledgements[1]["revision"],
        acknowledgements[2]["revision"]
    );
    let id = session_id(root.path());
    let durable = session_events(root.path(), &id);
    assert_eq!(
        durable
            .iter()
            .filter(|event| event["event_type"] == "session.host_context_applied")
            .count(),
        3
    );
    let exported = Command::new(env!("CARGO_BIN_EXE_echidna"))
        .current_dir(root.path())
        .args(["session", "export", "--format", "json", &id])
        .output()
        .unwrap();
    assert!(exported.status.success());
    let export: Value = serde_json::from_slice(&exported.stdout).unwrap();
    let transcript = export["transcript"].to_string();
    assert!(transcript.contains("First synthetic task."));
    assert!(!transcript.contains("HOST_GUIDE_ALPHA") && !transcript.contains("HOST_GUIDE_BETA"));
    let resumed_server = spawn_scripted_responses_server(vec![
        ScriptedResponse::NewSelection,
        ScriptedResponse::Response(200, text_response("RESUMED ANSWER", "resumed")),
    ]);
    fs::write(
        &config,
        fs::read_to_string(&config)
            .unwrap()
            .replace(&initial_base_url, &resumed_server.base_url),
    )
    .unwrap();
    let resumed = run_chat(
        root.path(),
        &config,
        "New task after resume.\n/exit\n",
        &["--resume", &id, "--output-format", "jsonl"],
    );
    assert!(
        resumed.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&resumed.stdout),
        String::from_utf8_lossy(&resumed.stderr)
    );
    f2a_request_body(&resumed_server.requests, "host resumed selection");
    let resumed_primary = f2a_request_body(&resumed_server.requests, "host resumed primary");
    assert!(resumed_primary.to_string().contains("HOST_GUIDE_GAMMA"));
    resumed_server.join();
    let shown = Command::new(env!("CARGO_BIN_EXE_echidna"))
        .current_dir(root.path())
        .args(["session", "show", &id])
        .output()
        .unwrap();
    assert!(
        shown.status.success(),
        "{}",
        String::from_utf8_lossy(&shown.stderr)
    );
}

#[test]
fn host_context_rejects_invalid_and_preserves_queued_image() {
    let root = TemporaryDirectory::new("host-context-rejections");
    initialize_project(root.path());
    let agent = definition(root.path(), None);
    fs::write(root.path().join("screen.png"), png_bytes(4, 4)).unwrap();
    let server = spawn_scripted_responses_server(vec![
        ScriptedResponse::InitialSelection,
        ScriptedResponse::Response(200, text_response("IMAGE RECEIVED", "image")),
    ]);
    let config = write_direct_config(root.path(), &server.base_url);
    let output = run_chat(
        root.path(),
        &config,
        "/host context {}\n/host context {\"text\":\"ONE\"}\n/image screen.png\n/host context {\"text\":\"TWO\"}\nDescribe this image.\n/exit\n",
        &[
            "--agent",
            agent.to_str().unwrap(),
            "--output-format",
            "jsonl",
        ],
    );
    assert!(output.status.success());
    let events = records(&output.stdout);
    let acks: Vec<_> = events
        .iter()
        .filter(|row| row["type"] == "host_context")
        .collect();
    assert_eq!(
        acks.iter()
            .map(|row| row["status"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["rejected", "applied", "applied"]
    );
    f2a_request_body(&server.requests, "image selection");
    let primary = f2a_request_body(&server.requests, "image primary");
    assert!(primary.to_string().contains("TWO"));
    assert!(primary.to_string().contains("input_image"));
    assert!(server.requests.try_recv().is_err());
    server.join();
    let durable = session_events(root.path(), &session_id(root.path()));
    assert_eq!(
        durable
            .iter()
            .filter(|event| event["event_type"] == "session.host_context_applied")
            .count(),
        2
    );
}

#[test]
#[cfg(unix)]
fn host_context_cancelled_turn_accepts_only_unchanged_context() {
    for initial_selection in [false, true] {
        let root = TemporaryDirectory::new("host-context-cancelled");
        initialize_project(root.path());
        let server = spawn_pending_responses_server(initial_selection);
        let config = write_config(root.path(), &server.base_url);
        let mut child = Command::new(env!("CARGO_BIN_EXE_echidna"))
            .current_dir(root.path())
            .args([
                "chat",
                "--config",
                config.to_str().unwrap(),
                "--output-format",
                "jsonl",
            ])
            .env("CYBER_AGENT_PRIMARY_API_KEY", "loopback-primary-secret")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        stdin
            .write_all(b"/host context {\"text\":\"HOST_A\"}\ncancel task\n")
            .unwrap();
        for _ in 0..if initial_selection { 2 } else { 1 } {
            server.requests.recv_timeout(F2A_WAIT).unwrap();
        }
        assert!(
            Command::new("/bin/kill")
                .args(["-INT", &child.id().to_string()])
                .status()
                .unwrap()
                .success()
        );
        let replacement = json!({"text":"HOST_A","knowledge":{"cards":[
            {"id":"Q-222222222222222222222222","content":"A different question"}
        ],"sources":[]}});
        writeln!(stdin, "/host context {replacement}\n/host context {{\"text\":\"HOST_A\"}}\n/host context {{\"text\":\"HOST_B\"}}\n/exit").unwrap();
        drop(stdin);
        let output =
            wait_child_before_deadline(child, "cancelled host context", Duration::from_secs(30));
        server.join();
        assert!(output.status.success());
        let events = records(&output.stdout);
        assert!(
            events
                .iter()
                .any(|row| row["type"] == "turn" && row["state"] == "cancelled")
        );
        let statuses: Vec<_> = events
            .iter()
            .filter(|row| row["type"] == "host_context")
            .map(|row| row["status"].as_str().unwrap())
            .collect();
        assert_eq!(statuses, ["applied", "applied", "applied", "rejected"]);
        assert_eq!(
            session_events(root.path(), &session_id(root.path()))
                .iter()
                .filter(|event| event["event_type"] == "session.host_context_applied")
                .count(),
            1
        );
    }
}

#[test]
fn host_context_stop_requires_resume_and_preserves_context_after_recovery() {
    let root = TemporaryDirectory::new("host-context-stopped");
    initialize_project(root.path());
    let body = [json!({"type":"response.output_text.delta","output_index":0,"content_index":0,"delta":"draft"}), json!({"type":"response.output_text.done","output_index":0,"content_index":0,"text":"conflict"}), json!({"type":"response.completed","response":{"id":"unaccepted"}})].iter().map(|event| format!("data: {event}\n\n")).collect();
    let server = spawn_scripted_responses_server(vec![
        ScriptedResponse::InitialSelection,
        ScriptedResponse::Response(200, body),
    ]);
    let config = write_config(root.path(), &server.base_url);
    let output = run_chat(
        root.path(),
        &config,
        "/host context {\"text\":\"HOST_A\"}\ntask\n/host context {\"text\":\"HOST_A\"}\n/resume\n/host context {\"text\":\"HOST_A\"}\n/exit\n",
        &["--output-format", "jsonl"],
    );
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    server.join();
    let events = records(&output.stdout);
    let statuses: Vec<_> = events
        .iter()
        .filter(|row| row["type"] == "host_context")
        .map(|row| row["status"].as_str().unwrap())
        .collect();
    assert_eq!(statuses, ["applied", "rejected", "applied"]);
    assert!(
        !events
            .iter()
            .any(|row| row["type"] == "resume_history_start")
    );
    let durable = session_events(root.path(), &session_id(root.path()));
    assert_eq!(
        durable
            .iter()
            .filter(|event| event["event_type"] == "session.host_context_applied")
            .count(),
        1
    );
    assert_eq!(
        durable
            .iter()
            .filter(|event| event["event_type"] == "session.resumed")
            .count(),
        1
    );
}

#[test]
fn host_context_survives_agent_reload() {
    let root = TemporaryDirectory::new("host-context-agent-reload");
    initialize_project(root.path());
    let agent = definition(root.path(), None);
    let server = spawn_scripted_responses_server(vec![
        ScriptedResponse::InitialSelection,
        ScriptedResponse::Response(200, text_response("DONE", "answer")),
    ]);
    let config = write_context_window_config(root.path(), &server.base_url, 272_000);
    let output = run_chat(
        root.path(),
        &config,
        "/host context {\"text\":\"PERSISTENT_HOST\"}\n/agent reload\nNew task after reload.\n/exit\n",
        &[
            "--agent",
            agent.to_str().unwrap(),
            "--output-format",
            "jsonl",
        ],
    );
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    f2a_request_body(&server.requests, "host reload selection");
    assert!(
        f2a_request_body(&server.requests, "host reload primary")
            .to_string()
            .contains("PERSISTENT_HOST")
    );
    server.join();
    let id = session_id(root.path());
    let shown = Command::new(env!("CARGO_BIN_EXE_echidna"))
        .current_dir(root.path())
        .args(["session", "show", &id])
        .output()
        .unwrap();
    assert!(
        shown.status.success(),
        "{}",
        String::from_utf8_lossy(&shown.stderr)
    );
}

#[test]
fn shared_knowledge_is_selected_as_data_and_the_host_alone_grants_source_reads() {
    let root = TemporaryDirectory::new("shared-knowledge");
    initialize_project(root.path());
    let agent = definition(root.path(), None);
    let key = "knowledge:E-111111111111111111111111";
    let card = "K-222222222222222222222222";
    let read = |id| {
        ScriptedResponse::Response(
            200,
            m4_long_flow_tool_response(
                id,
                "context_read",
                json!({"operation":"read","reference":key,"max_bytes":512}),
                id,
            ),
        )
    };
    let server = spawn_scripted_responses_server(vec![
        ScriptedResponse::InitialSelection,
        read("read-current"),
        ScriptedResponse::Response(200, text_response("SOURCE-READ", "first-result")),
        ScriptedResponse::ContinueSelection { usage: None },
        read("read-revoked"),
        ScriptedResponse::Response(
            200,
            text_response("SOURCE-NO-LONGER-GRANTED", "second-result"),
        ),
        ScriptedResponse::ContinueSelection { usage: None },
        read("read-restored"),
        ScriptedResponse::Response(200, text_response("SOURCE-AGAIN", "third-result")),
    ]);
    let config = write_context_window_config(root.path(), &server.base_url, 272_000);
    let grant = json!({"text":"HOST-ONE","knowledge":{"cards":[{"id":card,"content":format!("Verified SDK timeout. Evidence: {key}")}],
        "sources":[{"id":&key[10..],"content":"ONLY-IN-ORIGINAL: timeout 4000ms"}]}});
    let invalid = json!({"text":"HOST-REJECTED","knowledge":{"cards":[{"id":card,"content":"one"},{"id":card,"content":"duplicate"}],"sources":[]}});
    let output = run_chat(
        root.path(),
        &config,
        &format!(
            "/host context {invalid}\n/host context {grant}\n/paste --auto-context\nCheck the SDK timeout\n/end\n/tmp/source.py reconsider from the goal\n/host context {grant}\nReview the original again\n/exit\n"
        ),
        &[
            "--agent",
            agent.to_str().unwrap(),
            "--output-format",
            "jsonl",
        ],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let replies: Vec<_> = records(&output.stdout)
        .into_iter()
        .filter(|row| row["type"] == "host_context")
        .map(|row| row["status"].clone())
        .collect();
    assert_eq!(replies, ["rejected", "applied", "applied"]);
    let wires: Vec<_> = (0..9)
        .map(|_| f2a_request_body(&server.requests, "shared knowledge"))
        .collect();
    assert!(server.requests.try_recv().is_err());
    server.join();
    let candidates = super::task_context::selector_candidates(&wires[0]);
    let row = candidates["context"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["ref"].as_str().unwrap().starts_with("knowledge:"))
        .unwrap();
    assert_eq!(row["source_authority"], "derived_non_evidence");
    assert!(row["excerpt"].as_str().unwrap().contains(key));
    assert!(!wires[0].to_string().contains("ONLY-IN-ORIGINAL"));
    assert!(wires[1].to_string().contains("shared_knowledge"));
    assert!(!wires[1].to_string().contains("ONLY-IN-ORIGINAL"));
    assert!(wires[2].to_string().contains("ONLY-IN-ORIGINAL"));
    assert!(!wires[3].to_string().contains("ONLY-IN-ORIGINAL"));
    assert!(
        super::task_context::selector_candidates(&wires[3])["context"]
            .as_array()
            .unwrap()
            .iter()
            .all(|item| !item["ref"].as_str().unwrap().starts_with("knowledge:"))
    );
    assert!(!wires[4].to_string().contains("Verified SDK timeout"));
    assert!(wires[5].to_string().contains("not_found"));
    for wire in &wires[3..8] {
        assert!(!wire.to_string().contains("ONLY-IN-ORIGINAL"));
        assert!(!wire.to_string().contains("read-current"));
    }
    assert!(wires[8].to_string().contains("ONLY-IN-ORIGINAL"));
    let id = session_id(root.path());
    let events = session_events(root.path(), &id);
    let hosts: Vec<_> = events
        .iter()
        .filter(|e| e["event_type"] == "session.host_context_applied")
        .collect();
    assert_eq!(hosts.len(), 1);
    assert!(!hosts[0].to_string().contains("timeout"));
    let session = reduced_session(&Project::discover(root.path()).unwrap(), &id);
    assert_audits_reconstruct(root.path(), &session);
    let resumed = run_chat(root.path(), &config, "/exit\n", &["--resume", "latest"]);
    assert!(
        resumed.status.success(),
        "{}",
        String::from_utf8_lossy(&resumed.stderr)
    );
}

#[test]
fn evidence_card_and_original_resolve_their_own_pinned_revisions() {
    let root = TemporaryDirectory::new("knowledge-source-revisions");
    initialize_project(root.path());
    let agent = definition(root.path(), None);
    let id = "E-222222222222222222222222";
    let card = "Retained reference";
    let source = "Reference text from the retained file";
    let grant = json!({"text":"HOST-REVISIONS","knowledge":{
        "cards":[{"id":id,"content":card}], "sources":[{"id":id,"content":source}]}});
    let read = |call, content: &str| {
        let revision = blake3::hash(content.as_bytes()).to_hex();
        ScriptedResponse::Response(
            200,
            m4_long_flow_tool_response(
                call,
                "context_read",
                json!({"operation":"read","reference":format!("knowledge:{id}:{revision}"),"max_bytes":512}),
                call,
            ),
        )
    };
    let server = spawn_scripted_responses_server(vec![
        ScriptedResponse::InitialSelection,
        read("read-source", source),
        read("read-card", card),
        read("read-other", "unavailable revision"),
        ScriptedResponse::Response(200, text_response("Checked", "checked-revisions")),
    ]);
    let config = write_context_window_config(root.path(), &server.base_url, 272_000);
    let output = run_chat(
        root.path(),
        &config,
        &format!("/host context {grant}\nVerify the source\n/exit\n"),
        &["--agent", agent.to_str().unwrap()],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let wires: Vec<_> = (0..5)
        .map(|_| f2a_request_body(&server.requests, "knowledge revision"))
        .collect();
    server.join();
    for (wire, expected) in wires[2..].iter().zip([source, card, "stale"]) {
        let reply = wire["input"]
            .as_array()
            .unwrap()
            .iter()
            .rev()
            .find(|row| row["type"] == "function_call_output")
            .unwrap();
        assert!(
            reply["output"].as_str().unwrap().contains(expected),
            "{reply}"
        );
    }
}

#[test]
fn local_continuation_uses_current_project_cards_without_a_selector_or_an_old_grant() {
    let root = TemporaryDirectory::new("knowledge-local");
    initialize_project(root.path());
    let agent = definition(root.path(), None);
    let server = spawn_scripted_responses_server(vec![
        ScriptedResponse::Response(
            200,
            m4_long_flow_tool_response(
                "local-source",
                "context_read",
                json!({"operation":"read","reference":"knowledge:E-ffffffffffffffffffffffff","max_bytes":512}),
                "local-read",
            ),
        ),
        ScriptedResponse::Response(200, text_response("Read question", "local-q")),
        ScriptedResponse::Response(200, text_response("New route", "local-a")),
    ]);
    let config = write_context_window_config(root.path(), &server.base_url, 272_000);
    fs::write(
        &config,
        format!(
            "{}\n[runtime]\ntask_selection = false\n",
            fs::read_to_string(&config).unwrap()
        ),
    )
    .unwrap();
    let grant = json!({"text":"HOST-LOCAL","knowledge":{"cards":[{"id":"Q-ffffffffffffffffffffffff","content":"OPEN-QUESTION-317 · knowledge:E-ffffffffffffffffffffffff"}],
        "sources":[{"id":"E-ffffffffffffffffffffffff","content":"LOCAL-EXCERPT-317"}]}});
    let output = run_chat(
        root.path(),
        &config,
        &format!(
            "/host context {grant}\nWork on the question\n/host context {{\"text\":\"HOST-LOCAL\"}}\nContinue independently\n/exit\n"
        ),
        &["--agent", agent.to_str().unwrap()],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let first = f2a_request_body(&server.requests, "local knowledge");
    let read = f2a_request_body(&server.requests, "current local excerpt");
    let next = f2a_request_body(&server.requests, "changed knowledge");
    server.join();
    assert!(first.to_string().contains("OPEN-QUESTION-317"));
    assert!(read.to_string().contains("LOCAL-EXCERPT-317"));
    assert!(!next.to_string().contains("LOCAL-EXCERPT-317"));
    assert!(!next.to_string().contains("OPEN-QUESTION-317"));
    let events = session_events(root.path(), &session_id(root.path()));
    assert_eq!(
        events
            .iter()
            .filter(|e| e["event_type"] == "session.task_selection_sample_recorded")
            .count(),
        0
    );
    let resumed = run_chat(root.path(), &config, "/exit\n", &["--resume", "latest"]);
    assert!(
        resumed.status.success(),
        "{}",
        String::from_utf8_lossy(&resumed.stderr)
    );
}
