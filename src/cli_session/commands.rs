//! Operator-only read projection. Output text is never process evidence.
use std::collections::BTreeMap;

use serde::Serialize;
use serde_json::Value;

use super::{
    CliError, ContentItem, EventId, OccurredAt, SessionReducer, SessionState,
    discover_current_project, print_json, require_session, session_error,
};
use crate::adapters::capabilities;
use crate::adapters::project_event_store::{
    ProjectEventStoreError, visit_existing_session_records,
};
use crate::domain::tools::{
    CommandFact, ExecutionReceipt, MAX_COMMANDS, OutputCapture, OutputStream, SubcommandCheckpoint,
    ToolExecutionOutcome, ToolResultStatus,
};
use crate::terminal_content::escaped_text;

pub(crate) fn is_command(name: &str) -> bool {
    matches!(name, "run_command" | "run_commands")
}

#[derive(Serialize)]
struct Row<'a> {
    schema_revision: u8,
    scope_ref: &'a str,
    call_id: &'a str,
    child_index: Option<u8>,
    receipt_ref: Option<&'a str>,
    receipt_state: &'static str,
    observed_at: String,
    evidence_ref: &'a str,
    call_end: &'static str,
    call_summary: String,
    coverage: &'static str,
    #[serde(flatten)]
    process: Process,
}

#[derive(Serialize)]
struct Process {
    direct_process: &'static str,
    exit_code: Option<i32>,
    signal: Option<i32>,
    interrupted: bool,
    capture: &'static str,
    preview_truncated: bool,
    summary: String,
}

fn call_end(receipt: Option<&ExecutionReceipt>) -> (&'static str, &'static str) {
    match receipt {
        None => ("unrecorded", "Call end unrecorded"),
        Some(r) if r.exit_reason.as_deref() == Some("tool_timeout") => {
            ("wait_expired", "Wait expired")
        }
        Some(r) if r.status == ToolResultStatus::Cancelled => ("aborted", "Call aborted"),
        Some(_) => ("returned", "Call returned"),
    }
}

fn member(output: &Value, index: u8) -> Option<&Value> {
    output
        .get("commands")?
        .as_array()?
        .iter()
        .find(|c| c.get("index").and_then(Value::as_u64) == Some(u64::from(index)))?
        .get("result")
}

fn process(
    index: Option<u8>,
    output: Option<&Value>,
    captures: &[OutputCapture],
    fact: Option<CommandFact>,
) -> Process {
    let interrupted = matches!(fact, Some(CommandFact::Interrupted(_)));
    let signal = match fact {
        Some(CommandFact::Terminated(n) | CommandFact::Interrupted(Some(n))) => Some(n),
        _ => None,
    };
    let exit_code = output
        .and_then(|o| o.get("exit_code")?.as_i64())
        .and_then(|code| i32::try_from(code).ok());
    let (direct_process, description) = match (exit_code, signal, fact) {
        (Some(0), _, _) => (
            "exited",
            "Direct process exited successfully (0)".to_owned(),
        ),
        (Some(code), _, _) => ("exited", format!("Direct process exited ({code})")),
        (_, Some(n), _) => (
            "terminated",
            format!("Direct process terminated (signal {n})"),
        ),
        (_, _, Some(CommandFact::NotStarted)) => ("not_started", "Not started".to_owned()),
        _ => (
            "unconfirmed",
            "Direct process result unconfirmed".to_owned(),
        ),
    };
    let preview_truncated = output.and_then(|o| o.get("truncated")?.as_bool()) == Some(true);
    let mut streams = captures.iter().filter(|c| c.child_index == index);
    let (capture, detail) = if streams.clone().any(|c| c.retained_bytes < c.observed_bytes) {
        ("truncated", "Output truncated")
    } else if streams.clone().any(|c| !c.complete) {
        ("incomplete", "Output incomplete")
    } else if streams.clone().any(|c| c.stream == OutputStream::Stdout)
        && streams.any(|c| c.stream == OutputStream::Stderr)
    {
        ("complete", "Capture complete")
    } else if preview_truncated {
        ("truncated", "Output truncated")
    } else if output.is_none() || direct_process == "not_started" {
        ("missing", "No output capture recorded")
    } else {
        ("unknown", "Capture completeness unknown")
    };
    let prefix = if interrupted {
        "Operation interrupted. "
    } else {
        ""
    };
    let preview = if preview_truncated && capture != "truncated" {
        " · Preview truncated"
    } else {
        ""
    };
    Process {
        direct_process,
        exit_code,
        signal,
        interrupted,
        capture,
        preview_truncated,
        summary: format!("{prefix}{description} · {detail}{preview}"),
    }
}

fn observed_time(value: &str) -> Result<String, CliError> {
    if value.starts_with("unix:") {
        capabilities::timestamp(value).map_err(|error| session_error(error.to_string()))
    } else {
        Ok(value.to_owned())
    }
}

fn observation(
    index: Option<u8>,
    facts: &[(Option<u8>, CommandFact)],
    receipt: Option<&ExecutionReceipt>,
) -> Option<CommandFact> {
    if receipt.and_then(|r| r.exit_reason.as_deref())
        == Some("agent_cancelled_before_process_start")
    {
        return Some(CommandFact::NotStarted);
    }
    facts
        .iter()
        .find(|(child, _)| child == &index)
        .map(|(_, fact)| *fact)
}

pub(crate) fn checkpoint_summary(checkpoint: &SubcommandCheckpoint, at: &OccurredAt) -> String {
    let row = process(
        Some(checkpoint.index),
        Some(&checkpoint.result),
        &checkpoint.output_captures,
        checkpoint.command_fact,
    );
    let time = observed_time(at.as_str()).expect("generated checkpoint time");
    format!("{} · Recorded {time}", row.summary)
}

pub(crate) fn live_summary(
    outcome: &ToolExecutionOutcome,
    checkpoints: &[Option<String>],
    at: &OccurredAt,
) -> String {
    let receipt = &outcome.receipt;
    let (_, end) = call_end(Some(receipt));
    let mut lines = vec![format!("{end} · Receipt saved")];
    for i in 0..checkpoints.len().max(1) {
        if let Some(Some(summary)) = checkpoints.get(i) {
            lines.push(format!("#{} {summary}", i + 1));
            continue;
        }
        let index = (!checkpoints.is_empty()).then_some(i as u8);
        let output = match index {
            Some(n) => member(&outcome.result.output, n),
            None => Some(&outcome.result.output),
        };
        let fact = observation(index, &outcome.command_facts, Some(receipt));
        let row = process(index, output, &receipt.output_captures, fact);
        let label = index.map(|i| format!("#{} ", i + 1)).unwrap_or_default();
        lines.push(format!("{label}{}", row.summary));
    }
    let time = observed_time(at.as_str()).expect("generated receipt time");
    format!(
        "{}\nRecorded {time} · Direct processes only · No automatic replay.\n",
        lines.join("\n")
    )
}

pub(crate) fn print(session: &str, filter: Option<&str>, json: bool) -> Result<(), CliError> {
    let project = discover_current_project()?;
    let session_id = require_session(&project, session)?;
    let observations = capabilities::commands::read(&project, session)
        .map_err(|e| session_error(e.to_string()))?;
    let mut state = SessionState::default();
    let mut times = BTreeMap::<EventId, OccurredAt>::new();
    let mut checkpoints = BTreeMap::new();
    // Replay in place. Do not hold a second copy of the full event log
    // (including request audits and media) for a read-only history view.
    let path = project.session_stream_path_existing(&session_id)?;
    visit_existing_session_records(&project, &session_id, &mut |event, start, _, _, _| {
        let len = state.subcommand_checkpoints().len();
        SessionReducer
            .apply_in_place(&mut state, event)
            .map_err(|e| ProjectEventStoreError::InvalidEventRecord {
                path: path.clone(),
                offset: start as u64,
                reason: e.to_string(),
            })?;
        if let Some(child) = state.subcommand_checkpoints().get(len) {
            checkpoints.insert(
                (child.call_id.clone(), child.index),
                (event.event_id.clone(), len),
            );
        }
        times
            .entry(event.event_id.clone())
            .or_insert_with(|| event.occurred_at.clone());
        Ok(())
    })?;
    let paired: BTreeMap<_, _> = state
        .history_items_with_event_ids()
        .filter_map(|(id, item)| match item {
            ContentItem::ToolResult { result } => Some((&result.call_id, (id, result))),
            _ => None,
        })
        .collect();
    let mut rows = Vec::new();
    for (call_event, item) in state.history_items_with_event_ids() {
        let ContentItem::ToolCall { call } = item else {
            continue;
        };
        if !is_command(call.name.as_str()) || filter.is_some_and(|f| f != call.call_id.as_str()) {
            continue;
        }
        let record = state.receipt_for_call(&call.call_id);
        let receipt = record.map(|r| &r.receipt);
        let pair = paired.get(&call.call_id).copied();
        // A pre-execution failure has a durable Result and deliberately
        // has no Receipt. An ordinary output without a Receipt proves less.
        let pre_execution =
            pair.filter(|(_, result)| record.is_none() && result.is_pre_execution_failure());
        let result =
            record.and_then(|r| r.result.as_ref().or_else(|| pair.map(|(_, result)| result)));
        let failure = observations
            .get(crate::domain::tools::ExecutionId::for_model_call(&call.call_id).as_str())
            .filter(|a| {
                record.is_none() && a.facts.is_none() && a.call_id == call.call_id.as_str()
            });
        let (receipt_state, saved) = if receipt.is_some() {
            ("saved", "Receipt saved")
        } else if pre_execution.is_some() {
            ("not_applicable", "No receipt required before execution")
        } else if failure.is_some() {
            ("save_failed", "Receipt save failed")
        } else {
            ("missing", "Receipt missing")
        };
        let (end, call_label) = match pre_execution {
            Some((_, result)) if result.output["failure"]["code"] == "tool_not_started" => {
                ("aborted", "Call aborted")
            }
            Some(_) => ("returned", "Call returned"),
            None => call_end(receipt),
        };
        let count = if call.name.as_str() == "run_commands" {
            call.arguments
                .get("commands")
                .and_then(Value::as_array)
                .map_or(0, |a| a.len().min(MAX_COMMANDS))
        } else {
            0
        };
        for i in 0..count.max(1) {
            let index = (count != 0).then_some(i as u8);
            let checkpoint = index.and_then(|n| checkpoints.get(&(call.call_id.clone(), n)));
            let child = checkpoint.map(|(_, pos)| &state.subcommand_checkpoints()[*pos]);
            let source = checkpoint
                .map(|(id, _)| id)
                .or_else(|| record.map(|r| &r.event_id))
                .or_else(|| pre_execution.map(|(id, _)| id))
                .unwrap_or(call_event);
            let observed = failure
                .filter(|_| child.is_none() && pre_execution.is_none())
                .map_or(times[source].as_str(), |a| a.observed_at.as_str());
            let output = child.map(|c| &c.result).or_else(|| {
                result.and_then(|r| match index {
                    Some(n) => member(&r.output, n),
                    None => Some(&r.output),
                })
            });
            let captures = child
                .map(|c| &c.output_captures)
                .or_else(|| receipt.map(|r| &r.output_captures));
            let fingerprint = child
                .map(|c| &c.plan_fingerprint)
                .or_else(|| receipt.map(|r| &r.plan_fingerprint));
            let facts = observations
                .get(source.as_str())
                .filter(|a| {
                    a.call_id == call.call_id.as_str()
                        && a.observed_at == observed
                        && Some(&a.plan_fingerprint) == fingerprint
                })
                .and_then(|a| a.facts.as_deref())
                .unwrap_or_default();
            let fact = if pre_execution.is_some() {
                Some(CommandFact::NotStarted)
            } else {
                observation(index, facts, receipt)
            };
            let process = process(index, output, captures.map_or(&[], Vec::as_slice), fact);
            let coverage = if index.is_some() {
                "batch_member"
            } else if receipt.is_some() || pre_execution.is_some() {
                "direct_only"
            } else {
                "unknown"
            };
            rows.push(Row {
                schema_revision: 2,
                scope_ref: project.project_id().as_str(),
                call_id: call.call_id.as_str(),
                child_index: index,
                receipt_ref: record.map(|r| r.event_id.as_str()),
                receipt_state,
                observed_at: observed_time(observed)?,
                evidence_ref: source.as_str(),
                call_end: end,
                call_summary: format!("{call_label} · {saved}"),
                coverage,
                process,
            });
        }
    }
    if filter.is_some() && rows.is_empty() {
        return Err(session_error(
            "Command not found in this Session".to_owned(),
        ));
    }
    if json {
        return print_json(&serde_json::json!({
            "schema_revision": 2,
            "scope_ref": project.project_id().as_str(),
            "session_id": session,
            "rows": rows,
        }));
    }
    println!("Command history · Direct processes only · No input rights or automatic replay");
    for row in rows {
        let label = row
            .child_index
            .map(|i| format!(" #{}", i + 1))
            .unwrap_or_default();
        println!(
            "{}{label} · {} · {}\n  Recorded {} · Source {}",
            escaped_text(row.call_id),
            row.call_summary,
            row.process.summary,
            escaped_text(&row.observed_at),
            escaped_text(row.evidence_ref)
        );
    }
    Ok(())
}
