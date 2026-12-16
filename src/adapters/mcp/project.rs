//! Project and Session registrations and the connections owned by one Chat.
//! No project writer is held while a child starts or a peer responds.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use super::lifecycle::McpConnection;
use super::{
    McpCatalogTool, McpError, McpProtocolVersion, McpRuntime, McpServerConfig, validate_server_id,
};
use crate::adapters::project_event_store::{
    Project, ProjectEventStream, replace_private_durable_file,
};
use crate::domain::events::StreamId;

const FILE: &str = "mcp.json";

pub(crate) enum Startup {
    Chat,
    Verify,
}

#[derive(Clone, Copy, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Scope {
    Project,
    Session,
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
struct Registry {
    version: u64,
    // A null entry masks an inherited server without editing Config v1.
    applied: Overrides,
    pending: Overrides,
}

#[derive(Clone, Eq, PartialEq)]
pub(crate) struct Settings {
    project: Registry,
    local: Registry,
    local_path: Option<PathBuf>,
}

#[derive(Clone, Eq, PartialEq)]
pub(crate) struct Server {
    pub(crate) scope: Scope,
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
    scope: Scope,
    active_version: u64,
    enabled: bool,
    transport: &'static str,
    protocol_version: McpProtocolVersion,
    connection: &'static str,
    tool_count: usize,
}

#[derive(Clone, Default)]
pub(crate) struct Session {
    pub(crate) id: Option<StreamId>,
    pub(crate) servers: BTreeMap<String, Server>,
    pub(crate) connections: BTreeMap<String, Arc<McpConnection>>,
    pub(crate) errors: BTreeMap<String, String>,
    pub(crate) uncertain: BTreeSet<String>,
}

fn project_error(error: impl std::fmt::Display) -> McpError {
    McpError::Project(error.to_string())
}

impl Registry {
    fn load(project: &Project, path: &Path) -> Result<Self, McpError> {
        // Following a link here could start a different Session's server.
        match fs::symlink_metadata(path) {
            Ok(metadata) if metadata.is_file() => {}
            Ok(_) => return Err(project_error(format!("{FILE} must be a regular file"))),
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(project_error(error)),
        }
        let bytes = fs::read(path).map_err(project_error)?;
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

    fn apply(&self, servers: &mut BTreeMap<String, Server>, scope: Scope, pending: bool) {
        for (name, entry) in self
            .applied
            .iter()
            .chain(self.pending.iter().filter(|_| pending))
        {
            match entry {
                Some(entry) => {
                    let config = entry
                        .config
                        .as_ref()
                        .or_else(|| servers.get(name).map(|s| &s.config));
                    if let Some(config) = config {
                        servers.insert(
                            name.clone(),
                            Server {
                                scope,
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
    }
}

impl Settings {
    pub(crate) fn load(project: &Project, id: Option<&StreamId>) -> Result<Self, McpError> {
        let local_path = id
            .map(|id| {
                project
                    .stream_path(&ProjectEventStream::Session(id.clone()))
                    .map(|path| path.with_file_name(FILE))
            })
            .transpose()
            .map_err(project_error)?;
        Self::read(project, local_path)
    }

    fn read(project: &Project, local_path: Option<PathBuf>) -> Result<Self, McpError> {
        Ok(Self {
            project: Registry::load(project, &project.control_directory().join(FILE))?,
            local: match &local_path {
                Some(path) => Registry::load(project, path)?,
                None => Registry::default(),
            },
            local_path,
        })
    }

    pub(crate) fn resolve(&self, runtime: &McpRuntime, pending: bool) -> BTreeMap<String, Server> {
        let mut servers = runtime
            .servers
            .iter()
            .map(|(id, config)| {
                (
                    id.clone(),
                    Server {
                        scope: Scope::Session,
                        config: config.clone(),
                        enabled: true,
                        managed: false,
                        version: 0,
                    },
                )
            })
            .collect();
        self.project.apply(&mut servers, Scope::Project, pending);
        self.local.apply(&mut servers, Scope::Session, pending);
        servers
    }

    fn registration_scope(&self, name: &str) -> Scope {
        if self.local.applied.contains_key(name) || self.local.pending.contains_key(name) {
            Scope::Session
        } else {
            Scope::Project
        }
    }

    pub(crate) fn owner(&self, name: &str, desired: &BTreeMap<String, Server>) -> Scope {
        // A Config v1 connection belongs to the Chat without needing an
        // mcp.json entry. A staged removal still has its registration scope.
        desired
            .get(name)
            .map_or_else(|| self.registration_scope(name), |server| server.scope)
    }

    pub(crate) fn version(&self, scope: Scope) -> u64 {
        match scope {
            Scope::Project => self.project.version,
            Scope::Session => self.local.version,
        }
    }

    fn registry_mut(&mut self, scope: Scope) -> &mut Registry {
        match scope {
            Scope::Project => &mut self.project,
            Scope::Session => &mut self.local,
        }
    }

    pub(crate) fn server_names(
        &self,
        desired: &BTreeMap<String, Server>,
        session: &Session,
        scope: Option<Scope>,
    ) -> BTreeSet<String> {
        desired
            .keys()
            .chain(session.servers.keys())
            .chain(self.project.pending.keys())
            .chain(self.local.pending.keys())
            .filter(|name| scope.is_none_or(|scope| self.owner(name, desired) == scope))
            .cloned()
            .collect()
    }

    pub(crate) fn pending(&self, name: &str) -> bool {
        self.local.pending.contains_key(name)
            || (self.registration_scope(name) == Scope::Project
                && self.project.pending.contains_key(name))
    }

    pub(crate) fn stage(
        &mut self,
        scope: Scope,
        name: String,
        server: Option<Server>,
    ) -> Result<(), McpError> {
        let registry = self.registry_mut(scope);
        registry.version = registry
            .version
            .checked_add(1)
            .ok_or_else(|| project_error("configuration version exhausted"))?;
        registry.pending.insert(
            name,
            server.map(|server| Registration {
                version: registry.version,
                enabled: server.enabled,
                config: server.managed.then_some(server.config),
            }),
        );
        Ok(())
    }

    pub(crate) fn promote(
        &mut self,
        names: &BTreeSet<String>,
        runtime: &McpRuntime,
    ) -> Result<Option<Scope>, McpError> {
        let mut edited = None;
        for name in names {
            let scope = self.registration_scope(name);
            let registry = self.registry_mut(scope);
            if let Some(entry) = registry.pending.remove(name) {
                // A single atomic replace cannot commit two distinct files.
                if edited
                    .replace(scope)
                    .is_some_and(|previous| previous != scope)
                {
                    return Err(project_error(
                        "Reload pending project and session changes separately using scope",
                    ));
                }
                if entry.is_none() && !runtime.servers.contains_key(name) {
                    registry.applied.remove(name);
                } else {
                    registry.applied.insert(name.clone(), entry);
                }
            }
        }
        Ok(edited)
    }

    pub(crate) fn commit(&self, project: &Project, original: &Self) -> Result<(), McpError> {
        let _writer = project.serialized_writer().map_err(project_error)?;
        if Self::read(project, self.local_path.clone())? != *original {
            return Err(project_error(
                "MCP settings changed during preparation. Inspect mcp_status before applying another change",
            ));
        }
        let (path, registry) = if self.local != original.local {
            (
                self.local_path
                    .clone()
                    .ok_or_else(|| project_error("Session scope requires an active Chat"))?,
                &self.local,
            )
        } else if self.project != original.project {
            (project.control_directory().join(FILE), &self.project)
        } else {
            return Ok(());
        };
        let bytes = serde_json::to_vec_pretty(registry).map_err(project_error)?;
        replace_private_durable_file(&path, &bytes).map_err(project_error)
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
                    scope: server.scope,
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
        id: Option<&StreamId>,
    ) -> Result<(), McpError> {
        let session = self.prepare_session(project, startup, id).await?;
        *self.session() = session;
        Ok(())
    }

    pub(crate) async fn prepare_session(
        &self,
        project: &Project,
        startup: Startup,
        id: Option<&StreamId>,
    ) -> Result<Session, McpError> {
        let mut session = Session {
            id: id.cloned(),
            ..Session::default()
        };
        let previous = self.session().clone();
        for (name, server) in Settings::load(project, id)?.resolve(self, false) {
            // /agent use starts a different Session in this process. Reuse
            // only unchanged inherited clients, never Session registrations.
            if previous.servers.get(&name) == Some(&server)
                && let Some(client) = previous.connections.get(&name)
                && !client.is_closed()
            {
                session.connections.insert(name.clone(), Arc::clone(client));
                session.servers.insert(name, server);
                continue;
            }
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
        Ok(session)
    }

    pub(crate) fn current_tools(&self) -> Vec<McpCatalogTool> {
        self.session().tools()
    }
}
