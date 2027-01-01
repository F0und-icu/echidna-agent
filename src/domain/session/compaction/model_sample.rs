//! Accepted, isolated model handoff. It is derived text, never task evidence.

use serde::{Deserialize, Serialize};

use crate::domain::artifacts::BlobId;
use crate::domain::context::{ProviderSessionId, ProviderSessionRef, ProviderSessionRole};
use crate::domain::events::{EventEnvelope, EventId};
use crate::domain::session::SessionEvent;
use serde_json::Value;

use super::{
    CompactionMode, CompactionSourceNode, CompactionSourcePlan, NarrativeSummary, SessionError,
    SessionSourceIdentity,
};

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct CompactionSampleGraph {
    plan_blob_id: BlobId,
    plan_hash: String,
    node: CompactionSourceNode,
    output: String,
    retention: CompactionRetention,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum CompactionRetention {
    SingleSample,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Handoff {
    concise_progress: String,
    unresolved_questions: Vec<String>,
    next_step_notes: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CompactionModelSample {
    schema_version: u16,
    source: SessionSourceIdentity,
    request_audit_event_id: EventId,
    provider_session: ProviderSessionRef,
    narrative: NarrativeSummary,
    byte_limit: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    graph: Option<CompactionSampleGraph>,
}

impl CompactionMode {
    pub(crate) fn minimum_handoff_bytes(self) -> usize {
        // Text is stored directly as the progress string. Provider merges
        // use the same text limit for their intermediate nodes.
        if self != Self::Structured {
            return 1;
        }
        serde_json::to_vec(&Handoff {
            concise_progress: "a".to_owned(),
            unresolved_questions: Vec::new(),
            next_step_notes: Vec::new(),
        })
        .expect("fixed handoff serializes")
        .len()
    }

    pub(crate) fn output_bytes(self, text: &str) -> usize {
        match self {
            // The enclosing Narrative already accounts for the two quotes.
            Self::Text => {
                serde_json::to_vec(text)
                    .expect("UTF-8 string serializes")
                    .len()
                    - 2
            }
            Self::Structured | Self::Provider => text.len(),
        }
    }
}

impl CompactionModelSample {
    fn decode_handoff(
        mode: CompactionMode,
        goal: &str,
        output: &str,
        checkpoint: Option<&crate::domain::model::ProviderCheckpoint>,
    ) -> Result<NarrativeSummary, SessionError> {
        match (mode, checkpoint) {
            (CompactionMode::Structured, None) => {
                let handoff: Handoff = serde_json::from_str(output).map_err(|error| {
                    super::task::invalid_task(format!(
                        "invalid summary JSON ({:?})",
                        error.classify()
                    ))
                })?;
                NarrativeSummary::new(
                    goal,
                    handoff.concise_progress,
                    handoff.unresolved_questions,
                    handoff.next_step_notes,
                )
            }
            (CompactionMode::Text, None) => {
                NarrativeSummary::new(goal, output, Vec::new(), Vec::new())
            }
            (CompactionMode::Provider, Some(checkpoint)) if output.is_empty() => {
                NarrativeSummary::from_checkpoint(goal, checkpoint.clone())
            }
            _ => Err(super::task::invalid_task(
                "expected one provider checkpoint and no assistant text for provider compaction",
            )),
        }
    }

    pub(super) fn mode(&self) -> Result<CompactionMode, SessionError> {
        match self.schema_version {
            2 => Ok(CompactionMode::Structured),
            3 => Ok(CompactionMode::Text),
            4 => Ok(CompactionMode::Provider),
            _ => Err(super::task::invalid_task(
                "invalid Compaction graph sample version",
            )),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new_graph(
        source: SessionSourceIdentity,
        request_audit_event_id: EventId,
        goal: &str,
        byte_limit: usize,
        plan_blob_id: BlobId,
        plan: &CompactionSourcePlan,
        node_id: &str,
        output: String,
        mode: CompactionMode,
        checkpoint: Option<&crate::domain::model::ProviderCheckpoint>,
    ) -> Result<Self, SessionError> {
        if plan.source() != &source {
            return Err(super::task::invalid_task("sample plan source mismatch"));
        }
        let node = plan
            .nodes()
            .iter()
            .find(|node| node.id == node_id)
            .ok_or_else(|| super::task::invalid_task("sample node is absent from plan"))?
            .clone();
        let narrative = Self::decode_handoff(mode, goal, &output, checkpoint)?;
        let sample = Self {
            schema_version: match mode {
                CompactionMode::Structured => 2,
                CompactionMode::Text => 3,
                CompactionMode::Provider => 4,
            },
            provider_session: plan.node_provider_session(node_id)?,
            source,
            request_audit_event_id,
            narrative,
            byte_limit,
            graph: Some(CompactionSampleGraph {
                plan_blob_id,
                plan_hash: plan.hash()?,
                node,
                output,
                retention: CompactionRetention::SingleSample,
            }),
        };
        sample.validate()?;
        Ok(sample)
    }

    pub(crate) fn validate(&self) -> Result<(), SessionError> {
        self.source.validate()?;
        super::require_text(
            "compaction_sample.audit",
            self.request_audit_event_id.as_str(),
        )?;
        self.narrative.validate()?;
        if self.schema_version == 1 && self.graph.is_none() && self.narrative.checkpoint().is_none()
        {
            super::summary::validate_byte_limit(self.byte_limit)?;
            if self.provider_session != self.source.compaction_provider_session()
                || serde_json::to_vec(&self.narrative)
                    .map_err(|error| super::task::invalid_task(error.to_string()))?
                    .len()
                    > self.byte_limit / 2
            {
                return Err(super::task::invalid_task(
                    "invalid bounded Compaction model sample",
                ));
            }
            return Ok(());
        }
        let graph = self
            .graph
            .as_ref()
            .ok_or_else(|| super::task::invalid_task("invalid Compaction sample version"))?;
        let mode = self.mode()?;
        let handoff = Self::decode_handoff(
            mode,
            self.narrative.current_goal(),
            &graph.output,
            self.narrative.checkpoint(),
        )?;
        let valid_hash = graph.plan_hash.len() == 64
            && graph
                .plan_hash
                .bytes()
                .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'));
        let scope = ProviderSessionRef {
            id: ProviderSessionId::new(format!(
                "compaction:{}:{}:{}:{}",
                self.source.stream_id(),
                self.source.watermark().get(),
                graph.plan_hash,
                super::fingerprint_value(&graph.node.id.as_str())?
            )),
            role: ProviderSessionRole::Primary,
            generation: 0,
        };
        if !valid_hash
            || BlobId::new(graph.plan_blob_id.as_str()).is_err()
            || self.provider_session != scope
            || graph.node.id.is_empty()
            || graph.node.output_limit == 0
            || graph.node.template_hash.as_ref().is_none_or(|hash| {
                hash.len() != 64
                    || !hash
                        .bytes()
                        .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
            })
            || mode.output_bytes(&graph.output) > graph.node.output_limit
            || handoff != self.narrative
            || self.byte_limit == 0
        {
            return Err(super::task::invalid_task(
                "invalid bounded Compaction graph sample",
            ));
        }
        Ok(())
    }

    pub(crate) fn source(&self) -> &SessionSourceIdentity {
        &self.source
    }
    pub(crate) fn audit_event_id(&self) -> &EventId {
        &self.request_audit_event_id
    }
    pub(crate) fn provider_session(&self) -> &ProviderSessionRef {
        &self.provider_session
    }
    pub(crate) fn narrative(&self) -> &NarrativeSummary {
        &self.narrative
    }

    pub(crate) fn graph_node(&self) -> Option<(&BlobId, &str, &CompactionSourceNode, &str)> {
        self.graph.as_ref().map(|graph| {
            (
                &graph.plan_blob_id,
                graph.plan_hash.as_str(),
                &graph.node,
                graph.output.as_str(),
            )
        })
    }

    /// Historical samples stay valid facts, but only the immediate sample/usage
    /// tail can authorize a new replacement of the current source.
    pub(crate) fn is_current_at(
        &self,
        sample_id: &EventId,
        events: &[EventEnvelope<Value>],
        current: &SessionSourceIdentity,
    ) -> Result<bool, SessionError> {
        if self.graph.is_some() {
            return Ok(false);
        }
        if self.source.project_stream_watermark() != current.project_stream_watermark()
            || self.source.project_stream_hash() != current.project_stream_hash()
        {
            return Ok(false);
        }
        let last = events
            .last()
            .expect("a validated sample has its durable source events");
        if &last.event_id == sample_id {
            return Ok(true);
        }
        Ok(events
            .iter()
            .rev()
            .nth(1)
            .is_some_and(|event| &event.event_id == sample_id)
            && matches!(SessionEvent::decode(&last.event_type, &last.payload)?,
                SessionEvent::ModelUsageRecorded { request_audit_event_id, provider_session, .. }
                if &request_audit_event_id == self.audit_event_id() && &provider_session == self.provider_session()))
    }
}

impl SessionSourceIdentity {
    pub(crate) fn validate_graph_pending(
        &self,
        events: &[EventEnvelope<Value>],
        project_events: &[EventEnvelope<Value>],
        plan_blob_id: &BlobId,
        plan: &CompactionSourcePlan,
        node_id: &str,
        attempts: &[EventId],
    ) -> Result<(), SessionError> {
        if plan.source() != self || attempts.is_empty() {
            return Err(super::task::invalid_task("invalid pending graph attempt"));
        }
        self.validate_project_prefix(project_events)?;
        if events.first().is_none_or(|event| {
            event.sequence.get().checked_sub(1) != Some(self.watermark().get())
                || &event.stream_id != self.stream_id()
        }) {
            return Err(super::task::invalid_task(
                "graph suffix does not start at the captured source",
            ));
        }
        let start = events
            .len()
            .checked_sub(attempts.len())
            .ok_or_else(|| super::task::invalid_task("missing graph attempt"))?;
        let scope = plan.node_provider_session(node_id)?;
        for (event, expected) in events[start..].iter().zip(attempts) {
            match SessionEvent::decode(&event.event_type, &event.payload)? {
                SessionEvent::RequestAuditRecorded { manifest }
                    if &event.event_id == expected
                        && manifest.provider_session() == Some(&scope) => {}
                _ => {
                    return Err(super::task::invalid_task(
                        "pending graph attempt does not match its audit",
                    ));
                }
            }
        }
        let prefix = &events[..start];
        let mut prior_nodes = Vec::new();
        for event in prefix {
            if let SessionEvent::CompactionSampleRecorded { sample } =
                SessionEvent::decode(&event.event_type, &event.payload)?
            {
                let (_, _, node, _) = sample
                    .graph_node()
                    .ok_or_else(|| super::task::invalid_task("mixed compaction sample versions"))?;
                prior_nodes.push(node.id.clone());
            }
        }
        if plan
            .nodes()
            .get(prior_nodes.len())
            .is_none_or(|node| node.id != node_id)
            || prior_nodes
                .iter()
                .zip(plan.nodes())
                .any(|(seen, planned)| seen != &planned.id)
        {
            return Err(super::task::invalid_task(
                "graph node sampling order does not match the plan",
            ));
        }
        let previous = prefix
            .iter()
            .rev()
            .find(|event| event.event_type.as_str() == "session.compaction_sample_recorded");
        if let Some(previous) = previous {
            let SessionEvent::CompactionSampleRecorded { sample } =
                SessionEvent::decode(&previous.event_type, &previous.payload)?
            else {
                unreachable!()
            };
            let (blob, hash, node, _) = sample
                .graph_node()
                .ok_or_else(|| super::task::invalid_task("mixed compaction sample versions"))?;
            if blob != plan_blob_id || hash != plan.hash()? || node.is_root {
                return Err(super::task::invalid_task(
                    "pending graph follows a different or finished operation",
                ));
            }
            self.validate_graph_events(prefix, &previous.event_id)?;
        } else if !prefix.is_empty() {
            return Err(super::task::invalid_task(
                "unrelated Session change before first Compaction graph sample",
            ));
        }
        Ok(())
    }

    pub(crate) fn validate_graph_sampling_suffix(
        &self,
        events: &[EventEnvelope<Value>],
        project_events: &[EventEnvelope<Value>],
        last_sample: &EventId,
    ) -> Result<(), SessionError> {
        let boundary = events.partition_point(|event| event.sequence <= self.watermark());
        self.validate_graph_sampling_suffix_with_hashes(
            events,
            project_events,
            last_sample,
            &super::fingerprint_value(&&events[..boundary])?,
            &super::fingerprint_value(&project_events)?,
        )
    }

    pub(super) fn validate_graph_sampling_suffix_with_hashes(
        &self,
        events: &[EventEnvelope<Value>],
        project_events: &[EventEnvelope<Value>],
        last_sample: &EventId,
        prefix_hash: &str,
        project_hash: &str,
    ) -> Result<(), SessionError> {
        let boundary = events.partition_point(|event| event.sequence <= self.watermark());
        self.validate_project_prefix_with_hash(project_events, project_hash)?;
        if events[..boundary].last().is_none_or(|event| {
            event.sequence != self.watermark() || &event.stream_id != self.stream_id()
        }) || prefix_hash != self.stream_hash()
        {
            return Err(super::task::invalid_task(
                "Compaction graph source prefix changed",
            ));
        }
        self.validate_graph_events(&events[boundary..], last_sample)
    }

    fn validate_graph_events(
        &self,
        suffix: &[EventEnvelope<Value>],
        last_sample: &EventId,
    ) -> Result<(), SessionError> {
        use std::collections::BTreeSet;
        let mut operation: Option<(BlobId, String)> = None;
        let mut pending = Vec::new();
        let mut nodes = BTreeSet::new();
        let mut last_accepted: Option<(EventId, ProviderSessionRef)> = None;
        let mut root_seen = false;
        let mut last_seen = false;
        for event in suffix {
            match SessionEvent::decode(&event.event_type, &event.payload)? {
                SessionEvent::RequestAuditRecorded { manifest } if !root_seen => {
                    let scope = manifest
                        .provider_session()
                        .ok_or_else(|| super::task::invalid_task("graph audit has no scope"))?;
                    pending.push((event.event_id.clone(), scope.clone()));
                    last_accepted = None;
                }
                SessionEvent::CompactionSampleRecorded { sample } if !root_seen => {
                    let (blob, hash, node, _) = sample.graph_node().ok_or_else(|| {
                        super::task::invalid_task("mixed compaction sample versions")
                    })?;
                    if sample.source() != self
                        || operation
                            .as_ref()
                            .is_some_and(|old| old != &(blob.clone(), hash.to_owned()))
                        || pending.is_empty()
                        || pending
                            .iter()
                            .any(|(_, scope)| scope != sample.provider_session())
                        || pending
                            .last()
                            .is_none_or(|(audit, _)| audit != sample.audit_event_id())
                        || !nodes.insert(node.id.clone())
                    {
                        return Err(super::task::invalid_task(
                            "Compaction graph sample or audit mismatch",
                        ));
                    }
                    if let super::CompactionSourceNodeInput::Merge(children) = &node.input
                        && children
                            .iter()
                            .any(|child| !nodes.contains(child) || child == &node.id)
                    {
                        return Err(super::task::invalid_task(
                            "Compaction graph child is not a prior sample",
                        ));
                    }
                    operation = Some((blob.clone(), hash.to_owned()));
                    pending.clear();
                    root_seen = node.is_root;
                    last_accepted = Some((
                        sample.audit_event_id().clone(),
                        sample.provider_session().clone(),
                    ));
                    last_seen = &event.event_id == last_sample;
                }
                SessionEvent::ModelUsageRecorded {
                    request_audit_event_id,
                    provider_session,
                    ..
                } if last_accepted.as_ref().is_some_and(|(audit, scope)| {
                    audit == &request_audit_event_id && scope == &provider_session
                }) =>
                {
                    last_accepted = None;
                }
                _ => {
                    return Err(super::task::invalid_task(
                        "unrelated Session change during Compaction graph sampling",
                    ));
                }
            }
        }
        if !last_seen || !pending.is_empty() {
            return Err(super::task::invalid_task(
                "incomplete Compaction graph suffix",
            ));
        }
        Ok(())
    }

    pub(crate) fn validate_project_prefix(
        &self,
        events: &[EventEnvelope<Value>],
    ) -> Result<(), SessionError> {
        self.validate_project_prefix_with_hash(events, &super::fingerprint_value(&events)?)
    }

    fn validate_project_prefix_with_hash(
        &self,
        events: &[EventEnvelope<Value>],
        hash: &str,
    ) -> Result<(), SessionError> {
        if events.last().map_or(0, |event| event.sequence.get()) != self.project_stream_watermark()
            || hash != self.project_stream_hash()
        {
            return Err(super::task::invalid_task(
                "Compaction source prefix changed during model sampling",
            ));
        }
        Ok(())
    }

    pub(crate) fn compaction_provider_session(&self) -> ProviderSessionRef {
        ProviderSessionRef {
            id: ProviderSessionId::new(format!(
                "compaction:{}:{}",
                self.stream_id(),
                self.watermark().get()
            )),
            role: ProviderSessionRole::Primary,
            generation: 0,
        }
    }

    pub(crate) fn validate_sampling_suffix(
        &self,
        events: &[EventEnvelope<Value>],
        project_events: &[EventEnvelope<Value>],
        attempts: &[EventId],
        sample_event: Option<&EventId>,
    ) -> Result<(), SessionError> {
        let boundary = events.partition_point(|event| event.sequence <= self.watermark());
        self.validate_sampling_suffix_with_hashes(
            events,
            project_events,
            attempts,
            sample_event,
            &super::fingerprint_value(&&events[..boundary])?,
            &super::fingerprint_value(&project_events)?,
        )
    }

    pub(super) fn validate_sampling_suffix_with_hashes(
        &self,
        events: &[EventEnvelope<Value>],
        project_events: &[EventEnvelope<Value>],
        attempts: &[EventId],
        sample_event: Option<&EventId>,
        prefix_hash: &str,
        project_hash: &str,
    ) -> Result<(), SessionError> {
        self.validate()?;
        let boundary = events.partition_point(|event| event.sequence <= self.watermark());
        self.validate_project_prefix_with_hash(project_events, project_hash)?;
        if events[..boundary].last().is_none_or(|event| {
            event.sequence != self.watermark() || &event.stream_id != self.stream_id()
        }) || prefix_hash != self.stream_hash()
        {
            return Err(super::task::invalid_task(
                "Compaction source prefix changed during model sampling",
            ));
        }
        let mut seen = Vec::new();
        let mut sample_seen = false;
        let mut usage_seen = false;
        for event in &events[boundary..] {
            match SessionEvent::decode(&event.event_type, &event.payload)? {
                SessionEvent::RequestAuditRecorded { manifest }
                    if !sample_seen
                        && attempts.get(seen.len()) == Some(&event.event_id)
                        && manifest.provider_session()
                            == Some(&self.compaction_provider_session()) =>
                {
                    seen.push(event.event_id.clone())
                }
                SessionEvent::CompactionSampleRecorded { sample }
                    if !sample_seen
                        && sample_event == Some(&event.event_id)
                        && sample.source() == self
                        && Some(sample.audit_event_id()) == attempts.last() =>
                {
                    sample_seen = true
                }
                SessionEvent::ModelUsageRecorded {
                    request_audit_event_id,
                    provider_session,
                    ..
                } if sample_seen
                    && !usage_seen
                    && Some(&request_audit_event_id) == attempts.last()
                    && provider_session == self.compaction_provider_session() =>
                {
                    usage_seen = true
                }
                _ => {
                    return Err(super::task::invalid_task(
                        "Unrelated Session change during Compaction model sampling; replacement refused",
                    ));
                }
            }
        }
        if seen != attempts || sample_seen != sample_event.is_some() {
            return Err(super::task::invalid_task(
                "Compaction sample-owned suffix does not match its recorded attempts",
            ));
        }
        Ok(())
    }
}
