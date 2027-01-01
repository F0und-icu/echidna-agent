//! Pure in-memory conversation History with strict Tool Call/Result pairing.

use std::collections::BTreeMap;

use thiserror::Error;

use super::events::EventId;
use super::model::{ContentItem, MessageRole};
use super::tools::{
    COMMAND_MAP_VERSION, MISSION_FINISH, REPORT_SUBMIT, ToolCall, ToolCallId, ToolName, ToolResult,
    ToolResultStatus, ToolSpec,
};

/// Only a standalone, confirmed report can finish a child or commander turn. Structural
/// replay sees the paired history first, then verifies the audited catalog
/// when the referenced request blobs are reconstructed.
pub(crate) fn terminal_report(batch: &[ContentItem]) -> Option<(&ToolCall, &ToolResult)> {
    let (ContentItem::ToolResult { result }, output) = batch.split_last()? else {
        return None;
    };
    if result.status != ToolResultStatus::Succeeded {
        return None;
    }
    let confirm = match result.tool_name.as_str() {
        REPORT_SUBMIT => super::tools::confirmed_report_submit,
        MISSION_FINISH => super::tools::confirmed_mission_finish,
        _ => return None,
    };
    let mut calls = output.iter().filter_map(|item| match item {
        ContentItem::ToolCall { call } => Some(call),
        _ => None,
    });
    let call = calls.next()?;
    if call.name != result.tool_name || call.call_id != result.call_id || calls.next().is_some() {
        return None;
    }
    confirm(&call.arguments, &result.output).then_some((call, result))
}

pub(crate) fn report_submission_spec<'a>(
    specs: &'a [ToolSpec],
    result: &ToolResult,
) -> Option<&'a ToolSpec> {
    specs
        .iter()
        .find(|s| s.name == result.tool_name && s.version == COMMAND_MAP_VERSION)
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ConversationHistory {
    items: Vec<ContentItem>,
    tool_pairs: BTreeMap<ToolCallId, ToolPairState>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct ToolPairState {
    tool_name: ToolName,
    completed: bool,
}

impl ConversationHistory {
    pub(crate) fn contains_tool_call_id(&self, call_id: &ToolCallId) -> bool {
        self.tool_pairs.contains_key(call_id)
    }
    pub fn append_user_text(&mut self, text: impl Into<String>) {
        self.items.push(ContentItem::user_text(text));
    }

    pub fn append_assistant_text(&mut self, text: impl Into<String>) {
        let text = text.into();
        if !text.is_empty() {
            self.items.push(ContentItem::assistant_text(text));
        }
    }

    /// Appends one persisted History item through the sole Tool pairing
    /// owner. This preserves every non-Tool item verbatim and rejects invalid
    /// Tool pair transitions.
    pub(crate) fn append_content_item(&mut self, item: ContentItem) -> Result<(), HistoryError> {
        match item {
            ContentItem::ToolCall { call } => self.append_tool_call(call),
            ContentItem::ToolResult { result } => self.append_tool_result(result),
            ContentItem::Reasoning { .. }
            | ContentItem::OpaqueContinuation { .. }
            | ContentItem::Compaction { .. } => Err(HistoryError::ProviderContinuationItem),
            ContentItem::Text { .. }
            | ContentItem::ImageArtifact { .. }
            | ContentItem::AudioArtifact { .. }
            | ContentItem::Unsupported { .. } => {
                self.append_non_tool_item(item);
                Ok(())
            }
        }
    }

    /// Replays complete persisted History through the same pairing rules used
    /// by the AgentLoop and Context Planner.
    pub(crate) fn from_complete_content_items(items: &[ContentItem]) -> Result<Self, HistoryError> {
        let mut history = Self::default();
        for item in items {
            history.append_content_item(item.clone())?;
        }
        history.ensure_all_tool_calls_paired()?;
        Ok(history)
    }

    pub fn append_tool_call(&mut self, call: ToolCall) -> Result<(), HistoryError> {
        self.pair_call(&call)?;
        self.items.push(ContentItem::ToolCall { call });
        Ok(())
    }

    pub fn append_tool_result(&mut self, result: ToolResult) -> Result<(), HistoryError> {
        self.pair_result(&result)?;
        self.items.push(ContentItem::ToolResult { result });
        Ok(())
    }

    fn pair_call(&mut self, call: &ToolCall) -> Result<(), HistoryError> {
        if self.tool_pairs.contains_key(&call.call_id) {
            return Err(HistoryError::DuplicateToolCall {
                call_id: call.call_id.clone(),
            });
        }
        self.tool_pairs.insert(
            call.call_id.clone(),
            ToolPairState {
                tool_name: call.name.clone(),
                completed: false,
            },
        );
        Ok(())
    }

    fn pair_result(&mut self, result: &ToolResult) -> Result<(), HistoryError> {
        let state = self.tool_pairs.get_mut(&result.call_id).ok_or_else(|| {
            HistoryError::MissingToolCall {
                call_id: result.call_id.clone(),
            }
        })?;
        if state.tool_name != result.tool_name {
            return Err(HistoryError::ToolNameMismatch {
                call_id: result.call_id.clone(),
                expected: state.tool_name.clone(),
                received: result.tool_name.clone(),
            });
        }
        if state.completed {
            return Err(HistoryError::DuplicateToolResult {
                call_id: result.call_id.clone(),
            });
        }
        state.completed = true;
        Ok(())
    }

    pub fn ensure_all_tool_calls_paired(&self) -> Result<(), HistoryError> {
        if let Some((call_id, _)) = self.tool_pairs.iter().find(|(_, state)| !state.completed) {
            return Err(HistoryError::MissingToolResult {
                call_id: call_id.clone(),
            });
        }
        Ok(())
    }

    pub fn items(&self) -> &[ContentItem] {
        &self.items
    }

    fn append_non_tool_item(&mut self, item: ContentItem) {
        self.items.push(item);
    }

    /// Returns unpaired Calls in their original model order. The History
    /// normalizer and Chat recovery both consume this sole pairing view.
    pub(crate) fn unpaired_tool_calls_in_call_order(&self) -> Vec<(ToolCallId, ToolName)> {
        self.items
            .iter()
            .filter_map(|item| match item {
                ContentItem::ToolCall { call } => {
                    self.tool_pairs.get(&call.call_id).and_then(|state| {
                        (!state.completed).then(|| (call.call_id.clone(), state.tool_name.clone()))
                    })
                }
                ContentItem::ToolResult { .. }
                | ContentItem::Reasoning { .. }
                | ContentItem::OpaqueContinuation { .. }
                | ContentItem::Compaction { .. }
                | ContentItem::Text { .. }
                | ContentItem::ImageArtifact { .. }
                | ContentItem::AudioArtifact { .. }
                | ContentItem::Unsupported { .. } => None,
            })
            .collect()
    }
}

/// Produces a complete, provider-safe History while retaining the one Tool
/// Call/Result pairing owner. Complete pairs and non-Tool items keep their
/// input order. Orphan Results are historical noise and are omitted; every
/// Call without a Result receives one deterministic terminal Result before
/// the next User message, or at the end if there is no later User message.
/// Assistant narration can interleave a parallel Call group. A real Result
/// across a User boundary is rejected, not reordered. The synthetic result is
/// an explicit interruption-uncertainty marker: it proves neither that execution
/// did not start nor that an effect can be replayed.
///
/// Duplicate Call IDs, duplicate Results, and Result/Call tool-name
/// mismatches remain malformed History and are rejected rather than repaired.
pub fn normalize_content_items(items: &[ContentItem]) -> Result<Vec<ContentItem>, HistoryError> {
    normalize_with_subcommands(items, &[])
}

pub(crate) fn normalize_with_subcommands(
    items: &[ContentItem],
    children: &[super::tools::SubcommandCheckpoint],
) -> Result<Vec<ContentItem>, HistoryError> {
    Ok(recover_items(items.iter(), &[])?
        .into_iter()
        .map(|row| row.materialize(children))
        .collect())
}

/// Pair large historical Tool payloads by reference. A reducer validating
/// an append needs the pairing result but never a second copy of the output.
pub(crate) enum RecoveryItem<'a> {
    Existing(&'a ContentItem),
    Recorded(&'a ToolResult),
    Interrupted(&'a ToolCall),
}

pub(crate) fn recover_items<'a>(
    items: impl Iterator<Item = &'a ContentItem>,
    recorded_results: &[&'a ToolResult],
) -> Result<Vec<RecoveryItem<'a>>, HistoryError> {
    let mut history = ConversationHistory::default();
    let mut rows = Vec::with_capacity(items.size_hint().0);
    let mut group = Vec::<&ToolCall>::new();
    let finish = |history: &ConversationHistory,
                  group: &mut Vec<&'a ToolCall>,
                  rows: &mut Vec<RecoveryItem<'a>>| {
        for call in group.drain(..) {
            if !history.tool_pairs[&call.call_id].completed {
                rows.push(RecoveryItem::Interrupted(call));
            }
        }
    };
    for item in items {
        match item {
            ContentItem::ToolCall { call } => {
                history.pair_call(call)?;
                group.push(call);
            }
            ContentItem::ToolResult { result } => match history.pair_result(result) {
                Ok(()) => {}
                Err(HistoryError::MissingToolCall { .. }) => continue,
                Err(error) => return Err(error),
            },
            ContentItem::Reasoning { .. }
            | ContentItem::OpaqueContinuation { .. }
            | ContentItem::Compaction { .. } => {
                return Err(HistoryError::ProviderContinuationItem);
            }
            ContentItem::Text {
                role: MessageRole::User,
                ..
            }
            | ContentItem::ImageArtifact {
                role: MessageRole::User,
                ..
            }
            | ContentItem::AudioArtifact {
                role: MessageRole::User,
                ..
            } => finish(&history, &mut group, &mut rows),
            _ => {}
        }
        rows.push(RecoveryItem::Existing(item));
    }
    finish(&history, &mut group, &mut rows);
    // Only the complete input can prove an apparently interrupted call
    // didn't receive a real result after the next User boundary.
    for row in &mut rows {
        let RecoveryItem::Interrupted(call) = row else {
            continue;
        };
        let call_id = &call.call_id;
        if history.tool_pairs[call_id].completed {
            return Err(HistoryError::ToolResultAfterUserMessage {
                call_id: call_id.clone(),
            });
        }
        if let Some(result) = recorded_results
            .iter()
            .find(|result| &result.call_id == call_id)
        {
            history.pair_result(result)?;
            *row = RecoveryItem::Recorded(result);
        }
    }
    Ok(rows)
}

impl RecoveryItem<'_> {
    pub(crate) fn materialize(
        self,
        children: &[super::tools::SubcommandCheckpoint],
    ) -> ContentItem {
        let call = match self {
            Self::Existing(item) => return item.clone(),
            Self::Recorded(result) => {
                return ContentItem::ToolResult {
                    result: result.clone(),
                };
            }
            Self::Interrupted(call) => call,
        };
        let call_id = &call.call_id;
        let mut output = serde_json::json!({
            "error": "aborted",
            "execution_status": "unknown",
            "guidance": "do_not_assume_no_effect_or_auto_rerun"
        });
        let mut known = children
            .iter()
            .filter(|child| &child.call_id == call_id)
            .collect::<Vec<_>>();
        if !known.is_empty() {
            known.sort_by_key(|child| child.index);
            output["completed_children"] = serde_json::json!(known);
            output["unobserved_children"] = serde_json::json!("unknown");
        }
        ContentItem::ToolResult {
            result: ToolResult {
                call_id: call_id.clone(),
                tool_name: call.name.clone(),
                status: super::tools::ToolResultStatus::Cancelled,
                output,
            },
        }
    }
}

/// Selects a recent normalized History suffix without splitting any Tool
/// Call/Result pair. Pair discovery and complete-history validation remain in
/// this sole History owner.
pub(crate) fn retain_recent_complete_history(
    items: &[ContentItem],
    requested_recent_items: usize,
) -> Result<(usize, Vec<ContentItem>), HistoryError> {
    let normalized = normalize_content_items(items)?;
    let mut retained_from = normalized.len().saturating_sub(requested_recent_items);
    loop {
        let required_call_ids = normalized[retained_from..]
            .iter()
            .filter_map(|item| match item {
                ContentItem::ToolResult { result } => Some(result.call_id.clone()),
                _ => None,
            })
            .collect::<std::collections::BTreeSet<_>>();
        let expanded_from = normalized[..retained_from]
            .iter()
            .enumerate()
            .filter_map(|(index, item)| match item {
                ContentItem::ToolCall { call } if required_call_ids.contains(&call.call_id) => {
                    Some(index)
                }
                _ => None,
            })
            .min()
            .unwrap_or(retained_from);
        if expanded_from == retained_from {
            break;
        }
        retained_from = expanded_from;
    }
    let retained = normalized[retained_from..].to_vec();
    ConversationHistory::from_complete_content_items(&retained)?;
    Ok((retained_from, retained))
}

/// Minimum suffix that preserves the latest settled Tool batch, including
/// parallel calls and narration interleaved before all results arrived.
/// Selection is separate from legacy Compaction replay, which may retain zero.
pub(crate) fn latest_complete_tool_batch_items(
    items: &[ContentItem],
) -> Result<usize, HistoryError> {
    ConversationHistory::from_complete_content_items(items)?;
    let mut pending = std::collections::BTreeSet::new();
    let mut latest_start = None;
    for (index, item) in items.iter().enumerate() {
        match item {
            ContentItem::ToolCall { call } => {
                if pending.is_empty() {
                    latest_start = Some(index);
                }
                pending.insert(&call.call_id);
            }
            ContentItem::ToolResult { result } => {
                pending.remove(&result.call_id);
            }
            _ => {}
        }
    }
    Ok(latest_start.map_or(0, |start| items.len() - start))
}

/// Validates externally assembled Context items by replaying Tool pairing
/// through the same History owner used by the AgentLoop.
pub(crate) fn validate_content_items(items: &[ContentItem]) -> Result<(), HistoryError> {
    let mut history = ConversationHistory::default();
    for item in items {
        match item {
            ContentItem::ToolCall { call } => history.append_tool_call(call.clone())?,
            ContentItem::ToolResult { result } => history.append_tool_result(result.clone())?,
            ContentItem::Text { .. }
            | ContentItem::ImageArtifact { .. }
            | ContentItem::AudioArtifact { .. }
            | ContentItem::Reasoning { .. }
            | ContentItem::OpaqueContinuation { .. }
            | ContentItem::Compaction { .. }
            | ContentItem::Unsupported { .. } => {}
        }
    }
    history.ensure_all_tool_calls_paired()
}

/// A delivery view retains the identity of each original History fact. The
/// Session remains the owner of the complete ordered History; this view is
/// only a selection for one request.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct HistoryDeliveryProjection {
    items: Vec<(EventId, ContentItem)>,
}

impl HistoryDeliveryProjection {
    /// Close selected Tool Calls/Results over their original counterparts.
    /// Calls known to predate Resume may retain an unresolved original Call;
    /// their derived recovery marker is built separately from source facts.
    pub(crate) fn from_dependencies<'a>(
        source: impl Iterator<Item = (&'a EventId, &'a ContentItem)> + Clone,
        selected: &[EventId],
        recovered_calls: &std::collections::BTreeSet<crate::domain::tools::ToolCallId>,
    ) -> Result<Self, HistoryError> {
        let mut selected_ids = selected
            .iter()
            .cloned()
            .collect::<std::collections::BTreeSet<_>>();
        if selected_ids.len() != selected.len() {
            return Err(HistoryError::InvalidDeliverySource {
                event_id: selected[0].clone(),
            });
        }
        let mut calls = std::collections::BTreeSet::new();
        for (event_id, item) in source.clone() {
            if selected_ids.contains(event_id) {
                match item {
                    ContentItem::ToolCall { call } => {
                        calls.insert(call.call_id.clone());
                    }
                    ContentItem::ToolResult { result } => {
                        calls.insert(result.call_id.clone());
                    }
                    _ => {}
                }
            }
        }
        for (event_id, item) in source.clone() {
            if match item {
                ContentItem::ToolCall { call } => calls.contains(&call.call_id),
                ContentItem::ToolResult { result } => calls.contains(&result.call_id),
                _ => false,
            } {
                selected_ids.insert(event_id.clone());
            }
        }
        let ordered = source
            .clone()
            .filter(|(id, _)| selected_ids.remove(*id))
            .map(|(id, _)| id.clone())
            .collect::<Vec<_>>();
        if let Some(id) = selected_ids.into_iter().next() {
            return Err(HistoryError::InvalidDeliverySource { event_id: id });
        }
        Self::from_selected(source, &ordered, recovered_calls)
    }

    pub(crate) fn from_selected<'a>(
        source: impl IntoIterator<Item = (&'a EventId, &'a ContentItem)>,
        selected: &[EventId],
        recovered_calls: &std::collections::BTreeSet<crate::domain::tools::ToolCallId>,
    ) -> Result<Self, HistoryError> {
        let mut remaining = selected.iter();
        let mut next = remaining.next();
        let mut items = Vec::with_capacity(selected.len());
        for (event_id, item) in source {
            if next == Some(event_id) {
                items.push((event_id.clone(), item.clone()));
                next = remaining.next();
            }
        }
        if let Some(event_id) = next {
            return Err(HistoryError::InvalidDeliverySource {
                event_id: event_id.clone(),
            });
        }
        let content = items
            .iter()
            .map(|(_, item)| item.clone())
            .collect::<Vec<_>>();
        let mut original = ConversationHistory::default();
        for item in &content {
            original.append_content_item(item.clone())?;
        }
        if let Some((call_id, _)) = original
            .unpaired_tool_calls_in_call_order()
            .into_iter()
            .find(|(id, _)| !recovered_calls.contains(id))
        {
            return Err(HistoryError::MissingToolResult { call_id });
        }
        let normalized = normalize_content_items(&content)?;
        ConversationHistory::from_complete_content_items(&normalized)?;
        Ok(Self { items })
    }

    pub(crate) fn items(&self) -> &[(EventId, ContentItem)] {
        &self.items
    }
}

#[derive(Clone, Debug, Error, Eq, PartialEq)]
pub enum HistoryError {
    #[error("selected History Event `{event_id}` is missing, duplicated, or out of order")]
    InvalidDeliverySource { event_id: EventId },
    #[error("Conversation History cannot contain provider continuation state")]
    ProviderContinuationItem,
    #[error("Tool Call `{call_id}` already exists in History")]
    DuplicateToolCall { call_id: ToolCallId },
    #[error("Tool Result `{call_id}` has no matching Tool Call")]
    MissingToolCall { call_id: ToolCallId },
    #[error("Tool Call `{call_id}` has no Tool Result")]
    MissingToolResult { call_id: ToolCallId },
    #[error(
        "Tool Result `{call_id}` crosses a later User message; recovery refuses to reorder execution facts"
    )]
    ToolResultAfterUserMessage { call_id: ToolCallId },
    #[error("Tool Result `{call_id}` already exists in History")]
    DuplicateToolResult { call_id: ToolCallId },
    #[error(
        "Tool Result `{call_id}` names `{received}` but the matching Tool Call names `{expected}`"
    )]
    ToolNameMismatch {
        call_id: ToolCallId,
        expected: ToolName,
        received: ToolName,
    },
}
