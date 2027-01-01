#![cfg(unix)]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use echidna::adapters::tools::ToolRegistry;
use echidna::domain::tools::{
    ExecutionId, ResourceKey, ToolCall, ToolCallId, ToolExecutionOutcome, ToolExecutionPlan,
    ToolExposure, ToolExposurePlan, ToolName, ToolParallelism, ToolResultStatus, ToolRetryPolicy,
};
use echidna::ports::tool::{ToolExecutor, ToolExecutorError};
use serde_json::{Value, json};

static NEXT_PROJECT_ID: AtomicU64 = AtomicU64::new(1);

#[tokio::test]
async fn ctf_r3a_old_pty_handles_cannot_control_a_new_registry() {
    let project = TestProject::new("runtime-handles");
    let old = ToolRegistry::for_project(&project.root);
    let started = old
        .execute(plan(
            &old,
            "old",
            "start_pty",
            json!({"argv":["sh","-c","exit 0"]}),
        ))
        .await
        .expect("Tool execution completes");
    let old_id = started.result.output["pty_session_id"].as_str().unwrap();
    poll_until_terminal(&old, old_id, 0).await;
    let fresh = ToolRegistry::for_project(&project.root);
    let started = fresh
        .execute(plan(
            &fresh,
            "fresh",
            "start_pty",
            json!({
                "argv":["sh","-c","read line; printf 'fresh:%s' \"$line\""]
            }),
        ))
        .await
        .expect("Tool execution completes");
    let fresh_id = started.result.output["pty_session_id"].as_str().unwrap();
    assert_ne!(old_id, fresh_id);
    for stale in [old_id, "pty:1"] {
        for (name, arguments) in [
            ("poll_pty", json!({"pty_session_id":stale})),
            (
                "input_pty",
                json!({"pty_session_id":stale,"input":"wrong\n"}),
            ),
            (
                "resize_pty",
                json!({"pty_session_id":stale,"rows":20,"cols":40}),
            ),
            ("stop_pty", json!({"pty_session_id":stale})),
        ] {
            let outcome = fresh
                .execute(plan(&fresh, "stale", name, arguments))
                .await
                .expect("Tool execution completes");
            assert_eq!(outcome.result.status, ToolResultStatus::Failed);
        }
    }
    let resized = fresh
        .execute(plan(
            &fresh,
            "valid-resize",
            "resize_pty",
            json!({"pty_session_id":fresh_id,"rows":30,"cols":90}),
        ))
        .await
        .expect("Tool execution completes");
    assert_eq!(resized.result.status, ToolResultStatus::Succeeded);
    let input = fresh
        .execute(plan(
            &fresh,
            "valid",
            "input_pty",
            json!({"pty_session_id":fresh_id,"input":"safe\n"}),
        ))
        .await
        .expect("Tool execution completes");
    assert_eq!(input.result.status, ToolResultStatus::Succeeded);
    let output = poll_until_terminal(&fresh, fresh_id, 0).await;
    let text = output.result.output["output"]["data"].as_str().unwrap();
    assert!(text.contains("fresh:safe"));
    assert!(!text.contains("wrong"));
}

struct TestProject {
    root: PathBuf,
}

impl TestProject {
    fn new(label: &str) -> Self {
        let id = NEXT_PROJECT_ID.fetch_add(1, Ordering::Relaxed);
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target/m1c-s3-tests")
            .join(format!("{label}-{}-{id}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        Self { root }
    }
}

impl Drop for TestProject {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn plan(tools: &impl ToolExecutor, id: &str, name: &str, arguments: Value) -> ToolExecutionPlan {
    tools
        .plan(
            ExecutionId::new(format!("execution-{id}")),
            ToolCall::new(ToolCallId::new(id), ToolName::new(name), arguments),
        )
        .unwrap()
}

async fn poll_until_terminal(
    tools: &ToolRegistry,
    session_id: &str,
    offset: u64,
) -> ToolExecutionOutcome {
    for attempt in 0..100 {
        let outcome = tools
            .execute(plan(
                tools,
                &format!("poll-{attempt}"),
                "poll_pty",
                json!({"pty_session_id": session_id, "offset": offset}),
            ))
            .await
            .expect("Tool execution completes");
        if outcome.result.output["status"] != "running"
            && outcome.result.output["status"] != "stopping"
        {
            return outcome;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("PTY session did not reach a terminal state")
}

#[tokio::test]
async fn one_session_reuses_a_live_process_and_reads_only_new_output() {
    let project = TestProject::new("pty-reuse");
    let tools = ToolRegistry::for_project(&project.root);
    let start = tools.execute(plan(&tools, "open", "start_pty", json!({
        "argv":["sh","-c","stty -echo; printf 'ready-%s' $$; read a; printf 'first-%s' \"$a\"; read b; printf 'end-%s-%s-%s' $$ \"$a\" \"$b\""]
    }))).await.unwrap();
    let id = start.result.output["pty_session_id"].as_str().unwrap();
    let pid = start.result.output["pid"].as_u64().unwrap();
    let current = tools
        .execute(plan(&tools, "find", "list_ptys", json!({})))
        .await
        .unwrap();
    assert_eq!(
        current.result.output["terminals"],
        json!([{
            "pty_session_id":id, "status":"running", "program":"sh",
            "cwd":start.result.output["cwd"], "pid":pid
        }])
    );
    let other = ToolRegistry::for_project(&project.root);
    assert_eq!(
        other
            .execute(plan(&other, "other", "list_ptys", json!({})))
            .await
            .unwrap()
            .result
            .output["terminals"],
        json!([])
    );
    let mut cursor = 0;
    for (step, expected, input) in [
        ("ready", format!("ready-{pid}"), "blue\n"),
        ("first", "first-blue".to_owned(), "green\n"),
    ] {
        let reply = tools
            .execute(plan(
                &tools,
                step,
                "poll_pty",
                json!({"pty_session_id":id,"offset":cursor,"wait_ms":3000}),
            ))
            .await
            .unwrap();
        let output = &reply.result.output["output"];
        assert_eq!(output["data"], expected);
        cursor = output["next_offset"].as_u64().unwrap();
        let write = tools
            .execute(plan(
                &tools,
                &format!("input-{step}"),
                "input_pty",
                json!({"pty_session_id":id,"input":input}),
            ))
            .await
            .unwrap();
        assert_eq!(write.result.status, ToolResultStatus::Succeeded);
    }
    let done = poll_until_terminal(&tools, id, cursor).await;
    assert_eq!(
        done.result.output["output"]["data"],
        format!("end-{pid}-blue-green")
    );
    assert_eq!(done.result.output["completion"]["exit_code"], 0);
    assert_eq!(
        tools
            .execute(plan(&tools, "after", "list_ptys", json!({})))
            .await
            .unwrap()
            .result
            .output["terminals"],
        json!([])
    );
}

#[tokio::test]
async fn ongoing_pty_keeps_a_bounded_live_window_beyond_the_capture_prefix() {
    let project = TestProject::new("pty-overflow");
    let tools = ToolRegistry::for_project(&project.root);
    let start=tools.execute(plan(&tools,"open","start_pty",json!({
        "argv":["sh","-c","head -c 1120000 /dev/zero | tr '\\000' 'x'; printf MARK; read line; printf 'answer-%s' \"$line\""]
    }))).await.unwrap();
    let id = start.result.output["pty_session_id"].as_str().unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut offset = 0;
    loop {
        assert!(tokio::time::Instant::now() < deadline);
        let page = tools
            .execute(plan(
                &tools,
                "read",
                "poll_pty",
                json!({"pty_session_id":id,"offset":offset,"wait_ms":500}),
            ))
            .await
            .unwrap();
        let output = &page.result.output["output"];
        offset = output["next_offset"].as_u64().unwrap();
        if offset == 1120004 {
            assert!(output["data"].as_str().unwrap().ends_with("MARK"));
            break;
        }
    }
    let late = tools
        .execute(plan(
            &tools,
            "late",
            "poll_pty",
            json!({"pty_session_id":id,"offset":1048576}),
        ))
        .await
        .unwrap();
    let window = &late.result.output["output"];
    assert_eq!(window["truncated"], true);
    assert_eq!(window["offset"], 1120004 - 32768);
    tools
        .execute(plan(
            &tools,
            "reply",
            "input_pty",
            json!({"pty_session_id":id,"input":"again\n"}),
        ))
        .await
        .unwrap();
    let done = poll_until_terminal(&tools, id, offset).await;
    assert!(
        done.result.output["output"]["data"]
            .as_str()
            .unwrap()
            .ends_with("answer-again")
    );
    assert_eq!(done.result.output["completion"]["exit_code"], 0);
}

#[tokio::test]
async fn live_utf8_crosses_the_capture_ceiling_and_the_rolling_window() {
    let project = TestProject::new("pty-live-utf8");
    let tools = ToolRegistry::for_project(&project.root);
    let script = "stty -echo; head -c 1048575 /dev/zero | tr '\\000' x; printf 中; read a; \
        printf 测; head -c 32763 /dev/zero | tr '\\000' y; printf 文; read b; printf done";
    let start = tools
        .execute(plan(
            &tools,
            "open",
            "start_pty",
            json!({
                "argv":["sh","-c",script]
            }),
        ))
        .await
        .unwrap();
    let id = start.result.output["pty_session_id"].as_str().unwrap();
    let mut cursor = 0;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    for (end, marker) in [(1048578u64, '中'), (1048578 + 32769, '文')] {
        while cursor < end {
            assert!(tokio::time::Instant::now() < deadline);
            let page = tools
                .execute(plan(
                    &tools,
                    "read",
                    "poll_pty",
                    json!({"pty_session_id":id,"offset":cursor,"wait_ms":1000}),
                ))
                .await
                .unwrap();
            let output = &page.result.output["output"];
            let text = output["data"].as_str().unwrap();
            assert!(!text.contains('\u{fffd}'));
            assert_eq!(output["offset"], cursor);
            cursor += text.len() as u64;
            assert_eq!(output["next_offset"], cursor);
            if cursor == end {
                assert!(text.ends_with(marker));
            }
        }
        tools
            .execute(plan(
                &tools,
                "advance",
                "input_pty",
                json!({"pty_session_id":id,"input":"go\n"}),
            ))
            .await
            .unwrap();
    }
    let done = poll_until_terminal(&tools, id, cursor).await;
    assert_eq!(done.result.output["output"]["data"], "done");
    assert_eq!(done.result.output["output"]["next_offset"], cursor + 4);
    let saved = tools
        .execute(plan(
            &tools,
            "prefix",
            "poll_pty",
            json!({"pty_session_id":id,"offset":1048574}),
        ))
        .await
        .unwrap();
    assert_eq!(saved.result.output["output"]["data"], "x");
    assert_eq!(saved.result.output["output"]["next_offset"], 1048575);
}

#[tokio::test]
async fn multiline_input_preserves_every_byte_through_a_slow_raw_reader() {
    let project = TestProject::new("pty-paste");
    let tools = ToolRegistry::for_project(&project.root);
    let input = format!(
        "{}界\n{}",
        "a".repeat(255),
        "second line\n第三行\n".repeat(70)
    );
    let script = format!(
        "stty raw -echo; printf READY; dd bs=1 count={} of=received 2>/dev/null",
        input.len()
    );
    let opened = tools
        .execute(plan(
            &tools,
            "start",
            "start_pty",
            json!({"argv":["sh","-c",script]}),
        ))
        .await
        .unwrap();
    let id = &opened.result.output["pty_session_id"];
    let ready = tools
        .execute(plan(
            &tools,
            "sync",
            "poll_pty",
            json!({"pty_session_id":id,"wait_ms":3000}),
        ))
        .await
        .unwrap();
    assert_eq!(ready.result.output["output"]["data"], "READY");
    let sent = tools
        .execute(plan(
            &tools,
            "send",
            "input_pty",
            json!({"pty_session_id":id,"input":input}),
        ))
        .await
        .unwrap();
    assert_eq!(sent.result.status, ToolResultStatus::Succeeded);
    assert_eq!(sent.result.output["bytes_written"], input.len());
    let done = poll_until_terminal(&tools, id.as_str().unwrap(), 5).await;
    assert_eq!(done.result.output["completion"]["exit_code"], 0);
    assert_eq!(
        fs::read(project.root.join("received")).unwrap(),
        input.as_bytes()
    );
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn stalled_paste_stops_at_the_deadline_and_does_not_replay_the_tail() {
    let project = TestProject::new("pty-backpressure");
    let tools = ToolRegistry::for_project(&project.root);
    let start = tools.execute(plan(&tools, "open", "start_pty", json!({
        "argv":["sh","-c","stty raw -echo; printf READY; while [ ! -f resume ]; do sleep 0.01; done; IFS= read -r line; printf '%s' \"$line\""]
    }))).await.unwrap();
    let id = &start.result.output["pty_session_id"];
    let ready = tools
        .execute(plan(
            &tools,
            "sync",
            "poll_pty",
            json!({"pty_session_id":id,"wait_ms":3000}),
        ))
        .await
        .unwrap();
    assert_eq!(ready.result.output["output"]["data"], "READY");
    let mut send = plan(
        &tools,
        "paste",
        "input_pty",
        json!({"pty_session_id":id,"input":"x".repeat(900)}),
    );
    send.timeout_ms = 200;
    let result = tools.execute(send).await.unwrap();
    assert_ne!(result.result.status, ToolResultStatus::Succeeded);
    // A control key can still be delivered to the same paused terminal.
    let end = tools
        .execute(plan(
            &tools,
            "newline",
            "input_pty",
            json!({"pty_session_id":id,"input":"\n"}),
        ))
        .await
        .unwrap();
    assert_eq!(end.result.output["bytes_written"], 1);
    fs::write(project.root.join("resume"), "").unwrap();
    let done = poll_until_terminal(&tools, id.as_str().unwrap(), 5).await;
    assert_eq!(done.result.output["output"]["data"], "x".repeat(512));
}

#[tokio::test]
async fn input_observes_the_same_process_without_repeating_old_output_or_requiring_a_poll() {
    let project = TestProject::new("input-window");
    let tools = ToolRegistry::for_project(&project.root);
    let start = tools.execute(plan(&tools, "open", "start_pty", json!({
        "argv":["sh","-c","read first; printf 'stored-%s' \"$first\"; read next; printf 'total-%d' \"$((first+next))\""]
    }))).await.unwrap();
    let id = &start.result.output["pty_session_id"];
    let first = tools
        .execute(plan(
            &tools,
            "first",
            "input_pty",
            json!({
                "pty_session_id":id,"input":"12\n","wait_ms":500
            }),
        ))
        .await
        .unwrap();
    let stored = &first.result.output;
    assert_eq!(stored["status"], "running");
    assert!(
        stored["output"]["data"]
            .as_str()
            .unwrap()
            .contains("stored-12")
    );
    let next = tools
        .execute(plan(
            &tools,
            "next",
            "input_pty",
            json!({
                "pty_session_id":id,"input":"2\n","wait_ms":3000
            }),
        ))
        .await
        .unwrap();
    let result = &next.result.output;
    assert_eq!(result["bytes_written"], 2);
    assert_eq!(result["output"]["offset"], stored["output"]["next_offset"]);
    let data = result["output"]["data"].as_str().unwrap();
    assert!(data.contains("total-14") && !data.contains("stored-12"));
    assert_eq!(result["completion"]["exit_code"], 0);
    assert_eq!(result["completion"]["start_execution_id"], "execution-open");
}

#[tokio::test]
async fn interactive_echo_uses_caller_offsets_and_stable_completion_linkage() {
    let project = TestProject::new("interactive-echo");
    let tools = ToolRegistry::for_project(&project.root);
    let start = tools
        .execute(plan(
            &tools,
            "start-echo",
            "start_pty",
            json!({
                "argv": ["sh", "-c", "read line; printf 'echo:%s' \"$line\""],
                "rows": 30,
                "cols": 90,
            }),
        ))
        .await
        .expect("Tool execution completes");
    assert_eq!(start.result.status, ToolResultStatus::Succeeded);
    let session_id = start.result.output["pty_session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(start.result.output["rows"], 30);
    assert_eq!(start.result.output["cols"], 90);

    let input = tools
        .execute(plan(
            &tools,
            "input-echo",
            "input_pty",
            json!({"pty_session_id": session_id, "input": "fixture\n"}),
        ))
        .await
        .expect("Tool execution completes");
    assert_eq!(input.result.status, ToolResultStatus::Succeeded);
    assert_eq!(input.result.output["bytes_written"], 8);
    assert!(
        input.result.output["output"]["data"]
            .as_str()
            .unwrap()
            .contains("echo:fixture")
    );

    let completed = poll_until_terminal(&tools, &session_id, 0).await;
    assert_eq!(completed.result.status, ToolResultStatus::Succeeded);
    assert_eq!(completed.result.output["status"], "completed");
    assert!(
        completed.result.output["output"]["data"]
            .as_str()
            .unwrap()
            .contains("echo:fixture")
    );
    assert_eq!(
        completed.result.output["completion"]["start_execution_id"],
        "execution-start-echo"
    );
    assert_eq!(
        completed.result.output["completion"]["start_plan_fingerprint"],
        start.receipt.plan_fingerprint
    );
    let next_offset = completed.result.output["output"]["next_offset"]
        .as_u64()
        .unwrap();
    let repeated = tools
        .execute(plan(
            &tools,
            "poll-echo-repeated",
            "poll_pty",
            json!({"pty_session_id": session_id, "offset": next_offset}),
        ))
        .await
        .expect("Tool execution completes");
    assert_eq!(repeated.result.status, ToolResultStatus::Succeeded);
    assert_eq!(repeated.result.output["output"]["data"], "");
    assert_eq!(
        repeated.result.output["completion"],
        completed.result.output["completion"]
    );
}

#[tokio::test]
async fn resize_reaches_the_interactive_child() {
    let project = TestProject::new("resize");
    let tools = ToolRegistry::for_project(&project.root);
    let start = tools
        .execute(plan(
            &tools,
            "start-resize",
            "start_pty",
            json!({"argv": ["sh", "-c", "read line; stty size"]}),
        ))
        .await
        .expect("Tool execution completes");
    let session_id = start.result.output["pty_session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let resize = tools
        .execute(plan(
            &tools,
            "resize",
            "resize_pty",
            json!({"pty_session_id": session_id, "rows": 40, "cols": 100}),
        ))
        .await
        .expect("Tool execution completes");
    assert_eq!(resize.result.status, ToolResultStatus::Succeeded);
    assert_eq!(resize.result.output["rows"], 40);
    assert_eq!(resize.result.output["cols"], 100);
    let input = tools
        .execute(plan(
            &tools,
            "input-resize",
            "input_pty",
            json!({"pty_session_id": session_id, "input": "go\n"}),
        ))
        .await
        .expect("Tool execution completes");
    assert_eq!(input.result.status, ToolResultStatus::Succeeded);
    let completed = poll_until_terminal(&tools, &session_id, 0).await;
    assert!(
        completed.result.output["output"]["data"]
            .as_str()
            .unwrap()
            .contains("40 100")
    );
}

#[tokio::test]
async fn escaped_terminal_output_keeps_a_source_byte_cursor_between_polls() {
    let project = TestProject::new("pty-escaped-output");
    let tools = ToolRegistry::for_project(&project.root);
    let bytes = "\0界".repeat(4500);
    fs::write(project.root.join("bytes"), &bytes).unwrap();
    let start = tools
        .execute(plan(
            &tools,
            "start",
            "start_pty",
            json!({"argv":["/bin/cat","bytes"]}),
        ))
        .await
        .unwrap();
    let id = start.result.output["pty_session_id"].as_str().unwrap();
    let first = poll_until_terminal(&tools, id, 0).await;
    let output = &first.result.output["output"];
    let next = output["next_offset"].as_u64().unwrap() as usize;
    assert_eq!(output["truncated"], true);
    assert_eq!(output["data"], &bytes[..next]);
    let poll = plan(
        &tools,
        "tail",
        "poll_pty",
        json!({"pty_session_id":id,"offset":next}),
    );
    assert!(output["data"].to_string().len() <= poll.output_policy.max_bytes + 2);
    let last = tools.execute(poll).await.unwrap();
    let tail = &last.result.output["output"];
    assert_eq!(tail["offset"], next);
    assert_eq!(tail["next_offset"], bytes.len());
    assert_eq!(tail["data"], &bytes[next..]);
}

#[tokio::test]
async fn poll_preserves_utf8_boundaries_and_binary_byte_offsets() {
    let project = TestProject::new("offsets");
    let tools = ToolRegistry::for_project(&project.root);
    let utf8 = tools
        .execute(plan(
            &tools,
            "start-utf8",
            "start_pty",
            json!({
                "argv": ["sh", "-c", "printf '\\303'; sleep 0.1; printf '\\251'"],
            }),
        ))
        .await
        .expect("Tool execution completes");
    let utf8_id = utf8.result.output["pty_session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    tokio::time::sleep(Duration::from_millis(20)).await;
    let partial = tools
        .execute(plan(
            &tools,
            "poll-utf8-partial",
            "poll_pty",
            json!({"pty_session_id": utf8_id, "offset": 0}),
        ))
        .await
        .expect("Tool execution completes");
    assert_eq!(partial.result.status, ToolResultStatus::Succeeded);
    assert_eq!(partial.result.output["output"]["data"], "");
    assert_eq!(partial.result.output["output"]["next_offset"], 0);
    let completed = poll_until_terminal(&tools, &utf8_id, 0).await;
    assert_eq!(completed.result.output["output"]["data"], "é");
    let continuation = tools
        .execute(plan(
            &tools,
            "poll-utf8-continuation",
            "poll_pty",
            json!({"pty_session_id": utf8_id, "offset": 1}),
        ))
        .await
        .expect("Tool execution completes");
    assert_eq!(continuation.result.status, ToolResultStatus::Failed);
    assert_eq!(
        continuation.result.output["output"]["error"],
        "offset_not_utf8_boundary"
    );

    let binary = tools
        .execute(plan(
            &tools,
            "start-binary",
            "start_pty",
            json!({"argv": ["sh", "-c", "printf '\\200\\277'"]}),
        ))
        .await
        .expect("Tool execution completes");
    let binary_id = binary.result.output["pty_session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let completed = poll_until_terminal(&tools, &binary_id, 0).await;
    for (index, offset) in [0, 1].into_iter().enumerate() {
        let polled = tools
            .execute(plan(
                &tools,
                &format!("poll-binary-{index}"),
                "poll_pty",
                json!({"pty_session_id": binary_id, "offset": offset}),
            ))
            .await
            .expect("Tool execution completes");
        assert_eq!(polled.result.status, ToolResultStatus::Succeeded);
        assert_eq!(polled.result.output["output"]["offset"], offset);
        assert_ne!(
            polled.result.output["output"]["error"],
            "offset_not_utf8_boundary"
        );
    }
    assert_eq!(completed.result.output["status"], "completed");
}

#[tokio::test]
async fn stop_racing_natural_completion_publishes_once_after_reaping_the_child() {
    let project = TestProject::new("stop-race");
    let tools = ToolRegistry::for_project(&project.root);
    let raced = tools
        .execute(plan(
            &tools,
            "start-race",
            "start_pty",
            json!({"argv": ["sh", "-c", "exit 0"]}),
        ))
        .await
        .expect("Tool execution completes");
    let raced_id = raced.result.output["pty_session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let raced_stop = tokio::time::timeout(
        Duration::from_millis(500),
        tools.execute(plan(
            &tools,
            "stop-race",
            "stop_pty",
            json!({"pty_session_id": raced_id}),
        )),
    )
    .await
    .expect("stop racing natural completion must wait for one terminal publication")
    .expect("Tool execution completes");
    assert_eq!(raced_stop.result.status, ToolResultStatus::Succeeded);
    assert!(matches!(
        raced_stop.result.output["status"].as_str(),
        Some("completed") | Some("cancelled")
    ));
    assert!(raced_stop.result.output["completion"].is_object());

    let stopped = tools
        .execute(plan(
            &tools,
            "start-stop",
            "start_pty",
            json!({"argv": ["sh", "-c", "sleep 5"]}),
        ))
        .await
        .expect("Tool execution completes");
    let stopped_id = stopped.result.output["pty_session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let stopped = tokio::time::timeout(
        Duration::from_secs(1),
        tools.execute(plan(
            &tools,
            "stop",
            "stop_pty",
            json!({"pty_session_id": stopped_id}),
        )),
    )
    .await
    .expect("stop must reap the direct PTY child before terminal publication")
    .expect("Tool execution completes");
    assert_eq!(stopped.result.status, ToolResultStatus::Succeeded);
    assert_eq!(stopped.result.output["status"], "cancelled");
    let repeated = tools
        .execute(plan(
            &tools,
            "stop-repeated",
            "stop_pty",
            json!({"pty_session_id": stopped_id}),
        ))
        .await
        .expect("Tool execution completes");
    assert_eq!(repeated.result.output["already_terminal"], true);
    assert_eq!(
        repeated.result.output["completion"],
        stopped.result.output["completion"]
    );
}

#[tokio::test]
async fn terminal_publication_seals_output_from_a_descendant_held_pty() {
    let project = TestProject::new("descendant-output-seal");
    let tools = ToolRegistry::for_project(&project.root);
    let start = tools
        .execute(plan(
            &tools,
            "start-descendant",
            "start_pty",
            json!({
                "argv": [
                    "sh",
                    "-c",
                    "(trap '' HUP; sleep 0.3; printf late) & printf ready"
                ],
            }),
        ))
        .await
        .expect("Tool execution completes");
    let session_id = start.result.output["pty_session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let terminal = poll_until_terminal(&tools, &session_id, 0).await;
    assert_eq!(terminal.result.output["status"], "completed");
    assert!(
        terminal.result.output["output"]["data"]
            .as_str()
            .unwrap()
            .contains("ready")
    );
    let terminal_offset = terminal.result.output["output"]["next_offset"]
        .as_u64()
        .unwrap();

    tokio::time::sleep(Duration::from_millis(350)).await;
    let after_descendant = tools
        .execute(plan(
            &tools,
            "poll-after-descendant",
            "poll_pty",
            json!({"pty_session_id": session_id, "offset": terminal_offset}),
        ))
        .await
        .expect("Tool execution completes");
    assert_eq!(after_descendant.result.output["output"]["data"], "");
    assert_eq!(
        after_descendant.result.output["output"]["next_offset"],
        terminal_offset
    );
    assert_eq!(
        after_descendant.result.output["completion"],
        terminal.result.output["completion"]
    );
}

#[tokio::test]
async fn active_job_and_pty_leases_share_conflict_and_release_rules() {
    let project = TestProject::new("shared-leases");
    let tools = ToolRegistry::for_project(&project.root);
    let resource = json!([{"kind": "device", "serial": "fixture-device"}]);
    let job = tools
        .execute(plan(
            &tools,
            "start-job",
            "start_job",
            json!({"argv": ["sh", "-c", "sleep 5"], "resources": resource}),
        ))
        .await
        .expect("Tool execution completes");
    let job_id = job.result.output["job_id"].as_str().unwrap().to_owned();
    let blocked_pty = tools
        .execute(plan(
            &tools,
            "blocked-pty",
            "start_pty",
            json!({
                "argv": ["sh", "-c", "printf spawned > blocked-pty-ran"],
                "resources": resource
            }),
        ))
        .await
        .expect("Tool execution completes");
    assert_eq!(blocked_pty.result.status, ToolResultStatus::Failed);
    assert_eq!(
        blocked_pty.receipt.exit_reason.as_deref(),
        Some("job_resource_busy")
    );
    assert_eq!(blocked_pty.result.output["conflicting_job_id"], job_id);
    assert!(!project.root.join("blocked-pty-ran").exists());
    let stopped_job = tools
        .execute(plan(
            &tools,
            "stop-job",
            "stop_job",
            json!({"job_id": job_id}),
        ))
        .await
        .expect("Tool execution completes");
    assert_eq!(stopped_job.result.output["status"], "cancelled");

    let pty = tools
        .execute(plan(
            &tools,
            "start-pty",
            "start_pty",
            json!({"argv": ["sh", "-c", "sleep 5"], "resources": resource}),
        ))
        .await
        .expect("Tool execution completes");
    assert_eq!(pty.result.status, ToolResultStatus::Succeeded);
    let session_id = pty.result.output["pty_session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let blocked_job = tools
        .execute(plan(
            &tools,
            "blocked-job",
            "start_job",
            json!({
                "argv": ["sh", "-c", "printf spawned > blocked-job-ran"],
                "resources": resource
            }),
        ))
        .await
        .expect("Tool execution completes");
    assert_eq!(blocked_job.result.status, ToolResultStatus::Failed);
    assert_eq!(
        blocked_job.receipt.exit_reason.as_deref(),
        Some("pty_resource_busy")
    );
    assert_eq!(
        blocked_job.result.output["conflicting_pty_session_id"],
        session_id
    );
    assert!(!project.root.join("blocked-job-ran").exists());

    for name in ["poll_pty", "input_pty", "resize_pty", "stop_pty"] {
        let arguments = match name {
            "poll_pty" => json!({"pty_session_id": session_id}),
            "input_pty" => json!({"pty_session_id": session_id, "input": "x"}),
            "resize_pty" => json!({"pty_session_id": session_id, "rows": 24, "cols": 80}),
            "stop_pty" => json!({"pty_session_id": session_id}),
            _ => unreachable!(),
        };
        let control_plan = plan(&tools, &format!("same-session-{name}"), name, arguments);
        assert_eq!(control_plan.parallelism, ToolParallelism::ResourceLocked);
        assert_eq!(
            control_plan.resolved_resource_keys,
            vec![ResourceKey::pty(session_id.clone())]
        );
    }

    let stopped_pty = tools
        .execute(plan(
            &tools,
            "stop-pty",
            "stop_pty",
            json!({"pty_session_id": session_id}),
        ))
        .await
        .expect("Tool execution completes");
    assert_eq!(stopped_pty.result.output["status"], "cancelled");
    let released_job = tools
        .execute(plan(
            &tools,
            "released-job",
            "start_job",
            json!({"argv": ["sh", "-c", "exit 0"], "resources": resource}),
        ))
        .await
        .expect("Tool execution completes");
    assert_eq!(released_job.result.status, ToolResultStatus::Succeeded);
}

#[test]
fn pty_schemas_and_control_ids_are_exact_and_model_facing() {
    let project = TestProject::new("schemas");
    let tools = ToolRegistry::for_project(&project.root);
    let resolved = tools
        .resolve_tool_plan(
            &ToolExposurePlan::new([
                (ToolName::new("start_pty"), ToolExposure::Direct),
                (ToolName::new("poll_pty"), ToolExposure::Direct),
                (ToolName::new("input_pty"), ToolExposure::Direct),
                (ToolName::new("resize_pty"), ToolExposure::Direct),
                (ToolName::new("stop_pty"), ToolExposure::Direct),
            ]),
            &Default::default(),
        )
        .unwrap();
    let specs = resolved.advertised_specs();
    for name in [
        "start_pty",
        "poll_pty",
        "input_pty",
        "resize_pty",
        "stop_pty",
    ] {
        assert!(specs.iter().any(|spec| spec.name.as_str() == name));
    }
    let start = specs
        .iter()
        .find(|spec| spec.name.as_str() == "start_pty")
        .unwrap();
    assert_eq!(start.retry_policy, ToolRetryPolicy::DedupeByKey);
    assert_eq!(start.input_schema["required"], json!(["argv"]));
    assert_eq!(start.input_schema["properties"]["rows"]["minimum"], 1);
    assert_eq!(start.input_schema["properties"]["cols"]["maximum"], 65535);
    let input = specs
        .iter()
        .find(|spec| spec.name.as_str() == "input_pty")
        .unwrap();
    assert_eq!(
        input.input_schema["required"],
        json!(["pty_session_id", "input"])
    );
    assert!(input.input_schema["properties"].get("close").is_none());
    assert_eq!(input.input_schema["properties"]["wait_ms"]["maximum"], 5000);
    assert_eq!(input.retry_policy, ToolRetryPolicy::NeverAutoRetry);
    let poll = specs
        .iter()
        .find(|spec| spec.name.as_str() == "poll_pty")
        .unwrap();
    assert_eq!(poll.input_schema["properties"]["offset"]["minimum"], 0);

    for (index, (name, arguments)) in [
        ("list_ptys", json!({"session":"other"})),
        ("poll_pty", json!({"pty_session_id":"known","wait_ms":5001})),
        ("poll_pty", json!({"pty_session_id": ""})),
        ("input_pty", json!({"pty_session_id": "", "input": "x"})),
        (
            "input_pty",
            json!({"pty_session_id":"known","input":"x","wait_ms":5001}),
        ),
        (
            "resize_pty",
            json!({"pty_session_id": "", "rows": 24, "cols": 80}),
        ),
        (
            "resize_pty",
            json!({"pty_session_id": "pty:1", "rows": 0, "cols": 80}),
        ),
        ("stop_pty", json!({"pty_session_id": ""})),
    ]
    .into_iter()
    .enumerate()
    {
        assert!(matches!(
            tools.plan(
                ExecutionId::new(format!("execution-invalid-{index}")),
                ToolCall::new(
                    ToolCallId::new(format!("invalid-{index}")),
                    ToolName::new(name),
                    arguments
                ),
            ),
            Err(ToolExecutorError::InvalidArguments { .. })
        ));
    }
}

#[tokio::test]
async fn script_opens_one_independent_terminal_with_the_same_launch_lease() {
    let project = TestProject::new("script-terminal");
    let tools = ToolRegistry::for_project(&project.root);
    let other = ToolRegistry::for_project(&project.root);
    let script = r#"stty -echo
"$1" terminal -- sh -c 'stty -echo; printf READY; read value; printf "child-%s" "$value"' || exit 5
if "$1" terminal -- sh -c 'touch unexpected'; then exit 6; fi
printf PARENT
read value
printf "parent-%s" "$value""#;
    let start=tools.execute(plan(&tools,"pair","start_pty",json!({"argv":["sh","-c",script,"test",env!("CARGO_BIN_EXE_echidna")],"script_terminal":true}))).await.unwrap();
    let parent = start.result.output["pty_session_id"].as_str().unwrap();
    let child = start.result.output["companion_id"].as_str().unwrap();
    assert_ne!(parent, child);
    let mut seen = String::new();
    let mut offset = 0;
    for n in 0..6 {
        let out = tools
            .execute(plan(
                &tools,
                &format!("parent-{n}"),
                "poll_pty",
                json!({"pty_session_id":parent,"offset":offset,"wait_ms":2000}),
            ))
            .await
            .unwrap()
            .result
            .output;
        let text = &out["output"];
        seen.push_str(text["data"].as_str().unwrap());
        offset = text["next_offset"].as_u64().unwrap();
        if seen.contains("PARENT") {
            break;
        }
    }
    assert!(seen.contains("PARENT") && seen.contains(child), "{seen}");
    assert!(!project.root.join("unexpected").exists());
    let list = tools
        .execute(plan(&tools, "list", "list_ptys", json!({})))
        .await
        .unwrap();
    let ids = list.result.output["terminals"].as_array().unwrap();
    assert_eq!(ids.len(), 2);
    assert_ne!(ids[0]["pid"], ids[1]["pid"]);
    assert!(!seen.contains("READY"));
    let denied = other
        .execute(plan(
            &other,
            "wrong",
            "input_pty",
            json!({"pty_session_id":child,"input":"other\n"}),
        ))
        .await
        .unwrap();
    assert_eq!(denied.result.status, ToolResultStatus::Failed);
    let output = tools
        .execute(plan(
            &tools,
            "child-ready",
            "poll_pty",
            json!({"pty_session_id":child,"offset":0,"wait_ms":2000}),
        ))
        .await
        .unwrap()
        .result
        .output;
    assert_eq!(output["output"]["data"], "READY");
    assert_eq!(output["companion"]["parent"], parent);
    assert_eq!(output["companion"]["program"], "sh");
    assert!(output["companion"]["pid"].is_number());
    for (id, input, expected) in [
        (parent, "blue", "parent-blue"),
        (child, "green", "child-green"),
    ] {
        let sent = tools
            .execute(plan(
                &tools,
                input,
                "input_pty",
                json!({"pty_session_id":id,"input":format!("{input}\n")}),
            ))
            .await
            .unwrap();
        assert_eq!(sent.result.status, ToolResultStatus::Succeeded);
        let done = poll_until_terminal(&tools, id, 0).await;
        assert!(
            done.result.output["output"]["data"]
                .as_str()
                .unwrap()
                .ends_with(expected)
        );
        assert_eq!(done.result.output["completion"]["exit_code"], 0);
        assert_eq!(
            done.result.output["completion"]["start_execution_id"],
            "execution-pair"
        );
        if id == parent {
            let blocked = tools
                .execute(plan(
                    &tools,
                    "overlap",
                    "start_pty",
                    json!({"argv":["true"]}),
                ))
                .await
                .unwrap();
            assert_eq!(blocked.result.status, ToolResultStatus::Failed);
            assert!(tools.has_active_processes());
        }
    }
    assert!(!tools.has_active_processes());
    let ordinary = tools
        .execute(plan(&tools, "after", "start_pty", json!({"argv":["true"]})))
        .await
        .unwrap();
    assert_eq!(ordinary.result.status, ToolResultStatus::Succeeded);
    poll_until_terminal(
        &tools,
        ordinary.result.output["pty_session_id"].as_str().unwrap(),
        0,
    )
    .await;
}

#[test]
fn script_launcher_requires_an_opted_in_parent() {
    let result = std::process::Command::new(env!("CARGO_BIN_EXE_echidna"))
        .env_remove("ECHIDNA_TERMINAL_GRANT")
        .args(["terminal", "--", "echo", "unused"])
        .output()
        .unwrap();
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("script_terminal=true"));
}

#[tokio::test]
async fn script_launch_is_revoked_before_stop_and_during_output_drain() {
    for action in ["stop", "exit"] {
        let project = TestProject::new(action);
        let tools = ToolRegistry::for_project(&project.root);
        let script = r#"
launch() {
  if "$1" terminal -- touch unexpected; then echo started; else echo revoked; fi > result.tmp
  mv result.tmp result
}
if [ "$2" = stop ]; then
  trap 'launch "$1"; exit 0' HUP
  printf READY
  read line
else
  trap '' HUP
  (while kill -0 "$$" 2>/dev/null; do sleep .01; done; launch "$1") &
fi"#;
        let start=tools.execute(plan(&tools,"launch","start_pty",json!({"argv":["sh","-c",script,"test",env!("CARGO_BIN_EXE_echidna"),action],"script_terminal":true}))).await.unwrap();
        let id = start.result.output["pty_session_id"].as_str().unwrap();
        if action == "stop" {
            let poll = tools
                .execute(plan(
                    &tools,
                    "ready",
                    "poll_pty",
                    json!({"pty_session_id":id,"wait_ms":2000}),
                ))
                .await
                .unwrap();
            assert_eq!(poll.result.output["output"]["data"], "READY");
            tools
                .execute(plan(
                    &tools,
                    "stop",
                    "stop_pty",
                    json!({"pty_session_id":id}),
                ))
                .await
                .unwrap();
        }
        poll_until_terminal(&tools, id, 0).await;
        let path = project.root.join("result");
        for _ in 0..100 {
            if path.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(fs::read_to_string(path).unwrap(), "revoked\n", "{action}");
        assert!(!project.root.join("unexpected").exists());
        assert!(!tools.has_active_processes());
    }
}

#[tokio::test]
async fn script_unused_reservation_has_no_process_and_releases_the_lease_on_exit() {
    let project = TestProject::new("unused-terminal");
    let tools = ToolRegistry::for_project(&project.root);
    let start = tools
        .execute(plan(
            &tools,
            "quick",
            "start_pty",
            json!({"argv":["true"],"script_terminal":true}),
        ))
        .await
        .unwrap();
    let parent = start.result.output["pty_session_id"].as_str().unwrap();
    let reserved = start.result.output["companion_id"].as_str().unwrap();
    poll_until_terminal(&tools, parent, 0).await;
    assert!(!tools.has_active_processes());
    let phantom = tools
        .execute(plan(
            &tools,
            "unused",
            "poll_pty",
            json!({"pty_session_id":reserved}),
        ))
        .await
        .unwrap();
    assert_eq!(phantom.result.status, ToolResultStatus::Failed);
    let after = tools
        .execute(plan(&tools, "after", "start_pty", json!({"argv":["true"]})))
        .await
        .unwrap();
    assert_eq!(after.result.status, ToolResultStatus::Succeeded);
    poll_until_terminal(
        &tools,
        after.result.output["pty_session_id"].as_str().unwrap(),
        0,
    )
    .await;
}
