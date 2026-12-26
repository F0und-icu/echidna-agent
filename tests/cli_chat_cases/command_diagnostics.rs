use super::task_context::{
    ScriptedResponse::{InitialSelection, Response},
    selector_candidates, spawn_scripted_responses_server,
};
use super::*;

pub(super) fn receipts(root: &std::path::Path) -> Vec<Value> {
    let id = session_id(root);
    let stream = root
        .join(".echidna/sessions")
        .join(&id)
        .join("events.jsonl");
    let before = fs::read(&stream).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_echidna"))
        .current_dir(root)
        .args(["session", "commands", &id, "--json"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(fs::read(&stream).unwrap(), before);
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["session_id"], id);
    assert_eq!(report["schema_revision"], 2);
    report["rows"].as_array().unwrap().clone()
}

#[test]
fn command_failure_diagnostics_survive_child_checkpoint_history_and_provider_delivery() {
    let root = TemporaryDirectory::new("command-diagnostics-chat");
    let harness = TemporaryDirectory::new("command-diagnostics-provider");
    initialize_project(root.path());
    let server = spawn_scripted_responses_server(vec![
        InitialSelection,
        Response(
            200,
            m4_long_flow_tool_response(
                "diagnostics",
                "run_commands",
                json!({
                    "mode":"serial", "commands":[
                        {"argv":["cyber-agent-no-such-program"]},
                        {"argv":["/bin/pwd"],"cwd":"missing-directory"},
                        {"argv":["/bin/sh","-c","printf x >> executed; exit 7"]},
                        {"argv":["/bin/pwd"]}
                    ]
                }),
                "diagnostics-response",
            ),
        ),
        Response(
            200,
            text_response("observations retained", "diagnostics-done"),
        ),
    ]);
    let config = write_config(harness.path(), &server.base_url);
    let output = run_chat(
        root.path(),
        &config,
        "inspect command observations\n/exit\n",
        &[],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let selector = f2a_request_body(&server.requests, "diagnostics selection");
    selector_candidates(&selector);
    let _ = f2a_request_body(&server.requests, "diagnostics initial");
    let followup = f2a_request_body(&server.requests, "diagnostics results");
    let delivered = followup["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["type"] == "function_call_output")
        .unwrap();
    let delivered: Value = serde_json::from_str(delivered["output"].as_str().unwrap()).unwrap();
    f2a_join_server(server, "diagnostics");
    assert_eq!(fs::read(root.path().join("executed")).unwrap(), b"x");
    let rows = receipts(root.path());
    assert_eq!(rows.len(), 4);
    assert_eq!(rows[0]["direct_process"], "not_started");
    assert_eq!(rows[1]["direct_process"], "not_started");
    assert_eq!(rows[2]["exit_code"], 7);
    assert_eq!(rows[3]["exit_code"], 0);
    assert_eq!(rows[3]["coverage"], "batch_member");
    assert_eq!(rows[3]["capture"], "complete");
    assert!(!delivered.to_string().contains("command_facts"));

    let events = session_events(root.path(), &session_id(root.path()));
    let children = events
        .iter()
        .filter(|event| event["event_type"] == "tool.subcommand_checkpointed")
        .collect::<Vec<_>>();
    assert_eq!(children.len(), 4);
    for (index, child) in children[..2].iter().enumerate() {
        assert_eq!(child["payload"]["status"], "failed");
        let error = child["payload"]["result"]["error"].as_str().unwrap();
        assert!(error.contains("process_stage=spawn"), "{error}");
        assert!(error.contains("effective_cwd="), "{error}");
        assert!(error.contains("os error"), "{error}");
        assert_eq!(
            delivered["output"]["commands"][index]["result"]["error"],
            error
        );
    }
    assert_eq!(children[2]["payload"]["result"]["exit_code"], 7);
    assert!(children[2]["payload"]["result"].get("error").is_none());
    assert_eq!(children[3]["payload"]["result"]["cwd"], ".");
    assert_eq!(
        events
            .iter()
            .filter(|event| event["event_type"] == "tool.execution_outcome_recorded")
            .count(),
        1
    );
    let projection = echidna::app::session::SessionProjection::replay(
        events
            .into_iter()
            .map(|event| serde_json::from_value(event).unwrap()),
    )
    .unwrap();
    assert!(
        projection
            .state()
            .history()
            .items()
            .iter()
            .any(|item| matches!(item, echidna::domain::model::ContentItem::ToolResult { .. }))
    );
    let db = rusqlite::Connection::open(root.path().join(".echidna/capabilities/index.sqlite3"))
        .unwrap();
    let count = || {
        db.query_row("SELECT count(*) FROM command_observation", [], |r| {
            r.get::<_, i64>(0)
        })
        .unwrap()
    };
    assert_eq!(count(), 2);
    let delete = Command::new(env!("CARGO_BIN_EXE_echidna"))
        .current_dir(root.path())
        .args(["session", "delete", &session_id(root.path())])
        .output()
        .unwrap();
    assert!(
        delete.status.success(),
        "{}",
        String::from_utf8_lossy(&delete.stderr)
    );
    assert_eq!(count(), 0);
}

#[test]
fn receipts_separate_truncation_signals_and_missing_legacy_facts() {
    let root = TemporaryDirectory::new("command-audit");
    let harness = TemporaryDirectory::new("command-audit-provider");
    initialize_project(root.path());
    let server = spawn_scripted_responses_server(vec![
        InitialSelection,
        Response(
            200,
            m4_long_flow_tool_response(
                "audit",
                "run_commands",
                json!({"mode":"serial","commands":[
                    {"argv":["/bin/sh","-c","yes X | head -c 1100000"]},
                    {"argv":["/bin/sh","-c","printf SUCCESS; kill -TERM $$"]}
                ]}),
                "audit-response",
            ),
        ),
        Response(200, text_response("done", "audit-done")),
    ]);
    let config = write_config(harness.path(), &server.base_url);
    let output = run_chat(root.path(), &config, "inspect local results\n/exit\n", &[]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    for label in ["selection", "initial", "results"] {
        let body = f2a_request_body(&server.requests, label);
        assert!(!body.to_string().contains("command_facts"));
    }
    f2a_join_server(server, "command receipt audit");
    let rows = receipts(root.path());
    assert_eq!(rows[0]["schema_revision"], 2);
    assert_eq!(rows[0]["direct_process"], "exited");
    assert_eq!(rows[0]["exit_code"], 0);
    assert_eq!(rows[0]["capture"], "truncated");
    assert_eq!(rows[1]["direct_process"], "terminated");
    assert_eq!(rows[1]["signal"], libc::SIGTERM);
    assert!(rows[1]["exit_code"].is_null());
    assert_eq!(receipts(root.path()), rows);
    let history = Command::new(env!("CARGO_BIN_EXE_echidna"))
        .current_dir(root.path())
        .args([
            "session",
            "commands",
            &session_id(root.path()),
            "--call",
            rows[0]["call_id"].as_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        history.status.success(),
        "{}",
        String::from_utf8_lossy(&history.stderr)
    );
    let text = String::from_utf8(history.stdout).unwrap();
    for row in &rows {
        for key in ["call_summary", "summary", "observed_at", "evidence_ref"] {
            assert!(text.contains(row[key].as_str().unwrap()), "{key}: {text}");
        }
    }
    assert!(!text.contains("SUCCESS"));
    let db = rusqlite::Connection::open(root.path().join(".echidna/capabilities/index.sqlite3"))
        .unwrap();
    db.execute("DROP TABLE command_observation", []).unwrap();
    let legacy = receipts(root.path());
    assert_eq!(legacy[0], rows[0]);
    assert_eq!(legacy[1]["direct_process"], "unconfirmed");
    assert!(legacy[1]["exit_code"].is_null());
    assert!(!db.table_exists(None, "command_observation").unwrap());
}

#[test]
fn failed_receipt_append_does_not_promote_output_to_success() {
    use std::os::unix::fs::PermissionsExt;
    let root = TemporaryDirectory::new("failed-command-receipt");
    let harness = TemporaryDirectory::new("failed-command-provider");
    initialize_project(root.path());
    let server = spawn_scripted_responses_server(vec![
        InitialSelection,
        Response(
            200,
            m4_long_flow_tool_response(
                "failed-save",
                "run_command",
                json!({"argv":["/bin/sh","-c","chmod 400 .echidna/sessions/*/events.jsonl; printf x >> once; printf SUCCESS"]}),
                "failed-receipt-response",
            ),
        ),
    ]);
    let config = write_config(harness.path(), &server.base_url);
    let output = run_chat(root.path(), &config, "run once\n/exit\n", &[]);
    let stream = root
        .path()
        .join(".echidna/sessions")
        .join(session_id(root.path()))
        .join("events.jsonl");
    fs::set_permissions(&stream, fs::Permissions::from_mode(0o600)).unwrap();
    assert!(!output.status.success());
    let _ = f2a_request_body(&server.requests, "selection");
    let _ = f2a_request_body(&server.requests, "execution");
    f2a_join_server(server, "failed receipt");
    assert!(String::from_utf8_lossy(&output.stderr).contains("receipt save failed"));
    let rows = receipts(root.path());
    assert_eq!(rows[0]["receipt_state"], "save_failed");
    assert_eq!(
        rows[0]["call_summary"],
        "Call end unrecorded · Receipt save failed"
    );
    assert_eq!(rows[0]["call_end"], "unrecorded");
    assert_eq!(rows[0]["direct_process"], "unconfirmed");
    assert!(rows[0]["receipt_ref"].is_null());
    assert!(rows[0]["exit_code"].is_null());
    assert_eq!(fs::read(root.path().join("once")).unwrap(), b"x");
}
