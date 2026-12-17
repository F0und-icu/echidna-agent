//! Same-Chat MCP management through the real CLI with loopback model responses.

use super::*;
use echidna::domain::tools::{ToolResult, ToolResultStatus};

const CONTROLS: [&str; 8] = [
    "mcp_list",
    "mcp_register",
    "mcp_test",
    "mcp_enable",
    "mcp_reload",
    "mcp_tools",
    "mcp_remove",
    "mcp_status",
];

fn result<'a>(state: &'a SessionState, id: &str) -> &'a ToolResult {
    state
        .history()
        .items()
        .iter()
        .find_map(|item| match item {
            ContentItem::ToolResult { result } if result.call_id.as_str() == id => Some(result),
            _ => None,
        })
        .unwrap_or_else(|| panic!("missing result for {id}"))
}

fn success<'a>(state: &'a SessionState, id: &str) -> &'a Value {
    let result = result(state, id);
    assert_eq!(
        result.status,
        ToolResultStatus::Succeeded,
        "{id}: {}",
        result.output
    );
    &result.output
}

fn batch(id: &str, calls: &[(&str, &str, Value)]) -> super::super::task_context::ScriptedResponse {
    Response(200, tool_calls_response(calls, id))
}

fn advertised(request: &Value, name: &str) -> bool {
    request["tools"]
        .as_array()
        .unwrap()
        .iter()
        .any(|spec| spec["name"] == name)
}

fn http_registration(url: &str) -> Value {
    json!({"name":"fixture","scope":"project","transport":"http","url":url,
        "protocol_version":"2026-07-28","enabled":true})
}

fn verify_catalog_replay(root: &std::path::Path) {
    let show = Command::new(env!("CARGO_BIN_EXE_echidna"))
        .current_dir(root)
        .args(["session", "show", &session_id(root)])
        .output()
        .unwrap();
    assert!(
        show.status.success(),
        "{}",
        String::from_utf8_lossy(&show.stderr)
    );
}

#[test]
fn session_reload_preserves_opaque_reasoning_and_project_diff() {
    let root = TemporaryDirectory::new("mcp-reasoning");
    let harness = TemporaryDirectory::new("mcp-reasoning-config");
    initialize_project(root.path());
    let agent = writing_agent(root.path(), "writer");
    let revised = rpc_frame(json!({"jsonrpc":"2.0","id":"1","result":{"tools":[
        {"name":REMOTE_TOOL,"inputSchema":{"type":"object","properties":{"message":{"type":"string"}}}},
        {"name":"another.tool","inputSchema":{"type":"object"}}
    ]}}));
    let peer = spawn_responses_server(vec![
        (200, catalog_response()),
        (200, catalog_response()),
        (200, revised.clone()),
        (200, revised),
    ]);
    let mut first = http_registration(&peer.base_url);
    first["scope"] = json!("session");
    let mut replacement = first.clone();
    replacement["timeout_ms"] = json!(45000);
    let reasoning = json!({"type":"response.output_item.done","item":{
        "type":"reasoning","id":"rs_reload","summary":[],"encrypted_content":"retained-reload"}});
    let search = tool_calls_response(
        &[
            ("activate", "tool_search", json!({"query":REMOTE_TOOL})),
            (
                "edit",
                "write_file",
                json!({"path":"notes.txt","content":"project diff","expected_hash":null}),
            ),
        ],
        "discover",
    );
    let provider = spawn_scripted_responses_server(vec![
        InitialSelection,
        batch(
            "manage",
            &[(
                "controls",
                "tool_search",
                json!({"query":"mcp server management"}),
            )],
        ),
        batch(
            "load",
            &[
                ("first", "mcp_register", first),
                ("apply", "mcp_reload", json!({"name":"fixture"})),
            ],
        ),
        Response(200, format!("data: {reasoning}\n\n{search}")),
        batch("change", &[("replace", "mcp_register", replacement)]),
        batch(
            "switch",
            &[(
                "reload",
                "mcp_reload",
                json!({"name":"fixture","scope":"session","session":"current"}),
            )],
        ),
        batch(
            "disable",
            &[
                (
                    "stop",
                    "mcp_enable",
                    json!({"name":"fixture","enabled":false}),
                ),
                ("unload", "mcp_reload", json!({"scope":"session"})),
            ],
        ),
        Response(200, text_response("reload complete", "finished")),
    ]);
    let config = write_context_window_config(harness.path(), &provider.base_url, 272_000);
    let settings = fs::read_to_string(&config).unwrap();
    fs::write(
        &config,
        settings.replace("incremental_input = true", "incremental_input = false"),
    )
    .unwrap();
    let output = run_chat(
        root.path(),
        &config,
        "Update this session.\n/exit\n",
        &["--agent", agent.to_str().unwrap()],
    );
    let diagnostics = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success()
            && String::from_utf8_lossy(&output.stdout).contains("reload complete"),
        "{diagnostics}"
    );
    let wire = take_requests(provider, 8, "MCP reasoning");
    let remote_schema = |index: usize| {
        wire[index]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|spec| spec["name"] == local_name())
            .unwrap()["parameters"]
            .clone()
    };
    assert!(remote_schema(5)["properties"]["execution"].is_object());
    assert!(remote_schema(6)["properties"]["message"].is_object());
    assert!(!advertises_remote(&wire[7]));
    let before = wire[5]["input"].as_array().unwrap();
    assert!(
        wire[5]["input"]
            .to_string()
            .contains("project_snapshot_diff")
    );
    assert!(
        before
            .iter()
            .any(|item| item["encrypted_content"] == "retained-reload")
    );
    for (pair, call_id) in wire[5..].windows(2).zip(["reload", "unload"]) {
        let prior = pair[0]["input"].as_array().unwrap();
        let next = pair[1]["input"].as_array().unwrap();
        assert!(pair[1].get("previous_response_id").is_none());
        assert!(next.starts_with(prior));
        assert!(
            next[prior.len()..].iter().any(|item| {
                item["type"] == "function_call_output" && item["call_id"] == call_id
            })
        );
    }
    verify_catalog_replay(root.path());
    assert!(
        take_requests(peer, 4, "MCP discovery")
            .iter()
            .all(|r| r["method"] == "tools/list")
    );
}

#[test]
fn session_registration_survives_resume_without_reaching_sibling_chats() {
    let root = TemporaryDirectory::new("mcp-session");
    let harness = TemporaryDirectory::new("mcp-session-config");
    initialize_project(root.path());
    let first = writing_agent(root.path(), "session-owner");
    let next = writing_agent(root.path(), "session-peer");
    let peer = spawn_responses_server(vec![(200, catalog_response()); 3]);
    let mut local = http_registration(&peer.base_url);
    local["scope"] = json!("session");
    let provider = spawn_scripted_responses_server(vec![
        InitialSelection,
        batch(
            "step1",
            &[(
                "controls",
                "tool_search",
                json!({"query":"mcp server management"}),
            )],
        ),
        batch(
            "step2",
            &[
                ("register", "mcp_register", local),
                (
                    "reload",
                    "mcp_reload",
                    json!({"name":"fixture","scope":"session"}),
                ),
                ("project", "mcp_list", json!({"scope":"project"})),
                ("local", "mcp_status", json!({"name":"fixture"})),
            ],
        ),
        batch(
            "step3",
            &[("search", "tool_search", json!({"query":REMOTE_TOOL}))],
        ),
        Response(200, text_response("ready", "step4")),
    ]);
    let config = write_context_window_config(harness.path(), &provider.base_url, 272000);
    let output = run_chat(
        root.path(),
        &config,
        "Use only this Session.\n/exit\n",
        &["--agent", first.to_str().unwrap()],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let id = session_id(root.path());
    let state = reduced_session(&Project::discover(root.path()).unwrap(), &id);
    assert_eq!(success(&state, "register")["scope"], "session");
    assert_eq!(success(&state, "reload")["tool_count"], 1);
    assert_eq!(success(&state, "project")["servers"], json!([]));
    assert_eq!(success(&state, "local")["servers"][0]["scope"], "session");
    assert_eq!(
        success(&state, "search")["matches"][0]["name"],
        local_name()
    );
    let registry = root
        .path()
        .join(".echidna/sessions")
        .join(&id)
        .join("mcp.json");
    let before = fs::read(&registry).unwrap();
    assert!(!root.path().join(".echidna/mcp.json").exists());
    let sibling = run_chat(
        root.path(),
        &config,
        "/exit\n",
        &["--output-format", "jsonl"],
    );
    assert!(
        sibling.status.success(),
        "{}",
        String::from_utf8_lossy(&sibling.stderr)
    );
    let events = super::super::jsonl_display::records(&sibling.stdout);
    assert!(
        events
            .iter()
            .any(|e| e["type"] == "input" && e["mcp"] == json!([]))
    );
    let resumed = run_chat(
        root.path(),
        &config,
        &format!("/agent use {}\n/exit\n", next.display()),
        &["--resume", &id, "--output-format", "jsonl"],
    );
    assert!(
        resumed.status.success(),
        "{}",
        String::from_utf8_lossy(&resumed.stderr)
    );
    let events = super::super::jsonl_display::records(&resumed.stdout);
    let mut prompts = events
        .iter()
        .filter(|e| e["type"] == "input" && e["mode"] == "task");
    let server = &prompts.next().unwrap()["mcp"][0];
    assert_eq!(server["scope"], "session");
    assert_eq!(server["connection"], "ready");
    assert_eq!(prompts.next().unwrap()["mcp"], json!([]));
    assert_eq!(fs::read(registry).unwrap(), before);
    assert!(
        take_requests(peer, 3, "registration, reload, resume")
            .iter()
            .all(|v| v["method"] == "tools/list")
    );
    take_requests(provider, 5, "session registration");
}

#[test]
fn current_chat_registers_probes_reloads_searches_and_calls_without_restarting() {
    let root = TemporaryDirectory::new("mcp-managed-chat");
    let harness = TemporaryDirectory::new("mcp-managed-config");
    initialize_project(root.path());
    let definition = writing_agent(root.path(), "writer");
    // The full definition can explicitly hide a research tool that is
    // absent from this non-research runtime. MCP reload must not re-admit
    // the scoped builtins as if they were the full definition catalog.
    let manifest = definition.join("agent.toml");
    fs::write(
        &manifest,
        format!(
            "{}\nresearch_get = \"hidden\"\n",
            fs::read_to_string(&manifest).unwrap()
        ),
    )
    .unwrap();
    let remote = spawn_responses_server(vec![
        (200, catalog_response()),
        (200, catalog_response()),
        (200, catalog_response()),
        (200, completed_response("2", "first observed")),
        (200, completed_response("3", "old batch observed")),
    ]);
    let schema = json!({
        "type":"object","properties":{"message":{"type":"string"}},
        "required":["message"],"additionalProperties":false
    });
    let revised = rpc_frame(json!({
        "jsonrpc":"2.0","id":"1",
        "result":{"tools":[{"name":REMOTE_TOOL,"inputSchema":schema}]}
    }));
    let replacement = spawn_responses_server(vec![
        (200, revised.clone()),
        (200, revised),
        (200, completed_response("2", "new client observed")),
    ]);
    let provider = spawn_scripted_responses_server(vec![
        InitialSelection,
        batch(
            "step1",
            &[(
                "controls",
                "tool_search",
                json!({"query":"mcp server management"}),
            )],
        ),
        batch(
            "step2",
            &[
                (
                    "register",
                    "mcp_register",
                    http_registration(&remote.base_url),
                ),
                ("list", "mcp_list", json!({})),
                (
                    "probe",
                    "mcp_test",
                    json!({"name":"fixture","discover_tools":true,"timeout_ms":15000}),
                ),
                (
                    "apply",
                    "mcp_reload",
                    json!({"name":"fixture","scope":"project","session":"current"}),
                ),
                ("old-search", "tool_search", json!({"query":local_name()})),
            ],
        ),
        batch(
            "step3",
            &[
                ("tools", "mcp_tools", json!({"name":"fixture"})),
                ("status", "mcp_status", json!({"name":"fixture"})),
                ("remote-search", "tool_search", json!({"query":REMOTE_TOOL})),
            ],
        ),
        batch(
            "step4",
            &[
                (
                    "remote",
                    &local_name(),
                    json!({"execution":{"tag":"first"}}),
                ),
                (
                    "replace",
                    "mcp_register",
                    http_registration(&replacement.base_url),
                ),
                ("switch", "mcp_reload", json!({"name":"fixture"})),
                (
                    "same-batch",
                    &local_name(),
                    json!({"execution":{"tag":"old batch"}}),
                ),
            ],
        ),
        batch(
            "step5",
            &[
                ("updated", &local_name(), json!({"message":"new schema"})),
                (
                    "disable",
                    "mcp_enable",
                    json!({"name":"fixture","enabled":false}),
                ),
                ("unload", "mcp_reload", json!({})),
            ],
        ),
        batch(
            "step6",
            &[
                ("disabled-status", "mcp_status", json!({})),
                (
                    "absent-search",
                    "tool_search",
                    json!({"query":local_name()}),
                ),
                ("remove", "mcp_remove", json!({"name":"fixture"})),
                ("remove-apply", "mcp_reload", json!({"name":"fixture"})),
            ],
        ),
        batch("step7", &[("empty", "mcp_list", json!({}))]),
        Response(200, text_response("managed successfully", "step8")),
    ]);
    let config = write_context_window_config(harness.path(), &provider.base_url, 272000);
    let original = fs::read(&config).unwrap();
    let output = run_chat(
        root.path(),
        &config,
        &format!(
            "Manage the fixture.\n/model reload {}\n/exit\n",
            config.display()
        ),
        &[
            "--agent",
            definition.to_str().unwrap(),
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
    let project = Project::discover(root.path()).unwrap();
    let state = reduced_session(&project, &session_id(root.path()));
    assert_eq!(
        success(&state, "controls")["matches"]
            .as_array()
            .unwrap()
            .len(),
        8
    );
    assert_eq!(success(&state, "register")["verified_tool_count"], 1);
    let listing = &success(&state, "list")["servers"][0];
    assert_eq!(listing["connection"], "disconnected");
    assert_eq!(listing["reload_required"], true);
    assert_eq!(success(&state, "probe")["initialized"], false);
    assert_eq!(success(&state, "apply")["applied"], true);
    assert_eq!(success(&state, "old-search")["matches"], json!([]));
    let tool = &success(&state, "tools")["tools"][0];
    assert_eq!(tool["local_name"], local_name());
    assert_eq!(tool["remote_name"], REMOTE_TOOL);
    assert_eq!(
        tool["input_schema"]["properties"]["execution"]["$ref"],
        "#/$defs/Execution"
    );
    let current = &success(&state, "status")["servers"][0];
    assert_eq!(current["connection"], "ready");
    assert_eq!(current["active_version"], current["config_version"]);
    assert_eq!(current["reload_required"], false);
    assert_eq!(
        success(&state, "remote-search")["matches"][0]["name"],
        local_name()
    );
    assert_eq!(
        success(&state, "remote")["mcp_result"]["structuredContent"]["tag"],
        "first observed"
    );
    assert_eq!(
        success(&state, "same-batch")["mcp_result"]["structuredContent"]["tag"],
        "old batch observed"
    );
    assert_eq!(success(&state, "replace")["config_version"], 2);
    assert_eq!(success(&state, "switch")["config_version"], 2);
    assert_eq!(
        success(&state, "updated")["mcp_result"]["structuredContent"]["tag"],
        "new client observed"
    );
    assert_eq!(
        success(&state, "disabled-status")["servers"][0]["enabled"],
        false
    );
    assert_eq!(success(&state, "absent-search")["matches"], json!([]));
    assert_eq!(success(&state, "empty")["servers"], json!([]));
    assert_eq!(state.execution_receipt_count(), 21);
    assert_eq!(state.request_audits().len(), 9);
    assert_eq!(fs::read(&config).unwrap(), original);
    verify_catalog_replay(root.path());
    let events = super::super::jsonl_display::records(&output.stdout);
    let reload = events
        .iter()
        .find(|event| event["type"] == "model_reload")
        .unwrap();
    assert_eq!(reload["status"], "applied", "{reload}");
    assert_eq!(reload["configured_mcp_servers"], json!([]));
    assert_eq!(reload["mcp_servers"], json!([]));
    assert_eq!(
        events
            .iter()
            .rev()
            .find(|event| event["type"] == "input" && event["mode"] == "task")
            .unwrap()["mcp"],
        json!([])
    );
    assert!(events.iter().any(|event| event["type"] == "tool"
        && event["name"] == local_name()
        && event["stage"] == "recorded"
        && event["status"] == "succeeded"));
    assert_eq!(
        events
            .iter()
            .filter(|event| event["type"] == "turn" && event["state"] == "completed")
            .count(),
        1
    );
    let wire = take_requests(provider, 9, "managed Chat provider");
    for name in CONTROLS {
        assert!(!advertised(&wire[1], name));
        assert!(advertised(&wire[2], name));
    }
    assert!(!advertises_remote(&wire[3]));
    for (step, expected) in [(4, &tool["input_schema"]), (5, &schema)] {
        let advertised = wire[step]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|spec| spec["name"] == local_name())
            .unwrap();
        assert_eq!(&advertised["parameters"], expected);
    }
    assert!(!advertises_remote(&wire[6]));
    let updated = take_requests(replacement, 3, "updated MCP server");
    assert_eq!(updated[2]["method"], "tools/call");
    assert_eq!(
        updated[2]["params"]["arguments"],
        json!({"message":"new schema"})
    );
    let peer = take_requests(remote, 5, "managed HTTP server");
    assert!(peer[..3].iter().all(|req| req["method"] == "tools/list"));
    for (req, tag) in peer[3..].iter().zip(["first", "old batch"]) {
        assert_eq!(req["method"], "tools/call");
        assert_eq!(req["params"]["name"], REMOTE_TOOL);
        assert_eq!(req["params"]["arguments"]["execution"]["tag"], tag);
    }
}

#[test]
fn failed_reload_keeps_the_previous_connection_and_restart_configuration() {
    let root = TemporaryDirectory::new("mcp-rollback-chat");
    let harness = TemporaryDirectory::new("mcp-rollback-config");
    initialize_project(root.path());
    let original = spawn_responses_server(vec![
        (200, catalog_response()),
        (200, catalog_response()),
        (200, completed_response("2", "old client still usable")),
        (200, catalog_response()),
    ]);
    let replacement = spawn_responses_server(vec![
        (200, catalog_response()),
        (
            200,
            rpc_frame(
                json!({"jsonrpc":"2.0","id":"1","error":{"code":-32603,"message":"unsupported catalog revision"}}),
            ),
        ),
    ]);
    let provider = spawn_scripted_responses_server(vec![
        InitialSelection,
        batch(
            "step1",
            &[(
                "controls",
                "tool_search",
                json!({"query":"mcp_register mcp_reload mcp_status"}),
            )],
        ),
        batch(
            "step2",
            &[
                (
                    "initial",
                    "mcp_register",
                    http_registration(&original.base_url),
                ),
                ("load", "mcp_reload", json!({"name":"fixture"})),
            ],
        ),
        batch(
            "step3",
            &[
                (
                    "update",
                    "mcp_register",
                    http_registration(&replacement.base_url),
                ),
                ("rejected", "mcp_reload", json!({"name":"fixture"})),
                ("status", "mcp_status", json!({"name":"fixture"})),
                ("search", "tool_search", json!({"query":local_name()})),
            ],
        ),
        batch(
            "step4",
            &[(
                "old-client",
                &local_name(),
                json!({"execution":{"tag":"after-failure"}}),
            )],
        ),
        Response(200, text_response("kept the earlier client", "step5")),
    ]);
    let config = write_context_window_config(harness.path(), &provider.base_url, 272000);
    let output = run_chat(
        root.path(),
        &config,
        "Check replacement.\n/exit\n",
        &["--output-format", "jsonl"],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let state = reduced_session(
        &Project::discover(root.path()).unwrap(),
        &session_id(root.path()),
    );
    assert_eq!(success(&state, "update")["config_version"], 2);
    let rejection = result(&state, "rejected");
    assert_eq!(rejection.status, ToolResultStatus::Failed);
    let cause = rejection.output["error"].as_str().unwrap();
    assert!(cause.contains("listing tools"));
    assert!(cause.contains("-32603"));
    assert!(cause.contains("unsupported catalog revision"));
    let status = &success(&state, "status")["servers"][0];
    assert_eq!(status["connection"], "ready");
    assert_eq!(status["config_version"], 2);
    assert_eq!(status["active_version"], 1);
    assert_eq!(status["reload_required"], true);
    assert_eq!(status["last_error"], cause);
    let prompts = super::super::jsonl_display::records(&output.stdout);
    let prompt = prompts
        .iter()
        .rev()
        .find(|event| event["type"] == "input" && event["mode"] == "task")
        .unwrap();
    assert_eq!(
        prompt["mcp"],
        json!([{"name":"fixture","scope":"project","transport":"http","protocol_version":"2026-07-28","active_version":1,"enabled":true,"connection":"ready","tool_count":1}])
    );
    assert_eq!(
        success(&state, "old-client")["mcp_result"]["structuredContent"]["tag"],
        "old client still usable"
    );
    let output = run_chat(
        root.path(),
        &config,
        "/exit\n",
        &["--resume", &session_id(root.path())],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let requests = take_requests(original, 4, "rollback old server");
    assert_eq!(requests[2]["method"], "tools/call");
    assert_eq!(requests[3]["method"], "tools/list");
    assert!(
        take_requests(replacement, 2, "rejected server")
            .iter()
            .all(|r| r["method"] == "tools/list")
    );
    assert!(advertises_remote(
        &take_requests(provider, 6, "rollback provider")[4]
    ));
}

#[cfg(unix)]
#[test]
fn stdio_project_registration_is_isolated_and_survives_resume() {
    let root = TemporaryDirectory::new("mcp-stdio-registration");
    let harness = TemporaryDirectory::new("mcp-stdio-peer");
    initialize_project(root.path());
    let name = "demo-mac";
    let local = format!(
        "mcp__{name}__{}",
        &blake3::hash(b"remote.echo").to_hex()[..20]
    );
    let peer =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mcp_stdio/server.py");
    let records = harness.path().join("records");
    let config = json!({
        "scope":"project","name":name,"transport":"stdio",
        "command":"python3","args":["-I",peer,"paginate",records],
        "protocol_version":"2025-11-25","enabled":false
    });
    let provider = spawn_scripted_responses_server(vec![
        InitialSelection,
        batch(
            "step1",
            &[(
                "controls",
                "tool_search",
                json!({"query":"mcp_register mcp_test mcp_enable mcp_reload mcp_tools"}),
            )],
        ),
        batch(
            "step2",
            &[
                ("save", "mcp_register", config),
                (
                    "handshake",
                    "mcp_test",
                    json!({"name":name,"discover_tools":false}),
                ),
                (
                    "probe",
                    "mcp_test",
                    json!({"name":name,"discover_tools":true,"timeout_ms":15000}),
                ),
                ("enable", "mcp_enable", json!({"name":name,"enabled":true})),
                (
                    "apply",
                    "mcp_reload",
                    json!({"name":name,"scope":"project","session":"current"}),
                ),
            ],
        ),
        batch(
            "step3",
            &[
                ("page1", "mcp_tools", json!({"name":name,"limit":1})),
                ("page2", "mcp_tools", json!({"name":name,"offset":1})),
                ("find", "tool_search", json!({"query":"remote.echo"})),
            ],
        ),
        batch(
            "step4",
            &[("real-echo", &local, json!({"execution":{"token":"demo"}}))],
        ),
        Response(200, text_response("ready", "step5")),
        ContinueSelection { usage: None },
        batch(
            "step6",
            &[("rediscover", "tool_search", json!({"query":local}))],
        ),
        batch(
            "step7",
            &[(
                "after-resume",
                &local,
                json!({"execution":{"token":"second"}}),
            )],
        ),
        Response(200, text_response("still ready", "step8")),
    ]);
    let config = write_context_window_config(harness.path(), &provider.base_url, 272000);
    let candidate = harness.path().join("next.toml");
    fs::write(
        &candidate,
        fs::read_to_string(&config)
            .unwrap()
            .replace("fixture-text-model", "next-model"),
    )
    .unwrap();
    let output = run_chat(
        root.path(),
        &config,
        &format!(
            "Connect local peer.\n/model reload {}\n/resume\nCall it again.\n/exit\n",
            candidate.display()
        ),
        &["--output-format", "jsonl"],
    );
    assert!(
        output.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let state = reduced_session(
        &Project::discover(root.path()).unwrap(),
        &session_id(root.path()),
    );
    assert!(success(&state, "save")["verified_tool_count"].is_null());
    assert_eq!(success(&state, "handshake")["initialized"], true);
    assert!(success(&state, "handshake")["tool_count"].is_null());
    assert_eq!(success(&state, "probe")["tool_count"], 2);
    assert_eq!(success(&state, "apply")["tool_count"], 2);
    assert_eq!(success(&state, "page1")["next_offset"], 1);
    assert_eq!(success(&state, "page1")["tools"][0]["local_name"], local);
    assert_eq!(
        success(&state, "page2")["tools"][0]["remote_name"],
        "remote.second"
    );
    assert!(success(&state, "page2")["next_offset"].is_null());
    for (id, token) in [("real-echo", "demo"), ("after-resume", "second")] {
        assert_eq!(
            success(&state, id)["mcp_result"]["structuredContent"]["execution"]["token"],
            token
        );
    }
    let requests = take_requests(provider, 10, "managed stdio provider");
    let events = super::super::jsonl_display::records(&output.stdout);
    let reload = events
        .iter()
        .find(|event| event["type"] == "model_reload")
        .unwrap();
    assert_eq!(reload["status"], "applied", "{reload}");
    assert_eq!(reload["configured_mcp_servers"], json!([]));
    assert_eq!(reload["mcp_servers"], json!([name]));
    let mut prompts = events
        .iter()
        .filter(|event| event["type"] == "input" && event["mode"] == "task");
    assert_eq!(prompts.next().unwrap()["mcp"], json!([]));
    let server = json!([{"name":name,"scope":"project","transport":"stdio","protocol_version":"2025-11-25","active_version":2,"enabled":true,"connection":"ready","tool_count":2}]);
    assert_eq!(prompts.next().unwrap()["mcp"], server);
    for prompt in prompts {
        assert_eq!(prompt["mcp"], server);
    }
    assert!(
        events
            .iter()
            .filter(|event| event["type"] == "input" && event["mode"] != "task")
            .all(|event| event.get("mcp").is_none())
    );
    assert!(
        reload["mcp_tools"]
            .as_array()
            .unwrap()
            .contains(&json!(local))
    );
    assert_eq!(requests[8]["model"], "next-model");
    assert!(advertised(&requests[4], &local));
    assert!(!advertised(&requests[7], &local));
    assert!(advertised(&requests[8], &local));
    let launch: Value =
        serde_json::from_slice(&fs::read(records.join("launch.json")).unwrap()).unwrap();
    assert_eq!(
        launch["cwd"],
        root.path().canonicalize().unwrap().to_str().unwrap()
    );
    assert!(
        !launch["env_keys"]
            .as_array()
            .unwrap()
            .iter()
            .any(|key| key == "CYBER_AGENT_PRIMARY_API_KEY")
    );
    let messages = fs::read_to_string(records.join("requests.jsonl")).unwrap();
    let methods = messages
        .lines()
        .map(|line| {
            serde_json::from_str::<Value>(line).unwrap()["method"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect::<Vec<_>>();
    // A handshake-only probe closes after sending its one-way notification.
    // The peer may be reaped before it writes that notification to its log.
    let (probe, rest) = methods.split_at(methods.len() - 10);
    assert!(probe == ["initialize"] || probe == ["initialize", "notifications/initialized"]);
    assert_eq!(
        rest,
        [
            "initialize",
            "notifications/initialized",
            "tools/list",
            "tools/list",
            "initialize",
            "notifications/initialized",
            "tools/list",
            "tools/list",
            "tools/call",
            "tools/call",
        ]
    );
    let other = TemporaryDirectory::new("mcp-isolated-project");
    initialize_project(other.path());
    let output = run_chat(other.path(), &config, "/exit\n", &[]);
    assert!(output.status.success());
    assert_eq!(
        fs::read_to_string(records.join("requests.jsonl")).unwrap(),
        messages
    );
}

#[test]
fn rejected_registration_cannot_persist_an_invalid_schema_or_unbind_a_named_tool() {
    let root = TemporaryDirectory::new("mcp-binding-validation");
    let harness = TemporaryDirectory::new("mcp-binding-validation-config");
    initialize_project(root.path());
    let definition = writing_agent(root.path(), "writer");
    set_remote_exposure(&definition, "hidden");
    let original =
        spawn_responses_server(vec![(200, catalog_response()), (200, catalog_response())]);
    let malformed = spawn_responses_server(vec![(
        200,
        rpc_frame(json!({
            "jsonrpc":"2.0","id":"1","result":{"tools":[
                {"name":"broken","inputSchema":{"type":"array","items":{"type":"string"}}}
            ]}
        })),
    )]);
    let provider = spawn_scripted_responses_server(vec![
        InitialSelection,
        batch(
            "step1",
            &[(
                "controls",
                "tool_search",
                json!({"query":"mcp_register mcp_remove mcp_reload mcp_status mcp_list"}),
            )],
        ),
        batch(
            "step2",
            &[
                (
                    "bad-schema",
                    "mcp_register",
                    http_registration(&malformed.base_url),
                ),
                ("before", "mcp_status", json!({"name":"fixture"})),
                ("manual", "mcp_list", json!({"scope":"session"})),
                (
                    "stage-remove",
                    "mcp_remove",
                    json!({"name":"fixture","scope":"project"}),
                ),
                ("would-unbind", "mcp_reload", json!({"name":"fixture"})),
                ("hidden", "tool_search", json!({"query":local_name()})),
            ],
        ),
        batch(
            "step3",
            &[("after", "mcp_status", json!({"name":"fixture"}))],
        ),
        Response(200, text_response("finished", "step4")),
    ]);
    let config = mcp_config(harness.path(), &provider.base_url, &original.base_url);
    let output = run_chat(
        root.path(),
        &config,
        "Check bindings.\n/exit\n",
        &["--agent", definition.to_str().unwrap()],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let state = reduced_session(
        &Project::discover(root.path()).unwrap(),
        &session_id(root.path()),
    );
    assert_eq!(
        result(&state, "bad-schema").status,
        ToolResultStatus::Failed
    );
    assert_eq!(success(&state, "before")["config_version"], 0);
    assert_eq!(success(&state, "before")["servers"][0]["scope"], "session");
    assert_eq!(success(&state, "manual")["servers"][0]["name"], "fixture");
    assert_eq!(success(&state, "stage-remove")["scope"], "project");
    assert_eq!(
        result(&state, "would-unbind").status,
        ToolResultStatus::Failed
    );
    assert_eq!(success(&state, "hidden")["matches"], json!([]));
    assert_eq!(
        success(&state, "after")["servers"][0]["connection"],
        "ready"
    );
    assert!(
        take_requests(provider, 5, "hidden MCP provider")
            .iter()
            .skip(1)
            .all(|r| !advertises_remote(r))
    );
    let output = run_chat(
        root.path(),
        &config,
        "/exit\n",
        &["--resume", &session_id(root.path())],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let settings = fs::read_to_string(root.path().join(".echidna/mcp.json")).unwrap();
    assert!(!settings.contains(&original.base_url));
    assert!(!settings.contains(&malformed.base_url));
    assert!(
        take_requests(original, 2, "hidden inherited server")
            .iter()
            .all(|r| r["method"] == "tools/list")
    );
    assert_eq!(
        take_requests(malformed, 1, "invalid catalog")[0]["method"],
        "tools/list"
    );
}
