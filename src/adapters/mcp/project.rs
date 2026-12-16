//! Project-local desired settings and the connections owned by one Chat.
//! No project writer is held while a child starts or a peer responds.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::ErrorKind;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use super::lifecycle::McpConnection;
use super::{
    McpCatalogTool, McpError, McpProtocolVersion, McpRuntime, McpServerConfig, validate_server_id,
};
use crate::adapters::project_event_store::{Project, replace_private_durable_file};

const FILE: &str = "mcp.json";

pub(crate) enum Startup {
    Chat,
    Verify,
}

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Registration {
    version: u64,
    enabled: bool,
    // None changes only the enabled flag of a Config v1 server. Do not
    // copy its launch arguments, environment or credentials into the project.
    config: Option<McpServerConfig>,
}

type Overrides = BTreeMap<String, Option<Registration>>;

#[derive(Clone, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Settings {
    pub(crate) version: u64,
    // A null entry masks an inherited server without editing Config v1.
    applied: Overrides,
    pending: Overrides,
}

#[derive(Clone, Eq, PartialEq)]
pub(crate) struct Server {
    pub(crate) config: McpServerConfig,
    pub(crate) managed: bool,
    pub(crate) enabled: bool,
    pub(crate) version: u64,
}

impl Server {
    pub(crate) fn transport(&self) -> &'static str {
        if self.config.command.is_some() {
            "stdio"
        } else {
            "http"
        }
    }
}

/// The connected Chat reports its own catalog. Project settings can already
/// describe a newer revision applied in a different Chat.
#[derive(Serialize)]
pub(crate) struct ServerObservation {
    name: String,
    active_version: u64,
    enabled: bool,
    transport: &'static str,
    protocol_version: McpProtocolVersion,
    connection: &'static str,
    tool_count: usize,
}

#[derive(Clone, Default)]
pub(crate) struct Session {
    pub(crate) servers: BTreeMap<String, Server>,
    pub(crate) connections: BTreeMap<String, Arc<McpConnection>>,
    pub(crate) errors: BTreeMap<String, String>,
    pub(crate) uncertain: BTreeSet<String>,
}

fn project_error(error: impl std::fmt::Display) -> McpError {
    McpError::Project(error.to_string())
}

impl Settings {
    pub(crate) fn load(project: &Project) -> Result<Self, McpError> {
        let path = project.control_directory().join(FILE);
        let bytes = match fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(project_error(error)),
        };
        let mut settings: Self = serde_json::from_slice(&bytes)
            .map_err(|error| project_error(format!("invalid {FILE}: {error}")))?;
        for (name, entry) in settings.applied.iter_mut().chain(&mut settings.pending) {
            if let Some(config) = entry.as_mut().and_then(|entry| entry.config.as_mut()) {
                config.resolve_relative_to(project.root());
                config.validate(name).map_err(project_error)?;
            } else {
                validate_server_id(name).map_err(project_error)?;
            }
        }
        Ok(settings)
    }

    pub(crate) fn resolve(&self, runtime: &McpRuntime, pending: bool) -> BTreeMap<String, Server> {
        let mut servers: BTreeMap<_, _> = runtime
            .servers
            .iter()
            .map(|(id, config)| {
                (
                    id.clone(),
                    Server {
                        config: config.clone(),
                        enabled: true,
                        managed: false,
                        version: 0,
                    },
                )
            })
            .collect();
        for (name, entry) in self
            .applied
            .iter()
            .chain(self.pending.iter().filter(|_| pending))
        {
            match entry {
                Some(entry) => {
                    let config = entry.config.as_ref().or_else(|| runtime.servers.get(name));
                    if let Some(config) = config {
                        servers.insert(
                            name.clone(),
                            Server {
                                config: config.clone(),
                                enabled: entry.enabled,
                                managed: entry.config.is_some(),
                                version: entry.version,
                            },
                        );
                    }
                }
                None => {
                    servers.remove(name);
                }
            }
        }
        servers
    }

    pub(crate) fn server_names(
        &self,
        desired: &BTreeMap<String, Server>,
        session: &Session,
    ) -> BTreeSet<String> {
        desired
            .keys()
            .chain(session.servers.keys())
            .chain(self.pending.keys())
            .cloned()
            .collect()
    }

    pub(crate) fn pending(&self, name: &str) -> bool {
        self.pending.contains_key(name)
    }

    pub(crate) fn stage(&mut self, name: String, server: Option<Server>) -> Result<(), McpError> {
        self.version = self
            .version
            .checked_add(1)
            .ok_or_else(|| project_error("configuration version exhausted"))?;
        self.pending.insert(
            name,
            server.map(|server| Registration {
                version: self.version,
                enabled: server.enabled,
                config: server.managed.then_some(server.config),
            }),
        );
        Ok(())
    }

    pub(crate) fn promote(&mut self, names: &BTreeSet<String>, runtime: &McpRuntime) {
        for name in names {
            if let Some(entry) = self.pending.remove(name) {
                if entry.is_none() && !runtime.servers.contains_key(name) {
                    self.applied.remove(name);
                } else {
                    self.applied.insert(name.clone(), entry);
                }
            }
        }
    }

    pub(crate) fn commit(&self, project: &Project, original: &Self) -> Result<(), McpError> {
        let _writer = project.serialized_writer().map_err(project_error)?;
        if Self::load(project)? != *original {
            return Err(project_error(
                "project MCP settings changed during preparation. Inspect mcp_status before applying another change",
            ));
        }
        if self != original {
            let bytes = serde_json::to_vec_pretty(self).map_err(project_error)?;
            replace_private_durable_file(&project.control_directory().join(FILE), &bytes)
                .map_err(project_error)?;
        }
        Ok(())
    }
}

impl Session {
    pub(crate) fn connection_status(&self, name: &str) -> (&'static str, usize) {
        let Some(client) = self.connections.get(name) else {
            return ("disconnected", 0);
        };
        let state = if client.is_closed() {
            "closed"
        } else if self.uncertain.contains(name) {
            "unknown"
        } else {
            "ready"
        };
        (state, client.tools.len())
    }

    pub(crate) fn observations(&self) -> Vec<ServerObservation> {
        self.servers
            .iter()
            .map(|(name, server)| {
                let (connection, tool_count) = self.connection_status(name);
                ServerObservation {
                    name: name.clone(),
                    active_version: server.version,
                    enabled: server.enabled,
                    transport: server.transport(),
                    protocol_version: server.config.protocol_version,
                    connection,
                    tool_count,
                }
            })
            .collect()
    }

    pub(crate) fn tools(&self) -> Vec<McpCatalogTool> {
        self.connections
            .values()
            .flat_map(|c| c.tools.iter().cloned())
            .collect()
    }

    pub(crate) async fn replace(
        &mut self,
        runtime: &McpRuntime,
        name: &str,
        server: Option<Server>,
    ) -> Result<(), McpError> {
        self.errors.remove(name);
        self.uncertain.remove(name);
        self.connections.remove(name);
        if let Some(server) = server {
            if server.enabled {
                let connection = runtime
                    .connect(name, &server.config, true, server.managed)
                    .await?;
                self.connections
                    .insert(name.to_owned(), Arc::new(connection));
            }
            self.servers.insert(name.to_owned(), server);
        } else {
            self.servers.remove(name);
        }
        Ok(())
    }
}

impl McpRuntime {
    pub(crate) fn session(&self) -> std::sync::MutexGuard<'_, Session> {
        self.session.lock().expect("MCP session mutex poisoned")
    }

    pub(crate) async fn start_project(
        &self,
        project: &Project,
        startup: Startup,
    ) -> Result<(), McpError> {
        let mut session = Session::default();
        for (name, server) in Settings::load(project)?.resolve(self, false) {
            // A missing project executable must remain repairable from Chat.
            // StartupFailed is emitted by connect. Explicit inspection, model
            // replacement and inherited Config v1 entries still fail closed.
            let repairable = server.managed && matches!(startup, Startup::Chat);
            if let Err(error) = session.replace(self, &name, Some(server)).await {
                if !repairable {
                    return Err(error);
                }
                session.errors.insert(name, error.to_string());
            }
        }
        *self.session() = session;
        Ok(())
    }

    pub(crate) fn current_tools(&self) -> Vec<McpCatalogTool> {
        self.session().tools()
    }
}
