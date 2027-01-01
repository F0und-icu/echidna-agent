//! Durable first-version CLI Chat composition over the one AgentLoop.
//!
//! This UI composition module deliberately owns only the CLI-facing Session handoff: it
//! verifies the authoritative JSONL prefix before applying newly appended
//! facts, including independent Tool Result Cache receipts. Context, History,
//! RequestAudit, Tool execution and
//! model streaming retain their existing owners.

// Route ordinary messages through the Chat's selected display.
macro_rules! console_print {
    ($($arg:tt)*) => {{ crate::chat_display::print(format_args!($($arg)*), false); }};
}
macro_rules! console_println {
    () => {{ if crate::chat_display::JsonLines::current().is_none() { console_print!("\n"); } }};
    ($($arg:tt)*) => { console_print!("{}\n", format_args!($($arg)*)) };
}
macro_rules! console_eprintln {
    ($($arg:tt)*) => {{ crate::chat_display::print(format_args!("{}\n", format_args!($($arg)*)), true); }};
}

mod audio;
mod capacity;
mod compaction;
mod compaction_graph;
mod context;
mod context_read;
mod definition;
mod evolution;
mod improvement;
mod input;
mod knowledge;
mod memory;
mod persistence;
mod recovery;
mod task_context;
mod task_index;
mod task_posting_lengths;
mod task_postings;
mod theme;
mod timing;
mod tool_output;
mod usage;
mod vision;

use std::cell::Cell;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use thiserror::Error;

use crate::adapters::artifact_store::LocalArtifactStore;
use crate::adapters::fragment_cache::LocalFragmentCache;
use crate::adapters::project_event_store::{Project, ProjectEventStream};
use crate::adapters::research_projection::CompactionValidationFactsError;
use crate::adapters::session_compaction::{
    SessionCompactionFacts, load_historical_session_compaction_facts, load_resume_compaction_facts,
};
use crate::app::agent_loop::{
    AgentLoop, AgentLoopError, AgentTurnOutcome, AssistantTextDeltaStage, ChatDurabilityCheckpoint,
    ChatDurabilityStage, CliRuntimeStages, ToolExecutionStartStage, ViewImageFollowUpFuture,
};
use crate::app::cancellation::AgentCancellation;
use crate::app::model_request_budget::ModelRequestBudget;
use crate::app::request_audit::RequestAuditService;
use crate::app::session::{AppendAfterDurableError, SessionProjection};
use crate::chat_display::{Event as DisplayEvent, JsonLines};
use crate::domain::agent_definition::AgentDefinitionBinding;
use crate::domain::context::{ProviderSession, ProviderSessionId, ProviderSessionRole};
use crate::domain::domain_profile::{DomainProfile, DomainProfileSelection};
use crate::domain::events::{EventId, OccurredAt, StreamId};
use crate::domain::project::ProjectId;
use crate::domain::request_audit::{
    RequestAuditAttempt, RequestAuditBinding, RequestAuditManifest, RequestAuditRunContext,
};
use crate::domain::research_control::{ResearchPhase, ResearchPhaseSelection};
use crate::domain::session::{SessionError, SessionEvent, SessionLifecycle, SessionState};
use crate::domain::tools::ToolExecutionOutcome;
use crate::provider_composition::ProviderComposition;

static NEXT_CHAT_SESSION: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, Debug, clap::ValueEnum, serde::Serialize)]
#[serde(rename_all = "snake_case")]
#[value(rename_all = "snake_case")]
pub(crate) enum MapIsolation {
    Independent,
    EvidenceOnly,
}

#[derive(Clone, Copy)]
pub(crate) struct CommandMap {
    pub(crate) port: std::num::NonZeroU16,
    pub(crate) isolation: Option<MapIsolation>,
}

pub(crate) struct Launch {
    pub(crate) agent: Option<PathBuf>,
    pub(crate) session: Option<String>,
    pub(crate) domain: Option<DomainProfile>,
    pub(crate) phase: Option<ResearchPhase>,
    pub(crate) command_map: Option<CommandMap>,
}

/// Runs the fixed line-oriented CLI path. The caller has already loaded the
/// one configuration-driven ProviderComposition; this path never constructs a
/// Provider, URL, model, credential source, or protocol Adapter itself.
pub(crate) async fn run(
    project: Project,
    mut active_composition: ProviderComposition,
    debug_failures: Option<PathBuf>,
    launch: Launch,
) -> Result<(), ChatError> {
    let Launch {
        agent: mut requested_agent,
        session: requested_session,
        domain: mut requested_domain,
        phase: mut requested_phase,
        command_map,
    } = launch;
    let debug = active_composition.diagnostic_output_enabled();
    let startup_timing = timing::TurnTiming::new(active_composition.diagnostic_output_enabled());
    let display = JsonLines::current();
    // Web runs on Unix with advisory stream locks. Windows file locks
    // would also prevent the driver's own subsequent reads and appends.
    let shared = cfg!(unix) && display.is_some();
    let _runtime_lease = project.acquire_runtime_lease(shared)?;
    let mut explicit_resume = requested_session.is_some();
    let mut destination = requested_session
        .map(StreamId::new)
        .unwrap_or_else(new_session_id);
    // Validate the destination before reading any Session-owned launch settings.
    if explicit_resume && !project.existing_session_ids()?.contains(&destination) {
        return Err(ChatError::SessionNotFound {
            session_id: destination.as_str().to_owned(),
        });
    }
    active_composition
        .mcp_runtime()
        .start_project(
            &project,
            crate::adapters::mcp::project::Startup::Chat,
            Some(&destination),
        )
        .await?;
    startup_timing.checkpoint("resume_discovery");
    let terminal_input = display.is_none() && io::stdin().is_terminal();
    let mut input_closed = false;
    let mut pending_input = None;
    let mut chat_input = None;
    let mut next_binding = None;
    'sessions: loop {
        let composition = &active_composition;
        let session_id = destination;
        let discovered_mcp = composition.mcp_runtime().current_tools();
        let mut receipts = Default::default();
        let (binding, projection) = match next_binding.take() {
            Some(binding) => (binding, None),
            None => definition::initial_binding(
                &project,
                &session_id,
                explicit_resume,
                requested_agent.take().as_deref(),
                composition,
                &discovered_mcp,
                &mut receipts,
            )?,
        };
        let research_enabled = binding.definition().research().is_some();
        startup_timing.checkpoint("resume_projection");
        if !research_enabled && (requested_domain.is_some() || requested_phase.is_some()) {
            return Err(definition::error(
                "--domain/--phase require a research-enabled Agent definition",
            ));
        }
        let mut session =
            DurableChatSession::new(project.clone(), session_id.clone(), binding, command_map)?;
        session.driver = shared.then(std::sync::OnceLock::new);
        session.new_generic_sampling = !explicit_resume && !research_enabled;
        session.projection = Arc::new(std::sync::Mutex::new(projection));
        session.receipt_cache = Arc::new(std::sync::Mutex::new(receipts));
        crate::adapters::agent_evolution::EvolutionStore::new(&session.project, &session.binding)
            .prepare(&session.binding)?;
        let (
            session_state,
            provider_session,
            mut disposition,
            compaction_validation,
            mut capacity_required,
        ) = session.start_or_resume(explicit_resume, composition, false, &discovered_mcp)?;
        startup_timing.checkpoint("resume_binding");
        let domain = requested_domain.unwrap_or_else(|| {
            session_state
                .domain_profile_selection()
                .map(|selection| selection.profile())
                .or_else(|| {
                    session
                        .binding
                        .definition()
                        .research()
                        .map(|research| research.domain())
                })
                .unwrap_or(DomainProfile::Source)
        });

        let tools = Arc::new(session.bound_tools(&discovered_mcp, composition)?);
        drop(discovered_mcp);
        tools.bind_mcp(
            &project,
            composition.mcp_runtime(),
            session.binding.definition(),
        );
        let mut context_cache = context::ChatContextCache::default();
        let initial_primary = composition.primary_provider_shared();
        let mut agent = AgentLoop::with_primary_context(
            initial_primary.as_ref(),
            tools.as_ref(),
            composition.agent_profile().primary().model().clone(),
            composition.agent_profile().primary().profile().clone(),
            provider_session.clone(),
        )?
        .with_context_budget_policy(composition.runtime().context_budget)
        .with_fragment_cache(Arc::new(LocalFragmentCache::for_project(&session.project)))
        .with_output_store(LocalArtifactStore::for_project(&session.project))
        .with_prompt_composition(definition::prompt_for_state(
            &session.project,
            &session.binding,
            &session_state,
            session_id.as_str(),
        )?);
        if research_enabled {
            agent.queue_domain_profile(domain);
        }
        agent.queue_agent_model_profile(composition.agent_profile().clone())?;
        if disposition == SessionDisposition::Resumed {
            let validation = compaction_validation.as_ref().map(|facts| facts.context());
            agent.resume_from_session(&session_state, provider_session, validation.as_ref())?;
            let current = session.refresh_context(&mut context_cache, &tools)?;
            agent.refresh_current_context(current)?;
            task_context::TaskContextRuntime::new(&session).restore_after_resume(&mut agent)?;
            startup_timing.checkpoint("resume_task_context");
            if capacity_required && agent.has_task_context() {
                capacity_required = agent.fresh_compaction_context_diagnostic()?.is_err();
            }
        }

        let binding = RequestAuditBinding::new(
            session.project.project_id().clone(),
            ProjectEventStream::Session(session_id.clone()).stream_id(),
        )?;
        let mut audit_context = RequestAuditRunContext::new(
            binding,
            composition.primary_request_adapter_version().clone(),
        );

        let theme = theme::Theme::detect();
        // Drop with this Session. Never let a child reader own the display
        // sender, which would keep the JSONL writer alive after Chat exits.
        let mut pty_display = tokio::task::JoinSet::new();
        if let Some(display) = &display {
            display.send(DisplayEvent::Session {
                session_id: session_id.as_str(),
                disposition: match disposition {
                    SessionDisposition::Started => "started",
                    SessionDisposition::Resumed => "resumed",
                },
            })?;
            if explicit_resume && chat_input.is_none() {
                let items = crate::cli_session::export_transcript(&session_state);
                display.send(DisplayEvent::ResumeHistoryStart {
                    session_id: session_id.as_str(),
                })?;
                for (index, item) in items.iter().enumerate() {
                    display.send(DisplayEvent::ResumeHistoryItem {
                        session_id: session_id.as_str(),
                        index,
                        item,
                    })?;
                }
                display.send(DisplayEvent::ResumeHistoryEnd {
                    session_id: session_id.as_str(),
                    count: items.len(),
                })?;
            }
            let tools = Arc::clone(&tools);
            let mut monitor = tools.pty_monitor();
            let display = display.clone();
            let id = session_id.clone();
            pty_display.spawn(async move {
                while let Some(views) = monitor.updates().await {
                    for view in views {
                        if display
                            .send(DisplayEvent::Pty {
                                session_id: id.as_str(),
                                active_processes: tools.has_active_processes(),
                                view: &view,
                            })
                            .is_err()
                        {
                            return;
                        }
                    }
                    // Coalesce bursts without blocking the PTY reader or
                    // waking idle terminals to check for output.
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                }
            });
        } else {
            theme.welcome();
            if research_enabled {
                console_println!(
                    "{} session `{}` with domain `{}` and phase `{}`. Enter a line, or use /paste, /image, /audio, /domain, /phase, /context, /memory, /compact, /resume, /stop, /exit or EOF. While running in a terminal, /stop or a new instruction interrupts the current Turn before further input is handled.",
                    disposition.message(),
                    session_id.as_str(),
                    domain.id(),
                    requested_phase
                        .unwrap_or_else(|| session_state.effective_research_phase())
                        .id(),
                );
            } else {
                console_println!(
                    "{} session `{}` with Agent `{}`. Enter a task, or use /agent, /agent reload, /agent use <path>, /memory, /image, /audio, /compact, /resume or /exit.",
                    disposition.message(),
                    session_id.as_str(),
                    session.binding.definition().id().as_str()
                );
            }
        }
        // Publish the first editable prompt only after the Session is ready.
        // Agent switches retain this same terminal and its restoration guard.
        if chat_input.is_none() {
            chat_input = Some(input::ChatInput::new()?);
        }
        let lines = chat_input.as_mut().expect("Chat input was initialized");
        let mut pending_domain = requested_domain.map(DomainProfileSelection::operator);
        let mut pending_phase = requested_phase.map(ResearchPhaseSelection::operator);
        let mut pending_images: Vec<vision::PendingImage> = Vec::new();
        let mut pending_audio: Vec<crate::domain::artifacts::ArtifactId> = Vec::new();
        let mut stopped_capacity = None;
        let mut recovery_state = if capacity_required {
            console_println!(
                "Restored Context exceeds available capacity. Before sending a task, use /context, /compact or /exit."
            );
            recovery::RecoveryState::ContextChangeRequired
        } else {
            recovery::RecoveryState::Ready
        };
        let mut completed_turn_boundary = true;
        let mut next_knowledge = knowledge::KnowledgeGrant::default();
        let committed_step = std::cell::RefCell::new(
            None::<(String, EventId, crate::domain::context::ProviderSessionRef)>,
        );
        let tool_output = std::cell::RefCell::new(tool_output::ToolOutput::default());
        loop {
            let composition = &active_composition;
            let recovery = match recovery_state {
                recovery::RecoveryState::Ready => None,
                recovery::RecoveryState::ResumeRequired { .. } => Some("resume"),
                recovery::RecoveryState::ContextChangeRequired => Some("context"),
            };
            lines.prompt(
                crate::terminal_console::InputMode::Task,
                recovery,
                display.is_some() && tools.has_active_processes(),
                Some(composition.mcp_runtime()),
            )?;
            let follow_up = pending_input.is_some();
            let line = if pending_input.is_some() {
                pending_input.take()
            } else if input_closed {
                None
            } else {
                tokio::select! {
                    line = lines.next_line() => match line {
                        Err(error) if error.kind() == io::ErrorKind::Interrupted => {
                            console_println!("\nInterrupted while waiting for input; Session `{}` remains active.", session_id.as_str());
                            return recovery::exit_status(recovery_state);
                        }
                        result => result?,
                    },
                    signal = tokio::signal::ctrl_c() => {
                        signal?;
                        console_println!("\nInterrupted while waiting for input; Session `{}` remains active.", session_id.as_str());
                        return recovery::exit_status(recovery_state);
                    }
                }
            };
            let Some(received) = line else {
                console_println!(
                    "EOF received; Session `{}` remains active.",
                    session_id.as_str()
                );
                return recovery::exit_status(recovery_state);
            };
            let mut input_time = received.time;
            let line = received.text;
            // The coordinator frames one instruction. Its choice never changes
            // Session settings or a later input, including after cancellation.
            let select_for_instruction =
                command_map.is_some() && display.is_some() && line == "/paste --task-selection";
            let automatic_context =
                command_map.is_none() && display.is_some() && line == "/paste --auto-context";
            let paste = line == "/paste" || select_for_instruction || automatic_context;
            if paste && recovery_state != recovery::RecoveryState::Ready {
                console_println!("Task input not accepted or saved while recovery is required.");
                continue;
            }
            let line = if paste {
                console_println!("Paste mode; finish with /end on its own line.");
                let mut pasted = Vec::new();
                let pasted = loop {
                    lines.prompt(crate::terminal_console::InputMode::Paste, None, false, None)?;
                    let next = tokio::select! {
                        line = lines.next_line() => match line {
                            Err(error) if error.kind() == io::ErrorKind::Interrupted => {
                                console_println!("\n[paste cancelled]");
                                pasted.clear();
                                break None;
                            }
                            result => result?,
                        },
                        signal = tokio::signal::ctrl_c() => {
                            signal?;
                            console_println!("\n[paste cancelled]");
                            pasted.clear();
                            break None;
                        }
                    };
                    match next {
                        Some(value) if value.text == "/end" => {
                            input_time = value.time;
                            break Some(pasted.join("\n"));
                        }
                        Some(value) => pasted.push(value.text),
                        None => {
                            console_println!(
                                "EOF received during paste; Session `{}` remains active and the incomplete paste was discarded.",
                                session_id.as_str()
                            );
                            return recovery::exit_status(recovery_state);
                        }
                    }
                };
                lines.end_paste()?;
                pasted
            } else {
                Some(line)
            };
            let Some(line) = line else {
                continue;
            };
            if line.is_empty() {
                console_println!("Empty input ignored.");
                continue;
            }
            if line == "/capabilities" || line.starts_with("/capabilities ") {
                match crate::cli_capabilities::local(&project, line["/capabilities".len()..].trim())
                {
                    Ok(view) => console_println!("{}", view),
                    Err(error) => console_eprintln!("Capability inspection failed: {}", error),
                }
                continue;
            }
            if line == "/exit" {
                console_println!(
                    "Session `{}` remains active for explicit resume.",
                    session_id.as_str()
                );
                return recovery::exit_status(recovery_state);
            }
            if line == "/session release" {
                let rejection = if recovery_state != recovery::RecoveryState::Ready {
                    Some("Session release requires resolving the stopped state first.")
                } else if !completed_turn_boundary {
                    Some("Session release requires a completed Turn; the last Turn was cancelled.")
                } else if !pending_images.is_empty() || !pending_audio.is_empty() {
                    Some(
                        "Session release requires no queued media; submit them or use /image cancel and /audio cancel.",
                    )
                } else if tools.has_active_processes() {
                    Some("Session release requires all running or stopping Jobs/PTYs to finish.")
                } else {
                    None
                };
                let (status, message) = match rejection {
                    Some(message) => ("rejected", message),
                    None => (
                        "released",
                        "Session release accepted; durable Session remains available for resume.",
                    ),
                };
                if let Some(display) = &display {
                    display.send(DisplayEvent::SessionRelease {
                        session_id: session_id.as_str(),
                        status,
                        message,
                    })?;
                } else {
                    console_println!("{message}");
                }
                if rejection.is_none() {
                    return Ok(());
                }
                continue;
            }
            if line == "/host context" || line.starts_with("/host context ") {
                // Rejecting a replacement must not leave its predecessor queued.
                next_knowledge = knowledge::KnowledgeGrant::default();
                #[derive(serde::Deserialize)]
                #[serde(deny_unknown_fields)]
                struct HostContextInput {
                    text: String,
                    #[serde(default)]
                    knowledge: knowledge::KnowledgeGrant,
                }
                let input = line
                    .strip_prefix("/host context ")
                    .and_then(|value| serde_json::from_str::<HostContextInput>(value).ok())
                    .filter(|value| {
                        !value.text.trim().is_empty() && value.knowledge.valid(session.isolation())
                    });
                let (status, message, revision) = if recovery_state
                    != recovery::RecoveryState::Ready
                {
                    (
                        "rejected",
                        "Host context requires resolving the stopped state first.",
                        None,
                    )
                } else if let Some(input) = input {
                    let revision = blake3::hash(input.text.as_bytes()).to_hex().to_string();
                    let result = session.with_projection(|projection, store, stream_id| {
                        if projection
                            .state()
                            .host_context()
                            .is_some_and(|(_, text)| text == input.text)
                        {
                            return Ok(Ok(None));
                        }
                        if !completed_turn_boundary {
                            return Ok(Err("Host context changes require a completed Turn."));
                        }
                        let sequence = store.next_sequence()?;
                        let event = SessionEvent::HostContextApplied { text: input.text }
                            .into_envelope(
                                event_id(
                                    session.project.project_id(),
                                    &session_id,
                                    sequence.get(),
                                    "host-context",
                                ),
                                stream_id,
                                sequence,
                                occurred_at(),
                            )?;
                        projection
                            .append(store, event)
                            .map_err(ChatError::from_session_append)?;
                        Ok(Ok(Some(projection.state().clone())))
                    })?;
                    match result {
                        Ok(state) => {
                            next_knowledge = input.knowledge;
                            if let Some(state) = state {
                                agent.queue_prompt_composition(definition::prompt_for_state(
                                    &session.project,
                                    &session.binding,
                                    &state,
                                    session_id.as_str(),
                                )?);
                            }
                            (
                                "applied",
                                "Host guidance applied. Knowledge is scoped to the next input.",
                                Some(revision),
                            )
                        }
                        Err(message) => ("rejected", message, None),
                    }
                } else {
                    (
                        "rejected",
                        "Host context requires non-empty text and valid bounded knowledge entries.",
                        None,
                    )
                };
                if let Some(display) = &display {
                    display.send(DisplayEvent::HostContext {
                        session_id: session_id.as_str(),
                        status,
                        message,
                        revision: revision.as_deref(),
                    })?;
                } else {
                    console_println!("{message}");
                }
                continue;
            }
            if line == "/model reload" || line.starts_with("/model reload ") {
                let path = line
                    .strip_prefix("/model reload ")
                    .map(str::trim)
                    .unwrap_or("");
                let candidate = if path.is_empty() {
                    Err("Usage: /model reload <config path>".to_owned())
                } else if recovery_state != recovery::RecoveryState::Ready {
                    Err(
                        "Model reload requires a completed Turn; resolve the stopped state first."
                            .to_owned(),
                    )
                } else if !completed_turn_boundary {
                    Err(
                        "Model reload requires a completed Turn; the last Turn was cancelled."
                            .to_owned(),
                    )
                } else if !pending_images.is_empty() || !pending_audio.is_empty() {
                    Err(
                        "Model reload requires no queued media; submit them or use /image cancel and /audio cancel."
                            .to_owned(),
                    )
                } else if let Err(error) = agent.history().ensure_all_tool_calls_paired() {
                    Err(error.to_string())
                } else {
                    ProviderComposition::load_config(path)
                        .map_err(|error| error.to_string())
                        .and_then(|config| {
                            if !composition.model_reload_compatible(&config) {
                                return Err("Model reload cannot change context budget or prompt/Agent paths.".to_owned());
                            }
                            let channels=config.channels();
                            ProviderComposition::compose_for_project(
                                config,
                                Arc::new(crate::adapters::credentials::ProcessEnvironmentCredentialSource),
                                project.clone(),
                                debug_failures.clone(),
                                debug,
                            ).map(|candidate|(candidate,channels)).map_err(|error| error.to_string())
                        })
                };
                let candidate = match candidate {
                    Ok((candidate, channels)) => {
                        let preparation = async {
                            let discovered = if composition.mcp_changed(&candidate) {
                                candidate
                                    .mcp_runtime()
                                    .start_project(
                                        &project,
                                        crate::adapters::mcp::project::Startup::Verify,
                                        Some(&session_id),
                                    )
                                    .await
                                    .map_err(|error| error.to_string())?;
                                candidate.mcp_runtime().current_tools()
                            } else {
                                composition.mcp_runtime().current_tools()
                            };
                            let candidate_tools = session
                                .bound_tools(&discovered, &candidate)
                                .map_err(|error| error.to_string())?;
                            // Model preflight resolves the scoped runtime tools.
                            // Only remote bindings also require hidden names to survive.
                            tools
                                .validate_mcp_replacement(&candidate_tools)
                                .map_err(|error| error.to_string())?;
                            Ok::<_, String>(candidate_tools)
                        }
                        .await;
                        match preparation {
                            Ok(candidate_tools) => session
                                .replace_provider_session(&agent, &candidate, &candidate_tools)?
                                .map(|replacement| {
                                    (candidate, candidate_tools, replacement, channels)
                                }),
                            Err(error) => Err(error),
                        }
                    }
                    Err(error) => Err(error),
                };
                let (status, message) = match candidate {
                    Ok((candidate, candidate_tools, replacement, channels)) => {
                        tools.set_window_policy(candidate_tools.window_policy());
                        agent.replace_primary_provider(
                            candidate.primary_provider_shared(),
                            candidate.agent_profile().clone(),
                            replacement.provider,
                        );
                        audit_context = RequestAuditRunContext::new(
                            RequestAuditBinding::new(
                                session.project.project_id().clone(),
                                ProjectEventStream::Session(session_id.clone()).stream_id(),
                            )?,
                            candidate.primary_request_adapter_version().clone(),
                        );
                        tools.replace_mcp_from(&candidate_tools);
                        tools.replace_media_from(&candidate_tools);
                        agent.queue_prompt_composition(replacement.prompt);
                        active_composition.install_model_composition(candidate);
                        crate::cli_capabilities::reconfigure(channels);
                        tools.bind_mcp(
                            &project,
                            active_composition.mcp_runtime(),
                            session.binding.definition(),
                        );
                        (
                            "applied",
                            "Model and runtime configuration applied; ProviderSession replaced.",
                        )
                    }
                    Err(error) => {
                        report_model_reload(
                            display.as_ref(),
                            &session,
                            composition,
                            &tools,
                            "rejected",
                            &error,
                        )?;
                        continue;
                    }
                };
                report_model_reload(
                    display.as_ref(),
                    &session,
                    &active_composition,
                    &tools,
                    status,
                    message,
                )?;
                continue;
            }
            if recovery_state != recovery::RecoveryState::Ready
                && line != "/context"
                && line != "/resume"
                && !(recovery_state == recovery::RecoveryState::ContextChangeRequired
                    && line == "/compact")
            {
                match recovery_state {
                    recovery::RecoveryState::ResumeRequired { .. } => console_println!(
                        "Task input not accepted or saved: use /resume first, or /context /exit. No old input or Tool will be retried."
                    ),
                    recovery::RecoveryState::ContextChangeRequired => console_println!(
                        "Task input not accepted or saved: use /context, /compact or /exit. No old input or Tool will be retried."
                    ),
                    recovery::RecoveryState::Ready => unreachable!(),
                }
                continue;
            }
            if line == "/stop" {
                console_println!(
                    "No Turn is running. Background Jobs/PTYs, if any, are not stopped by /stop."
                );
                continue;
            }
            if line == "/context" {
                if !matches!(
                    recovery_state,
                    recovery::RecoveryState::ResumeRequired { .. }
                ) {
                    let current = session.refresh_context(&mut context_cache, &tools)?;
                    agent.refresh_current_context(current)?;
                    match agent.fresh_compaction_context_diagnostic()? {
                        Ok(plan) => {
                            let delivery = agent.delivery_input_estimate()?;
                            let pressure = compaction::ContextPressure::from_plan(&plan, delivery);
                            let report = if recovery_state == recovery::RecoveryState::Ready {
                                pressure.message()
                            } else {
                                pressure.estimate()
                            };
                            console_println!("[current refreshed candidate] {report}");
                            let reading =
                                crate::app::agent_loop::ContextReading::plan(&plan, delivery);
                            capacity::emit(
                                session.session_id.as_str(),
                                "refreshed",
                                Some(&reading),
                            )?;
                        }
                        Err((error, breakdown)) => {
                            let budget = agent.context_budget()?;
                            console_println!(
                                "[current refreshed candidate] {error}; window={}, output reserve={}, tool-loop reserve={}, full input budget B={}. Committed delivery estimate={} (includes retained reasoning/opaque when present and overlaps the logical candidate; do not add them). Image token cost is unknown. The last successful plan below is not the current failure.",
                                budget.context_window_tokens(),
                                budget.reserved_output_tokens(),
                                budget.reserved_tool_loop_tokens(),
                                budget.input_token_limit(),
                                agent.delivery_input_estimate()?.map_or_else(
                                    || "unavailable".to_owned(),
                                    |value| value.to_string()
                                )
                            );
                            if let Some(detail) = breakdown {
                                capacity::show_components("current candidate", detail);
                                let reading = crate::app::agent_loop::ContextReading::rejected(
                                    budget,
                                    detail,
                                    &error.into(),
                                );
                                capacity::emit(
                                    session.session_id.as_str(),
                                    "refreshed",
                                    reading.as_ref(),
                                )?;
                            } else {
                                console_println!(
                                    "[current candidate components] unavailable for this failure."
                                );
                            }
                        }
                    }
                }
                if let Some(report) = stopped_capacity {
                    capacity::show_stopped(report);
                } else if recovery_state != recovery::RecoveryState::Ready {
                    console_println!(
                        "[original stopped candidate] breakdown unavailable; it was not recorded."
                    );
                }
                match agent.last_successful_context() {
                    Some(context) => {
                        console_println!(
                            "[last successful plan] {}",
                            compaction::ContextPressure::from_plan(
                                context.plan(),
                                Some(context.delivery_tokens)
                            )
                            .estimate()
                        )
                    }
                    None => console_println!(
                        "No successful model plan is available; Provider usage is not inferred."
                    ),
                }
                match recovery_state {
                    recovery::RecoveryState::Ready => {}
                    recovery::RecoveryState::ContextChangeRequired => console_println!(
                        "Use /compact or reopen with a supported larger context window."
                    ),
                    recovery::RecoveryState::ResumeRequired { .. } => {
                        console_println!("Use /resume to rebuild the ProviderSession.")
                    }
                }
                continue;
            }
            if line == "/agent" {
                console_println!(
                    "{}",
                    serde_json::json!({
                        "agent_id": session.binding.definition().id(),
                        "definition_digest": session.binding.definition().digest(),
                        "source": session.binding.source_locator(),
                        "memory": session.binding.definition().context().memory(),
                        "research_enabled": research_enabled,
                        "session_id": session_id.as_str(),
                        "session_release": true,
                        "host_context": true,
                        "shared_knowledge": true,
                        "map_task_selection": command_map.is_some(),
                        "auto_context": command_map.is_none(),
                        "map_isolation": session.isolation(),
                    })
                );
                continue;
            }
            if line == "/memory" {
                console_println!(
                    "{}",
                    memory::status(
                        &session.project,
                        &session.binding,
                        &tools,
                        agent.last_context_plan()
                    )?
                );
                continue;
            }
            if line == "/resume" {
                let recovery::RecoveryState::ResumeRequired { capacity } = recovery_state else {
                    console_println!(
                        "No stopped Turn needs recovery; no ProviderSession was replaced."
                    );
                    continue;
                };
                session.new_generic_sampling = false;
                let (state, provider_session, resumed, validation, mut capacity_required) = session
                    .start_or_resume(
                        true,
                        composition,
                        false,
                        &composition.mcp_runtime().current_tools(),
                    )?;
                let validation = validation.as_ref().map(|facts| facts.context());
                agent.resume_from_session(&state, provider_session, validation.as_ref())?;
                let current = session.refresh_context(&mut context_cache, &tools)?;
                agent.refresh_current_context(current)?;
                task_context::TaskContextRuntime::new(&session).restore_after_resume(&mut agent)?;
                let delivery_stop =
                    stopped_capacity.is_some_and(|report| report.stage == "delivery");
                if delivery_stop || (capacity_required && agent.has_task_context()) {
                    let fresh = agent.fresh_compaction_context_diagnostic()?;
                    capacity_required = fresh.is_err();
                    let reading = match fresh {
                        Ok(plan) => Some(crate::app::agent_loop::ContextReading::plan(&plan, None)),
                        Err((error, Some(detail))) => {
                            crate::app::agent_loop::ContextReading::rejected(
                                agent.context_budget()?,
                                detail,
                                &error.into(),
                            )
                        }
                        Err((_, None)) => None,
                    };
                    if let Some(reading) = reading {
                        capacity::emit(session.session_id.as_str(), "refreshed", Some(&reading))?;
                    }
                }
                disposition = resumed;
                recovery_state = if capacity || capacity_required {
                    recovery::RecoveryState::ContextChangeRequired
                } else {
                    recovery::RecoveryState::Ready
                };
                completed_turn_boundary = true;
                if recovery_state == recovery::RecoveryState::ContextChangeRequired {
                    console_println!(
                        "ProviderSession rebuilt after source validation. Context exceeds available capacity; use /context, /compact or /exit. No request sent or Tool retried."
                    );
                } else {
                    console_println!(
                        "ProviderSession rebuilt from durable History; volatile reasoning cleared by explicit /resume. No request sent or Tool retried. Enter a new instruction or /compact."
                    );
                }
                continue;
            }
            if line == "/agent reload"
                || line.starts_with("/agent reload ")
                || line.starts_with("/agent use ")
            {
                if !pending_images.is_empty() || !pending_audio.is_empty() {
                    console_println!(
                        "Agent changes require no queued media; submit them or use /image cancel and /audio cancel."
                    );
                    continue;
                }
                if tools.has_active_processes() {
                    console_println!(
                        "Agent changes require all running or stopping Jobs/PTYs to finish. Their existing controls remain available."
                    );
                    continue;
                }
                if let Err(error) = agent.history().ensure_all_tool_calls_paired() {
                    console_println!("Agent change rejected: {error}");
                    continue;
                }
                session.validate_stopped_runtime(&agent)?;
                if let Some(path) = line.strip_prefix("/agent use ") {
                    let path = path.trim();
                    if path.is_empty() {
                        console_println!("Usage: /agent use <path>");
                        continue;
                    }
                    let next_id = new_session_id();
                    let next_mcp = match composition
                        .mcp_runtime()
                        .prepare_session(
                            &project,
                            crate::adapters::mcp::project::Startup::Chat,
                            Some(&next_id),
                        )
                        .await
                    {
                        Ok(mcp) => mcp,
                        Err(error) => {
                            console_println!("Agent change rejected: {error}");
                            continue;
                        }
                    };
                    let discovered_mcp = next_mcp.tools();
                    let catalog = crate::adapters::tools::ToolRegistry::for_project_with_mcp(
                        session.project.root(),
                        &discovered_mcp,
                    )?
                    .with_project(&session.project);
                    let candidate = match crate::cli_agent::select_binding(
                        Some(Path::new(path)),
                        composition,
                        &catalog,
                    ) {
                        Ok(candidate) => candidate,
                        Err(error) => {
                            console_println!("Agent change rejected: {error}");
                            continue;
                        }
                    };
                    let preview = DurableChatSession::new(
                        session.project.clone(),
                        next_id.clone(),
                        candidate.clone(),
                        command_map,
                    )?;
                    if let Err(error) = preview.preflight_binding(
                        &SessionState::default(),
                        composition,
                        &discovered_mcp,
                    ) {
                        console_println!("Agent change rejected: {error}");
                        continue;
                    }
                    console_println!(
                        "Session `{}` remains available for Resume; opening a new Session with Agent `{}`.",
                        session_id.as_str(),
                        candidate.definition().id().as_str()
                    );
                    *composition.mcp_runtime().session() = next_mcp;
                    destination = next_id;
                    explicit_resume = false;
                    next_binding = Some(candidate);
                    requested_domain = None;
                    requested_phase = None;
                    pty_display.shutdown().await;
                    continue 'sessions;
                }
                let discovered_mcp = composition.mcp_runtime().current_tools();
                let path = line.strip_prefix("/agent reload ").map(str::trim);
                let catalog = crate::adapters::tools::ToolRegistry::for_project_with_mcp(
                    session.project.root(),
                    &discovered_mcp,
                )?
                .with_project(&session.project);
                let candidate = match definition::reload_candidate(
                    &session.binding,
                    path.map(Path::new),
                    composition,
                    &catalog,
                ) {
                    Ok(candidate) => candidate,
                    Err(error) => {
                        console_println!("Agent reload rejected: {error}");
                        continue;
                    }
                };
                let candidate = match crate::adapters::agent_evolution::EvolutionStore::new(
                    &session.project,
                    &candidate,
                )
                .select(candidate)
                {
                    Ok(candidate) => candidate,
                    Err(crate::adapters::agent_evolution::EvolutionError::Rejected(message)) => {
                        console_println!("Agent reload rejected: {message}");
                        continue;
                    }
                    Err(error) => return Err(error.into()),
                };
                let candidate_session = DurableChatSession::new(
                    session.project.clone(),
                    session_id.clone(),
                    candidate,
                    command_map,
                )?;
                let state = candidate_session.durable_state()?;
                if let Err(error) =
                    candidate_session.preflight_binding(&state, composition, &discovered_mcp)
                {
                    console_println!("Agent reload rejected: {error}");
                    continue;
                }
                let (state, provider_session, resumed, facts, capacity_required) =
                    candidate_session.start_or_resume(true, composition, true, &discovered_mcp)?;
                if capacity_required {
                    return Err(ChatError::CompactionNotUseful);
                }
                let validation = facts.as_ref().map(|facts| facts.context());
                agent.queue_prompt_composition(definition::prompt_for_state(
                    &session.project,
                    &candidate_session.binding,
                    &state,
                    session_id.as_str(),
                )?);
                agent.resume_from_session(&state, provider_session, validation.as_ref())?;
                session.set_binding(candidate_session.binding)?;
                tools.bind_mcp(
                    &project,
                    composition.mcp_runtime(),
                    session.binding.definition(),
                );
                disposition = resumed;
                context_cache = context::ChatContextCache::default();
                console_println!(
                    "Agent `{}` reloaded at definition `{}`; ProviderSession rebuilt. No model request or Tool execution was started. Enter a new instruction.",
                    session.binding.definition().id().as_str(),
                    session.binding.definition().digest().as_str()
                );
                continue;
            }
            if line == "/rsi reconcile" {
                if session.binding.definition().rsi().is_none() {
                    console_println!("RSI is not enabled for this Agent.");
                    continue;
                }
                if tools.has_active_processes()
                    || !pending_images.is_empty()
                    || !pending_audio.is_empty()
                {
                    console_println!(
                        "RSI reconciliation requires an idle boundary with no queued media."
                    );
                    continue;
                }
                agent
                    .history()
                    .ensure_all_tool_calls_paired()
                    .map_err(crate::domain::session::SessionError::from)?;
                session.validate_stopped_runtime(&agent)?;
                match crate::adapters::agent_evolution::EvolutionStore::new(
                    &session.project,
                    &session.binding,
                )
                .reconcile(&session.binding)
                {
                    Ok(()) => console_println!(
                        "RSI publication pointer agrees with this durable binding; no request, execution or Provider reset occurred."
                    ),
                    Err(crate::adapters::agent_evolution::EvolutionError::Rejected(message)) => {
                        console_println!("RSI reconciliation rejected: {message}")
                    }
                    Err(error) => return Err(error.into()),
                }
                continue;
            }
            if line == "/agent use" {
                console_println!("Usage: /agent use <path>");
                continue;
            }
            if line == "/image cancel" {
                let count = pending_images.len();
                pending_images.clear();
                console_println!(
                    "{}",
                    if count == 0 {
                        "No image is queued."
                    } else {
                        "Queued images detached; their durable Artifacts remain available."
                    }
                );
                continue;
            }
            if line == "/audio cancel" {
                let count = pending_audio.len();
                pending_audio.clear();
                console_println!(
                    "{}",
                    if count == 0 {
                        "No audio is queued."
                    } else {
                        "Queued audio detached; its durable Artifacts remain available."
                    }
                );
                continue;
            }
            if line == "/compact" {
                if !pending_audio.is_empty() {
                    console_println!(
                        "Compaction is unavailable while audio is queued; submit it or use /audio cancel."
                    );
                    continue;
                }
                if let Some(image) = pending_images.first() {
                    console_println!(
                        "Compaction is unavailable while {} image(s), starting with `{}`, are queued; submit their Turn first.",
                        pending_images.len(),
                        image.delivery_artifact_id()
                    );
                    continue;
                }
                let current = session.refresh_context(&mut context_cache, &tools)?;
                agent.refresh_current_context(current)?;
                if !agent.has_task_context() {
                    task_context::TaskContextRuntime::new(&session)
                        .restore_after_resume(&mut agent)?;
                }
                // The completed-Turn handoff may already have summarized this
                // exact history while the manual command was waiting. An
                // intervening reload or recovery invalidates that shortcut.
                if recovery_state == recovery::RecoveryState::Ready
                    && session.with_projection(|projection, _, _| {
                        let state = projection.state();
                        let next = state.next_event_sequence()?.get();
                        Ok(state.latest_compaction().is_some_and(|last| {
                            // The CompactionCreated event immediately follows
                            // its source. Require it to be the latest event.
                            last.source_event_sequence().get() + 2 == next
                        }))
                    })?
                    && let Some(plan) = agent.fresh_compaction_context_probe()?
                    && !compaction::ContextPressure::from_plan(&plan, None).should_remind()
                {
                    console_println!(
                        "History already compacted. Current Context is below the pressure threshold. No model request was sent."
                    );
                    capacity::emit(
                        session.session_id.as_str(),
                        "refreshed",
                        Some(&crate::app::agent_loop::ContextReading::plan(&plan, None)),
                    )?;
                    continue;
                }
                let cancellation = AgentCancellation::new();
                let budget =
                    ModelRequestBudget::new(composition.runtime().model_request_limit_per_turn);
                lines.processing(false)?;
                let result = input::interruptible(
                    session.compact(
                        &mut agent,
                        composition
                            .agent_profile()
                            .primary()
                            .capabilities()
                            .context_window,
                        compaction::CompactionRequestContext {
                            composition,
                            budget: &budget,
                            cancellation: cancellation.clone(),
                            audit: &audit_context,
                        },
                    ),
                    &cancellation,
                    lines,
                    terminal_input,
                    &mut input_closed,
                    &mut pending_input,
                )
                .await?;
                match result {
                    Ok(summary) => {
                        console_println!("{}", summary.message());
                        if recovery_state == recovery::RecoveryState::ContextChangeRequired {
                            // Detaching the stopped input moves the latest Tool
                            // batch from Turn updates into resumed task History.
                            task_context::TaskContextRuntime::new(&session)
                                .restore_after_resume(&mut agent)?;
                            if agent.fresh_compaction_context_probe()?.is_some() {
                                recovery_state = recovery::RecoveryState::Ready;
                                console_println!(
                                    "Context is locally admissible; enter a new instruction when ready."
                                );
                            }
                        }
                    }
                    Err(ChatError::CompactionNotUseful)
                        if recovery_state == recovery::RecoveryState::ContextChangeRequired =>
                    {
                        console_println!(
                            "Compaction could not find a smaller admissible Context. The current configuration cannot resume normal sending; retain the Session or explicitly choose a suitable larger-window configuration before --resume."
                        )
                    }
                    Err(error) if compaction::explicitly_deferred(&error) => console_println!(
                        "Compaction deferred: {error}; original Context and Provider delivery retained."
                    ),
                    Err(error) => return Err(error),
                }
                continue;
            }
            if line == "/image" {
                console_println!("Usage: /image <path>");
                continue;
            }
            if line == "/audio" {
                console_println!("Usage: /audio <path>");
                continue;
            }
            if let Some(path) = line.strip_prefix("/audio ") {
                if !composition.has_audio_transcription() {
                    console_println!("Audio rejected: no transcription Provider is configured.");
                    continue;
                }
                match audio::ingest_audio(&session, path).await {
                    Ok(artifact_id) => {
                        console_println!(
                            "Queued audio `{}` for Session `{}` and the next Turn.",
                            artifact_id,
                            session_id.as_str()
                        );
                        pending_audio.push(artifact_id);
                    }
                    Err(error) => console_println!("Audio rejected: {error}"),
                }
                continue;
            }
            if let Some(path) = line.strip_prefix("/image ") {
                match vision::ingest_image(&session, &tools, composition, path).await {
                    Ok(image) => {
                        match image.target_snapshot_id() {
                            Some(target) => console_println!(
                                "Queued image `{}` for TargetSnapshot `{}` and the next Turn.",
                                image.delivery_artifact_id(),
                                target
                            ),
                            None => console_println!(
                                "Queued image `{}` for Session `{}` and the next Turn.",
                                image.delivery_artifact_id(),
                                session_id.as_str()
                            ),
                        }
                        pending_images.push(image);
                    }
                    Err(error) => console_println!("Image rejected: {error}"),
                }
                continue;
            }
            if let Some(value) = line.strip_prefix("/phase ") {
                if !research_enabled {
                    console_println!("This Agent has no ResearchPhase.");
                    continue;
                }
                let phase = parse_phase(value)?;
                pending_phase = Some(ResearchPhaseSelection::operator(phase));
                console_println!("Queued phase `{}` for the next Turn.", phase.id());
                continue;
            }
            if let Some(value) = line.strip_prefix("/domain ") {
                if !research_enabled {
                    console_println!("This Agent has no Research DomainProfile.");
                    continue;
                }
                let selected_domain = parse_domain(value)?;
                pending_domain = Some(DomainProfileSelection::operator(selected_domain));
                console_println!(
                    "Queued domain `{}` for the next Turn.",
                    selected_domain.id()
                );
                continue;
            }

            // Show local preparation immediately; a follow-up is only accepted
            // after its current sources and durable Session have been checked.
            // Consume once, even if media preparation or selection is cancelled.
            let grant = std::mem::take(&mut next_knowledge);
            completed_turn_boundary = false;
            lines.prompt(
                crate::terminal_console::InputMode::Processing,
                None,
                false,
                None,
            )?;
            let timing = timing::TurnTiming::new(composition.diagnostic_output_enabled());
            if research_enabled {
                let (domain, phase) = session.prepare_research_for_turn(
                    disposition,
                    pending_domain.take(),
                    pending_phase.take(),
                )?;
                agent.queue_domain_profile(domain);
                agent.queue_research_phase(phase);
            }
            timing.checkpoint("research_selection");

            // Prompt/core filesystem failures occur before a possible scoped
            // Vision request as well as before the Primary Provider request.
            let current = session.refresh_context(&mut context_cache, &tools)?;
            agent.refresh_current_context(current)?;
            timing.checkpoint("context_refresh");
            lines.processing(follow_up)?;
            let cancellation = AgentCancellation::new();
            let request_budget = Arc::new(ModelRequestBudget::new(
                composition.runtime().model_request_limit_per_turn,
            ));
            let mut initial_images = if pending_images.is_empty() {
                Vec::new()
            } else {
                let images = std::mem::take(&mut pending_images);
                let preparation = vision::prepare_primary_contexts(
                    &session,
                    composition,
                    images,
                    &line,
                    cancellation.clone(),
                    Arc::clone(&request_budget),
                );
                let prepared = input::interruptible(
                    preparation,
                    &cancellation,
                    lines,
                    terminal_input,
                    &mut input_closed,
                    &mut pending_input,
                )
                .await?;
                if cancellation.is_cancelled() {
                    match prepared {
                        Ok(_) | Err(ChatError::VisionCancelled) => {
                            if let Some(display) = &display {
                                display.send(DisplayEvent::Turn { state: "cancelled" })?;
                            }
                            console_println!(
                                "\n[vision request cancelled; no Primary request was started]"
                            );
                            continue;
                        }
                        Err(error) => {
                            input::reject_pending(&mut pending_input);
                            return Err(error);
                        }
                    }
                }
                match prepared {
                    Ok(prepared) => prepared,
                    Err(error) => {
                        let error = vision::follow_up_error(error);
                        if agent.permits_explicit_recovery(&error) {
                            session.validate_stopped_runtime(&agent)?;
                            stopped_capacity = None;
                            recovery_state = recovery::report_stop(&error, &request_budget);
                            input::reject_pending(&mut pending_input);
                            console_println!(
                                "Initial images/task were not submitted to Primary; reattach each image explicitly after /resume if needed."
                            );
                            continue;
                        }
                        return Err(ChatError::Agent(error));
                    }
                }
            };
            let primary = composition.agent_profile().primary();
            for artifact_id in std::mem::take(&mut pending_audio) {
                initial_images.push(crate::app::agent_loop::InitialImagePrimaryContext::audio(
                    artifact_id,
                    primary.profile().clone(),
                    primary.capabilities().semantic_hash(),
                )?);
            }
            timing.checkpoint("initial_sources_ready");
            let signal_cancellation = cancellation.clone();
            let answer_started = Cell::new(false);
            let end_answer = || {
                if answer_started.replace(false) {
                    console_println!();
                }
            };
            let mut text_delta = |text: &str| {
                timing.observe_text(text);
                if let Some(display) = &display {
                    return display
                        .send(DisplayEvent::AssistantDelta { text })
                        .map_err(|error| AgentLoopError::TextDeltaOutput {
                            message: error.to_string(),
                        });
                }
                if !answer_started.get() && !text.is_empty() {
                    console_print!("{}", theme.answer_prefix());
                    answer_started.set(true);
                }
                write!(crate::terminal_console::stdout(), "{text}")
                    .and_then(|_| crate::terminal_console::stdout().flush())
                    .map_err(|error| AgentLoopError::TextDeltaOutput {
                        message: error.to_string(),
                    })
            };
            let accepted_attempt = std::cell::RefCell::new(None);
            let mut record_attempt = |attempt: RequestAuditAttempt| {
                // Sampling boundaries affect only presentation, never History bytes.
                end_answer();
                let step_id = attempt.sampling_step_id().map(str::to_owned);
                session
                    .record_request_audit_manifest(attempt, None)
                    .map(|manifest| {
                        accepted_attempt.replace(Some((step_id, manifest)));
                        timing.checkpoint("primary_request_ready");
                    })
                    .map_err(ChatError::into_request_audit_agent_loop_error)
            };
            let mut tool_start = |plan: &crate::domain::tools::ToolExecutionPlan| {
                end_answer();
                tool_output.borrow_mut().started(plan);
            };
            let mut durability = |checkpoint: ChatDurabilityCheckpoint<'_>| match checkpoint {
                ChatDurabilityCheckpoint::HostedImage { item, artifact_id } => {
                    let audit = accepted_attempt.borrow();
                    let (_, audit) = audit
                        .as_ref()
                        .expect("a completed sample has an actual audit");
                    *artifact_id = Some(
                        session
                            .publish_hosted_image(item, audit.audit_event_id())
                            .map_err(ChatError::into_history_checkpoint_agent_loop_error)?,
                    );
                    Ok(())
                }
                ChatDurabilityCheckpoint::Usage {
                    provider_session,
                    usage,
                } => {
                    end_answer();
                    let audit = accepted_attempt.borrow();
                    let (_, audit) = audit
                        .as_ref()
                        .expect("a completed audited sample has an actual attempt");
                    session
                        .record_model_usage(audit.audit_event_id(), provider_session, usage)
                        .map_err(|error| AgentLoopError::ModelUsageCommit {
                            message: error.to_string(),
                        })
                }
                ChatDurabilityCheckpoint::ModelSampleRejected {
                    diagnostic,
                    corrections_used,
                    sampling_step_id,
                } => {
                    end_answer();
                    session
                        .record_model_rejection(*diagnostic, corrections_used, sampling_step_id)
                        .map_err(|error| AgentLoopError::ModelRejectionCommit {
                            message: error.to_string(),
                        })?;
                    let limit = crate::domain::model::MAX_TOOL_ARGUMENT_CORRECTIONS_PER_CHAIN;
                    console_eprintln!(
                        "\n[model sample rejected] {diagnostic}; streamed prose was not committed and no Tool from this sample ran."
                    );
                    if corrections_used < limit {
                        console_eprintln!(
                            "[argument correction {}/{limit}] Regenerating the failed sample if budget permits; completed tools will not be replayed.",
                            corrections_used + 1
                        );
                    } else {
                        console_eprintln!(
                            "[argument corrections exhausted] Returning control without another request."
                        );
                    }
                    Ok(())
                }
                ChatDurabilityCheckpoint::ArgumentCorrectionReset => session
                    .record_correction_reset()
                    .map_err(|error| AgentLoopError::ModelRejectionCommit {
                        message: error.to_string(),
                    }),
                ChatDurabilityCheckpoint::Subcommand(checkpoint) => {
                    let at = session
                        .record_subcommand(checkpoint)
                        .map_err(ChatError::into_execution_receipt_agent_loop_error)?;
                    tool_output.borrow_mut().checkpointed(checkpoint, &at);
                    Ok(())
                }
                ChatDurabilityCheckpoint::History(items) => session
                    .record_history(items)
                    .and_then(|()| {
                        session.present_history_media(
                            display.as_ref(),
                            items,
                            crate::domain::model::MessageRole::User,
                        )
                    })
                    .map_err(ChatError::into_history_checkpoint_agent_loop_error),
                ChatDurabilityCheckpoint::OperatorInputAccepted { items, provenance } => session
                    .record_operator_input(items, provenance, &input_time)
                    .map_err(ChatError::into_history_checkpoint_agent_loop_error),
                ChatDurabilityCheckpoint::OperatorTurnCompleted => {
                    let audit = accepted_attempt.borrow();
                    let (_, audit) = audit
                        .as_ref()
                        .expect("a completed sample has an actual audit");
                    session
                        .record_operator_completed(audit.audit_event_id())
                        .map_err(ChatError::into_history_checkpoint_agent_loop_error)
                }
                ChatDurabilityCheckpoint::ModelDeliveryCommitted {
                    reading,
                    step_id,
                    previous_step_id,
                    provider_session,
                    server_output_items,
                } => {
                    use crate::domain::request_audit::RequestAuditDeliveryMode;
                    let audit = accepted_attempt.borrow();
                    let (audited_step, manifest) = audit
                        .as_ref()
                        .expect("a completed sample has an actual audit");
                    if audited_step.as_deref() != Some(step_id)
                        || manifest.provider_session() != Some(provider_session)
                    {
                        return Err(AgentLoopError::HistoryCheckpointCommit { message: "accepted sample does not match its actual audited Step and ProviderSession".to_owned() });
                    }
                    let previous = match manifest.delivery().mode() {
                        RequestAuditDeliveryMode::Full => None,
                        RequestAuditDeliveryMode::Incremental => {
                            let committed = committed_step.borrow();
                            let (step, id, session) = committed.as_ref().ok_or_else(|| {
                                AgentLoopError::HistoryCheckpointCommit {
                                    message: "incremental sample has no durable accepted baseline"
                                        .to_owned(),
                                }
                            })?;
                            if Some(step.as_str()) != previous_step_id
                                || session != provider_session
                            {
                                return Err(AgentLoopError::HistoryCheckpointCommit { message: "incremental sample does not match its actual committed baseline".to_owned() });
                            }
                            Some(id.clone())
                        }
                    };
                    session
                        .record_model_delivery(
                            manifest.audit_event_id(),
                            previous,
                            step_id,
                            server_output_items,
                        )
                        .map_err(ChatError::into_history_checkpoint_agent_loop_error)?;
                    session
                        .present_history_media(
                            display.as_ref(),
                            server_output_items,
                            crate::domain::model::MessageRole::Assistant,
                        )
                        .map_err(ChatError::into_history_checkpoint_agent_loop_error)?;
                    committed_step.replace(Some((
                        step_id.to_owned(),
                        manifest.audit_event_id().clone(),
                        provider_session.clone(),
                    )));
                    capacity::emit(session.session_id.as_str(), "accepted", Some(&reading))
                        .map_err(ChatError::from)
                        .map_err(ChatError::into_history_checkpoint_agent_loop_error)?;
                    Ok(())
                }
                ChatDurabilityCheckpoint::ExecutionReceipt(outcome) => {
                    let disposition = session
                        .record_execution(outcome)
                        .inspect_err(|_| {
                            if crate::cli_session::commands::is_command(outcome.result.tool_name.as_str()) {
                                console_eprintln!("Command receipt save failed. Direct process result unconfirmed in history. No automatic replay.");
                                if let Err(error) = crate::adapters::capabilities::commands::record(
                                    &session.project, session.session_id.as_str(), outcome.receipt.execution_id.as_str(),
                                    &outcome.result.call_id, &occurred_at(), &outcome.receipt.plan_fingerprint, None,
                                ) {
                                    console_eprintln!("Receipt failure observation was not saved: {error}");
                                }
                            }
                        })
                        .map_err(ChatError::into_execution_receipt_agent_loop_error)?;
                    tool_output.borrow_mut().recorded(outcome, disposition);
                    session
                        .present_tool_media(display.as_ref(), outcome)
                        .map_err(ChatError::into_execution_receipt_agent_loop_error)?;
                    Ok(())
                }
            };
            let follow_up_session = &session;
            let follow_up_composition = composition;
            let follow_up_task = line.clone();
            let follow_up_cancellation = cancellation.clone();
            let follow_up_budget = Arc::clone(&request_budget);
            let mut follow_up = move |selection| -> ViewImageFollowUpFuture<'_> {
                let task = follow_up_task.clone();
                let cancellation = follow_up_cancellation.clone();
                let request_budget = Arc::clone(&follow_up_budget);
                Box::pin(async move {
                    vision::prepare_primary_context(
                        follow_up_session,
                        follow_up_composition,
                        vision::PendingImage::from_selection(selection),
                        &task,
                        cancellation,
                        request_budget,
                    )
                    .await
                    .map_err(vision::follow_up_error)
                })
            };
            let mut refresh_context = || {
                session
                    .refresh_context(&mut context_cache, &tools)
                    .map_err(|error| AgentLoopError::ContextRefresh {
                        message: error.to_string(),
                    })
            };
            let improvement_task = line.clone();
            let improvement_history_start = improvement::history_start(&session)?;
            let mut tool_batch = compaction::AutomaticToolBatchCompaction {
                session: &session,
                window_tokens: composition
                    .agent_profile()
                    .primary()
                    .capabilities()
                    .context_window,
                request: compaction::CompactionRequestContext {
                    composition,
                    budget: &request_budget,
                    cancellation: signal_cancellation.clone(),
                    audit: &audit_context,
                },
                deferred: false,
                end_answer: &end_answer,
                composition,
                tools: &tools,
                task: &improvement_task,
                history_start: improvement_history_start,
                no_pending_images: pending_images.is_empty() && pending_audio.is_empty(),
                binding: session.binding.clone(),
                batches: 0,
            };
            *session.knowledge()? = grant;
            let outcome = {
                tools.bind_command_map_input(&line);
                let mut task_context = task_context::TaskContextRuntime::new(&session)
                    .with_diagnostics(composition.diagnostic_output_enabled());
                if select_for_instruction || session.task_selection_enabled(composition) {
                    task_context = task_context.with_selection_provider(
                        composition.task_selection_provider(),
                        automatic_context,
                    );
                }
                let turn = agent.run_turn_audited_with_context_refresh_and_vision_stages(
                    line,
                    initial_images,
                    cancellation,
                    &audit_context,
                    &mut record_attempt,
                    CliRuntimeStages::new(
                        &mut follow_up,
                        &mut text_delta as &mut AssistantTextDeltaStage<'_>,
                        &mut tool_start as &mut ToolExecutionStartStage<'_>,
                        &mut durability as &mut ChatDurabilityStage<'_>,
                        &mut refresh_context,
                        Arc::clone(&request_budget),
                    )
                    .with_task_context(&mut task_context),
                    (composition.runtime().auto_compact
                        || crate::app::improvement::policy(session.binding.definition()).is_some())
                    .then_some(&mut tool_batch),
                );
                input::interruptible(
                    turn,
                    &signal_cancellation,
                    lines,
                    terminal_input,
                    &mut input_closed,
                    &mut pending_input,
                )
                .await?
            };

            *session.knowledge()? = knowledge::KnowledgeGrant::default();
            let tool_batch_compaction_deferred = tool_batch.deferred;
            let effective_binding = tool_batch.binding.clone();
            drop(tool_batch);
            session.set_binding(effective_binding)?;
            timing.checkpoint("primary_turn_settled");
            tool_output.borrow_mut().finish_turn();
            let mut auto_compacted = false;
            match outcome {
                Ok(AgentTurnOutcome::Completed { .. }) => {
                    stopped_capacity = None;
                    if let Some(display) = &display {
                        display.send(DisplayEvent::Turn { state: "completed" })?;
                    }
                    console_println!();
                    let protected = session.with_projection(|projection, _, _| {
                        Ok(projection.state().current_protected_operator_context()?)
                    })?;
                    agent.set_protected_context(protected);
                    input::interruptible(
                        improvement::after_completed(
                            &session,
                            &agent,
                            &tools,
                            &improvement_task,
                            improvement_history_start,
                            pending_images.is_empty() && pending_audio.is_empty(),
                            &request_budget,
                            signal_cancellation.clone(),
                            &audit_context,
                            composition,
                        ),
                        &signal_cancellation,
                        lines,
                        terminal_input,
                        &mut input_closed,
                        &mut pending_input,
                    )
                    .await??;
                    if evolution::apply_completed(
                        &mut session,
                        &mut agent,
                        &tools,
                        composition,
                        pending_images.is_empty() && pending_audio.is_empty(),
                    )? {
                        disposition = SessionDisposition::Resumed;
                        context_cache = context::ChatContextCache::default();
                    }
                    if composition.runtime().auto_compact && !signal_cancellation.is_cancelled() {
                        let current = session.refresh_context(&mut context_cache, &tools)?;
                        agent.refresh_current_context(current)?;
                        let should_compact = match agent.fresh_compaction_context_probe()? {
                            Some(plan) => {
                                let reading = crate::app::agent_loop::ContextReading::plan(
                                    &plan,
                                    agent.delivery_input_estimate()?,
                                );
                                capacity::emit(
                                    session.session_id.as_str(),
                                    "settled",
                                    Some(&reading),
                                )?;
                                compaction::ContextPressure::from_plan(&plan, reading.delivery)
                                    .should_remind()
                            }
                            None => true,
                        };
                        if should_compact {
                            if tool_batch_compaction_deferred
                                || request_budget.remaining() == Some(0)
                            {
                                console_println!(
                                    "Automatic completed-Turn compaction was not sampled; the completed answer remains durable. Use /compact to attempt a new handoff."
                                );
                            } else {
                                let compact = session.compact(
                                    &mut agent,
                                    composition
                                        .agent_profile()
                                        .primary()
                                        .capabilities()
                                        .context_window,
                                    compaction::CompactionRequestContext {
                                        composition,
                                        budget: &request_budget,
                                        cancellation: signal_cancellation.clone(),
                                        audit: &audit_context,
                                    },
                                );
                                match input::interruptible(
                                    compact,
                                    &signal_cancellation,
                                    lines,
                                    terminal_input,
                                    &mut input_closed,
                                    &mut pending_input,
                                )
                                .await?
                                {
                                    Ok(summary) => {
                                        console_println!("{}", summary.automatic_message());
                                        auto_compacted = true;
                                    }
                                    Err(ChatError::CompactionFacts(
                                        CompactionValidationFactsError::ResearchStreamEmpty,
                                    )) => {
                                        console_println!(
                                            "Automatic completed-Turn compaction deferred: the Project Research stream is empty; no Compaction was appended and Provider delivery state was retained."
                                        );
                                    }
                                    Err(ChatError::Session(
                                        SessionError::CompactionCurrentTargetRequired,
                                    )) => {
                                        console_println!(
                                            "Automatic completed-Turn compaction deferred: the current Project has no TargetSnapshot; no Compaction was appended and Provider delivery state was retained."
                                        );
                                    }
                                    Err(ChatError::CompactionNotUseful) => {
                                        console_println!(
                                            "Automatic completed-Turn compaction deferred: no smaller usable next-Turn Context was found; no Compaction was appended and Provider delivery state was retained."
                                        );
                                    }
                                    Err(error) if compaction::automatically_deferred(&error) => {
                                        console_println!(
                                            "Automatic completed-Turn compaction deferred: {error}; original Context and Provider delivery retained."
                                        );
                                    }
                                    Err(error) => return Err(error),
                                }
                            }
                        }
                    }
                    completed_turn_boundary = !signal_cancellation.is_cancelled();
                }
                Ok(AgentTurnOutcome::InitialSelectionCancelled { anchor, .. }) => {
                    session.record_initial_selection_cancelled(anchor)?;
                    if let Some(display) = &display {
                        display.send(DisplayEvent::Turn { state: "cancelled" })?;
                    }
                    console_println!("\n[request cancelled]");
                    let protected = session.with_projection(|projection, _, _| {
                        Ok(projection.state().current_protected_operator_context()?)
                    })?;
                    agent.set_protected_context(protected);
                }
                Ok(AgentTurnOutcome::Cancelled { .. }) => {
                    if let Some(display) = &display {
                        display.send(DisplayEvent::Turn { state: "cancelled" })?;
                    }
                    console_println!("\n[request cancelled]");
                    console_println!("{}", recovery::STOP_SCOPE);
                    let protected = session.with_projection(|projection, _, _| {
                        Ok(projection.state().current_protected_operator_context()?)
                    })?;
                    agent.set_protected_context(protected);
                }
                Err(error) => {
                    console_println!();
                    input::reject_pending(&mut pending_input);
                    if !agent.permits_explicit_recovery(&error) {
                        return Err(ChatError::Agent(error));
                    }
                    session.validate_stopped_runtime(&agent)?;
                    stopped_capacity = if let Some(detail) = agent.rejected_context() {
                        crate::app::agent_loop::ContextReading::rejected(
                            agent.context_budget()?,
                            detail,
                            &error,
                        )
                    } else {
                        None
                    };
                    if let Some(report) = stopped_capacity {
                        capacity::show_stopped(report);
                        capacity::emit(session.session_id.as_str(), "stopped", Some(&report))?;
                    }
                    recovery_state = recovery::report_stop(&error, &request_budget);
                }
            }
            if recovery_state == recovery::RecoveryState::Ready {
                recovery::report_budget(&request_budget);
            }
            if !auto_compacted
                && recovery_state == recovery::RecoveryState::Ready
                && let Some(context) = agent.last_successful_context()
            {
                let pressure = compaction::ContextPressure::from_plan(
                    context.plan(),
                    Some(context.delivery_tokens),
                );
                if pressure.should_remind() {
                    console_println!("{}", pressure.message());
                }
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SessionDisposition {
    Started,
    Resumed,
}

impl SessionDisposition {
    const fn message(self) -> &'static str {
        match self {
            Self::Started => "Started",
            Self::Resumed => "Resumed",
        }
    }
}

/// The fixed Session persistence stage keeps one disposable projection and
/// verifies its exact source prefix under the Project writer lease before
/// reducing any suffix, including independently appended cache Receipts.
struct DurableChatSession {
    project: Project,
    /// Only the outer JSONL driver owns this lease. Reload previews run
    /// under that driver and /resume keeps its original descriptor.
    driver: Option<std::sync::OnceLock<std::fs::File>>,
    command_map: Option<CommandMap>,
    session_id: StreamId,
    artifacts: LocalArtifactStore,
    binding: AgentDefinitionBinding,
    new_generic_sampling: bool,
    current_binding: Arc<std::sync::RwLock<AgentDefinitionBinding>>,
    projection: Arc<std::sync::Mutex<Option<persistence::CachedSessionProjection>>>,
    receipt_cache:
        Arc<std::sync::Mutex<crate::adapters::research_projection::SessionReceiptCatalogCache>>,
    memory_cache: std::sync::Mutex<crate::adapters::project_memory::MemoryReadCache>,
    knowledge: Arc<std::sync::Mutex<knowledge::KnowledgeGrant>>,
    context_source_index: Arc<std::sync::Mutex<Option<Arc<context_read::index::ColdIndex>>>>,
    task_index: std::sync::Mutex<Option<task_index::TaskIndex>>,
}

struct ModelReplacement {
    provider: ProviderSession,
    prompt: crate::domain::research_control::PromptComposition,
}

impl DurableChatSession {
    fn knowledge(&self) -> std::io::Result<std::sync::MutexGuard<'_, knowledge::KnowledgeGrant>> {
        self.knowledge
            .lock()
            .map_err(|_| std::io::Error::other("Knowledge grant lock poisoned"))
    }

    fn task_selection_enabled(&self, composition: &ProviderComposition) -> bool {
        self.command_map.is_none() && composition.runtime().task_selection.unwrap_or(true)
    }

    fn isolation(&self) -> Option<MapIsolation> {
        self.command_map.and_then(|map| map.isolation)
    }

    fn replace_provider_session<Provider, Tools>(
        &self,
        agent: &AgentLoop<'_, '_, Provider, Tools>,
        candidate: &ProviderComposition,
        tools: &crate::adapters::tools::ToolRegistry,
    ) -> Result<Result<ModelReplacement, String>, ChatError>
    where
        Provider: crate::ports::model::ModelProvider + ?Sized,
        Tools: crate::ports::tool::ToolExecutor + ?Sized,
    {
        self.with_projection(|projection, store, stream_id| {
            if let Some(call_id) = unresolved_receipted_tool_call(projection.state()) {
                return Err(ChatError::UnresolvedExecutionReceipt {
                    call_id: call_id.as_str().to_owned(),
                });
            }
            recovery::validate_runtime_history(projection.state(), agent)?;
            // A rejected candidate has not changed the validated projection.
            // Synchronization and append failures still invalidate it.
            let preflight = || {
                let read = self.project_read(projection.state())?;
                let prompt = definition::prompt_for_state(
                    &self.project,
                    &self.binding,
                    projection.state(),
                    self.session_id.as_str(),
                )?;
                let preview = self.definition_preview(candidate, tools, &prompt, &read)?;
                agent.preflight_model_reload(&prompt, &preview)?;
                Ok::<_, ChatError>(prompt)
            };
            let prompt = match preflight() {
                Ok(prompt) => prompt,
                Err(error) => return Ok(Err(error.to_string())),
            };
            let sequence = store.next_sequence()?;
            let provider = ProviderSession::new(
                ProviderSessionId::new(format!(
                    "primary:{}:{}",
                    self.session_id.as_str(),
                    sequence.get()
                )),
                ProviderSessionRole::Primary,
                sequence.get(),
            );
            let event = SessionEvent::ProviderSessionReplaced {
                primary_provider_session: provider.reference().clone(),
            }
            .into_envelope(
                event_id(
                    self.project.project_id(),
                    &self.session_id,
                    sequence.get(),
                    "model-reload",
                ),
                stream_id,
                sequence,
                occurred_at(),
            )?;
            projection
                .append(store, event)
                .map_err(ChatError::from_session_append)?;
            Ok(Ok(ModelReplacement { provider, prompt }))
        })
    }

    fn publish_binding(&self, binding: &AgentDefinitionBinding) -> Result<(), ChatError> {
        *self
            .current_binding
            .write()
            .map_err(|_| io::Error::other("Agent binding lock poisoned"))? = binding.clone();
        Ok(())
    }

    fn set_binding(&mut self, binding: AgentDefinitionBinding) -> Result<(), ChatError> {
        self.publish_binding(&binding)?;
        self.binding = binding;
        Ok(())
    }

    fn new(
        project: Project,
        session_id: StreamId,
        binding: AgentDefinitionBinding,
        command_map: Option<CommandMap>,
    ) -> Result<Self, ChatError> {
        let artifacts = LocalArtifactStore::for_project(&project);
        Ok(Self {
            project,
            driver: None,
            command_map,
            session_id,
            artifacts,
            current_binding: Arc::new(std::sync::RwLock::new(binding.clone())),
            binding,
            new_generic_sampling: false,
            projection: Arc::new(std::sync::Mutex::new(None)),
            receipt_cache: Arc::new(std::sync::Mutex::new(
                crate::adapters::research_projection::SessionReceiptCatalogCache::default(),
            )),
            memory_cache: std::sync::Mutex::new(Default::default()),
            knowledge: Arc::default(),
            context_source_index: Arc::new(std::sync::Mutex::new(None)),
            task_index: std::sync::Mutex::new(None),
        })
    }

    fn start_or_resume(
        &self,
        explicit_resume: bool,
        composition: &ProviderComposition,
        replace_definition: bool,
        discovered_mcp: &[crate::adapters::mcp::McpCatalogTool],
    ) -> Result<
        (
            SessionState,
            ProviderSession,
            SessionDisposition,
            Option<SessionCompactionFacts>,
            bool,
        ),
        ChatError,
    > {
        if explicit_resume
            && !self
                .project
                .existing_session_ids()?
                .iter()
                .any(|id| id == &self.session_id)
        {
            return Err(ChatError::SessionNotFound {
                session_id: self.session_id.as_str().to_owned(),
            });
        }

        if !explicit_resume {
            self.preflight_binding(&SessionState::default(), composition, discovered_mcp)?;
        }

        self.with_projection(|projection, store, stream_id| {
        if let Some(driver) = &self.driver && driver.get().is_none() {
            driver.set(store.lock_chat_session()?).expect("serialized Session startup");
        }
        let read = if explicit_resume { Some(self.project_read(projection.state())?) } else { None };
        if explicit_resume {
            projection.state().ensure_no_unknown_improvement()?;
        }
        let sequence = store.next_sequence()?;
        let provider_session = ProviderSession::new(
            ProviderSessionId::new(format!(
                "primary:{}:{}",
                self.session_id.as_str(),
                sequence.get()
            )),
            ProviderSessionRole::Primary,
            sequence.get(),
        );
        let mut compaction_validation = None;
        let mut capacity_required = false;
        let (event, disposition) = if explicit_resume {
            if projection.state().lifecycle() != SessionLifecycle::Active {
                return Err(ChatError::SessionNotActive {
                    session_id: self.session_id.as_str().to_owned(),
                });
            }
            if let Some(call_id) = unresolved_receipted_tool_call(projection.state()) {
                return Err(ChatError::UnresolvedExecutionReceipt {
                    call_id: call_id.as_str().to_owned(),
                });
            }
            projection
                .state()
                .compaction_source_history()?;
            self.validate_protected_sources(projection.state())?;
            if let Some(compaction) = projection
                .state()
                .latest_compaction()
                .filter(|compaction| compaction.summary().requires_reference_validation())
            {
                let read = read.as_ref().expect("Resume captured its read context");
                let mut facts = load_resume_compaction_facts(&self.project, compaction.summary(), read, projection.compaction_source_for(compaction.summary()))
                    .map_err(ChatError::ResearchProjection)?;
                match compaction.validate_references(&facts.context()) {
                    Ok(()) => {},
                    Err(crate::domain::session::SessionError::CompactionEvidenceStaleResearchRevision { .. }) => {
                        let historical = load_historical_session_compaction_facts(&self.project, compaction.summary(), read, projection.compaction_source_for(compaction.summary()))
                            .map_err(ChatError::ResearchProjection)?;
                        compaction.validate_references(&historical.context())?;
                        facts = crate::adapters::session_compaction::load_session_compaction_facts_from_read(&self.project, projection.state(), projection.current_source(), read)
                            .map_err(ChatError::CompactionFacts)?;
                        if let Some(graph) = historical.verified_graph() {
                            facts = facts.with_verified_graph(graph.clone())?;
                        }
                        let rebuilt = self.rebuild_compaction(
                            projection.state(),
                            &facts,
                            composition,
                        )?;
                        let recovery_sequence = store.next_sequence()?;
                        let recovery = SessionEvent::CompactionCreated { compaction: rebuilt }.into_envelope(
                            event_id(self.project.project_id(), &self.session_id, recovery_sequence.get(), "compaction-rebuild"),
                            stream_id.clone(), recovery_sequence, occurred_at(),
                        )?;
                        projection.append(store, recovery).map_err(ChatError::from_session_append)?;
                        if let Some(source) = facts.task_projection() { projection.retain_compaction_source(source.clone())?; }
                    },
                    Err(error) => return Err(error.into()),
                }
                compaction_validation = Some(facts);
            }
            match self.preflight_binding_from_read(projection.state(), composition, discovered_mcp, read.as_ref().expect("Resume captured its read context")) {
                Ok(()) => {},
                Err(ChatError::Agent(ref error)) if recovery::is_capacity_error(error) => capacity_required = true,
                Err(error) => return Err(error),
            }
            (
                if replace_definition || projection.state().agent_definition_binding().is_none() {
                    SessionEvent::AgentDefinitionApplied {
                        primary_provider_session: provider_session.reference().clone(),
                        binding: self.binding.clone(),
                    }
                } else {
                    SessionEvent::Resumed {
                        primary_provider_session: provider_session.reference().clone(),
                    }
                },
                SessionDisposition::Resumed,
            )
        } else {
            if projection.state().lifecycle() != SessionLifecycle::Unstarted {
                return Err(ChatError::SessionAlreadyExists {
                    session_id: self.session_id.as_str().to_owned(),
                });
            }
            (
                SessionEvent::StartedWithAgent {
                    primary_provider_session: provider_session.reference().clone(),
                    binding: self.binding.clone(),
                },
                SessionDisposition::Started,
            )
        };
        let sequence = store.next_sequence()?;
        let event = event.into_envelope(
            event_id(
                self.project.project_id(),
                &self.session_id,
                sequence.get(),
                disposition.message(),
            ),
            stream_id,
            sequence,
            occurred_at(),
        )?;
        projection
            .append(store, event)
            .map_err(ChatError::from_session_append)?;
        Ok((
            projection.state().clone(),
            provider_session,
            disposition,
            compaction_validation,
            capacity_required,
        ))        })
    }

    /// App owns research selection policy; this boundary supplies durable I/O.
    fn prepare_research_for_turn(
        &self,
        disposition: SessionDisposition,
        domain: Option<DomainProfileSelection>,
        phase: Option<ResearchPhaseSelection>,
    ) -> Result<(DomainProfile, ResearchPhase), ChatError> {
        let research = self
            .binding
            .definition()
            .research()
            .expect("research command admission");
        self.with_projection(|projection, store, stream_id| {
            projection
                .prepare_research_turn(
                    store,
                    stream_id,
                    crate::app::session::ResearchTurnRequest {
                        started: disposition == SessionDisposition::Started,
                        default_domain: research.domain(),
                        default_phase: research.phase(),
                        domain,
                        phase,
                    },
                    |sequence, kind| {
                        (
                            event_id(
                                self.project.project_id(),
                                &self.session_id,
                                sequence.get(),
                                kind,
                            ),
                            occurred_at(),
                        )
                    },
                )
                .map_err(ChatError::from_session_append)
        })
    }

    fn record_request_audit_manifest(
        &self,
        attempt: RequestAuditAttempt,
        stamp: Option<(EventId, OccurredAt)>,
    ) -> Result<RequestAuditManifest, ChatError> {
        self.with_projection(|projection, store, stream_id| {
            let sequence = store.next_sequence()?;
            let (event_id, occurred_at) = stamp.unwrap_or_else(|| {
                (
                    event_id(
                        self.project.project_id(),
                        &self.session_id,
                        sequence.get(),
                        "request-audit",
                    ),
                    occurred_at(),
                )
            });
            let service = RequestAuditService::new(
                &self.artifacts,
                RequestAuditBinding::new(self.project.project_id().clone(), stream_id)?,
            );
            let manifest = service
                .record(attempt, event_id, occurred_at, projection, store)
                .map_err(|error| ChatError::Agent(error.into_agent_loop_error()))?;
            crate::cli_capabilities::admitted(&self.project, self.session_id.as_str(), &manifest);
            Ok(manifest)
        })
    }

    fn record_execution(
        &self,
        outcome: &ToolExecutionOutcome,
    ) -> Result<ReceiptRecordDisposition, ChatError> {
        self.with_projection(|projection, store, stream_id| {
            self.record_execution_receipt(projection, store, &stream_id, outcome)
        })
    }

    fn record_subcommand(
        &self,
        checkpoint: &crate::domain::tools::SubcommandCheckpoint,
    ) -> Result<OccurredAt, ChatError> {
        self.with_projection(|projection, store, stream_id| {
            let sequence = store.next_sequence()?;
            let event = SessionEvent::SubcommandCheckpointed {
                checkpoint: checkpoint.clone(),
            }
            .into_envelope(
                event_id(
                    self.project.project_id(),
                    &self.session_id,
                    sequence.get(),
                    "subcommand-checkpoint",
                ),
                stream_id,
                sequence,
                occurred_at(),
            )?;
            let source = event.event_id.clone();
            let at = event.occurred_at.clone();
            projection
                .append(store, event)
                .map_err(ChatError::from_session_append)?;
            if let Some(fact) = checkpoint.command_fact
                && let Err(error) = crate::adapters::capabilities::commands::record(
                    &self.project,
                    self.session_id.as_str(),
                    source.as_str(),
                    &checkpoint.call_id,
                    &at,
                    &checkpoint.plan_fingerprint,
                    Some(&[(Some(checkpoint.index), fact)]),
                )
            {
                console_eprintln!("Supplemental command observation was not saved: {error}");
            }
            Ok(at)
        })
    }

    /// Operator image intake has no model-originated History Call. Keep its
    /// original standalone Receipt rather than inventing a model pair.
    fn record_operator_execution_receipt(
        &self,
        outcome: &ToolExecutionOutcome,
    ) -> Result<ReceiptRecordDisposition, ChatError> {
        self.with_projection(|projection, store, stream_id| {
            if projection
                .state()
                .execution_receipts()
                .iter()
                .any(|record| record.receipt == outcome.receipt)
            {
                return Ok(ReceiptRecordDisposition::Existing);
            }
            let sequence = store.next_sequence()?;
            let event = if outcome.receipt.cache_source.is_some() {
                SessionEvent::ToolResultCacheHit {
                    receipt: outcome.receipt.clone(),
                }
            } else {
                SessionEvent::ExecutionReceiptRecorded {
                    receipt: outcome.receipt.clone(),
                }
            }
            .into_envelope(
                event_id(
                    self.project.project_id(),
                    &self.session_id,
                    sequence.get(),
                    "execution-receipt",
                ),
                stream_id,
                sequence,
                occurred_at(),
            )?;
            let at = event.occurred_at.clone();
            projection
                .append(store, event)
                .map_err(ChatError::from_session_append)?;
            Ok(ReceiptRecordDisposition::Recorded(at))
        })
    }

    fn record_execution_receipt(
        &self,
        projection: &mut SessionProjection,
        store: &mut crate::adapters::project_event_store::JsonlEventStore<'_>,
        stream_id: &StreamId,
        outcome: &ToolExecutionOutcome,
    ) -> Result<ReceiptRecordDisposition, ChatError> {
        if projection
            .state()
            .recorded_tool_result(&outcome.result.call_id)
            == Some(&outcome.result)
            && projection
                .state()
                .receipt_for_call(&outcome.result.call_id)
                .is_some_and(|record| record.receipt == outcome.receipt)
        {
            return Ok(ReceiptRecordDisposition::Existing);
        }
        let sequence = store.next_sequence()?;
        let receipt_event_id = event_id(
            self.project.project_id(),
            &self.session_id,
            sequence.get(),
            "execution-receipt",
        );
        let reused = outcome.receipt.execution_id
            != crate::domain::tools::ExecutionId::for_model_call(&outcome.result.call_id);
        let event = if reused {
            let original = projection
                .state()
                .execution_receipts()
                .iter()
                .find(|record| record.receipt == outcome.receipt)
                .ok_or(SessionError::ExecutionOutcomeMismatch)?;
            SessionEvent::ExecutionResultReused {
                receipt_event_id: original.event_id.clone(),
                result: outcome.result.clone(),
            }
        } else {
            SessionEvent::ExecutionOutcomeRecorded {
                receipt: outcome.receipt.clone(),
                result: outcome.result.clone(),
            }
        }
        .into_envelope(
            receipt_event_id.clone(),
            stream_id.clone(),
            sequence,
            occurred_at(),
        )?;
        let at = event.occurred_at.clone();
        projection
            .append(store, event)
            .map_err(ChatError::from_session_append)?;
        if !outcome.command_facts.is_empty()
            && let Err(error) = crate::adapters::capabilities::commands::record(
                &self.project,
                self.session_id.as_str(),
                receipt_event_id.as_str(),
                &outcome.result.call_id,
                &at,
                &outcome.receipt.plan_fingerprint,
                Some(&outcome.command_facts),
            )
        {
            console_eprintln!("Supplemental command observation was not saved: {error}");
        }
        Ok(if reused {
            ReceiptRecordDisposition::Existing
        } else {
            ReceiptRecordDisposition::Recorded(at)
        })
    }

    fn record_model_rejection(
        &self,
        diagnostic: crate::domain::model::ToolArgumentDiagnostic,
        corrections_used: u8,
        sampling_step_id: &str,
    ) -> Result<(), ChatError> {
        self.with_projection(|projection, store, stream_id| {
            let request_audit_event_id = projection
                .state()
                .request_audits()
                .last()
                .ok_or(crate::domain::session::SessionError::InvalidModelSampleRejection)?
                .audit_event_id()
                .clone();
            let sequence = store.next_sequence()?;
            let event = SessionEvent::ConsecutiveModelSampleRejectedV3 {
                request_audit_event_id,
                diagnostic,
                corrections_used,
                reset_anchor: projection.state().correction_reset_anchor().cloned(),
                sampling_step_id: sampling_step_id.to_owned(),
            }
            .into_envelope(
                event_id(
                    self.project.project_id(),
                    &self.session_id,
                    sequence.get(),
                    "model-rejected",
                ),
                stream_id,
                sequence,
                occurred_at(),
            )?;
            projection
                .append(store, event)
                .map_err(ChatError::from_session_append)?;
            Ok(())
        })
    }

    fn record_correction_reset(&self) -> Result<(), ChatError> {
        self.with_projection(|projection, store, stream_id| {
            let state = projection.state();
            let (prior_rejection_audit_event_id, accepted_history_event_refs) =
                state.correction_reset_source()?;
            let accepted_request_audit_event_id = state
                .request_audits()
                .last()
                .ok_or(SessionError::InvalidModelSampleRejection)?
                .audit_event_id()
                .clone();
            let sequence = store.next_sequence()?;
            let event = SessionEvent::ModelArgumentCorrectionReset {
                accepted_request_audit_event_id,
                prior_rejection_audit_event_id,
                accepted_history_event_refs,
            }
            .into_envelope(
                event_id(
                    self.project.project_id(),
                    &self.session_id,
                    sequence.get(),
                    "argument-correction-reset",
                ),
                stream_id,
                sequence,
                occurred_at(),
            )?;
            projection
                .append(store, event)
                .map_err(ChatError::from_session_append)?;
            Ok(())
        })
    }

    fn record_history(&self, items: &[crate::domain::model::ContentItem]) -> Result<(), ChatError> {
        if items.is_empty() {
            return Ok(());
        }
        self.with_projection(|projection, store, stream_id| {
            self.append_history_items(projection, store, &stream_id, items)
        })
    }

    fn present_history_media(
        &self,
        display: Option<&JsonLines>,
        items: &[crate::domain::model::ContentItem],
        selected_role: crate::domain::model::MessageRole,
    ) -> Result<(), ChatError> {
        use crate::domain::model::{ContentItem, MessageRole};
        let Some(display) = display else {
            for item in items {
                if selected_role == MessageRole::Assistant
                    && let ContentItem::ImageArtifact {
                        role: MessageRole::Assistant,
                        artifact_id,
                    } = item
                {
                    console_println!("\nGenerated image Artifact: `{artifact_id}`");
                }
            }
            return Ok(());
        };
        for item in items {
            let (ContentItem::ImageArtifact { role, artifact_id }
            | ContentItem::AudioArtifact { role, artifact_id }) = item
            else {
                continue;
            };
            if *role != selected_role {
                continue;
            }
            let state = crate::adapters::research_projection::load_research_state(&self.project)
                .map_err(ChatError::ResearchProjection)?;
            let record = state
                .artifact(artifact_id)
                .ok_or_else(|| ChatError::ImageIntake {
                    message: format!("durable image Artifact `{artifact_id}` is missing"),
                })?;
            display.send(DisplayEvent::Media {
                session_id: self.session_id.as_str(),
                role: match role {
                    MessageRole::User => "user",
                    MessageRole::Assistant => "assistant",
                },
                call_id: None,
                media: crate::cli_session::MediaReference::from_record(record),
            })?;
        }
        Ok(())
    }

    fn present_tool_media(
        &self,
        display: Option<&JsonLines>,
        outcome: &ToolExecutionOutcome,
    ) -> Result<(), ChatError> {
        let Some(display) = display else {
            return Ok(());
        };
        if !matches!(
            outcome.result.tool_name.as_str(),
            "generate_image" | "edit_image" | "generate_speech" | "transcribe_audio"
        ) {
            return Ok(());
        }
        display.send(DisplayEvent::ToolResult {
            session_id: self.session_id.as_str(),
            result: &outcome.result,
        })?;
        if let Some(media) = outcome
            .result
            .output
            .get("media")
            .and_then(serde_json::Value::as_array)
        {
            let state = crate::adapters::research_projection::load_research_state(&self.project)
                .map_err(ChatError::ResearchProjection)?;
            for reference in media {
                let id = reference
                    .get("artifact_id")
                    .and_then(serde_json::Value::as_str)
                    .ok_or_else(|| ChatError::ImageIntake {
                        message: "media Tool result omitted Artifact ID".to_owned(),
                    })?;
                let id = crate::domain::artifacts::ArtifactId::new(id);
                let record = state.artifact(&id).ok_or_else(|| ChatError::ImageIntake {
                    message: format!("durable media Artifact `{id}` is missing"),
                })?;
                display.send(DisplayEvent::Media {
                    session_id: self.session_id.as_str(),
                    role: "tool",
                    call_id: Some(outcome.result.call_id.as_str()),
                    media: crate::cli_session::MediaReference::from_record(record),
                })?;
            }
        }
        Ok(())
    }

    fn publish_hosted_image(
        &self,
        item: &crate::domain::model::HostedImageOutput,
        audit_id: &EventId,
    ) -> Result<crate::domain::artifacts::ArtifactId, ChatError> {
        use crate::domain::artifacts::{
            ArtifactId, ArtifactRecord, ArtifactScope, BlobId, ProviderArtifactProducer,
        };
        let mut digest = blake3::Hasher::new();
        digest.update(audit_id.as_str().as_bytes());
        digest.update(&[0]);
        digest.update(item.output_item_id.as_bytes());
        let key = digest.finalize().to_hex().to_string();
        let artifact_id = ArtifactId::new(format!("hosted-image:{key}"));
        let event = EventId::new(format!("hosted-image-event:{key}"));
        let suffix = if item.media_type == "image/png" {
            "png"
        } else {
            "jpg"
        };
        let record = ArtifactRecord {
            id: artifact_id.clone(),
            blob_id: BlobId::new("0".repeat(64)).expect("zero hash is syntactically valid"),
            media_type: item.media_type.clone(),
            size_bytes: 0,
            source_path: format!("generated-image.{suffix}"),
            created_by_event_id: event,
            produced_by_tool_call_id: None,
            provider_sample: Some(ProviderArtifactProducer {
                request_audit_event_id: audit_id.clone(),
                output_item_id: item.output_item_id.clone(),
                provider_binding: item.provider_binding.clone(),
            }),
            scope: ArtifactScope::Session {
                session_id: self.session_id.clone(),
            },
            toolchain_fingerprint: "responses:hosted-image:v1".to_owned(),
            parent_artifact_ids: Vec::new(),
            transform: None,
        };
        crate::adapters::tools::publish_hosted_artifact(
            self.project.root(),
            record,
            occurred_at(),
            &item.bytes,
        )
        .map_err(|error| ChatError::ImageIntake {
            message: error.message,
        })?;
        Ok(artifact_id)
    }

    fn record_operator_input(
        &self,
        items: &[crate::domain::model::ContentItem],
        provenance: &mut std::collections::BTreeMap<
            usize,
            crate::domain::context::ContextProvenance,
        >,
        received_at: &crate::domain::session::TaskInputTime,
    ) -> Result<(), ChatError> {
        self.with_projection(|projection, store, stream_id| {
            let boundary = projection.state().accepted_operator_input(
                items,
                provenance,
                received_at.clone(),
            )?;
            let sequence = store.next_sequence()?;
            let input_provenance = boundary.input_provenance()?;
            let event = SessionEvent::OperatorTurnBoundaryRecorded { boundary }.into_envelope(
                event_id(
                    self.project.project_id(),
                    &self.session_id,
                    sequence.get(),
                    "operator-input-accepted",
                ),
                stream_id,
                sequence,
                occurred_at(),
            )?;
            projection
                .append(store, event)
                .map_err(ChatError::from_session_append)?;
            *provenance = input_provenance;
            Ok(())
        })
    }

    fn record_initial_selection_cancelled(&self, anchor: EventId) -> Result<(), ChatError> {
        self.with_projection(|projection, store, stream_id| {
            let boundary =
                crate::domain::session::OperatorTurnBoundary::InitialSelectionCancelled {
                    schema_version: 1,
                    anchor,
                };
            let sequence = store.next_sequence()?;
            let event = SessionEvent::OperatorTurnBoundaryRecorded { boundary }.into_envelope(
                event_id(
                    self.project.project_id(),
                    &self.session_id,
                    sequence.get(),
                    "initial-selection-cancelled",
                ),
                stream_id,
                sequence,
                occurred_at(),
            )?;
            projection
                .append(store, event)
                .map_err(ChatError::from_session_append)?;
            Ok(())
        })
    }

    fn validate_protected_sources(&self, state: &SessionState) -> Result<(), ChatError> {
        let mut artifacts = std::collections::BTreeSet::new();
        let mut audio_artifacts = std::collections::BTreeSet::new();
        for input in state.protected_operator_inputs()? {
            if let crate::domain::model::ContentItem::AudioArtifact { artifact_id, .. } =
                &input.item
            {
                audio_artifacts.insert(artifact_id.clone());
            }
            artifacts.extend(
                input
                    .provenance
                    .references()
                    .artifact_refs()
                    .iter()
                    .cloned(),
            );
        }
        artifacts.extend(state.retained_followup_artifacts()?);
        if !artifacts.is_empty() {
            let catalog = crate::adapters::research_projection::load_research_state(&self.project)
                .map_err(ChatError::ResearchProjection)?;
            use crate::ports::artifact::ArtifactStore;
            for id in artifacts {
                let record = catalog
                    .artifact(&id)
                    .ok_or_else(|| ChatError::AudioIntake {
                        message: format!("protected media Artifact `{id}` is missing"),
                    })?;
                if record.media_type.starts_with("audio/") {
                    if audio_artifacts.contains(&id)
                        && !matches!(&record.scope, crate::domain::artifacts::ArtifactScope::Session { session_id } if session_id == &self.session_id)
                    {
                        return Err(ChatError::AudioIntake {
                            message: format!(
                                "protected audio Artifact `{id}` belongs to a different Session"
                            ),
                        });
                    }
                    let bytes = self.artifacts.read_blob(&record.blob_id).map_err(|error| {
                        ChatError::AudioIntake {
                            message: error.to_string(),
                        }
                    })?;
                    if bytes.len() as u64 != record.size_bytes {
                        return Err(ChatError::AudioIntake {
                            message: format!(
                                "protected audio Artifact `{id}` has an inconsistent size"
                            ),
                        });
                    }
                } else {
                    crate::adapters::image::resolve_project_image_artifact(&self.project, &id)
                        .map_err(ChatError::ProtectedImage)?;
                }
            }
        }
        crate::app::session::verify_protected_vision_sources(state, &self.artifacts)?;
        Ok(())
    }

    fn record_operator_completed(&self, audit_id: &EventId) -> Result<(), ChatError> {
        self.with_projection(|projection, store, stream_id| {
            let audit = projection
                .state()
                .request_audits()
                .last()
                .filter(|audit| audit.audit_event_id() == audit_id)
                .ok_or(ChatError::RuntimeHistoryMismatch)?;
            let service = RequestAuditService::new(
                &self.artifacts,
                RequestAuditBinding::new(self.project.project_id().clone(), stream_id.clone())?,
            );
            let verified = service.reconstruct_full_logical(audit).map_err(|error| {
                ChatError::CompactionSummarySource {
                    message: format!("completed audit reconstruction failed: {error:?}"),
                }
            })?;
            let Some(verified) = verified else {
                return Ok(());
            };
            let Some(chain) = projection.state().model_delivery_chain(audit_id)? else {
                return Ok(());
            };
            let mut delivered = std::collections::BTreeMap::new();
            for accepted in chain {
                let manifest = projection
                    .state()
                    .request_audits()
                    .iter()
                    .find(|audit| audit.audit_event_id() == accepted.audit_event_id())
                    .ok_or(ChatError::RuntimeHistoryMismatch)?;
                let input = service.reconstruct(manifest).map_err(|error| {
                    ChatError::CompactionSummarySource {
                        message: format!("accepted delivery reconstruction failed: {error:?}"),
                    }
                })?;
                let map = manifest.context_delivery_map().ok_or_else(|| {
                    ChatError::CompactionSummarySource {
                        message: "accepted delivery has no provenance map".to_owned(),
                    }
                })?;
                map.validate_against(&input).map_err(|error| {
                    ChatError::CompactionSummarySource {
                        message: format!("accepted delivery provenance mismatch: {error}"),
                    }
                })?;
                delivered.insert(accepted.audit_event_id().clone(), input);
            }
            let Some(boundary) = projection
                .state()
                .completed_operator_turn(&verified, &delivered)?
            else {
                return Ok(());
            };
            let sequence = store.next_sequence()?;
            let event = SessionEvent::OperatorTurnBoundaryRecorded { boundary }.into_envelope(
                event_id(
                    self.project.project_id(),
                    &self.session_id,
                    sequence.get(),
                    "operator-turn-completed",
                ),
                stream_id,
                sequence,
                occurred_at(),
            )?;
            projection
                .append(store, event)
                .map_err(ChatError::from_session_append)?;
            Ok(())
        })
    }

    fn record_model_delivery(
        &self,
        audit_id: &EventId,
        previous: Option<EventId>,
        step_id: &str,
        server_output_items: &[crate::domain::model::ContentItem],
    ) -> Result<(), ChatError> {
        if server_output_items.iter().any(|item| {
            matches!(
                item,
                crate::domain::model::ContentItem::ImageArtifact {
                    role: crate::domain::model::MessageRole::Assistant,
                    ..
                }
            )
        }) {
            let research = crate::adapters::research_projection::load_research_state(&self.project)
                .map_err(ChatError::ResearchProjection)?;
            let session_stream = ProjectEventStream::Session(self.session_id.clone()).stream_id();
            crate::app::session::verify_hosted_image_output(
                server_output_items,
                audit_id,
                &session_stream,
                &research,
                &self.artifacts,
            )?;
        }
        self.with_projection(|projection, store, stream_id| {
            let proof_v4 = projection
                .state()
                .latest_task_context_selection()
                .is_some_and(|(_, selection)| selection.request_proof_version >= 4);
            let delivery = if proof_v4 {
                projection
                    .state()
                    .verify_model_delivery_output(server_output_items)?;
                use crate::ports::artifact::ArtifactStore;
                let bytes = serde_json::to_vec(server_output_items).map_err(|error| {
                    ChatError::CompactionSummarySource {
                        message: format!("accepted output encoding failed: {error}"),
                    }
                })?;
                let blob = self
                    .artifacts
                    .publish_bytes(&bytes)
                    .map_err(|error| ChatError::CompactionSummarySource {
                        message: format!("accepted output publication failed: {error}"),
                    })?
                    .blob_id;
                projection
                    .state()
                    .new_model_delivery_with_output(audit_id, previous, blob, step_id)?
            } else {
                projection.state().new_model_delivery(audit_id, previous)?
            };
            let sequence = store.next_sequence()?;
            let event = SessionEvent::ModelDeliveryCommitted { delivery }.into_envelope(
                event_id(
                    self.project.project_id(),
                    &self.session_id,
                    sequence.get(),
                    "model-delivery-committed",
                ),
                stream_id,
                sequence,
                occurred_at(),
            )?;
            projection
                .append(store, event)
                .map_err(ChatError::from_session_append)?;
            Ok(())
        })
    }

    fn append_history_items(
        &self,
        projection: &mut SessionProjection,
        store: &mut crate::adapters::project_event_store::JsonlEventStore<'_>,
        stream_id: &StreamId,
        items: &[crate::domain::model::ContentItem],
    ) -> Result<(), ChatError> {
        for item in items {
            let sequence = store.next_sequence()?;
            let event = SessionEvent::HistoryItemRecorded { item: item.clone() }.into_envelope(
                event_id(
                    self.project.project_id(),
                    &self.session_id,
                    sequence.get(),
                    "history",
                ),
                stream_id.clone(),
                sequence,
                occurred_at(),
            )?;
            projection
                .append(store, event)
                .map_err(ChatError::from_session_append)?;
        }
        Ok(())
    }
}

fn report_model_reload(
    display: Option<&JsonLines>,
    session: &DurableChatSession,
    composition: &ProviderComposition,
    tools: &crate::adapters::tools::ToolRegistry,
    status: &str,
    message: &str,
) -> Result<(), ChatError> {
    let primary = composition.agent_profile().primary();
    let model = primary.model().model_id.to_string();
    let effort = primary
        .capabilities()
        .reasoning_effort
        .as_ref()
        .map(|value| value.as_str());
    let vision = composition.agent_profile().vision();
    let vision_model = vision.map(|profile| profile.model().model_id.to_string());
    let vision_effort = vision
        .and_then(|profile| profile.capabilities().reasoning_effort.as_ref())
        .map(|value| value.as_str());
    let runtime = composition.runtime();
    if let Some(display) = display {
        display.send(DisplayEvent::ModelReload {
            session_id: session.session_id.as_str(),
            status,
            message,
            model: &model,
            reasoning_effort: effort,
            vision_mode: composition.agent_profile().vision_mode(),
            vision_model: vision_model.as_deref(),
            vision_reasoning_effort: vision_effort,
            media: composition.media_selection(),
            model_request_limit_per_turn: runtime.model_request_limit_per_turn,
            auto_compact: runtime.auto_compact,
            task_selection: session.task_selection_enabled(composition),
            compaction_reasoning_effort: runtime
                .compaction_reasoning_effort
                .as_ref()
                .map(|value| value.as_str()),
            task_selection_reasoning_effort: runtime
                .task_selection_reasoning_effort
                .as_ref()
                .map(|value| value.as_str()),
            configured_mcp_servers: composition
                .mcp_runtime()
                .servers
                .keys()
                .map(String::as_str)
                .collect(),
            mcp_servers: composition.mcp_server_ids(),
            mcp_tools: tools
                .discovered_mcp_specs()
                .iter()
                .map(|spec| spec.name.to_string())
                .collect(),
        })?;
    } else {
        console_println!("Model reload {status}: {message} Model: {model}.");
    }
    Ok(())
}

enum ReceiptRecordDisposition {
    Recorded(OccurredAt),
    Existing,
}

fn parse_phase(value: &str) -> Result<ResearchPhase, ChatError> {
    match value.trim() {
        "mapping" => Ok(ResearchPhase::Mapping),
        "hypothesis" => Ok(ResearchPhase::Hypothesis),
        "experiment" => Ok(ResearchPhase::Experiment),
        "verification" => Ok(ResearchPhase::Verification),
        "evidence_curation" | "evidence-curation" => Ok(ResearchPhase::EvidenceCuration),
        value => Err(ChatError::UnknownPhase {
            value: value.to_owned(),
        }),
    }
}

fn parse_domain(value: &str) -> Result<DomainProfile, ChatError> {
    match value.trim() {
        "source" => Ok(DomainProfile::Source),
        "web" => Ok(DomainProfile::Web),
        "mobile" => Ok(DomainProfile::Mobile),
        "binary" => Ok(DomainProfile::Binary),
        value => Err(ChatError::UnknownDomain {
            value: value.to_owned(),
        }),
    }
}

fn new_session_id() -> StreamId {
    let sequence = NEXT_CHAT_SESSION.fetch_add(1, Ordering::Relaxed);
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    StreamId::new(format!(
        "chat-{}-{}-{}-{sequence}",
        timestamp.as_secs(),
        timestamp.subsec_nanos(),
        std::process::id(),
    ))
}

fn occurred_at() -> OccurredAt {
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    OccurredAt::new(format!(
        "unix:{}.{}",
        timestamp.as_secs(),
        timestamp.subsec_nanos()
    ))
}

fn event_id(project_id: &ProjectId, session_id: &StreamId, sequence: u64, kind: &str) -> EventId {
    EventId::new(format!(
        "chat:{}:{}:{sequence}:{kind}",
        project_id.as_str(),
        session_id.as_str()
    ))
}

#[derive(Debug, Error)]
pub(crate) enum ChatError {
    #[error(transparent)]
    Evolution(#[from] crate::adapters::agent_evolution::EvolutionError),
    #[error("Agent definition: {message}")]
    Definition { message: String },
    #[error("Session has an unresolved stopped Turn; resume its Session explicitly")]
    UnresolvedTurnStop,
    #[error(transparent)]
    ContextRefresh(#[from] context::ChatContextRefreshError),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Project(#[from] crate::adapters::project_event_store::ProjectEventStoreError),
    #[error(transparent)]
    Session(#[from] crate::domain::session::SessionError),
    #[error(transparent)]
    AgentConfiguration(#[from] crate::app::agent_loop::AgentLoopConfigurationError),
    #[error(transparent)]
    Agent(#[from] AgentLoopError),
    #[error(transparent)]
    ToolExecution(#[from] crate::ports::tool::ToolExecutionError),
    #[error(transparent)]
    Mcp(#[from] crate::adapters::mcp::McpError),
    #[error(transparent)]
    RequestAudit(#[from] crate::domain::request_audit::RequestAuditError),
    #[error("rebuild Project Snapshot for Chat: {0}")]
    ProjectSnapshot(#[from] crate::adapters::project_snapshot::LocalProjectSnapshotError),
    #[error(transparent)]
    Research(#[from] crate::domain::research::ResearchError),
    #[error("Research projection is invalid: {0}")]
    ResearchProjection(String),
    #[error("Research projection is invalid: {0}")]
    CompactionFacts(CompactionValidationFactsError),
    #[error(transparent)]
    WorldState(#[from] crate::domain::world_state::WorldStateError),
    #[error("Session `{session_id}` does not exist in the current project")]
    SessionNotFound { session_id: String },
    #[error("Session `{session_id}` is not active and cannot be resumed")]
    SessionNotActive { session_id: String },
    #[error("Session `{session_id}` already exists; resume it explicitly with --session")]
    SessionAlreadyExists { session_id: String },
    #[error("unknown research phase `{value}`")]
    UnknownPhase { value: String },
    #[error("unknown vulnerability-research domain `{value}`")]
    UnknownDomain { value: String },
    #[error("/image requires a non-empty local path")]
    ImagePathRequired,
    #[error("/image requires at least one recorded TargetSnapshot in the current Project")]
    ImageTargetSnapshotRequired,
    #[error("local image intake failed: {message}")]
    ImageIntake { message: String },
    #[error("local audio intake failed: {message}")]
    AudioIntake { message: String },
    #[error("the selected Agent Model Profile cannot accept images: {reason}")]
    VisionUnavailable { reason: &'static str },
    #[error("CLI Vision composition failed: {message}")]
    VisionComposition { message: String },
    #[error("Vision analysis was cancelled before the Primary request")]
    VisionCancelled,
    #[error(
        "strict Session History changed independently from the active AgentLoop; recovery or Compaction was not applied"
    )]
    RuntimeHistoryMismatch,
    #[error(
        "Compaction did not yield a smaller usable next-Turn Context within the configured budget; no Compaction appended"
    )]
    CompactionNotUseful,
    #[error("Compaction source integrity failed: {message}")]
    CompactionSummarySource { message: String },
    #[error("protected image cannot be verified: {0}")]
    ProtectedImage(#[source] crate::adapters::image::LocalImageError),
    #[error(
        "Tool Call `{call_id}` has a durable ExecutionReceipt but no paired durable ToolResult; recovery refuses to invent an aborted result or replay the Tool"
    )]
    UnresolvedExecutionReceipt { call_id: String },
}

fn unresolved_receipted_tool_call(
    state: &SessionState,
) -> Option<crate::domain::tools::ToolCallId> {
    state
        .history()
        .unpaired_tool_calls_in_call_order()
        .into_iter()
        .find_map(|(call_id, _)| {
            state
                .execution_receipts()
                .iter()
                .any(|record| {
                    record.receipt.execution_id
                        == crate::domain::tools::ExecutionId::for_model_call(&call_id)
                })
                .then_some(call_id.clone())
                .filter(|call_id| state.recorded_tool_result(call_id).is_none())
        })
}

impl ChatError {
    fn from_session_append(
        error: AppendAfterDurableError<
            crate::adapters::project_event_store::ProjectEventStoreError,
        >,
    ) -> Self {
        match error {
            AppendAfterDurableError::Session(error) => Self::Session(error),
            AppendAfterDurableError::Sink(error) => Self::Project(error),
        }
    }

    fn into_request_audit_agent_loop_error(self) -> AgentLoopError {
        match self {
            Self::Agent(error) => error,
            error => AgentLoopError::RequestAuditCommit {
                message: error.to_string(),
            },
        }
    }

    fn into_history_checkpoint_agent_loop_error(self) -> AgentLoopError {
        match self {
            Self::Agent(error) => error,
            error => AgentLoopError::HistoryCheckpointCommit {
                message: error.to_string(),
            },
        }
    }

    fn into_execution_receipt_agent_loop_error(self) -> AgentLoopError {
        match self {
            Self::Agent(error) => error,
            error => AgentLoopError::ExecutionReceiptCommit {
                message: error.to_string(),
            },
        }
    }
}
