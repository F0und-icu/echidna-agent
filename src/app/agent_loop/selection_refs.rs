//! Compact only the selector's wire view. The captured candidates, decision,
//! source ranges and primary request keep the original identifiers.

use std::collections::BTreeMap;

use crate::domain::task_context::{SelectionCandidates, TaskSelectionDecision};
use serde_json::Value;

pub(super) const VERSION: u8 = 5;

fn labels(candidates: &SelectionCandidates) -> impl Iterator<Item = (&str, String)> {
    let tasks = candidates
        .tasks
        .iter()
        .enumerate()
        .map(|(index, task)| (task.reference.as_str(), format!("t{index}")));
    // History IDs are long and repeat the same project and Session. Keep
    // informative references such as memory paths and summary IDs intact.
    let history = candidates
        .context
        .iter()
        .enumerate()
        .filter(|(_, row)| row.source_event_ref.as_deref() == Some(row.reference.as_str()))
        .map(|(index, row)| (row.reference.as_str(), format!("h{index}")));
    std::iter::once((candidates.input.reference.as_str(), "input".to_owned()))
        .chain(tasks)
        .chain(history)
}

// Only walk reference fields in typed, serialized candidates and decisions.
// A literal identifier in an excerpt, objective or gap must stay verbatim.
fn translate(value: &mut Value, refs: &BTreeMap<&str, &str>) {
    match value {
        Value::Object(fields) => {
            for (key, value) in fields {
                match key.as_str() {
                    "ref"
                    | "input_ref"
                    | "task_ref"
                    | "context_ref"
                    | "source_ref"
                    | "source_event_ref"
                    | "source_event_id"
                    | "history_event_ref"
                    | "excerpt_from_task_ref"
                    | "supersedes" => replace(value, refs),
                    "required_context_refs"
                    | "related_task_refs"
                    | "summary_task_refs"
                    | "expansion_references"
                    | "source_event_refs" => {
                        for item in value.as_array_mut().expect("typed reference list") {
                            replace(item, refs);
                        }
                    }
                    _ => translate(value, refs),
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                translate(item, refs);
            }
        }
        _ => {}
    }
}

fn replace(value: &mut Value, refs: &BTreeMap<&str, &str>) {
    if let Some(replacement) = value.as_str().and_then(|id| refs.get(id)) {
        *value = Value::from(*replacement);
    }
}

pub(super) fn compact(candidates: &SelectionCandidates, payload: &mut Value) {
    let pairs = labels(candidates).collect::<Vec<_>>();
    let refs = pairs
        .iter()
        .map(|(id, label)| (*id, label.as_str()))
        .collect();
    translate(payload, &refs);
}

pub(crate) fn parse_selection(
    output: &str,
    candidates: &SelectionCandidates,
    version: Option<u8>,
) -> serde_json::Result<TaskSelectionDecision> {
    // Decode against the strict schema first, including duplicate fields.
    let decision: TaskSelectionDecision = serde_json::from_str(output)?;
    if version != Some(VERSION) {
        return Ok(decision);
    }
    let pairs = labels(candidates).collect::<Vec<_>>();
    let refs = pairs
        .iter()
        .map(|(id, label)| (label.as_str(), *id))
        .collect();
    let mut value = serde_json::to_value(decision)?;
    translate(&mut value, &refs);
    serde_json::from_value(value)
}
