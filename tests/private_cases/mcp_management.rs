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
use crate::domain::tools::{
    ExecutionId, ToolCall, ToolCallId, ToolExecutionPlan, ToolExposure, ToolName, ToolParallelism,
    ToolResultStatus, ToolRetryPolicy,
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
    let runtime = Arc::new(McpRuntime::new(BTreeMap::new(), Arc::new(NoCredentials)));
    runtime
        .start_project(project, crate::adapters::mcp::project::Startup::Chat)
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
async fn project_writes_detect_interleaving_and_reload_is_local_and_selective() {
    let root = TemporaryDirectory::new("mcp-two-sessions");
    let project = Project::initialize(root.path()).unwrap();
    let one = chat(&project).await;
    let two = chat(&project).await;
    let before = Settings::load(&project).unwrap();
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
            .start_project(&project, crate::adapters::mcp::project::Startup::Verify)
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
        .start_project(&project, crate::adapters::mcp::project::Startup::Verify)
        .await
        .unwrap();
}
