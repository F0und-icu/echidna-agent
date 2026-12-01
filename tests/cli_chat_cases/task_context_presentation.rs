use super::task_context::{ScriptedResponse, definition, spawn_scripted_responses_server};
use super::*;

fn aliased_task_source(candidates: &Value, marker: &str) -> (String, String) {
    let task = candidates["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|task| task["goal"].as_str().unwrap().contains(marker))
        .unwrap();
    let source = candidates["context"]
        .as_array()
        .unwrap()
        .iter()
        .find(|source| source["ref"] == task["source_ref"])
        .unwrap();
    assert_eq!(source["excerpt_from_task_ref"], task["ref"]);
    assert!(source.get("excerpt").is_none());
    (
        task["ref"].as_str().unwrap().to_owned(),
        source["ref"].as_str().unwrap().to_owned(),
    )
}

fn continue_with_aliased_task_source(candidates: &Value) -> Value {
    let (task, source) = aliased_task_source(candidates, "LONG-ALIAS-TASK-A");
    json!({
        "relation": "continue",
        "focus": {"kind": "existing", "task_ref": task},
        "related_task_refs": [],
        "required_context_refs": [source],
        "unresolved_references": []
    })
}

fn expand_aliased_task_source(candidates: &Value) -> Value {
    let mut decision = continue_with_aliased_task_source(candidates);
    decision["unresolved_references"] = json!(["inspect the prior task source"]);
    decision
}

fn return_with_aliased_task_source(candidates: &Value) -> Value {
    let mut decision = continue_with_aliased_task_source(candidates);
    decision["relation"] = "return".into();
    decision
}

fn compose_aliased_task_sources(candidates: &Value) -> Value {
    let (task_a, source_a) = aliased_task_source(candidates, "LONG-ALIAS-TASK-A");
    let (task_b, source_b) = aliased_task_source(candidates, "LONG-ALIAS-TASK-B");
    json!({
        "relation": "compose",
        "focus": {"kind": "existing", "task_ref": task_a},
        "related_task_refs": [task_b],
        "required_context_refs": [source_a, source_b],
        "unresolved_references": []
    })
}

#[test]
fn aliased_task_source_delivers_original_and_replays_on_resume() {
    let root = TemporaryDirectory::new("task-selection-aliased-source");
    initialize_project(root.path());
    let agent = definition(root.path(), None);
    let server = spawn_scripted_responses_server(vec![
        ScriptedResponse::InitialSelection,
        ScriptedResponse::Response(200, text_response("FIRST", "alias-first")),
        ScriptedResponse::SelectionDecision(expand_aliased_task_source),
        ScriptedResponse::SelectionDecision(continue_with_aliased_task_source),
        ScriptedResponse::Response(200, text_response("CONTINUED", "alias-continued")),
        ScriptedResponse::NewSelection,
        ScriptedResponse::Response(200, text_response("SECOND", "alias-second")),
        ScriptedResponse::SelectionDecision(return_with_aliased_task_source),
        ScriptedResponse::Response(200, text_response("RETURNED", "alias-returned")),
        ScriptedResponse::SelectionDecision(compose_aliased_task_sources),
        ScriptedResponse::Response(200, text_response("COMPOSED", "alias-composed")),
    ]);
    let config = write_context_window_config(root.path(), &server.base_url, 272_000);
    let original = format!(
        "LONG-ALIAS-TASK-A 原始约束 {}",
        "keep exact source and conditions ".repeat(16)
    );
    let other = format!("LONG-ALIAS-TASK-B {}", "another specific task ".repeat(20));
    let output = run_chat(
        root.path(),
        &config,
        &format!("{original}\ncontinue this task\n{other}\nreturn to A\ncompare A and B\n/exit\n"),
        &["--agent", agent.to_str().unwrap()],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    for _ in 0..4 {
        f2a_request_body(&server.requests, "alias selection");
    }
    let continued = f2a_request_body(&server.requests, "alias main request");
    assert!(json_contains_text(&continued["input"], &original));
    for _ in 0..3 {
        f2a_request_body(&server.requests, "other task and return selection");
    }
    let returned = f2a_request_body(&server.requests, "returned main request");
    assert!(json_contains_text(&returned["input"], &original));
    assert!(!json_contains_text(&returned["input"], &other));
    f2a_request_body(&server.requests, "compose selection");
    let composed = f2a_request_body(&server.requests, "composed main request");
    assert!(json_contains_text(&composed["input"], &original));
    assert!(json_contains_text(&composed["input"], &other));
    assert!(server.requests.try_recv().is_err());
    server.join();
    let resumed = run_chat(root.path(), &config, "/exit\n", &["--resume", "latest"]);
    assert!(
        resumed.status.success(),
        "{}",
        String::from_utf8_lossy(&resumed.stderr)
    );
}

#[test]
fn selection_reasoning_and_json_are_debug_only_and_labeled() {
    for debug in [false, true] {
        let root = TemporaryDirectory::new("task-selection-presentation");
        initialize_project(root.path());
        let agent = definition(root.path(), None);
        let primary = format!(
            "data: {}\n\ndata: {}\n\n{}",
            json!({"type":"response.reasoning_text.delta","delta":"PRIMARY_REASONING"}),
            json!({"type":"response.output_item.done","item":{"type":"reasoning","content":[{"type":"reasoning_text","text":"PRIMARY_REASONING"}]}}),
            text_response("PRIMARY_ANSWER", "presentation-primary")
        );
        let server = spawn_scripted_responses_server(vec![
            ScriptedResponse::InitialSelection,
            ScriptedResponse::Response(200, text_response("FIRST_ANSWER", "presentation-first")),
            ScriptedResponse::ContinueSelectionWithReasoning,
            ScriptedResponse::Response(200, primary),
        ]);
        let config = write_context_window_config(root.path(), &server.base_url, 272_000);
        let mut args = vec!["--agent", agent.to_str().unwrap()];
        if debug {
            args.push("--debug");
        }
        let output = run_chat(
            root.path(),
            &config,
            "first task\ncontinue it\n/exit\n",
            &args,
        );
        let stdout = String::from_utf8(output.stdout).unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(output.status.success(), "stdout={stdout} stderr={stderr}");
        for _ in 0..4 {
            f2a_request_body(&server.requests, "presentation request");
        }
        assert!(server.requests.try_recv().is_err());
        server.join();
        assert!(stdout.contains("PRIMARY_ANSWER"));
        assert!(!stdout.contains("PRIMARY_REASONING"));
        assert!(stderr.contains("[reasoning primary #"));
        assert!(stderr.contains("PRIMARY_REASONING"));
        for marker in [
            "SELECTOR_REASONING_DELTA",
            "SELECTOR_REASONING_ITEM",
            "required_context_refs",
        ] {
            assert!(!stdout.contains(marker));
            assert_eq!(stderr.contains(marker), debug, "{marker}: {stderr}");
        }
        if debug {
            assert!(stderr.contains("[debug sending task selection #"));
            assert!(stderr.contains("[reasoning task selection #"));
            assert!(stderr.contains("[debug task selection output · pending]"));
        }
    }
}

#[test]
fn incomplete_selector_payload_is_debug_only_but_failure_reason_remains_visible() {
    for debug in [false, true] {
        let root = TemporaryDirectory::new("task-selection-incomplete-presentation");
        initialize_project(root.path());
        let agent = definition(root.path(), None);
        let event = json!({"type":"response.incomplete", "response":{
            "status":"incomplete", "incomplete_details":{"reason":"max_output_tokens"},
            "output":[{"type":"message", "content":[{"type":"output_text", "text":"SELECTOR_INCOMPLETE_PRIVATE_MARKER"}]}]
        }});
        let server = spawn_scripted_responses_server(vec![ScriptedResponse::Response(
            200,
            format!("data: {event}\n\n"),
        )]);
        let config = write_context_window_config(root.path(), &server.base_url, 272_000);
        let mut args = vec!["--agent", agent.to_str().unwrap()];
        if debug {
            args.push("--debug");
        }
        let output = run_chat(root.path(), &config, "first task\n/exit\n", &args);
        let stdout = String::from_utf8(output.stdout).unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        super::task_context::selector_candidates(&f2a_request_body(
            &server.requests,
            "incomplete selector",
        ));
        assert!(server.requests.try_recv().is_err());
        server.join();
        assert!(!stdout.contains("SELECTOR_INCOMPLETE_PRIVATE_MARKER"));
        assert_eq!(
            stderr.contains("SELECTOR_INCOMPLETE_PRIVATE_MARKER"),
            debug,
            "{stderr}"
        );
        assert!(format!("{stdout}\n{stderr}").contains("max_output_tokens"));
        let state = reduced_session(
            &Project::discover(root.path()).unwrap(),
            &session_id(root.path()),
        );
        assert_eq!(state.execution_receipt_count(), 0);
    }
}
