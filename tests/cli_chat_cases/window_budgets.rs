//! Capacity-derived limits through the real CLI and immutable request catalog.

use super::task_context::{
    ScriptedResponse::{InitialSelection, Response},
    selector_candidates, spawn_scripted_responses_server,
};
use super::*;

fn definition(root: &std::path::Path) -> std::path::PathBuf {
    let directory = root.join("window-agent");
    fs::create_dir(&directory).unwrap();
    fs::write(directory.join("persona.md"), "A precise local assistant.").unwrap();
    fs::write(directory.join("work.md"), "Complete the requested task.").unwrap();
    fs::write(
        directory.join("agent.toml"),
        r#"schema_version = 1
id = "window-agent"
name = "Window agent"
[instructions]
persona_file = "persona.md"
work_file = "work.md"
method_files = []
[context]
personal = "none"
project = "none"
memory = "project"
[tools]
read_file = "direct"
run_command = "direct"
memory_read = "direct"
memory_write = "direct"
read_output = "direct"
http_request = "direct"
"#,
    )
    .unwrap();
    directory.join("agent.toml")
}

fn calls(calls: &[(&str, &str, Value)]) -> String {
    let mut events: Vec<_> = calls
        .iter()
        .enumerate()
        .map(|(index, (id, name, args))| {
            json!({"type":"response.output_item.done","output_index":index,"item":{
                "type":"function_call","call_id":id,"name":name,"arguments":args.to_string()
            }})
        })
        .collect();
    events.push(json!({"type":"response.completed","response":{"id":"window-tools"}}));
    events
        .iter()
        .map(|event| format!("data: {event}\n\n"))
        .collect()
}

fn result(request: &Value, call: &str) -> Value {
    let item = request["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["type"] == "function_call_output" && item["call_id"] == call)
        .unwrap_or_else(|| panic!("missing result {call}"));
    let body: Value = serde_json::from_str(item["output"].as_str().unwrap()).unwrap();
    body["output"].clone()
}

fn parameters<'a>(request: &'a Value, name: &str) -> &'a Value {
    &request["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["name"] == name)
        .unwrap()["parameters"]
}

fn project_snapshot(request: &Value) -> Value {
    request["input"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|item| item["content"].as_array().into_iter().flatten())
        .filter_map(|content| serde_json::from_str::<Value>(content["text"].as_str()?).ok())
        .find(|value| value["kind"] == "project_snapshot_full")
        .unwrap()
}

fn contains_input_text(request: &Value, text: &str) -> bool {
    request["input"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|item| item["content"].as_array().into_iter().flatten())
        .any(|content| content["type"] == "input_text" && content["text"] == text)
}

#[test]
fn capacity_window_scales_actual_file_and_command_results_with_the_advertised_catalog() {
    for (window, limit, readback, state_bytes) in [
        (131072, 125830usize, 15729usize, 394usize),
        (272000, 261120usize, 32640usize, 816usize),
    ] {
        let root = TemporaryDirectory::new("window-tool-results");
        initialize_project(root.path());
        let definition = definition(root.path());
        let content = format!("{}END_OF_LARGE_FILE", "abcdefgh".repeat(23000));
        fs::write(root.path().join("large.txt"), &content).unwrap();
        let command_content = format!("{}END_OF_LARGE_FILE", "abcdefgh".repeat(11500));
        fs::write(root.path().join("command.txt"), &command_content).unwrap();
        let server = spawn_scripted_responses_server(vec![
            InitialSelection,
            Response(
                200,
                calls(&[
                    ("window-file", "read_file", json!({"path":"large.txt"})),
                    (
                        "window-command",
                        "run_command",
                        json!({"argv":["/bin/cat","command.txt"]}),
                    ),
                ]),
            ),
            Response(200, text_response("COMPLETE", "window-done")),
        ]);
        let config = write_context_window_config(root.path(), &server.base_url, window);
        let output = run_chat(
            root.path(),
            &config,
            "Read the local file both ways.\n/exit\n",
            &["--agent", definition.to_str().unwrap()],
        );
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        selector_candidates(&f2a_request_body(
            &server.requests,
            "window capacity initial selection",
        ));
        let first = request_body(
            &server
                .requests
                .recv_timeout(Duration::from_secs(10))
                .unwrap(),
        );
        let second = request_body(
            &server
                .requests
                .recv_timeout(Duration::from_secs(10))
                .unwrap(),
        );
        server.join();
        assert_eq!(
            parameters(&first, "read_output")["properties"]["max_bytes"]["maximum"],
            readback
        );
        assert_eq!(
            parameters(&first, "http_request")["properties"]["preview_bytes"]["maximum"],
            readback
        );
        assert_eq!(
            parameters(&first, "memory_write")["allOf"][0]["then"]["properties"]["content"]["maxLength"],
            limit / 2
        );
        let snapshot = project_snapshot(&first);
        assert_eq!(snapshot["snapshot"]["truncated"] == true, window == 131072);
        if window == 131072 {
            assert_eq!(
                snapshot["snapshot"]["rendered_prefix"]
                    .as_str()
                    .unwrap()
                    .len(),
                state_bytes
            );
        } else {
            assert!(snapshot["snapshot"]["file_count"].as_u64().unwrap() >= 2);
        }
        let file = result(&second, "window-file");
        let command = result(&second, "window-command");
        let large = window == 272000;
        let delivered_file = file["content"].as_str().unwrap();
        assert!(delivered_file.len() <= limit);
        assert_eq!(delivered_file == content, large);
        assert_eq!(file["truncated"], !large);
        let delivered_command = command["stdout"].as_str().unwrap();
        assert!(delivered_command.len() <= limit / 2);
        assert_eq!(delivered_command == command_content, large);
        assert_eq!(command["truncated"], !large);
        let project = Project::discover(root.path()).unwrap();
        let state = reduced_session(&project, &session_id(root.path()));
        assert_eq!(state.execution_receipt_count(), 2);
        assert_audits_reconstruct(root.path(), &state);
    }
}

#[test]
fn capacity_core_memory_stays_valid_when_a_smaller_active_tool_budget_rejects_delivery() {
    use super::task_context::ScriptedResponse::ContinueSelection;
    let root = TemporaryDirectory::new("window-core-memory");
    initialize_project(root.path());
    let definition = definition(root.path());
    let content = format!("{}CORE_MEMORY_END", "persistent ".repeat(7200));
    assert!(content.len() > 65536 && content.len() < 131072);
    let server = spawn_scripted_responses_server(vec![
        InitialSelection,
        Response(
            200,
            calls(&[(
                "core-write",
                "memory_write",
                json!({"path":"core.md","content":content,"expected_hash":null,"event_id":"large-core"}),
            )]),
        ),
        Response(200, text_response("SAVED", "large-core-done")),
    ]);
    let config = write_context_window_config(root.path(), &server.base_url, 272000);
    let first = run_chat(
        root.path(),
        &config,
        "Save the core.\n/exit\n",
        &["--agent", definition.to_str().unwrap()],
    );
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    let requests: Vec<_> = server
        .requests
        .try_iter()
        .map(|r| request_body(&r))
        .collect();
    server.join();
    assert_eq!(requests.len(), 3);
    selector_candidates(&requests[0]);
    assert!(contains_input_text(&requests[2], &content));
    let path = root.path().join(".echidna/memory/core.md");
    assert_eq!(fs::read_to_string(&path).unwrap(), content);
    let original_hash = blake3::hash(content.as_bytes());
    let session = session_id(root.path());
    let server = spawn_scripted_responses_server(vec![
        ContinueSelection { usage: None },
        ContinueSelection { usage: None },
        Response(
            200,
            calls(&[(
                "core-read",
                "memory_read",
                json!({"path":"core.md","event_id":"read-small-core"}),
            )]),
        ),
        Response(200, text_response("LIMIT_VISIBLE", "small-core-done")),
    ]);
    let config = write_context_window_config(root.path(), &server.base_url, 131072);
    let resumed = run_chat(
        root.path(),
        &config,
        "Read the saved core.\n/exit\n",
        &["--session", &session],
    );
    assert!(
        resumed.status.success(),
        "{}",
        String::from_utf8_lossy(&resumed.stderr)
    );
    for _ in 0..2 {
        selector_candidates(&f2a_request_body(
            &server.requests,
            "resumed large Core selection",
        ));
    }
    let first = request_body(
        &server
            .requests
            .recv_timeout(Duration::from_secs(10))
            .unwrap(),
    );
    let second = request_body(
        &server
            .requests
            .recv_timeout(Duration::from_secs(10))
            .unwrap(),
    );
    server.join();
    assert!(
        contains_input_text(&first, &content),
        "the explicitly selected Core range remains the complete source fragment"
    );
    assert!(
        result(&second, "core-read")
            .to_string()
            .contains("memory_read_failed")
    );
    assert!(
        result(&second, "core-read")
            .to_string()
            .contains("active Tool limit is 62915")
    );
    assert_eq!(blake3::hash(&fs::read(&path).unwrap()), original_hash);
    let state = reduced_session(&Project::discover(root.path()).unwrap(), &session);
    assert_eq!(state.execution_receipt_count(), 2);
    assert_audits_reconstruct(root.path(), &state);
}

#[test]
fn configured_core_storage_limit_is_shared_by_schema_write_and_context_loading() {
    let root = TemporaryDirectory::new("configured-core-storage");
    initialize_project(root.path());
    let definition = definition(root.path());
    let content = "C".repeat(530_000);
    let server = spawn_scripted_responses_server(vec![
        InitialSelection,
        Response(
            200,
            calls(&[(
                "configured-core-write",
                "memory_write",
                json!({
                    "path":"core.md", "content":content, "expected_hash":null,
                    "event_id":"configured-core",
                }),
            )]),
        ),
        Response(200, text_response("CORE_SAVED", "configured-core-done")),
    ]);
    let config = write_context_window_config(root.path(), &server.base_url, 2_000_000);
    let mut configuration = fs::read_to_string(&config).unwrap();
    configuration.push_str("\n[runtime.context_budget]\nmax_core_file_bytes = 1048576\n");
    fs::write(&config, configuration).unwrap();
    let output = run_chat(
        root.path(),
        &config,
        "Save the core.\n/memory\n/exit\n",
        &["--agent", definition.to_str().unwrap()],
    );
    assert!(
        output.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    selector_candidates(&f2a_request_body(
        &server.requests,
        "configured Core initial selection",
    ));
    let first = request_body(
        &server
            .requests
            .recv_timeout(Duration::from_secs(10))
            .unwrap(),
    );
    let second = request_body(
        &server
            .requests
            .recv_timeout(Duration::from_secs(10))
            .unwrap(),
    );
    server.join();
    assert_eq!(
        parameters(&first, "memory_write")["allOf"][0]["then"]["properties"]["content"]["maxLength"],
        960_000
    );
    assert!(contains_input_text(&second, &content));
    assert_eq!(
        fs::read_to_string(root.path().join(".echidna/memory/core.md")).unwrap(),
        content
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("530000"));
}

#[test]
fn paged_file_result_can_be_read_across_the_blob_boundary_without_reexecution() {
    let root = TemporaryDirectory::new("window-json-pages");
    initialize_project(root.path());
    let definition = definition(root.path());
    // Quoted CSV fits the file read policy. Escaping it for the JSON result
    // would exceed the per-call share of a two-call batch.
    let rows = "\"abc\"\n".repeat(145_000);
    fs::write(root.path().join("rows.csv"), &rows).unwrap();
    fs::write(root.path().join("note.txt"), "ok").unwrap();
    let bytes = serde_json::to_vec(&json!({
        "path":"rows.csv", "content":rows, "original_bytes":rows.len(), "selected_bytes":rows.len(),
        "truncated":false, "start_line":null, "end_line":null
    }))
    .unwrap();
    let split = 1024 * 1024;
    let ids = bytes
        .chunks(split)
        .map(|chunk| format!("{:x}", Sha256::digest(chunk)))
        .collect::<Vec<_>>();
    assert_eq!(ids.len(), 2);
    let server = spawn_scripted_responses_server(vec![
        InitialSelection,
        Response(
            200,
            calls(&[
                ("rows", "read_file", json!({"path":"rows.csv"})),
                ("note", "read_file", json!({"path":"note.txt"})),
            ]),
        ),
        Response(
            200,
            calls(&[
                (
                    "tail",
                    "read_output",
                    json!({"blob_id":ids[0],"offset":split-12,"max_bytes":12}),
                ),
                (
                    "head",
                    "read_output",
                    json!({"blob_id":ids[1],"max_bytes":12}),
                ),
            ]),
        ),
        Response(200, text_response("Read the requested range.", "page-done")),
    ]);
    let config = write_context_window_config(root.path(), &server.base_url, 1_048_576);
    let output = run_chat(
        root.path(),
        &config,
        "Inspect the CSV and note.\n/exit\n",
        &["--agent", definition.to_str().unwrap()],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let requests = server
        .requests
        .try_iter()
        .map(|r| request_body(&r))
        .collect::<Vec<_>>();
    server.join();
    assert_eq!(requests.len(), 4);
    let rows = result(&requests[2], "rows");
    assert_eq!(rows["truncated"], true);
    assert_eq!(rows["result_blobs"], json!(ids));
    assert!(bytes.starts_with(rows["preview"].as_str().unwrap().as_bytes()));
    assert_eq!(result(&requests[2], "note")["content"], "ok");
    let tail = result(&requests[3], "tail");
    let head = result(&requests[3], "head");
    assert_eq!(tail["next_offset"], split);
    assert_eq!(tail["has_more"], false);
    assert_eq!(head["next_offset"], 12);
    assert_eq!(head["has_more"], true);
    assert_eq!(
        [
            tail["text"].as_str().unwrap(),
            head["text"].as_str().unwrap()
        ]
        .concat()
        .as_bytes(),
        &bytes[split - 12..split + 12]
    );
    let state = reduced_session(
        &Project::discover(root.path()).unwrap(),
        &session_id(root.path()),
    );
    assert_eq!(state.execution_receipt_count(), 4);
    assert_audits_reconstruct(root.path(), &state);
}

#[test]
fn control_bytes_fit_command_and_readback_budgets_without_changing_the_capture() {
    use base64::{Engine, engine::general_purpose::STANDARD};
    let root = TemporaryDirectory::new("encoded-output");
    initialize_project(root.path());
    let agent = definition(root.path());
    for name in ["first", "second"] {
        fs::write(root.path().join(name), "a".repeat(220_000)).unwrap();
    }
    let bytes = vec![0u8; 100_000];
    fs::write(root.path().join("raw"), &bytes).unwrap();
    let blob = format!("{:x}", Sha256::digest(&bytes));
    let server = spawn_scripted_responses_server(vec![
        InitialSelection,
        Response(
            200,
            calls(&[
                ("first", "read_file", json!({"path":"first"})),
                ("second", "read_file", json!({"path":"second"})),
            ]),
        ),
        Response(
            200,
            calls(&[("produce", "run_command", json!({"argv":["/bin/cat","raw"]}))]),
        ),
        Response(
            200,
            calls(&[(
                "page",
                "read_output",
                json!({"blob_id":blob,"max_bytes":32640,"offset":123}),
            )]),
        ),
        Response(200, text_response("DONE", "encoded-output-done")),
    ]);
    let config = write_context_window_config(root.path(), &server.base_url, 272_000);
    manual_compaction(&config);
    let output = run_chat(
        root.path(),
        &config,
        "Inspect the two documents and captured bytes.\n/exit\n",
        &["--agent", agent.to_str().unwrap()],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let requests = server
        .requests
        .try_iter()
        .map(|raw| request_body(&raw))
        .collect::<Vec<_>>();
    server.join();
    assert_eq!(requests.len(), 5);
    let command = result(&requests[3], "produce");
    assert_eq!(command["truncated"], true);
    assert!(
        command["stdout"]
            .as_str()
            .unwrap()
            .contains("[...retained prefix...]")
    );
    assert!(serde_json::to_vec(&command["stdout"]).unwrap().len() <= 130560 + 2);
    assert_eq!(command["output_captures"][0]["blob_id"], blob);
    assert_eq!(
        fs::read(
            root.path()
                .join(".echidna/artifacts/blobs/sha256")
                .join(blob)
        )
        .unwrap(),
        bytes
    );
    let page = result(&requests[4], "page");
    let count = page["text"].as_str().unwrap().len();
    assert!((1..32640).contains(&count));
    assert_eq!(page["next_offset"], 123 + count);
    assert_eq!(page["has_more"], true);
    assert_eq!(
        STANDARD
            .decode(page["data_base64"].as_str().unwrap())
            .unwrap(),
        bytes[123..123 + count]
    );
    let state = reduced_session(
        &Project::discover(root.path()).unwrap(),
        &session_id(root.path()),
    );
    assert_eq!(state.execution_receipt_count(), 4);
    assert_audits_reconstruct(root.path(), &state);
}

#[test]
fn result_pages_require_access_to_read_output_in_the_current_tool_plan() {
    for (exposure, paged) in [
        ("", false),
        ("read_output = \"deferred\"\ntool_search = \"direct\"", true),
        ("read_output = \"direct\"", true),
    ] {
        let root = TemporaryDirectory::new("page-availability");
        initialize_project(root.path());
        let agent = definition(root.path());
        let manifest = fs::read_to_string(&agent).unwrap();
        fs::write(
            &agent,
            manifest.replace("read_output = \"direct\"", exposure),
        )
        .unwrap();
        let data = "\"".repeat(180_000);
        fs::write(root.path().join("doc"), &data).unwrap();
        fs::write(root.path().join("note"), "ok").unwrap();
        let server = spawn_scripted_responses_server(vec![
            InitialSelection,
            Response(
                200,
                calls(&[
                    ("doc", "read_file", json!({"path":"doc"})),
                    ("note", "read_file", json!({"path":"note"})),
                ]),
            ),
            Response(200, text_response("ALL-DONE", "done")),
        ]);
        let config = write_context_window_config(root.path(), &server.base_url, 272_000);
        let output = run_chat(
            root.path(),
            &config,
            "Inspect both files.\n/exit\n",
            &["--agent", agent.to_str().unwrap()],
        );
        assert!(
            output.status.success(),
            "{exposure}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let requests = server
            .requests
            .try_iter()
            .map(|raw| request_body(&raw))
            .collect::<Vec<_>>();
        server.join();
        assert_eq!(requests.len(), 3);
        let doc = result(&requests[2], "doc");
        assert_eq!(doc["result_blobs"].is_array(), paged, "{exposure}");
        if paged {
            assert_eq!(doc["read_with"], "read_output");
        } else {
            assert_eq!(doc["content"].as_str(), Some(data.as_str()));
        }
        assert_eq!(result(&requests[2], "note")["content"], "ok");
    }
}

#[test]
fn capacity_readback_admits_the_active_limit_and_uses_the_scaled_default() {
    for (window, default_bytes, extended) in [(131072, 3933, false), (272000, 8160, true)] {
        let root = TemporaryDirectory::new("window-readback");
        initialize_project(root.path());
        let definition = definition(root.path());
        let bytes = "raw output\n".repeat(3000);
        fs::write(root.path().join("output.txt"), &bytes).unwrap();
        let blob_id = format!("{:x}", Sha256::digest(bytes.as_bytes()));
        let server = spawn_scripted_responses_server(vec![
            InitialSelection,
            Response(
                200,
                calls(&[(
                    "produce",
                    "run_command",
                    json!({"argv":["/bin/cat","output.txt"]}),
                )]),
            ),
            Response(
                200,
                calls(&[
                    (
                        "read-extended",
                        "read_output",
                        json!({"blob_id":blob_id,"max_bytes":24000}),
                    ),
                    ("read-default", "read_output", json!({"blob_id":blob_id})),
                ]),
            ),
            Response(200, text_response("READBACK_DONE", "readback-done")),
        ]);
        let config = write_context_window_config(root.path(), &server.base_url, window);
        let output = run_chat(
            root.path(),
            &config,
            "Read the captured bytes.\n/exit\n",
            &["--agent", definition.to_str().unwrap()],
        );
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let requests: Vec<_> = server
            .requests
            .try_iter()
            .map(|request| request_body(&request))
            .collect();
        server.join();
        assert_eq!(requests.len(), 4);
        selector_candidates(&requests[0]);
        let exact = result(&requests[3], "read-extended");
        if extended {
            assert_eq!(exact["text"].as_str().unwrap().len(), 24000);
            assert_eq!(exact["next_offset"], 24000);
        } else {
            assert!(exact.to_string().contains("15729"));
        }
        let default = result(&requests[3], "read-default");
        assert_eq!(default["text"].as_str().unwrap().len(), default_bytes);
        assert_eq!(default["has_more"], true);
        let state = reduced_session(
            &Project::discover(root.path()).unwrap(),
            &session_id(root.path()),
        );
        assert_eq!(
            state.execution_receipt_count(),
            if extended { 3 } else { 2 }
        );
        assert_audits_reconstruct(root.path(), &state);
    }
}

#[test]
fn capacity_compaction_keeps_configured_references_and_task_summary_resumes_under_a_smaller_window()
{
    for window in [131072, 272000] {
        let root = TemporaryDirectory::new("window-compaction");
        initialize_project(root.path());
        let definition = definition(root.path());
        use super::task_context::ScriptedResponse::{ContinueSelection, SelectionDecision};
        let mut steps = vec![InitialSelection];
        for index in 0..20 {
            if index > 0 {
                steps.push(ContinueSelection { usage: None });
            }
            steps.push(Response(
                200,
                text_response(
                    &format!("ANSWER_{index} {}", "continuation ".repeat(1000)),
                    &format!("turn-{index}"),
                ),
            ));
        }
        steps.push(Response(
            200,
            compaction_summary_response(
                &"p".repeat(if window == 272000 { 3072 } else { 1536 }),
                "capacity-summary",
            ),
        ));
        let server = spawn_scripted_responses_server(steps);
        let config = write_context_window_config(root.path(), &server.base_url, window);
        let mut input: String = (0..20).map(|index| format!("Task {index}\n")).collect();
        input.push_str("/compact\n/exit\n");
        let output = run_chat(
            root.path(),
            &config,
            &input,
            &["--agent", definition.to_str().unwrap()],
        );
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(server.requests.try_iter().count(), 41);
        server.join();
        let session = session_id(root.path());
        let state = reduced_session(&Project::discover(root.path()).unwrap(), &session);
        let summary = serde_json::to_value(state.latest_compaction().unwrap().summary()).unwrap();
        let large = window == 272000;
        assert_eq!(summary["schema_version"], 7);
        assert_eq!(
            summary["task_references"]["history_event_refs"]
                .as_array()
                .unwrap()
                .len(),
            40
        );
        assert_eq!(
            summary["narrative"]["concise_progress"]
                .as_str()
                .unwrap()
                .len(),
            if large { 3072 } else { 1536 }
        );
        if large {
            assert_eq!(summary["byte_limit"], 16320);
            let server = spawn_scripted_responses_server(vec![
                SelectionDecision(super::automatic_compaction::continue_from_selected_summary),
                SelectionDecision(super::automatic_compaction::continue_from_selected_summary),
                Response(200, text_response("RESUMED_TASK_SUMMARY", "small-resume")),
            ]);
            let config = write_context_window_config(root.path(), &server.base_url, 131072);
            let output = run_chat(
                root.path(),
                &config,
                "Continue from the saved summary.\n/exit\n",
                &["--session", &session],
            );
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            for _ in 0..3 {
                server
                    .requests
                    .recv_timeout(Duration::from_secs(10))
                    .unwrap();
            }
            server.join();
            let state = reduced_session(&Project::discover(root.path()).unwrap(), &session);
            assert_eq!(
                serde_json::to_value(state.latest_compaction().unwrap().summary()).unwrap(),
                summary
            );
        }
    }
}
