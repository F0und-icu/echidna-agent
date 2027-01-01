//! Finite source partition and merge planning for tool-free handoffs.

use std::collections::BTreeMap;

use crate::app::agent_loop::{AgentLoop, AgentLoopError};
use crate::domain::events::EventId;
use crate::domain::session::{
    CompactionSourceEntry, CompactionSourceNode, CompactionSourceNodeInput, CompactionSourcePlan,
    CompactionSourceRange, SessionSourceIdentity,
};
use crate::ports::artifact::ArtifactStore;
use crate::ports::model::ModelProvider;

use super::ChatError;

impl super::DurableChatSession {
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn sample_compaction_graph<Provider: ModelProvider + ?Sized>(
        &self,
        agent: &AgentLoop<'_, '_, Provider, crate::adapters::tools::ToolRegistry>,
        request: &super::compaction::CompactionRequestContext<'_>,
        capture: &crate::domain::session::CompactionContextCapture,
        source: &SessionSourceIdentity,
        cursor: &crate::adapters::project_event_store::SessionStreamCursor,
        goal: &str,
        references: &[EventId],
        entries: &[CompactionSourceEntry],
        contents: &[String],
        selection_event: Option<&EventId>,
        byte_limit: usize,
        output_limit: usize,
        reserve_continuation: bool,
    ) -> Result<crate::domain::session::VerifiedCompactionGraph, ChatError> {
        let max_id = super::event_id(
            self.project.project_id(),
            &self.session_id,
            u64::MAX,
            "compaction-sample",
        );
        let provider = request.composition.compaction_provider().0;
        let plan = plan(
            capture,
            source,
            entries,
            contents,
            selection_event,
            references,
            output_limit,
            &max_id,
            &request.cancellation,
        )
        .await?;
        if let Some(remaining) = request.budget.remaining()
            && remaining < plan.nodes().len() + usize::from(reserve_continuation)
        {
            return Err(AgentLoopError::ModelRequestLimit {
                limit: request
                    .budget
                    .limit()
                    .expect("bounded remaining has a limit"),
            }
            .into());
        }
        let bytes =
            serde_json::to_vec(&plan).map_err(|error| ChatError::CompactionSummarySource {
                message: error.to_string(),
            })?;
        let blob_id = self
            .artifacts
            .publish_bytes(&bytes)
            .map_err(|error| ChatError::CompactionSummarySource {
                message: format!("compaction plan publication failed: {error}"),
            })?
            .blob_id;
        let mut outputs = BTreeMap::<String, (EventId, String)>::new();
        let mut expected_inputs = BTreeMap::new();
        let mut accepted_audits = Vec::new();
        let mut root = None;
        for (index, node) in plan.nodes().iter().enumerate() {
            if request.cancellation.is_cancelled() {
                return Err(AgentLoopError::CompactionCancelled.into());
            }
            let children = match &node.input {
                CompactionSourceNodeInput::Source(_) => BTreeMap::new(),
                CompactionSourceNodeInput::Merge(ids) => ids
                    .iter()
                    .map(|id| (id.clone(), outputs[id].clone()))
                    .collect(),
            };
            let source_data = plan.render_node(&node.id, contents, &children)?;
            let expected = crate::app::agent_loop::compile_captured_compaction_source(
                capture,
                source,
                &source_data,
                references,
                node.output_limit,
                node.is_root,
            )?;
            if node.template_hash.as_deref()
                != Some(
                    crate::domain::session::node_template_hash(
                        expected.model_input_ref(),
                        expected.delivery_map(),
                        &source_data,
                    )?
                    .as_str(),
                )
            {
                return Err(ChatError::CompactionSummarySource {
                    message: "compaction node fixed request template changed after planning"
                        .to_owned(),
                });
            }
            expected_inputs.insert(
                node.id.clone(),
                (expected.model_input(), expected.delivery_map().clone()),
            );
            let mut attempts = Vec::new();
            let mut record = |attempt| {
                self.record_request_audit_manifest(attempt, None)
                    .map(|manifest| {
                        let id = manifest.audit_event_id().clone();
                        attempts.push(id.clone());
                        id
                    })
                    .map_err(ChatError::into_request_audit_agent_loop_error)
            };
            let output = agent
                .sample_compaction(
                    crate::app::agent_loop::CompactionSampleInput {
                        provider,
                        agent_model_profile: Some(request.composition.compaction_provider().1),
                        source,
                        source_data,
                        current_goal: goal.to_owned(),
                        references: references.to_vec(),
                        byte_limit,
                        request_budget: request.budget,
                        reserve_requests: plan.nodes().len() - index - 1
                            + usize::from(reserve_continuation),
                        cancellation: request.cancellation.clone(),
                        audit_context: request.audit,
                        graph: crate::app::agent_loop::CompactionGraphSample {
                            capture,
                            plan: &plan,
                            plan_blob_id: blob_id.clone(),
                            node_id: &node.id,
                        },
                    },
                    &mut record,
                )
                .await?;
            if request.cancellation.is_cancelled() {
                return Err(AgentLoopError::CompactionCancelled.into());
            }
            let sample_id = self.with_projection(|projection, store, stream_id| {
                // The live cursor assumes append-only writes. Check the frozen
                // source bytes before accepting a sample or paying for a merge.
                crate::adapters::project_event_store::verify_session_checkpoint(
                    &self.project,
                    &self.session_id,
                    &cursor.checkpoint(),
                )?;
                let events = store.read_prepared_suffix(cursor)?;
                let project_events =
                    crate::adapters::project_event_store::read_existing_research_events(
                        &self.project,
                    )?;
                source.validate_graph_pending(
                    &events,
                    &project_events,
                    &blob_id,
                    &plan,
                    &node.id,
                    &attempts,
                )?;
                let sequence = store.next_sequence()?;
                let id = super::event_id(
                    self.project.project_id(),
                    &self.session_id,
                    sequence.get(),
                    "compaction-sample",
                );
                let event = crate::domain::session::SessionEvent::CompactionSampleRecorded {
                    sample: output.sample.clone(),
                }
                .into_envelope(
                    id.clone(),
                    stream_id,
                    sequence,
                    super::occurred_at(),
                )?;
                projection
                    .append(store, event)
                    .map_err(ChatError::from_session_append)?;
                Ok(id)
            })?;
            if let Some(usage) = output.usage {
                self.record_model_usage(
                    output.sample.audit_event_id(),
                    output.sample.provider_session(),
                    usage,
                )?;
            }
            accepted_audits.push(output.sample.audit_event_id().clone());
            let (_, _, _, raw) = output
                .sample
                .graph_node()
                .expect("validated sample carries graph output");
            outputs.insert(node.id.clone(), (sample_id.clone(), raw.to_owned()));
            if node.is_root {
                root = Some((sample_id, output.sample));
            }
        }
        let (id, _) = root.expect("validated graph has one root");
        self.with_projection(|projection, _, stream_id| {
            let actual = self.artifacts.read_blob(&blob_id).map_err(|error| {
                ChatError::CompactionSummarySource {
                    message: format!("compaction plan read failed: {error}"),
                }
            })?;
            if actual != bytes {
                return Err(ChatError::CompactionSummarySource {
                    message: "compaction plan Blob bytes differ from its source plan".to_owned(),
                });
            }
            let events = crate::adapters::project_event_store::read_existing_session_events(
                &self.project,
                &self.session_id,
            )?;
            let project_events =
                crate::adapters::project_event_store::read_existing_research_events(&self.project)?;
            source.validate_graph_sampling_suffix(&events, &project_events, &id)?;
            let service = crate::app::request_audit::RequestAuditService::new(
                &self.artifacts,
                crate::domain::request_audit::RequestAuditBinding::new(
                    self.project.project_id().clone(),
                    stream_id,
                )?,
            );
            let mut proofs = BTreeMap::new();
            for audit_id in &accepted_audits {
                let audit = projection
                    .state()
                    .request_audits()
                    .iter()
                    .find(|audit| audit.audit_event_id() == audit_id)
                    .ok_or(ChatError::RuntimeHistoryMismatch)?;
                let proof = service
                    .reconstruct_full_logical(audit)
                    .map_err(|error| ChatError::CompactionSummarySource {
                        message: format!("compaction audit reconstruction failed: {error:?}"),
                    })?
                    .ok_or_else(|| ChatError::CompactionSummarySource {
                        message: "compaction audit has no full verified input".to_owned(),
                    })?;
                proofs.insert(audit_id.clone(), proof);
            }
            let graph = plan.verify_model_node_audits(
                &blob_id,
                contents,
                &events,
                &project_events,
                None,
                &proofs,
                &expected_inputs,
                capture,
                projection
                    .state()
                    .latest_compaction()
                    .and_then(|prior| projection.compaction_source_for(prior.summary()))
                    .and_then(|facts| facts.verified_graph()),
            )?;
            crate::app::session::verify_compaction_source_blobs(&graph, &self.artifacts)?;
            Ok(graph)
        })
    }
}

/// Split only the leaf that failed preflight. Source offsets are bytes, but
/// both children must be nonempty and every excerpt must remain valid UTF-8.
fn split_source(
    ranges: &mut Vec<CompactionSourceRange>,
    contents: &[String],
) -> Result<Vec<CompactionSourceRange>, ChatError> {
    let count = ranges.len();
    let total = ranges.iter().map(|r| r.end - r.start).sum::<usize>();
    let mut remaining = total / 2;
    for (index, range) in ranges.iter_mut().enumerate() {
        let text = &contents[range.entry][range.start..range.end];
        if remaining >= text.len() {
            remaining -= text.len();
            continue;
        }
        let mut split = text.floor_char_boundary(remaining);
        if split == 0 && index == 0 {
            split = text.ceil_char_boundary(1);
        }
        if split == text.len() && index + 1 == count {
            return Err(AgentLoopError::CompactionSummaryRejected {
                reason: "a minimum source interval cannot fit a handoff request".to_owned(),
            }
            .into());
        }
        if split == 0 || split == text.len() {
            return Ok(ranges.split_off(index + usize::from(split != 0)));
        }
        let mut tail = range.clone();
        range.end = range.start + split;
        tail.start = range.end;
        let mut right = ranges.split_off(index + 1);
        right.insert(0, tail);
        return Ok(right);
    }
    unreachable!("nonempty source leaf contains its midpoint")
}

async fn build_plan(
    source: &SessionSourceIdentity,
    entries: &[CompactionSourceEntry],
    contents: &[String],
    selection_event: Option<&EventId>,
    sources: &[Vec<CompactionSourceRange>],
    output_limit: usize,
    cancellation: &crate::app::cancellation::AgentCancellation,
) -> Result<CompactionSourcePlan, ChatError> {
    let mut nodes = Vec::new();
    let mut level = Vec::new();
    for ranges in sources {
        tokio::task::yield_now().await;
        if cancellation.is_cancelled() {
            return Err(AgentLoopError::CompactionCancelled.into());
        }
        let id = format!("source-{}", nodes.len());
        nodes.push(CompactionSourceNode {
            id: id.clone(),
            input: CompactionSourceNodeInput::Source(ranges.clone()),
            is_root: false,
            output_limit,
            template_hash: None,
        });
        level.push(id);
    }
    while level.len() > 1 {
        tokio::task::yield_now().await;
        if cancellation.is_cancelled() {
            return Err(AgentLoopError::CompactionCancelled.into());
        }
        let mut next = Vec::new();
        for group in level.chunks(2) {
            if group.len() == 1 {
                next.push(group[0].clone());
                continue;
            }
            let id = format!("merge-{}", nodes.len());
            nodes.push(CompactionSourceNode {
                id: id.clone(),
                input: CompactionSourceNodeInput::Merge(group.to_vec()),
                is_root: false,
                output_limit,
                template_hash: None,
            });
            next.push(id);
        }
        level = next;
    }
    nodes.last_mut().expect("non-empty source tree").is_root = true;
    let plan = CompactionSourcePlan::new(source.clone(), entries.to_vec(), nodes, contents)?;
    Ok(match selection_event {
        Some(event) => plan.with_task_selection(event.clone(), contents)?,
        None => plan,
    })
}

/// Build the entire finite tree and check the actual encoded IR for every
/// source node and worst-case-sized child output before any model admission.
#[allow(clippy::too_many_arguments)]
pub(super) async fn plan(
    capture: &crate::domain::session::CompactionContextCapture,
    source: &SessionSourceIdentity,
    entries: &[CompactionSourceEntry],
    contents: &[String],
    selection_event: Option<&EventId>,
    references: &[EventId],
    byte_limit: usize,
    maximum_event_id: &EventId,
    cancellation: &crate::app::cancellation::AgentCancellation,
) -> Result<CompactionSourcePlan, ChatError> {
    let minimum_output = capture.mode(true).minimum_handoff_bytes();
    let mut output_limit = byte_limit;
    if output_limit < minimum_output {
        return Err(AgentLoopError::CompactionSummaryRejected {
            reason: "summary envelope cannot hold the minimum handoff".to_owned(),
        }
        .into());
    }
    let ranges = entries
        .iter()
        .enumerate()
        .filter(|(_, entry)| !entry.protected_exact && entry.byte_len > 0)
        .map(|(entry, item)| CompactionSourceRange {
            entry,
            start: 0,
            end: item.byte_len,
        })
        .collect::<Vec<_>>();
    if ranges.is_empty() {
        return Err(ChatError::CompactionNotUseful);
    }
    let mut sources = vec![ranges];
    loop {
        let plan = build_plan(
            source,
            entries,
            contents,
            selection_event,
            &sources,
            output_limit,
            cancellation,
        )
        .await?;
        let mut failed_sources = Vec::new();
        let mut merge_failed = false;
        let mut templates = BTreeMap::new();
        for (index, node) in plan.nodes().iter().enumerate() {
            tokio::task::yield_now().await;
            if cancellation.is_cancelled() {
                return Err(AgentLoopError::CompactionCancelled.into());
            }
            let mut children = BTreeMap::new();
            if let CompactionSourceNodeInput::Merge(ids) = &node.input {
                for id in ids {
                    let child = plan
                        .nodes()
                        .iter()
                        .find(|candidate| &candidate.id == id)
                        .expect("validated tree has child");
                    // Both structured and text child limits charge JSON escapes.
                    children.insert(
                        id.clone(),
                        (maximum_event_id.clone(), "\"".repeat(child.output_limit)),
                    );
                }
            }
            let input = plan.render_node(&node.id, contents, &children)?;
            match crate::app::agent_loop::compile_captured_compaction_source(
                capture,
                source,
                &input,
                references,
                node.output_limit,
                node.is_root,
            ) {
                // A normal Context plan may shorten or omit lower-priority
                // snapshots. A handoff must deliver the frozen capture exactly.
                Ok(compiled) if compiled.includes_all_fragments() => {
                    templates.insert(
                        node.id.clone(),
                        crate::domain::session::node_template_hash(
                            &compiled.model_input(),
                            compiled.delivery_map(),
                            &input,
                        )?,
                    );
                }
                Ok(_)
                | Err(AgentLoopError::ContextPlanner(
                    crate::domain::context::ContextPlannerError::FixedInputExceedsBudget { .. }
                    | crate::domain::context::ContextPlannerError::RequiredFragmentsExceedBudget {
                        ..
                    }
                    | crate::domain::context::ContextPlannerError::RenderedInputExceedsBudget {
                        ..
                    },
                )) => match node.input {
                    CompactionSourceNodeInput::Source(_) => failed_sources.push(index),
                    CompactionSourceNodeInput::Merge(_) => merge_failed = true,
                },
                Err(error) => return Err(error.into()),
            }
        }
        if failed_sources.is_empty() && !merge_failed {
            return Ok(plan.with_node_templates(templates, contents)?);
        }
        if merge_failed {
            if output_limit == minimum_output {
                return Err(AgentLoopError::CompactionSummaryRejected {
                    reason: "two minimum child handoffs cannot fit a merge request".to_owned(),
                }
                .into());
            }
            output_limit = (output_limit / 2).max(minimum_output);
        }
        // Source leaves precede merge nodes. Insert from the back so the
        // remaining indices continue to address the original leaves.
        for index in failed_sources.into_iter().rev() {
            let right = split_source(&mut sources[index], contents)?;
            sources.insert(index + 1, right);
        }
    }
}
