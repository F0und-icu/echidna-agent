//! Project MCP management contracts without a network or live credentials.

use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::sync::Arc;

use crate::adapters::agent_definition::builtin_definition;
use crate::adapters::credentials::{CredentialSource, CredentialSourceError};
use crate::adapters::mcp::{McpRuntime, project::Settings};
use crate::adapters::project_event_store::Project;
use crate::adapters::tools::ToolRegistry;
use crate::domain::agent_definition::BuiltinAgentTemplate;
use crate::domain::events::StreamId;
use crate::domain::tools::{
    DeferredActivationSet, ExecutionId, ResolvedToolPlan, ToolCall, ToolCallId, ToolExecutionPlan,
    ToolExposure, ToolExposurePlan, ToolName, ToolParallelism, ToolResult, ToolResultStatus,
    ToolRetryPolicy,
};
use crate::ports::tool::{ToolExecutor, ToolExecutorError};
use crate::support::TemporaryDirectory;

struct NoCredentials;
impl CredentialSource for NoCredentials {
    fn read(&self, _: &str) -> Result<Option<String>, CredentialSourceError> {
        panic!("offline management must not resolve credentials")
    }
}

async fn chat(project: &Project) -> ToolRegistry {
    bound_chat(project, None).await
}

async fn bound_chat(project: &Project, id: Option<&StreamId>) -> ToolRegistry {
    let runtime = Arc::new(McpRuntime::new(BTreeMap::new(), Arc::new(NoCredentials)));
    runtime
        .start_project(project, crate::adapters::mcp::project::Startup::Chat, id)
        .await
        .unwrap();
    let tools = ToolRegistry::for_project_with_mcp(project.root(), &runtime.current_tools())
        .unwrap()
        .with_project(project);
    let agent =
        builtin_definition(BuiltinAgentTemplate::TechnicalWriting, &tools.catalog()).unwrap();
    tools.bind_mcp(project, &runtime, &agent);
    tools
}

fn plan(
    tools: &ToolRegistry,
    name: &str,
    args: Value,
) -> Result<ToolExecutionPlan, ToolExecutorError> {
    tools.plan(
        ExecutionId::new("fixture"),
        ToolCall::new(ToolCallId::new("call"), ToolName::new(name), args),
    )
}

async fn invoke(tools: &ToolRegistry, name: &str, args: Value) -> Value {
    let outcome = tools
        .execute(plan(tools, name, args).unwrap())
        .await
        .unwrap();
    assert_eq!(
        outcome.result.status,
        ToolResultStatus::Succeeded,
        "{}",
        outcome.result.output
    );
    assert_eq!(tools.publish_catalog_changes(), name == "mcp_reload");
    outcome.result.output
}

#[tokio::test]
async fn reload_proof_covers_only_the_named_servers_in_the_settled_batch() {
    let root = TemporaryDirectory::new("mcp-reload-proof");
    let project = Project::initialize(root.path()).unwrap();
    let registry = chat(&project).await;
    let reload = registry
        .catalog()
        .into_iter()
        .find(|tool| tool.name.as_str() == "mcp_reload")
        .unwrap();
    let catalog = |one: &str, two: &str, builtin: &str| {
        let mut first = reload.clone();
        first.name = ToolName::new("mcp__notes__00000000000000000001");
        first.version = format!("mcp-project-v1-{one}");
        let mut second = first.clone();
        second.name = ToolName::new("mcp__notes__local__00000000000000000002");
        second.version = format!("mcp-project-v1-{two}");
        let mut control = reload.clone();
        control.version = builtin.to_owned();
        ResolvedToolPlan::resolve(
            [control, first, second],
            &ToolExposurePlan::default(),
            &DeferredActivationSet::default(),
        )
        .unwrap()
    };
    let before = catalog("a", "a", &reload.version);
    let after = catalog("b", "a", &reload.version);
    let activated = |plan: &ResolvedToolPlan| {
        let mut active = plan.deferred_specs().to_vec();
        for spec in &mut active {
            spec.exposure = ToolExposure::Direct;
        }
        active
    };
    let previous = activated(&before);
    let permits = |next: &ResolvedToolPlan, result: Option<&ToolResult>| {
        next.permits_delivery_change(
            &before,
            &previous,
            &activated(next),
            true,
            result.into_iter(),
        )
    };
    let mut result = ToolResult {
        call_id: ToolCallId::new("publish"),
        tool_name: reload.name.clone(),
        status: ToolResultStatus::Succeeded,
        output: json!({"applied":true,"servers":["notes"]}),
    };
    assert!(permits(&after, Some(&result)));
    assert!(!permits(&catalog("b", "b", &reload.version), Some(&result)));
    assert!(!permits(&catalog("b", "a", "changed"), Some(&result)));
    assert!(!permits(&after, None));
    assert!(!after.permits_delivery_change(&before, &previous, &[], false, [&result].into_iter()));
    result.output["applied"] = json!(false);
    assert!(!permits(&after, Some(&result)));
    result.output["applied"] = json!(true);
    result.status = ToolResultStatus::Failed;
    assert!(!permits(&after, Some(&result)));

    // Earlier captures could first include the new Deferred definitions
    // after tool_search, one Step after the reload had already settled.
    let old = ResolvedToolPlan::resolve(
        [reload],
        &ToolExposurePlan::default(),
        &DeferredActivationSet::default(),
    )
    .unwrap();
    assert!(before.permits_delivery_change(
        &old,
        &activated(&old),
        &previous,
        true,
        std::iter::empty()
    ));
}

#[tokio::test]
async fn management_contracts_are_deferred_strict_and_default_for_projects() {
    let root = TemporaryDirectory::new("mcp-contracts");
    let project = Project::initialize(root.path()).unwrap();
    let tools = chat(&project).await;
    let catalog = tools.catalog();
    let controls = catalog
        .iter()
        .filter(|s| s.version == "native-mcp-v1")
        .collect::<Vec<_>>();
    assert_eq!(controls.len(), 8);
    for template in [
        BuiltinAgentTemplate::TechnicalWriting,
        BuiltinAgentTemplate::Research,
    ] {
        let definition = builtin_definition(template, &catalog).unwrap();
        let exposure = definition.tool_exposure_for(&catalog).unwrap();
        for spec in &controls {
            assert_eq!(
                exposure.exposure_for(&spec.name, ToolExposure::Hidden),
                ToolExposure::Deferred
            );
            assert_eq!(spec.parallelism, ToolParallelism::Serial);
            assert_eq!(spec.retry_policy, ToolRetryPolicy::NeverAutoRetry);
            assert_eq!(spec.input_schema["additionalProperties"], false);
            assert_eq!(spec.output_schema["additionalProperties"], false);
        }
    }
    let registration = json!({"name":"example","transport":"http","url":"https://example.invalid/mcp","protocol_version":"2026-07-28","enabled":false});
    for (key, value) in [
        ("name", json!("invalid/name")),
        ("scope", json!("global")),
        ("timeout_ms", json!(0)),
        ("credential_ref", json!("CYBER_AGENT_PRIMARY_API_KEY")),
        ("url", json!("https://example.invalid/?key=demo")),
        ("command", json!("python3")),
        ("transport", json!("stdio")),
        ("token", json!("do-not-save")),
    ] {
        let mut invalid = registration.clone();
        invalid[key] = value;
        assert!(
            matches!(
                plan(&tools, "mcp_register", invalid),
                Err(ToolExecutorError::InvalidArguments { .. })
            ),
            "accepted {key}"
        );
    }
    for (name, args) in [
        ("mcp_reload", json!({"session":"other"})),
        (
            "mcp_register",
            json!({"scope":"session","session":"other","name":"demo","transport":"http","url":"https://example.invalid/mcp","protocol_version":"2026-07-28"}),
        ),
        ("mcp_enable", json!({"name":"example"})),
        ("mcp_tools", json!({"name":"example","limit":0})),
        ("mcp_test", json!({"name":"example","timeout_ms":86400001})),
        ("mcp_remove", json!({"name":"example","extra":true})),
        ("mcp_list", json!({"name":"example"})),
    ] {
        assert!(
            matches!(
                plan(&tools, name, args),
                Err(ToolExecutorError::InvalidArguments { .. })
            ),
            "accepted invalid {name}"
        );
    }
    #[cfg(unix)]
    plan(&tools,"mcp_register",json!({"name":"example-mac","scope":"project","transport":"stdio","command":"/example/.venv/bin/python","args":["-I","-m","example_mcp"],"protocol_version":"2025-11-25","enabled":true})).unwrap();
    assert!(!project.control_directory().join("mcp.json").exists());
}

#[tokio::test]
async fn scoped_changes_do_not_publish_or_remove_another_scopes_pending_edit() {
    let root = TemporaryDirectory::new("mcp-scoped-pending");
    let project = Project::initialize(root.path()).unwrap();
    let id = StreamId::new("first");
    project
        .open_writer()
        .unwrap()
        .open_session(id.clone(), None)
        .unwrap();
    let owner = bound_chat(&project, Some(&id)).await;
    let local = project.control_directory().join("sessions/first/mcp.json");
    let shared = project.control_directory().join("mcp.json");
    for (scope, name) in [("session", "mine"), ("project", "shared")] {
        let registered = invoke(
            &owner,
            "mcp_register",
            json!({"scope":scope,"name":name,"transport":"http",
            "url":"https://example.invalid/mcp","protocol_version":"2026-07-28","enabled":false}),
        )
        .await;
        assert_eq!(registered["scope"], scope);
        assert_eq!(registered["config_version"], 1);
    }
    let staged = fs::read(&shared).unwrap();
    let pending = fs::read(&local).unwrap();
    for (name, args) in [
        ("mcp_reload", json!({})),
        ("mcp_remove", json!({"name":"mine","scope":"project"})),
        (
            "mcp_enable",
            json!({"name":"shared","scope":"session","enabled":true}),
        ),
    ] {
        let result = owner
            .execute(plan(&owner, name, args).unwrap())
            .await
            .unwrap();
        assert_eq!(result.result.status, ToolResultStatus::Failed);
        assert!(!owner.publish_catalog_changes());
    }
    assert_eq!(fs::read(&shared).unwrap(), staged);
    assert_eq!(fs::read(&local).unwrap(), pending);
    let loaded = invoke(&owner, "mcp_reload", json!({"scope":"session"})).await;
    assert_eq!(loaded["servers"], json!(["mine"]));
    assert_eq!(fs::read(&shared).unwrap(), staged);
    let status = invoke(&owner, "mcp_list", json!({"scope":"session"})).await;
    assert_eq!(status["servers"].as_array().unwrap().len(), 1);
    assert_eq!(status["servers"][0]["active_version"], 1);
    let other = chat(&project).await;
    assert_eq!(
        invoke(&other, "mcp_list", json!({})).await["servers"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    invoke(&owner, "mcp_remove", json!({"name":"mine"})).await;
    invoke(&owner, "mcp_reload", json!({"name":"mine"})).await;
    assert_eq!(
        invoke(&owner, "mcp_list", json!({"scope":"session"})).await["servers"],
        json!([])
    );
    assert_eq!(fs::read(&shared).unwrap(), staged);
    // Removing a same-name Session registration exposes the *applied*
    // project entry without publishing the project's pending edit.
    invoke(&owner, "mcp_reload", json!({"scope":"project"})).await;
    invoke(
        &owner,
        "mcp_enable",
        json!({"name":"shared","enabled":true}),
    )
    .await;
    let project_before = fs::read(&shared).unwrap();
    invoke(
        &owner,
        "mcp_register",
        json!({"scope":"session","name":"shared",
        "transport":"http","url":"https://example.invalid/local",
        "protocol_version":"2026-07-28","enabled":false}),
    )
    .await;
    invoke(&owner, "mcp_reload", json!({"name":"shared"})).await;
    let local_status = invoke(&owner, "mcp_status", json!({"name":"shared"})).await;
    assert_eq!(local_status["servers"][0]["scope"], "session");
    assert_eq!(local_status["servers"][0]["reload_required"], false);
    invoke(&owner, "mcp_remove", json!({"name":"shared"})).await;
    invoke(&owner, "mcp_reload", json!({"scope":"session"})).await;
    let status = invoke(&owner, "mcp_status", json!({"name":"shared"})).await;
    assert_eq!(status["servers"][0]["scope"], "project");
    assert_eq!(status["servers"][0]["active_version"], 1);
    assert_eq!(status["servers"][0]["reload_required"], true);
    assert_eq!(fs::read(&shared).unwrap(), project_before);
    #[cfg(unix)]
    {
        fs::remove_file(&local).unwrap();
        std::os::unix::fs::symlink(&shared, &local).unwrap();
        assert!(Settings::load(&project, Some(&id)).is_err());
    }
}

#[tokio::test]
async fn project_writes_detect_interleaving_and_reload_is_local_and_selective() {
    let root = TemporaryDirectory::new("mcp-two-sessions");
    let project = Project::initialize(root.path()).unwrap();
    let one = chat(&project).await;
    let two = chat(&project).await;
    let before = Settings::load(&project, None).unwrap();
    for (chat, id) in [(&one, "a"), (&two, "b")] {
        invoke(chat,"mcp_register",json!({"name":id,"transport":"http","url":"https://example.invalid/mcp",
            "credential_ref":"CYBER_AGENT_MCP_DEMO_API_KEY","protocol_version":"2025-11-25","enabled":false})).await;
    }
    assert!(
        before
            .commit(&project, &before)
            .unwrap_err()
            .to_string()
            .contains("changed during preparation")
    );
    invoke(&one, "mcp_reload", json!({"name":"b"})).await;
    let first = invoke(&one, "mcp_list", json!({})).await;
    assert_eq!(first["servers"].as_array().unwrap().len(), 2);
    assert_eq!(first["servers"][0]["reload_required"], true);
    assert_eq!(first["servers"][1]["reload_required"], false);
    assert!(!first.to_string().contains("API_KEY"));
    let status = invoke(&two, "mcp_status", json!({"name":"b"})).await;
    assert_eq!(status["servers"][0]["reload_required"], true);
    let fresh = chat(&project).await;
    let status = invoke(&fresh, "mcp_status", json!({})).await;
    assert!(status["servers"][0]["active_version"].is_null());
    assert_eq!(status["servers"][1]["active_version"], 2);
    invoke(&two, "mcp_reload", json!({})).await;
    let all = invoke(&two, "mcp_list", json!({})).await;
    assert!(
        all["servers"]
            .as_array()
            .unwrap()
            .iter()
            .all(|entry| entry["reload_required"] == false)
    );
    let file = project.control_directory().join("mcp.json");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    fs::write(&file, b"invalid JSON").unwrap();
    let outcome = two
        .execute(plan(&two, "mcp_remove", json!({"name":"a"})).unwrap())
        .await
        .unwrap();
    assert_eq!(outcome.result.status, ToolResultStatus::Failed);
    assert_eq!(fs::read(&file).unwrap(), b"invalid JSON");
}

#[cfg(unix)]
#[tokio::test]
async fn selective_reload_preserves_the_peer_and_missing_program_is_repairable_in_chat() {
    let root = TemporaryDirectory::new("mcp-program-moved");
    let project = Project::initialize(root.path()).unwrap();
    let first = chat(&project).await;
    let peer = root.path().join("demo.py");
    fs::copy(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mcp_stdio/server.py"),
        &peer,
    )
    .unwrap();
    let records = root.path().join("peer-records");
    invoke(&first,"mcp_register",json!({
        "name":"demo","transport":"stdio","command":"python3","args":["-I","demo.py","echo",records],
        "protocol_version":"2025-11-25",
    })).await;
    invoke(&first, "mcp_reload", json!({"name":"demo"})).await;
    let launch = fs::read(records.join("launch.json")).unwrap();
    invoke(
        &first,
        "mcp_register",
        json!({"name":"other","enabled":false,"transport":"http",
        "url":"https://example.invalid/mcp","protocol_version":"2026-07-28"}),
    )
    .await;
    invoke(&first, "mcp_reload", json!({"name":"other"})).await;
    assert_eq!(fs::read(records.join("launch.json")).unwrap(), launch);
    let list = invoke(&first, "mcp_tools", json!({"name":"demo"})).await;
    let local = list["tools"][0]["local_name"].as_str().unwrap();
    let result = invoke(&first, local, json!({"value":42})).await;
    assert_eq!(result["mcp_result"]["structuredContent"]["value"], 42);
    drop(first);
    fs::remove_file(&peer).unwrap();
    let strict = McpRuntime::new(BTreeMap::new(), Arc::new(NoCredentials));
    assert!(
        strict
            .start_project(
                &project,
                crate::adapters::mcp::project::Startup::Verify,
                None
            )
            .await
            .is_err()
    );
    let repair = chat(&project).await;
    let status = invoke(&repair, "mcp_status", json!({"name":"demo"})).await;
    let server = &status["servers"][0];
    assert_eq!(server["connection"], "disconnected");
    assert!(server["last_error"].is_string());
    assert_eq!(server["reload_required"], true);
    invoke(&repair, "mcp_remove", json!({"name":"demo"})).await;
    invoke(&repair, "mcp_reload", json!({"name":"demo"})).await;
    let list = invoke(&repair, "mcp_list", json!({})).await;
    assert_eq!(list["servers"].as_array().unwrap().len(), 1);
    assert_eq!(list["servers"][0]["name"], "other");
    strict
        .start_project(
            &project,
            crate::adapters::mcp::project::Startup::Verify,
            None,
        )
        .await
        .unwrap();
}
