//! Selected observations for the explicitly installed CLI presenter.
//! This vocabulary has no persistence or model-delivery authority.

use std::sync::Arc;

use serde_json::Value;

use crate::domain::model::ModelEvent;
use crate::ports::model::{ModelProviderError, ModelRequestPresentation};

pub(crate) trait ResponsesObserver: Send + Sync {
    fn role(&self) -> &'static str;
    fn begin(&self, presentation: ModelRequestPresentation) -> Box<dyn RequestObserver>;
    fn notify(&self, notice: ResponseNotice);

    fn full_debug(&self) -> bool;
}

pub(crate) trait RequestObserver: Send {
    fn observe(&mut self, event: ResponsePresentation);
}

#[derive(Debug)]
pub(crate) enum ResponseNotice {
    RetryDiscarded {
        retry: usize,
        presentation: ModelRequestPresentation,
    },
    CaptureSaved {
        path: String,
    },
    CaptureFailed {
        kind: std::io::ErrorKind,
    },
}

#[derive(Debug)]
pub(crate) enum ResponsePresentation {
    Request {
        value: Value,
        omitted: Vec<&'static str>,
    },

    Status(u16, Option<crate::domain::capabilities::Moment>),

    ErrorBody(Value),
    TransportError(String),

    Omitted(&'static str),
    ModelEvent {
        event: ModelEvent,
        reasoning_item_matches_deltas: bool,
    },
    ReasoningSummary {
        text: String,
        starts_part: bool,
    },
    Completed,
    Rejected {
        protocol_error: bool,
        response: String,
    },
    Interrupted,
}

pub(super) struct RequestOutput {
    observer: Box<dyn RequestObserver>,
    completed: bool,
    pending_reasoning_deltas: String,

    full_debug: bool,
}

impl RequestOutput {
    pub(super) fn new(
        observer: &Arc<dyn ResponsesObserver>,
        presentation: ModelRequestPresentation,
    ) -> Self {
        Self {
            observer: observer.begin(presentation),
            completed: false,
            pending_reasoning_deltas: String::new(),

            full_debug: observer.full_debug(),
        }
    }

    pub(super) fn request(&mut self, request_body: &[u8]) {
        if !self.full_debug {
            return;
        }
        match serde_json::from_slice::<Value>(request_body) {
            Ok(mut value) => {
                let fields = [
                    "model",
                    "instructions",
                    "input",
                    "messages",
                    "response_format",
                    "text",
                    "previous_response_id",
                ];
                let object = value.as_object_mut().expect("encoded request is an object");
                let hosted_image_tool = object
                    .get("tools")
                    .and_then(Value::as_array)
                    .and_then(|tools| {
                        tools.iter().find(|tool| {
                            tool.get("type").and_then(Value::as_str) == Some("image_generation")
                        })
                    })
                    .cloned();
                let mut omitted = Vec::new();
                if object.contains_key("tools") {
                    omitted.push("tool_definitions");
                }
                if object
                    .keys()
                    .any(|key| key != "tools" && !fields.contains(&key.as_str()))
                {
                    omitted.push("other_request_fields");
                }
                object.retain(|key, _| fields.contains(&key.as_str()));
                if let Some(tool) = hosted_image_tool {
                    object.insert("hosted_image_tool".to_owned(), tool);
                }
                if let Some(items) = object.get_mut("input").and_then(Value::as_array_mut) {
                    for item in items {
                        if let Some(fields) = item.as_object_mut()
                            && fields.remove("encrypted_content").is_some()
                        {
                            fields.insert(
                                "omitted".to_owned(),
                                Value::String("opaque_continuation".to_owned()),
                            );
                            if !omitted.contains(&"opaque_continuation") {
                                omitted.push("opaque_continuation");
                            }
                        }
                    }
                }
                self.observer
                    .observe(ResponsePresentation::Request { value, omitted });
            }
            Err(_) => self.response_omitted("request content view unavailable"),
        }
    }

    pub(super) fn status(&mut self, status: u16, headers: &reqwest::header::HeaderMap) {
        let until = (status == 429)
            .then(|| {
                let raw = headers.get(reqwest::header::RETRY_AFTER)?.to_str().ok()?;
                let stamp = if let Ok(seconds) = raw.parse::<u32>() {
                    time::OffsetDateTime::now_utc() + time::Duration::seconds(i64::from(seconds))
                } else {
                    time::OffsetDateTime::parse(raw, &time::format_description::well_known::Rfc2822)
                        .ok()?
                };
                Some(crate::domain::capabilities::Moment(stamp))
            })
            .flatten();
        self.observer
            .observe(ResponsePresentation::Status(status, until));
    }

    pub(super) fn transport_error(&mut self, error: &ModelProviderError) {
        // Only these transport classifications omit URLs, headers and body data.
        if self.full_debug
            && matches!(
                error,
                ModelProviderError::ConnectionFailure { .. }
                    | ModelProviderError::TransportFailure { .. }
                    | ModelProviderError::ResponseInterrupted { .. }
            )
        {
            self.observer
                .observe(ResponsePresentation::TransportError(error.to_string()));
        }
    }

    pub(super) fn http_error_body(&mut self, data: &str) {
        if !self.full_debug {
            return;
        }
        let value = serde_json::from_str(data).unwrap_or_else(|_| Value::String(data.to_owned()));
        self.observer
            .observe(ResponsePresentation::ErrorBody(value));
    }

    pub(super) fn response_omitted(&mut self, reason: &'static str) {
        if !self.full_debug {
            return;
        }
        self.observer.observe(ResponsePresentation::Omitted(reason));
    }

    pub(super) fn model_event(&mut self, event: &ModelEvent) {
        let reasoning_item_matches_deltas = match event {
            ModelEvent::ReasoningDelta { text } => {
                self.pending_reasoning_deltas.push_str(text);
                false
            }
            ModelEvent::ReasoningItem { text } => {
                let same = self.pending_reasoning_deltas == *text;
                self.pending_reasoning_deltas.clear();
                same
            }
            _ => false,
        };
        self.observer.observe(ResponsePresentation::ModelEvent {
            event: event.clone(),
            reasoning_item_matches_deltas,
        });
    }

    pub(super) fn reasoning_summary(&mut self, text: &str, starts_part: bool) {
        self.observer
            .observe(ResponsePresentation::ReasoningSummary {
                text: text.to_owned(),
                starts_part,
            });
    }

    pub(super) fn completed(&mut self) {
        self.completed = true;
        self.observer.observe(ResponsePresentation::Completed);
    }

    pub(super) fn rejected(&mut self, error: &ModelProviderError, data: &str) {
        self.completed = true;
        self.observer.observe(ResponsePresentation::Rejected {
            protocol_error: matches!(
                error,
                ModelProviderError::ProtocolFailure { .. }
                    | ModelProviderError::InvalidToolArguments { .. }
            ),
            response: data.to_owned(),
        });
    }

    pub(super) fn rejected_event(
        &mut self,
        error: &ModelProviderError,
        data: &str,
        subscription: bool,
    ) {
        match sse_error_content(data) {
            Some(content) => self.rejected(error, &content),
            None if subscription => self.rejected(
                error,
                "[unparseable subscription event omitted; it may contain opaque continuation]",
            ),
            None => self.rejected(error, data),
        }
    }
}

fn sse_error_content(data: &str) -> Option<String> {
    let mut value = serde_json::from_str::<Value>(data).ok()?;
    if omit_opaque(&mut value) {
        Some(value.to_string())
    } else {
        Some(data.to_owned())
    }
}

fn omit_opaque(value: &mut Value) -> bool {
    match value {
        Value::Object(fields) => {
            let mut omitted = fields.remove("encrypted_content").is_some();
            if omitted {
                fields.insert(
                    "encrypted_content".to_owned(),
                    Value::String("[opaque continuation omitted]".to_owned()),
                );
            }
            for child in fields.values_mut() {
                omitted |= omit_opaque(child);
            }
            omitted
        }
        Value::Array(items) => {
            let mut omitted = false;
            for item in items {
                omitted |= omit_opaque(item);
            }
            omitted
        }
        _ => false,
    }
}

impl Drop for RequestOutput {
    fn drop(&mut self) {
        if !self.completed {
            self.observer.observe(ResponsePresentation::Interrupted);
        }
    }
}
