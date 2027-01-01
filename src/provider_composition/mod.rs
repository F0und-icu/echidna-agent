//! The single configuration-driven Provider composition boundary used by CLI
//! diagnostics, interactive runtime entrypoints, and generic Live Smokes.

mod capabilities;
mod config;
mod selection;
mod validation;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::adapters::credentials::{
    AccountBoundCredential, CredentialResolution, CredentialSource, CredentialSourceError,
};
use crate::adapters::mcp::{McpCatalogTool, McpError, McpRuntime};
use crate::adapters::project_event_store::Project;
use crate::adapters::responses::{ResponsesHttpAdapter, ResponsesHttpConfig, ResponsesWireProfile};
use crate::adapters::subscription_auth::{SubscriptionAuthService, catalog::SubscriptionCatalog};
use crate::domain::model::{ModelCapabilities, ReasoningEffort};
use crate::domain::profile::{AgentModelProfile, ProviderProfile};
use crate::domain::request_audit::RequestAdapterVersion;
use crate::ports::model::ModelProvider;

pub(crate) use config::MediaSelections;
pub(crate) use config::{PromptSources, RuntimeSettings};
use config::{ProviderBinding, ProviderConfigV1, ProviderCredential, ProviderDefinition};
pub(crate) use selection::{CatalogCapabilityImport, ModelSelectionError};
pub use validation::ProviderCompositionError;

/// One validated Agent profile and the exact Provider instances selected for
/// its Primary and optional Vision roles.
pub struct ProviderComposition {
    agent_profile: AgentModelProfile,
    primary: Arc<dyn ModelProvider>,
    compaction: (Arc<dyn ModelProvider>, AgentModelProfile),
    pub(crate) compaction_mode: crate::domain::session::CompactionMode,
    task_selection: (Arc<dyn ModelProvider>, AgentModelProfile),
    vision: Option<Arc<dyn ModelProvider>>,
    primary_request_adapter_version: RequestAdapterVersion,
    vision_request_adapter_version: Option<RequestAdapterVersion>,
    prompt_sources: PromptSources,
    agent_definition_path: Option<std::path::PathBuf>,
    runtime: RuntimeSettings,
    mcp: Arc<McpRuntime>,
    media_bindings: crate::adapters::tools::MediaBindings,
    media_selection: MediaSelections,

    diagnostic_output: bool,
}

/// One strictly decoded and validated Config v1 value awaiting runtime-only
/// inputs such as the current Project image resolver. This crate-private
/// token preserves config-error precedence without parsing or composing a
/// Provider twice.
pub(crate) struct ValidatedProviderConfig(ProviderConfigV1);

/// The two existing transports used by explicit catalog commands. Configuration
/// credentials, never a Provider ID, URL or model name, select this route.
pub(crate) enum ConfiguredModelCatalog {
    ApiKey(ResponsesHttpAdapter),
    Subscription(SubscriptionCatalog),
}

impl ProviderComposition {
    /// Loads and validates one explicit config path without resolving a
    /// credential or performing network I/O.
    pub fn load(
        path: impl AsRef<Path>,
        credential_source: Arc<dyn CredentialSource>,
    ) -> Result<Self, ProviderCompositionError> {
        Self::compose(
            Self::load_config(path)?,
            credential_source,
            None,
            None,
            false,
        )
    }

    /// Strictly decodes and validates Config v1 before any runtime-only input
    /// is resolved. The returned token has no credential or network action.
    pub(crate) fn load_config(
        path: impl AsRef<Path>,
    ) -> Result<ValidatedProviderConfig, ProviderCompositionError> {
        let config = ProviderConfigV1::load(path)?;
        config.validate()?;
        Ok(ValidatedProviderConfig(config))
    }

    /// Selects an explicitly configured subscription account without resolving
    /// credentials. Auth commands do not need a research Project or AgentLoop.
    pub(crate) fn subscription_auth(
        path: impl AsRef<Path>,
        provider_id: &str,
    ) -> Result<SubscriptionAuthService, ProviderCompositionError> {
        let config = Self::load_config(path)?.0;
        let definition = config.providers.get(provider_id).ok_or_else(|| {
            ProviderCompositionError::InvalidSubscription {
                provider: provider_id.to_owned(),
                message: "unknown Provider profile".to_owned(),
            }
        })?;
        match (
            definition.chatgpt_subscription.as_ref(),
            definition.codex_subscription.as_ref(),
        ) {
            (Some(subscription), None) => subscription_service(subscription),
            (None, Some(subscription)) => codex_subscription_service(subscription),
            _ => Err(ProviderCompositionError::InvalidSubscription {
                provider: provider_id.to_owned(),
                message: "this Provider does not select a subscription credential".to_owned(),
            }),
        }
    }

    /// Saves an explicit catalog choice through the one configuration-edit
    /// owner. The candidate is reloaded through the normal Config owner before
    /// the original file is atomically replaced.
    pub(crate) fn select_model(
        path: impl AsRef<Path>,
        provider_id: &str,
        model: &str,
        reasoning_effort: Option<ReasoningEffort>,
        capabilities: Option<CatalogCapabilityImport>,
    ) -> Result<(), ModelSelectionError> {
        selection::publish_model_selection(
            path.as_ref(),
            provider_id,
            model,
            reasoning_effort.as_ref().map(ReasoningEffort::as_str),
            capabilities.as_ref(),
            |candidate| Self::load_config(candidate).map(|_| ()).map_err(|_| ()),
        )
    }

    pub(crate) fn model_catalog(
        path: impl AsRef<Path>,
        provider_id: &str,
        credential_source: Arc<dyn CredentialSource>,
    ) -> Result<(ConfiguredModelCatalog, String), ProviderCompositionError> {
        let config = Self::load_config(path)?.0;
        let definition = config.providers.get(provider_id).ok_or_else(|| {
            ProviderCompositionError::InvalidSubscription {
                provider: provider_id.to_owned(),
                message: "unknown Provider profile".to_owned(),
            }
        })?;
        let source = match definition.credential() {
            ProviderCredential::Reference(_) | ProviderCredential::Inline(_) => {
                let (adapter, _) = compose_provider(
                    definition,
                    config.capabilities(definition),
                    provider_credentials(provider_id, definition, credential_source)?,
                    None,
                    None,
                    false,
                );
                Ok(ConfiguredModelCatalog::ApiKey(adapter))
            }
            ProviderCredential::ChatGptSubscription(subscription) => {
                subscription_service(subscription)
                    .map(|auth| ConfiguredModelCatalog::Subscription(auth.catalog()))
            }
            ProviderCredential::CodexSubscription(subscription) => {
                codex_subscription_service(subscription)
                    .map(|auth| ConfiguredModelCatalog::Subscription(auth.catalog()))
            }
        }?;
        Ok((source, config.channel(provider_id).id))
    }

    /// Binds one validated configuration to an already-discovered Project.
    /// Both Primary and optional Vision Providers retain the one protocol
    /// Adapter construction owner.
    pub(crate) fn compose_for_project(
        config: ValidatedProviderConfig,
        credential_source: Arc<dyn CredentialSource>,
        project: Project,
        debug_failures: Option<PathBuf>,
        debug: bool,
    ) -> Result<Self, ProviderCompositionError> {
        Self::compose(
            config,
            credential_source,
            Some(project),
            debug_failures,
            debug,
        )
    }

    pub fn agent_profile(&self) -> &AgentModelProfile {
        &self.agent_profile
    }

    pub fn primary_provider(&self) -> &dyn ModelProvider {
        self.primary.as_ref()
    }

    pub(crate) fn primary_provider_shared(&self) -> Arc<dyn ModelProvider> {
        Arc::clone(&self.primary)
    }

    pub(crate) fn model_reload_compatible(&self, candidate: &ValidatedProviderConfig) -> bool {
        let candidate = &candidate.0;
        let mut allowed_runtime = self.runtime.clone();
        allowed_runtime.model_request_limit_per_turn =
            candidate.runtime.model_request_limit_per_turn;
        allowed_runtime.auto_compact = candidate.runtime.auto_compact;
        allowed_runtime.task_selection = candidate.runtime.task_selection;
        allowed_runtime.compaction_reasoning_effort =
            candidate.runtime.compaction_reasoning_effort.clone();
        allowed_runtime.task_selection_reasoning_effort =
            candidate.runtime.task_selection_reasoning_effort.clone();
        allowed_runtime == candidate.runtime
            && self.prompt_sources == candidate.prompts
            && self.agent_definition_path == candidate.agent_definition
    }

    pub(crate) fn mcp_changed(&self, candidate: &Self) -> bool {
        self.mcp.servers != candidate.mcp.servers
    }

    pub(crate) fn media_bindings(&self) -> crate::adapters::tools::MediaBindings {
        self.media_bindings.clone()
    }

    pub(crate) fn has_audio_transcription(&self) -> bool {
        self.media_bindings.transcribe_audio.is_some()
    }

    pub(crate) fn media_selection(&self) -> &MediaSelections {
        &self.media_selection
    }

    pub(crate) fn mcp_server_ids(&self) -> Vec<String> {
        self.mcp.session().connections.keys().cloned().collect()
    }

    pub(crate) fn mcp_runtime(&self) -> &Arc<McpRuntime> {
        &self.mcp
    }

    pub(crate) fn install_model_composition(&mut self, mut candidate: Self) {
        if self.mcp_changed(&candidate) {
            std::mem::swap(&mut self.mcp, &mut candidate.mcp);
        }
        self.agent_profile = candidate.agent_profile;
        self.primary = candidate.primary;
        self.compaction = candidate.compaction;
        self.compaction_mode = candidate.compaction_mode;
        self.task_selection = candidate.task_selection;
        self.vision = candidate.vision;
        self.media_bindings = candidate.media_bindings;
        self.media_selection = candidate.media_selection;
        self.runtime = candidate.runtime;
        self.primary_request_adapter_version = candidate.primary_request_adapter_version;
        self.vision_request_adapter_version = candidate.vision_request_adapter_version;
    }

    pub(crate) fn compaction_provider(&self) -> (&dyn ModelProvider, &AgentModelProfile) {
        (self.compaction.0.as_ref(), &self.compaction.1)
    }

    pub(crate) fn task_selection_provider(&self) -> (Arc<dyn ModelProvider>, AgentModelProfile) {
        (
            Arc::clone(&self.task_selection.0),
            self.task_selection.1.clone(),
        )
    }

    pub fn vision_provider(&self) -> Option<&dyn ModelProvider> {
        self.vision.as_deref()
    }

    /// Returns the RequestAudit identity for the configured Primary wire
    /// implementation. CLI and generic runtime callers do not infer it from
    /// a model, URL, credential reference, or Provider type.
    pub fn primary_request_adapter_version(&self) -> &RequestAdapterVersion {
        &self.primary_request_adapter_version
    }

    /// Returns the scoped Vision request Adapter identity when a Vision
    /// Provider is configured. Each role carries its configured protocol profile.
    pub(crate) fn vision_request_adapter_version(&self) -> Option<&RequestAdapterVersion> {
        self.vision_request_adapter_version.as_ref()
    }

    /// Paths only: the CLI refresh stage reads optional prompt content at a
    /// Turn boundary and reports filesystem errors before Provider activity.
    pub(crate) fn prompt_sources(&self) -> &PromptSources {
        &self.prompt_sources
    }

    /// An explicit configured definition source for a new Session. Existing
    /// Session bindings remain their own immutable authority.
    pub(crate) fn agent_definition_path(&self) -> Option<&Path> {
        self.agent_definition_path.as_deref()
    }

    pub(crate) fn diagnostic_output_enabled(&self) -> bool {
        self.diagnostic_output
    }

    pub(crate) fn runtime(&self) -> RuntimeSettings {
        self.runtime.clone()
    }

    /// Discovers configured MCP tools only for live Chat setup. Default
    /// diagnostics remain offline and never resolve MCP credentials.
    pub(crate) async fn discover_chat_mcp(&self) -> Result<Vec<McpCatalogTool>, McpError> {
        self.mcp.discover().await
    }

    fn compose(
        config: ValidatedProviderConfig,
        credential_source: Arc<dyn CredentialSource>,
        project: Option<Project>,
        debug_failures: Option<PathBuf>,
        debug: bool,
    ) -> Result<Self, ProviderCompositionError> {
        let config = config.0;
        let prompt_sources = config.prompts.clone();
        let agent_definition_path = config.agent_definition_path().map(Path::to_path_buf);
        let mcp = McpRuntime::new(config.mcp_servers.clone(), Arc::clone(&credential_source))
            .with_observer(project.as_ref().map(|_| crate::cli_mcp_output::observer()));

        let agent = config.active_agent_definition();
        let media_selection = agent.media.clone();
        let mut media_bindings =
            compose_media_bindings(&config, &media_selection, &credential_source);
        let primary_definition = config.provider(&agent.primary);
        let compaction_mode =
            config.capability_mappings[&primary_definition.capability_mapping].compaction_mode;
        let credentials = provider_credentials(
            &agent.primary,
            primary_definition,
            Arc::clone(&credential_source),
        )?;
        let built_in = agent.media.image_provider.is_none()
            && config.capability_mappings[&primary_definition.capability_mapping]
                .hosted_image_generation;
        let profile = wire_profile(primary_definition);
        let hosted_image = built_in && profile == ResponsesWireProfile::Standard;
        let capabilities = config.capabilities(primary_definition);
        // Codex uses account-bound Images requests issued by local tools.
        // Do not also advertise a hosted Responses tool on the same sample.
        if built_in && profile == ResponsesWireProfile::CodexSubscription {
            use crate::adapters::tools::{MediaBinding, MediaCredential};
            let images = MediaBinding::new(
                primary_definition.base_url.clone(),
                MediaBinding::CODEX_IMAGE_MODEL.to_owned(),
                MediaCredential::CodexSubscription(credentials.0.clone()),
                Arc::clone(&credentials.1),
                std::time::Duration::from_millis(primary_definition.connect_timeout_ms),
                std::time::Duration::from_millis(primary_definition.read_timeout_ms),
            );
            media_bindings.edit_image = capabilities.image_input.then(|| images.clone());
            media_bindings.generate_image = Some(images);
        }
        let (primary, primary_request_adapter_version) = compose_provider(
            primary_definition,
            capabilities,
            credentials.clone(),
            project.as_ref(),
            project.as_ref().map(|_| "primary"),
            debug,
        );
        let primary = primary
            .with_hosted_image_model(
                hosted_image && agent.media.hosted_image_model.is_none(),
                hosted_image
                    .then(|| agent.media.hosted_image_model.clone())
                    .flatten(),
                hosted_image
                    .then(|| agent.media.hosted_image_quality.clone())
                    .flatten(),
            )
            .with_failure_capture(debug_failures.as_deref());
        let vision = agent
            .vision
            .as_deref()
            .map(|vision_id| {
                let definition = config.provider(vision_id);
                let (provider, version) = compose_provider(
                    definition,
                    config.capabilities(definition),
                    provider_credentials(vision_id, definition, Arc::clone(&credential_source))?,
                    project.as_ref(),
                    project.as_ref().map(|_| "vision"),
                    debug,
                );
                Ok::<_, ProviderCompositionError>((
                    provider.with_failure_capture(debug_failures.as_deref()),
                    version,
                ))
            })
            .transpose()?;
        let (vision, vision_request_adapter_version) = match vision {
            Some((provider, version)) => (
                Some(Arc::new(provider) as Arc<dyn ModelProvider>),
                Some(version),
            ),
            None => (None, None),
        };
        let agent_profile = config.active_agent_model_profile()?;
        let scoped_provider = |effort: Option<&ReasoningEffort>,
                               label: &'static str|
         -> Result<
            (Arc<dyn ModelProvider>, AgentModelProfile),
            ProviderCompositionError,
        > {
            let mut capabilities = config.capabilities(primary_definition);
            if let Some(effort) = effort {
                capabilities.reasoning_effort = Some(effort.clone());
            }
            let (provider, _) = compose_provider(
                primary_definition,
                capabilities.clone(),
                credentials.clone(),
                project.as_ref(),
                project.as_ref().map(|_| label),
                debug,
            );
            let primary_profile = agent_profile.primary();
            let scoped_profile = AgentModelProfile::new(
                agent_profile.profile().clone(),
                ProviderProfile::new(
                    primary_profile.model().clone(),
                    primary_profile.profile().clone(),
                    capabilities,
                ),
                agent_profile.vision().cloned(),
                agent_profile.vision_mode(),
            )
            .map_err(|source| ProviderCompositionError::InvalidAgentProfile {
                profile: config.active_agent_profile.clone(),
                source,
            })?;
            Ok((
                Arc::new(provider.with_failure_capture(debug_failures.as_deref()))
                    as Arc<dyn ModelProvider>,
                scoped_profile,
            ))
        };
        let compaction = scoped_provider(
            config.runtime.compaction_reasoning_effort.as_ref(),
            "compaction",
        )?;
        let task_selection = scoped_provider(
            config.runtime.task_selection_reasoning_effort.as_ref(),
            "task-selection",
        )?;

        Ok(Self {
            agent_profile,
            primary: Arc::new(primary),
            compaction,
            compaction_mode,
            task_selection,
            vision,
            primary_request_adapter_version,
            vision_request_adapter_version,
            prompt_sources,
            agent_definition_path,
            runtime: config.runtime,
            mcp: Arc::new(mcp),
            media_bindings,
            media_selection,

            diagnostic_output: debug,
        })
    }
}

fn compose_media_bindings(
    config: &ProviderConfigV1,
    media: &config::MediaSelections,
    credential_source: &Arc<dyn CredentialSource>,
) -> crate::adapters::tools::MediaBindings {
    use crate::adapters::tools::{MediaBinding, MediaBindings, MediaCredential};
    let binding = |provider_id: &str, model: Option<&str>| {
        let definition = config.provider(provider_id);
        let credential = match definition.credential() {
            ProviderCredential::Inline(key) => MediaCredential::Inline(key.to_owned()),
            ProviderCredential::Reference(reference) => {
                MediaCredential::Reference(reference.to_owned())
            }
            ProviderCredential::ChatGptSubscription(_)
            | ProviderCredential::CodexSubscription(_) => {
                unreachable!("media configuration validates API-key credentials")
            }
        };
        MediaBinding::new(
            definition.base_url.clone(),
            model.unwrap_or(&definition.model).to_owned(),
            credential,
            Arc::clone(credential_source),
            std::time::Duration::from_millis(definition.connect_timeout_ms),
            std::time::Duration::from_millis(definition.read_timeout_ms),
        )
    };
    let image = media.image_provider.as_deref().map(|id| {
        let provider = config.provider(id);
        let mapping = &config.capability_mappings[media
            .image_capability_mapping
            .as_deref()
            .unwrap_or(&provider.capability_mapping)];
        (id, mapping)
    });
    MediaBindings {
        generate_image: image
            .filter(|(_, mapping)| mapping.image_generation)
            .map(|(id, _)| binding(id, media.image_model.as_deref())),
        edit_image: image
            .filter(|(_, mapping)| mapping.image_edit)
            .map(|(id, _)| binding(id, media.image_model.as_deref())),
        generate_speech: media
            .speech_provider
            .as_deref()
            .map(|id| binding(id, media.speech_model.as_deref())),
        transcribe_audio: media
            .transcription_provider
            .as_deref()
            .map(|id| binding(id, media.transcription_model.as_deref())),
    }
}

fn provider_credentials(
    provider_id: &str,
    definition: &ProviderDefinition,
    credential_source: Arc<dyn CredentialSource>,
) -> Result<(String, Arc<dyn CredentialSource>), ProviderCompositionError> {
    Ok(match definition.credential() {
        ProviderCredential::Reference(reference) => (reference.to_owned(), credential_source),
        ProviderCredential::Inline(value) => {
            let reference = format!("config:inline:{provider_id}");
            let source: Arc<dyn CredentialSource> = Arc::new(InlineCredentialSource {
                reference: reference.clone(),
                value: value.to_owned(),
            });
            (reference, source)
        }
        ProviderCredential::ChatGptSubscription(subscription) => {
            let reference = format!("chatgpt_subscription:{provider_id}");
            let source: Arc<dyn CredentialSource> = Arc::new(SubscriptionCredentialSource {
                reference: reference.clone(),
                service: Arc::new(subscription_service(subscription)?),
            });
            (reference, source)
        }
        ProviderCredential::CodexSubscription(subscription) => {
            let reference = format!("codex_subscription:{provider_id}");
            let source: Arc<dyn CredentialSource> = Arc::new(CodexSubscriptionCredentialSource {
                reference: reference.clone(),
                service: Arc::new(codex_subscription_service(subscription)?),
            });
            (reference, source)
        }
    })
}

fn compose_provider(
    definition: &ProviderDefinition,
    capabilities: ModelCapabilities,
    (credential_reference, credential_source): (String, Arc<dyn CredentialSource>),
    project: Option<&Project>,
    cli_role: Option<&'static str>,
    debug: bool,
) -> (ResponsesHttpAdapter, RequestAdapterVersion) {
    match definition.binding {
        ProviderBinding::HttpSse => {
            let config = ResponsesHttpConfig::new(
                &definition.base_url,
                &definition.model,
                credential_reference,
                capabilities,
            )
            .with_wire_api(definition.wire_api)
            .with_timeouts(definition.connect_timeout_ms, definition.read_timeout_ms);
            let config = match wire_profile(definition) {
                ResponsesWireProfile::Standard => config,
                ResponsesWireProfile::ChatGptSubscription => {
                    config.with_chatgpt_subscription_profile()
                }
                ResponsesWireProfile::CodexSubscription => config
                    .with_codex_subscription_profile()
                    .with_codex_reasoning_summary_support(
                        definition
                            .codex_subscription
                            .as_ref()
                            .and_then(|subscription| {
                                subscription.supports_reasoning_summary_parameter
                            }),
                    ),
            };
            let request_adapter_version = config.request_adapter_version();
            let adapter = ResponsesHttpAdapter::new(config, credential_source);
            let adapter = match project {
                Some(project) => adapter.with_project_image_resolver(project.clone()),
                None => adapter,
            };
            let adapter = adapter
                .with_observer(cli_role.map(|role| crate::cli_model_output::observer(role, debug)));
            (adapter, request_adapter_version)
        }
    }
}

fn wire_profile(definition: &ProviderDefinition) -> ResponsesWireProfile {
    match (
        definition.chatgpt_subscription.is_some(),
        definition.codex_subscription.is_some(),
    ) {
        (true, false) => ResponsesWireProfile::ChatGptSubscription,
        (false, true) => ResponsesWireProfile::CodexSubscription,
        (false, false) => ResponsesWireProfile::Standard,
        (true, true) => unreachable!("validated Provider configuration has exactly one credential"),
    }
}

fn subscription_service(
    subscription: &config::ChatGptSubscription,
) -> Result<SubscriptionAuthService, ProviderCompositionError> {
    SubscriptionAuthService::new(
        subscription.auth_store.clone(),
        subscription.account.clone(),
    )
    .map_err(
        |error| ProviderCompositionError::SubscriptionAuthentication {
            message: error.to_string(),
        },
    )
}

fn codex_subscription_service(
    subscription: &config::CodexSubscription,
) -> Result<SubscriptionAuthService, ProviderCompositionError> {
    SubscriptionAuthService::new_codex(
        subscription.auth_store.clone(),
        subscription.account.clone(),
        subscription.catalog_client_version.as_deref(),
    )
    .map_err(
        |error| ProviderCompositionError::SubscriptionAuthentication {
            message: error.to_string(),
        },
    )
}

struct SubscriptionCredentialSource {
    reference: String,
    service: Arc<SubscriptionAuthService>,
}

impl CredentialSource for SubscriptionCredentialSource {
    fn read(&self, _reference: &str) -> Result<Option<String>, CredentialSourceError> {
        Err(CredentialSourceError::ReadFailed {
            message: "subscription credentials require asynchronous resolution".to_owned(),
        })
    }

    fn resolve(&self, reference: &str) -> CredentialResolution {
        if reference != self.reference {
            return CredentialResolution::Ready(Ok(None));
        }
        let service = Arc::clone(&self.service);
        CredentialResolution::Pending(Box::pin(async move {
            service.access_token().await.map(Some).map_err(|error| {
                CredentialSourceError::ReadFailed {
                    message: error.to_string(),
                }
            })
        }))
    }
}

struct CodexSubscriptionCredentialSource {
    reference: String,
    service: Arc<SubscriptionAuthService>,
}

impl CredentialSource for CodexSubscriptionCredentialSource {
    fn read(&self, _reference: &str) -> Result<Option<String>, CredentialSourceError> {
        Err(CredentialSourceError::ReadFailed {
            message: "Codex subscription credentials require asynchronous resolution".to_owned(),
        })
    }

    fn resolve(&self, reference: &str) -> CredentialResolution {
        if reference != self.reference {
            return CredentialResolution::Ready(Ok(None));
        }
        let service = Arc::clone(&self.service);
        CredentialResolution::PendingAccountBound(Box::pin(async move {
            service
                .access_codex_credential()
                .await
                .map(|credential| {
                    let (bearer, account_id) = credential.into_parts();
                    AccountBoundCredential::new(bearer, account_id)
                })
                .map_err(|error| CredentialSourceError::ReadFailed {
                    message: error.to_string(),
                })
        }))
    }
}

struct InlineCredentialSource {
    reference: String,
    value: String,
}

impl CredentialSource for InlineCredentialSource {
    fn read(&self, reference: &str) -> Result<Option<String>, CredentialSourceError> {
        Ok((reference == self.reference).then(|| self.value.clone()))
    }
}
