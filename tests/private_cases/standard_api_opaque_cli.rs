//! The standard API-key CLI path accepts encrypted-only selector reasoning,
//! then replays the main Session's opaque item across a full tool continuation.

use std::fs;
use std::io::Write;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;

use crate::adapters::project_event_store::{Project, read_existing_session_events};
use crate::app::session::SessionProjection;
use crate::domain::events::StreamId;
use crate::rsi_subscription_continuation::continuation_regression::{
    completed, encrypted, read_request,
};
use crate::support::TemporaryDirectory;

fn selector_candidates(wire: &Value) -> Value {
    fn collect<'a>(value: &'a Value, found: &mut Vec<&'a str>) {
        match value {
            Value::String(text) => {
                if let Some(json) = text.strip_prefix("TASK_CONTEXT_CANDIDATES_V1\n") {
                    found.push(json);
                }
            }
            Value::Array(items) => items.iter().for_each(|item| collect(item, found)),
            Value::Object(fields) => fields.values().for_each(|field| collect(field, found)),
            _ => {}
        }
    }

    assert!(wire.get("previous_response_id").is_none_or(Value::is_null));
    assert!(
        wire["tools"]
            .as_array()
            .is_none_or(|tools| tools.is_empty())
    );
    let mut found = Vec::new();
    collect(&wire["input"], &mut found);
    assert_eq!(found.len(), 1, "one explicit task-selector request");
    let candidates: Value = serde_json::from_str(found[0]).unwrap();
    assert!(
        candidates["input"]["ref"]
            .as_str()
            .is_some_and(|id| !id.is_empty())
    );
    assert!(candidates["tasks"].is_array());
    assert!(candidates["context"].is_array());
    candidates
}

fn run_chat(root: &std::path::Path, config: &std::path::Path, agent: &std::path::Path) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_echidna"))
        .current_dir(root)
        .args(["chat", "--config", config.to_str().unwrap(), "--agent"])
        .arg(agent)
        .env("CYBER_AGENT_PRIMARY_API_KEY", "synthetic-loopback-api-key")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"API_OPAQUE_TASK: run one local command and report its output.\n/exit\n")
        .unwrap();
    wait_for_chat(child)
}

fn wait_for_chat(mut child: Child) -> Output {
    let deadline = Instant::now() + Duration::from_secs(120);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() >= deadline {
            child.kill().unwrap();
            let output = child.wait_with_output().unwrap();
            panic!(
                "synthetic standard API CLI timed out: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    child.wait_with_output().unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn standard_api_key_cli_accepts_opaque_selector_and_replays_tool_continuation() {
    let root = TemporaryDirectory::new("standard-api-opaque-cli");
    let initialized = Command::new(env!("CARGO_BIN_EXE_echidna"))
        .current_dir(root.path())
        .arg("init")
        .output()
        .unwrap();
    assert!(
        initialized.status.success(),
        "{}",
        String::from_utf8_lossy(&initialized.stderr)
    );

    let agent = root.path().join("agent");
    fs::create_dir(&agent).unwrap();
    fs::write(
        agent.join("persona.md"),
        "A neutral synthetic task assistant.",
    )
    .unwrap();
    fs::write(agent.join("work.md"), "Preserve observed command output.").unwrap();
    fs::write(
        agent.join("agent.toml"),
        "schema_version = 1\nid = \"standard-api-opaque-fixture\"\nname = \"Standard API opaque fixture\"\n[instructions]\npersona_file = \"persona.md\"\nwork_file = \"work.md\"\nmethod_files = []\n[context]\npersonal = \"none\"\nproject = \"none\"\nmemory = \"none\"\n[tools]\nrun_command = \"direct\"\n",
    )
    .unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let mut requests = Vec::new();
        for index in 0..3 {
            let (mut socket, _) = tokio::time::timeout(Duration::from_secs(30), listener.accept())
                .await
                .expect("expected the next synthetic CLI request")
                .unwrap();
            let wire = read_request(&mut socket).await;
            let body = match index {
                0 => {
                    let candidates = selector_candidates(&wire);
                    let required = candidates["context"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|unit| unit["ref"].as_str().unwrap())
                        .collect::<Vec<_>>();
                    let answer = json!({
                        "relation":"new",
                        "focus":{"kind":"new_from_input","input_ref":candidates["input"]["ref"]},
                        "related_task_refs":[],
                        "required_context_refs":required,
                        "unresolved_references":[]
                    });
                    completed(
                        "api-selector",
                        vec![encrypted("api-selector")],
                        Some(&answer.to_string()),
                    )
                }
                1 => completed(
                    "api-main-tool",
                    vec![
                        encrypted("api-main-tool"),
                        json!({
                            "type":"function_call",
                            "call_id":"api-tool-call",
                            "name":"run_command",
                            "arguments":json!({"argv":if cfg!(windows) {
                                vec!["cmd.exe", "/C", "echo API_TOOL_CANARY"]
                            } else {
                                vec!["/usr/bin/printf", "API_TOOL_CANARY"]
                            }}).to_string()
                        }),
                    ],
                    None,
                ),
                2 => completed("api-main-final", Vec::new(), Some("API_PLAINTEXT_FINAL")),
                _ => unreachable!(),
            };
            let headers = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            socket.write_all(headers.as_bytes()).await.unwrap();
            socket.write_all(body.as_bytes()).await.unwrap();
            socket.shutdown().await.unwrap();
            requests.push(wire);
        }
        requests
    });

    let config = root.path().join("provider.toml");
    let config_text = crate::provider_config::fixture()
        .replace("http://127.0.0.1:1/v1", &base_url)
        .replace("fixture-text-model", "gpt-6-astra")
        .replace("incremental_input = true", "incremental_input = false")
        .replace("context_window = 32768", "context_window = 272000");
    fs::write(&config, config_text).unwrap();

    let output = run_chat(root.path(), &config, &agent);
    if !output.status.success() {
        server.abort();
        panic!(
            "standard API-key CLI failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let requests = server.await.unwrap();
    assert_eq!(requests.len(), 3);
    for wire in &requests {
        assert_eq!(wire["model"], "gpt-6-astra");
    }
    let selector = selector_candidates(&requests[0]);
    assert_eq!(
        selector["input"]["text"],
        "API_OPAQUE_TASK: run one local command and report its output."
    );
    assert!(!requests[0].to_string().contains("ciphertext-api-selector"));

    assert!(
        !requests[1]
            .to_string()
            .contains("TASK_CONTEXT_CANDIDATES_V1")
    );
    assert!(!requests[1].to_string().contains("ciphertext-api-selector"));
    assert!(
        requests[1]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool["name"] == "run_command")
    );
    assert!(
        requests[2]
            .get("previous_response_id")
            .is_none_or(Value::is_null)
    );
    let replay = requests[2].to_string();
    assert!(replay.contains("ciphertext-api-main-tool"), "{replay}");
    assert!(replay.contains("function_call"), "{replay}");
    assert!(replay.contains("function_call_output"), "{replay}");
    assert!(replay.contains("API_TOOL_CANARY"), "{replay}");
    assert!(!replay.contains("ciphertext-api-selector"), "{replay}");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stdout.contains("API_PLAINTEXT_FINAL"), "{stdout}");
    assert!(!stdout.contains("ciphertext-"), "{stdout}");
    assert!(!stderr.contains("ciphertext-"), "{stderr}");

    let session = fs::read_dir(root.path().join(".echidna/sessions"))
        .unwrap()
        .map(|entry| entry.unwrap())
        .find(|entry| entry.file_type().unwrap().is_dir())
        .unwrap();
    let session_id = StreamId::new(session.file_name().to_str().unwrap());
    let project = Project::discover(root.path()).unwrap();
    let events = read_existing_session_events(&project, &session_id).unwrap();
    let projection = SessionProjection::replay(events).unwrap();
    let history = projection.state().history().items();
    let history_json = serde_json::to_string(history).unwrap();
    assert!(history_json.contains("API_TOOL_CANARY"));
    assert!(history_json.contains("API_PLAINTEXT_FINAL"));
    assert!(!history_json.contains("ciphertext-"));
    assert_eq!(projection.state().request_audits().len(), 3);
    assert_eq!(projection.state().execution_receipt_count(), 1);
}
