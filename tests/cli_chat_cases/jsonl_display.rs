use super::task_context::{
    ScriptedResponse::{CloseBeforeHeaders, InitialSelection, Response, TruncatedResponse},
    selector_candidates, spawn_scripted_responses_server,
};
use super::*;

#[cfg(unix)]
#[test]
fn jsonl_chat_allows_independent_sessions_and_keeps_one_driver_per_stream() {
    let root = TemporaryDirectory::new("jsonl-background");
    initialize_project(root.path());
    let config = write_config(root.path(), "http://127.0.0.1:1/v1");
    let args = ["--output-format", "jsonl"];
    let first = waiting_driver(root.path(), &config, &args);
    let id = session_id(root.path());
    let before = session_events(root.path(), &id);
    let second = waiting_driver(root.path(), &config, &args);
    assert_eq!(session_ids(root.path()).len(), 2);
    let resume = ["--output-format", "jsonl", "--resume", id.as_str()];
    let duplicate = run_chat(root.path(), &config, "/exit\n", &resume);
    assert!(!duplicate.status.success());
    let error = format!(
        "{}{}",
        String::from_utf8_lossy(&duplicate.stderr),
        String::from_utf8_lossy(&duplicate.stdout)
    );
    assert!(error.contains("active driver"), "{error}");
    assert_eq!(session_events(root.path(), &id), before);
    assert!(
        !run_chat(root.path(), &config, "/exit\n", &[])
            .status
            .success()
    );
    first.exit();
    let after = run_chat(root.path(), &config, "/resume\n/exit\n", &resume);
    assert!(
        after.status.success(),
        "{}",
        String::from_utf8_lossy(&after.stderr)
    );
    second.exit();
}

#[test]
fn session_release_preserves_the_same_initial_facts_as_exit() {
    let mut event_types = Vec::new();
    for command in ["/exit\n", "/session release\n"] {
        let root = TemporaryDirectory::new("session-release-baseline");
        initialize_project(root.path());
        let server = spawn_f2a_pending_vision_server();
        let config = write_config(root.path(), &server.base_url);
        let output = run_chat(root.path(), &config, command, &["--output-format", "jsonl"]);
        assert!(output.status.success());
        assert!(server.shutdown().is_empty());
        let records = records(&output.stdout);
        if command.starts_with("/session release") {
            let releases: Vec<_> = records
                .iter()
                .filter(|event| event["type"] == "session_release")
                .collect();
            assert_eq!(releases.len(), 1);
            assert_eq!(releases[0]["status"], "released");
            assert_eq!(releases[0]["session_id"], session_id(root.path()));
        }
        event_types.push(
            session_events(root.path(), &session_id(root.path()))
                .iter()
                .map(|event| event["event_type"].clone())
                .collect::<Vec<_>>(),
        );
    }
    assert_eq!(event_types[0], event_types[1]);
}

#[test]
fn session_release_rejects_queued_image_then_releases_without_sampling() {
    let root = TemporaryDirectory::new("session-release-image");
    initialize_project(root.path());
    let agent = super::task_context::definition(root.path(), None);
    fs::write(root.path().join("screen.png"), png_bytes(4, 4)).unwrap();
    let server = spawn_f2a_pending_vision_server();
    let config = write_config(root.path(), &server.base_url);
    let output = run_chat(
        root.path(),
        &config,
        "/agent\n/image screen.png\n/session release\n/image cancel\n/session release\n",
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
    assert!(server.shutdown().is_empty());
    let events = records(&output.stdout);
    let binding = events
        .iter()
        .filter(|event| event["type"] == "message")
        .find_map(|event| serde_json::from_str::<Value>(event["text"].as_str().unwrap()).ok())
        .unwrap();
    assert_eq!(binding["session_release"], true);
    assert_eq!(binding["session_id"], session_id(root.path()));
    let releases: Vec<_> = events
        .iter()
        .filter(|event| event["type"] == "session_release")
        .collect();
    assert_eq!(releases.len(), 2, "{events:#?}");
    assert_eq!(releases[0]["status"], "rejected");
    assert!(
        releases[0]["message"]
            .as_str()
            .unwrap()
            .contains("queued media")
    );
    assert_eq!(releases[1]["status"], "released");
    assert_eq!(releases[1]["session_id"], session_id(root.path()));
    let index = events
        .iter()
        .position(|event| event == releases[0])
        .unwrap();
    assert_eq!(events[index + 1]["type"], "input");
    assert_eq!(events[index + 1]["mode"], "task");
    assert!(
        !session_events(root.path(), &session_id(root.path()))
            .iter()
            .any(|event| event["event_type"] == "session.request_audit_recorded")
    );
}

#[test]
fn queued_audio_explains_cancellation_for_idle_commands() {
    let root = TemporaryDirectory::new("jsonl-audio-queue");
    initialize_project(root.path());
    fs::write(root.path().join("audio.wav"), b"RIFF\x04\x00\x00\x00WAVE").unwrap();
    let server = spawn_f2a_pending_vision_server();
    let config = write_config(root.path(), &server.base_url);
    let encoded = fs::read_to_string(&config).unwrap().replacen(
        "[capability_mappings.text-v1]",
        "[capability_mappings.text-v1]\naudio_transcription = true",
        1,
    );
    fs::write(
        &config,
        format!(
            "{encoded}\n[agent_profiles.default.media]\ntranscription_provider = \"primary\"\n"
        ),
    )
    .unwrap();
    let output = run_chat(
        root.path(),
        &config,
        &format!(
            "/audio audio.wav\n/session release\n/model reload {}\n/agent reload\n/audio cancel\n/session release\n",
            config.display()
        ),
        &["--output-format", "jsonl"],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(server.shutdown().is_empty());
    let events = records(&output.stdout);
    let release = events
        .iter()
        .filter(|event| event["type"] == "session_release")
        .collect::<Vec<_>>();
    assert_eq!(release.len(), 2);
    assert_eq!(release[0]["status"], "rejected");
    assert_eq!(release[1]["status"], "released");
    let reload = events
        .iter()
        .find(|event| event["type"] == "model_reload")
        .unwrap();
    assert_eq!(reload["status"], "rejected");
    for event in [release[0], reload] {
        let message = event["message"].as_str().unwrap();
        assert!(message.contains("queued media") && message.contains("/audio cancel"));
    }
    assert!(events.iter().any(|event| event["type"] == "message"
        && event["text"].as_str().is_some_and(|text| {
            text.contains("Agent changes require no queued media") && text.contains("/audio cancel")
        })));
}

#[test]
fn session_release_rejects_stopped_turn() {
    let root = TemporaryDirectory::new("session-release-stopped");
    initialize_project(root.path());
    let body = [json!({"type":"response.output_text.delta","output_index":0,"content_index":0,"delta":"draft"}), json!({"type":"response.output_text.done","output_index":0,"content_index":0,"text":"conflict"}), json!({"type":"response.completed","response":{"id":"unaccepted"}})].iter().map(|event| format!("data: {event}\n\n")).collect();
    let server = spawn_scripted_responses_server(vec![InitialSelection, Response(200, body)]);
    let config = write_config(root.path(), &server.base_url);
    let output = run_chat(
        root.path(),
        &config,
        "FIRST_TASK\n/session release\n/exit\n",
        &["--output-format", "jsonl"],
    );
    server.join();
    assert!(!output.status.success());
    let events = records(&output.stdout);
    let index = events
        .iter()
        .position(|event| event["type"] == "session_release")
        .unwrap();
    assert_eq!(events[index]["status"], "rejected");
    assert_eq!(events[index]["session_id"], session_id(root.path()));
    assert_eq!(events[index + 1]["type"], "input");
    assert_eq!(events[index + 1]["recovery"], "resume");
}

#[test]
fn task_prompts_distinguish_resume_from_context_recovery() {
    let root = TemporaryDirectory::new("jsonl-capacity");
    initialize_project(root.path());
    let server = spawn_scripted_responses_server(vec![
        InitialSelection,
        Response(
            400,
            r#"{"error":{"code":"context_length_exceeded","message":"too long"}}"#.to_owned(),
        ),
    ]);
    let config = write_context_window_config(root.path(), &server.base_url, 272_000);
    let output = run_chat(
        root.path(),
        &config,
        "Review the document.\n/resume\n/context\n/exit\n",
        &["--output-format", "jsonl"],
    );
    server.join();
    assert!(!output.status.success());
    let events = records(&output.stdout);
    let prompts = events
        .iter()
        .filter(|event| event["type"] == "input" && event["mode"] == "task")
        .map(|event| event.get("recovery").and_then(Value::as_str))
        .collect::<Vec<_>>();
    assert_eq!(
        prompts,
        [None, Some("resume"), Some("context"), Some("context")]
    );
    assert_eq!(events.iter().filter(|e| e["type"] == "error").count(), 1);
    assert!(output.stderr.is_empty());
}

#[test]
#[cfg(unix)]
fn session_release_rejects_cancelled_turn() {
    for initial_selection in [false, true] {
        let root = TemporaryDirectory::new("session-release-cancelled");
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
        stdin.write_all(b"cancel this task\n").unwrap();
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
        stdin.write_all(b"/session release\n/exit\n").unwrap();
        drop(stdin);
        let output =
            wait_child_before_deadline(child, "cancelled release", Duration::from_secs(30));
        server.join();
        assert!(output.status.success());
        let events = records(&output.stdout);
        assert!(
            events
                .iter()
                .any(|event| event["type"] == "turn" && event["state"] == "cancelled")
        );
        let index = events
            .iter()
            .position(|event| event["type"] == "session_release")
            .unwrap();
        assert_eq!(events[index]["status"], "rejected");
        assert_eq!(events[index + 1]["type"], "input");
    }
}

#[test]
fn context_after_compaction_counts_the_retained_reply_before_and_after_resume() {
    let root = TemporaryDirectory::new("jsonl-retained-capacity");
    initialize_project(root.path());
    fs::write(
        root.path().join("items.csv"),
        "2026-10-21,12,north\n".repeat(1600),
    )
    .unwrap();
    let server = spawn_scripted_responses_server(vec![
        InitialSelection,
        Response(
            200,
            m4_long_flow_tool_response(
                "inspect-items",
                "read_file",
                json!({"path":"items.csv"}),
                "inspection",
            ),
        ),
        Response(
            200,
            text_response(&"Verified a batch of data. ".repeat(3000), "report"),
        ),
        Response(
            200,
            compaction_summary_response("The batch was checked.", "summary"),
        ),
    ]);
    let config = write_context_window_config(root.path(), &server.base_url, 272_000);
    let first = run_chat(
        root.path(),
        &config,
        "Read the export.\n/compact\n/context\n/exit\n",
        &["--output-format", "jsonl"],
    );
    let resumed = run_chat(
        root.path(),
        &config,
        "/context\n/exit\n",
        &["--output-format", "jsonl", "--resume", "latest"],
    );
    server.join();
    let mut readings = Vec::new();
    for output in [first, resumed] {
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
        for event in records(&output.stdout) {
            if event["type"] == "context_capacity"
                && matches!(event["phase"].as_str(), Some("compacted" | "refreshed"))
            {
                readings.push(event["report"]["needed"].as_u64().unwrap());
            }
        }
    }
    assert_eq!(readings.len(), 3);
    assert!(
        readings[0] >= 19_500,
        "the reply must be retained: {readings:?}"
    );
    assert_eq!(readings, [readings[0]; 3]);
}

#[test]
fn model_reload_budgets_the_selected_task_and_preserves_real_capacity_rejections() {
    use super::task_context::{
        ScriptedResponse::{ContinueSelection, NewSelection},
        definition,
    };
    let root = TemporaryDirectory::new("jsonl-model-reload-selected");
    initialize_project(root.path());
    let agent = definition(root.path(), None);
    let server = spawn_scripted_responses_server(vec![
        InitialSelection,
        Response(
            200,
            text_response(&"Long first result. ".repeat(8000), "first"),
        ),
        ContinueSelection { usage: None },
        Response(200, text_response("Checked the first report.", "review")),
        NewSelection,
        Response(200, text_response("Short independent result.", "second")),
    ]);
    let config = write_context_window_config(root.path(), &server.base_url, 272_000);
    let next = write_context_window_config(root.path(), &server.base_url, 32_768);
    let output = run_chat(
        root.path(),
        &config,
        &format!(
            "Write a long first report.\nReview that report.\n/model reload {0}\nStart another task.\n/model reload {0}\n/exit\n",
            next.display()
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
    let events = records(&output.stdout);
    let settled: Vec<_> = events
        .iter()
        .filter(|event| event["type"] == "context_capacity" && event["phase"] == "settled")
        .collect();
    assert_eq!(settled.len(), 3);
    for event in &settled {
        assert_eq!(event["session_id"], session_id(root.path()));
        assert_eq!(event["report"]["budget"]["context_window_tokens"], 272_000);
        assert!(!event.to_string().contains("Long first result."));
    }
    // A live selection was made before the answer. The local plan must
    // include that reply exactly once, even before any explicit Resume.
    let updates = settled[0]["report"]["components"]["turn_updates"]
        .as_u64()
        .unwrap();
    assert!((38_000..39_000).contains(&updates), "{updates}");
    assert!(settled[1]["report"]["needed"].as_u64().unwrap() > 24_576);
    assert!(settled[2]["report"]["needed"].as_u64().unwrap() < 24_576);
    let updates: Vec<_> = events
        .iter()
        .filter(|event| event["type"] == "model_reload")
        .collect();
    assert_eq!(updates.len(), 2);
    assert_eq!(updates[0]["status"], "rejected", "{updates:?}");
    assert!(
        updates[0]["message"]
            .as_str()
            .unwrap()
            .contains("input budget"),
        "{updates:?}"
    );
    assert_eq!(updates[1]["status"], "applied", "{updates:?}");
    for _ in 0..6 {
        f2a_request_body(&server.requests, "selected task reload");
    }
    server.join();
    let durable = session_events(root.path(), &session_id(root.path()));
    assert_eq!(
        durable
            .iter()
            .filter(|event| event["event_type"] == "session.provider_session_replaced")
            .count(),
        1
    );
}

#[test]
fn model_reload_preserves_session_and_uses_new_provider_epoch() {
    use super::task_context::ScriptedResponse::ContinueSelection;
    let root = TemporaryDirectory::new("jsonl-model-reload");
    initialize_project(root.path());
    let server = spawn_scripted_responses_server(vec![
        InitialSelection,
        Response(
            200,
            format!(
                "data: {}\n\n{}",
                json!({"type":"response.output_item.done","item":{"type":"reasoning","content":[{"type":"reasoning_text","text":"OLD_PROVIDER_REASONING"}]}}),
                text_response("FIRST_ANSWER", "first-answer")
            ),
        ),
        ContinueSelection { usage: None },
        Response(200, text_response("SECOND_ANSWER", "second-answer")),
    ]);
    let config = write_config(root.path(), &server.base_url);
    let next = root.path().join("next.toml");
    fs::write(
        &next,
        format!("{}\n[runtime]\nmodel_request_limit_per_turn = 3\ncompaction_reasoning_effort = \"medium\"\ntask_selection_reasoning_effort = \"low\"\n",
            fs::read_to_string(&config)
                .unwrap()
                .replace("fixture-text-model", "fixture-next-model")
                .replace("fixture-vision-model", "fixture-next-vision")
                .replace("context_window = 32768", "context_window = 272000")),
    )
    .unwrap();
    let output = run_chat(
        root.path(),
        &config,
        &format!(
            "FIRST_TASK\n/model reload {}\nContinue FIRST_TASK\n/exit\n",
            next.display()
        ),
        &["--output-format", "jsonl"],
    );
    assert!(
        output.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let events = records(&output.stdout);
    let index = events
        .iter()
        .position(|event| event["type"] == "model_reload")
        .unwrap();
    assert_eq!(events[index]["status"], "applied");
    assert_eq!(events[index]["model"], "fixture-next-model");
    assert_eq!(events[index]["vision_model"], "fixture-next-vision");
    assert_eq!(events[index]["vision_mode"], "secondary_tool");
    assert_eq!(events[index]["model_request_limit_per_turn"], 3);
    assert_eq!(events[index]["auto_compact"], true);
    assert_eq!(events[index]["compaction_reasoning_effort"], "medium");
    assert_eq!(events[index]["task_selection_reasoning_effort"], "low");
    assert_eq!(events[index]["session_id"], session_id(root.path()));
    assert_eq!(events[index + 1]["type"], "input");
    assert_eq!(events[index + 1]["mode"], "task");
    let wires = (0..4)
        .map(|_| f2a_request_body(&server.requests, "model switch"))
        .collect::<Vec<_>>();
    server.join();
    assert_eq!(wires[1]["model"], "fixture-text-model");
    assert_eq!(wires[3]["model"], "fixture-next-model");
    assert_eq!(wires[2]["reasoning"]["effort"], "low");
    assert!(wires[3]["reasoning"].is_null());
    assert!(wires[3].get("previous_response_id").is_none());
    assert!(!wires[3].to_string().contains("OLD_PROVIDER_REASONING"));
    let readback_limit = |wire: &Value| {
        wire["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == "context_read")
            .unwrap()["parameters"]["properties"]["max_bytes"]["maximum"]
            .as_u64()
            .unwrap()
    };
    assert!(readback_limit(&wires[3]) > readback_limit(&wires[1]));
    let session = session_id(root.path());
    let events = session_events(root.path(), &session);
    assert_eq!(
        events
            .iter()
            .filter(|event| event["event_type"] == "session.provider_session_replaced")
            .count(),
        1
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| event["event_type"] == "session.resumed")
            .count(),
        0
    );
    let show = Command::new(env!("CARGO_BIN_EXE_echidna"))
        .current_dir(root.path())
        .args(["session", "show", &session])
        .output()
        .unwrap();
    assert!(
        show.status.success(),
        "{}",
        String::from_utf8_lossy(&show.stderr)
    );
}

#[test]
fn media_reload_applies_selected_tools_to_external_definition_and_next_sample() {
    let root = TemporaryDirectory::new("jsonl-media-reload");
    initialize_project(root.path());
    let agent = super::task_context::definition(root.path(), None);
    let server = spawn_scripted_responses_server(vec![
        InitialSelection,
        Response(200, text_response("MEDIA_RELOAD_COMPLETE", "media-reload")),
    ]);
    let config = write_config(root.path(), &server.base_url);
    let next = root.path().join("media-next.toml");
    let text = fs::read_to_string(&config).unwrap().replacen(
        "[capability_mappings.text-v1]",
        "[capability_mappings.text-v1]\nspeech_generation = true",
        1,
    );
    fs::write(
        &next,
        format!("{text}\n[agent_profiles.default.media]\nspeech_provider = \"primary\"\n"),
    )
    .unwrap();
    let output = run_chat(
        root.path(),
        &config,
        &format!(
            "/model reload {}\nTest available speech capability.\n/exit\n",
            next.display()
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
        "stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let events = records(&output.stdout);
    let reload = events
        .iter()
        .find(|event| event["type"] == "model_reload")
        .unwrap();
    assert_eq!(reload["status"], "applied");
    assert_eq!(reload["media"]["speech_provider"], "primary");
    let _ = f2a_request_body(&server.requests, "media reload selector");
    let main = f2a_request_body(&server.requests, "media reload main");
    assert!(
        main["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool["name"] == "generate_speech")
    );
    server.join();
}

#[test]
fn model_reload_rejects_non_model_configuration_without_replacing_session() {
    let root = TemporaryDirectory::new("jsonl-model-reload-rejected");
    initialize_project(root.path());
    let config = write_config(root.path(), "http://127.0.0.1:1/v1");
    let next = root.path().join("invalid.toml");
    fs::write(
        &next,
        format!(
            "{}\n[runtime]\nauto_compact = true\nmodel_request_limit_per_turn = 4\n[runtime.context_budget]\npressure_bps = 7500\n",
            fs::read_to_string(&config).unwrap()
        ),
    )
    .unwrap();
    let output = run_chat(
        root.path(),
        &config,
        &format!("/model reload {}\n/exit\n", next.display()),
        &["--output-format", "jsonl"],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let events = records(&output.stdout);
    let index = events
        .iter()
        .position(|event| event["type"] == "model_reload")
        .unwrap();
    assert_eq!(events[index]["status"], "rejected");
    assert_eq!(events[index]["model"], "fixture-text-model");
    assert_eq!(events[index]["model_request_limit_per_turn"], 0);
    assert_eq!(events[index]["auto_compact"], true);
    assert_eq!(events[index + 1]["mode"], "task");
    let session = session_id(root.path());
    assert!(
        !session_events(root.path(), &session)
            .iter()
            .any(|event| event["event_type"] == "session.provider_session_replaced")
    );
}

#[test]
fn model_reload_does_not_resume_a_stopped_turn() {
    let root = TemporaryDirectory::new("jsonl-model-reload-stopped");
    initialize_project(root.path());
    let body = [
        json!({"type":"response.output_text.delta","output_index":0,"content_index":0,"delta":"draft"}),
        json!({"type":"response.output_text.done","output_index":0,"content_index":0,"text":"conflict"}),
        json!({"type":"response.completed","response":{"id":"unaccepted"}}),
    ].iter().map(|event| format!("data: {event}\n\n")).collect();
    let server = spawn_scripted_responses_server(vec![InitialSelection, Response(200, body)]);
    let config = write_config(root.path(), &server.base_url);
    let next = root.path().join("stopped-next.toml");
    let mcp_directory = root.path().join("stopped-mcp");
    fs::create_dir(&mcp_directory).unwrap();
    let mcp_fixture =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mcp_stdio/server.py");
    fs::write(
        &next,
        format!(
            "{}\n[runtime]\nauto_compact = true\nmodel_request_limit_per_turn = 4\n[mcp_servers.stop]\ncommand = \"python3\"\nargs = [{}, \"normal\", {}]\nprotocol_version = \"2025-11-25\"\n",
            fs::read_to_string(&config)
                .unwrap()
                .replace("fixture-text-model", "stopped-new-model"),
            json!(mcp_fixture.to_str().unwrap()), json!(mcp_directory.to_str().unwrap())
        ),
    )
    .unwrap();
    let output = run_chat(
        root.path(),
        &config,
        &format!("FIRST_TASK\n/model reload {}\n/exit\n", next.display()),
        &["--output-format", "jsonl"],
    );
    server.join();
    assert!(!output.status.success());
    let events = records(&output.stdout);
    let reload = events
        .iter()
        .find(|event| event["type"] == "model_reload")
        .unwrap();
    assert_eq!(reload["status"], "rejected");
    assert_eq!(reload["model"], "fixture-text-model");
    assert_eq!(reload["model_request_limit_per_turn"], 0);
    assert_eq!(reload["auto_compact"], true);
    assert_eq!(reload["mcp_servers"], json!([]));
    assert!(!mcp_directory.join("launch.json").exists());
    let session = session_id(root.path());
    assert!(
        !session_events(root.path(), &session)
            .iter()
            .any(
                |event| event["event_type"] == "session.provider_session_replaced"
                    || event["event_type"] == "session.resumed"
            )
    );
}

#[test]
#[cfg(unix)]
fn model_reload_rejects_cancelled_selection_and_primary_without_starting_mcp() {
    for initial_selection in [false, true] {
        let root = TemporaryDirectory::new("reload-cancelled");
        initialize_project(root.path());
        let server = spawn_pending_responses_server(initial_selection);
        let config = write_config(root.path(), &server.base_url);
        let candidate = root.path().join("cancelled-next.toml");
        let mcp_directory = root.path().join("cancelled-mcp");
        fs::create_dir(&mcp_directory).unwrap();
        let mcp_fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/mcp_stdio/server.py");
        fs::write(&candidate, format!("{}\n[runtime]\nmodel_request_limit_per_turn = 4\nauto_compact = true\n[mcp_servers.cancelled]\ncommand = \"python3\"\nargs = [{}, \"normal\", {}]\nprotocol_version = \"2025-11-25\"\n", fs::read_to_string(&config).unwrap().replace("fixture-text-model", "cancelled-next-model"), json!(mcp_fixture.to_str().unwrap()), json!(mcp_directory.to_str().unwrap()))).unwrap();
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
        stdin.write_all(b"cancel this task\n").unwrap();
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
        write!(stdin, "/model reload {}\n/exit\n", candidate.display()).unwrap();
        drop(stdin);
        let output = wait_child_before_deadline(child, "cancelled reload", Duration::from_secs(30));
        server.join();
        assert!(
            output.status.success(),
            "stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let events = records(&output.stdout);
        assert!(
            events
                .iter()
                .any(|event| event["type"] == "turn" && event["state"] == "cancelled")
        );
        let reload = events
            .iter()
            .find(|event| event["type"] == "model_reload")
            .unwrap();
        assert_eq!(reload["status"], "rejected");
        assert_eq!(reload["model"], "fixture-text-model");
        assert_eq!(reload["model_request_limit_per_turn"], 0);
        assert_eq!(reload["auto_compact"], true);
        assert_eq!(reload["mcp_servers"], json!([]));
        assert!(!mcp_directory.join("launch.json").exists());
        assert!(
            !session_events(root.path(), &session_id(root.path()))
                .iter()
                .any(|event| event["event_type"] == "session.provider_session_replaced")
        );
    }
}

#[test]
#[cfg(unix)]
fn model_reload_is_available_after_a_later_completed_turn() {
    let root = TemporaryDirectory::new("reload-after-cancelled-turn");
    initialize_project(root.path());
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let address = listener.local_addr().unwrap();
    let (sender, received) = mpsc::channel();
    let server = thread::spawn(move || {
        let mut pending = f3_context::accept_before_deadline(&listener, "cancelled selection");
        pending.set_nonblocking(false).unwrap();
        sender.send(read_http_request(&mut pending)).unwrap();
        for index in 0..2 {
            let mut socket = f3_context::accept_before_deadline(&listener, "later completed Turn");
            socket.set_nonblocking(false).unwrap();
            let request = read_http_request(&mut socket);
            let response = if index == 0 {
                task_context::initial_selection_response(
                    &request_body(&request),
                    "after-cancel-selection",
                )
            } else {
                text_response("LATER-COMPLETE", "after-cancel-answer")
            };
            f3_context::write_sse_response(&mut socket, &response);
        }
        drop(pending);
    });
    let config = write_config(root.path(), &format!("http://{address}/v1"));
    let candidate = root.path().join("next-after-cancel.toml");
    fs::write(
        &candidate,
        fs::read_to_string(&config)
            .unwrap()
            .replace("fixture-text-model", "later-model"),
    )
    .unwrap();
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
    stdin.write_all(b"cancel first task\n").unwrap();
    received.recv_timeout(F2A_WAIT).unwrap();
    assert!(
        Command::new("/bin/kill")
            .args(["-INT", &child.id().to_string()])
            .status()
            .unwrap()
            .success()
    );
    write!(
        stdin,
        "later task\n/model reload {}\n/exit\n",
        candidate.display()
    )
    .unwrap();
    drop(stdin);
    let output = wait_child_before_deadline(
        child,
        "completed turn after cancellation",
        Duration::from_secs(30),
    );
    server.join().unwrap();
    assert!(
        output.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let events = records(&output.stdout);
    assert!(
        events
            .iter()
            .any(|event| event["type"] == "turn" && event["state"] == "cancelled")
    );
    assert!(
        events
            .iter()
            .any(|event| event["type"] == "turn" && event["state"] == "completed")
    );
    let reload = events
        .iter()
        .find(|event| event["type"] == "model_reload")
        .unwrap();
    assert_eq!(reload["status"], "applied");
    assert_eq!(reload["model"], "later-model");
}

#[test]
fn model_reload_applies_request_limit_to_next_turn() {
    use super::task_context::ScriptedResponse::ContinueSelection;
    for limit in [0, 1] {
        let root = TemporaryDirectory::new("reload-next-turn-limit");
        initialize_project(root.path());
        let mut responses = vec![
            InitialSelection,
            Response(200, text_response("FIRST", "limit-first")),
        ];
        if limit == 0 {
            responses.push(ContinueSelection { usage: None });
            responses.push(Response(200, text_response("SECOND", "limit-second")));
        }
        let server = spawn_scripted_responses_server(responses);
        let config = write_config(root.path(), &server.base_url);
        let source = format!(
            "{}\n[runtime]\nmodel_request_limit_per_turn = 2\n",
            fs::read_to_string(&config).unwrap()
        );
        fs::write(&config, &source).unwrap();
        let next = root.path().join("limit-next.toml");
        fs::write(
            &next,
            source.replace(
                "model_request_limit_per_turn = 2",
                &format!("model_request_limit_per_turn = {limit}"),
            ),
        )
        .unwrap();
        let commands = format!(
            "FIRST\n/model reload {}\nContinue FIRST\n{}\n/exit\n",
            next.display(),
            if limit == 1 { "/resume" } else { "" }
        );
        let output = run_chat(
            root.path(),
            &config,
            &commands,
            &["--output-format", "jsonl"],
        );
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let events = records(&output.stdout);
        let reload = events
            .iter()
            .find(|event| event["type"] == "model_reload")
            .unwrap();
        assert_eq!(reload["status"], "applied");
        assert_eq!(reload["model_request_limit_per_turn"], limit);
        assert_eq!(
            events
                .iter()
                .filter(|event| event["type"] == "turn" && event["state"] == "stopped")
                .count(),
            usize::from(limit == 1)
        );
        let requests = server.requests.try_iter().collect::<Vec<_>>();
        assert_eq!(
            requests.len(),
            if limit == 0 { 4 } else { 2 },
            "stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        server.join();
    }
}

#[test]
fn model_reload_uses_new_dedicated_vision_model_and_effort() {
    let root = TemporaryDirectory::new("reload-vision");
    initialize_project(root.path());
    append_research_snapshot(&Project::discover(root.path()).unwrap(), "current");
    fs::write(root.path().join("screen.png"), png_bytes(8, 8)).unwrap();
    let vision = spawn_responses_server(vec![(
        200,
        vision_response("image observation", "reload-vision"),
    )]);
    let primary = spawn_scripted_responses_server(vec![
        InitialSelection,
        Response(200, text_response("seen", "reload-image-answer")),
    ]);
    let config = write_dual_config(root.path(), &primary.base_url, &vision.base_url);
    let next = root.path().join("vision-next.toml");
    let text = fs::read_to_string(&config)
        .unwrap()
        .replace("fixture-vision-model", "next-vision-model")
        .replace(
            "[capability_mappings.vision-v1]",
            "[capability_mappings.vision-v1]\nreasoning_effort = \"low\"",
        );
    fs::write(&next, text).unwrap();
    let output = run_chat(
        root.path(),
        &config,
        &format!(
            "/model reload {}\n/image screen.png\nExplain the image.\n/exit\n",
            next.display()
        ),
        &["--output-format", "jsonl"],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let events = records(&output.stdout);
    let reload = events
        .iter()
        .find(|event| event["type"] == "model_reload")
        .unwrap();
    assert_eq!(reload["status"], "applied");
    assert_eq!(reload["vision_model"], "next-vision-model");
    assert_eq!(reload["vision_reasoning_effort"], "low");
    let request = vision.requests.try_recv().unwrap_or_else(|error| {
        panic!(
            "missing vision request: {error}; stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    });
    let wire = request_body(&request);
    assert_eq!(wire["model"], "next-vision-model");
    assert_eq!(wire["reasoning"]["effort"], "low");
    f2a_request_body(&primary.requests, "reloaded image selector");
    f2a_request_body(&primary.requests, "reloaded image primary");
    vision.join();
    primary.join();
}

#[test]
fn model_reload_uses_new_provider_endpoint_and_credential() {
    use super::task_context::ScriptedResponse::ContinueSelection;
    let root = TemporaryDirectory::new("reload-provider-connection");
    initialize_project(root.path());
    let old = spawn_scripted_responses_server(vec![
        InitialSelection,
        Response(200, text_response("first", "old-provider")),
    ]);
    let next = spawn_scripted_responses_server(vec![
        ContinueSelection { usage: None },
        Response(200, text_response("second", "new-provider")),
    ]);
    let config = write_config(root.path(), &old.base_url);
    let source = fs::read_to_string(&config).unwrap().replacen(
        "context_window = 32768",
        "context_window = 32768\nreasoning_effort = \"high\"",
        1,
    );
    fs::write(&config, &source).unwrap();
    let candidate = root.path().join("provider-next.toml");
    fs::write(
        &candidate,
        source.replacen(&old.base_url, &next.base_url, 1).replacen(
            "credential_ref = \"CYBER_AGENT_PRIMARY_API_KEY\"",
            "api_key = \"candidate-loopback-key\"",
            1,
        ),
    )
    .unwrap();
    let output = run_chat(
        root.path(),
        &config,
        &format!(
            "First task\n/model reload {}\nContinue first task\n/exit\n",
            candidate.display()
        ),
        &["--output-format", "jsonl"],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let events = records(&output.stdout);
    let reload = events
        .iter()
        .find(|event| event["type"] == "model_reload")
        .unwrap();
    assert_eq!(reload["status"], "applied");
    assert_eq!(reload["model"], "fixture-text-model");
    assert_eq!(reload["reasoning_effort"], "high");
    for _ in 0..2 {
        let request = old.requests.recv_timeout(F2A_WAIT).unwrap();
        assert!(
            request
                .to_ascii_lowercase()
                .contains("authorization: bearer loopback-primary-secret")
        );
        assert_eq!(request_body(&request)["reasoning"]["effort"], "high");
    }
    for _ in 0..2 {
        let request = next.requests.recv_timeout(F2A_WAIT).unwrap();
        assert!(
            request
                .to_ascii_lowercase()
                .contains("authorization: bearer candidate-loopback-key")
        );
        let wire = request_body(&request);
        assert_eq!(wire["model"], "fixture-text-model");
        assert_eq!(wire["reasoning"]["effort"], "high");
    }
    old.join();
    next.join();
}

pub(super) fn records(bytes: &[u8]) -> Vec<Value> {
    assert!(bytes.ends_with(b"\n"));
    std::str::from_utf8(bytes)
        .unwrap()
        .lines()
        .map(|line| {
            let record: Value = serde_json::from_str(line).unwrap();
            assert_eq!(record["v"], 1);
            assert!(record["type"].is_string());
            record
        })
        .collect()
}

#[test]
fn external_consumer_reads_chat_tools_and_model_output_in_both_debug_modes() {
    for debug in [false, true] {
        let root = TemporaryDirectory::new("jsonl-consumer");
        initialize_project(root.path());
        fs::write(root.path().join("note.txt"), "a short note").unwrap();
        let answer = "First line.\n引号 \" and emoji 🧪";
        let reply = [
            json!({"type":"response.output_text.delta","delta":"First line.\n"}),
            json!({"type":"response.output_text.delta","delta":"引号 \" and emoji 🧪"}),
            json!({"type":"response.completed","response":{"id":"answer","usage":{"input_tokens":23,"output_tokens":7}}}),
        ].iter().map(|e|format!("data: {e}\n\n")).collect();
        let server = spawn_scripted_responses_server(vec![
            InitialSelection,
            Response(
                200,
                m4_long_flow_tool_response(
                    "read-note",
                    "read_file",
                    json!({"path":"note.txt"}),
                    "read",
                ),
            ),
            Response(200, reply),
        ]);
        let config = write_config(root.path(), &server.base_url);
        let mut args = vec!["--output-format", "jsonl"];
        if debug {
            args.push("--debug");
        }
        let output = run_chat(
            root.path(),
            &config,
            "Read note.txt and report.\n/exit\n",
            &args,
        );
        let wire: Vec<Value> = (0..3)
            .map(|_| f2a_request_body(&server.requests, "JSONL exchange"))
            .collect();
        server.join();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            output.stderr.is_empty(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let events = records(&output.stdout);
        assert!(!events.iter().any(|event| {
            event["type"] == "diagnostic"
                && event["text"]
                    .as_str()
                    .is_some_and(|text| text.contains("[debug timing]"))
        }));
        let select = |kind: &str| {
            events
                .iter()
                .filter(|e| e["type"] == kind)
                .collect::<Vec<_>>()
        };
        assert_eq!(select("session")[0]["session_id"], session_id(root.path()));
        assert!(select("input").iter().any(|e| e["mode"] == "processing"));
        assert_eq!(
            select("assistant_delta")
                .iter()
                .map(|e| e["text"].as_str().unwrap())
                .collect::<String>(),
            answer
        );
        let tools = select("tool");
        assert_eq!(
            tools
                .iter()
                .map(|e| e["stage"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["started", "recorded"]
        );
        assert!(
            tools
                .iter()
                .all(|e| e["call_id"] == "read-note" && e["name"] == "read_file")
        );
        assert_eq!(tools[1]["status"], "succeeded");
        assert_eq!(select("turn")[0]["state"], "completed");
        let usage = select("usage")
            .into_iter()
            .find(|e| e["usage"]["input_tokens"] == 23)
            .unwrap();
        assert_eq!(usage["usage"]["output_tokens"], 7);
        assert!(usage["audit_id"].is_string());
        assert_eq!(!select("timing").is_empty(), debug);
        assert_eq!(
            select("model_log")
                .iter()
                .any(|e| e["text"].as_str().unwrap().contains("debug sending")),
            debug
        );
        assert!(
            select("sample")
                .iter()
                .any(|e| e["role"] == "primary" && e["state"] == "completed")
        );
        let requests = select("model_request");
        let responses = select("model_response");
        if debug {
            assert_eq!(requests.len(), 3);
            for (observed, sent) in requests.iter().zip(&wire) {
                assert_eq!(observed["model"], sent["model"]);
                assert_eq!(observed["content"]["instructions"], sent["instructions"]);
                assert_eq!(observed["content"]["input"], sent["input"]);
                for key in ["text", "previous_response_id"] {
                    assert_eq!(observed["content"].get(key), Some(&sent[key]));
                }
                assert!(observed["content"].get("hosted_image_tool").is_none());
                assert!(observed["content"].get("tools").is_none());
                assert_eq!(observed["phase"], "prepared_for_send");
                assert_eq!(observed["truncated"], false);
                assert!(
                    observed["omitted"]
                        .as_array()
                        .unwrap()
                        .contains(&json!("other_request_fields"))
                );
            }
            let tool = responses.iter().find(|e| e["kind"] == "tool_call").unwrap();
            assert_eq!(tool["call"]["call_id"], "read-note");
            assert_eq!(tool["call"]["name"], "read_file");
            assert_eq!(tool["call"]["arguments"], json!({"path":"note.txt"}));
            let answer_id = &requests[2]["request_id"];
            assert_eq!(
                responses
                    .iter()
                    .filter(|e| e["request_id"] == *answer_id && e["kind"] == "text_delta")
                    .map(|e| e["text"].as_str().unwrap())
                    .collect::<String>(),
                answer
            );
        } else {
            assert!(requests.is_empty());
            assert!(responses.is_empty());
        }
        assert!(!String::from_utf8_lossy(&output.stdout).contains("loopback-primary-secret"));
    }
}

#[test]
fn jsonl_debug_omits_image_bytes_from_both_structured_and_log_views() {
    let root = TemporaryDirectory::new("jsonl-debug-image");
    initialize_project(root.path());
    append_research_snapshot(&Project::discover(root.path()).unwrap(), "current");
    fs::write(root.path().join("screen.png"), png_bytes(16, 12)).unwrap();
    let server = spawn_scripted_responses_server(vec![
        InitialSelection,
        Response(200, text_response("image observed", "image-response")),
    ]);
    let config = write_direct_config(root.path(), &server.base_url);
    let output = run_chat(
        root.path(),
        &config,
        "/image screen.png\nDescribe this fixture\n/exit\n",
        &["--output-format", "jsonl", "--debug"],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let events = records(&output.stdout);
    let request = events
        .iter()
        .find(|event| {
            event["type"] == "model_request"
                && event["omitted"]
                    .as_array()
                    .unwrap()
                    .contains(&json!("image_payload"))
        })
        .unwrap();
    assert!(
        request["content"]["input"]
            .to_string()
            .contains("image_payload")
    );
    assert!(!String::from_utf8_lossy(&output.stdout).contains("data:image/png;base64,"));
    assert!(!String::from_utf8_lossy(&output.stderr).contains("data:image/png;base64,"));
    selector_candidates(&f2a_request_body(&server.requests, "image selection"));
    assert!(
        f2a_request_body(&server.requests, "image request")
            .to_string()
            .contains("data:image/png;base64,")
    );
    server.join();
}

#[test]
fn http_error_is_reported_while_sample_records_interrupted_stream() {
    let root = TemporaryDirectory::new("jsonl-http-error");
    initialize_project(root.path());
    let server = spawn_scripted_responses_server(vec![
        InitialSelection,
        Response(401, "fixture denied".to_owned()),
    ]);
    let config = write_config(root.path(), &server.base_url);
    let output = run_chat(
        root.path(),
        &config,
        "Reply.\n/exit\n",
        &["--output-format", "jsonl", "--debug"],
    );
    server.join();
    assert!(!output.status.success());
    let events = records(&output.stdout);
    let request = events
        .iter()
        .find(|e| e["type"] == "model_request" && e["role"] == "primary")
        .unwrap();
    assert!(events.iter().any(|e| e["type"] == "sample"
        && e["request_id"] == request["request_id"]
        && e["state"] == "interrupted"));
    assert!(events.iter().any(|e| e["type"] == "model_response"
        && e["request_id"] == request["request_id"]
        && e["kind"] == "response_status"
        && e["status"] == 401));
    assert!(events.iter().any(|e| e["type"] == "model_response"
        && e["request_id"] == request["request_id"]
        && e["kind"] == "response_error"
        && e["category"] == "http_error"
        && e["text"] == "fixture denied"));
    assert!(
        events.iter().any(
            |e| e["type"] == "diagnostic" && e["text"].as_str().unwrap().contains("status 401")
        ),
        "{events:#?}"
    );
    assert!(events.iter().any(|e| e["type"] == "model_log"
        && e["request_id"] == request["request_id"]
        && e["text"].as_str().unwrap().contains("HTTP error")
        && e["text"].as_str().unwrap().contains("401")));
}

#[test]
fn oversized_http_error_reports_why_the_body_is_omitted() {
    let root = TemporaryDirectory::new("jsonl-oversized-http-error");
    initialize_project(root.path());
    let server = spawn_scripted_responses_server(vec![
        InitialSelection,
        Response(500, "x".repeat(70 * 1024)),
    ]);
    let config = write_config(root.path(), &server.base_url);
    let output = run_chat(
        root.path(),
        &config,
        "Reply.\n/exit\n",
        &["--output-format", "jsonl", "--debug"],
    );
    server.join();
    assert!(!output.status.success());
    let events = records(&output.stdout);
    let request = events
        .iter()
        .find(|e| e["type"] == "model_request" && e["role"] == "primary")
        .unwrap();
    assert!(events.iter().any(|e| e["type"] == "model_response"
        && e["request_id"] == request["request_id"]
        && e["kind"] == "response_error"
        && e["category"] == "omitted"
        && e["text"].as_str().unwrap().contains("exceeds")));
}

#[test]
fn exchange_records_header_failure_on_the_failed_attempt_only() {
    let root = TemporaryDirectory::new("jsonl-header-retry");
    initialize_project(root.path());
    let server = spawn_scripted_responses_server(vec![
        InitialSelection,
        CloseBeforeHeaders,
        Response(200, text_response("actual answer", "complete")),
    ]);
    let config = write_config(root.path(), &server.base_url);
    let output = run_chat(
        root.path(),
        &config,
        "Reply.\n/exit\n",
        &["--output-format", "jsonl", "--debug"],
    );
    server.join();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let events = records(&output.stdout);
    let requests: Vec<_> = events
        .iter()
        .filter(|e| e["type"] == "model_request" && e["role"] == "primary")
        .collect();
    assert_eq!(requests.len(), 2);
    let errors: Vec<_> = events
        .iter()
        .filter(|e| e["type"] == "model_response" && e["category"] == "transport_error")
        .collect();
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0]["request_id"], requests[0]["request_id"]);
    let text = errors[0]["text"].as_str().unwrap();
    assert!(
        text.contains("phase=send_or_headers") && text.contains("http_cause=incomplete_message"),
        "{text}"
    );
    assert!(!text.contains("HEADER_CANARY"));
}

#[test]
fn exchange_keeps_retries_and_public_summary_with_their_own_attempts() {
    let root = TemporaryDirectory::new("jsonl-exchange-retry");
    initialize_project(root.path());
    let partial = "data: {\"type\":\"response.output_text.delta\",\"delta\":\"discarded\"}\n\n";
    let final_item = json!({"type":"reasoning","id":"summary-item","status":"completed",
        "content":[],"summary":[{"type":"summary_text","text":"public summary"}]});
    let completed = [
        json!({"type":"response.reasoning_summary_text.delta","output_index":0,"summary_index":0,"item_id":"summary-item","delta":"public "}),
        json!({"type":"response.reasoning_summary_text.done","output_index":0,"summary_index":0,"item_id":"summary-item","text":"public summary"}),
        json!({"type":"response.output_item.done","output_index":0,"item":final_item}),
        json!({"type":"response.output_text.done","output_index":1,"content_index":0,"item_id":"answer-item","text":"actual answer"}),
        json!({"type":"response.completed","response":{"id":"complete","usage":{"input_tokens":4,"output_tokens":2}}}),
    ].iter().map(|event| format!("data: {event}\n\n")).collect();
    let server = spawn_scripted_responses_server(vec![
        InitialSelection,
        TruncatedResponse(partial.to_owned()),
        Response(200, completed),
    ]);
    let config = write_config(root.path(), &server.base_url);
    let output = run_chat(
        root.path(),
        &config,
        "Reply.\n/exit\n",
        &["--output-format", "jsonl", "--debug"],
    );
    server.join();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let events = records(&output.stdout);
    let requests: Vec<_> = events
        .iter()
        .filter(|e| e["type"] == "model_request" && e["role"] == "primary")
        .collect();
    assert_eq!(requests.len(), 2);
    assert_ne!(requests[0]["request_id"], requests[1]["request_id"]);
    assert_eq!(requests[0]["content"], requests[1]["content"]);
    let transport: Vec<_> = events
        .iter()
        .filter(|e| e["type"] == "model_response" && e["category"] == "transport_error")
        .collect();
    assert_eq!(transport.len(), 1);
    assert_eq!(transport[0]["request_id"], requests[0]["request_id"]);
    assert!(
        transport[0]["text"]
            .as_str()
            .unwrap()
            .contains("interrupted: status=200")
    );
    let reported = events.iter().find(|e| e["type"] == "usage").unwrap();
    assert!(events.iter().any(|e| e["type"] == "sample"
        && e["state"] == "completed"
        && e["request_id"] == requests[1]["request_id"]
        && e["audit_id"] == reported["audit_id"]));
    // One selection and two attempts, without copying any of the responses
    // into the project capability index or claiming a checked delivery.
    let snapshot = Command::new(env!("CARGO_BIN_EXE_echidna"))
        .current_dir(root.path())
        .arg("--config")
        .arg(&config)
        .arg("capabilities")
        .output()
        .unwrap();
    assert!(
        snapshot.status.success(),
        "{}",
        String::from_utf8_lossy(&snapshot.stderr)
    );
    let view: Value = serde_json::from_slice(&snapshot.stdout).unwrap();
    let service = &view["subjects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["data"]["provider"] == "primary")
        .unwrap()["data"]["service"];
    assert_eq!(service["attempts"], 3);
    assert_eq!(service["current"], "recent_success");
    assert_eq!(view["unassigned_audits"], json!([]));
    let text = view.to_string();
    assert!(
        !text.contains("discarded")
            && !text.contains("actual answer")
            && !text.contains("public summary")
    );
    for (request, terminal) in requests.iter().zip(["interrupted", "completed"]) {
        let id = &request["request_id"];
        let states: Vec<_> = events
            .iter()
            .filter(|e| e["type"] == "sample" && e["request_id"] == *id)
            .map(|e| e["state"].as_str().unwrap())
            .collect();
        assert_eq!(states, ["started", terminal]);
    }
    let second_id = &requests[1]["request_id"];
    let summaries: Vec<_> = events
        .iter()
        .filter(|e| {
            e["type"] == "model_response"
                && e["request_id"] == *second_id
                && e["kind"] == "reasoning_summary"
        })
        .collect();
    assert_eq!(
        summaries
            .iter()
            .map(|e| e["text"].as_str().unwrap())
            .collect::<String>(),
        "public summary"
    );
    assert_eq!(
        summaries
            .iter()
            .map(|e| e["starts_part"].as_bool().unwrap())
            .collect::<Vec<_>>(),
        [true, false]
    );
    assert!(events.iter().any(|e| e["type"] == "model_response"
        && e["request_id"] == *second_id
        && e["kind"] == "text_delta"
        && e["text"] == "actual answer"));
    let state = reduced_session(
        &Project::discover(root.path()).unwrap(),
        &session_id(root.path()),
    );
    assert!(!format!("{:?}", state.history()).contains("public summary"));
}

#[test]
fn startup_failure_is_one_error_record_and_a_failing_exit_code() {
    let output = Command::new(env!("CARGO_BIN_EXE_echidna"))
        .args(["chat", "--output-format", "jsonl"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    let events = records(&output.stdout);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["type"], "error");
    assert!(events[0]["text"].as_str().unwrap().contains("--config"));
    assert!(
        output.stderr.is_empty(),
        "the JSONL error was already flushed"
    );

    let text = Command::new(env!("CARGO_BIN_EXE_echidna"))
        .arg("chat")
        .output()
        .unwrap();
    assert!(!text.status.success());
    assert_eq!(
        String::from_utf8_lossy(&text.stderr).trim(),
        events[0]["text"].as_str().unwrap()
    );
}

#[test]
fn congested_stream_counts_drops_and_preserves_child_receipts() {
    let output = super::ctf_progress::unread_previews(&["--output-format", "jsonl"]);
    let events = records(&output.stdout);
    let skipped = events
        .iter()
        .filter(|e| e["type"] == "previews_skipped")
        .map(|e| e["count"].as_u64().unwrap())
        .sum::<u64>();
    assert!(skipped > 0);
    let visible = events
        .iter()
        .filter(|e| e["type"] == "tool" && e["call_id"] == "slow")
        .count();
    assert_eq!(visible as u64 + skipped, 34); // start, 32 child checkpoints, terminal receipt
}

#[test]
fn rejected_primary_sample_never_reports_a_completed_turn() {
    for debug in [false, true] {
        let root = TemporaryDirectory::new("jsonl-rejected");
        initialize_project(root.path());
        let body = [
        json!({"type":"response.output_text.delta","output_index":0,"content_index":0,"delta":"draft"}),
        json!({"type":"response.output_text.done","output_index":0,"content_index":0,"text":"conflict"}),
        json!({"type":"response.completed","response":{"id":"unaccepted"}}),
    ].iter().map(|e| format!("data: {e}\n\n")).collect();
        let server = spawn_scripted_responses_server(vec![InitialSelection, Response(200, body)]);
        let config = write_config(root.path(), &server.base_url);
        let args = if debug {
            vec!["--output-format", "jsonl", "--debug"]
        } else {
            vec!["--output-format", "jsonl"]
        };
        let output = run_chat(root.path(), &config, "Reply.\n/exit\n", &args);
        server.join();
        assert!(!output.status.success());
        let events = records(&output.stdout);
        let primary: Vec<_> = events
            .iter()
            .filter(|e| e["type"] == "sample" && e["role"] == "primary")
            .collect();
        assert_eq!(primary.len(), 2);
        assert_eq!(primary[0]["state"], "started");
        assert_eq!(primary[1]["state"], "rejected");
        assert_eq!(primary[0]["request_id"], primary[1]["request_id"]);
        assert_eq!(
            events.iter().any(|e| e["type"] == "model_response"
                && e["request_id"] == primary[0]["request_id"]
                && e["kind"] == "text_delta"
                && e["text"] == "draft"),
            debug
        );
        if debug {
            let error_index = events
                .iter()
                .position(|e| {
                    e["type"] == "model_response"
                        && e["request_id"] == primary[0]["request_id"]
                        && e["kind"] == "response_error"
                        && e["category"] == "protocol_rejected"
                })
                .unwrap();
            let terminal_index = events
                .iter()
                .position(|e| {
                    e["type"] == "sample"
                        && e["request_id"] == primary[0]["request_id"]
                        && e["state"] == "rejected"
                })
                .unwrap();
            assert!(error_index < terminal_index);
        }
        assert!(
            events
                .iter()
                .any(|e| e["type"] == "turn" && e["state"] == "stopped")
        );
        assert!(
            !events
                .iter()
                .any(|e| e["type"] == "turn" && e["state"] == "completed")
        );
        assert_eq!(events.last().unwrap()["type"], "error");
    }
}

#[test]
fn external_client_receives_ready_before_writing_to_stdin() {
    let root = TemporaryDirectory::new("jsonl-ready");
    initialize_project(root.path());
    let config = write_config(root.path(), "http://127.0.0.1:1");
    let mut child = Command::new(env!("CARGO_BIN_EXE_echidna"))
        .current_dir(root.path())
        .arg("--config")
        .arg(config)
        .args(["chat", "--output-format", "jsonl"])
        .env("CYBER_AGENT_PRIMARY_API_KEY", "fixture-key")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    let reader = thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let e: Value = serde_json::from_str(&line.unwrap()).unwrap();
            tx.send(e).unwrap();
        }
    });
    let ready = rx.recv_timeout(Duration::from_secs(10)).unwrap();
    assert_eq!(ready["type"], "session");
    let prompt = rx.recv_timeout(Duration::from_secs(10)).unwrap();
    assert_eq!(
        (prompt["type"].as_str(), prompt["mode"].as_str()),
        (Some("input"), Some("task"))
    );
    child.stdin.take().unwrap().write_all(b"/exit\n").unwrap();
    let output = child.wait_with_output().unwrap();
    reader.join().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        rx.try_iter()
            .any(|e| e["type"] == "message" && e["text"].as_str().unwrap().contains("resume"))
    );
}
