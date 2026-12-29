//! The commander describes work. The coordinator owns catalogs, revisions and routes.
use super::{Tool, decode_arguments, description, invalid_arguments};
use crate::ports::tool::ToolExecutorError;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::num::NonZeroU32;

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Input {
    Text,
    Image,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Request {
    worker: String,
    input: Input,
    #[serde(skip_serializing_if = "Option::is_none")]
    provider: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    effort: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    vision_provider: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    min_context: Option<NonZeroU32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    activity: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    revision: Option<String>,
    #[serde(rename = "resourcesRevision", skip_serializing_if = "Option::is_none")]
    resources_revision: Option<String>,
}

pub(super) fn arguments(tool: Tool, value: Value) -> Result<Value, ToolExecutorError> {
    let mut request: Request = decode_arguments(tool.name(), value)?;
    // Some providers fill every property. Empty strings carry no selection
    // for these two optional hints. Never drop a model or a revision guard.
    request.vision_provider = request.vision_provider.filter(|id| !id.is_empty());
    request.activity = request.activity.filter(|id| !id.is_empty());
    if request.revision.is_some() != request.resources_revision.is_some()
        || (tool != Tool::Apply && request.revision.is_some())
    {
        return Err(invalid_arguments(
            tool.name(),
            "Only model_apply accepts revision and resourcesRevision together.",
        ));
    }
    Ok(serde_json::to_value(request).expect("Command arguments serialize as JSON"))
}

pub(super) fn schemas(tool: Tool) -> (String, Value, Value) {
    let text = json!({"type":"string","minLength":1});
    let strings = json!({"type":"array","items":text});
    let nullable = json!({"type":["string","null"]});
    let modality = json!({"type":"string","enum":["text","image"],"description":"Use image for reading pictures, scans or screenshots."});
    let guide = match tool {
        Tool::Preflight => description(
            "checking the current or named child model for a task before dispatch",
            "changing settings or testing the commander's own model",
            "model_apply for a one-call check, selection and verified configuration",
            "catalog, local authorization, recent service evidence, task fit and any missing route without an inference probe",
            false,
        ),
        Tool::Recommend => description(
            "comparing child model options for a task",
            "switching a model or treating unknown availability as proven",
            "an exact activity ID for verified history and a provider constraint when required",
            "ranked candidates with blockers, coverage, checked results and observed latency. No model inference",
            false,
        ),
        Tool::Apply => description(
            "configuring a child before publishing work. This includes preflight, selection, route setup and readback",
            "changing the commander, a busy child or bypassing user constraints",
            "one call per child with worker and input. Omit the model to use the current connection. For image input the host sets the route. Supply both revisions when using a recommendation",
            "the confirmed applied configuration or a concrete failure. Never dispatch after a failure",
            false,
        ),
        _ => unreachable!(),
    };
    let optional = json!({"type":["string","null"],"minLength":1});
    let mut input = json!({"type":"object","additionalProperties":false,"required":["worker","input"],
        "properties":{"worker":text,"input":modality,"provider":optional,"model":optional,"effort":optional,
            "min_context":{"type":["integer","null"],"minimum":1,"maximum":u32::MAX},
            "activity":{"type":["string","null"],"description":"Exact activity ID for verified measurements. Use null when unknown."},
            "vision_provider":{"type":["string","null"],"description":"Distinct vision provider for a separate image route. Use null for text or direct image input."}}});
    if tool == Tool::Apply {
        input["properties"]["revision"] = optional.clone();
        input["properties"]["resourcesRevision"] = optional;
    }
    let count = json!({"type":"integer","minimum":0});
    let route = json!({"type":"string","enum":["disabled","unavailable","primary_direct","secondary_tool"]});
    let candidate = json!({"type":"object","properties":{
        "provider":text,"model":text,"effort":nullable,"mode":text,"route":route,"vision_provider":nullable,
        "vision_model":nullable,"vision_effort":nullable,
        "context_window":{"type":["integer","null"]},"declared_image":{"type":["boolean","null"]},
        "catalog":text,"login":nullable,"authorization":{"type":["boolean","null"]},
        "service":text,"valid_until":nullable,"latency_ms":{"type":["integer","null"]},
        "quality":{"type":["object","null"],"properties":{"outputs":count,"checked":count,"correct":count},"required":["outputs","checked","correct"]},
        "blockers":strings,"notes":strings},
        "required":["provider","model","effort","route","blockers","notes","service","authorization","quality"]});
    let output = json!({"type":"object","properties":{"worker":text,"input":modality,"revision":text,"resourcesRevision":text,
        "vision_check":{"type":"object","properties":{"provider":text,"model":text,"effort":nullable,
            "catalog":text,"login":nullable,"service":text,"authorization":{"type":["boolean","null"]},
            "declared_image":{"type":["boolean","null"]},"blockers":strings,"notes":strings}},
        "status":{"type":"string","enum":["ready","change_required","blocked","applied"]},
        "current":{"type":"object","properties":{"provider":text,"model":text,"effort":nullable,"route":route,"applied":{"type":"boolean"},
            "context_window":{"type":"integer","minimum":1},"vision_provider":nullable,"vision_model":nullable,"vision_effort":nullable},
            "required":["provider","model","effort","route","applied","context_window"]},
        "candidates":{"type":"array","minItems":1,"maxItems":5,"items":candidate}},
        "required":["worker","input","status","revision","resourcesRevision","current","candidates"]});
    (guide, input, output)
}

pub(super) fn confirmed(tool: Tool, command: &Value, result: &Value) -> bool {
    let current = &result["current"];
    let first = &result["candidates"][0];
    let present = |v: &Value| v.as_str().is_some_and(|s| !s.is_empty());
    if result["worker"] != command["worker"]
        || result["input"] != command["input"]
        || !present(&result["revision"])
        || !present(&result["resourcesRevision"])
        || !current["applied"].is_boolean()
        || !present(&first["provider"])
        || !present(&first["model"])
    {
        return false;
    }
    let Some(blockers) = first["blockers"].as_array() else {
        return false;
    };
    let Some(window) = current["context_window"].as_u64().filter(|n| *n > 0) else {
        return false;
    };
    match (tool, result["status"].as_str()) {
        (Tool::Preflight | Tool::Recommend, Some("blocked")) => !blockers.is_empty(),
        (Tool::Preflight | Tool::Recommend, Some("change_required")) => blockers.is_empty(),
        (Tool::Apply, Some("applied")) | (Tool::Preflight | Tool::Recommend, Some("ready")) => {
            current["applied"] == true
                && blockers.is_empty()
                && command["min_context"]
                    .as_u64()
                    .is_none_or(|min| window >= min)
                && [
                    "provider",
                    "model",
                    "effort",
                    "route",
                    "vision_provider",
                    "vision_model",
                    "vision_effort",
                ]
                .into_iter()
                .all(|key| {
                    current[key] == first[key]
                        && command.get(key).is_none_or(|v| v == &current[key])
                })
                && match current["route"].as_str() {
                    Some("primary_direct") => command.get("vision_provider").is_none(),
                    Some("secondary_tool") => {
                        present(&current["vision_provider"]) && present(&current["vision_model"])
                    }
                    Some("disabled" | "unavailable") => command["input"] == "text",
                    _ => false,
                }
        }
        _ => false,
    }
}
