use super::task_context::{ScriptedResponse, definition, spawn_scripted_responses_server};
use super::*;

fn records(bytes: &[u8]) -> Vec<Value> {
    String::from_utf8_lossy(bytes)
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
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
        stdin.write_all(b"/host context {\"text\":\"HOST_A\"}\n/host context {\"text\":\"HOST_B\"}\n/exit\n").unwrap();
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
        assert_eq!(statuses, ["applied", "applied", "rejected"]);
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
