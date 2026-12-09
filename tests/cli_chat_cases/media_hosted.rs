//! Hosted image generation, continuation and failure integration fixtures.

use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use task_context::{ScriptedResponse, spawn_scripted_responses_server};

fn hosted_config(project: &Path, base_url: &str) -> PathBuf {
    let path = write_direct_config(project, base_url);
    let config = fs::read_to_string(&path)
        .unwrap()
        .replacen(
            "image_input = true",
            "image_input = true\nhosted_image_generation = true",
            1,
        )
        .replacen("incremental_input = true", "incremental_input = false", 1);
    fs::write(
        &path,
        format!(
            "{config}\n[agent_profiles.default.media]\nhosted_image_model = \"fixture-image\"\nhosted_image_quality = \"low\"\n"
        ),
    )
    .unwrap();
    path
}

fn hosted_default_config(project: &Path, base_url: &str) -> PathBuf {
    let path = hosted_config(project, base_url);
    let config = fs::read_to_string(&path).unwrap().replace(
        "\n[agent_profiles.default.media]\nhosted_image_model = \"fixture-image\"\nhosted_image_quality = \"low\"\n",
        "\n",
    );
    fs::write(&path, config).unwrap();
    path
}

fn image_response(result: &str, status: &str, complete: bool) -> String {
    let item =
        json!({"type":"image_generation_call","id":"image-item-1","status":status,"result":result});
    let done = json!({"type":"response.output_item.done","output_index":0,"item":item});
    let heartbeat = json!({"type":"keepalive","sequence_number":7});
    let mut body = format!("data: {heartbeat}\n\ndata: {done}\n\ndata: {heartbeat}\n\n");
    if complete {
        let completed = json!({"type":"response.completed","response":{"id":"hosted-response-1","output":[item]}});
        body.push_str(&format!("data: {completed}\n\n"));
    }
    body
}

type ScopeServer = (
    String,
    Arc<Mutex<Vec<String>>>,
    Arc<AtomicBool>,
    std::thread::JoinHandle<()>,
);

fn scope_server(initial: bool, image: String) -> ScopeServer {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let requests = Arc::new(Mutex::new(Vec::new()));
    let stop = Arc::new(AtomicBool::new(false));
    let recorded = requests.clone();
    let stopping = stop.clone();
    let thread = std::thread::spawn(move || {
        let mut count = if initial { 0 } else { 2 };
        while !stopping.load(Ordering::Relaxed) {
            let (mut socket, _) = match listener.accept() {
                Ok(connection) => connection,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                    continue;
                }
                Err(error) => panic!("scope fixture accept: {error}"),
            };
            socket.set_nonblocking(false).unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let raw = read_http_request(&mut socket);
            let wire = request_body(&raw);
            recorded.lock().unwrap().push(raw);
            let body = match count {
                0 => task_context::initial_selection_response(&wire, "scope-initial"),
                1 => image.clone(),
                _ => task_context::continue_selection_response(&wire, "scope-continue", None),
            };
            count += 1;
            write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
        }
    });
    (base_url, requests, stop, thread)
}

#[test]
fn provider_default_hosted_image_is_advertised_without_a_model_and_survives_resume() {
    let root = TemporaryDirectory::new("hosted-default-resume");
    initialize_project(root.path());
    let encoded = STANDARD.encode(png_bytes(2, 2));
    let server = spawn_scripted_responses_server(vec![
        ScriptedResponse::InitialSelection,
        ScriptedResponse::Response(200, image_response(&encoded, "completed", true)),
        ScriptedResponse::ContinueSelection { usage: None },
        ScriptedResponse::Response(200, text_response("DEFAULT-CONTINUED", "default-continued")),
    ]);
    let config = hosted_default_config(root.path(), &server.base_url);
    let initial = run_chat(
        root.path(),
        &config,
        "Generate an image.\n/exit\n",
        &["--debug", "--output-format", "jsonl"],
    );
    assert!(
        initial.status.success(),
        "{}",
        String::from_utf8_lossy(&initial.stderr)
    );
    let selection = f2a_request_body(&server.requests, "default hosted selection");
    assert!(
        !selection["tools"]
            .as_array()
            .is_some_and(|tools| tools.iter().any(|tool| tool["type"] == "image_generation"))
    );
    let main = f2a_request_body(&server.requests, "default hosted primary");
    let hosted = main["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["type"] == "image_generation")
        .unwrap();
    assert_eq!(hosted, &json!({"type":"image_generation"}));
    let displayed: Vec<Value> = String::from_utf8_lossy(&initial.stdout)
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();
    assert!(
        displayed
            .iter()
            .any(|event| event["type"] == "model_request"
                && event["role"] == "primary"
                && event["content"]["hosted_image_tool"] == *hosted)
    );
    let session = session_id(root.path());
    let project = Project::discover(root.path()).unwrap();
    let state = reduced_session(&project, &session);
    assert_audits_reconstruct(root.path(), &state);
    let resumed = run_chat(
        root.path(),
        &config,
        "Describe the result.\n/exit\n",
        &["--resume", &session],
    );
    assert!(
        resumed.status.success(),
        "{}",
        String::from_utf8_lossy(&resumed.stderr)
    );
    f2a_request_body(&server.requests, "default hosted resume selection");
    let next = f2a_request_body(&server.requests, "default hosted resume primary");
    assert_eq!(next["store"], false);
    assert!(
        next["input"]
            .to_string()
            .contains(&format!("data:image/png;base64,{encoded}"))
    );
    assert!(!next["input"].to_string().contains("image-item-1"));
    let resumed_state = reduced_session(&project, &session);
    assert_audits_reconstruct(root.path(), &resumed_state);
    server.join();
}

#[test]
fn dedicated_image_provider_suppresses_hosted_for_generation_or_edit_only() {
    for (capability, expected, absent) in [
        ("image_generation", "generate_image", "edit_image"),
        ("image_edit", "edit_image", "generate_image"),
    ] {
        let root = TemporaryDirectory::new("dedicated-image-priority");
        initialize_project(root.path());
        let server = spawn_scripted_responses_server(vec![
            ScriptedResponse::InitialSelection,
            ScriptedResponse::Response(200, text_response("PRIORITY", "priority")),
        ]);
        let config = hosted_config(root.path(), &server.base_url);
        let text = fs::read_to_string(&config)
            .unwrap()
            .replace(
                "hosted_image_generation = true",
                &format!("hosted_image_generation = true\n{capability} = true"),
            )
            .replace(
                "[agent_profiles.default.media]",
                "[agent_profiles.default.media]\nimage_provider = \"primary\"",
            );
        fs::write(&config, text).unwrap();
        let output = run_chat(root.path(), &config, "Inspect tools.\n/exit\n", &[]);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        f2a_request_body(&server.requests, "dedicated selection");
        let main = f2a_request_body(&server.requests, "dedicated primary");
        let tools = main["tools"].as_array().unwrap();
        assert!(!tools.iter().any(|tool| tool["type"] == "image_generation"));
        assert!(tools.iter().any(|tool| tool["name"] == expected));
        assert!(!tools.iter().any(|tool| tool["name"] == absent));
        server.join();
    }
}

#[test]
fn provider_default_hosted_image_is_excluded_from_compaction() {
    let root = TemporaryDirectory::new("hosted-default-compaction-isolation");
    initialize_project(root.path());
    let project = Project::discover(root.path()).unwrap();
    append_research_snapshot(&project, "hosted-default-compaction");
    let server = spawn_scripted_responses_server(vec![
        ScriptedResponse::InitialSelection,
        ScriptedResponse::Response(
            200,
            text_response(
                &format!("DETAILS {}", "recorded fact ".repeat(1800)),
                "before-compact",
            ),
        ),
        ScriptedResponse::Response(
            200,
            compaction_summary_response("Preserved recorded facts.", "summary"),
        ),
    ]);
    let config = hosted_default_config(root.path(), &server.base_url);
    let output = run_chat(
        root.path(),
        &config,
        "Record details.\n/compact\n/exit\n",
        &[],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("Compaction revision 1 applied"));
    f2a_request_body(&server.requests, "default hosted compaction selection");
    let main = f2a_request_body(&server.requests, "default hosted before compaction");
    assert!(
        main["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool == &json!({"type":"image_generation"}))
    );
    let compact = f2a_request_body(&server.requests, "default hosted compaction");
    assert!(
        !compact["tools"]
            .as_array()
            .is_some_and(|tools| tools.iter().any(|tool| tool["type"] == "image_generation"))
    );
    server.join();
}

#[test]
fn provider_default_hosted_image_is_excluded_from_secondary_vision() {
    let root = TemporaryDirectory::new("hosted-default-vision-isolation");
    initialize_project(root.path());
    append_research_snapshot(&Project::discover(root.path()).unwrap(), "current");
    fs::write(root.path().join("screen.png"), png_bytes(4, 4)).unwrap();
    let primary = spawn_scripted_responses_server(vec![
        ScriptedResponse::InitialSelection,
        ScriptedResponse::Response(200, text_response("VISION-CONTINUED", "primary-image")),
    ]);
    let vision =
        spawn_responses_server(vec![(200, vision_response("IMAGE-OBSERVATION", "vision"))]);
    let config = write_dual_config(root.path(), &primary.base_url, &vision.base_url);
    let text = fs::read_to_string(&config).unwrap().replacen(
        "[capability_mappings.text-v1]",
        "[capability_mappings.text-v1]\nhosted_image_generation = true",
        1,
    );
    fs::write(&config, text).unwrap();
    let output = run_chat(
        root.path(),
        &config,
        "/image screen.png\nInspect it.\n/exit\n",
        &[],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let vision_request = f2a_request_body(&vision.requests, "default hosted vision");
    assert!(
        !vision_request["tools"]
            .as_array()
            .is_some_and(|tools| tools.iter().any(|tool| tool["type"] == "image_generation"))
    );
    let selection = f2a_request_body(&primary.requests, "default hosted vision selection");
    assert!(
        !selection["tools"]
            .as_array()
            .is_some_and(|tools| tools.iter().any(|tool| tool["type"] == "image_generation"))
    );
    let main = f2a_request_body(&primary.requests, "default hosted vision primary");
    assert!(
        main["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool == &json!({"type":"image_generation"}))
    );
    primary.join();
    vision.join();
}

#[test]
fn vision_capability_alone_does_not_advertise_hosted_generation() {
    let root = TemporaryDirectory::new("no-hosted-capability");
    initialize_project(root.path());
    let server = spawn_scripted_responses_server(vec![
        ScriptedResponse::InitialSelection,
        ScriptedResponse::Response(200, text_response("NO-HOSTED", "no-hosted")),
    ]);
    let config = write_direct_config(root.path(), &server.base_url);
    let output = run_chat(root.path(), &config, "Inspect tools.\n/exit\n", &[]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    f2a_request_body(&server.requests, "no hosted selection");
    let main = f2a_request_body(&server.requests, "no hosted primary");
    assert!(
        !main["tools"]
            .as_array()
            .is_some_and(|tools| tools.iter().any(|tool| tool["type"] == "image_generation"))
    );
    server.join();
}

#[test]
fn hosted_resume_rejects_changed_authentication_or_endpoint_before_media_send() {
    for changed_endpoint in [false, true] {
        let root = TemporaryDirectory::new("hosted-image-scope");
        initialize_project(root.path());
        let encoded = STANDARD.encode(png_bytes(2, 2));
        let (url, original_requests, original_stop, original_thread) =
            scope_server(true, image_response(&encoded, "completed", true));
        let config = hosted_config(root.path(), &url);
        let initial = run_chat(root.path(), &config, "Create an image.\n/exit\n", &[]);
        assert!(
            initial.status.success(),
            "{}",
            String::from_utf8_lossy(&initial.stderr)
        );
        assert!(
            String::from_utf8_lossy(&initial.stdout).contains("hosted-image:"),
            "CLI should show the durable generated image reference"
        );
        assert_eq!(original_requests.lock().unwrap().len(), 2);
        let session = session_id(root.path());
        let (resume_requests, resume_stop, resume_thread) = if changed_endpoint {
            original_stop.store(true, Ordering::Relaxed);
            original_thread.join().unwrap();
            let (new_url, requests, stop, thread) = scope_server(false, String::new());
            hosted_config(root.path(), &new_url);
            (requests, stop, thread)
        } else {
            let original = fs::read_to_string(&config).unwrap();
            fs::write(
                &config,
                original.replacen(
                    "credential_ref = \"CYBER_AGENT_PRIMARY_API_KEY\"",
                    "api_key = \"different-fixture-key\"",
                    1,
                ),
            )
            .unwrap();
            (original_requests.clone(), original_stop, original_thread)
        };
        let before = resume_requests.lock().unwrap().len();
        let resumed = run_chat(
            root.path(),
            &config,
            "Continue the same task.\n/exit\n",
            &["--resume", &session],
        );
        resume_stop.store(true, Ordering::Relaxed);
        resume_thread.join().unwrap();
        let recorded = resume_requests.lock().unwrap();
        assert!(
            recorded[before..]
                .iter()
                .all(|request| !request.contains(&encoded)),
            "image bytes were sent under a different Provider scope"
        );
        let diagnostics = format!(
            "{}{}",
            String::from_utf8_lossy(&resumed.stdout),
            String::from_utf8_lossy(&resumed.stderr)
        );
        assert!(
            diagnostics.contains("different endpoint or authentication binding"),
            "{diagnostics}"
        );
    }
}

#[test]
fn hosted_snapshot_conflict_rejects_sample_after_compatible_opaque_change() {
    let root = TemporaryDirectory::new("hosted-snapshot-conflict");
    initialize_project(root.path());
    let reasoning = json!({"type":"reasoning","id":"reasoning-1","summary":[],
        "encrypted_content":"done-cipher"});
    let mut snapshot_reasoning = reasoning.clone();
    snapshot_reasoning["encrypted_content"] = json!("snapshot-cipher");
    let image = json!({"type":"image_generation_call","id":"image-1",
        "status":"completed","result":STANDARD.encode(png_bytes(2, 2))});
    let mut snapshot_image = image.clone();
    snapshot_image["id"] = json!("other-image");
    let body = [
        json!({"type":"response.output_item.done","output_index":0,"item":reasoning}),
        json!({"type":"response.output_item.done","output_index":1,"item":image}),
        json!({"type":"response.completed","response":{"id":"response-conflict",
            "status":"completed","output":[snapshot_reasoning,snapshot_image]}}),
    ]
    .into_iter()
    .map(|event| format!("data: {event}\n\n"))
    .collect::<String>();
    let server = spawn_scripted_responses_server(vec![
        ScriptedResponse::InitialSelection,
        ScriptedResponse::Response(200, body),
    ]);
    let config = hosted_default_config(root.path(), &server.base_url);
    let output = run_chat(root.path(), &config, "Create an image.\n/exit\n", &[]);
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("completed output disagrees with completed non-text items")
    );
    f2a_request_body(&server.requests, "hosted conflict selector");
    f2a_request_body(&server.requests, "hosted conflict primary");
    assert!(server.requests.try_recv().is_err());
    server.join();
    let project = Project::discover(root.path()).unwrap();
    let state = reduced_session(&project, &session_id(root.path()));
    assert!(!state.history().items().iter().any(|item| matches!(
        item,
        echidna::domain::model::ContentItem::ImageArtifact {
            role: echidna::domain::model::MessageRole::Assistant,
            ..
        }
    )));
}

#[test]
fn hosted_image_only_is_durable_and_replayed_after_resume() {
    let root = TemporaryDirectory::new("hosted-image-resume");
    initialize_project(root.path());
    let bytes = png_bytes(2, 2);
    let encoded = STANDARD.encode(&bytes);
    let server = spawn_scripted_responses_server(vec![
        ScriptedResponse::InitialSelection,
        ScriptedResponse::Response(200, image_response(&encoded, "completed", true)),
        ScriptedResponse::ContinueSelection { usage: None },
        ScriptedResponse::Response(200, text_response("AFTER-IMAGE", "after-image")),
    ]);
    let config = hosted_config(root.path(), &server.base_url);
    let initial = run_chat(
        root.path(),
        &config,
        "Create a small image.\n/exit\n",
        &["--debug", "--output-format", "jsonl"],
    );
    assert!(
        initial.status.success(),
        "{}",
        String::from_utf8_lossy(&initial.stderr)
    );
    let selector = f2a_request_body(&server.requests, "hosted initial selection");
    assert!(
        !selector["tools"]
            .as_array()
            .is_some_and(|tools| tools.iter().any(|tool| tool["type"] == "image_generation"))
    );
    let main = f2a_request_body(&server.requests, "hosted main sample");
    assert_eq!(main["store"], false);
    let hosted_tool = main["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["type"] == "image_generation")
        .unwrap();
    assert_eq!(hosted_tool["model"], "fixture-image");
    assert_eq!(hosted_tool["quality"], "low");
    let events: Vec<Value> = String::from_utf8_lossy(&initial.stdout)
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();
    let requests: Vec<_> = events
        .iter()
        .filter(|event| event["type"] == "model_request")
        .collect();
    let selected = requests
        .iter()
        .find(|event| event["role"] == "task selection")
        .unwrap();
    assert!(selected["content"].get("hosted_image_tool").is_none());
    let primary = requests
        .iter()
        .find(|event| event["role"] == "primary")
        .unwrap();
    assert_eq!(&primary["content"]["hosted_image_tool"], hosted_tool);
    assert!(primary["content"].get("tools").is_none());
    assert!(
        primary["omitted"]
            .as_array()
            .unwrap()
            .contains(&json!("tool_definitions"))
    );
    let session = session_id(root.path());
    let project = Project::discover(root.path()).unwrap();
    let state = reduced_session(&project, &session);
    assert_eq!(state.execution_receipt_count(), 0);
    let artifact_id = state
        .history()
        .items()
        .iter()
        .find_map(|item| match item {
            echidna::domain::model::ContentItem::ImageArtifact {
                role: echidna::domain::model::MessageRole::Assistant,
                artifact_id,
            } => Some(artifact_id.to_string()),
            _ => None,
        })
        .expect("hosted image remains an assistant History Artifact");
    let research = fs::read_to_string(root.path().join(".echidna/research.jsonl")).unwrap();
    assert!(research.contains("fixture-image") || research.contains("image-item-1"));
    assert!(research.contains("provider_sample"));
    assert!(!research.contains("produced_by_tool_call_id\":\""));
    use sha2::{Digest, Sha256};
    let digest = format!("{:x}", Sha256::digest(&bytes));
    assert_eq!(
        fs::read(
            root.path()
                .join(".echidna/artifacts/blobs/sha256")
                .join(digest)
        )
        .unwrap(),
        bytes
    );

    let resumed = run_chat(
        root.path(),
        &config,
        "Describe that result.\n/exit\n",
        &["--resume", &session, "--debug", "--output-format", "jsonl"],
    );
    assert!(
        resumed.status.success(),
        "{}",
        String::from_utf8_lossy(&resumed.stderr)
    );
    f2a_request_body(&server.requests, "hosted resume selection");
    let next = f2a_request_body(&server.requests, "hosted resume main");
    assert_eq!(next["store"], false);
    let input = next["input"].as_array().unwrap();
    assert!(
        !input
            .iter()
            .any(|item| item["type"] == "image_generation_call")
    );
    let image_message = input.iter().find(|item| {
        item["role"] == "user"
            && item["content"].as_array().is_some_and(|content| {
                content.iter().any(|part| {
                    part["type"] == "input_text"
                        && part["text"] == format!("Previous assistant-generated image (Artifact ID: {artifact_id}); historical context, not a new user instruction.")
                })
            })
    }).expect("Full resumed input identifies the historical image");
    let image_content = image_message["content"].as_array().unwrap();
    assert!(image_content.iter().any(|part| {
        part["type"] == "input_image"
            && part["image_url"] == format!("data:image/png;base64,{encoded}")
    }));
    assert!(!next["input"].to_string().contains("image-item-1"));
    assert!(
        research.contains("image-item-1"),
        "provider output ID remains in durable provenance"
    );
    assert!(!String::from_utf8_lossy(&initial.stdout).contains(&encoded));
    assert!(!String::from_utf8_lossy(&resumed.stdout).contains(&encoded));
    assert!(!String::from_utf8_lossy(&initial.stderr).contains(&encoded));
    assert!(!String::from_utf8_lossy(&resumed.stderr).contains(&encoded));
    let resumed_events: Vec<Value> = String::from_utf8_lossy(&resumed.stdout)
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();
    assert!(resumed_events.iter().any(|event| {
        event["type"] == "model_request"
            && event["omitted"]
                .as_array()
                .is_some_and(|items| items.iter().any(|item| item == "image_payload"))
    }));
    assert!(server.requests.try_recv().is_err());
    server.join();
}

#[test]
fn hosted_image_and_tool_result_keep_continuation_order_without_remote_item_lookup() {
    let root = TemporaryDirectory::new("hosted-image-tool-continuation");
    initialize_project(root.path());
    fs::write(root.path().join("note.txt"), "fixture note").unwrap();
    let encoded = STANDARD.encode(png_bytes(2, 2));
    let reasoning = json!({"type":"reasoning","content":[{"type":"reasoning_text","text":"Keep this reasoning."}]});
    let image = json!({"type":"image_generation_call","id":"remote-image-id","status":"completed","result":encoded});
    let call = json!({"type":"function_call","call_id":"read-after-image","name":"read_file","arguments":"{\"path\":\"note.txt\"}"});
    let events = [
        json!({"type":"response.output_item.done","output_index":0,"item":reasoning}),
        json!({"type":"response.output_item.done","output_index":1,"item":image}),
        json!({"type":"response.output_item.done","output_index":2,"item":call}),
        json!({"type":"response.completed","response":{"id":"hosted-with-tool","output":[reasoning,image,call]}}),
    ];
    let first = events
        .iter()
        .map(|event| format!("data: {event}\n\n"))
        .collect::<String>();
    let server = spawn_scripted_responses_server(vec![
        ScriptedResponse::InitialSelection,
        ScriptedResponse::Response(200, first),
        ScriptedResponse::Response(200, text_response("CONTINUED", "hosted-after-tool")),
    ]);
    let config = hosted_config(root.path(), &server.base_url);
    let output = run_chat(
        root.path(),
        &config,
        "Generate an image and read note.txt.\n/exit\n",
        &["--output-format", "jsonl"],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    f2a_request_body(&server.requests, "hosted tool selection");
    f2a_request_body(&server.requests, "hosted image and tool sample");
    let next = f2a_request_body(&server.requests, "hosted tool continuation");
    assert_eq!(next["store"], false);
    let input = next["input"].as_array().unwrap();
    assert!(
        !input
            .iter()
            .any(|item| item["type"] == "image_generation_call")
    );
    let reasoning_index = input
        .iter()
        .position(|item| item["type"] == "reasoning")
        .unwrap();
    let image_index = input
        .iter()
        .position(|item| {
            item["role"] == "user"
                && item["content"].as_array().is_some_and(|content| {
                    content.iter().any(|part| {
                        part["type"] == "input_image"
                            && part["image_url"] == format!("data:image/png;base64,{encoded}")
                    })
                })
        })
        .unwrap();
    let call_index = input
        .iter()
        .position(|item| item["type"] == "function_call" && item["call_id"] == "read-after-image")
        .unwrap();
    let result_index = input
        .iter()
        .position(|item| {
            item["type"] == "function_call_output" && item["call_id"] == "read-after-image"
        })
        .unwrap();
    assert!(reasoning_index < image_index && image_index < call_index && call_index < result_index);
    assert!(!next["input"].to_string().contains("remote-image-id"));
    let project = Project::discover(root.path()).unwrap();
    let state = reduced_session(&project, &session_id(root.path()));
    assert_eq!(state.execution_receipt_count(), 1);
    let research = fs::read_to_string(root.path().join(".echidna/research.jsonl")).unwrap();
    assert!(research.contains("remote-image-id"));
    server.join();
}

#[test]
fn invalid_or_interrupted_hosted_samples_do_not_publish_or_retry() {
    for default in [false, true] {
        for (label, result, status, complete, truncated) in [
            (
                "bad-bytes",
                STANDARD.encode(b"not a png"),
                "completed",
                true,
                false,
            ),
            (
                "not-complete",
                STANDARD.encode(png_bytes(2, 2)),
                "in_progress",
                true,
                false,
            ),
            (
                "truncated",
                STANDARD.encode(png_bytes(2, 2)),
                "completed",
                false,
                true,
            ),
        ] {
            let root = TemporaryDirectory::new(label);
            initialize_project(root.path());
            let body = image_response(&result, status, complete);
            let response = if truncated {
                ScriptedResponse::TruncatedResponse(body)
            } else {
                ScriptedResponse::Response(200, body)
            };
            let server =
                spawn_scripted_responses_server(vec![ScriptedResponse::InitialSelection, response]);
            let config = if default {
                hosted_default_config(root.path(), &server.base_url)
            } else {
                hosted_config(root.path(), &server.base_url)
            };
            let _output = run_chat(root.path(), &config, "Create image.\n/exit\n", &[]);
            f2a_request_body(&server.requests, "invalid hosted selector");
            f2a_request_body(&server.requests, "invalid hosted main");
            assert!(
                server.requests.try_recv().is_err(),
                "hosted operation must not be retried"
            );
            server.join();
            let project = Project::discover(root.path()).unwrap();
            let session = session_id(root.path());
            let state = reduced_session(&project, &session);
            assert_eq!(state.execution_receipt_count(), 0);
            assert!(!state.history().items().iter().any(|item| matches!(
                item,
                echidna::domain::model::ContentItem::ImageArtifact {
                    role: echidna::domain::model::MessageRole::Assistant,
                    ..
                }
            )));
            let research_path = root.path().join(".echidna/research.jsonl");
            if research_path.exists() {
                assert!(
                    !fs::read_to_string(research_path)
                        .unwrap()
                        .contains("provider_sample")
                );
            }
        }
    }
}

#[test]
fn default_hosted_malformed_tool_arguments_are_not_regenerated() {
    let root = TemporaryDirectory::new("default-hosted-malformed-tool");
    initialize_project(root.path());
    let invalid = json!({"type":"response.output_item.done","item":{"type":"function_call","call_id":"invalid","name":"read_file","arguments":"{"}});
    let complete = json!({"type":"response.completed","response":{"id":"invalid-sample"}});
    let body = format!("data: {invalid}\n\ndata: {complete}\n\n");
    let server = spawn_scripted_responses_server(vec![
        ScriptedResponse::InitialSelection,
        ScriptedResponse::Response(200, body),
    ]);
    let config = hosted_default_config(root.path(), &server.base_url);
    let output = run_chat(root.path(), &config, "Generate an image.\n/exit\n", &[]);
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("function call arguments are not valid JSON")
    );
    f2a_request_body(&server.requests, "default malformed selection");
    f2a_request_body(&server.requests, "default malformed primary");
    assert!(server.requests.try_recv().is_err());
    let project = Project::discover(root.path()).unwrap();
    let state = reduced_session(&project, &session_id(root.path()));
    assert_eq!(state.execution_receipt_count(), 0);
    server.join();
}

#[test]
fn hosted_incremental_rejection_after_image_does_not_fallback_or_commit_media() {
    check_hosted_incremental_rejection(false);
}

#[test]
fn default_hosted_incremental_rejection_does_not_fallback_or_commit_media() {
    check_hosted_incremental_rejection(true);
}

fn check_hosted_incremental_rejection(default: bool) {
    let root = TemporaryDirectory::new("hosted-incremental-rejected");
    initialize_project(root.path());
    fs::write(root.path().join("candidate.txt"), "once").unwrap();
    let encoded = STANDARD.encode(png_bytes(2, 2));
    let item = json!({"type":"image_generation_call", "id":"remote-image", "status":"completed", "result":encoded});
    let rejected = format!(
        "data: {}\n\ndata: {}\n\n",
        json!({"type":"response.output_item.done", "output_index":0, "item":item}),
        json!({"type":"response.failed", "response":{"error":{"code":"previous_response_not_found", "message":"synthetic rejection after image"}}})
    );
    let server = spawn_scripted_responses_server(vec![
        ScriptedResponse::InitialSelection,
        ScriptedResponse::Response(
            200,
            m4_long_flow_tool_response(
                "hosted-read-once",
                "read_file",
                json!({"path":"candidate.txt"}),
                "response-first",
            ),
        ),
        ScriptedResponse::Response(200, rejected),
    ]);
    let config = if default {
        hosted_default_config(root.path(), &server.base_url)
    } else {
        hosted_config(root.path(), &server.base_url)
    };
    let encoded_config = fs::read_to_string(&config).unwrap().replacen(
        "incremental_input = false",
        "incremental_input = true",
        1,
    );
    fs::write(&config, encoded_config).unwrap();
    let output = run_chat(
        root.path(),
        &config,
        "Read candidate.txt and generate an image.\n/exit\n",
        &["--output-format", "jsonl"],
    );
    assert!(
        !output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    let selection = f2a_request_body(&server.requests, "hosted rejection selection");
    assert!(selection["previous_response_id"].is_null());
    let first = f2a_request_body(&server.requests, "hosted first sample");
    let rejected = f2a_request_body(&server.requests, "hosted incremental sample");
    assert!(first["previous_response_id"].is_null());
    assert_eq!(rejected["previous_response_id"], "response-first");
    server.join();
    let project = Project::discover(root.path()).unwrap();
    let session = session_id(root.path());
    let state = reduced_session(&project, &session);
    assert_eq!(
        state.request_audits().len(),
        3,
        "selector and two main requests only; no Full fallback audit"
    );
    assert_eq!(
        state.execution_receipt_count(),
        1,
        "completed local Tool must not rerun"
    );
    assert!(!state.history().items().iter().any(|item| matches!(
        item,
        echidna::domain::model::ContentItem::ImageArtifact {
            role: echidna::domain::model::MessageRole::Assistant,
            ..
        }
    )));
    let diagnostics = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        diagnostics.contains("previous_response_not_found"),
        "{diagnostics}"
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(!stdout.lines().any(|line| {
        serde_json::from_str::<Value>(line).is_ok_and(|frame| frame["type"] == "media")
    }));
    let research =
        fs::read_to_string(root.path().join(".echidna/research.jsonl")).unwrap_or_default();
    assert!(!research.contains("remote-image"));
}
