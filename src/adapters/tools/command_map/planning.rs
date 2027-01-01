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
    #[serde(skip_serializing_if = "Option::is_none")]
    file_inputs: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    subjects: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    context_mode: Option<ContextMode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    knowledge_refs: Option<Vec<String>>,
    resources: Vec<String>,
    acceptance: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    conditional_criteria: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    replaces: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    mission_criteria: Option<Vec<String>>,
    #[serde(skip_serializing_if = "absent_question")]
    question: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    proposition: Option<Proposition>,
    #[serde(skip_serializing_if = "Option::is_none")]
    input_modality: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    task_selection: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    min_context: Option<u32>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum ContextMode {
    Shared,
    EvidenceOnly,
    Independent,
    Synthesis,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Proposition {
    statement: String,
    version: String,
    boundary: String,
    check: String,
}

// Some providers emit an empty optional question on a regular work item.
fn absent_question(question: &Option<String>) -> bool {
    question.as_ref().is_none_or(String::is_empty)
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
    #[serde(skip_serializing_if = "Option::is_none")]
    reframe: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tasks: Option<Vec<Task>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stop: Option<Stop>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reopen_condition: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Stop {
    Excluded,
    Resolved,
    Blocked,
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
    #[serde(skip_serializing_if = "Option::is_none")]
    unmet_criteria: Option<Vec<String>>,
}

pub(super) fn arguments(tool: Tool, value: Value) -> Result<Value, ToolExecutorError> {
    Ok(match tool {
        Tool::Create => serde_json::to_value(decode_arguments::<Worker>(tool.name(), value)?),
        Tool::Launch => serde_json::to_value(decode_arguments::<Launch>(tool.name(), value)?),
        Tool::Advance => {
            let advance = decode_arguments::<Advance>(tool.name(), value)?;
            if advance.tasks.is_some() == advance.stop.is_some() {
                return Err(super::invalid_arguments(
                    tool.name(),
                    "Choose one action. To publish, send tasks and stop=null. To close a branch, send tasks=null and a stop reason.",
                ));
            }
            serde_json::to_value(advance)
        }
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
            let mut tasks = json!({"type":"array","minItems":1,"items":{"type":"object","properties":{
                "workers":ids,"title":text,"objective":text,"inputs":strings,"resources":strings,"acceptance":ids,
                "file_inputs":{"type":"array","items":text,"description":"Existing read-only files. Pin their SHA-256 at planning and verify at delivery and acceptance."},
                "mission_criteria":{"type":"array","items":text,"description":"Exact mission criteria this work is intended to support. Final verification still cites accepted reports."},
                "conditional_criteria":{"type":"array","items":text,"description":"Exact acceptance criteria that apply only under the condition stated in the criterion."},
                "replaces":{"type":["string","null"],"minLength":1,"description":"Use null for new work. For a replacement, use the exact failed task ID."},
                "subjects":{"type":"array","maxItems":12,"items":text,"description":"For a proposition include component:<id>, pattern:<name> or pv:<target>@<version>. Use the same subject across related tasks."},
                "context_mode":{"type":"string","enum":["shared","evidence_only","independent","synthesis"],
                    "description":"Shared uses mission context. Evidence only starts fresh with cited originals. Independent starts fresh without earlier findings. Synthesis compares conflicting accounts. Give fresh work a neutral prompt."},
                "knowledge_refs":{"type":"array","maxItems":6,"items":text,"description":"Approved project IDs from knowledge_search. Only E- originals for evidence_only. Leave empty for independent."},
                "proposition":{"type":["object","null"],"properties":{"statement":text,"version":text,"boundary":text,"check":text},
                    "required":["statement","version","boundary","check"],"additionalProperties":false,"description":"Use null for ordinary work. A proposition requires a qualified subject, version, boundary and exact deciding acceptance criterion. Leave question null when supplying a proposition."},
                "question":{"type":["string","null"],"description":"A question whose answer changes the next action. Omit or use null for ordinary work."},
                "input_modality":{"type":"string","enum":["text","image"]},"min_context":{"type":"integer","minimum":1},
                "task_selection":{"type":"boolean","description":"Select history with an extra model request for this instruction only. Enable for ambiguous task history. Default off."}},
                "required":["workers","title","objective","inputs","resources","acceptance"],"additionalProperties":false}});
            let published =
                json!({"type":"object","properties":{"published":ids},"required":["published"]});
            if tool == Tool::Launch {
                (
                    description(
                        "publishing the first independent tasks after child model checks",
                        "the graph already exists. For later independent work use task_advance with reframe=true and reports=[]",
                        "eligible worker IDs, exact criteria, input paths and exclusive output resources",
                        "published task IDs. Yield for the review notice",
                        false,
                    ),
                    json!({"type":"object","properties":{"mission":text,"tasks":tasks},"required":["mission","tasks"],"additionalProperties":false}),
                    published,
                )
            } else {
                // Some providers fill every field. Both actions need an explicit unused value.
                tasks["type"] = json!(["array", "null"]);
                (
                    description(
                        "extending a plan, testing a different explanation or closing a side branch",
                        "the route exceeds user permissions",
                        "cite reports and a reason. Publish with stop=null or close with tasks=null. Preserve the user goal, limits and criteria",
                        "published IDs or a branch decision. Yield after publishing",
                        false,
                    ),
                    json!({"type":"object","properties":{"mission":text,"reports":strings,"reason":text,"tasks":tasks,
                        "stop":{"type":["string","null"],"enum":["excluded","resolved","blocked",null],"description":"Use null when publishing tasks. A blocked branch is closed pending its reopen_condition and cannot supply final evidence. To close an accepted branch use a reason here, tasks=null and reframe=false."},
                        "reopen_condition":{"type":["string","null"],"minLength":1,"description":"For stop=blocked name the change that would allow this branch to reopen. Otherwise use null."},
                        "reframe":{"type":"boolean","description":"Start an independent route. Cited reports explain the change only. Use [] when no report informed it."}},
                        "required":["mission","reports","reason"],"additionalProperties":false}),
                    json!({"oneOf":[published,{"type":"object","properties":{"stop":text,"items":ids,"reports":ids},"required":["stop","items","reports"]}]}),
                )
            }
        }
        Tool::Finish => (
            description(
                "the work is closed and each criterion is either verified or explicitly recorded as unmet",
                "work or verification remains open",
                "one standalone final call with exact criteria and accepted report IDs. Put the user-facing answer, deliverables, checks and limits in report",
                "confirmed mission completion ends this turn",
                false,
            ),
            json!({"type":"object","properties":{"mission":text,"report":text,"unmet_criteria":{"type":"array","items":text,"description":"Exact mission criteria left unfulfilled. These are recorded outside the verified evidence map."},"verification":{"type":"array",
                "items":{"type":"object","properties":{"criterion":text,"reports":ids},"required":["criterion","reports"],"additionalProperties":false}}},
                "required":["mission","report","verification"],"additionalProperties":false}),
            json!({"type":"object","properties":{"ok":{"const":true},"mission":text,"state":{"const":"completed"}},"required":["ok","mission","state"]}),
        ),
        _ => unreachable!(),
    }
}
