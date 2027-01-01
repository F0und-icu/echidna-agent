//! Explicit compaction modes through the native CLI, storage and Responses transport.

use super::task_context::{
    ScriptedResponse::Response, definition, spawn_scripted_responses_server,
};
use super::*;

fn setup(root: &std::path::Path, url: &str, mode: &str, selection: bool) -> std::path::PathBuf {
    initialize_project(root);
    let agent = definition(root, None);
    let config = write_context_window_config(root, url, 272_000);
    let text = fs::read_to_string(&config).unwrap().replacen(
        "[capability_mappings.text-v1]",
        &format!("[capability_mappings.text-v1]\ncompaction_mode = \"{mode}\""),
        1,
    );
    fs::write(
        &config,
        format!(
            "agent_definition = {:?}\n{text}\n[runtime]\nauto_compact = false\ntask_selection = {selection}\n",
            agent.join("agent.toml")
        ),
    )
    .unwrap();
    config
}

pub(super) fn checkpoint(label: &str) -> Value {
    json!({"type":"compaction","id":format!("cp_{label}"),"encrypted_content":format!("opaque-{label}"),"provider_extension":{"revision":2}})
}

fn done(item: &Value) -> String {
    done_at(item, 0)
}

fn done_at(item: &Value, index: usize) -> String {
    format!(
        "data: {}\n\n",
        json!({"type":"response.output_item.done","output_index":index,"item":item})
    )
}

pub(super) fn completed(id: &str, items: &[Value]) -> String {
    format!(
        "data: {}\n\n",
        json!({"type":"response.completed","response":{"id":id,"status":"completed","output":items}})
    )
}

fn success(output: &std::process::Output) -> String {
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{text:.180} ... {}\n{}",
        &text[text.floor_char_boundary(text.len().saturating_sub(850))..],
        String::from_utf8_lossy(&output.stderr)
    );
    text.into_owned()
}

pub(super) fn checkpoints(input: &Value) -> Vec<Value> {
    input["input"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["type"] == "compaction")
        .cloned()
        .collect()
}

#[test]
fn opaque_trigger_replay_and_second_compaction_survive_process_restart() {
    let root = TemporaryDirectory::new("provider-checkpoint");
    let first = checkpoint("one");
    let second = checkpoint("two");
    let server = spawn_scripted_responses_server(vec![
        Response(200, text_response(&"First source row. ".repeat(2000), "a")),
        Response(
            200,
            done(&first) + &completed("b", std::slice::from_ref(&first)),
        ),
        Response(200, text_response(&"Second source row. ".repeat(2000), "c")),
        Response(200, completed("d", std::slice::from_ref(&second))),
        Response(200, text_response("Continuity confirmed.", "e")),
    ]);
    let cfg = setup(root.path(), &server.base_url, "provider", false);
    for (i, task) in ["Write a report.", "Add a section.", "Conclude."]
        .iter()
        .enumerate()
    {
        let commands = if i == 2 {
            format!("{task}\n/exit\n")
        } else {
            format!("{task}\n/compact\n/exit\n")
        };
        let args: &[&str] = if i == 0 { &[] } else { &["--resume", "latest"] };
        let out = success(&run_chat(root.path(), &cfg, &commands, args));
        assert!(!out.contains("opaque-"));
        let expected = if i == 2 {
            "Continuity confirmed.".to_owned()
        } else {
            format!("Compaction revision {} applied", i + 1)
        };
        assert!(
            out.contains(&expected),
            "{}",
            &out[out.floor_char_boundary(out.len().saturating_sub(950))..]
        );
    }
    let wires = (0..5)
        .map(|_| f2a_request_body(&server.requests, "provider checkpoint"))
        .collect::<Vec<_>>();
    server.join();
    for (i, wire) in wires.iter().enumerate() {
        let input = wire["input"].as_array().unwrap();
        if matches!(i, 1 | 3) {
            assert_eq!(input.last(), Some(&json!({"type":"compaction_trigger"})));
            assert!(wire.get("tools").is_none());
        } else {
            assert!(!input.iter().any(|v| v["type"] == "compaction_trigger"));
        }
        assert!(wire.get("previous_response_id").is_none());
        assert!(!wire.to_string().contains("encoded_bytes"));
        assert_eq!(
            checkpoints(wire),
            match i {
                2 | 3 => vec![first.clone()],
                4 => vec![second.clone()],
                _ => vec![],
            }
        );
    }
    let session = session_id(root.path());
    let events = session_events(root.path(), &session);
    let raw = serde_json::to_string(&events).unwrap();
    assert!(!raw.contains("opaque-one") && !raw.contains("opaque-two"));
    let state = reduced_session(&Project::discover(root.path()).unwrap(), &session);
    assert_audits_reconstruct(root.path(), &state);
}

#[test]
fn text_handoff_needs_no_json_and_is_reused_after_restart() {
    let root = TemporaryDirectory::new("text-handoff");
    let server = spawn_scripted_responses_server(vec![
        Response(
            200,
            text_response(&"Old information. ".repeat(1800), "prior"),
        ),
        Response(
            200,
            text_response(
                "New evidence: file Q-52 was validated. Do not rerun.",
                "summary",
            ),
        ),
        Response(200, text_response("Continued.", "after")),
    ]);
    let cfg = setup(root.path(), &server.base_url, "text", false);
    let out = success(&run_chat(
        root.path(),
        &cfg,
        "Check records.\n/compact\n/exit\n",
        &[],
    ));
    assert!(out.contains("Compaction revision 1 applied"));
    let out = success(&run_chat(
        root.path(),
        &cfg,
        "Next.\n/exit\n",
        &["--resume", "latest"],
    ));
    assert!(out.contains("Continued."));
    let wires = (0..3)
        .map(|_| f2a_request_body(&server.requests, "text handoff"))
        .collect::<Vec<_>>();
    server.join();
    assert!(
        wires[1]["instructions"]
            .as_str()
            .unwrap()
            .contains("plain-text handoff")
    );
    assert!(wires[1].get("tools").is_none());
    assert!(!wires[1].to_string().contains("compaction_trigger"));
    assert!(wires[2].to_string().contains("file Q-52 was validated"));
    assert!(!wires[2].to_string().contains("Old information."));
    assert!(checkpoints(&wires[2]).is_empty());
}

#[test]
fn text_limit_includes_escaping_and_an_exact_fit_can_be_adopted() {
    let root = TemporaryDirectory::new("text-limit");
    let server = task_context_paging::paged_server(|step, wire| {
        if step == 0 {
            return (
                text_response(&"Original invoice row. ".repeat(4000), "source"),
                false,
            );
        }
        let source = automatic_compaction::assert_handoff_source(wire);
        let limit = source["output_limit"].as_u64().unwrap() as usize;
        match step {
            // Below the raw byte limit, but too large after JSON escaping.
            1 => (
                text_response(&"\"".repeat(limit / 2 + 1), "too-large"),
                false,
            ),
            2 => (text_response(&"x".repeat(limit), "exact"), true),
            _ => unreachable!(),
        }
    });
    let cfg = setup(root.path(), &server.base_url, "text", false);
    let out = success(&run_chat(
        root.path(),
        &cfg,
        "Read invoices.\n/compact\n/exit\n",
        &[],
    ));
    assert!(
        out.contains("Compaction revision 1 applied"),
        "{}",
        &out[out.floor_char_boundary(out.len().saturating_sub(600))..]
    );
    assert_eq!(server.requests.try_iter().count(), 3);
    server.join();
    success(&run_chat(
        root.path(),
        &cfg,
        "/context\n/exit\n",
        &["--resume", "latest"],
    ));
}

#[test]
fn unsupported_trigger_and_invalid_responses_never_replace_the_source() {
    let first = checkpoint("one");
    let second = checkpoint("two");
    let good = completed("ok", std::slice::from_ref(&first));
    let reasoning =
        json!({"type":"reasoning","content":[{"type":"reasoning_text","text":"inspection"}]});
    let no_snapshot =
        "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"no-snapshot\"}}\n\n";
    let cases = [
        (
            "provider",
            200,
            text_response("ordinary text despite HTTP success", "unsupported"),
            "did not return a compaction item",
        ),
        (
            "provider",
            200,
            text_response(&"unsuitable ordinary reply ".repeat(2000), "large"),
            "did not return a compaction item",
        ),
        (
            "provider",
            200,
            done(&first) + &done(&reasoning) + no_snapshot,
            "output index",
        ),
        (
            "provider",
            200,
            done(&reasoning) + &done(&first) + no_snapshot,
            "output index",
        ),
        (
            "provider",
            200,
            completed(
                "empty",
                &[json!({"type":"compaction","encrypted_content":" "})],
            ),
            "non-empty encrypted_content",
        ),
        (
            "provider",
            200,
            done(&first) + &done(&first) + &good,
            "multiple provider checkpoints",
        ),
        ("provider", 200, done(&second) + &good, "conflicts"),
        (
            "provider",
            200,
            completed("duplicate", &[first.clone(), second.clone()]),
            "conflicts",
        ),
        (
            "provider",
            200,
            done(&first) + &completed("omitted", &[]),
            "did not return",
        ),
        (
            "provider",
            400,
            json!({"error":{"message":"trigger unavailable"}}).to_string(),
            "400",
        ),
        (
            "text",
            200,
            text_response("   ", "blank"),
            "concise_progress",
        ),
    ];
    for (mode, status, body, expected) in cases {
        let root = TemporaryDirectory::new("reject-checkpoint");
        let server = spawn_scripted_responses_server(vec![
            Response(
                200,
                text_response(&"original data survives. ".repeat(300), "source"),
            ),
            Response(status, body),
            Response(200, text_response("Unchanged.", "same-source")),
        ]);
        let cfg = setup(root.path(), &server.base_url, mode, false);
        let output = success(&run_chat(
            root.path(),
            &cfg,
            "Read the report.\n/compact\n/exit\n",
            &[],
        ));
        assert!(
            output.contains("Compaction deferred") && output.contains(expected),
            "{expected}: {}",
            &output[output.floor_char_boundary(output.len().saturating_sub(750))..]
        );
        let out = success(&run_chat(
            root.path(),
            &cfg,
            "Continue.\n/exit\n",
            &["--resume", "latest"],
        ));
        assert!(out.contains("Unchanged."));
        let wires = (0..3)
            .map(|_| f2a_request_body(&server.requests, "rejection"))
            .collect::<Vec<_>>();
        server.join();
        let wire = &wires[2];
        assert!(wire.to_string().contains("original data survives."));
        assert!(checkpoints(wire).is_empty());
        assert!(
            !session_events(root.path(), &session_id(root.path()))
                .iter()
                .any(|event| event["event_type"] == "session.compaction_created")
        );
    }
}

fn chat_config(root: &std::path::Path, url: &str, mode: &str) -> std::path::PathBuf {
    let cfg = setup(root, url, mode, false);
    let text = fs::read_to_string(&cfg)
        .unwrap()
        .replacen(
            "wire_api = \"responses\"",
            "wire_api = \"chat_completions\"",
            1,
        )
        .replace("incremental_input = true", "incremental_input = false");
    fs::write(&cfg, text).unwrap();
    cfg
}

#[test]
fn chat_completions_rejects_provider_mode_before_any_request() {
    let root = TemporaryDirectory::new("chat-no-trigger");
    let cfg = chat_config(root.path(), "http://127.0.0.1:1/v1", "provider");
    let out = run_chat(root.path(), &cfg, "/exit\n", &[]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("requires the Responses wire API"));
}

#[test]
fn chat_completions_text_handoff_survives_done_and_cold_resume() {
    let root = TemporaryDirectory::new("chat-text");
    let reply = |id: &str, content: &str| {
        let chunk = json!({"id":id,"object":"chat.completion.chunk","choices":[
            {"index":0,"delta":{"role":"assistant","content":content},"finish_reason":null}]});
        let end = json!({"id":id,"object":"chat.completion.chunk","choices":[
            {"index":0,"delta":{},"finish_reason":"stop"}]});
        Response(
            200,
            format!("data: {chunk}\n\ndata: {end}\n\ndata: [DONE]\n\n"),
        )
    };
    let server = spawn_scripted_responses_server(vec![
        reply("source", &"old ledger rows ".repeat(2000)),
        reply(
            "summary",
            "Keep the historical file \"ledger.csv\".\nBatch B has 14 entries.",
        ),
        reply("after", "Found the previous batch."),
    ]);
    let cfg = chat_config(root.path(), &server.base_url, "text");
    let out = success(&run_chat(
        root.path(),
        &cfg,
        "Read data.\n/compact\n/exit\n",
        &[],
    ));
    assert!(out.contains("Compaction revision 1 applied"));
    let out = success(&run_chat(
        root.path(),
        &cfg,
        "Continue.\n/exit\n",
        &["--resume", "latest"],
    ));
    assert!(out.contains("Found the previous batch."));
    let wires = (0..3)
        .map(|_| f2a_request_body(&server.requests, "chat text"))
        .collect::<Vec<_>>();
    server.join();
    assert!(wires[1].get("tools").is_none());
    assert!(
        wires[1]["messages"]
            .to_string()
            .contains("plain-text handoff")
    );
    assert!(!wires[1].to_string().contains("compaction_trigger"));
    let sent = wires[2]["messages"].to_string();
    assert!(sent.contains("ledger.csv") && sent.contains("Batch B has 14 entries."));
    assert!(!sent.contains("old ledger rows"));
}

fn first_checkpoint_path(project: &std::path::Path) -> std::path::PathBuf {
    let events = session_events(project, &session_id(project));
    let sample = events
        .iter()
        .find(|e| e["event_type"] == "session.compaction_sample_recorded")
        .unwrap();
    let blob = sample["payload"]["narrative"]["checkpoint"]["blob_id"]
        .as_str()
        .unwrap();
    project.join(".echidna/artifacts/blobs/sha256").join(blob)
}

#[test]
fn checkpoint_is_bound_to_provider_and_missing_or_damaged_bytes_block_resume() {
    for change in ["model", "account", "endpoint", "corrupt", "absent"] {
        let root = TemporaryDirectory::new("provider-bound");
        let server = spawn_scripted_responses_server(vec![
            Response(
                200,
                text_response(&"Product report. ".repeat(900), "source"),
            ),
            Response(200, completed("compact", &[checkpoint("bound")])),
        ]);
        let cfg = setup(root.path(), &server.base_url, "provider", false);
        let first = success(&run_chat(
            root.path(),
            &cfg,
            "Check results.\n/compact\n/exit\n",
            &[],
        ));
        assert!(first.contains("Compaction revision 1 applied"));
        let text = fs::read_to_string(&cfg).unwrap();
        let id = session_id(root.path());
        match change {
            "model" => fs::write(
                &cfg,
                text.replace("fixture-text-model", "fixture-other-model"),
            )
            .unwrap(),
            "account" => fs::write(
                &cfg,
                text.replace("CYBER_AGENT_PRIMARY_API_KEY", "CYBER_AGENT_VISION_API_KEY"),
            )
            .unwrap(),
            "endpoint" => fs::write(
                &cfg,
                text.replace(&server.base_url, "http://127.0.0.1:1/v1"),
            )
            .unwrap(),
            _ => {
                let path = first_checkpoint_path(root.path());
                if change == "absent" {
                    fs::remove_file(path).unwrap();
                } else {
                    fs::write(path, b"changed").unwrap();
                }
            }
        }
        server.join();
        let out = run_chat(root.path(), &cfg, "Continue.\n/exit\n", &["--resume", &id]);
        let stderr = String::from_utf8_lossy(&out.stderr);
        let expected = if matches!(change, "corrupt" | "absent") {
            "required Compaction source Blob"
        } else {
            "provider checkpoint belongs to another"
        };
        assert!(stderr.contains(expected), "{change}: {stderr}");
        assert!(!stderr.contains("ConnectionRefused"));
    }
}

#[test]
fn required_input_checkpoint_is_rechecked_before_the_next_adoption() {
    let root = TemporaryDirectory::new("provider-previous");
    let project = root.path().to_owned();
    let server = task_context_paging::paged_server(move |step, wire| match step {
        0 | 2 => (
            text_response(&"Inventory report ".repeat(2000), &format!("source-{step}")),
            false,
        ),
        1 => (completed("first", &[checkpoint("one")]), false),
        3 => {
            assert_eq!(checkpoints(wire), vec![checkpoint("one")]);
            fs::remove_file(first_checkpoint_path(&project)).unwrap();
            (completed("second", &[checkpoint("two")]), true)
        }
        _ => unreachable!(),
    });
    let cfg = setup(root.path(), &server.base_url, "provider", false);
    let out = run_chat(
        root.path(),
        &cfg,
        "Read.\n/compact\nUpdate.\n/compact\n/exit\n",
        &[],
    );
    server.join();
    let events = session_events(root.path(), &session_id(root.path()));
    assert_eq!(
        events
            .iter()
            .filter(|e| e["event_type"] == "session.compaction_created")
            .count(),
        1
    );
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success() && err.contains("required Compaction source Blob"),
        "{err}"
    );
}

#[test]
fn checkpoint_publication_failure_stops_the_driver_instead_of_deferring() {
    let root = TemporaryDirectory::new("provider-unwritable");
    let path = root.path().join(".echidna/artifacts/blobs/sha256");
    let server = task_context_paging::paged_server(move |step, _| match step {
        0 => (
            text_response(&"Original inventory. ".repeat(1600), "source"),
            false,
        ),
        1 => {
            fs::rename(&path, path.with_extension("saved")).unwrap();
            fs::write(&path, "publication path is not a directory").unwrap();
            (completed("output", &[checkpoint("unwritten")]), true)
        }
        _ => unreachable!(),
    });
    let cfg = setup(root.path(), &server.base_url, "provider", false);
    let out = run_chat(root.path(), &cfg, "Read.\n/compact\n/exit\n", &[]);
    server.join();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success() && err.contains("cannot store provider checkpoint"),
        "{err}"
    );
    assert!(!String::from_utf8_lossy(&out.stdout).contains("Compaction deferred"));
    assert!(
        !session_events(root.path(), &session_id(root.path()))
            .iter()
            .any(|e| e["event_type"] == "session.compaction_created")
    );
}

#[test]
fn same_task_can_select_checkpoint_without_attaching_it_to_an_unrelated_task() {
    use super::automatic_compaction::continue_from_selected_summary;
    use super::task_context::ScriptedResponse::{
        InitialSelection, NewSelection, SelectionDecision,
    };
    let root = TemporaryDirectory::new("provider-tasks");
    let cp = checkpoint("selected");
    let server = spawn_scripted_responses_server(vec![
        InitialSelection,
        Response(
            200,
            text_response(&"Progress observed. ".repeat(1300), "first"),
        ),
        Response(200, completed("replacement", std::slice::from_ref(&cp))),
        SelectionDecision(continue_from_selected_summary),
        Response(200, text_response("Same task.", "same")),
        NewSelection,
        Response(200, text_response("Independent task.", "other")),
    ]);
    let cfg = setup(root.path(), &server.base_url, "provider", true);
    let out = success(&run_chat(
        root.path(),
        &cfg,
        "Prepare a report.\n/compact\nContinue the report.\nNew task: choose a bookmark.\n/exit\n",
        &[],
    ));
    assert!(
        out.contains("Independent task."),
        "{}",
        &out[out.floor_char_boundary(out.len().saturating_sub(850))..]
    );
    let wires = (0..7)
        .map(|_| f2a_request_body(&server.requests, "task scope"))
        .collect::<Vec<_>>();
    server.join();
    for (i, wire) in wires.iter().enumerate() {
        if i == 4 {
            assert_eq!(checkpoints(wire), vec![cp.clone()]);
        } else {
            assert!(
                checkpoints(wire).is_empty(),
                "unexpected provider checkpoint at request {i}"
            );
        }
    }
    assert_audits_reconstruct(
        root.path(),
        &reduced_session(
            &Project::discover(root.path()).unwrap(),
            &session_id(root.path()),
        ),
    );
}

#[test]
fn related_task_must_select_the_summary_to_include_it_in_its_own_handoff() {
    use super::automatic_compaction::continue_from_selected_summary;
    use super::task_context::ScriptedResponse::{InitialSelection, SelectionDecision};
    fn related(candidates: &Value) -> Value {
        let prior = continue_from_selected_summary(candidates);
        json!({"relation":"new","focus":{"kind":"new_from_input","input_ref":candidates["input"]["ref"]},
            "related_task_refs":[prior["focus"]["task_ref"]],"required_context_refs":prior["required_context_refs"],
            "unresolved_references":[]})
    }
    fn without_summary(candidates: &Value) -> Value {
        let mut decision = related(candidates);
        decision["required_context_refs"] = json!([]);
        decision
    }
    fn continue_both(candidates: &Value) -> Value {
        let mut decision = continue_from_selected_summary(candidates);
        let other = candidates["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|task| task["ref"] != decision["focus"]["task_ref"])
            .unwrap();
        decision["related_task_refs"] = json!([other["ref"]]);
        decision
    }
    for (mode, selected) in [("provider", true), ("provider", false), ("text", true)] {
        let root = TemporaryDirectory::new("related-selected");
        let handoff = |id: &str| {
            if mode == "provider" {
                completed(id, &[checkpoint(id)])
            } else {
                text_response(&format!("Summary from {id}."), id)
            }
        };
        let server = spawn_scripted_responses_server(vec![
            InitialSelection,
            Response(200, text_response(&"First report. ".repeat(2400), "a")),
            Response(200, handoff("ledger-a")),
            SelectionDecision(if selected { related } else { without_summary }),
            Response(200, text_response(&"Second report. ".repeat(2400), "b")),
            Response(200, handoff("ledger-b")),
            // The two-task reference list expands the initial 1 KiB excerpt.
            SelectionDecision(continue_both),
            SelectionDecision(continue_both),
            Response(200, text_response("Reconciled.", "final")),
        ]);
        let cfg = setup(root.path(), &server.base_url, mode, true);
        let out = success(&run_chat(
            root.path(),
            &cfg,
            &format!(
                "Check stock.\n/compact\nNew task: reconcile orders. {}\n/compact\n/exit\n",
                "Check each invoice. ".repeat(16)
            ),
            &[],
        ));
        assert!(
            out.contains("Compaction revision 2 applied"),
            "{}",
            &out[out.floor_char_boundary(out.len().saturating_sub(650))..]
        );
        let out = success(&run_chat(
            root.path(),
            &cfg,
            "Continue reconciliation.\n/exit\n",
            &["--resume", "latest"],
        ));
        assert!(out.contains("Reconciled."));
        let wires = (0..9)
            .map(|_| f2a_request_body(&server.requests, "related"))
            .collect::<Vec<_>>();
        server.join();
        for index in [4, 5] {
            let present = if mode == "provider" {
                checkpoints(&wires[index]) == [checkpoint("ledger-a")]
            } else {
                wires[index].to_string().contains("Summary from ledger-a.")
            };
            assert_eq!(present, selected, "{mode} request {index}");
        }
        for (index, truncated) in [(6, true), (7, false)] {
            let candidates = task_context::selector_candidates(&wires[index]);
            let summary = candidates["context"]
                .as_array()
                .unwrap()
                .iter()
                .find(|unit| unit["ref"].as_str().unwrap().starts_with("summary:"))
                .unwrap();
            assert_eq!(summary["truncated"], truncated);
        }
        if mode == "provider" {
            assert_eq!(checkpoints(&wires[8]), vec![checkpoint("ledger-b")]);
        } else {
            assert!(wires[8].to_string().contains("Summary from ledger-b."));
        }
        assert_audits_reconstruct(
            root.path(),
            &reduced_session(
                &Project::discover(root.path()).unwrap(),
                &session_id(root.path()),
            ),
        );
    }
}

#[test]
fn dense_source_splits_without_reducing_the_main_window_and_only_the_root_triggers() {
    let root = TemporaryDirectory::new("provider-split");
    let cp = checkpoint("merged");
    let server = spawn_scripted_responses_server(vec![
        Response(
            200,
            text_response(&"Inventory A-91. ".repeat(40_000), "dense"),
        ),
        Response(200, text_response("First partial report.", "left")),
        Response(200, text_response("Second partial report.", "right")),
        Response(
            200,
            done(
                &json!({"type":"reasoning","content":[{"type":"reasoning_text","text":"inspection"}]}),
            ) + &done_at(&cp, 1)
                + "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"final\"}}\n\n",
        ),
        Response(200, text_response("Read merged result.", "next")),
    ]);
    let cfg = setup(root.path(), &server.base_url, "provider", false);
    let text = fs::read_to_string(&cfg).unwrap();
    fs::write(
        &cfg,
        format!("{text}\n[runtime.context_budget]\ncompaction_input_bps = 4200\n"),
    )
    .unwrap();
    let out = success(&run_chat(
        root.path(),
        &cfg,
        "Summarize.\n/compact\n/exit\n",
        &[],
    ));
    assert!(
        out.contains("Compaction revision 1 applied"),
        "{}",
        &out[out.floor_char_boundary(out.len().saturating_sub(750))..]
    );
    fs::write(&cfg, text).unwrap();
    let out = success(&run_chat(
        root.path(),
        &cfg,
        "Continue.\n/exit\n",
        &["--resume", "latest"],
    ));
    assert!(out.contains("Read merged result."));
    let wires = (0..5)
        .map(|_| f2a_request_body(&server.requests, "partition"))
        .collect::<Vec<_>>();
    server.join();
    for leaf in &wires[1..3] {
        assert!(
            leaf["instructions"]
                .as_str()
                .unwrap()
                .contains("plain-text handoff")
        );
        assert!(!leaf.to_string().contains("compaction_trigger"));
        assert!(leaf.get("tools").is_none());
    }
    let merge = wires[3]["input"].as_array().unwrap();
    assert_eq!(merge.last(), Some(&json!({"type":"compaction_trigger"})));
    let merged = wires[3].to_string();
    assert!(merged.contains("First partial report.") && merged.contains("Second partial report."));
    assert_eq!(checkpoints(&wires[4]), vec![cp]);
}

#[test]
fn changed_source_during_the_second_partition_prevents_adoption() {
    let root = TemporaryDirectory::new("provider-prefix-changed");
    let project = root.path().to_path_buf();
    let server = task_context_paging::paged_server(move |step, _| match step {
        0 => (
            text_response(&"Inventory A-91. ".repeat(40_000), "dense"),
            false,
        ),
        1 => (text_response("First partial report.", "left"), false),
        2 => {
            let path = project
                .join(".echidna/sessions")
                .join(session_id(&project))
                .join("events.jsonl");
            let events = fs::read_to_string(&path).unwrap();
            assert!(events.contains("session.compaction_sample_recorded"));
            let changed = events.replacen("Inventory A-91", "Inventory B-91", 1);
            assert_ne!(events, changed);
            fs::write(path, changed).unwrap();
            (text_response("Second partial report.", "right"), true)
        }
        _ => panic!("changed source must prevent the merge"),
    });
    let cfg = setup(root.path(), &server.base_url, "provider", false);
    let original = fs::read_to_string(&cfg).unwrap();
    fs::write(
        &cfg,
        format!("{original}\n[runtime.context_budget]\ncompaction_input_bps = 4200\n"),
    )
    .unwrap();
    let output = run_chat(root.path(), &cfg, "Summarize.\n/compact\n/exit\n", &[]);
    server.join();
    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        error.contains("previously validated Event prefix changed"),
        "{error}"
    );
    let events = session_events(root.path(), &session_id(root.path()));
    assert_eq!(
        events
            .iter()
            .filter(|event| event["event_type"] == "session.compaction_sample_recorded")
            .count(),
        1
    );
    assert!(
        !events
            .iter()
            .any(|event| event["event_type"] == "session.compaction_created")
    );
}

#[test]
#[cfg(unix)]
fn automatic_provider_handoff_preserves_a_completed_command_without_replaying_it() {
    let root = TemporaryDirectory::new("auto-provider");
    let cp = checkpoint("auto");
    let server = spawn_scripted_responses_server(vec![
        Response(
            200,
            m4_long_flow_tool_response(
                "once",
                "run_command",
                json!({"argv":["/bin/sh","-c","printf x >> executions.txt"]}),
                "command",
            ),
        ),
        Response(
            200,
            text_response(&"Inspection complete. ".repeat(4500), "report"),
        ),
        Response(200, completed("checkpoint", std::slice::from_ref(&cp))),
        Response(200, text_response("Resumed from checkpoint.", "resumed")),
    ]);
    let cfg = setup(root.path(), &server.base_url, "provider", false);
    let text = fs::read_to_string(&cfg)
        .unwrap()
        .replace("auto_compact = false", "auto_compact = true");
    fs::write(
        &cfg,
        format!("{text}\n[runtime.context_budget]\npressure_bps = 500\ntarget_bps = 300\n"),
    )
    .unwrap();
    let out = success(&run_chat(
        root.path(),
        &cfg,
        "Record a check once.\n/exit\n",
        &[],
    ));
    assert!(
        out.contains("Automatic completed-Turn compaction applied"),
        "{}",
        &out[out.floor_char_boundary(out.len().saturating_sub(650))..]
    );
    let out = success(&run_chat(
        root.path(),
        &cfg,
        "Continue.\n/exit\n",
        &["--resume", "latest"],
    ));
    assert!(out.contains("Resumed from checkpoint."));
    let wires = (0..4)
        .map(|_| f2a_request_body(&server.requests, "automatic"))
        .collect::<Vec<_>>();
    server.join();
    assert!(wires[2].get("tools").is_none());
    assert_eq!(checkpoints(&wires[3]), vec![cp]);
    assert_eq!(fs::read(root.path().join("executions.txt")).unwrap(), b"x");
}
