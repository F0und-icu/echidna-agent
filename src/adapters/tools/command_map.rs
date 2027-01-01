//! Direct operations for one JSONL Chat attached to its local Command Map.
//! The host still owns reservations, execution attempts and report decisions.
mod models;
mod planning;
use std::num::NonZeroU16;
use std::sync::Mutex;

use reqwest::{Client, redirect, retry};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{
    BuiltinTool, RegisteredTool, ToolRegistry, decode_arguments, description, invalid_arguments,
    spec,
};
use crate::domain::events::StreamId;
use crate::domain::memory::MemoryScope;
use crate::domain::tools::{
    COMMAND_MAP_VERSION, MISSION_FINISH, REPORT_SUBMIT, ResourceKey, ToolDeterminism, ToolEffect,
    ToolExecutionOutcome, ToolExecutionPlan, ToolExposure, ToolName, ToolParallelism,
    ToolRetryPolicy, ToolSpec,
};
use crate::ports::tool::{ToolExecutionError, ToolExecutorError};

pub(super) struct Binding {
    client: Client,
    url: String,
    actor: String,
    isolated: bool,
    session: StreamId,
    wake: Mutex<Option<String>>,
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum Tool {
    Claim,
    Submit,
    Review,
    Create,
    Launch,
    Advance,
    Finish,
    Preflight,
    Recommend,
    Apply,
    Search,
    Block,
    Resolve,
    Close,
    Cancel,
}

impl ToolRegistry {
    pub(crate) fn isolated_assignment(&self) -> bool {
        self.command_map
            .as_ref()
            .is_some_and(|binding| binding.isolated)
    }

    pub(crate) fn with_command_map(
        mut self,
        port: Option<NonZeroU16>,
        session: &StreamId,
        isolated: bool,
    ) -> Result<Self, String> {
        let Some(port) = port else { return Ok(self) };
        let Some(MemoryScope::Agent { agent_id }) = &self.memory_scope else {
            return Err("Command Map requires an Agent-scoped Session".to_owned());
        };
        let actor = agent_id.as_str();
        let controls: &[Tool] = if actor == "commander" {
            &[
                Tool::Create,
                Tool::Launch,
                Tool::Review,
                Tool::Advance,
                Tool::Finish,
                Tool::Preflight,
                Tool::Recommend,
                Tool::Apply,
                Tool::Search,
                Tool::Block,
                Tool::Resolve,
                Tool::Close,
                Tool::Cancel,
            ]
        } else {
            &[Tool::Claim, Tool::Submit, Tool::Block]
        };
        let tools = self.tools.get_mut().expect("tool catalog lock poisoned");
        for &tool in controls {
            let name = ToolName::new(tool.name());
            if tools.contains_key(&name) {
                return Err(format!(
                    "Command Map tool `{name}` collides with an existing tool"
                ));
            }
            tools.insert(name, RegisteredTool::Builtin(BuiltinTool::CommandMap(tool)));
        }
        self.command_map = Some(Binding {
            client: Client::builder()
                .no_proxy()
                .redirect(redirect::Policy::none())
                .retry(retry::never())
                .build()
                .map_err(|error| error.to_string())?,
            url: format!("http://127.0.0.1:{port}/api/missions/command"),
            actor: actor.to_owned(),
            isolated,
            session: session.clone(),
            wake: Mutex::new(None),
        });
        Ok(self)
    }

    /// Replace the envelope at every input, including non-graph follow-ups.
    /// The coordinator still verifies the reservation against the active turn.
    pub(crate) fn bind_command_map_input(&self, input: &str) {
        if let Some(binding) = &self.command_map {
            *binding.wake.lock().expect("Command Map wake lock poisoned") = input
                .strip_prefix("[Echidna graph wake; not a new operator instruction]\n")
                .and_then(|body| body.lines().next())
                .map(str::to_owned);
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Claim {}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Block {
    item: String,
    reason: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Resolve {
    item: String,
    reason: String,
    outcome: Resolution,
    #[serde(skip_serializing_if = "Option::is_none")]
    reopen_condition: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Resolution {
    Failed,
    Cancelled,
    Blocked,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Close {
    worker: String,
    reason: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Cancel {
    message: String,
    reason: String,
}

#[derive(Deserialize, Serialize)]
struct Wake {
    wake: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Submit {
    attempt: String,
    summary: String,
    conclusion: Option<String>,
    checks: Vec<Check>,
    artifacts: Vec<String>,
    limitations: Vec<String>,
    knowledge: Option<Vec<Contribution>>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Contribution {
    kind: KnowledgeKind,
    subject: String,
    statement: String,
    criterion: String,
    version: Option<String>,
    supersedes: Option<String>,
    condition: Option<String>,
    relation: Option<Relation>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Relation {
    kind: RelationKind,
    target: String,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum RelationKind {
    Supports,
    Refutes,
    Invalidates,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Search {
    mission: String,
    query: String,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum KnowledgeKind {
    Observation,
    Fact,
    Hypothesis,
    Question,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Check {
    criterion: String,
    result: CheckResult,
    evidence: Vec<String>,
    not_applicable: Option<String>,
    assertions: Option<Vec<FileAssertion>>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct FileAssertion {
    path: String,
    contains: String,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum CheckResult {
    Passed,
    Failed,
    NotRun,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Review {
    report: String,
    decision: Decision,
    review: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    verifies: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Decision {
    Accepted,
    Returned,
}

impl Tool {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Claim => "task_claim",
            Self::Submit => REPORT_SUBMIT,
            Self::Review => "report_review",
            Self::Create => "worker_create",
            Self::Launch => "task_launch",
            Self::Advance => "task_advance",
            Self::Finish => MISSION_FINISH,
            Self::Preflight => "model_preflight",
            Self::Recommend => "model_recommend",
            Self::Apply => "model_apply",
            Self::Search => "knowledge_search",
            Self::Block => "task_block",
            Self::Resolve => "task_resolve",
            Self::Close => "worker_close",
            Self::Cancel => "message_cancel",
        }
    }

    pub(super) fn spec(self) -> ToolSpec {
        let text = json!({"type":"string","minLength":1});
        let strings = json!({"type":"array","items":text});
        let decision = json!({"type":"string","enum":["accepted","returned"]});
        let (guide, input, output) = match self {
            Self::Block => (
                "Hold a queued task or record why the current attempt needs a reply.".into(),
                json!({"type":"object","properties":{"item":text,"reason":text},"required":["item","reason"],"additionalProperties":false}),
                json!({"type":"object","properties":{"ok":{"const":true}},"required":["ok"]}),
            ),
            Self::Resolve => (
                "Record the disposition of an inspected task. A terminal boundary requires a reason and reopen_condition.".into(),
                json!({"type":"object","properties":{"item":text,"reason":text,"outcome":{"type":"string","enum":["failed","cancelled","blocked"]},"reopen_condition":{"type":["string","null"],"minLength":1,"description":"Required for blocked. Otherwise use null."}},"required":["item","reason","outcome"],"additionalProperties":false}),
                json!({"type":"object","properties":{"ok":{"const":true}},"required":["ok"]}),
            ),
            Self::Close => (
                "Release an idle child connection and retain its Session.".into(),
                json!({"type":"object","properties":{"worker":text,"reason":text},"required":["worker","reason"],"additionalProperties":false}),
                json!({"type":"object","properties":{"worker":text,"connected":{"const":false}},"required":["worker","connected"]}),
            ),
            Self::Cancel => (
                "Cancel one queued coordination message by ID. Operator messages and delivered messages cannot be cancelled.".into(),
                json!({"type":"object","properties":{"message":text,"reason":text},"required":["message","reason"],"additionalProperties":false}),
                json!({"type":"object","properties":{"id":text,"state":{"const":"cancelled"}},"required":["id","state"]}),
            ),
            Self::Search => (
                description(
                    "looking for relevant reviewed project material beyond this mission",
                    "the assignment needs a fresh independent judgment or the local evidence is sufficient",
                    "the current mission ID and a short query about the subject or source",
                    "up to six reviewed entries with IDs and cited originals for knowledge_refs. Check conditions and disputes",
                    false,
                ),
                json!({"type":"object","properties":{"mission":text,"query":text},"required":["mission","query"],"additionalProperties":false}),
                json!({"type":"object","properties":{"entries":{"type":"array","maxItems":6,"items":{"type":"object","properties":{"id":text,"kind":text,"subject":text,"statement":text,"evidence":strings},"required":["id","kind","subject","statement","evidence"]}}},"required":["entries"]}),
            ),
            Self::Preflight | Self::Recommend | Self::Apply => models::schemas(self),
            Self::Create | Self::Launch | Self::Advance | Self::Finish => planning::schemas(self),
            Self::Claim => (
                description(
                    "a Command Map graph wake arrives. Call this FIRST with no arguments. The driver binds the current wake",
                    "an assignment already has an attempt or this wake has already been claimed",
                    "one direct call without reading files, help or the graph first. Work only on claimed:true. End on claimed:false",
                    "the reserved task, mission contract, attempt, Session, source project and any returned review, or a refusal reason",
                    false,
                ),
                json!({"type":"object","properties":{},"required":[],"additionalProperties":false}),
                json!({"oneOf":[
                    {"type":"object","properties":{"claimed":{"const":false},"reason":text},"required":["claimed","reason"]},
                    {"type":"object","properties":{"claimed":{"const":true},"attempt":text,"session":text,
                        "sourceProject":text,"controlContext":text,"correction":text,
                        "missionContract":{"type":"object","properties":{"goal":text,"limits":text,"criteria":strings},"required":["goal","criteria"]},
                        "task":{"type":"object","properties":{"id":text,"mission":text,"worker":text,
                            "title":text,"objective":text,"inputs":strings,"subjects":strings,"acceptance":strings,
                            "dependencies":strings,"resources":strings,"state":{"const":"running"}},
                            "required":["id","mission","worker","title","objective","inputs","acceptance","dependencies","resources","state"]}},
                     "required":["claimed","attempt","session","task","sourceProject","controlContext"]}
                ]}),
            ),
            Self::Submit => (
                description(
                    "the current child attempt has finished its checks",
                    "the attempt was never assigned or already has a report",
                    "a standalone call with one check per exact criterion. Evidence entries must be submitted canonical absolute artifact paths or session:<actual Session ID>",
                    "the pending report ID and attempt awaiting commander review. A successful standalone submission ends this turn",
                    false,
                ),
                json!({"type":"object","properties":{"attempt":text,"summary":text,"artifacts":strings,
                    "conclusion":{"type":["string","null"],"enum":["supported","refuted","excluded","inconclusive",null],"description":"Use null for an ordinary task. For a proposition, supply the observed outcome."},
                    "knowledge":{"type":"array","maxItems":8,"description":"Optional reusable findings for review. Cite an exact check criterion. Facts require an artifact. Keep subject within 128 UTF-8 bytes and statement within 480.",
                        "items":{"type":"object","properties":{"kind":{"enum":["observation","fact","hypothesis","question"],"type":"string"},
                        "subject":text,"statement":text,"criterion":text,"version":{"type":"string","description":"Applicable version, up to 64 UTF-8 bytes."},
                        "condition":{"type":"string","description":"Applicability condition, up to 128 UTF-8 bytes."},
                        "relation":{"type":["object","null"],"properties":{"kind":{"type":"string","enum":["supports","refutes","invalidates"]},"target":text},
                            "description":"Link to a reviewed entry in this mission with a file-backed check. Refutation keeps both. Only a fact can invalidate the same subject and version.",
                            "required":["kind","target"],"additionalProperties":false},
                        "supersedes":{"type":"string","description":"Instead of relation, correct a current reviewed ID of the same kind, subject and version in this mission."}},
                        "required":["kind","subject","statement","criterion"],"additionalProperties":false}},
                    "limitations":strings,"checks":{"type":"array","minItems":1,"items":{"type":"object",
                        "properties":{"criterion":text,"result":{"type":"string","enum":["passed","failed","not_run"]},
                            "evidence":{"type":"array","minItems":1,"items":text},
                            "not_applicable":{"type":["string","null"],"minLength":1,"description":"Use null for an ordinary check. For a declared condition that is false, explain why, use not_run and cite evidence."},
                            "assertions":{"type":"array","description":"Literal UTF-8 text the host must find in the cited original.","items":{"type":"object",
                                "properties":{"path":text,"contains":text},"required":["path","contains"],"additionalProperties":false}}},
                        "required":["criterion","result","evidence"],"additionalProperties":false}}},
                    "required":["attempt","summary","checks","artifacts","limitations"],"additionalProperties":false}),
                json!({"type":"object","properties":{"id":text,"attempt":text,"decision":{"const":"pending"}},
                    "required":["id","attempt","decision"]}),
            ),
            Self::Review => (
                description(
                    "the commander has checked a completed report against its criteria and evidence",
                    "the worker is still running, evidence has not been inspected or the report is already decided",
                    "use the report ID from the review notice or a unique UUID prefix of at least eight characters. Explain verification or give concrete correction instructions",
                    "the recorded decision. Acceptance releases dependencies. Returned work requires explicit republication",
                    false,
                ),
                json!({"type":"object","properties":{"report":text,"decision":decision,"review":text,
                    "verifies":{"type":["string","null"],"minLength":1,"description":"Use null for an ordinary review. For independent verification, use the exact supported report ID confirmed by this review report."}},
                    "required":["report","decision","review"],"additionalProperties":false}),
                json!({"type":"object","properties":{"decision":decision},"required":["decision"]}),
            ),
        };
        spec(
            self.name(),
            COMMAND_MAP_VERSION,
            guide,
            ToolExposure::Direct,
            input,
            output,
            ToolParallelism::Serial,
            None,
            match self {
                Self::Preflight | Self::Recommend | Self::Search => ToolEffect::ReadOnly,
                _ => ToolEffect::ExternalMutation,
            },
            ToolRetryPolicy::NeverAutoRetry,
            ToolDeterminism::Nondeterministic,
            // Applying a selection includes catalog I/O (a five-minute default
            // read timeout), then local configuration and live readback.
            if self == Self::Apply { 360_000 } else { 60_000 },
        )
    }

    pub(super) fn normalize(
        self,
        registry: &ToolRegistry,
        value: Value,
    ) -> Result<(Value, Vec<ResourceKey>), ToolExecutorError> {
        if !value.is_object() {
            return Err(invalid_arguments(
                self.name(),
                "Expected an argument object.",
            ));
        }
        let normalized = match self {
            Self::Claim => {
                decode_arguments::<Claim>(self.name(), value)?;
                let binding = registry
                    .command_map
                    .as_ref()
                    .expect("registered Command Map binding");
                let envelope = binding.wake.lock().expect("Command Map wake lock poisoned");
                let raw = envelope.as_deref().ok_or_else(|| {
                    invalid_arguments(self.name(), "No graph wake in the current input.")
                })?;
                let wake = serde_json::from_str::<Wake>(raw).map_err(|error| {
                    invalid_arguments(self.name(), format!("Invalid graph wake: {error}"))
                })?;
                serde_json::to_value(wake)
            }
            Self::Submit => {
                // Serde also accepts structs as tuples and unit enums as tagged
                // objects. Each report object has a required string tag on the wire.
                if value["checks"]
                    .as_array()
                    .is_some_and(|checks| checks.iter().any(|check| !check["result"].is_string()))
                {
                    return Err(invalid_arguments(
                        self.name(),
                        "Expected a check object with a string result.",
                    ));
                }
                if value["checks"].as_array().is_some_and(|checks| {
                    checks.iter().any(|check| {
                        check["assertions"]
                            .as_array()
                            .is_some_and(|items| items.iter().any(|entry| !entry.is_object()))
                    })
                }) {
                    return Err(invalid_arguments(
                        self.name(),
                        "Expected artifact assertion objects.",
                    ));
                }
                if value["knowledge"].as_array().is_some_and(|entries| {
                    entries.iter().any(|entry| {
                        !entry["kind"].is_string()
                            || !entry["relation"].is_null()
                                && !entry["relation"]["kind"].is_string()
                    })
                }) {
                    return Err(invalid_arguments(
                        self.name(),
                        "Expected knowledge and relation objects with a string kind.",
                    ));
                }
                // The terminal checkpoint verifies the exact call in History.
                // Validate it without collapsing explicit nulls into absent fields.
                Submit::deserialize(&value)
                    .map_err(|error| invalid_arguments(self.name(), error.to_string()))?;
                return Ok((value, Vec::new()));
            }
            Self::Block => serde_json::to_value(decode_arguments::<Block>(self.name(), value)?),
            Self::Resolve => serde_json::to_value(decode_arguments::<Resolve>(self.name(), value)?),
            Self::Close => serde_json::to_value(decode_arguments::<Close>(self.name(), value)?),
            Self::Cancel => serde_json::to_value(decode_arguments::<Cancel>(self.name(), value)?),
            Self::Search => serde_json::to_value(decode_arguments::<Search>(self.name(), value)?),
            Self::Review => serde_json::to_value(decode_arguments::<Review>(self.name(), value)?),
            Self::Create | Self::Launch | Self::Advance | Self::Finish => {
                return Ok((planning::arguments(self, value)?, Vec::new()));
            }
            Self::Preflight | Self::Recommend | Self::Apply => {
                return Ok((models::arguments(self, value)?, Vec::new()));
            }
        };
        Ok((
            normalized.expect("Command arguments serialize as JSON"),
            Vec::new(),
        ))
    }

    pub(super) async fn execute(
        self,
        registry: &ToolRegistry,
        plan: ToolExecutionPlan,
    ) -> Result<ToolExecutionOutcome, ToolExecutionError> {
        let binding = registry
            .command_map
            .as_ref()
            .expect("registered Command Map binding");
        let mut command = plan.call.arguments.clone();
        command["action"] = json!(match self {
            Self::Claim => "task.claim",
            Self::Submit => "report.submit",
            Self::Review => "report.review",
            Self::Create => "worker.create",
            Self::Launch => "task.launch",
            Self::Advance => "task.advance",
            Self::Finish => "mission.finish",
            Self::Preflight => "model.preflight",
            Self::Recommend => "model.recommend",
            Self::Apply => "model.apply",
            Self::Search => "knowledge.search",
            Self::Block => "task.block",
            Self::Resolve => "task.resolve",
            Self::Close => "worker.close",
            Self::Cancel => "message.cancel",
        });
        command["actor"] = json!(binding.actor);
        command["native_session"] = json!(binding.session.as_str());
        command["operation_id"] = json!(format!(
            "native:{}:{}:{}",
            binding.actor,
            binding.session.as_str(),
            plan.execution_id.as_str()
        ));
        let inspect = if self == Self::Apply {
            "Read the recorded outcome with control.js model-operation --id and this operation ID."
        } else {
            "Inspect the board before continuing."
        };
        let unknown = |message: String| ToolExecutionError::OutcomeUnknown {
            safe_reason: format!(
                "{} operation {}: {message}. {inspect}",
                self.name(),
                command["operation_id"]
            ),
        };
        let transport_error = |error: reqwest::Error| {
            if error.is_timeout() {
                unknown("deadline elapsed without a terminal response".to_owned())
            } else {
                unknown(error.to_string())
            }
        };
        let response = binding
            .client
            .post(&binding.url)
            .timeout(std::time::Duration::from_millis(plan.timeout_ms))
            .json(&command)
            .send()
            .await
            .map_err(transport_error)?;
        let status = response.status();
        let result: Value = response.json().await.map_err(transport_error)?;
        if status.is_client_error() {
            return Ok(ToolExecutionOutcome::failed(
                plan,
                "command_rejected",
                result,
            ));
        }
        if !status.is_success() {
            return Err(unknown(format!("{status}: {result}")));
        }
        let nonempty_id = |id: &Value| id.as_str().is_some_and(|s| !s.is_empty());
        let matches = match self {
            Self::Claim => match result["claimed"].as_bool() {
                Some(true) => {
                    result["session"] == command["native_session"]
                        && result["task"]["worker"] == command["actor"]
                        && nonempty_id(&result["attempt"])
                        && nonempty_id(&result["task"]["id"])
                }
                Some(false) => result["reason"].is_string(),
                None => false,
            },
            Self::Submit => crate::domain::tools::confirmed_report_submit(&command, &result),
            Self::Review => result["decision"] == command["decision"],
            Self::Block | Self::Resolve => result["ok"] == true,
            Self::Close => result["worker"] == command["worker"] && result["connected"] == false,
            Self::Cancel => result["id"] == command["message"] && result["state"] == "cancelled",
            Self::Search => result["entries"].as_array().is_some_and(|rows| {
                rows.len() <= 6
                    && rows.iter().all(|row| {
                        nonempty_id(&row["id"])
                            && row["kind"].is_string()
                            && row["subject"].is_string()
                            && row["statement"].is_string()
                            && row["evidence"].is_array()
                    })
            }),
            Self::Create => nonempty_id(&result["id"]) && result["id"] == command["id"],
            Self::Advance if command["stop"].is_string() => {
                result["stop"] == command["stop"]
                    && result["reports"] == command["reports"]
                    && result["items"].as_array().is_some_and(|ids| {
                        !ids.is_empty()
                            && ids.iter().all(nonempty_id)
                            && command["reports"]
                                .as_array()
                                .is_some_and(|reports| reports.len() == ids.len())
                    })
            }
            Self::Launch | Self::Advance => result["published"].as_array().is_some_and(|ids| {
                !ids.is_empty()
                    && ids.iter().all(nonempty_id)
                    && command["tasks"]
                        .as_array()
                        .is_some_and(|tasks| tasks.len() == ids.len())
            }),
            Self::Finish => crate::domain::tools::confirmed_mission_finish(&command, &result),
            Self::Preflight | Self::Recommend | Self::Apply => {
                models::confirmed(self, &command, &result)
            }
        };
        if !matches {
            return Err(unknown(format!("unexpected result {result}")));
        }
        Ok(ToolExecutionOutcome::succeeded(plan, result))
    }
}
