//! Strict wire arguments for the eight MCP controls.

use super::Tool;
use crate::adapters::mcp::project::Scope;
use crate::adapters::mcp::{McpConfigError, McpServerConfig, validate_server_id, validate_timeout};
use crate::adapters::tools::{ToolRegistry, decode_arguments, invalid_arguments};
use crate::domain::tools::ResourceKey;
use crate::ports::tool::ToolExecutorError;
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Transport {
    Stdio,
    Http,
}

#[derive(Deserialize)]
pub(super) struct Registration {
    pub(super) name: String,
    transport: Transport,
    #[serde(default = "yes")]
    pub(super) enabled: bool,
    pub(super) config: McpServerConfig,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Request {
    List {},
    Register(Box<Registration>),
    Test {
        name: String,
        #[serde(default = "yes")]
        discover_tools: bool,
        timeout_ms: Option<u64>,
    },
    Enable {
        name: String,
        enabled: bool,
    },
    Reload {
        name: Option<String>,
    },
    Tools {
        name: String,
        #[serde(default)]
        offset: usize,
        #[serde(default = "page_size")]
        limit: usize,
    },
    Remove {
        name: String,
    },
    Status {
        name: Option<String>,
    },
}

const fn yes() -> bool {
    true
}
pub(super) const fn page_size() -> usize {
    16
}

impl Request {
    pub(super) fn name(&self) -> Option<&str> {
        match self {
            Self::List {} => None,
            Self::Register(item) => Some(&item.name),
            Self::Test { name, .. }
            | Self::Enable { name, .. }
            | Self::Tools { name, .. }
            | Self::Remove { name } => Some(name),
            Self::Status { name } | Self::Reload { name } => name.as_deref(),
        }
    }
}

impl Tool {
    pub(super) fn parse(
        self,
        mut args: Value,
        project: &std::path::Path,
    ) -> Result<(Option<Scope>, Request), ToolExecutorError> {
        let invalid = |message| invalid_arguments(self.name(), message);
        let map = args
            .as_object_mut()
            .ok_or_else(|| invalid("expected an object"))?;
        let scope = map
            .remove("scope")
            .map(|value| decode_arguments(self.name(), value))
            .transpose()?;
        if self == Self::Reload && map.remove("session").is_some_and(|v| v != "current") {
            return Err(invalid("session must be current"));
        }
        if self == Self::Register {
            // Serde flatten can silently consume unknown launch fields. Decode
            // the remaining map through the same strict Config v1 type.
            let mut config = std::mem::take(map);
            for field in ["name", "transport", "enabled"] {
                if let Some(value) = config.remove(field) {
                    map.insert(field.to_owned(), value);
                }
            }
            map.insert("config".into(), Value::Object(config));
        }
        let action = self.name().strip_prefix("mcp_").expect("MCP control name");
        let mut request: Request = decode_arguments(self.name(), json!({(action):args}))?;
        let config_error =
            |error: McpConfigError| invalid_arguments(self.name(), error.to_string());
        if let Request::Register(item) = &mut request {
            item.config.resolve_relative_to(project);
            item.config.validate(&item.name).map_err(config_error)?;
            if matches!(item.transport, Transport::Stdio) != item.config.command.is_some() {
                return Err(invalid("transport must match the command or URL"));
            }
        } else if let Some(name) = request.name() {
            validate_server_id(name).map_err(config_error)?;
        }
        match request {
            Request::Test {
                timeout_ms: Some(timeout),
                ..
            } => validate_timeout("timeout_ms", timeout).map_err(config_error)?,
            Request::Tools { limit, .. } if !(1..=64).contains(&limit) => {
                return Err(invalid("limit must be between 1 and 64"));
            }
            _ => {}
        }
        Ok((scope, request))
    }

    pub(in crate::adapters::tools) fn normalize(
        self,
        registry: &ToolRegistry,
        arguments: Value,
    ) -> Result<(Value, Vec<ResourceKey>), ToolExecutorError> {
        self.parse(arguments.clone(), &registry.project_root)?;
        Ok((arguments, Vec::new()))
    }
}
