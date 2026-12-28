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
}

impl ToolRegistry {
    pub(crate) fn with_command_map(
        mut self,
        port: Option<NonZeroU16>,
        session: &StreamId,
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
            ]
        } else {
            &[Tool::Claim, Tool::Submit]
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
struct Wake {
    wake: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Submit {
    attempt: String,
    summary: String,
    checks: Vec<Check>,
    artifacts: Vec<String>,
    limitations: Vec<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Check {
    criterion: String,
    result: CheckResult,
    evidence: Vec<String>,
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
        }
    }

    pub(super) fn spec(self) -> ToolSpec {
        let text = json!({"type":"string","minLength":1});
        let strings = json!({"type":"array","items":text});
        let decision = json!({"type":"string","enum":["accepted","returned"]});
        let (guide, input, output) = match self {
            Self::Preflight | Self::Recommend | Self::Apply => models::schemas(self),
            Self::Create | Self::Launch | Self::Advance | Self::Finish => planning::schemas(self),
            Self::Claim => (
                description(
                    "a Command Map graph wake arrives. Call this FIRST with no arguments. The driver binds the current wake",
                    "an assignment already has an attempt or this wake has already been claimed",
                    "one direct call without reading files, help or the graph first. Work only on claimed:true. End on claimed:false",
                    "the reserved task, attempt, Session, source project and any returned review, or a refusal reason",
                    false,
                ),
                json!({"type":"object","properties":{},"required":[],"additionalProperties":false}),
                json!({"oneOf":[
                    {"type":"object","properties":{"claimed":{"const":false},"reason":text},"required":["claimed","reason"]},
                    {"type":"object","properties":{"claimed":{"const":true},"attempt":text,"session":text,
                        "sourceProject":text,"controlContext":text,"correction":text,
                        "task":{"type":"object","properties":{"id":text,"mission":text,"worker":text,
                            "title":text,"objective":text,"inputs":strings,"acceptance":strings,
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
                    "limitations":strings,"checks":{"type":"array","minItems":1,"items":{"type":"object",
                        "properties":{"criterion":text,"result":{"type":"string","enum":["passed","failed","not_run"]},
                            "evidence":{"type":"array","minItems":1,"items":text}},
                        "required":["criterion","result","evidence"],"additionalProperties":false}}},
                    "required":["attempt","summary","checks","artifacts","limitations"],"additionalProperties":false}),
                json!({"type":"object","properties":{"id":text,"attempt":text,"decision":{"const":"pending"}},
                    "required":["id","attempt","decision"]}),
            ),
            Self::Review => (
                description(
                    "the commander has checked a completed report against its criteria and evidence",
                    "the worker is still running, evidence has not been inspected or the report is already decided",
                    "one decision per report directly from the review notice. Explain verification or give concrete correction instructions",
                    "the recorded decision. Acceptance releases dependencies. Returned work requires explicit republication",
                    false,
                ),
                json!({"type":"object","properties":{"report":text,"decision":decision,"review":text},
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
                Self::Preflight | Self::Recommend => ToolEffect::ReadOnly,
                _ => ToolEffect::ExternalMutation,
            },
            ToolRetryPolicy::NeverAutoRetry,
            ToolDeterminism::Nondeterministic,
            60_000,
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
            Self::Submit => serde_json::to_value(decode_arguments::<Submit>(self.name(), value)?),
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
        });
        command["actor"] = json!(binding.actor);
        command["native_session"] = json!(binding.session.as_str());
        command["operation_id"] = json!(format!(
            "native:{}:{}:{}",
            binding.actor,
            binding.session.as_str(),
            plan.execution_id.as_str()
        ));
        let unknown = |message: String| ToolExecutionError::OutcomeUnknown {
            safe_reason: format!(
                "Command Map {}: {message}. Inspect the board before continuing.",
                command["operation_id"]
            ),
        };
        let response = binding
            .client
            .post(&binding.url)
            .json(&command)
            .send()
            .await
            .map_err(|error| unknown(error.to_string()))?;
        let status = response.status();
        let result: Value = response
            .json()
            .await
            .map_err(|error| unknown(error.to_string()))?;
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
            Self::Submit => {
                result["attempt"] == command["attempt"]
                    && nonempty_id(&result["id"])
                    && result["decision"] == "pending"
            }
            Self::Review => result["decision"] == command["decision"],
            Self::Create => nonempty_id(&result["id"]) && result["id"] == command["id"],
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
