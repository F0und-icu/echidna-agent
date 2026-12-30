//! Poll, input, resize and stop controls for a live PTY session.

use std::io::{self, Write};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::watch;

use portable_pty::PtySize;

use crate::domain::tools::{
    PtySessionCompletion, PtySessionId, PtySessionStatus, ResourceKey, ToolExecutionOutcome,
    ToolExecutionPlan,
};
use crate::ports::tool::{ToolCancellation, ToolExecutionError, ToolExecutorError};

use super::super::output::{OffsetError, lock_captured_output};
use super::super::{decode_arguments, invalid_arguments, invalid_plan};
use super::{PtySessions, lock_killer, lock_master, lock_table, lock_writer};

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PtySessionIdArgs {
    pty_session_id: PtySessionId,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PollPtyArgs {
    pty_session_id: PtySessionId,
    #[serde(default)]
    offset: u64,
    #[serde(default)]
    wait_ms: u64,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct InputPtyArgs {
    pty_session_id: PtySessionId,
    input: String,
    #[serde(default = "input_window")]
    wait_ms: u64,
}

fn input_window() -> u64 {
    200
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ResizePtyArgs {
    pty_session_id: PtySessionId,
    rows: u16,
    cols: u16,
}

pub(in crate::adapters::tools) fn normalize_poll(
    value: Value,
) -> Result<(Value, Vec<ResourceKey>), ToolExecutorError> {
    let arguments: PollPtyArgs = decode_arguments("poll_pty", value)?;
    validate_session_id("poll_pty", &arguments.pty_session_id)?;
    validate_wait("poll_pty", arguments.wait_ms)?;
    let session_id = arguments.pty_session_id.clone();
    Ok((
        serde_json::to_value(arguments).expect("PollPtyArgs serialization cannot fail"),
        vec![ResourceKey::pty(session_id.as_str())],
    ))
}

fn validate_wait(name: &str, wait_ms: u64) -> Result<(), ToolExecutorError> {
    if wait_ms > 5000 {
        return Err(invalid_arguments(
            name,
            "wait_ms must be between 0 and 5000",
        ));
    }
    Ok(())
}

pub(in crate::adapters::tools) fn normalize_input(
    value: Value,
) -> Result<(Value, Vec<ResourceKey>), ToolExecutorError> {
    let arguments: InputPtyArgs = decode_arguments("input_pty", value)?;
    validate_session_id("input_pty", &arguments.pty_session_id)?;
    validate_wait("input_pty", arguments.wait_ms)?;
    let session_id = arguments.pty_session_id.clone();
    Ok((
        serde_json::to_value(arguments).expect("InputPtyArgs serialization cannot fail"),
        vec![ResourceKey::pty(session_id.as_str())],
    ))
}

pub(in crate::adapters::tools) fn normalize_resize(
    value: Value,
) -> Result<(Value, Vec<ResourceKey>), ToolExecutorError> {
    let arguments: ResizePtyArgs = decode_arguments("resize_pty", value)?;
    validate_session_id("resize_pty", &arguments.pty_session_id)?;
    validate_size(&arguments)?;
    let session_id = arguments.pty_session_id.clone();
    Ok((
        serde_json::to_value(arguments).expect("ResizePtyArgs serialization cannot fail"),
        vec![ResourceKey::pty(session_id.as_str())],
    ))
}

pub(in crate::adapters::tools) fn normalize_stop(
    value: Value,
) -> Result<(Value, Vec<ResourceKey>), ToolExecutorError> {
    let arguments: PtySessionIdArgs = decode_arguments("stop_pty", value)?;
    validate_session_id("stop_pty", &arguments.pty_session_id)?;
    let session_id = arguments.pty_session_id.clone();
    Ok((
        serde_json::to_value(arguments).expect("PtySessionIdArgs serialization cannot fail"),
        vec![ResourceKey::pty(session_id.as_str())],
    ))
}

pub(in crate::adapters::tools) async fn execute_poll(
    sessions: &PtySessions,
    plan: ToolExecutionPlan,
    cancellation: ToolCancellation,
) -> ToolExecutionOutcome {
    let arguments: PollPtyArgs = match decode_arguments("poll_pty", plan.call.arguments.clone()) {
        Ok(arguments) => arguments,
        Err(error) => return invalid_plan(plan, error),
    };
    observe(sessions, plan, cancellation, arguments, None).await
}

async fn observe(
    sessions: &PtySessions,
    plan: ToolExecutionPlan,
    cancellation: ToolCancellation,
    arguments: PollPtyArgs,
    written: Option<usize>,
) -> ToolExecutionOutcome {
    let mut changes = sessions.changed.subscribe();
    let deadline =
        tokio::time::Instant::now() + std::time::Duration::from_millis(arguments.wait_ms);
    let (snapshot, output) = loop {
        let snapshot = {
            let table = lock_table(&sessions.sessions);
            let Some(session) = table.entries.get(&arguments.pty_session_id) else {
                return unknown_session(plan, &arguments.pty_session_id);
            };
            (
                session.status,
                session.output.clone(),
                session.completion.clone(),
            )
        };
        let finished = arguments.wait_ms == 0
            || cancellation.is_cancelled()
            || snapshot.2.is_some()
            || tokio::time::Instant::now() >= deadline;
        // A terminal can echo before the application answers. Collect the
        // write window once, rather than copying output on every wake.
        if finished || written.is_none() {
            let output = lock_captured_output(&snapshot.1)
                .slice_after_offset(arguments.offset, plan.output_policy.max_bytes);
            if finished
                || !matches!(&output, Ok(data) if data.data.is_empty() && data.read_error.is_none())
            {
                break (snapshot, output);
            }
        }
        tokio::select! {
            // Stop only the wait. Take a final observation to pair the read.
            () = cancellation.wait() => {},
            _ = tokio::time::sleep_until(deadline) => {},
            _ = changes.changed() => {},
        }
    };
    let mut outcome = match output {
        Ok(output) => {
            let mut outcome = ToolExecutionOutcome::succeeded(
                plan,
                json!({
                    "pty_session_id": arguments.pty_session_id,
                    "status": snapshot.0,
                    "output": output,
                    "completion": snapshot.2,
                }),
            );
            record_companion(sessions, &arguments.pty_session_id, &mut outcome);
            if snapshot.2.is_some() {
                outcome.pending_captures = terminal_captures(sessions, &arguments.pty_session_id);
            }
            outcome
        }
        Err(error) => ToolExecutionOutcome::failed(
            plan,
            "pty_offset_out_of_range",
            json!({
                "pty_session_id": arguments.pty_session_id,
                "output": offset_error_value(error),
            }),
        ),
    };
    if let Some(written) = written {
        outcome.result.output["bytes_written"] = json!(written);
    }
    outcome
}

// A script launch is asynchronous. Its parent receipt reserved the ID only.
// Persist the program and process identity when the Agent observes it.
fn record_companion(sessions: &PtySessions, id: &PtySessionId, outcome: &mut ToolExecutionOutcome) {
    let table = lock_table(&sessions.sessions);
    let entry = &table.entries[id];
    if let Some(parent) = &entry.parent {
        outcome.result.output["companion"] =
            json!({"parent":parent,"program":entry.program,"pid":entry.pid});
    }
}

fn terminal_captures(
    sessions: &PtySessions,
    id: &PtySessionId,
) -> Vec<crate::domain::tools::PendingOutputCapture> {
    let table = lock_table(&sessions.sessions);
    let Some(session) = table
        .entries
        .get(id)
        .filter(|session| session.completion.is_some())
    else {
        return Vec::new();
    };
    vec![
        lock_captured_output(&session.output)
            .capture(crate::domain::tools::OutputStream::Pty, None),
    ]
}

pub(in crate::adapters::tools) async fn execute_input(
    sessions: &PtySessions,
    plan: ToolExecutionPlan,
    cancellation: ToolCancellation,
) -> Result<ToolExecutionOutcome, ToolExecutionError> {
    let arguments: InputPtyArgs = match decode_arguments("input_pty", plan.call.arguments.clone()) {
        Ok(arguments) => arguments,
        Err(error) => return Ok(invalid_plan(plan, error)),
    };
    let handles = {
        let table = lock_table(&sessions.sessions);
        let Some(session) = table.entries.get(&arguments.pty_session_id) else {
            return Ok(unknown_session(plan, &arguments.pty_session_id));
        };
        if session.status != PtySessionStatus::Running {
            return Ok(not_running(plan, &arguments.pty_session_id, session.status));
        }
        session
            .writer
            .clone()
            .zip(session.master.clone())
            .map(|(writer, master)| (writer, master, session.output.clone()))
    };
    let Some((writer, _master, output)) = handles else {
        return Ok(ToolExecutionOutcome::failed(
            plan,
            "pty_input_closed",
            json!({"pty_session_id": arguments.pty_session_id, "error": "PTY input is closed"}),
        ));
    };
    let input = arguments.input;
    let deadline = Instant::now() + Duration::from_millis(plan.timeout_ms);
    let write_cancel = cancellation.clone();
    let write = tokio::task::spawn_blocking(move || {
        let mut writer = lock_writer(&writer);
        let offset = lock_captured_output(&output).pty_cursor();
        let mut written = 0;
        while written < input.len() {
            // Dropping the async wait does not stop a blocking writer.
            if write_cancel.is_cancelled() || Instant::now() >= deadline {
                return Err((written, io::Error::other("PTY input interrupted")));
            }
            let next = &input.as_bytes()[written..];
            #[cfg(target_os = "macos")]
            let next = {
                let chunk = &next[..next.len().min(256)];
                if !(input.len() == 1 && chunk[0].is_ascii_control())
                    && pending_input(&**lock_master(&_master)).map_err(|error| (written, error))?
                        + chunk.len()
                        > 512
                {
                    std::thread::sleep(Duration::from_millis(1));
                    continue;
                }
                chunk
            };
            match writer.write(next) {
                Ok(0) => return Err((written, io::ErrorKind::WriteZero.into())),
                Ok(count) => written += count,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err((written, e)),
            }
        }
        writer
            .flush()
            .map(|()| (written, offset))
            .map_err(|error| (written, error))
    });
    // A blocked write has unknown effects. Once flush is confirmed, stopping
    // only ends the observation window and must preserve the write receipt.
    let write_result = tokio::select! {
        biased;
        result = write => result,
        () = cancellation.wait() => return Err(ToolExecutionError::Interrupted),
    };
    Ok(match write_result {
        Ok(Ok((written, offset))) => {
            let wait = Duration::from_millis(arguments.wait_ms)
                .min(deadline.saturating_duration_since(Instant::now()));
            observe(
                sessions,
                plan,
                cancellation,
                PollPtyArgs {
                    pty_session_id: arguments.pty_session_id,
                    offset,
                    wait_ms: wait.as_millis() as u64,
                },
                Some(written),
            )
            .await
        }
        Ok(Err(_)) if cancellation.is_cancelled() => return Err(ToolExecutionError::Interrupted),
        Ok(Err((written, error))) => ToolExecutionOutcome::failed(
            plan,
            "pty_input_failed",
            json!({"pty_session_id": arguments.pty_session_id, "bytes_written": written, "error": error.to_string()}),
        ),
        Err(error) => ToolExecutionOutcome::failed(
            plan,
            "pty_input_failed",
            json!({"pty_session_id": arguments.pty_session_id, "error": error.to_string()}),
        ),
    })
}

// Darwin reports queued slave input on the master. A burst that fills its
// 1024-byte queue can corrupt typeahead as a line editor switches modes.
// Keep half free for edits and control input. Other kernels report output.
#[cfg(target_os = "macos")]
fn pending_input(master: &dyn portable_pty::MasterPty) -> io::Result<usize> {
    let fd = master
        .as_raw_fd()
        .expect("native macOS PTY has a master fd");
    let mut pending: libc::c_int = 0;
    // SAFETY: the borrowed master owns fd and FIONREAD writes one C int.
    if unsafe { libc::ioctl(fd, libc::FIONREAD, &mut pending) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(pending as usize)
}

pub(in crate::adapters::tools) async fn execute_resize(
    sessions: &PtySessions,
    plan: ToolExecutionPlan,
) -> ToolExecutionOutcome {
    let arguments: ResizePtyArgs = match decode_arguments("resize_pty", plan.call.arguments.clone())
    {
        Ok(arguments) => arguments,
        Err(error) => return invalid_plan(plan, error),
    };
    if let Err(error) = validate_size(&arguments) {
        return invalid_plan(plan, error);
    }
    let master = {
        let table = lock_table(&sessions.sessions);
        let Some(session) = table.entries.get(&arguments.pty_session_id) else {
            return unknown_session(plan, &arguments.pty_session_id);
        };
        if session.status != PtySessionStatus::Running {
            return not_running(plan, &arguments.pty_session_id, session.status);
        }
        session.master.clone()
    };
    let Some(master) = master else {
        return ToolExecutionOutcome::failed(
            plan,
            "pty_resize_unavailable",
            json!({"pty_session_id": arguments.pty_session_id, "error": "PTY terminal is closed"}),
        );
    };
    let size = PtySize {
        rows: arguments.rows,
        cols: arguments.cols,
        pixel_width: 0,
        pixel_height: 0,
    };
    let resize_result =
        tokio::task::spawn_blocking(move || lock_master(&master).resize(size)).await;
    match resize_result {
        Ok(Ok(())) => ToolExecutionOutcome::succeeded(
            plan,
            json!({
                "pty_session_id": arguments.pty_session_id,
                "rows": arguments.rows,
                "cols": arguments.cols,
            }),
        ),
        Ok(Err(error)) => ToolExecutionOutcome::failed(
            plan,
            "pty_resize_failed",
            json!({"pty_session_id": arguments.pty_session_id, "error": error.to_string()}),
        ),
        Err(error) => ToolExecutionOutcome::failed(
            plan,
            "pty_resize_failed",
            json!({"pty_session_id": arguments.pty_session_id, "error": error.to_string()}),
        ),
    }
}

pub(in crate::adapters::tools) async fn execute_stop(
    sessions: &PtySessions,
    plan: ToolExecutionPlan,
) -> ToolExecutionOutcome {
    let arguments: PtySessionIdArgs =
        match decode_arguments("stop_pty", plan.call.arguments.clone()) {
            Ok(arguments) => arguments,
            Err(error) => return invalid_plan(plan, error),
        };
    let (terminal, killer) = {
        let mut table = lock_table(&sessions.sessions);
        let Some(session) = table.entries.get_mut(&arguments.pty_session_id) else {
            return unknown_session(plan, &arguments.pty_session_id);
        };
        if let Some(completion) = session.completion.clone() {
            let status = session.status;
            drop(table);
            return terminal_outcome(
                sessions,
                plan,
                &arguments.pty_session_id,
                status,
                completion,
                true,
            );
        }
        (session.terminal_receiver(), session.request_stop())
    };
    // `kill` is a synchronous portable-pty call. It is deliberately run off
    // the Tokio runtime; a natural completion may win this race, and the
    // supervisor remains the sole terminal publication authority.
    if let Some(killer) = killer {
        sessions.changed.send_replace(());
        let _ = tokio::task::spawn_blocking(move || lock_killer(&killer).kill()).await;
    }
    let Some((status, completion)) =
        wait_for_terminal(sessions, &arguments.pty_session_id, terminal).await
    else {
        return ToolExecutionOutcome::failed(
            plan,
            "pty_terminal_unavailable",
            json!({
                "pty_session_id": arguments.pty_session_id,
                "error": "PTY terminal state was not published",
            }),
        );
    };
    terminal_outcome(
        sessions,
        plan,
        &arguments.pty_session_id,
        status,
        completion,
        false,
    )
}

async fn wait_for_terminal(
    sessions: &PtySessions,
    session_id: &PtySessionId,
    mut terminal: watch::Receiver<()>,
) -> Option<(PtySessionStatus, PtySessionCompletion)> {
    loop {
        {
            let table = lock_table(&sessions.sessions);
            let session = table.entries.get(session_id)?;
            if let Some(completion) = session.completion.clone() {
                return Some((session.status, completion));
            }
        }
        if terminal.changed().await.is_err() {
            return None;
        }
    }
}

fn terminal_outcome(
    sessions: &PtySessions,
    plan: ToolExecutionPlan,
    session_id: &PtySessionId,
    status: PtySessionStatus,
    completion: PtySessionCompletion,
    already_terminal: bool,
) -> ToolExecutionOutcome {
    let mut outcome = ToolExecutionOutcome::succeeded(
        plan,
        json!({
            "pty_session_id": session_id,
            "status": status,
            "completion": completion,
            "already_terminal": already_terminal,
        }),
    );
    record_companion(sessions, session_id, &mut outcome);
    outcome.pending_captures = terminal_captures(sessions, session_id);
    outcome
}

fn unknown_session(plan: ToolExecutionPlan, session_id: &PtySessionId) -> ToolExecutionOutcome {
    ToolExecutionOutcome::failed(
        plan,
        "pty_session_not_found",
        json!({"pty_session_id": session_id, "error": "PTY handle is unknown in this runtime; historical or other-runtime handles may be expired. No process was reattached."}),
    )
}

fn not_running(
    plan: ToolExecutionPlan,
    session_id: &PtySessionId,
    status: PtySessionStatus,
) -> ToolExecutionOutcome {
    ToolExecutionOutcome::failed(
        plan,
        "pty_session_not_running",
        json!({"pty_session_id": session_id, "status": status, "error": "PTY session is not accepting controls"}),
    )
}

fn validate_session_id(
    tool_name: &str,
    session_id: &PtySessionId,
) -> Result<(), ToolExecutorError> {
    if session_id.as_str().is_empty() {
        return Err(invalid_arguments(
            tool_name,
            "`pty_session_id` must not be empty",
        ));
    }
    Ok(())
}

fn validate_size(arguments: &ResizePtyArgs) -> Result<(), ToolExecutorError> {
    if arguments.rows == 0 || arguments.cols == 0 {
        return Err(invalid_arguments(
            "resize_pty",
            "`rows` and `cols` must be greater than zero",
        ));
    }
    Ok(())
}

fn offset_error_value(error: OffsetError) -> Value {
    json!({
        "error": error.reason,
        "reason": error.reason,
        "requested_offset": error.requested,
        "available_offset": error.available,
    })
}
