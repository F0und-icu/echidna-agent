use super::task_context::{
    ScriptedResponse::{InitialSelection, NewSelection, Response},
    definition, spawn_scripted_responses_server,
};
use super::*;

fn agent(root: &std::path::Path, id: &str) -> std::path::PathBuf {
    initialize_project(root);
    let agent = definition(root, None);
    let manifest = agent.join("agent.toml");
    let text = fs::read_to_string(&manifest)
        .unwrap()
        .replace("task-context-fixture", id)
        .replace("memory = \"none\"", "memory = \"agent\"");
    fs::write(manifest, text).unwrap();
    agent
}

fn selection_config(root: &std::path::Path, url: &str) -> std::path::PathBuf {
    let config = write_context_window_config(root, url, 272_000);
    let text = fs::read_to_string(&config).unwrap();
    fs::write(
        &config,
        format!("{text}\n[runtime]\ntask_selection = true\n"),
    )
    .unwrap();
    config
}

#[test]
fn isolated_map_turns_exclude_core_and_note_memory_from_selector_and_primary() {
    for mode in ["independent", "evidence_only"] {
        let root = TemporaryDirectory::new("map-isolation");
        let agent = agent(root.path(), "reader");
        let memory = root.path().join(".echidna/memory/agents/reader");
        fs::create_dir_all(memory.join("notes")).unwrap();
        fs::write(
            memory.join("core.md"),
            "PriorCoreVerdict: legacy arithmetic.",
        )
        .unwrap();
        fs::write(
            memory.join("notes/units.md"),
            "OlderNoteVerdict: units changed.",
        )
        .unwrap();
        let server = spawn_scripted_responses_server(vec![
            InitialSelection,
            Response(200, text_response("Reviewed the assignment.", "done")),
        ]);
        let config = selection_config(root.path(), &server.base_url);
        let output = run_chat(
            root.path(),
            &config,
            "/paste --task-selection\nCheck the units and arithmetic from the source.\n/end\n/exit\n",
            &[
                "--agent",
                agent.to_str().unwrap(),
                "--output-format",
                "jsonl",
                "--command-map-port",
                "1",
                "--command-map-isolation",
                mode,
            ],
        );
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        for label in ["selector", "primary"] {
            let request = f2a_request_body(&server.requests, label).to_string();
            assert!(request.contains("units and arithmetic"));
            assert!(!request.contains("PriorCoreVerdict") && !request.contains("OlderNoteVerdict"));
        }
        server.join();
    }
}

#[test]
fn map_selection_is_bound_to_one_instruction_even_with_chat_selection_on() {
    let root = TemporaryDirectory::new("map-instruction-selection");
    let agent = agent(root.path(), "editor");
    let server = spawn_scripted_responses_server(vec![
        InitialSelection,
        Response(200, text_response("Located the file.", "first")),
        Response(200, text_response("Verified.", "second")),
    ]);
    let config = selection_config(root.path(), &server.base_url);
    let output = run_chat(
        root.path(),
        &config,
        "/agent\n/paste --task-selection\nFind the previous file.\n/end\n/paste\nCheck that file.\n/end\n/exit\n",
        &[
            "--agent",
            agent.to_str().unwrap(),
            "--output-format",
            "jsonl",
            "--command-map-port",
            "1",
        ],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("map_task_selection"));
    for label in ["selector", "first", "second"] {
        let wire = f2a_request_body(&server.requests, label);
        assert!(!wire.to_string().contains("/paste --task-selection"));
    }
    server.join();
    let id = session_id(root.path());
    let events = session_events(root.path(), &id);
    let choices = events
        .iter()
        .filter(|e| e["event_type"] == "session.task_context_selected")
        .map(|e| e["payload"]["sample_event_id"].is_string())
        .collect::<Vec<_>>();
    assert_eq!(choices, [true, false]);
    let resumed = run_chat(root.path(), &config, "/exit\n", &["--resume", &id]);
    assert!(
        resumed.status.success(),
        "{}",
        String::from_utf8_lossy(&resumed.stderr)
    );
}

#[test]
fn first_primary_step_can_claim_and_host_conflict_has_one_receipt() {
    let root = TemporaryDirectory::new("command-map-claim");
    let agent = agent(root.path(), "editor");
    let host = spawn_responses_server(vec![(409, json!({"error":"This wake ended."}).to_string())]);
    let port = reqwest::Url::parse(&host.base_url)
        .unwrap()
        .port()
        .unwrap()
        .to_string();
    let server = spawn_scripted_responses_server(vec![
        Response(
            200,
            tool_calls_response(&[("claim-1", "task_claim", json!({}))], "claim"),
        ),
        Response(200, text_response("No assignment.", "end")),
    ]);
    let config = write_context_window_config(root.path(), &server.base_url, 272_000);
    let output = run_chat(
        root.path(),
        &config,
        "/paste\n[Echidna graph wake; not a new operator instruction]\n{\"wake\":\"wake-1\",\"item\":\"one\"}\nHost context.\n/end\n/exit\n",
        &[
            "--agent",
            agent.to_str().unwrap(),
            "--output-format",
            "jsonl",
            "--command-map-port",
            &port,
        ],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let id = session_id(root.path());
    let raw = host.requests.recv_timeout(F2A_WAIT).unwrap();
    assert!(raw.starts_with("POST /api/missions/command "));
    let command = request_body(&raw);
    assert_eq!(command["native_session"], id);
    assert_eq!(command["actor"], "editor");
    assert_eq!(command["wake"], "wake-1");
    assert_eq!(command["action"], "task.claim");
    assert!(command["operation_id"].as_str().unwrap().contains(&id));
    host.join();
    let primary = f2a_request_body(&server.requests, "first primary");
    let tools = primary["tools"].as_array().unwrap();
    let claim = tools
        .iter()
        .find(|tool| tool["name"] == "task_claim")
        .unwrap();
    assert_eq!(claim["parameters"]["properties"], json!({}));
    let submit = tools
        .iter()
        .find(|tool| tool["name"] == "report_submit")
        .unwrap();
    let fields = &submit["parameters"]["properties"];
    assert_eq!(fields["conclusion"]["type"], json!(["string", "null"]));
    assert!(
        fields["conclusion"]["enum"]
            .as_array()
            .unwrap()
            .contains(&Value::Null)
    );
    assert_eq!(
        fields["checks"]["items"]["properties"]["not_applicable"]["type"],
        json!(["string", "null"])
    );
    assert!(
        submit["parameters"]["properties"]
            .get("execution")
            .is_none()
    );
    assert!(!tools.iter().any(|tool| tool["name"] == "report_review"));
    for name in ["model_preflight", "model_recommend", "model_apply"] {
        assert!(!tools.iter().any(|tool| tool["name"] == name));
    }
    assert!(
        f2a_request_body(&server.requests, "decision")["input"]
            .to_string()
            .contains("This wake ended.")
    );
    server.join();
    let events = session_events(root.path(), &id);
    assert_eq!(
        events
            .iter()
            .filter(|e| e["event_type"] == "tool.execution_outcome_recorded")
            .count(),
        1
    );
    let resumed = run_chat(root.path(), &config, "/exit\n", &["--resume", &id]);
    assert!(
        resumed.status.success(),
        "{}",
        String::from_utf8_lossy(&resumed.stderr)
    );
}

#[test]
fn a_lost_claim_reply_never_becomes_a_receipt_or_a_retry() {
    check_unconfirmed(
        "editor",
        "task_claim",
        json!({}),
        spawn_responses_server_with_lengths(vec![(200, "{".to_owned(), 100)]),
    );
}

#[test]
fn a_report_without_an_id_cannot_finish_the_turn() {
    check_unconfirmed(
        "editor",
        "report_submit",
        json!({
            "attempt":"a1","summary":"Checked","artifacts":[],"limitations":[],
            "checks":[{"criterion":"Checked","result":"passed","evidence":["session:fixture"]}]
        }),
        spawn_responses_server(vec![(
            200,
            json!({"id":"","attempt":"a1","decision":"pending"}).to_string(),
        )]),
    );
}

#[test]
fn a_branch_stop_must_confirm_the_cited_reports() {
    check_unconfirmed(
        "commander",
        "task_advance",
        json!({"mission":"m","reason":"The original rows are intact.","reports":["first"],"stop":"excluded"}),
        spawn_responses_server(vec![(
            200,
            json!({"items":["import"],"reports":["other"],"stop":"excluded"}).to_string(),
        )]),
    );
}

#[test]
fn a_fully_populated_advance_can_publish_or_stop_but_never_both() {
    let root = TemporaryDirectory::new("command-map-advance");
    let agent = agent(root.path(), "commander");
    let host = spawn_responses_server(vec![
        (200, json!({"published":["next"]}).to_string()),
        (
            200,
            json!({"items":["old"],"reports":["r"],"stop":"excluded"}).to_string(),
        ),
    ]);
    let port = reqwest::Url::parse(&host.base_url)
        .unwrap()
        .port()
        .unwrap()
        .to_string();
    let tasks = json!([{"workers":["reader"],"title":"Compare","objective":"Check the batch count",
        "inputs":[],"resources":[],"acceptance":["Counts match"],"task_selection":true}]);
    let advance = |tasks: Value, stop: Value| {
        json!({"mission":"m","reports":["r"],"reason":"Check the source rows.",
            "reframe":false,"tasks":tasks,"stop":stop})
    };
    let call =
        |id: &str, args| Response(200, tool_calls_response(&[(id, "task_advance", args)], id));
    let server = spawn_scripted_responses_server(vec![
        InitialSelection,
        call("conflict", advance(tasks.clone(), json!("resolved"))),
        call("publish", advance(tasks.clone(), Value::Null)),
        call("close", advance(Value::Null, json!("excluded"))),
        Response(200, text_response("Checked.", "end")),
    ]);
    let config = selection_config(root.path(), &server.base_url);
    let output = run_chat(
        root.path(),
        &config,
        "/paste --task-selection\nCompare.\n/end\n/exit\n",
        &[
            "--agent",
            agent.to_str().unwrap(),
            "--output-format",
            "jsonl",
            "--command-map-port",
            &port,
        ],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let published = f2a_request_body(&host.requests, "publish");
    let closed = f2a_request_body(&host.requests, "close");
    host.join();
    server.join();
    assert_eq!(published["tasks"], tasks);
    assert!(published.get("stop").is_none());
    assert_eq!(closed["stop"], "excluded");
    assert!(closed.get("tasks").is_none());
    let events = session_events(root.path(), &session_id(root.path()));
    let failure = events
        .iter()
        .map(|e| &e["payload"]["item"]["result"])
        .find(|r| r["call_id"] == "conflict")
        .unwrap();
    assert_eq!(failure["output"]["failure"]["stage"], "pre_execution");
    assert!(
        failure["output"]["error"]
            .as_str()
            .unwrap()
            .contains("stop=null")
    );
}

#[test]
fn an_applied_reply_without_a_working_image_route_is_not_a_receipt() {
    check_unconfirmed(
        "commander",
        "model_apply",
        json!({"worker":"reader","input":"image"}),
        spawn_responses_server(vec![(200, json!({
            "worker":"reader","input":"image","revision":"rev","resourcesRevision":"shared","status":"applied",
            "current":{"provider":"fixture","model":"a","effort":null,"route":"disabled","applied":true,"context_window":272000},
            "candidates":[{"provider":"fixture","model":"a","effort":null,"route":"disabled","blockers":[]}]
        }).to_string())]),
    );
}

fn check_unconfirmed(actor: &str, name: &str, args: Value, host: LoopbackServer) {
    let root = TemporaryDirectory::new("command-map-lost-reply");
    let agent = agent(root.path(), actor);
    let port = reqwest::Url::parse(&host.base_url)
        .unwrap()
        .port()
        .unwrap()
        .to_string();
    let server = spawn_scripted_responses_server(vec![
        InitialSelection,
        Response(
            200,
            tool_calls_response(&[("unconfirmed", name, args)], "lost"),
        ),
    ]);
    let config = selection_config(root.path(), &server.base_url);
    let output = run_chat(
        root.path(),
        &config,
        "/paste --task-selection\n[Echidna graph wake; not a new operator instruction]\n{\"wake\":\"wake-2\"}\n/end\n/exit\n",
        &[
            "--agent",
            agent.to_str().unwrap(),
            "--output-format",
            "jsonl",
            "--command-map-port",
            &port,
        ],
    );
    let diagnostic = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stderr),
        String::from_utf8_lossy(&output.stdout)
    );
    let inspection = if name == "model_apply" {
        "model-operation --id"
    } else {
        "Inspect the board before continuing"
    };
    assert!(
        !output.status.success() && diagnostic.contains(inspection),
        "{diagnostic}"
    );
    let request = f2a_request_body(&host.requests, name);
    assert!(diagnostic.contains(request["operation_id"].as_str().unwrap()));
    assert_eq!(request["action"], name.replace('_', "."));
    if name == "task_claim" {
        assert_eq!(request["wake"], "wake-2");
    }
    host.join();
    server.join();
    let events = session_events(root.path(), &session_id(root.path()));
    assert!(!events.iter().any(|event| {
        event["event_type"] == "tool.execution_outcome_recorded"
            || event["event_type"] == "session.operator_turn_boundary_recorded"
                && event["payload"]["kind"] == "completed"
    }));
}

#[test]
fn invalid_claim_and_report_shapes_never_reach_the_host() {
    let root = TemporaryDirectory::new("command-map-identity");
    let agent = agent(root.path(), "editor");
    let report = |checks: Value, knowledge: Value| {
        json!({"attempt":"a1","summary":"Done","artifacts":[],"limitations":[],
            "checks":checks,"knowledge":knowledge})
    };
    let server = spawn_scripted_responses_server(vec![
        InitialSelection,
        Response(
            200,
            tool_calls_response(
                &[
                    (
                        "forged",
                        "task_claim",
                        json!({"actor":"commander","url":"http://127.0.0.1:1/"}),
                    ),
                    ("copied", "task_claim", json!({"wake":"other"})),
                    ("array", "task_claim", json!([])),
                    (
                        "rerun",
                        "task_claim",
                        json!({"execution":{"rerun_reason":"again"}}),
                    ),
                    (
                        "tuple",
                        "report_submit",
                        report(
                            json!([["Checked", "passed", ["session:fixture"]]]),
                            json!([]),
                        ),
                    ),
                    (
                        "tagged",
                        "report_submit",
                        report(
                            json!([{"criterion":"Checked","result":{"passed":null},"evidence":[]}]),
                            json!([]),
                        ),
                    ),
                    (
                        "link",
                        "report_submit",
                        report(
                            json!([]),
                            json!([{"kind":"fact","subject":"x","statement":"y","criterion":"Checked",
                                "relation":["supports","K-x"]}]),
                        ),
                    ),
                ],
                "bad",
            ),
        ),
        Response(200, text_response("Invalid arguments.", "end")),
    ]);
    let config = selection_config(root.path(), &server.base_url);
    let output = run_chat(
        root.path(),
        &config,
        "/paste --task-selection\n[Echidna graph wake; not a new operator instruction]\n{\"wake\":\"bound\"}\n/end\n/exit\n",
        &[
            "--agent",
            agent.to_str().unwrap(),
            "--output-format",
            "jsonl",
            "--command-map-port",
            "1",
        ],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    server.join();
    let events = session_events(root.path(), &session_id(root.path()));
    for id in [
        "forged", "copied", "array", "rerun", "tuple", "tagged", "link",
    ] {
        let failure = events
            .iter()
            .find_map(|event| {
                let result = &event["payload"]["item"]["result"];
                (result["call_id"] == id).then_some(&result["output"]["failure"])
            })
            .expect("paired argument failure");
        assert_eq!(failure["stage"], "pre_execution");
        assert_eq!(failure["code"], "invalid_arguments");
    }
    assert!(
        !events
            .iter()
            .any(|e| e["event_type"] == "tool.execution_outcome_recorded")
    );
}

#[test]
fn a_confirmed_report_finishes_after_the_paired_result_without_another_sample() {
    let root = TemporaryDirectory::new("command-map-confirmed-report");
    let agent = agent(root.path(), "editor");
    let host = spawn_responses_server(vec![
        (409, json!({"error":"Missing a check."}).to_string()),
        (
            200,
            json!({"id":"r1","attempt":"a1","decision":"pending"}).to_string(),
        ),
    ]);
    let port = reqwest::Url::parse(&host.base_url)
        .unwrap()
        .port()
        .unwrap()
        .to_string();
    let submit = |id: &str, criterion: &str| {
        tool_calls_response(
            &[(
                id,
                "report_submit",
                json!({
                    "attempt":"a1","summary":"Verified the fixture","artifacts":[],"limitations":[],
                    "knowledge":[{"kind":"observation","subject":"receipt.totals","criterion":criterion,
                        "statement":"Checked the totals.","version":"v1","supersedes":"","condition":null,"relation":null}],
                    "checks":[{"criterion":criterion,"result":"passed","evidence":["session:fixture"]}]
                }),
            )],
            id,
        )
    };
    let server = spawn_scripted_responses_server(vec![
        InitialSelection,
        Response(200, submit("first", "Old criterion")),
        Response(200, submit("corrected", "Checked")),
    ]);
    let config = selection_config(root.path(), &server.base_url);
    let output = run_chat(
        root.path(),
        &config,
        "/paste --task-selection\nSubmit the assigned work.\n/end\n/exit\n",
        &[
            "--agent",
            agent.to_str().unwrap(),
            "--output-format",
            "jsonl",
            "--command-map-port",
            &port,
        ],
    );
    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stderr),
        String::from_utf8_lossy(&output.stdout)
    );
    for criterion in ["Old criterion", "Checked"] {
        let request = f2a_request_body(&host.requests, "report submission");
        assert_eq!(request["checks"][0]["criterion"], criterion);
        assert_eq!(request["knowledge"][0].get("relation"), Some(&Value::Null));
    }
    host.join();
    server.join();
    let id = session_id(root.path());
    let events = session_events(root.path(), &id);
    let boundary = events
        .iter()
        .position(|e| {
            e["event_type"] == "session.operator_turn_boundary_recorded"
                && e["payload"]["kind"] == "completed"
        })
        .expect("settled turn");
    let last = &events[boundary - 1];
    assert_eq!(last["event_type"], "session.history_item_recorded");
    assert_eq!(last["payload"]["item"]["result"]["call_id"], "corrected");
    assert_eq!(last["payload"]["item"]["result"]["status"], "succeeded");
    assert_eq!(
        events
            .iter()
            .filter(|e| e["event_type"] == "session.request_audit_recorded")
            .count(),
        3
    );
    let execution = events
        .iter()
        .position(|e| {
            e["event_type"] == "tool.execution_outcome_recorded"
                && e["payload"]["result"]["call_id"] == "corrected"
        })
        .unwrap();
    for (index, field, replacement) in [
        (
            boundary - 1,
            "/payload/item/result/output/id",
            json!("different-report"),
        ),
        (
            execution,
            "/payload/receipt/resolved_tool_plan_fingerprint",
            json!("0".repeat(64)),
        ),
    ] {
        let mut changed = events[..=boundary].to_vec();
        *changed[index].pointer_mut(field).unwrap() = replacement;
        let parsed = changed
            .into_iter()
            .map(|e| serde_json::from_value::<EventEnvelope<Value>>(e).unwrap());
        assert!(
            SessionReducer.reduce(parsed).is_err(),
            "accepted changed {field}"
        );
    }
    for (field, value) in [("id", ""), ("attempt", "other"), ("decision", "accepted")] {
        let mut changed = events[..=boundary].to_vec();
        changed[execution]["payload"]["result"]["output"][field] = json!(value);
        changed[boundary - 1]["payload"]["item"]["result"]["output"][field] = json!(value);
        let parsed = changed
            .into_iter()
            .map(|e| serde_json::from_value::<EventEnvelope<Value>>(e).unwrap());
        assert!(
            SessionReducer.reduce(parsed).is_err(),
            "accepted invalid report {field} in both records"
        );
    }
    let path = root
        .path()
        .join(".echidna/sessions")
        .join(&id)
        .join("events.jsonl");
    let original = fs::read(&path).unwrap();
    let mut injected = events.clone();
    let mut extra = last.clone();
    extra["event_id"] = json!("after-delivery");
    extra["payload"]["item"] = json!({"kind":"text","role":"assistant","text":"Not delivered"});
    injected.insert(execution, extra);
    for (offset, event) in injected[execution..].iter_mut().enumerate() {
        event["sequence"] = json!(events[execution]["sequence"].as_u64().unwrap() + offset as u64);
    }
    let mut cached = events.clone();
    cached[execution]["payload"]["receipt"]["cache_source"] = json!({
        "cache_key":"key","source_stream_id":"previous","source_receipt_event_id":"prior",
        "source_execution_id":"execution:first","source_plan_fingerprint":"0".repeat(64)
    });
    let mut altered = events.clone();
    altered[execution]["payload"]["receipt"]["plan_fingerprint"] = json!("0".repeat(64));
    let mut accepted = Vec::new();
    for (mutation, changed) in [
        ("injected history", injected),
        ("cached submission", cached),
        ("changed execution plan", altered),
    ] {
        let stream = changed.iter().map(|e| format!("{e}\n")).collect::<String>();
        fs::write(&path, &stream).unwrap();
        let show = Command::new(env!("CARGO_BIN_EXE_echidna"))
            .current_dir(root.path())
            .args(["session", "show", &id])
            .output()
            .unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), stream);
        if show.status.success() {
            accepted.push(mutation);
        } else {
            let err = String::from_utf8_lossy(&show.stderr);
            assert!(err.contains("terminal report"), "{mutation}: {err}");
        }
    }
    assert!(
        accepted.is_empty(),
        "accepted invalid reports: {accepted:?}"
    );
    fs::write(path, original).unwrap();
    let resumed = run_chat(root.path(), &config, "/exit\n", &["--resume", &id]);
    assert!(
        resumed.status.success(),
        "{}",
        String::from_utf8_lossy(&resumed.stderr)
    );
}

#[test]
fn a_follow_up_cannot_reuse_the_wake_or_hide_another_result_behind_a_report() {
    let root = TemporaryDirectory::new("command-map-mixed-batch");
    let agent = agent(root.path(), "editor");
    let host = spawn_responses_server(vec![(
        200,
        json!({"id":"r1","attempt":"a1","decision":"pending"}).to_string(),
    )]);
    let port = reqwest::Url::parse(&host.base_url)
        .unwrap()
        .port()
        .unwrap()
        .to_string();
    let server = spawn_scripted_responses_server(vec![
        InitialSelection,
        Response(200, text_response("Received.", "wake")),
        NewSelection,
        Response(
            200,
            tool_calls_response(
                &[
                    ("stale", "task_claim", json!({})),
                    (
                        "report",
                        "report_submit",
                        json!({
                            "attempt":"a1","summary":"Checked","artifacts":[],"limitations":[],
                            "checks":[{"criterion":"Checked","result":"passed","evidence":["session:fixture"]}]
                        }),
                    ),
                ],
                "mixed",
            ),
        ),
        Response(200, text_response("The other call failed.", "end")),
    ]);
    let config = selection_config(root.path(), &server.base_url);
    let output = run_chat(
        root.path(),
        &config,
        "/paste --task-selection\n[Echidna graph wake; not a new operator instruction]\n{\"wake\":\"wake-1\"}\n/end\n/paste --task-selection\nSubmit the report.\n/end\n/exit\n",
        &[
            "--agent",
            agent.to_str().unwrap(),
            "--output-format",
            "jsonl",
            "--command-map-port",
            &port,
        ],
    );
    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stderr),
        String::from_utf8_lossy(&output.stdout)
    );
    assert_eq!(
        f2a_request_body(&host.requests, "report")["action"],
        "report.submit"
    );
    host.join();
    for label in ["initial", "wake", "selection", "mixed"] {
        f2a_request_body(&server.requests, label);
    }
    let follow_up = f2a_request_body(&server.requests, "follow-up")["input"].to_string();
    assert!(follow_up.contains("No graph wake in the current input."));
    assert!(follow_up.contains("pending"));
    server.join();
}

#[test]
fn map_sessions_discover_terminals_without_replacing_explicit_tool_selections() {
    for (id, hidden) in [("commander", false), ("analyst", false), ("reader", true)] {
        let root = TemporaryDirectory::new("map-pty-exposure");
        let agent = agent(root.path(), id);
        let manifest = agent.join("agent.toml");
        let mut text = fs::read_to_string(&manifest).unwrap();
        text.push_str("tool_search = \"direct\"\n");
        if hidden {
            text.push_str("start_pty = \"hidden\"\n");
        }
        fs::write(&manifest, text).unwrap();
        let server = spawn_scripted_responses_server(vec![
            InitialSelection,
            Response(
                200,
                tool_calls_response(
                    &[("discover", "tool_search", json!({"query":"pty"}))],
                    "discover",
                ),
            ),
            Response(200, text_response("Checked.", "end")),
        ]);
        let config = selection_config(root.path(), &server.base_url);
        let output = run_chat(
            root.path(),
            &config,
            "/paste --task-selection\nIdentify interactive tools.\n/end\n/exit\n",
            &[
                "--agent",
                agent.to_str().unwrap(),
                "--output-format",
                "jsonl",
                "--command-map-port",
                "1",
            ],
        );
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
        f2a_request_body(&server.requests, "selection");
        let first = f2a_request_body(&server.requests, "first");
        let second = f2a_request_body(&server.requests, "after discovery");
        for name in [
            "list_ptys",
            "start_pty",
            "input_pty",
            "poll_pty",
            "resize_pty",
            "stop_pty",
        ] {
            assert!(
                first["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|row| row["name"] != name)
            );
            assert_eq!(
                second["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|row| row["name"] == name),
                !hidden,
                "{id} {name}"
            );
        }
        server.join();
    }
}

#[test]
fn only_explicit_command_map_launch_offers_the_commander_review_tool() {
    for bound in [false, true] {
        let root = TemporaryDirectory::new("command-map-review");
        let agent = agent(root.path(), "commander");
        let server = spawn_scripted_responses_server(vec![
            InitialSelection,
            Response(200, text_response("Ready.", "end")),
        ]);
        let config = selection_config(root.path(), &server.base_url);
        let mut args = vec![
            "--agent",
            agent.to_str().unwrap(),
            "--output-format",
            "jsonl",
        ];
        if bound {
            args.extend(["--command-map-port", "1"]);
        }
        let input = if bound {
            "/paste --task-selection\nCheck status.\n/end\n/exit\n"
        } else {
            "Check status.\n/exit\n"
        };
        let output = run_chat(root.path(), &config, input, &args);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        f2a_request_body(&server.requests, "selection");
        let wire = f2a_request_body(&server.requests, "primary");
        let tools = wire["tools"].as_array().unwrap();
        let review = tools.iter().find(|tool| tool["name"] == "report_review");
        assert_eq!(review.is_some(), bound);
        for name in ["task_launch", "task_advance"] {
            let tool = tools.iter().find(|tool| tool["name"] == name);
            assert_eq!(tool.is_some(), bound);
            if let Some(tool) = tool {
                let task = &tool["parameters"]["properties"]["tasks"]["items"];
                assert_eq!(
                    task["properties"]["replaces"]["type"],
                    json!(["string", "null"])
                );
                assert_eq!(
                    task["properties"]["proposition"]["type"],
                    json!(["object", "null"])
                );
                assert_eq!(task["properties"]["task_selection"]["type"], "boolean");
                assert_eq!(task["properties"]["subjects"]["type"], "array");
                assert_eq!(
                    task["properties"]["context_mode"]["enum"],
                    json!(["shared", "evidence_only", "independent", "synthesis"])
                );
                assert_eq!(task["properties"]["knowledge_refs"]["maxItems"], 6);
                assert_eq!(
                    task["properties"]["proposition"]["required"],
                    json!(["statement", "version", "boundary", "check"])
                );
                let fields = &tool["parameters"]["properties"];
                if name == "task_advance" {
                    assert_eq!(fields["tasks"]["type"], json!(["array", "null"]));
                    assert_eq!(fields["stop"]["type"], json!(["string", "null"]));
                    assert_eq!(
                        fields["stop"]["enum"],
                        json!(["excluded", "resolved", "blocked", null])
                    );
                } else {
                    assert_eq!(fields["tasks"]["type"], "array");
                }
                for field in ["reframe", "stop"] {
                    assert_eq!(
                        tool["parameters"]["properties"].get(field).is_some(),
                        name == "task_advance"
                    );
                }
            }
        }
        for name in [
            "model_preflight",
            "model_recommend",
            "model_apply",
            "knowledge_search",
            "task_block",
            "task_resolve",
            "worker_close",
            "message_cancel",
        ] {
            assert_eq!(tools.iter().any(|tool| tool["name"] == name), bound);
        }
        if let Some(review) = review {
            assert!(
                review["parameters"]["properties"]
                    .get("execution")
                    .is_none()
            );
        }
        let command = tools
            .iter()
            .find(|tool| tool["name"] == "run_command")
            .unwrap();
        assert!(command["parameters"]["properties"]["execution"].is_object());
        assert!(
            !tools
                .iter()
                .any(|tool| tool["name"] == "task_claim" || tool["name"] == "report_submit")
        );
        server.join();
    }
}

#[test]
fn commander_model_choices_bind_the_session_and_reject_spoofed_arguments() {
    let root = TemporaryDirectory::new("command-map-models");
    let agent = agent(root.path(), "commander");
    let result = |status: &str| {
        json!({"worker":"reader","input":"image","revision":"rev","resourcesRevision":"shared","status":status,
        "current":{"provider":"fixture","model":"image-model","effort":"high","route":"primary_direct","applied":true,"context_window":272000},
        "candidates":[{"provider":"fixture","model":"image-model","effort":"high","route":"primary_direct","blockers":[],
                       "notes":[],"service":"unconfirmed","authorization":null,"quality":null}]}).to_string()
    };
    let host = spawn_responses_server(vec![
        (200, result("ready")),
        (200, result("ready")),
        (200, result("applied")),
    ]);
    let port = reqwest::Url::parse(&host.base_url)
        .unwrap()
        .port()
        .unwrap()
        .to_string();
    let inspect = json!({"worker":"reader","input":"image","provider":null,"model":null,
        "effort":null,"vision_provider":null,"activity":null,"min_context":null});
    let server = spawn_scripted_responses_server(vec![
        InitialSelection,
        Response(
            200,
            tool_calls_response(
                &[
                    (
                        "spoof",
                        "model_apply",
                        json!({"actor":"commander","worker":"reader","input":"image"}),
                    ),
                    (
                        "partial",
                        "model_apply",
                        json!({"revision":"rev","worker":"reader","input":"image"}),
                    ),
                ],
                "invalid",
            ),
        ),
        Response(
            200,
            tool_calls_response(&[("check", "model_preflight", inspect.clone())], "check"),
        ),
        Response(
            200,
            tool_calls_response(&[("rank", "model_recommend", inspect)], "rank"),
        ),
        Response(
            200,
            tool_calls_response(
                &[(
                    "choose",
                    "model_apply",
                    json!({"worker":"reader","input":"image","min_context":272000,
                        "vision_provider":"","activity":"","revision":"rev","resourcesRevision":"shared",
                        "provider":"fixture","model":"image-model","effort":"high"}),
                )],
                "apply",
            ),
        ),
        Response(200, text_response("Applied.", "end")),
    ]);
    let config = selection_config(root.path(), &server.base_url);
    let output = run_chat(
        root.path(),
        &config,
        "/paste --task-selection\nPrepare the reader.\n/end\n/exit\n",
        &[
            "--agent",
            agent.to_str().unwrap(),
            "--output-format",
            "jsonl",
            "--command-map-port",
            &port,
        ],
    );
    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stderr),
        String::from_utf8_lossy(&output.stdout)
    );
    let session = session_id(root.path());
    for action in ["model.preflight", "model.recommend", "model.apply"] {
        let body = f2a_request_body(&host.requests, action);
        assert_eq!(body["action"], action);
        assert_eq!(body["actor"], "commander");
        assert_eq!(body["native_session"], session);
        assert_eq!(body["worker"], "reader");
        assert_eq!(body["input"], "image");
        assert!(body.get("vision_provider").is_none());
        assert!(body.get("activity").is_none());
        if action == "model.apply" {
            assert_eq!(body["revision"], "rev");
            assert_eq!(body["resourcesRevision"], "shared");
        }
    }
    host.join();
    server.join();
    let events = session_events(root.path(), &session);
    assert_eq!(
        events
            .iter()
            .filter(|e| e["event_type"] == "tool.execution_outcome_recorded")
            .count(),
        3
    );
    for id in ["spoof", "partial"] {
        assert!(events.iter().any(|e| {
            let r = &e["payload"]["item"]["result"];
            r["call_id"] == id && r["output"]["failure"]["stage"] == "pre_execution"
        }));
    }
}

#[test]
fn only_a_confirmed_standalone_mission_finish_closes_the_commander_turn() {
    let args = json!({"mission":"m","report":"Checked result","verification":[{"criterion":"Verified","reports":["r"]}]});
    check_unconfirmed(
        "commander",
        "mission_finish",
        args.clone(),
        spawn_responses_server(vec![(
            200,
            json!({"mission":"another","ok":true,"state":"completed"}).to_string(),
        )]),
    );
    let root = TemporaryDirectory::new("mission-finish");
    let agent = agent(root.path(), "commander");
    let host = spawn_responses_server(vec![
        (409, json!({"error":"Pending review"}).to_string()),
        (
            200,
            json!({"mission":"m","ok":true,"state":"completed"}).to_string(),
        ),
    ]);
    let port = reqwest::Url::parse(&host.base_url)
        .unwrap()
        .port()
        .unwrap()
        .to_string();
    let server = spawn_scripted_responses_server(vec![
        Response(
            200,
            tool_calls_response(&[("early", "mission_finish", args.clone())], "early"),
        ),
        Response(
            200,
            tool_calls_response(&[("accepted", "mission_finish", args)], "finish"),
        ),
    ]);
    let config = write_context_window_config(root.path(), &server.base_url, 272_000);
    let output = run_chat(
        root.path(),
        &config,
        "Finish the mission.\n/exit\n",
        &[
            "--agent",
            agent.to_str().unwrap(),
            "--output-format",
            "jsonl",
            "--command-map-port",
            &port,
        ],
    );
    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stderr),
        String::from_utf8_lossy(&output.stdout)
    );
    let id = session_id(root.path());
    for _ in 0..2 {
        let command = f2a_request_body(&host.requests, "finish");
        assert_eq!(command["native_session"], id);
        assert_eq!(command["action"], "mission.finish");
        assert_eq!(command["actor"], "commander");
    }
    server.join();
    host.join();
    let events = session_events(root.path(), &id);
    let completed = events
        .iter()
        .position(|e| {
            e["event_type"] == "session.operator_turn_boundary_recorded"
                && e["payload"]["kind"] == "completed"
        })
        .unwrap();
    assert_eq!(
        events[completed - 1]["payload"]["item"]["result"]["call_id"],
        "accepted"
    );
    let execution = events
        .iter()
        .position(|e| {
            e["event_type"] == "tool.execution_outcome_recorded"
                && e["payload"]["result"]["call_id"] == "accepted"
        })
        .unwrap();
    for (field, value) in [
        ("mission", json!("other")),
        ("state", json!("active")),
        ("ok", json!(false)),
    ] {
        let mut changed = events[..=completed].to_vec();
        changed[completed - 1]["payload"]["item"]["result"]["output"][field] = value.clone();
        changed[execution]["payload"]["result"]["output"][field] = value;
        let parsed = changed
            .into_iter()
            .map(|e| serde_json::from_value::<EventEnvelope<Value>>(e).unwrap());
        assert!(
            SessionReducer.reduce(parsed).is_err(),
            "accepted mismatched {field} in both receipts"
        );
    }
    assert_eq!(
        events
            .iter()
            .filter(|e| e["event_type"] == "session.request_audit_recorded")
            .count(),
        2
    );
    let resumed = run_chat(root.path(), &config, "/exit\n", &["--resume", &id]);
    assert!(
        resumed.status.success(),
        "{}",
        String::from_utf8_lossy(&resumed.stderr)
    );
}
