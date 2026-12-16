//! Deferred project MCP controls. Discovery uses the same clients as startup.
//! A verified replacement is published by the executor at batch settlement.

mod arguments;
mod schema;

use arguments::Request;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

use super::{RegisteredTool, ToolRegistry, invalid_plan, mcp};
use crate::adapters::mcp::project::{Server, Session, Settings};
use crate::adapters::mcp::{McpCatalogTool, McpError, McpProtocolVersion, McpRuntime};
use crate::adapters::project_event_store::Project;
use crate::domain::agent_definition::AgentDefinition;
use crate::domain::tools::{ToolExecutionOutcome, ToolExecutionPlan, ToolName};
use crate::ports::tool::ToolExecutionError;

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum Tool {
    List,
    Register,
    Test,
    Enable,
    Reload,
    Tools,
    Remove,
    Status,
}

pub(super) struct Binding {
    project: Project,
    runtime: Arc<McpRuntime>,
    pinned: Vec<ToolName>,
    pub(super) prepared: Mutex<Option<BTreeMap<ToolName, RegisteredTool>>>,
}

impl ToolRegistry {
    pub(crate) fn bind_mcp(
        &self,
        project: &Project,
        runtime: &Arc<McpRuntime>,
        definition: &AgentDefinition,
    ) {
        // Admission checked the full definition. Only MCP entries can
        // disappear on reload, including explicitly hidden remote names.
        let pinned = self
            .tools
            .read()
            .expect("tool catalog lock poisoned")
            .iter()
            .filter(|(name, tool)| {
                matches!(tool, RegisteredTool::Mcp { .. }) && definition.declares_tool(name)
            })
            .map(|(name, _)| name.clone())
            .collect();
        *self
            .mcp_management
            .write()
            .expect("MCP binding lock poisoned") = Some(Arc::new(Binding {
            project: project.clone(),
            runtime: runtime.clone(),
            pinned,
            prepared: Mutex::new(None),
        }));
    }

    pub(super) fn mcp_binding(&self) -> Option<Arc<Binding>> {
        self.mcp_management
            .read()
            .expect("MCP binding lock poisoned")
            .clone()
    }

    pub(crate) fn validate_mcp_replacement(&self, candidate: &Self) -> Result<(), McpError> {
        let tools = candidate.tools.read().expect("tool catalog lock poisoned");
        self.mcp_binding()
            .expect("Chat registry has a bound MCP runtime")
            .validate_catalog(&tools)
    }
}

impl Tool {
    pub(super) const ALL: [Self; 8] = [
        Self::List,
        Self::Register,
        Self::Test,
        Self::Enable,
        Self::Reload,
        Self::Tools,
        Self::Remove,
        Self::Status,
    ];

    pub(super) const fn name(self) -> &'static str {
        match self {
            Self::List => "mcp_list",
            Self::Register => "mcp_register",
            Self::Test => "mcp_test",
            Self::Enable => "mcp_enable",
            Self::Reload => "mcp_reload",
            Self::Tools => "mcp_tools",
            Self::Remove => "mcp_remove",
            Self::Status => "mcp_status",
        }
    }

    pub(super) async fn execute(
        self,
        registry: &ToolRegistry,
        plan: ToolExecutionPlan,
    ) -> ToolExecutionOutcome {
        let Some(binding) = registry.mcp_binding() else {
            return ToolExecutionOutcome::failed(
                plan,
                "mcp_unavailable",
                json!({"error":"MCP management requires a running project Chat"}),
            );
        };
        let request = match self.parse(plan.call.arguments.clone(), &registry.project_root) {
            Ok(request) => request,
            Err(error) => return invalid_plan(plan, error),
        };
        let name = request.name().map(str::to_owned);
        match binding
            .run(registry, request, plan.output_policy.max_bytes)
            .await
        {
            Ok(output) => ToolExecutionOutcome::succeeded(plan, output),
            Err(error) => {
                let message = error.to_string();
                if matches!(self, Self::Register | Self::Test | Self::Reload)
                    && let Some(name) = name.or_else(|| match &error {
                        McpError::Startup { server_id, .. } => Some(server_id.clone()),
                        _ => None,
                    })
                {
                    binding
                        .runtime
                        .session()
                        .errors
                        .insert(name, message.clone());
                }
                ToolExecutionOutcome::failed(
                    plan,
                    "mcp_management_failed",
                    json!({"error":message}),
                )
            }
        }
    }
}

fn missing(name: &str) -> McpError {
    McpError::Project(format!("MCP server `{name}` is not registered"))
}

impl Binding {
    fn validate_catalog(&self, next: &BTreeMap<ToolName, RegisteredTool>) -> Result<(), McpError> {
        if let Some(name) = self.pinned.iter().find(|name| !next.contains_key(*name)) {
            return Err(McpError::Catalog {
                message: format!("reload would remove explicitly bound MCP tool `{name}`"),
            });
        }
        Ok(())
    }

    pub(super) fn record_call(
        &self,
        tool: &McpCatalogTool,
        result: &Result<ToolExecutionOutcome, ToolExecutionError>,
    ) {
        let mut session = self.runtime.session();
        let id = &tool.server_id;
        // An older batch can finish after a replacement was prepared.
        // Its outcome belongs to the original connection.
        if !session
            .connections
            .get(id)
            .is_some_and(|connection| connection.owns(tool))
        {
            return;
        }
        let reason = match result {
            Ok(outcome) => {
                session.uncertain.remove(id);
                outcome.receipt.exit_reason.clone()
            }
            Err(error) => {
                session.uncertain.insert(id.clone());
                Some(error.to_string())
            }
        };
        if let Some(reason) = reason {
            session.errors.insert(id.clone(), reason);
        }
    }

    async fn run(
        &self,
        registry: &ToolRegistry,
        request: Request,
        output_limit: usize,
    ) -> Result<Value, McpError> {
        let original = Settings::load(&self.project)?;
        let mut settings = original.clone();
        let mut desired = settings.resolve(&self.runtime, true);
        let mut session = self.runtime.session().clone();
        let (name, entry, verified) = match request {
            Request::List {} => return status(None, &settings, &desired, &session),
            Request::Status { name } => return status(name, &settings, &desired, &session),
            Request::Tools {
                name,
                offset,
                limit,
            } => return tools(&session, &name, offset, limit, output_limit),
            Request::Test {
                name,
                discover_tools,
                timeout_ms,
            } => {
                let mut server = desired.remove(&name).ok_or_else(|| missing(&name))?;
                if let Some(timeout_ms) = timeout_ms {
                    server.config.startup_timeout_ms = Some(timeout_ms);
                }
                let legacy = server.config.protocol_version == McpProtocolVersion::Legacy20251125;
                if !legacy && !discover_tools {
                    return Err(McpError::Project(
                        "stateless HTTP requires tools/list to test connectivity".into(),
                    ));
                }
                let connection = self
                    .runtime
                    .connect(&name, &server.config, discover_tools, server.managed)
                    .await?;
                return Ok(
                    json!({"name":name,"protocol_version":server.config.protocol_version,
                    "initialized":legacy, "discovered":discover_tools,
                    "tool_count":discover_tools.then_some(connection.tools.len()), "config_version":server.version}),
                );
            }
            Request::Register(item) => {
                let verified = if item.enabled {
                    Some(
                        self.runtime
                            .connect(&item.name, &item.config, true, true)
                            .await?
                            .tools
                            .len(),
                    )
                } else {
                    None
                };
                (
                    item.name,
                    Some(Server {
                        config: item.config,
                        managed: true,
                        enabled: item.enabled,
                        version: 0,
                    }),
                    verified,
                )
            }
            Request::Enable { name, enabled } => {
                let mut server = desired.remove(&name).ok_or_else(|| missing(&name))?;
                server.enabled = enabled;
                (name, Some(server), None)
            }
            Request::Remove { name } => {
                if !desired.contains_key(&name) {
                    return Err(missing(&name));
                }
                (name, None, None)
            }
            Request::Reload { name } => {
                let mut names = settings.server_names(&desired, &session);
                if let Some(name) = name {
                    if !names.contains(&name) {
                        return Err(missing(&name));
                    }
                    names = BTreeSet::from([name]);
                }
                for id in &names {
                    session
                        .replace(&self.runtime, id, desired.remove(id))
                        .await?;
                }
                let mut next = registry
                    .tools
                    .read()
                    .expect("tool catalog lock poisoned")
                    .iter()
                    .filter(|(_, tool)| matches!(tool, RegisteredTool::Builtin(_)))
                    .map(|(name, tool)| (name.clone(), tool.clone()))
                    .collect();
                let discovered = session.tools();
                ToolRegistry::insert_mcp(&mut next, &discovered)?;
                self.validate_catalog(&next)?;
                settings.promote(&names, &self.runtime);
                settings.commit(&self.project, &original)?;
                let output = json!({"applied":true,"session":"current","effective":"next_model_request",
                    "servers":names, "config_version":settings.version,"tool_count":discovered.len()});
                *self.runtime.session() = session;
                *self.prepared.lock().expect("MCP catalog mutex poisoned") = Some(next);
                return Ok(output);
            }
        };
        let enabled = entry.as_ref().map(|server| server.enabled);
        settings.stage(name.clone(), entry)?;
        settings.commit(&self.project, &original)?;
        Ok(
            json!({"name":name,"enabled":enabled,"config_version":settings.version,"reload_required":true,"verified_tool_count":verified}),
        )
    }
}

fn status(
    name: Option<String>,
    settings: &Settings,
    desired: &BTreeMap<String, Server>,
    session: &Session,
) -> Result<Value, McpError> {
    let mut names = settings.server_names(desired, session);
    if let Some(name) = name {
        if !names.contains(&name) && !session.errors.contains_key(&name) {
            return Err(missing(&name));
        }
        names = BTreeSet::from([name]);
    }
    let servers = names.iter().map(|name| {
        let saved = desired.get(name);
        let active = session.servers.get(name);
        let connection = session.connections.get(name);
        let state = match connection {
            Some(client) if client.is_closed() => "closed",
            Some(_) if session.uncertain.contains(name) => "unknown",
            Some(_) => "ready",
            None => "disconnected",
        };
        let info = saved.or(active);
        json!({"name":name,"registered":saved.is_some(),"enabled":saved.is_some_and(|s| s.enabled),
            "transport":info.map(|s| if s.config.command.is_some() { "stdio" } else { "http" }),
            "protocol_version":info.map(|s| s.config.protocol_version),
            "config_version":saved.map(|s| s.version), "active_version":active.map(|s| s.version),
            "reload_required":saved != active || settings.pending(name),
            "connection":state,"tool_count":connection.map_or(0, |client| client.tools.len()),"last_error":session.errors.get(name)})
    }).collect::<Vec<_>>();
    Ok(
        json!({"scope":"project","session":"current","config_version":settings.version,"servers":servers}),
    )
}

fn tools(
    session: &Session,
    name: &str,
    offset: usize,
    limit: usize,
    output_limit: usize,
) -> Result<Value, McpError> {
    let client = session.connections.get(name).ok_or_else(|| {
        McpError::Project(format!(
            "MCP server `{name}` has no active catalog. Enable and reload it first"
        ))
    })?;
    let total = client.tools.len();
    if offset > total {
        return Err(McpError::Project(
            "offset exceeds the active tool count".into(),
        ));
    }
    let mut page = json!({"name":name,"total":total,"next_offset":null,"tools":[]});
    // The catalog cap is 1024, so any next_offset fits in the four bytes of null.
    let mut bytes = serde_json::to_vec(&page)
        .expect("JSON page serializes")
        .len();
    let tools = page["tools"].as_array_mut().expect("page has an array");
    for tool in client.tools.iter().skip(offset).take(limit) {
        let entry = json!({
            "remote_name":tool.remote_name,"local_name":mcp::local_name(tool),
            "description":tool.definition.get("description"), "input_schema":tool.input_schema,
            "output_schema":tool.definition.get("outputSchema")
        });
        bytes += serde_json::to_vec(&entry)
            .expect("JSON entry serializes")
            .len()
            + usize::from(!tools.is_empty());
        if bytes > output_limit {
            if tools.is_empty() {
                return Err(McpError::Catalog {
                    message: "tool schema exceeds the output budget".to_owned(),
                });
            }
            break;
        }
        tools.push(entry);
    }
    let end = offset + tools.len();
    if end < total {
        page["next_offset"] = json!(end);
    }
    Ok(page)
}
