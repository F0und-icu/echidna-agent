//! Durable source preparation and adoption for the fixed task-context stage.

use crate::app::agent_loop::{
    AgentLoopError, TaskContextPrepared, TaskContextStage, TaskRefreshDecision, TaskResumeMaterial,
    TaskSelectionMaterial, TaskSelectionSampleOutput,
};
use crate::domain::context::ProviderSessionRef;
use crate::domain::events::EventId;
use crate::domain::request_audit::RequestAuditAttempt;
use crate::domain::session::{
    CompactionContextCapture, SessionEvent, SessionSourceIdentity, TaskContextCapture,
    TaskSelectionSample,
};
use crate::domain::task_context::TaskSelectionDecision;
use crate::ports::artifact::ArtifactStore;

use super::{ChatError, DurableChatSession, event_id, occurred_at};

pub(super) struct TaskContextRuntime<'a> {
    session: &'a DurableChatSession,
    prepared: Option<PreparedSource>,
    diagnostic: bool,
    automatic_context: bool,
    selection_provider: Option<(
        std::sync::Arc<dyn crate::ports::model::ModelProvider>,
        crate::domain::profile::AgentModelProfile,
    )>,
}

struct PreparedSource {
    source: SessionSourceIdentity,
    state: crate::domain::session::SessionState,
    capture: TaskContextCapture,
    events: Vec<std::sync::Arc<crate::domain::events::EventEnvelope<serde_json::Value>>>,
    cursor: crate::adapters::project_event_store::SessionStreamCursor,
    project_revision: crate::adapters::file_revision::FileRevision,
}

fn stage_error(error: impl std::fmt::Display) -> AgentLoopError {
    AgentLoopError::HistoryCheckpointCommit {
        message: error.to_string(),
    }
}

impl TaskContextRuntime<'_> {
    pub(super) fn new(session: &DurableChatSession) -> TaskContextRuntime<'_> {
        TaskContextRuntime {
            session,
            prepared: None,
            diagnostic: false,
            automatic_context: false,
            selection_provider: None,
        }
    }
    pub(super) fn with_diagnostics(mut self, enabled: bool) -> Self {
        self.diagnostic = enabled;
        self
    }
    pub(super) fn with_selection_provider(
        mut self,
        provider: (
            std::sync::Arc<dyn crate::ports::model::ModelProvider>,
            crate::domain::profile::AgentModelProfile,
        ),
        automatic_context: bool,
    ) -> Self {
        self.selection_provider = Some(provider);
        self.automatic_context = automatic_context;
        self
    }
    fn current_memory(&self) -> Result<Vec<crate::domain::session::TaskMemoryDocument>, ChatError> {
        if self.session.isolation().is_some() {
            return Ok(self.session.knowledge()?.cards().collect());
        }
        let mut documents = super::context::load_task_memory(
            &self.session.project,
            &self.session.binding,
            &mut *self
                .session
                .memory_cache
                .lock()
                .map_err(|_| std::io::Error::other("Memory cache lock poisoned"))?,
        )?;
        documents.extend(self.session.knowledge()?.cards());
        Ok(documents)
    }
    pub(super) fn restore_after_resume<Provider: crate::ports::model::ModelProvider + ?Sized>(
        &self,
        agent: &mut crate::app::agent_loop::AgentLoop<
            '_,
            '_,
            Provider,
            crate::adapters::tools::ToolRegistry,
        >,
    ) -> Result<(), ChatError> {
        let restored = self.session.with_projection(|projection, _, _| {
            let validated_source = projection.take_resume_source();
            let retained_events = projection.take_resume_events();
            let current_hash = projection.event_hash();
            let state = projection.state();
            let Some((selection_event, selection)) = state.latest_task_context_selection() else {
                return Ok(None);
            };
            let events = match retained_events {
                Some(events) => events,
                None => crate::adapters::project_event_store::read_existing_session_events(
                    &self.session.project,
                    &self.session.session_id,
                )?,
            };
            let project_events =
                crate::adapters::project_event_store::read_existing_research_events(
                    &self.session.project,
                )?;
            let end =
                events.partition_point(|event| event.sequence <= selection.source.watermark());
            let project_end = project_events.partition_point(|event| {
                event.sequence.get() <= selection.source.project_stream_watermark()
            });
            let (actual, source_state) = match validated_source {
                Some(source) if source.0 == selection.source => {
                    if SessionSourceIdentity::project_hash_for_events(
                        &project_events[..project_end],
                    )? != selection.source.project_stream_hash()
                    {
                        return Err(ChatError::CompactionSummarySource {
                            message: "resumed task Research prefix changed".to_owned(),
                        });
                    }
                    source
                }
                _ => SessionSourceIdentity::from_events(
                    self.session.project.project_id().clone(),
                    &events[..end],
                    &project_events[..project_end],
                )?,
            };
            if actual != selection.source {
                return Err(ChatError::CompactionSummarySource {
                    message: "resumed task source prefix changed".to_owned(),
                });
            }
            let bytes = self
                .session
                .artifacts
                .read_blob(&selection.capture_blob)
                .map_err(|error| ChatError::CompactionSummarySource {
                    message: format!("task context capture read failed: {error}"),
                })?;
            let capture: TaskContextCapture = serde_json::from_slice(&bytes).map_err(|error| {
                ChatError::CompactionSummarySource {
                    message: format!("task context capture is invalid: {error}"),
                }
            })?;
            let research_units = if capture.compile.research_enabled {
                let read = self.session.project_read(state)?;
                source_state.task_research_units(
                    selection.source.project_stream_hash(),
                    &capture.compile,
                    &project_events[..project_end],
                    read.references(),
                    &selection.selected_research,
                )?
            } else {
                Vec::new()
            };
            crate::app::agent_loop::compile_captured_task_context(
                &source_state,
                &capture,
                selection,
                events[..end].iter(),
                &research_units,
            )?;
            let (history, selected_summary) =
                state.task_resume_projection(selection_event, selection, &events, None)?;
            let constraints = source_state.constraint_contents(selection)?;
            let excerpts = source_state.excerpt_contents(selection)?;
            let progress = source_state.selected_task_progress(
                selection,
                &crate::app::context_read::history_navigation_excerpt,
            )?;
            let core = capture.common.fragments()?.into_iter().find(|fragment| {
                fragment.source()
                    == crate::domain::context::ContextFragmentSource::ProjectMemoryCore
            });
            Ok(Some((
                TaskResumeMaterial {
                    selection: selection.clone(),
                    history,
                    constraints,
                    excerpts,
                    progress,
                    research_units,
                    memory: capture.memory.clone(),
                },
                core,
                selected_summary,
                current_hash,
            )))
        })?;
        if let Some((material, core, summary, source_hash)) = restored {
            agent.restore_task_context_for_compaction(
                material,
                core.as_ref(),
                summary,
                &source_hash,
            )?;
        }
        Ok(())
    }

    /// Called only inside `with_projection`, which synchronizes the validated
    /// Session prefix before checking newly appended selection events.
    // Borrow the three existing source components without another wrapper type.
    #[allow(clippy::type_complexity)]
    fn verify_source(
        &self,
        prepared: &TaskContextPrepared,
        store: &crate::adapters::project_event_store::JsonlEventStore<'_>,
    ) -> Result<
        (
            &crate::domain::session::SessionState,
            &TaskContextCapture,
            &[std::sync::Arc<crate::domain::events::EventEnvelope<serde_json::Value>>],
        ),
        ChatError,
    > {
        let cached = self
            .prepared
            .as_ref()
            .filter(|cached| cached.source == prepared.source)
            .ok_or_else(|| ChatError::CompactionSummarySource {
                message: "task selection prepared source is absent".to_owned(),
            })?;
        let project_path = self.session.project.research_stream_path_existing()?;
        if crate::adapters::file_revision::FileRevision::of(&std::fs::metadata(project_path)?)?
            != cached.project_revision
        {
            return Err(ChatError::CompactionSummarySource {
                message: "task selection source prefix changed".to_owned(),
            });
        }
        for event in store.read_prepared_suffix(&cached.cursor)? {
            match SessionEvent::decode(&event.event_type, &event.payload)? {
                SessionEvent::RequestAuditRecorded { manifest }
                    if manifest.provider_session().is_some_and(|scope| {
                        scope
                            .id
                            .to_string()
                            .starts_with(&format!("task-selection:{}:", prepared.capture_event_id))
                    }) => {}
                SessionEvent::TaskSelectionSampleRecorded { sample }
                    if sample.capture_event_id == prepared.capture_event_id
                        && sample.source == prepared.source => {}
                SessionEvent::TaskSelectionUsageRecorded {
                    capture_event_id,
                    provider_session,
                    ..
                } if capture_event_id == prepared.capture_event_id
                    && provider_session
                        .id
                        .to_string()
                        .starts_with(&format!("task-selection:{}:", prepared.capture_event_id)) => {
                }
                SessionEvent::ModelUsageRecorded {
                    provider_session, ..
                } if provider_session
                    .id
                    .to_string()
                    .starts_with(&format!("task-selection:{}:", prepared.capture_event_id)) => {}
                _ => {
                    return Err(ChatError::CompactionSummarySource {
                        message: "task selection source has an unexpected durable suffix"
                            .to_owned(),
                    });
                }
            }
        }
        let capture = &cached.capture;
        if capture.schema_version != 2
            || capture.candidate_policy_version
                != crate::domain::session::TASK_CANDIDATE_POLICY_VERSION
            || capture.candidates != prepared.candidates
            || capture.expansion != prepared.expansion
            || self.current_memory()? != capture.memory
        {
            return Err(ChatError::CompactionSummarySource {
                message: "task selection candidates do not match the frozen source".to_owned(),
            });
        }
        Ok((&cached.state, capture, &cached.events))
    }

    fn research_units(
        &self,
        state: &crate::domain::session::SessionState,
        prepared: &TaskContextPrepared,
        capture: &TaskContextCapture,
        decision: &TaskSelectionDecision,
    ) -> Result<Vec<crate::domain::task_context_research::ResearchTaskUnit>, ChatError> {
        let mut selected = prepared
            .candidates
            .context
            .iter()
            .filter_map(|candidate| {
                candidate
                    .research_ref
                    .as_ref()
                    .filter(|_| {
                        decision
                            .required_context_refs
                            .contains(&candidate.reference)
                    })
                    .cloned()
            })
            .collect::<Vec<_>>();
        selected.extend(
            state
                .selected_summary_research_refs(decision, prepared.source.project_stream_hash())?,
        );
        selected.sort();
        selected.dedup();
        if !capture.compile.research_enabled {
            return Ok(Vec::new());
        }
        let read = self.session.project_read(state)?;
        let end = read.events.partition_point(|event| {
            event.sequence.get() <= prepared.source.project_stream_watermark()
        });
        let actual = SessionSourceIdentity::project_hash_for_events(&read.events[..end])?;
        if end != read.events.len() || actual != prepared.source.project_stream_hash() {
            return Err(ChatError::CompactionSummarySource {
                message: "Research source changed before expansion".to_owned(),
            });
        }
        let research = read.research_state();
        crate::domain::task_context_research::resolve_selection(
            research,
            read.references(),
            prepared.source.project_stream_hash(),
            &selected,
        )
        .map_err(|error| ChatError::CompactionSummarySource {
            message: format!("Research source dependency expansion failed: {error}"),
        })
    }
}

impl TaskContextStage for TaskContextRuntime<'_> {
    fn report_selection(&mut self, message: &str) {
        console_println!("[task selection] {message}");
    }

    fn fallback_decision(
        &mut self,
        prepared: &TaskContextPrepared,
    ) -> Result<(Option<EventId>, TaskSelectionDecision), AgentLoopError> {
        self.session
            .with_projection(|_, store, _| {
                let (state, _, _) = self.verify_source(prepared, store)?;
                Ok(state.deterministic_task_fallback(&prepared.input_ref, &prepared.candidates)?)
            })
            .map_err(stage_error)
    }

    fn control_directory(&self) -> &'static str {
        self.session.project.control_directory_name()
    }

    fn current_protected_context(
        &mut self,
    ) -> Result<crate::domain::session::ProtectedOperatorContext, AgentLoopError> {
        self.session
            .with_projection(|projection, _, _| {
                Ok(projection.state().current_protected_operator_context()?)
            })
            .map_err(stage_error)
    }

    fn refresh_decision(
        &mut self,
        prepared: &TaskContextPrepared,
    ) -> Result<TaskRefreshDecision, AgentLoopError> {
        self.session
            .with_projection(|_, store, _| {
                let (state, _, _) = self.verify_source(prepared, store)?;
                let (id, decision) = state.deterministic_task_refresh(
                    &prepared.input_ref,
                    &prepared.candidates,
                    true,
                    crate::domain::session::TASK_REQUEST_PROOF_VERSION,
                )?;
                let previous = state
                    .latest_task_context_selection()
                    .ok_or(AgentLoopError::ContextStateMismatch)?
                    .1
                    .clone();
                Ok(TaskRefreshDecision {
                    prior_event_id: id,
                    prior: previous,
                    decision,
                })
            })
            .map_err(stage_error)
    }

    fn prepare(
        &mut self,
        common: CompactionContextCapture,
        compile: crate::domain::session::TaskCompileCapture,
        input: &EventId,
        expansion: Option<TaskSelectionDecision>,
        source_refresh: bool,
    ) -> Result<TaskContextPrepared, AgentLoopError> {
        let timing = super::timing::TurnTiming::new(self.diagnostic);
        timing.checkpoint("task_prepare_start");
        // Acquire before the projection lock: building the source index itself
        // verifies and advances that projection.
        let source_index = if source_refresh {
            None
        } else {
            Some(
                super::context_read::index::ColdIndex::acquire(self.session)
                    .map_err(stage_error)?,
            )
        };
        timing.checkpoint("task_source_index");
        let mut task_cache = source_index
            .as_ref()
            .map(|source| super::task_index::update(self.session, source))
            .transpose()
            .map_err(stage_error)?;
        timing.checkpoint("task_postings_ready");
        let result = (|| {
            let navigation_source =
                if let Some(index) = task_cache.as_mut().and_then(|cache| cache.as_mut()) {
                    // Snapshot under the short writer lease, then build and wait
                    // for derived posting backpressure after releasing that lease.
                    let state = self.session.durable_state()?;
                    let last = state
                        .history_items_with_event_ids()
                        .last()
                        .map(|(id, _)| id.as_str());
                    if !index.matches(state.history().items().len(), last) {
                        return Err(ChatError::CompactionSummarySource {
                            message: "task index source changed before candidate preparation"
                                .to_owned(),
                        });
                    }
                    index.update_navigation(&state, input)?;
                    Some(state.next_event_sequence()?)
                } else {
                    None
                };
            self.session
                .with_projection(|projection, store, stream_id| {
                    if let Some(sequence) = navigation_source
                        && sequence != projection.next_event_sequence()?
                    {
                        return Err(ChatError::CompactionSummarySource {
                            message: "task navigation source changed during index preparation"
                                .to_owned(),
                        });
                    }
                    let state = projection.state();
                    let navigation = task_cache.as_mut().and_then(|cache| cache.as_mut());
                    let postings = |card: bool, key: &str, before: usize, limit: usize| {
                        navigation
                            .as_ref()
                            .expect("ranked selection has an index")
                            .posting(card, key, before, limit)
                            .map_err(|error| crate::domain::session::SessionError::TaskContext {
                                message: format!("task posting read failed: {error}"),
                            })
                    };
                    let view = navigation.as_ref().map(|index| index.view(state));
                    if compile.research_enabled
                        != projection
                            .state()
                            .agent_definition_binding()
                            .is_some_and(|binding| binding.definition().research().is_some())
                    {
                        return Err(ChatError::CompactionSummarySource {
                            message: "Research capture does not match the bound AgentDefinition"
                                .to_owned(),
                        });
                    }
                    let project_path = self.session.project.research_stream_path_existing()?;
                    let project_revision = crate::adapters::file_revision::FileRevision::of(
                        &std::fs::metadata(&project_path)?,
                    )?;
                    let read = self.session.project_read_for_sampling(projection.state())?;
                    let project_events = read.events.as_slice();
                    let project_hash = read.project_hash.clone();
                    let (research_candidates, research_omitted) = if compile.research_enabled {
                        projection.state().task_research_candidates_from_state(
                            self.session.project.project_id().as_str(),
                            input,
                            &project_hash,
                            read.research_state(),
                            read.references(),
                            expansion.as_ref(),
                            source_refresh,
                        )?
                    } else {
                        (Vec::new(), 0)
                    };
                    let memory = self.current_memory()?;
                    let mut candidates = projection.state().task_selection_candidates_with_index(
                        self.session.project.project_id().as_str(),
                        input,
                        &common,
                        &research_candidates,
                        research_omitted,
                        &memory,
                        expansion.as_ref(),
                        source_refresh,
                        crate::domain::session::TASK_CANDIDATE_POLICY_VERSION,
                        &crate::app::context_read::history_navigation_excerpt,
                        if navigation.is_some() {
                            Some(&postings)
                        } else {
                            None
                        },
                        view.as_ref().map(|value| {
                            value as &dyn crate::domain::session::TaskNavigationAccess
                        }),
                    )?;
                    // A new hosted Chat with no selectable sources already has a
                    // unique focus. Current images stay attached to this input.
                    let local = self.automatic_context
                        && !source_refresh
                        && expansion.is_none()
                        && compile.turn_history_start == 0
                        && candidates.tasks.is_empty()
                        && candidates.context.is_empty()
                        && candidates.gaps.is_empty();
                    let source_refresh = source_refresh || local;
                    projection
                        .state()
                        .append_current_visual_candidates(input, &mut candidates)?;
                    crate::app::agent_loop::fit_core_preview(
                        &mut candidates,
                        &common,
                        &compile,
                        expansion.as_ref(),
                    )?;
                    timing.checkpoint("task_candidates_ready");
                    let capture = TaskContextCapture {
                        schema_version: 2,
                        candidate_policy_version:
                            crate::domain::session::TASK_CANDIDATE_POLICY_VERSION,
                        common,
                        candidates: candidates.clone(),
                        expansion: expansion.clone(),
                        source_refresh,
                        compile,
                        research_candidates,
                        research_omitted,
                        memory,
                    };
                    capture.common.fragments()?;
                    let bytes = serde_json::to_vec(&capture).map_err(|error| {
                        ChatError::CompactionSummarySource {
                            message: error.to_string(),
                        }
                    })?;
                    let blob = self
                        .session
                        .artifacts
                        .publish_bytes(&bytes)
                        .map_err(|error| ChatError::CompactionSummarySource {
                            message: format!("task context capture publication failed: {error}"),
                        })?
                        .blob_id;
                    let sequence = store.next_sequence()?;
                    let id = event_id(
                        self.session.project.project_id(),
                        &self.session.session_id,
                        sequence.get(),
                        "task-context-capture",
                    );
                    let event = SessionEvent::TaskContextCaptured {
                        blob_id: blob.clone(),
                    }
                    .into_envelope(
                        id.clone(),
                        stream_id,
                        sequence,
                        occurred_at(),
                    )?;
                    projection
                        .append(store, event)
                        .map_err(ChatError::from_session_append)?;
                    let source = projection.task_source_identity(
                        self.session.project.project_id().clone(),
                        project_events
                            .last()
                            .map_or(0, |event| event.sequence.get()),
                        project_hash,
                    )?;
                    let state = projection.state().clone();
                    let events = projection.task_source_events().to_vec();
                    let samples_used = projection.state().task_selection_sample_count(input);
                    if !events.iter().any(|event| &event.event_id == input) {
                        return Err(ChatError::CompactionSummarySource {
                            message: "task input Event is absent from its prepared source"
                                .to_owned(),
                        });
                    }
                    if crate::adapters::file_revision::FileRevision::of(&std::fs::metadata(
                        &project_path,
                    )?)? != project_revision
                    {
                        return Err(ChatError::CompactionSummarySource {
                            message: "Research source changed during task preparation".to_owned(),
                        });
                    }
                    let cached = PreparedSource {
                        source: source.clone(),
                        state,
                        capture,
                        events,
                        cursor: store.projection_cursor(),
                        project_revision,
                    };
                    timing.checkpoint("task_source_ready");
                    Ok((
                        TaskContextPrepared {
                            local,
                            source,
                            capture_event_id: id,
                            capture_blob: blob,
                            input_ref: input.clone(),
                            candidates,
                            samples_used,
                            expansion,
                        },
                        cached,
                    ))
                })
        })();
        if let Some(index) = task_cache.as_ref().and_then(|cache| cache.as_ref()) {
            super::timing::task_index_work(self.diagnostic, &index.stats().map_err(stage_error)?);
        } else {
            timing.checkpoint("task_refresh_dependencies");
        }
        if result.is_err()
            && let Some(cache) = task_cache.as_mut()
        {
            **cache = None;
        }
        let (prepared, cached) = result.map_err(stage_error)?;
        self.prepared = Some(cached);
        Ok(prepared)
    }

    fn record_attempt(&mut self, attempt: RequestAuditAttempt) -> Result<EventId, AgentLoopError> {
        self.session
            .record_request_audit_manifest(attempt, None)
            .map(|manifest| manifest.audit_event_id().clone())
            .map_err(stage_error)
    }

    fn record_completed_usage(
        &mut self,
        capture: &EventId,
        audit: &EventId,
        scope: &ProviderSessionRef,
        usage: crate::domain::model::ModelUsage,
    ) -> Result<(), AgentLoopError> {
        self.session
            .record_task_selection_usage(capture, audit, scope, usage)
            .map_err(stage_error)
    }

    fn selection_provider(
        &self,
    ) -> Option<(
        std::sync::Arc<dyn crate::ports::model::ModelProvider>,
        Option<crate::domain::profile::AgentModelProfile>,
    )> {
        self.selection_provider
            .as_ref()
            .map(|(provider, profile)| (provider.clone(), Some(profile.clone())))
    }

    fn record_sample(
        &mut self,
        prepared: &TaskContextPrepared,
        scope: &ProviderSessionRef,
        output: &TaskSelectionSampleOutput,
    ) -> Result<EventId, AgentLoopError> {
        let sample = TaskSelectionSample {
            schema_version: if output.decision.is_none() || prepared.samples_used >= 2 {
                3
            } else if output.rejection.is_some() {
                2
            } else {
                1
            },
            source: prepared.source.clone(),
            capture_event_id: prepared.capture_event_id.clone(),
            capture_blob: prepared.capture_blob.clone(),
            input_ref: prepared.input_ref.clone(),
            audit_event_id: output.audit_event_id.clone(),
            provider_session: scope.clone(),
            decision: output.decision.clone(),
            rejection: if output.decision.is_none() || prepared.samples_used >= 2 {
                output.rejection.clone()
            } else {
                None
            },
        };
        let id =
            self.session
                .with_projection(|projection, store, stream_id| {
                    self.verify_source(prepared, store)?;
                    let sequence = store.next_sequence()?;
                    let id = event_id(
                        self.session.project.project_id(),
                        &self.session.session_id,
                        sequence.get(),
                        "task-selection-sample",
                    );
                    let event = SessionEvent::TaskSelectionSampleRecorded { sample }
                        .into_envelope(id.clone(), stream_id, sequence, occurred_at())?;
                    projection
                        .append(store, event)
                        .map_err(ChatError::from_session_append)?;
                    Ok(id)
                })
                .map_err(stage_error)?;
        Ok(id)
    }

    fn selection(
        &mut self,
        prepared: &TaskContextPrepared,
        sample_event_id: Option<EventId>,
        decision: TaskSelectionDecision,
    ) -> Result<TaskSelectionMaterial, AgentLoopError> {
        self.session
            .with_projection(|projection, store, _| {
                let (source_state, capture, events) = self.verify_source(prepared, store)?;
                let research_units =
                    self.research_units(source_state, prepared, capture, &decision)?;
                let (selection, _) = projection.state().prepare_task_selection(
                    prepared.source.clone(),
                    prepared.capture_event_id.clone(),
                    prepared.capture_blob.clone(),
                    prepared.input_ref.clone(),
                    sample_event_id,
                    &prepared.candidates,
                    &research_units,
                    &capture.compile.live_processes,
                    decision,
                )?;
                let constraints = projection.state().constraint_contents(&selection)?;
                let excerpts = projection.state().excerpt_contents(&selection)?;
                let progress = source_state.selected_task_progress(
                    &selection,
                    &crate::app::context_read::history_navigation_excerpt,
                )?;
                let history = source_state.task_resume_history(
                    &selection.selected_history,
                    events.iter().map(AsRef::as_ref),
                    selection.request_proof_version,
                )?;
                Ok(TaskSelectionMaterial {
                    selection,
                    history,
                    constraints,
                    excerpts,
                    progress,
                    research_units,
                    memory: capture.memory.clone(),
                })
            })
            .map_err(stage_error)
    }

    fn commit(
        &mut self,
        compiled: crate::app::agent_loop::CompiledTaskSelection,
    ) -> Result<(), AgentLoopError> {
        let selection = compiled.into_selection();
        self.session
            .with_projection(|projection, store, stream_id| {
                let cached = self
                    .prepared
                    .as_ref()
                    .ok_or(AgentLoopError::ContextStateMismatch)?;
                let prepared = TaskContextPrepared {
                    local: selection.continues_locally(),
                    source: selection.source.clone(),
                    capture_event_id: selection.capture_event_id.clone(),
                    capture_blob: selection.capture_blob.clone(),
                    input_ref: selection.input_ref.clone(),
                    candidates: cached.capture.candidates.clone(),
                    samples_used: projection
                        .state()
                        .task_selection_sample_count(&selection.input_ref),
                    expansion: cached.capture.expansion.clone(),
                };
                self.verify_source(&prepared, store)?;
                let measure = self.diagnostic && selection.refresh_of.is_none();
                let sequence = store.next_sequence()?;
                let event = SessionEvent::TaskContextSelected { selection }.into_envelope(
                    event_id(
                        self.session.project.project_id(),
                        &self.session.session_id,
                        sequence.get(),
                        "task-context-selected",
                    ),
                    stream_id,
                    sequence,
                    occurred_at(),
                )?;
                projection
                    .append(store, event)
                    .map_err(ChatError::from_session_append)?;
                if measure && let Some(stream) = crate::chat_display::JsonLines::current() {
                    let (_, adopted) = projection
                        .state()
                        .latest_task_context_selection()
                        .ok_or(AgentLoopError::ContextStateMismatch)?;
                    let mut offered = 0;
                    let mut offered_bytes = 0;
                    let mut selected = 0;
                    let mut selected_bytes = 0;
                    for row in &cached.capture.memory {
                        if let crate::domain::session::TaskMemoryDocument::Knowledge {
                            content,
                            ..
                        } = row
                        {
                            offered += 1;
                            offered_bytes += content.len();
                            if adopted.selected_memory.contains(&row.reference()) {
                                selected += 1;
                                selected_bytes += content.len();
                            }
                        }
                    }
                    if offered > 0 {
                        // The selection is already durable. Report measurements
                        // through the counted diagnostic channel, outside its result.
                        stream.preview(crate::chat_display::Event::KnowledgeSelection {
                            offered,
                            selected,
                            offered_bytes,
                            selected_bytes,
                        });
                    }
                }
                Ok(())
            })
            .map_err(stage_error)
    }
}
