//! Shared Responses streaming-event wire decoding.

mod error_event;
mod text;

use base64::Engine;
use serde::Deserialize;
use serde_json::Value;
use std::collections::BTreeMap;

use crate::adapters::http_error_body::HttpErrorBody;
use crate::domain::model::{
    ModelEvent, ModelUsage, ModelUsageError, OpaqueContinuationReference, OpaqueContinuationScope,
    ToolArgumentDiagnostic, ToolArgumentErrorCategory,
};
use crate::domain::tools::{ToolCall, ToolCallId, ToolName};
use crate::ports::model::{ModelProviderError, ModelResponseCompletion, ProviderResponseId};

use super::ResponsesWireProfile;
use super::request::{ECHIDNA_TOOL_NAMESPACE, OpaqueReasoning};

const PREVIOUS_RESPONSE_NOT_FOUND_CODE: &str = "previous_response_not_found";
const CONTEXT_CAPACITY_CODE: &str = "context_length_exceeded";

#[derive(Debug)]
pub(super) struct DecodedResponsesEvent {
    pub events: Vec<ModelEvent>,
    pub reasoning_summaries: Vec<ReasoningSummary>,
    pub completion: Option<ModelResponseCompletion>,
    pub opaque_continuations: Vec<DecodedOpaqueContinuation>,
}

#[derive(Debug)]
pub(super) struct ReasoningSummary {
    pub text: String,
    pub starts_part: bool,
}

#[derive(Debug)]
pub(super) struct DecodedOpaqueContinuation {
    pub reference: OpaqueContinuationReference,
    pub item: OpaqueReasoning,
}

#[derive(Debug, Deserialize)]
struct ResponsesStreamEvent {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    delta: Option<String>,
    #[serde(default)]
    item: Option<Value>,
    #[serde(default)]
    response: Option<Value>,
    #[serde(default)]
    output_index: Option<usize>,
    #[serde(default)]
    content_index: Option<usize>,
    #[serde(default)]
    summary_index: Option<Value>,
    #[serde(default)]
    item_id: Option<String>,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    part: Option<Value>,
}

pub(super) struct ResponseDecoder {
    text: text::TextOutput,
    reasoning_summary: text::TextOutput,
    last_presented_reasoning_summary_part: Option<(usize, usize)>,
    completed_items: Vec<CompletedItem>,
    incomplete_message: bool,
    profile: ResponsesWireProfile,
    opaque_scope: Option<OpaqueContinuationScope>,
    provider_binding: String,
    hosted_image_enabled: bool,
    compaction: Option<super::compaction::Receiver>,
}

struct CompletedItem {
    index: Option<usize>,
    events: Vec<ModelEvent>,
    opaque_shape: Option<blake3::Hash>,
}

fn opaque_shape(item: &Value) -> Result<Option<blake3::Hash>, ModelProviderError> {
    let Some(fields) = item.as_object().filter(|fields| {
        fields.get("type").and_then(Value::as_str) == Some("reasoning")
            && fields.contains_key("encrypted_content")
    }) else {
        return Ok(None);
    };
    let fields: BTreeMap<_, _> = fields
        .iter()
        .filter(|(key, _)| key.as_str() != "encrypted_content")
        .collect();
    let encoded = serde_json::to_vec(&fields)
        .map_err(|error| protocol_error(format!("invalid reasoning item shape: {error}")))?;
    Ok(Some(blake3::hash(&encoded)))
}

impl ResponseDecoder {
    pub(super) fn new(
        profile: ResponsesWireProfile,
        opaque_scope: Option<OpaqueContinuationScope>,
        provider_binding: String,
        hosted_image_enabled: bool,
        compaction: Option<super::compaction::Receiver>,
    ) -> Self {
        Self {
            text: text::TextOutput::default(),
            reasoning_summary: text::TextOutput::default(),
            last_presented_reasoning_summary_part: None,
            completed_items: Vec::new(),
            incomplete_message: false,
            profile,
            opaque_scope,
            provider_binding,
            hosted_image_enabled,
            compaction,
        }
    }

    pub(super) fn decode_stream_event(
        &mut self,
        data: &str,
        usage_required: bool,
        continuation_required: bool,
        continuation_requested: bool,
    ) -> Result<DecodedResponsesEvent, ModelProviderError> {
        let event: ResponsesStreamEvent = serde_json::from_str(data).map_err(|error| {
            protocol_error(format!(
                "invalid Responses event JSON at line {}, column {}",
                error.line(),
                error.column()
            ))
        })?;

        match event.kind.as_str() {
            "response.output_text.delta" => {
                let text = event
                    .delta
                    .ok_or_else(|| protocol_error("text delta event omitted `delta`"))?;
                Ok(decoded(self.text.text(
                    event.output_index,
                    event.content_index,
                    event.item_id.as_deref(),
                    &text,
                    false,
                )?))
            }
            "response.output_text.done" => {
                let text = event
                    .text
                    .ok_or_else(|| protocol_error("final text event omitted `text`"))?;
                Ok(decoded(self.text.text(
                    event.output_index,
                    event.content_index,
                    event.item_id.as_deref(),
                    &text,
                    true,
                )?))
            }
            "response.content_part.done" => {
                let part = event
                    .part
                    .ok_or_else(|| protocol_error("content part event omitted `part`"))?;
                if part.get("type").and_then(Value::as_str) == Some("reasoning_text") {
                    // Like reasoning_text.done, this is a lifecycle marker.
                    // The completed reasoning output-item owner validates and
                    // emits its plaintext once; it is never Assistant text.
                    return Ok(decoded(Vec::new()));
                }
                Ok(decoded(self.text.part(
                    event.output_index,
                    event.content_index,
                    event.item_id.as_deref(),
                    &part,
                )?))
            }
            "response.reasoning_text.delta" => {
                let text = event
                    .delta
                    .ok_or_else(|| protocol_error("reasoning text delta event omitted `delta`"))?;
                Ok(decoded(vec![ModelEvent::ReasoningDelta { text }]))
            }
            "response.reasoning_summary_text.delta" => {
                let output_index = summary_output_index(&event)?;
                let summary_index = summary_index(&event)?;
                let item_id = summary_item_id(&event)?;
                let text = event.delta.as_deref().ok_or_else(|| {
                    protocol_error("reasoning summary text delta event omitted `delta`")
                })?;
                Ok(decoded_summary(self.reasoning_summary_suffix(
                    output_index,
                    summary_index,
                    item_id,
                    text,
                    false,
                )?))
            }
            "response.reasoning_summary_text.done" => {
                let output_index = summary_output_index(&event)?;
                let summary_index = summary_index(&event)?;
                let item_id = summary_item_id(&event)?;
                let text = event.text.as_deref().ok_or_else(|| {
                    protocol_error("final reasoning summary text event omitted `text`")
                })?;
                Ok(decoded_summary(self.reasoning_summary_suffix(
                    output_index,
                    summary_index,
                    item_id,
                    text,
                    true,
                )?))
            }
            "response.output_item.done" => {
                let item = event
                    .item
                    .ok_or_else(|| protocol_error("output item event omitted `item`"))?;
                if item["type"] == "compaction"
                    && let Some(receiver) = &mut self.compaction
                {
                    receiver.stage(event.output_index, item)?;
                    return Ok(decoded(Vec::new()));
                }
                let reasoning_summaries =
                    self.reasoning_summaries_from_item(event.output_index, &item)?;
                if item.get("type").and_then(Value::as_str) == Some("message") {
                    if item.get("status").and_then(Value::as_str) == Some("incomplete") {
                        // Item termination may precede response.incomplete/failed.
                        // Keep its text provisional and read the terminal reason.
                        self.incomplete_message = true;
                        return Ok(decoded(Vec::new()));
                    }
                    let mut decoded = decoded(self.text.message(event.output_index, &item)?);
                    decoded.reasoning_summaries = reasoning_summaries;
                    Ok(decoded)
                } else {
                    let shape = opaque_shape(&item)?;
                    let mut decoded = decode_output_item(
                        item,
                        self.profile,
                        self.opaque_scope.as_ref(),
                        &self.provider_binding,
                        self.hosted_image_enabled,
                        CompletedItemSource::OutputItemDone,
                    )?;
                    if !decoded.events.is_empty() {
                        self.text.barrier(event.output_index);
                    }
                    self.completed_items.push(CompletedItem {
                        index: event.output_index,
                        events: decoded.events.clone(),
                        opaque_shape: shape,
                    });
                    decoded.reasoning_summaries = reasoning_summaries;
                    Ok(decoded)
                }
            }
            "response.completed" => {
                if self.incomplete_message {
                    return Err(protocol_error(
                        "response.completed followed an incomplete message (source=response.output_item.done status=incomplete)",
                    ));
                }
                let mut decoded = decode_completed(
                    event.response.as_ref(),
                    usage_required,
                    continuation_required,
                )?;
                if let Some(output) = event.response.as_ref().and_then(|r| r.get("output")) {
                    let output = output
                        .as_array()
                        .ok_or_else(|| protocol_error("completed output is not an array"))?;
                    let mut text_events = Vec::new();
                    let mut reasoning_summaries = Vec::new();
                    let mut completed_item_index = 0;
                    for (index, item) in output.iter().enumerate() {
                        if self.compaction.is_some() && item["type"] == "compaction" {
                            continue;
                        }
                        if item.get("type").and_then(Value::as_str) == Some("message") {
                            text_events.extend(self.text.message(Some(index), item)?);
                        } else {
                            reasoning_summaries
                                .extend(self.reasoning_summaries_from_item(Some(index), item)?);
                            let shape = opaque_shape(item)?;
                            let decoded = decode_output_item(
                                item.clone(),
                                self.profile,
                                self.opaque_scope.as_ref(),
                                &self.provider_binding,
                                self.hosted_image_enabled,
                                CompletedItemSource::CompletedSnapshot,
                            )?;
                            if !self.completed_items.get(completed_item_index).is_some_and(
                                |prior| {
                                    let opaque = matches!(
                                        (prior.events.as_slice(), decoded.events.as_slice()),
                                        (
                                            [ModelEvent::OpaqueContinuation { .. }],
                                            [ModelEvent::OpaqueContinuation { .. }]
                                        )
                                    );
                                    let exact = prior.index.is_none_or(|prior| prior == index)
                                        && prior.events == decoded.events
                                        && (!opaque || prior.opaque_shape == shape);
                                    let opaque_ciphertext_only = prior.index == Some(index)
                                        && prior.opaque_shape.is_some()
                                        && prior.opaque_shape == shape
                                        && matches!(
                                            (prior.events.as_slice(), decoded.events.as_slice()),
                                            ([ModelEvent::OpaqueContinuation { reference: left }],
                                             [ModelEvent::OpaqueContinuation { reference: right }])
                                                if left.scope() == right.scope()
                                        );
                                    exact || opaque_ciphertext_only
                                },
                            ) {
                                let prior = self.completed_items.get(completed_item_index);
                                let prior_index = prior.and_then(|item| item.index);
                                let prior_events =
                                    prior.map(|item| item.events.as_slice()).unwrap_or(&[]);
                                let difference = prior_events
                                    .iter()
                                    .zip(&decoded.events)
                                    .find(|(left, right)| left != right);
                                let detail = match difference {
                                    Some((
                                        ModelEvent::OpaqueContinuation { reference: left },
                                        ModelEvent::OpaqueContinuation { reference: right },
                                    )) => {
                                        format!(
                                            "opaque scope_equal={} reference_equal={} prior_encoded_bytes={} snapshot_encoded_bytes={}",
                                            left.scope() == right.scope(),
                                            left == right,
                                            left.encoded_byte_length(),
                                            right.encoded_byte_length()
                                        )
                                    }
                                    Some((
                                        ModelEvent::ToolCall { call: left },
                                        ModelEvent::ToolCall { call: right },
                                    )) => format!(
                                        "tool call_id_equal={} name_equal={} arguments_equal={}",
                                        left.call_id == right.call_id,
                                        left.name == right.name,
                                        left.arguments == right.arguments
                                    ),
                                    Some((
                                        ModelEvent::ReasoningItem { text: left },
                                        ModelEvent::ReasoningItem { text: right },
                                    )) => format!(
                                        "reasoning prior_bytes={} snapshot_bytes={}",
                                        left.len(),
                                        right.len()
                                    ),
                                    Some((
                                        ModelEvent::HostedImage { item: left },
                                        ModelEvent::HostedImage { item: right },
                                    )) => format!(
                                        "hosted_image id_equal={} binding_equal={} media_type_equal={} bytes_equal={} prior_bytes={} snapshot_bytes={}",
                                        left.output_item_id == right.output_item_id,
                                        left.provider_binding == right.provider_binding,
                                        left.media_type == right.media_type,
                                        left.bytes == right.bytes,
                                        left.bytes.len(),
                                        right.bytes.len()
                                    ),
                                    Some(_) => "event_kind_mismatch".to_owned(),
                                    None => "index_count_or_opaque_shape_mismatch".to_owned(),
                                };
                                return Err(protocol_error(format!(
                                    "completed output disagrees with completed non-text items (snapshot_index={index} prior_index={prior_index:?} prior_present={} prior_events={} snapshot_events={} detail={detail})",
                                    prior.is_some(),
                                    prior_events.len(),
                                    decoded.events.len()
                                )));
                            }
                            completed_item_index += 1;
                        }
                    }
                    if completed_item_index < self.completed_items.len() {
                        return Err(protocol_error(
                            "completed output omitted completed non-text items",
                        ));
                    }
                    self.text.validate_snapshot(output)?;
                    self.reasoning_summary
                        .validate_reasoning_summary_snapshot(output)?;
                    text_events.append(&mut decoded.events);
                    decoded.events = text_events;
                    decoded.reasoning_summaries = reasoning_summaries;
                }
                if let Some(receiver) = self.compaction.take() {
                    let output = event
                        .response
                        .as_ref()
                        .and_then(|r| r["output"].as_array())
                        .map(Vec::as_slice);
                    decoded
                        .completion
                        .as_mut()
                        .expect("decoded completed response")
                        .checkpoint = Some(receiver.finish(
                        output,
                        self.completed_items.iter().filter_map(|item| item.index),
                    )?);
                }
                Ok(decoded)
            }
            "error" => Err(error_event::decode(
                data,
                self.profile,
                continuation_requested,
            )),
            "response.failed" => Err(decode_provider_failure(
                self.profile,
                event.response,
                continuation_requested,
            )),
            "response.incomplete" => Err(decode_incomplete(self.profile, event.response)),
            "response.image_generation_call.in_progress"
            | "response.image_generation_call.generating"
            | "response.image_generation_call.completed"
            | "response.image_generation_call.partial_image"
                if self.hosted_image_enabled =>
            {
                Ok(decoded(Vec::new()))
            }
            "response.metadata" if self.profile == ResponsesWireProfile::CodexSubscription => {
                Ok(decoded(Vec::new()))
            }
            "keepalive"
            | "response.created"
            | "response.in_progress"
            | "response.output_item.added"
            | "response.content_part.added"
            | "response.function_call_arguments.delta"
            | "response.function_call_arguments.done"
            | "response.reasoning_summary_part.added"
            | "response.reasoning_summary_part.done"
            | "response.reasoning_text.done" => Ok(decoded(Vec::new())),
            unknown => Err(protocol_error(format!(
                "unsupported Responses event `{unknown}`"
            ))),
        }
    }

    fn reasoning_summaries_from_item(
        &mut self,
        output_index: Option<usize>,
        item: &Value,
    ) -> Result<Vec<ReasoningSummary>, ModelProviderError> {
        if item.get("type").and_then(Value::as_str) != Some("reasoning") {
            return Ok(Vec::new());
        }
        let Some(summary) = item.get("summary") else {
            return Ok(Vec::new());
        };
        let summary = summary
            .as_array()
            .ok_or_else(|| protocol_error("completed reasoning item summary is not an array"))?;
        if summary.is_empty() {
            return Ok(Vec::new());
        }
        let output_index = output_index
            .ok_or_else(|| protocol_error("completed reasoning summary omitted `output_index`"))?;
        let item_id = item
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .ok_or_else(|| protocol_error("completed reasoning summary omitted non-empty `id`"))?;
        let mut suffixes = Vec::new();
        for (summary_index, part) in summary.iter().enumerate() {
            if part.get("type").and_then(Value::as_str) != Some("summary_text") {
                return Err(protocol_error(
                    "completed reasoning summary has unsupported content",
                ));
            }
            let text = part.get("text").and_then(Value::as_str).ok_or_else(|| {
                protocol_error("completed reasoning summary omitted string `text`")
            })?;
            if let Some(suffix) =
                self.reasoning_summary_suffix(output_index, summary_index, item_id, text, true)?
            {
                suffixes.push(suffix);
            }
        }
        Ok(suffixes)
    }

    fn reasoning_summary_suffix(
        &mut self,
        output_index: usize,
        summary_index: usize,
        item_id: &str,
        text: &str,
        final_text: bool,
    ) -> Result<Option<ReasoningSummary>, ModelProviderError> {
        let position = (output_index, summary_index);
        let starts_part = self.last_presented_reasoning_summary_part != Some(position);
        let suffix = self.reasoning_summary.text_suffix(
            Some(output_index),
            Some(summary_index),
            Some(item_id),
            text,
            final_text,
        )?;
        if suffix.is_some() {
            self.last_presented_reasoning_summary_part = Some(position);
        }
        Ok(suffix.map(|text| ReasoningSummary { text, starts_part }))
    }
}

fn summary_output_index(event: &ResponsesStreamEvent) -> Result<usize, ModelProviderError> {
    event
        .output_index
        .ok_or_else(|| protocol_error("reasoning summary text event omitted `output_index`"))
}

fn summary_index(event: &ResponsesStreamEvent) -> Result<usize, ModelProviderError> {
    event
        .summary_index
        .as_ref()
        .and_then(Value::as_u64)
        .and_then(|index| usize::try_from(index).ok())
        .ok_or_else(|| protocol_error("reasoning summary text event omitted valid `summary_index`"))
}

fn summary_item_id(event: &ResponsesStreamEvent) -> Result<&str, ModelProviderError> {
    event
        .item_id
        .as_deref()
        .filter(|item_id| !item_id.is_empty())
        .ok_or_else(|| protocol_error("reasoning summary text event omitted non-empty `item_id`"))
}

fn decode_output_item(
    item: Value,
    profile: ResponsesWireProfile,
    opaque_scope: Option<&OpaqueContinuationScope>,
    provider_binding: &str,
    hosted_image_enabled: bool,
    source: CompletedItemSource,
) -> Result<DecodedResponsesEvent, ModelProviderError> {
    if let Some((item_family, status_class)) = invalid_completed_item_status(&item) {
        return Err(protocol_error(format!(
            "completed output item has non-completed status (source={} item_family={} status_class={})",
            source.label(),
            item_family.label(),
            status_class.label(),
        )));
    }
    let item_kind = item
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| protocol_error("output item omitted string `type`"))?;

    match item_kind {
        "image_generation_call" => {
            if !hosted_image_enabled {
                return Err(protocol_error(
                    "unadvertised hosted image generation output",
                ));
            }
            let id = item
                .get("id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
                .ok_or_else(|| protocol_error("completed image generation omitted item id"))?;
            if item.get("status").and_then(Value::as_str) != Some("completed") {
                return Err(protocol_error("image generation item is not completed"));
            }
            let encoded = item
                .get("result")
                .and_then(Value::as_str)
                .ok_or_else(|| protocol_error("completed image generation omitted result"))?;
            if encoded.len() > 32 * 1024 * 1024 * 4 / 3 + 4 {
                return Err(protocol_error(
                    "image generation result exceeds the 32 MiB media limit",
                ));
            }
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(encoded)
                .map_err(|_| protocol_error("image generation result is not valid base64"))?;
            if bytes.len() > 32 * 1024 * 1024 {
                return Err(protocol_error(
                    "image generation result exceeds the 32 MiB media limit",
                ));
            }
            let media_type = if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
                "image/png"
            } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
                "image/jpeg"
            } else {
                return Err(protocol_error(
                    "image generation result is not a supported PNG or JPEG",
                ));
            };
            crate::adapters::image::validate_generated_image(&bytes, media_type)
                .map_err(protocol_error)?;
            Ok(decoded(vec![ModelEvent::HostedImage {
                item: crate::domain::model::HostedImageOutput {
                    output_item_id: id.to_owned(),
                    provider_binding: provider_binding.to_owned(),
                    media_type: media_type.to_owned(),
                    bytes,
                },
            }]))
        }
        "function_call" => {
            let function_call: FunctionCallItem =
                serde_json::from_value(item).map_err(|error| {
                    protocol_error(format!("invalid completed function call: {error}"))
                })?;
            match profile {
                ResponsesWireProfile::ChatGptSubscription
                    if function_call.namespace.as_deref() != Some(ECHIDNA_TOOL_NAMESPACE) =>
                {
                    return Err(protocol_error(
                        "subscription function call omitted the advertised `echidna` namespace",
                    ));
                }
                ResponsesWireProfile::CodexSubscription if function_call.namespace.is_some() => {
                    return Err(protocol_error(
                        "Codex subscription function call included an unsupported namespace",
                    ));
                }
                _ => {}
            }
            Ok(decoded(vec![function_event(
                function_call.call_id,
                function_call.name,
                function_call.arguments,
            )?]))
        }
        "reasoning" => decode_reasoning_item(item, profile, opaque_scope),
        unknown => Err(protocol_error(format!(
            "unsupported completed output item `{unknown}`"
        ))),
    }
}

#[derive(Clone, Copy)]
enum CompletedItemSource {
    OutputItemDone,
    CompletedSnapshot,
}

impl CompletedItemSource {
    fn label(self) -> &'static str {
        match self {
            Self::OutputItemDone => "output_item_done",
            Self::CompletedSnapshot => "completed_snapshot",
        }
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum CompletedItemFamily {
    Reasoning,
    FunctionCall,
    Other,
}

impl CompletedItemFamily {
    fn label(self) -> &'static str {
        match self {
            Self::Reasoning => "reasoning",
            Self::FunctionCall => "function_call",
            Self::Other => "other",
        }
    }
}

#[derive(Clone, Copy)]
enum CompletedItemStatusClass {
    KnownNonCompleted,
    NullOutsideReasoning,
    UnknownString,
    NonString,
}

impl CompletedItemStatusClass {
    fn label(self) -> &'static str {
        match self {
            Self::KnownNonCompleted => "known_non_completed",
            Self::NullOutsideReasoning => "null_outside_reasoning",
            Self::UnknownString => "unknown_string",
            Self::NonString => "non_string",
        }
    }
}

fn invalid_completed_item_status(
    item: &Value,
) -> Option<(CompletedItemFamily, CompletedItemStatusClass)> {
    let item_family = match item.get("type").and_then(Value::as_str) {
        Some("reasoning") => CompletedItemFamily::Reasoning,
        Some("function_call") => CompletedItemFamily::FunctionCall,
        _ => CompletedItemFamily::Other,
    };
    let status_class = match item.get("status") {
        None => return None,
        Some(Value::String(status)) if status == "completed" => return None,
        Some(Value::Null) if item_family == CompletedItemFamily::Reasoning => return None,
        Some(Value::String(status))
            if matches!(
                status.as_str(),
                "in_progress" | "incomplete" | "failed" | "cancelled"
            ) =>
        {
            CompletedItemStatusClass::KnownNonCompleted
        }
        Some(Value::String(_)) => CompletedItemStatusClass::UnknownString,
        Some(Value::Null) => CompletedItemStatusClass::NullOutsideReasoning,
        Some(_) => CompletedItemStatusClass::NonString,
    };
    Some((item_family, status_class))
}

fn decode_reasoning_item(
    item: Value,
    profile: ResponsesWireProfile,
    opaque_scope: Option<&OpaqueContinuationScope>,
) -> Result<DecodedResponsesEvent, ModelProviderError> {
    let reasoning: ReasoningItem = serde_json::from_value(item.clone())
        .map_err(|error| protocol_error(format!("invalid completed reasoning item: {error}")))?;
    let has_encrypted_content = reasoning
        .encrypted_content
        .as_ref()
        .is_some_and(has_encrypted_wire_content);

    let mut text = String::new();
    for content in reasoning.content.unwrap_or_default() {
        let kind = content
            .get("type")
            .and_then(Value::as_str)
            .ok_or_else(|| protocol_error("reasoning content omitted string `type`"))?;
        if kind != "reasoning_text" {
            return Err(protocol_error(format!(
                "unsupported completed reasoning content `{kind}`"
            )));
        }
        let part = content
            .get("text")
            .and_then(Value::as_str)
            .ok_or_else(|| protocol_error("reasoning text content omitted string `text`"))?;
        text.push_str(part);
    }

    if has_encrypted_content && (profile.is_subscription() || text.is_empty()) {
        let opaque = OpaqueReasoning::from_completed_item(&item).map_err(|error| {
            protocol_error(format!("invalid encrypted reasoning item: {error}"))
        })?;
        let scope = opaque_scope
            .cloned()
            .ok_or_else(|| protocol_error("reasoning item omitted delivery scope"))?;
        let reference = opaque.reference(scope).map_err(|error| {
            protocol_error(format!("invalid encrypted reasoning item: {error}"))
        })?;
        return Ok(DecodedResponsesEvent {
            events: vec![ModelEvent::OpaqueContinuation {
                reference: reference.clone(),
            }],
            reasoning_summaries: Vec::new(),
            completion: None,
            opaque_continuations: vec![DecodedOpaqueContinuation {
                reference,
                item: opaque,
            }],
        });
    }

    if text.is_empty() {
        Ok(decoded(Vec::new()))
    } else {
        // Some conforming services return an opaque encrypted sidecar next to
        // complete reasoning_text. The supported plaintext is sufficient for
        // generic output-item replay, so the wire-only sidecar stays inside
        // this Adapter and never widens the provider-neutral Core.
        Ok(decoded(vec![ModelEvent::ReasoningItem { text }]))
    }
}

fn has_encrypted_wire_content(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::String(value) => !value.is_empty(),
        Value::Array(_) | Value::Object(_) | Value::Bool(_) | Value::Number(_) => true,
    }
}

fn decode_completed(
    response: Option<&Value>,
    usage_required: bool,
    continuation_required: bool,
) -> Result<DecodedResponsesEvent, ModelProviderError> {
    let response = CompletedResponse::deserialize(
        response.ok_or_else(|| protocol_error("completed event omitted `response`"))?,
    )
    .map_err(|error| protocol_error(format!("invalid completed response: {error}")))?;

    let mut events = Vec::with_capacity(2);
    if response
        .status
        .as_deref()
        .is_some_and(|status| status != "completed")
    {
        return Err(protocol_error(
            "completed response has non-completed status",
        ));
    }
    match response.usage {
        Some(usage) => events.push(ModelEvent::Usage {
            usage: usage.into_model_usage()?,
        }),
        None if usage_required => {
            return Err(protocol_error(
                "completed response omitted required token Usage",
            ));
        }
        None => {}
    }
    let completion = if response.id.trim().is_empty() {
        if continuation_required {
            return Err(protocol_error(
                "completed response omitted a non-empty response identity required for incremental input",
            ));
        }
        ModelResponseCompletion::without_response_id()
    } else {
        ModelResponseCompletion::new(ProviderResponseId::new(response.id))
    };

    Ok(DecodedResponsesEvent {
        events,
        reasoning_summaries: Vec::new(),
        completion: Some(completion),
        opaque_continuations: Vec::new(),
    })
}

pub(super) fn continuation_rejected_http_body(body: &str) -> bool {
    serde_json::from_str::<HttpErrorEnvelope>(body)
        .ok()
        .and_then(|envelope| envelope.error)
        .and_then(|error| error.code)
        .as_deref()
        == Some(PREVIOUS_RESPONSE_NOT_FOUND_CODE)
}

fn decode_provider_failure(
    profile: ResponsesWireProfile,
    response: Option<Value>,
    continuation_requested: bool,
) -> ModelProviderError {
    let error = response
        .as_ref()
        .and_then(|value| value.get("error"))
        .cloned()
        .and_then(|value| serde_json::from_value::<ProviderErrorBody>(value).ok());
    if let Some(failure) = response.as_ref().and_then(validated_capacity_failure) {
        return failure;
    }
    let code = error.as_ref().and_then(|error| error.code.clone());
    if !profile.is_subscription()
        && continuation_requested
        && code.as_deref() == Some(PREVIOUS_RESPONSE_NOT_FOUND_CODE)
    {
        return ModelProviderError::ContinuationRejected {
            code: PREVIOUS_RESPONSE_NOT_FOUND_CODE.to_owned(),
        };
    }

    ModelProviderError::ProviderFailure {
        code,
        message: error.and_then(|error| error.message).unwrap_or_else(|| {
            if profile.is_subscription() {
                format!(
                    "{} Responses stream reported response.failed",
                    profile.subscription_label()
                )
            } else {
                "Responses provider failed without an error message".to_string()
            }
        }),
    }
}

fn decode_incomplete(profile: ResponsesWireProfile, response: Option<Value>) -> ModelProviderError {
    let reason = response
        .as_ref()
        .and_then(|value| value.get("incomplete_details"))
        .and_then(|value| value.get("reason"))
        .and_then(Value::as_str);

    ModelProviderError::ProviderFailure {
        code: Some("response_incomplete".to_string()),
        message: match (profile.is_subscription(), reason) {
            (true, Some(reason)) => format!(
                "{} Responses stream reported response.incomplete: {reason}",
                profile.subscription_label()
            ),
            (true, None) => format!(
                "{} Responses stream reported response.incomplete",
                profile.subscription_label()
            ),
            (false, reason) => format!(
                "Responses provider response was incomplete: {}",
                reason.unwrap_or("unknown")
            ),
        },
    }
}

pub(super) fn function_event(
    call_id: String,
    name: String,
    arguments: String,
) -> Result<ModelEvent, ModelProviderError> {
    if call_id.is_empty() || name.is_empty() {
        return Err(protocol_error(
            "completed function call requires non-empty `call_id` and `name`",
        ));
    }
    let arguments = serde_json::from_str(&arguments).map_err(|error| {
        let category = match error.classify() {
            serde_json::error::Category::Syntax => ToolArgumentErrorCategory::Syntax,
            serde_json::error::Category::Data => ToolArgumentErrorCategory::Data,
            serde_json::error::Category::Eof => ToolArgumentErrorCategory::Eof,
            serde_json::error::Category::Io => {
                return protocol_error("unexpected argument reader failure");
            }
        };
        ModelProviderError::InvalidToolArguments {
            diagnostic: ToolArgumentDiagnostic {
                category,
                line: error.line(),
                column: error.column(),
                arguments_bytes: arguments.len(),
            },
        }
    })?;

    Ok(ModelEvent::ToolCall {
        call: ToolCall::new(ToolCallId::new(call_id), ToolName::new(name), arguments),
    })
}

pub(super) fn decoded(events: Vec<ModelEvent>) -> DecodedResponsesEvent {
    DecodedResponsesEvent {
        events,
        reasoning_summaries: Vec::new(),
        completion: None,
        opaque_continuations: Vec::new(),
    }
}

fn decoded_summary(summary: Option<ReasoningSummary>) -> DecodedResponsesEvent {
    let mut decoded = decoded(Vec::new());
    if let Some(summary) = summary {
        decoded.reasoning_summaries.push(summary);
    }
    decoded
}

pub(super) fn capacity_failure(code: Option<&str>) -> Option<ModelProviderError> {
    (code == Some(CONTEXT_CAPACITY_CODE)).then(|| ModelProviderError::ContextCapacityExceeded {
        code: CONTEXT_CAPACITY_CODE.to_owned(),
    })
}

fn validated_capacity_failure(value: &Value) -> Option<ModelProviderError> {
    // HTTP errors and response.failed require their nested error envelope;
    // only the standalone SSE error event permits top-level error fields.
    value.get("error")?.as_object()?;
    let code = error_event::validated_code(value).ok()?;
    capacity_failure(code)
}

pub(super) fn http_failure(
    profile: ResponsesWireProfile,
    status: u16,
    continuation_requested: bool,
    body: &HttpErrorBody,
) -> ModelProviderError {
    if let HttpErrorBody::Complete(text) = body {
        if status == 400
            && let Some(failure) = serde_json::from_str::<Value>(text)
                .ok()
                .as_ref()
                .and_then(validated_capacity_failure)
        {
            return failure;
        }
        if !profile.is_subscription()
            && continuation_requested
            && continuation_rejected_http_body(text)
        {
            return ModelProviderError::ContinuationRejected {
                code: PREVIOUS_RESPONSE_NOT_FOUND_CODE.to_owned(),
            };
        }
    }
    if profile.is_subscription() {
        subscription_http_failure(profile, status, body)
    } else {
        let body = match body {
            HttpErrorBody::Complete(body) => body.clone(),
            HttpErrorBody::Unreadable(reason) => format!("error body unavailable: {reason}"),
            HttpErrorBody::Oversized => "error body exceeds the configured read limit".to_owned(),
        };
        ModelProviderError::HttpFailure { status, body }
    }
}

pub(super) fn subscription_http_failure(
    profile: ResponsesWireProfile,
    status: u16,
    body: &HttpErrorBody,
) -> ModelProviderError {
    let (code, detail) = match body {
        HttpErrorBody::Unreadable(reason) => (None, format!("error body unavailable: {reason}")),
        HttpErrorBody::Oversized => (None, "error body exceeds 65536 bytes".to_owned()),
        HttpErrorBody::Complete(body) => (
            serde_json::from_str::<HttpErrorEnvelope>(body)
                .ok()
                .and_then(|envelope| envelope.error)
                .and_then(|error| error.code),
            body.clone(),
        ),
    };
    ModelProviderError::ProviderFailure {
        code,
        message: format!(
            "{} Responses request failed with HTTP {status}: {detail}",
            profile.subscription_label()
        ),
    }
}

pub(super) fn protocol_error(message: impl Into<String>) -> ModelProviderError {
    ModelProviderError::ProtocolFailure {
        message: message.into(),
    }
}

#[derive(Debug, Deserialize)]
struct FunctionCallItem {
    call_id: String,
    name: String,
    arguments: String,
    #[serde(default)]
    namespace: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ReasoningItem {
    #[serde(default)]
    content: Option<Vec<Value>>,
    #[serde(default)]
    encrypted_content: Option<Value>,
}

#[derive(Debug, Deserialize)]
struct CompletedResponse {
    #[serde(default)]
    status: Option<String>,
    #[serde(rename = "id")]
    #[serde(default)]
    id: String,
    #[serde(default)]
    usage: Option<ResponseUsage>,
}

#[derive(Debug, Deserialize)]
struct ResponseUsage {
    input_tokens: u64,
    output_tokens: u64,
    #[serde(default)]
    input_tokens_details: Option<InputTokensDetails>,
    #[serde(default)]
    output_tokens_details: Option<OutputTokensDetails>,
}

impl ResponseUsage {
    fn into_model_usage(self) -> Result<ModelUsage, ModelProviderError> {
        let cached_input_tokens = self
            .input_tokens_details
            .and_then(|details| details.cached_tokens);
        let reasoning_output_tokens = self
            .output_tokens_details
            .and_then(|details| details.reasoning_tokens);
        let usage = ModelUsage {
            input_tokens: self.input_tokens,
            output_tokens: self.output_tokens,
            cached_input_tokens,
            reasoning_output_tokens,
        };
        usage.validate().map_err(|error| {
            let (field, subset, total) = match error {
                ModelUsageError::CachedInputExceedsTotal {
                    cached_input_tokens,
                    input_tokens,
                } => (
                    "input_tokens_details.cached_tokens",
                    cached_input_tokens,
                    input_tokens,
                ),
                ModelUsageError::ReasoningOutputExceedsTotal {
                    reasoning_output_tokens,
                    output_tokens,
                } => (
                    "output_tokens_details.reasoning_tokens",
                    reasoning_output_tokens,
                    output_tokens,
                ),
            };
            protocol_error(format!(
                "invalid completed response Usage: `{field}` {subset} exceeds total {total}"
            ))
        })?;
        Ok(usage)
    }
}

#[derive(Debug, Deserialize)]
struct InputTokensDetails {
    #[serde(default)]
    cached_tokens: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct OutputTokensDetails {
    #[serde(default)]
    reasoning_tokens: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct ProviderErrorBody {
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    message: Option<String>,
}

#[derive(Debug, Deserialize)]
struct HttpErrorEnvelope {
    #[serde(default)]
    error: Option<ProviderErrorBody>,
}
