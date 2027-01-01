//! OpenAI-compatible Chat Completions. Transport, credentials and tool argument
//! validation remain shared with Responses. Chat always sends full messages.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::response::{
    DecodedResponsesEvent, capacity_failure, decoded, function_event, protocol_error,
};
use super::{ImageArtifactResolver, ResponsesHttpConfig, request, request_encoding_error};
use crate::domain::model::{ContentItem, MessageRole, ModelEvent, ModelUsage};
use crate::ports::model::{ModelProviderError, ModelRequest, ModelResponseCompletion};

#[derive(Serialize)]
#[serde(tag = "role", rename_all = "lowercase")]
enum Message {
    System {
        content: String,
    },
    User {
        content: UserContent,
    },
    Assistant(Assistant),
    Tool {
        tool_call_id: String,
        content: String,
    },
}

#[derive(Serialize)]
#[serde(untagged)]
enum UserContent {
    Text(String),
    Parts(Vec<Value>),
}

#[derive(Default, Serialize)]
struct Assistant {
    #[serde(skip_serializing_if = "String::is_empty")]
    content: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    reasoning_content: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tool_calls: Vec<Value>,
}

// Text, reasoning and calls from a single assistant step share one message.
// Tool results and subsequent user input start separate messages.
fn assistant(messages: &mut Vec<Message>) -> &mut Assistant {
    if !matches!(messages.last(), Some(Message::Assistant(_))) {
        messages.push(Message::Assistant(Assistant::default()));
    }
    let Some(Message::Assistant(item)) = messages.last_mut() else {
        unreachable!()
    };
    item
}

fn append_text(messages: &mut Vec<Message>, role: MessageRole, text: String) {
    if role == MessageRole::Assistant {
        assistant(messages).content.push_str(&text);
        return;
    }
    match messages.last_mut() {
        Some(Message::User {
            content: UserContent::Text(previous),
        }) => {
            previous.push_str("\n\n");
            previous.push_str(&text);
        }
        Some(Message::User {
            content: UserContent::Parts(parts),
        }) => parts.push(json!({"type":"text","text":text})),
        _ => messages.push(Message::User {
            content: UserContent::Text(text),
        }),
    }
}

fn user_part(messages: &mut Vec<Message>, part: Value) {
    if let Some(Message::User { content }) = messages.last_mut() {
        match content {
            UserContent::Text(text) => {
                *content = UserContent::Parts(vec![json!({"type":"text","text":text}), part]);
            }
            UserContent::Parts(parts) => parts.push(part),
        }
    } else {
        messages.push(Message::User {
            content: UserContent::Parts(vec![part]),
        });
    }
}

pub(super) fn encode(
    request: ModelRequest,
    config: &ResponsesHttpConfig,
    resolver: Option<&ImageArtifactResolver>,
) -> Result<Value, ModelProviderError> {
    let (input, _, _) = request.into_parts();
    let mut messages = Vec::with_capacity(input.content_items.len() + 1);
    if !input.instructions.is_empty() {
        messages.push(Message::System {
            content: input.instructions,
        });
    }
    for item in input.content_items {
        match item {
            ContentItem::Text { role, text } => append_text(&mut messages, role, text),
            ContentItem::AudioArtifact { role, artifact_id } => append_text(
                &mut messages,
                role,
                ContentItem::audio_reference_text(&artifact_id),
            ),
            ContentItem::ImageArtifact {
                role: MessageRole::User,
                artifact_id,
            } => {
                let resolver = resolver.ok_or_else(|| {
                    request_encoding_error(format!(
                        "image artifact {artifact_id} requires a configured Artifact resolver"
                    ))
                })?;
                let (media_type, bytes, _) = resolver(&artifact_id)?;
                let url = request::image_url(media_type, bytes)?;
                user_part(
                    &mut messages,
                    json!({"type":"image_url","image_url":{"url":url}}),
                );
            }
            ContentItem::Reasoning { text } => {
                if text.is_empty() {
                    return Err(request_encoding_error(
                        "completed reasoning input requires non-empty text",
                    ));
                }
                assistant(&mut messages).reasoning_content.push_str(&text);
            }
            ContentItem::ToolCall { call } => assistant(&mut messages).tool_calls.push(json!({
                "id":call.call_id.as_str(),"type":"function",
                "function":{"name":call.name.as_str(),"arguments":call.arguments.to_string()}
            })),
            ContentItem::ToolResult { result } => messages.push(Message::Tool {
                tool_call_id: result.call_id.to_string(),
                content: request::tool_output(&result)?,
            }),
            ContentItem::ImageArtifact {
                role: MessageRole::Assistant,
                ..
            }
            | ContentItem::OpaqueContinuation { .. } => {
                return Err(request_encoding_error(
                    "Chat Completions cannot replay Responses hosted images or opaque reasoning",
                ));
            }
            ContentItem::Compaction { .. } => {
                return Err(request_encoding_error(
                    "Chat Completions cannot use a Responses checkpoint. Continue with the original provider and model.",
                ));
            }
            ContentItem::Unsupported { content_kind } => {
                return Err(request_encoding_error(format!(
                    "unsupported Chat Completions content: {content_kind}"
                )));
            }
        }
    }
    let mut body = json!({"model":config.model,"messages":messages,"stream":true});
    if config.capabilities.usage_reporting {
        body["stream_options"] = json!({"include_usage":true});
    }
    if !input.tool_specs.is_empty() {
        body["tools"]=Value::Array(input.tool_specs.into_iter().map(|spec|json!({
            "type":"function", "function":{"name":spec.name.as_str(),"description":spec.description,"parameters":spec.input_schema}
        })).collect());
    }
    if input.requirements.structured_output {
        body["response_format"] = json!({"type":"json_object"});
    }
    if let Some(limit) = input.requirements.max_output_tokens {
        body["max_tokens"] = limit.into();
    }
    if let Some(effort) = input.requirements.reasoning_effort {
        body["reasoning_effort"] = effort.as_str().into();
    }
    Ok(body)
}

#[derive(Deserialize)]
struct Chunk {
    object: Option<String>,
    error: Option<StreamError>,
    choices: Option<Vec<Choice>>,
    usage: Option<Usage>,
}

#[derive(Deserialize)]
struct StreamError {
    message: String,
    code: Option<Value>,
}

#[derive(Deserialize)]
struct Choice {
    index: usize,
    delta: Delta,
    finish_reason: Option<String>,
}

#[derive(Deserialize)]
struct Delta {
    role: Option<String>,
    content: Option<String>,
    reasoning_content: Option<String>,
    reasoning: Option<String>,
    tool_calls: Option<Vec<CallDelta>>,
    refusal: Option<String>,
    function_call: Option<Value>,
}

#[derive(Deserialize)]
struct CallDelta {
    index: usize,
    id: Option<String>,
    #[serde(rename = "type")]
    kind: Option<String>,
    function: FunctionDelta,
}

#[derive(Deserialize)]
struct FunctionDelta {
    name: Option<String>,
    arguments: Option<String>,
}

#[derive(Deserialize)]
struct Usage {
    prompt_tokens: u64,
    completion_tokens: u64,
    prompt_tokens_details: Option<PromptDetails>,
    prompt_cache_hit_tokens: Option<u64>,
    completion_tokens_details: Option<CompletionDetails>,
}

#[derive(Deserialize)]
struct PromptDetails {
    cached_tokens: Option<u64>,
}

#[derive(Deserialize)]
struct CompletionDetails {
    reasoning_tokens: Option<u64>,
}

#[derive(Default)]
struct Call {
    id: String,
    name: String,
    arguments: String,
}

#[derive(Default)]
pub(super) struct Decoder {
    calls: Vec<Call>,
    reasoning: String,
    finished: bool,
    usage: Option<ModelUsage>,
}

impl Decoder {
    pub(super) fn decode(
        &mut self,
        data: &str,
        usage_required: bool,
    ) -> Result<DecodedResponsesEvent, ModelProviderError> {
        if data.trim() == "[DONE]" {
            return self.complete(usage_required);
        }
        let chunk: Chunk = serde_json::from_str(data)
            .map_err(|error| protocol_error(format!("invalid Chat Completions chunk: {error}")))?;
        if let Some(error) = chunk.error {
            let code = error.code.map(|value| match value {
                Value::String(code) => code,
                other => other.to_string(),
            });
            return Err(capacity_failure(code.as_deref()).unwrap_or(
                ModelProviderError::ProviderFailure {
                    code,
                    message: error.message,
                },
            ));
        }
        if chunk
            .object
            .as_deref()
            .is_some_and(|kind| kind != "chat.completion.chunk")
        {
            return Err(protocol_error("expected a chat.completion.chunk event"));
        }
        let mut choices = chunk
            .choices
            .ok_or_else(|| protocol_error("Chat Completions chunk omitted choices"))?;
        let mut events = Vec::new();
        // A provider may send usage on the finishing choice or in one
        // additional choices:[] chunk immediately before [DONE].
        if choices.len() == 1 && choices[0].index == 0 && !self.finished {
            let choice = choices.pop().unwrap();
            self.delta(choice.delta, &mut events)?;
            if let Some(reason) = choice.finish_reason {
                match reason.as_str() {
                    "stop" if self.calls.is_empty() => {}
                    "tool_calls" if !self.calls.is_empty() => {}
                    _ => {
                        return Err(protocol_error(format!(
                            "incomplete or inconsistent Chat Completions finish_reason: {reason}"
                        )));
                    }
                }
                self.finished = true;
            }
        } else if !choices.is_empty() || !self.finished || chunk.usage.is_none() {
            return Err(protocol_error(
                "expected a single Chat Completions choice at index 0 before completion",
            ));
        }
        if let Some(report) = chunk.usage {
            if self.usage.is_some() || !self.finished {
                return Err(protocol_error(
                    "expected one terminal Chat Completions usage report",
                ));
            }
            let usage = ModelUsage {
                input_tokens: report.prompt_tokens,
                output_tokens: report.completion_tokens,
                cached_input_tokens: report
                    .prompt_tokens_details
                    .and_then(|details| details.cached_tokens)
                    .or(report.prompt_cache_hit_tokens),
                reasoning_output_tokens: report
                    .completion_tokens_details
                    .and_then(|details| details.reasoning_tokens),
            };
            usage
                .validate()
                .map_err(|error| protocol_error(error.to_string()))?;
            self.usage = Some(usage);
        }
        Ok(decoded(events))
    }

    fn delta(
        &mut self,
        delta: Delta,
        events: &mut Vec<ModelEvent>,
    ) -> Result<(), ModelProviderError> {
        if delta
            .role
            .as_deref()
            .is_some_and(|role| role != "assistant")
            || delta.function_call.is_some()
        {
            return Err(protocol_error(
                "expected assistant deltas with modern tool_calls",
            ));
        }
        if let Some(message) = delta.refusal {
            return Err(ModelProviderError::ProviderFailure {
                code: Some("refusal".into()),
                message,
            });
        }
        if let Some(text) = delta.reasoning_content.filter(|text| !text.is_empty()) {
            self.reasoning.push_str(&text);
            events.push(ModelEvent::ReasoningDelta { text });
        } else if let Some(text) = delta.reasoning.filter(|text| !text.is_empty()) {
            events.push(ModelEvent::ReasoningDelta { text });
        }
        if let Some(text) = delta.content.filter(|text| !text.is_empty()) {
            events.push(ModelEvent::TextDelta { text });
        }
        for part in delta.tool_calls.into_iter().flatten() {
            if part.kind.as_deref().is_some_and(|kind| kind != "function") {
                return Err(protocol_error("only function tool calls are supported"));
            }
            if part.index == self.calls.len() {
                self.calls.push(Call::default());
            }
            let call = self
                .calls
                .get_mut(part.index)
                .ok_or_else(|| protocol_error("missing preceding tool call index"))?;
            if let Some(id) = part.id.filter(|id| !id.is_empty()) {
                if !call.id.is_empty() && call.id != id {
                    return Err(protocol_error("tool call id changed within a choice"));
                }
                call.id = id;
            }
            if let Some(name) = part.function.name {
                call.name.push_str(&name);
            }
            if let Some(arguments) = part.function.arguments {
                call.arguments.push_str(&arguments);
            }
        }
        Ok(())
    }

    fn complete(
        &mut self,
        usage_required: bool,
    ) -> Result<DecodedResponsesEvent, ModelProviderError> {
        if !self.finished {
            return Err(protocol_error(
                "Chat Completions ended without a finish_reason",
            ));
        }
        let mut events = Vec::new();
        if !self.reasoning.is_empty() {
            events.push(ModelEvent::ReasoningItem {
                text: std::mem::take(&mut self.reasoning),
            });
        }
        for call in self.calls.drain(..) {
            events.push(function_event(call.id, call.name, call.arguments)?);
        }
        if let Some(usage) = self.usage {
            events.push(ModelEvent::Usage { usage });
        } else if usage_required {
            return Err(protocol_error(
                "completed response omitted required token Usage",
            ));
        }
        let mut result = decoded(events);
        result.completion = Some(ModelResponseCompletion::without_response_id());
        Ok(result)
    }
}
