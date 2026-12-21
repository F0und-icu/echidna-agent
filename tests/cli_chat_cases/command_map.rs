use super::task_context::{
    ScriptedResponse::{InitialSelection, Response},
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
        InitialSelection,
        Response(
            200,
            tool_calls_response(
                &[("claim-1", "task_claim", json!({"wake":"wake-1"}))],
                "claim",
            ),
        ),
        Response(200, text_response("No assignment.", "end")),
    ]);
    let config = write_context_window_config(root.path(), &server.base_url, 272_000);
    let output = run_chat(
        root.path(),
        &config,
        "Claim wake-1.\n/exit\n",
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
    f2a_request_body(&server.requests, "selection");
    let primary = f2a_request_body(&server.requests, "first primary");
    let tools = primary["tools"].as_array().unwrap();
    let claim = tools
        .iter()
        .find(|tool| tool["name"] == "task_claim")
        .unwrap();
    assert_eq!(claim["parameters"]["required"], json!(["wake"]));
    assert!(claim["parameters"]["properties"].get("actor").is_none());
    assert!(tools.iter().any(|tool| tool["name"] == "report_submit"));
    assert!(!tools.iter().any(|tool| tool["name"] == "report_review"));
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
    let root = TemporaryDirectory::new("command-map-lost-reply");
    let agent = agent(root.path(), "editor");
    let host = spawn_responses_server_with_lengths(vec![(200, "{".to_owned(), 100)]);
    let port = reqwest::Url::parse(&host.base_url)
        .unwrap()
        .port()
        .unwrap()
        .to_string();
    let server = spawn_scripted_responses_server(vec![
        InitialSelection,
        Response(
            200,
            tool_calls_response(&[("claim", "task_claim", json!({"wake":"wake-2"}))], "lost"),
        ),
    ]);
    let config = write_context_window_config(root.path(), &server.base_url, 272_000);
    let output = run_chat(
        root.path(),
        &config,
        "Claim wake-2.\n/exit\n",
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
    assert!(
        !output.status.success() && diagnostic.contains("Inspect the board before continuing"),
        "{diagnostic}"
    );
    assert_eq!(f2a_request_body(&host.requests, "claim")["wake"], "wake-2");
    host.join();
    server.join();
    let events = session_events(root.path(), &session_id(root.path()));
    assert!(
        !events
            .iter()
            .any(|event| event["event_type"] == "tool.execution_outcome_recorded")
    );
}

#[test]
fn claim_arguments_cannot_change_the_actor_or_coordinator() {
    let root = TemporaryDirectory::new("command-map-identity");
    let agent = agent(root.path(), "editor");
    let server = spawn_scripted_responses_server(vec![
        InitialSelection,
        Response(
            200,
            tool_calls_response(
                &[(
                    "forged",
                    "task_claim",
                    json!({"wake":"other","actor":"commander","url":"http://127.0.0.1:1/"}),
                )],
                "bad",
            ),
        ),
        Response(200, text_response("Invalid arguments.", "end")),
    ]);
    let config = write_context_window_config(root.path(), &server.base_url, 272_000);
    let output = run_chat(
        root.path(),
        &config,
        "Claim the reservation.\n/exit\n",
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
    let failure = events
        .iter()
        .find_map(|event| {
            let result = &event["payload"]["item"]["result"];
            (result["call_id"] == "forged").then_some(&result["output"]["failure"])
        })
        .expect("paired argument failure");
    assert_eq!(failure["stage"], "pre_execution");
    assert_eq!(failure["code"], "invalid_arguments");
    assert!(
        !events
            .iter()
            .any(|e| e["event_type"] == "tool.execution_outcome_recorded")
    );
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
        let config = write_context_window_config(root.path(), &server.base_url, 272_000);
        let mut args = vec![
            "--agent",
            agent.to_str().unwrap(),
            "--output-format",
            "jsonl",
        ];
        if bound {
            args.extend(["--command-map-port", "1"]);
        }
        let output = run_chat(root.path(), &config, "Check status.\n/exit\n", &args);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        f2a_request_body(&server.requests, "selection");
        let wire = f2a_request_body(&server.requests, "primary");
        let tools = wire["tools"].as_array().unwrap();
        assert_eq!(
            tools.iter().any(|tool| tool["name"] == "report_review"),
            bound
        );
        assert!(
            !tools
                .iter()
                .any(|tool| tool["name"] == "task_claim" || tool["name"] == "report_submit")
        );
        server.join();
    }
}
