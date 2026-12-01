use super::task_context::{ScriptedResponse, definition, spawn_scripted_responses_server};
use super::*;

#[test]
fn startup_resume_stream_matches_existing_export_and_preserves_tool_pairs() {
    let root = TemporaryDirectory::new("resume-stream-export");
    initialize_project(root.path());
    let agent = definition(root.path(), None);
    fs::write(root.path().join("note.txt"), "synthetic note").unwrap();
    let server = spawn_scripted_responses_server(vec![
        ScriptedResponse::InitialSelection,
        ScriptedResponse::Response(
            200,
            m4_long_flow_tool_response(
                "read-once",
                "read_file",
                json!({"path":"note.txt"}),
                "read",
            ),
        ),
        ScriptedResponse::Response(200, text_response("Synthetic reply.", "answer")),
    ]);
    let manifest = agent.join("agent.toml");
    let mut text = fs::read_to_string(&manifest).unwrap();
    text.push_str("read_file = \"direct\"\n");
    fs::write(manifest, text).unwrap();
    let config = write_context_window_config(root.path(), &server.base_url, 272_000);
    let first = run_chat(
        root.path(),
        &config,
        "Read the note.\n/exit\n",
        &["--agent", agent.to_str().unwrap()],
    );
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    for _ in 0..3 {
        f2a_request_body(&server.requests, "resume stream setup");
    }
    server.join();
    let id = session_id(root.path());
    let export = Command::new(env!("CARGO_BIN_EXE_echidna"))
        .current_dir(root.path())
        .args(["session", "export", "--format", "json", &id])
        .output()
        .unwrap();
    assert!(
        export.status.success(),
        "{}",
        String::from_utf8_lossy(&export.stderr)
    );
    let exported: Value = serde_json::from_slice(&export.stdout).unwrap();
    let before = session_events(root.path(), &id);
    let resumed = run_chat(
        root.path(),
        &config,
        "/exit\n",
        &["--resume", &id, "--output-format", "jsonl"],
    );
    assert!(
        resumed.status.success(),
        "{}",
        String::from_utf8_lossy(&resumed.stderr)
    );
    let records: Vec<Value> = String::from_utf8_lossy(&resumed.stdout)
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let start = records
        .iter()
        .position(|row| row["type"] == "resume_history_start")
        .unwrap();
    let end = records
        .iter()
        .position(|row| row["type"] == "resume_history_end")
        .unwrap();
    assert_eq!(records[start - 1]["type"], "session");
    assert_eq!(records[end + 1]["type"], "input");
    let items = &records[start + 1..end];
    assert_eq!(records[start]["session_id"], id);
    assert_eq!(records[end]["session_id"], id);
    assert_eq!(records[end]["count"], items.len());
    for (index, item) in items.iter().enumerate() {
        assert_eq!(item["type"], "resume_history_item");
        assert_eq!(item["session_id"], id);
        assert_eq!(item["index"], index);
    }
    assert_eq!(
        items
            .iter()
            .map(|row| row["item"].clone())
            .collect::<Vec<_>>(),
        exported["transcript"].as_array().unwrap().clone()
    );
    assert!(items.iter().any(|row| row["item"]["kind"] == "tool_call"));
    assert!(items.iter().any(|row| row["item"]["kind"] == "tool_result"));
    let after = session_events(root.path(), &id);
    assert_eq!(&after[..before.len()], before.as_slice());
    assert_eq!(after[before.len()]["event_type"], "session.resumed");
    assert_eq!(after.len(), before.len() + 1);
}

#[test]
fn empty_resume_stream_is_explicit_and_new_session_has_no_batch() {
    let root = TemporaryDirectory::new("resume-stream-empty");
    initialize_project(root.path());
    let config = write_config(root.path(), "http://127.0.0.1:1/v1");
    let first = run_chat(
        root.path(),
        &config,
        "/exit\n",
        &["--output-format", "jsonl"],
    );
    let first: Vec<Value> = String::from_utf8_lossy(&first.stdout)
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert!(
        !first
            .iter()
            .any(|row| row["type"] == "resume_history_start")
    );
    let id = session_id(root.path());
    let resumed = run_chat(
        root.path(),
        &config,
        "/resume\n/exit\n",
        &["--resume", &id, "--output-format", "jsonl"],
    );
    assert!(resumed.status.success());
    let records: Vec<Value> = String::from_utf8_lossy(&resumed.stdout)
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(
        records
            .iter()
            .filter(|row| row["type"] == "resume_history_start")
            .count(),
        1
    );
    let end = records
        .iter()
        .find(|row| row["type"] == "resume_history_end")
        .unwrap();
    assert_eq!(end["count"], 0);
    assert!(
        !records
            .iter()
            .any(|row| row["type"] == "resume_history_item")
    );
}
