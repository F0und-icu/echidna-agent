use serde_json::{Value, json};

use super::Tool;
use crate::adapters::tools::{description, spec};
use crate::domain::tools::{
    ToolDeterminism, ToolEffect, ToolExposure, ToolParallelism, ToolRetryPolicy, ToolSpec,
};

impl Tool {
    pub(in crate::adapters::tools) fn spec(self) -> ToolSpec {
        let (purpose, guidance, result, effect) = match self {
            Self::List => (
                "list registered MCP servers",
                "mcp_status for one server",
                "saved settings and current connection states",
                ToolEffect::ReadOnly,
            ),
            Self::Register => (
                "register or replace a project or session MCP server",
                "scope=session for this Session only, project to share. Supply a complete stdio command or HTTP URL. Enabled registrations are probed before saving. Use credential_ref for HTTP secrets. Arguments enter Chat history",
                "staged version and verification count. Call mcp_reload to apply",
                ToolEffect::ExternalMutation,
            ),
            Self::Test => (
                "test a saved MCP server without invoking business tools",
                "discover_tools=true to check the catalog",
                "isolated connection test, protocol initialization and discovery results",
                ToolEffect::ExternalMutation,
            ),
            Self::Enable => (
                "enable or disable a registered MCP server",
                "mcp_reload after saving",
                "staged version and enabled state",
                ToolEffect::LocalMutation,
            ),
            Self::Reload => (
                "apply MCP settings to this Chat",
                "one server by name or omit name for all. Reload pending changes one scope at a time. Search for the remote tool in the next model step",
                "verified catalog publication at the next request boundary. Failure retains existing clients",
                ToolEffect::ExternalMutation,
            ),
            Self::Tools => (
                "inspect one active MCP server's tool schemas",
                "next_offset to page and tool_search with the local_name to activate",
                "remote names, callable local names and original schemas",
                ToolEffect::ReadOnly,
            ),
            Self::Remove => (
                "remove a project or session MCP registration",
                "mcp_enable to pause instead. Call mcp_reload to apply",
                "staged removal without changing provider settings",
                ToolEffect::LocalMutation,
            ),
            Self::Status => (
                "check MCP connection state, versions and recent errors",
                "name to inspect one server, mcp_test for a fresh probe",
                "saved and active versions plus last observed state",
                ToolEffect::ReadOnly,
            ),
        };
        spec(
            self.name(),
            "native-mcp-v1",
            description(
                &format!("{purpose} (MCP server management)."),
                "the task is a remote business operation.",
                guidance,
                result,
                false,
            ),
            ToolExposure::Deferred,
            self.input(),
            self.output(),
            ToolParallelism::Serial,
            None,
            effect,
            ToolRetryPolicy::NeverAutoRetry,
            ToolDeterminism::Nondeterministic,
            if effect == ToolEffect::ExternalMutation {
                86_400_000
            } else {
                5_000
            },
        )
    }

    fn input(self) -> Value {
        let mut properties = json!({"scope":{"type":"string","enum":["project","session"],
            "description":"session persists only for the current Session, project is shared. New names default to project. Named operations follow the existing registration."}});
        let mut required = Vec::new();
        if self != Self::List {
            properties["name"] = json!({"type":"string","pattern":"^[A-Za-z0-9_-]{1,32}$"});
            if !matches!(self, Self::Status | Self::Reload) {
                required.push("name");
            }
        }
        let timeout = json!({"type":"integer","minimum":1,"maximum":86400000});
        match self {
            Self::Register => {
                required.extend(["transport", "protocol_version"]);
                properties["transport"] = json!({"type":"string","enum":["stdio","http"]});
                properties["command"] = json!({"type":"string","minLength":1,"description":"Unix executable. Relative paths resolve from the project root."});
                properties["args"] = json!({"type":"array","items":{"type":"string"}});
                properties["cwd"] = json!({"type":"string","minLength":1});
                properties["env"] = json!({"type":"object","additionalProperties":{"type":"string"},"description":"Explicit non-secret stdio environment only."});
                properties["url"] = json!({"type":"string","description":"Absolute HTTP(S) URL without credentials, query or fragment."});
                properties["credential_ref"] =
                    json!({"type":"string","pattern":"^CYBER_AGENT_MCP_[A-Z0-9_]+_API_KEY$"});
                properties["protocol_version"] = json!({"type":"string","enum":["2025-11-25","2026-07-28"],"description":"Use 2025-11-25 for stdio."});
                properties["enabled"] = json!({"type":"boolean","default":true});
                properties["timeout_ms"] = timeout.clone();
                properties["startup_timeout_ms"] = timeout;
            }
            Self::Enable => {
                properties["enabled"] = json!({"type":"boolean"});
                required.push("enabled");
            }
            Self::Test => {
                properties["discover_tools"] = json!({"type":"boolean","default":true});
                properties["timeout_ms"] = timeout;
            }
            Self::Reload => properties["session"] = json!({"type":"string","enum":["current"]}),
            Self::Tools => {
                properties["offset"] = json!({"type":"integer","minimum":0});
                properties["limit"] = json!({"type":"integer","minimum":1,"maximum":64,"default":super::arguments::page_size()});
            }
            Self::List | Self::Status | Self::Remove => {}
        }
        json!({"type":"object","properties":properties,"required":required,"additionalProperties":false})
    }

    fn output(self) -> Value {
        let text = json!({"type":"string"});
        let flag = json!({"type":"boolean"});
        let number = json!({"type":"integer"});
        let optional_number = json!({"type":["integer","null"]});
        let optional_text = json!({"type":["string","null"]});
        let properties = match self {
            Self::List | Self::Status => {
                let server = object(json!({
                    "name":text,"scope":text,"registered":flag,"enabled":flag,
                    "transport":optional_text,"protocol_version":optional_text,
                    "config_version":optional_number,"active_version":optional_number,
                    "reload_required":flag,"connection":{"type":"string","enum":["ready","closed","unknown","disconnected"]},
                    "tool_count":number,"last_error":optional_text
                }));
                json!({"scope":text,"session":text,"config_version":number,"session_config_version":number,"servers":{"type":"array","items":server}})
            }
            Self::Enable | Self::Register | Self::Remove => json!({
                "name":text,"scope":text,"enabled":{"type":["boolean","null"]},"config_version":number,
                "reload_required":flag,"verified_tool_count":optional_number
            }),
            Self::Test => {
                json!({"name":text,"protocol_version":text,"initialized":flag,"discovered":flag,"tool_count":optional_number,"config_version":number})
            }
            Self::Reload => {
                json!({"applied":flag,"session":text,"effective":text,"servers":{"type":"array","items":text},"config_version":number,"tool_count":number})
            }
            Self::Tools => {
                let tool = object(json!({
                    "remote_name":text,"local_name":text,"description":optional_text,
                    "input_schema":{"type":"object"},"output_schema":{"type":["object","null"]}
                }));
                json!({"name":text,"total":number,"next_offset":optional_number,"tools":{"type":"array","items":tool}})
            }
        };
        object(properties)
    }
}

fn object(properties: Value) -> Value {
    let required = properties
        .as_object()
        .expect("schema properties are an object")
        .keys()
        .collect::<Vec<_>>();
    json!({"type":"object","properties":properties,"required":required,"additionalProperties":false})
}
