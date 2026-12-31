use crate::adapters::tools::ToolRegistry;
use crate::domain::tools::{ExecutionId, ToolCall, ToolCallId, ToolName, ToolResultStatus};
use crate::ports::tool::{ToolCancellation, ToolExecutor};
use crate::support::TemporaryDirectory;
use serde_json::json;
use std::time::Duration;

fn cancellation_channel() -> (tokio::sync::watch::Sender<bool>, ToolCancellation) {
    let (sender, mut receiver) = tokio::sync::watch::channel(false);
    let requested = receiver.clone();
    let cancellation = ToolCancellation::new(move || *requested.borrow(), async move {
        receiver.wait_for(|cancelled| *cancelled).await.unwrap();
    });
    (sender, cancellation)
}

#[tokio::test]
async fn parallel_cancellation_settles_each_process_and_preserves_sparse_indices() {
    let root = TemporaryDirectory::new("parallel-command-cancellation");
    let tools = ToolRegistry::for_project(root.path());
    let plan = tools.plan(ExecutionId::new("parallel-stop"), ToolCall::new(
        ToolCallId::new("parallel-stop"), ToolName::new("run_commands"),
        json!({"mode":"parallel","commands":[
            {"argv":["/bin/sh","-c","printf FIRST; printf '%s' $$ > first.pid; exec /bin/sleep 30"],"resources":[{"kind":"output","path":"first.pid"}]},
            {"argv":["/bin/sh","-c","printf BAD > forbidden"],"resources":[{"kind":"output","path":"first.pid"}]},
            {"argv":["/bin/sh","-c","printf THIRD; printf '%s' $$ > third.pid; exec /bin/sleep 30"],"resources":[{"kind":"output","path":"third.pid"}]}
        ]}),
    )).unwrap();
    let (sender, cancellation) = cancellation_channel();
    let execution = tools.execute_interruptible(plan, None, cancellation);
    let stop = async {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !root.path().join("first.pid").exists() || !root.path().join("third.pid").exists()
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        sender.send_replace(true);
    };
    let (outcome, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(execution, stop)
    })
    .await
    .unwrap();
    let outcome = outcome.unwrap();
    assert_eq!(outcome.receipt.status, ToolResultStatus::Cancelled);
    let commands = outcome.result.output["commands"].as_array().unwrap();
    assert_eq!(commands.len(), 2);
    assert_eq!(commands[0]["index"], 0);
    assert_eq!(commands[1]["index"], 2);
    assert_eq!(commands[0]["result"]["stdout"], "FIRST");
    assert_eq!(commands[1]["result"]["stdout"], "THIRD");
    assert!(!root.path().join("forbidden").exists());
    for file in ["first.pid", "third.pid"] {
        let pid = std::fs::read_to_string(root.path().join(file)).unwrap();
        assert!(
            !std::process::Command::new("/bin/kill")
                .args(["-0", &pid])
                .output()
                .unwrap()
                .status
                .success(),
            "owned child {pid} was not reaped"
        );
    }
    assert_eq!(outcome.pending_captures.len(), 4);
    assert!(
        outcome
            .pending_captures
            .iter()
            .all(|capture| matches!(capture.child_index, Some(0 | 2)))
    );
}

#[tokio::test]
async fn cancelled_commands_do_not_spawn_when_execution_has_not_been_polled() {
    let root = TemporaryDirectory::new("cancel-before-command-poll");
    let tools = ToolRegistry::for_project(root.path());
    for mode in ["single", "serial", "parallel"] {
        let command = json!({"argv":["/bin/sh","-c","printf BAD > forbidden"]});
        let (name, arguments) = if mode == "single" {
            ("run_command", command)
        } else {
            ("run_commands", json!({"mode":mode,"commands":[command]}))
        };
        let plan = tools
            .plan(
                ExecutionId::new(mode),
                ToolCall::new(ToolCallId::new(mode), ToolName::new(name), arguments),
            )
            .unwrap();
        let (sender, cancellation) = cancellation_channel();
        sender.send_replace(true);
        let outcome = tools
            .execute_interruptible(plan, None, cancellation)
            .await
            .unwrap();
        assert_eq!(outcome.receipt.status, ToolResultStatus::Cancelled);
        assert!(!root.path().join("forbidden").exists());
    }
}

#[tokio::test]
async fn command_cancellation_waits_for_checkpoint_past_execution_deadline() {
    use crate::domain::tools::ToolExecutionPlan;
    use crate::ports::tool::ToolObservationSender;
    use std::sync::Arc;

    for cancel in [false, true] {
        let root = TemporaryDirectory::new("command-checkpoint-deadline");
        let tools = ToolRegistry::for_project(root.path());
        let normalized = tools
            .plan(
                ExecutionId::new("checkpoint-deadline"),
                ToolCall::new(
                    ToolCallId::new("checkpoint-deadline"),
                    ToolName::new("run_commands"),
                    json!({"mode":"serial","commands":[
                        {"argv":["/usr/bin/printf","RETAINED"]},
                        {"argv":["/bin/sh","-c","printf BAD > forbidden"]}
                    ]}),
                ),
            )
            .unwrap();
        let mut spec = tools
            .catalog()
            .into_iter()
            .find(|spec| spec.name.as_str() == "run_commands")
            .unwrap();
        spec.timeout_ms = 2000;
        let plan = ToolExecutionPlan::new(
            normalized.execution_id,
            normalized.call,
            &spec,
            normalized.resolved_resource_keys,
        )
        .unwrap();
        let (observed_sender, mut observed) = tokio::sync::mpsc::channel(1);
        let release = Arc::new(tokio::sync::Notify::new());
        let release_observer = release.clone();
        let observer = ToolObservationSender(Arc::new(move |checkpoint, _captures| {
            let sender = observed_sender.clone();
            let release = release_observer.clone();
            Box::pin(async move {
                sender.send(checkpoint).await.unwrap();
                release.notified().await;
                Vec::new()
            })
        }));
        let (sender, cancellation) = cancellation_channel();
        let mut execution = tools.execute_interruptible(plan, Some(observer), cancellation);
        let checkpoint = tokio::select! {
            checkpoint = observed.recv() => checkpoint.unwrap(),
            outcome = &mut execution => panic!("execution ended before checkpoint: {outcome:?}"),
        };
        assert!(
            serde_json::to_string(&checkpoint)
                .unwrap()
                .contains("RETAINED")
        );
        if cancel {
            sender.send_replace(true);
            // Acknowledgement crosses the original deadline. The operator
            // cancellation must keep polling this exact execution, not drop it.
            assert!(
                tokio::time::timeout(Duration::from_millis(2100), &mut execution)
                    .await
                    .is_err()
            );
            release.notify_one();
            let outcome = tokio::time::timeout(Duration::from_secs(1), execution)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(outcome.receipt.status, ToolResultStatus::Cancelled);
            assert_eq!(
                outcome.receipt.exit_reason.as_deref(),
                Some("agent_cancelled")
            );
            assert_eq!(
                outcome.result.output["commands"][0]["result"]["stdout"],
                "RETAINED"
            );
        } else {
            let outcome = tokio::time::timeout(Duration::from_secs(3), execution)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(outcome.receipt.status, ToolResultStatus::Cancelled);
            assert_eq!(outcome.receipt.exit_reason.as_deref(), Some("tool_timeout"));
        }
        assert!(!root.path().join("forbidden").exists());
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn cancelled_pty_observation_retains_the_completed_write_and_live_process() {
    let root = TemporaryDirectory::new("cancelled-pty-observation");
    let tools = ToolRegistry::for_project(root.path());
    let plan = |id: &str, name: &str, args| {
        tools
            .plan(
                ExecutionId::new(id),
                ToolCall::new(ToolCallId::new(id), ToolName::new(name), args),
            )
            .unwrap()
    };
    let opened = tools.execute(plan("open","start_pty",json!({"argv":["sh","-c",
        "stty raw -echo; printf READY; IFS= read -r first; printf 'ACK:%s' \"$first\"; IFS= read -r next; printf 'NEXT:%s' \"$next\""]
    }))).await.unwrap();
    let id = &opened.result.output["pty_session_id"];
    let poll = |key: &str, offset| {
        tools.execute(plan(
            key,
            "poll_pty",
            json!({"pty_session_id":id,"offset":offset,"wait_ms":3000}),
        ))
    };
    let ready = poll("ready", 0).await.unwrap();
    assert_eq!(ready.result.output["output"]["data"], "READY");
    // The child can print ACK before the blocking writer returns. On this
    // runtime only the post-flush observer checks cancellation on this thread.
    let observer = std::thread::current().id();
    let (entered, mut observing) = tokio::sync::watch::channel(());
    let (sender, mut stopped) = tokio::sync::watch::channel(false);
    let requested = stopped.clone();
    let cancellation = ToolCancellation::new(
        move || {
            if std::thread::current().id() == observer {
                entered.send_replace(());
            }
            *requested.borrow()
        },
        async move { stopped.changed().await.unwrap() },
    );
    let input = tools.execute_interruptible(
        plan(
            "write",
            "input_pty",
            json!({"pty_session_id":id,"input":"one\n","wait_ms":5000}),
        ),
        None,
        cancellation,
    );
    let stop_after_ack = async {
        let ack = poll("ack", 5).await.unwrap();
        assert_eq!(ack.result.output["output"]["data"], "ACK:one");
        observing.changed().await.unwrap();
        sender.send_replace(true);
    };
    let (written, ()) = tokio::time::timeout(Duration::from_secs(4), async {
        tokio::join!(input, stop_after_ack)
    })
    .await
    .unwrap();
    let receipt = written.unwrap();
    assert_eq!(receipt.receipt.status, ToolResultStatus::Succeeded);
    assert_eq!(receipt.result.output["bytes_written"], 4);
    assert_eq!(receipt.result.output["output"]["data"], "ACK:one");
    assert_eq!(receipt.result.output["status"], "running");
    let next = tools
        .execute(plan(
            "continue",
            "input_pty",
            json!({"pty_session_id":id,"input":"two\n","wait_ms":3000}),
        ))
        .await
        .unwrap();
    assert_eq!(next.result.output["output"]["data"], "NEXT:two");
    assert_eq!(next.result.output["completion"]["exit_code"], 0);
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn cancelled_pty_paste_releases_the_writer_without_sending_its_tail() {
    let root = TemporaryDirectory::new("cancelled-pty-paste");
    let tools = ToolRegistry::for_project(root.path());
    let plan = |id: &str, name: &str, args| {
        tools
            .plan(
                ExecutionId::new(id),
                ToolCall::new(ToolCallId::new(id), ToolName::new(name), args),
            )
            .unwrap()
    };
    let opened=tools.execute(plan("open","start_pty",json!({"argv":["sh","-c",
        "stty raw -echo; printf READY; while [ ! -f resume ]; do sleep 0.01; done; IFS= read -r line; printf '%s' \"$line\""]
    }))).await.unwrap();
    let id = &opened.result.output["pty_session_id"];
    let ready = tools
        .execute(plan(
            "ready",
            "poll_pty",
            json!({"pty_session_id":id,"wait_ms":3000}),
        ))
        .await
        .unwrap();
    assert_eq!(ready.result.output["output"]["data"], "READY");
    let (sender, cancellation) = cancellation_channel();
    let paste = tools.execute_interruptible(
        plan(
            "paste",
            "input_pty",
            json!({"pty_session_id":id,"input":"x".repeat(1300)}),
        ),
        None,
        cancellation,
    );
    let stop = async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        sender.send_replace(true);
    };
    let (outcome, ()) = tokio::join!(paste, stop);
    assert!(matches!(
        outcome,
        Err(crate::ports::tool::ToolExecutionError::Interrupted)
    ));
    let end = tools
        .execute(plan(
            "end",
            "input_pty",
            json!({"pty_session_id":id,"input":"\n"}),
        ))
        .await
        .unwrap();
    assert_eq!(end.result.output["bytes_written"], 1);
    std::fs::write(root.path().join("resume"), "").unwrap();
    let checked = tools
        .execute(plan(
            "read",
            "poll_pty",
            json!({"pty_session_id":id,"offset":5,"wait_ms":3000}),
        ))
        .await
        .unwrap();
    let delivered = checked.result.output["output"]["data"].as_str().unwrap();
    assert!(delivered.len() <= 512);
    assert_eq!(delivered, "x".repeat(delivered.len()));
}
