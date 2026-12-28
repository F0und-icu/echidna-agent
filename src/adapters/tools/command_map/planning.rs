//! Commander-only graph operations. The coordinator resolves identities,
//! validates published work and verifies accepted evidence before finishing.
use super::{Tool, decode_arguments, description};
use crate::ports::tool::ToolExecutorError;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Worker {
    id: String,
    name: String,
    purpose: String,
    persona: String,
    methods: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Task {
    workers: Vec<String>,
    title: String,
    objective: String,
    inputs: Vec<String>,
    resources: Vec<String>,
    acceptance: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    question: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    input_modality: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    task_selection: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    min_context: Option<u32>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Launch {
    mission: String,
    tasks: Vec<Task>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Advance {
    mission: String,
    reports: Vec<String>,
    reason: String,
    tasks: Vec<Task>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Verification {
    criterion: String,
    reports: Vec<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Finish {
    mission: String,
    report: String,
    verification: Vec<Verification>,
}

pub(super) fn arguments(tool: Tool, value: Value) -> Result<Value, ToolExecutorError> {
    Ok(match tool {
        Tool::Create => serde_json::to_value(decode_arguments::<Worker>(tool.name(), value)?),
        Tool::Launch => serde_json::to_value(decode_arguments::<Launch>(tool.name(), value)?),
        Tool::Advance => serde_json::to_value(decode_arguments::<Advance>(tool.name(), value)?),
        Tool::Finish => serde_json::to_value(decode_arguments::<Finish>(tool.name(), value)?),
        _ => unreachable!(),
    }
    .expect("Command arguments serialize as JSON"))
}

pub(super) fn schemas(tool: Tool) -> (String, Value, Value) {
    let text = json!({"type":"string","minLength":1});
    let strings = json!({"type":"array","items":text});
    let ids = json!({"type":"array","minItems":1,"items":text});
    match tool {
        Tool::Create => (
            description(
                "a new child is needed",
                "the child already exists",
                "a short reusable persona and method with clear checks",
                "child ID. Call model_apply before publishing",
                false,
            ),
            json!({"type":"object","properties":{"id":{"type":"string","pattern":"^[a-z0-9][a-z0-9_-]{0,63}$"},"name":text,"purpose":text,"persona":text,"methods":text},
                "required":["id","name","purpose","persona","methods"],"additionalProperties":false}),
            json!({"type":"object","properties":{"id":text},"required":["id"]}),
        ),
        Tool::Launch | Tool::Advance => {
            let tasks = json!({"type":"array","minItems":1,"items":{"type":"object","properties":{
                "workers":ids,"title":text,"objective":text,"inputs":strings,"resources":strings,"acceptance":ids,
                "question":text,"input_modality":{"type":"string","enum":["text","image"]},"min_context":{"type":"integer","minimum":1},
                "task_selection":{"type":"boolean","description":"Select history with an extra model request for this instruction only. Enable for ambiguous task history. Default off."}},
                "required":["workers","title","objective","inputs","resources","acceptance"],"additionalProperties":false}});
            let (guide, schema) = if tool == Tool::Launch {
                (
                    description(
                        "publishing the first independent tasks after child model checks",
                        "work depends on a finding or was already published",
                        "eligible worker IDs, exact criteria, input paths and exclusive output resources",
                        "published task IDs. Yield for the review notice",
                        false,
                    ),
                    json!({"type":"object","properties":{"mission":text,"tasks":tasks},"required":["mission","tasks"],"additionalProperties":false}),
                )
            } else {
                (
                    description(
                        "publishing follow-up work after review",
                        "evidence is still pending or the goal is verified",
                        "cite accepted report IDs, explain the decision and preserve any required worker and live process",
                        "published task IDs with dependencies from reports. Yield for review",
                        false,
                    ),
                    json!({"type":"object","properties":{"mission":text,"reports":ids,"reason":text,"tasks":tasks},"required":["mission","reports","reason","tasks"],"additionalProperties":false}),
                )
            };
            (
                guide,
                schema,
                json!({"type":"object","properties":{"published":ids},"required":["published"]}),
            )
        }
        Tool::Finish => (
            description(
                "every mission criterion has verified evidence",
                "work or verification remains open",
                "one standalone final call with exact criteria and accepted report IDs. Put the user-facing answer, deliverables, checks and limits in report",
                "confirmed mission completion ends this turn",
                false,
            ),
            json!({"type":"object","properties":{"mission":text,"report":text,"verification":{"type":"array","minItems":1,
                "items":{"type":"object","properties":{"criterion":text,"reports":ids},"required":["criterion","reports"],"additionalProperties":false}}},
                "required":["mission","report","verification"],"additionalProperties":false}),
            json!({"type":"object","properties":{"ok":{"const":true},"mission":text,"state":{"const":"completed"}},"required":["ok","mission","state"]}),
        ),
        _ => unreachable!(),
    }
}
