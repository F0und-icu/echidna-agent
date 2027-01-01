//! Shared HTTP/SSE transport with an explicitly configured wire codec.

mod catalog;
mod chat;
mod compaction;
mod failure_capture;
pub(crate) mod presentation;
mod request;
mod response;

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use async_stream::try_stream;
use eventsource_stream::{EventStreamError, Eventsource};
use futures_util::StreamExt;
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderValue};

use crate::adapters::credentials::{
    AccountBoundCredential, CHATGPT_ACCOUNT_ID, CredentialResolution, CredentialSource,
    CredentialSourceError, bearer_header,
};
use crate::adapters::http_error_body::{
    HttpErrorBody, MAX_HTTP_ERROR_BODY_BYTES, read_bounded_http_error_body,
};
use crate::domain::artifacts::ArtifactId;
use crate::domain::model::{
    ContentItem, ModelCapabilities, OpaqueContinuationReference, OpaqueContinuationScope,
};
use crate::domain::request_audit::RequestAdapterVersion;
use crate::ports::model::{
    ContinuationRetention, ModelEventStream, ModelProvider, ModelProviderError, ModelRequest,
    ModelStreamEvent, PreparedModelRequest,
};

pub(crate) const DEFAULT_CONNECT_TIMEOUT_MS: u64 = 30_000;
pub(crate) const DEFAULT_READ_TIMEOUT_MS: u64 = 300_000;
/// Four encoded MiB is the largest continuation item that can enter the
/// Adapter-local store. The Context estimator still rejects it when it cannot
/// fit the configured model window.
pub(crate) const MAX_OPAQUE_CONTINUATION_ITEM_BYTES: usize = 4 * 1024 * 1024;
const MAX_OPAQUE_CONTINUATION_ITEMS: usize = 512;
const MAX_OPAQUE_CONTINUATION_STORE_BYTES: usize = 16 * 1024 * 1024;
// Standard incremental rejection classification accepts complete envelopes
// larger than the presentation limit, but must not read an unbounded body.
const MAX_CONTINUATION_HTTP_ERROR_BODY_BYTES: usize = 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WireApi {
    Responses,
    ChatCompletions,
}

/// Subscription wire profiles are only available on the Responses endpoint.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ResponsesWireProfile {
    Standard,
    ChatGptSubscription,
    CodexSubscription,
}

impl ResponsesWireProfile {
    pub(crate) fn request_adapter_version(self) -> Option<RequestAdapterVersion> {
        let version = match self {
            Self::Standard => "responses-http-sse-v1",
            Self::ChatGptSubscription => "responses-http-sse-chatgpt-subscription-v1",
            Self::CodexSubscription => return None,
        };
        Some(
            RequestAdapterVersion::new(version)
                .expect("the fixed Responses HTTP/SSE Adapter version is non-empty"),
        )
    }

    pub(super) const fn is_subscription(self) -> bool {
        matches!(self, Self::ChatGptSubscription | Self::CodexSubscription)
    }

    pub(super) const fn subscription_label(self) -> &'static str {
        match self {
            Self::ChatGptSubscription => "ChatGPT subscription",
            Self::CodexSubscription => "Codex subscription",
            Self::Standard => "Responses provider",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResponsesHttpConfig {
    base_url: String,
    model: String,
    credential_reference: String,
    capabilities: ModelCapabilities,
    connect_timeout: Duration,
    read_timeout: Duration,
    wire_api: WireApi,
    wire_profile: ResponsesWireProfile,
    codex_reasoning_summary_supported: bool,
    hosted_image_model: Option<String>,
    hosted_image_default: bool,
    hosted_image_quality: Option<String>,
}

impl ResponsesHttpConfig {
    pub fn new(
        base_url: impl Into<String>,
        model: impl Into<String>,
        credential_reference: impl Into<String>,
        capabilities: ModelCapabilities,
    ) -> Self {
        Self {
            base_url: base_url.into(),
            model: model.into(),
            credential_reference: credential_reference.into(),
            capabilities,
            connect_timeout: Duration::from_millis(DEFAULT_CONNECT_TIMEOUT_MS),
            read_timeout: Duration::from_millis(DEFAULT_READ_TIMEOUT_MS),
            wire_api: WireApi::Responses,
            wire_profile: ResponsesWireProfile::Standard,
            codex_reasoning_summary_supported: true,
            hosted_image_model: None,
            hosted_image_default: false,
            hosted_image_quality: None,
        }
    }

    pub(crate) fn with_wire_api(mut self, api: WireApi) -> Self {
        self.wire_api = api;
        self
    }

    pub(crate) fn with_timeouts(mut self, connect_ms: u64, read_ms: u64) -> Self {
        self.connect_timeout = Duration::from_millis(connect_ms);
        self.read_timeout = Duration::from_millis(read_ms);
        self
    }

    /// Selects the explicit ChatGPT subscription Responses wire contract.
    /// This remains opt-in; [`Self::new`] preserves the standard profile.
    pub fn with_chatgpt_subscription_profile(mut self) -> Self {
        self.wire_profile = ResponsesWireProfile::ChatGptSubscription;
        self
    }

    /// Selects the explicit Codex subscription Responses wire contract.
    /// This remains opt-in; [`Self::new`] preserves the standard profile.
    pub fn with_codex_subscription_profile(mut self) -> Self {
        self.wire_profile = ResponsesWireProfile::CodexSubscription;
        self
    }

    /// Binds the Codex summary wire option and its RequestAudit identity to
    /// this explicit Responses configuration.
    pub(crate) fn with_codex_reasoning_summary_support(mut self, supported: Option<bool>) -> Self {
        self.codex_reasoning_summary_supported = supported.unwrap_or(true);
        self
    }

    pub(crate) fn request_adapter_version(&self) -> RequestAdapterVersion {
        if self.wire_api == WireApi::ChatCompletions {
            return RequestAdapterVersion::new("chat-completions-http-sse-v1")
                .expect("the fixed Chat Completions adapter version is non-empty");
        }
        self.wire_profile
            .request_adapter_version()
            .unwrap_or_else(|| {
                Self::codex_subscription_request_adapter_version(
                    self.codex_reasoning_summary_supported,
                )
            })
    }

    pub(crate) fn codex_subscription_request_adapter_version(
        summary_supported: bool,
    ) -> RequestAdapterVersion {
        RequestAdapterVersion::new(if summary_supported {
            "responses-http-sse-codex-subscription-v2"
        } else {
            "responses-http-sse-codex-subscription-no-summary-v1"
        })
        .expect("the fixed Codex Responses HTTP/SSE Adapter version is non-empty")
    }

    fn endpoint(&self) -> String {
        let resource = match self.wire_api {
            WireApi::Responses => "responses",
            WireApi::ChatCompletions => "chat/completions",
        };
        format!("{}/{resource}", self.base_url.trim_end_matches('/'))
    }
}

#[derive(Clone)]
pub struct ResponsesHttpAdapter {
    client: reqwest::Client,
    config: ResponsesHttpConfig,
    credential_source: Arc<dyn CredentialSource>,
    image_resolver: Option<Arc<ImageArtifactResolver>>,
    blobs: Option<Arc<crate::adapters::artifact_store::LocalArtifactStore>>,
    observer: Option<Arc<dyn presentation::ResponsesObserver>>,
    failure_capture: Option<PathBuf>,
    opaque_continuations: Arc<OpaqueContinuationStore>,

    debug: bool,
}

pub(crate) type ImageArtifactResolver = dyn Fn(
        &ArtifactId,
    ) -> Result<
        (
            String,
            Vec<u8>,
            Option<crate::domain::artifacts::ProviderArtifactProducer>,
        ),
        ModelProviderError,
    > + Send
    + Sync;

impl ResponsesHttpAdapter {
    pub(crate) fn with_hosted_image_model(
        mut self,
        default: bool,
        model: Option<String>,
        quality: Option<String>,
    ) -> Self {
        self.config.hosted_image_model = model;
        self.config.hosted_image_default = default;
        self.config.hosted_image_quality = quality;
        self
    }
    /// Returns the fixed RequestAudit identity for this concrete wire
    /// implementation. Runtime consumers receive it from ProviderComposition
    /// instead of encoding protocol knowledge themselves.
    pub fn request_adapter_version() -> RequestAdapterVersion {
        ResponsesWireProfile::Standard
            .request_adapter_version()
            .expect("the standard Responses wire profile has a fixed identity")
    }

    pub fn new(config: ResponsesHttpConfig, credential_source: Arc<dyn CredentialSource>) -> Self {
        Self {
            client: reqwest::Client::builder()
                .connect_timeout(config.connect_timeout)
                .read_timeout(config.read_timeout)
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .expect("Responses HTTP client initialization failed"),
            config,
            credential_source,
            image_resolver: None,
            blobs: None,
            observer: None,
            failure_capture: None,
            opaque_continuations: Arc::new(OpaqueContinuationStore::default()),

            debug: false,
        }
    }

    /// Resolves images and keeps opaque checkpoints in this same project.
    pub fn with_project_image_resolver(
        mut self,
        project: crate::adapters::project_event_store::Project,
    ) -> Self {
        self.blobs = Some(Arc::new(
            crate::adapters::artifact_store::LocalArtifactStore::for_project(&project),
        ));
        self.image_resolver = Some(Arc::new(move |artifact_id| {
            crate::adapters::image::resolve_project_image_artifact_with_provenance(
                &project,
                artifact_id,
            )
            .map_err(request_encoding_error)
        }));
        self
    }

    pub(crate) fn with_observer(
        mut self,
        observer: Option<Arc<dyn presentation::ResponsesObserver>>,
    ) -> Self {
        {
            self.debug = observer
                .as_ref()
                .is_some_and(|observer| observer.full_debug());
        }
        self.observer = observer;
        self
    }

    pub(crate) fn with_failure_capture(mut self, directory: Option<&Path>) -> Self {
        self.failure_capture = directory.map(Path::to_path_buf);
        self
    }

    fn resolve_credential(&self) -> Result<CredentialForStream, ModelProviderError> {
        let reference = &self.config.credential_reference;
        match (
            self.config.wire_profile,
            self.credential_source.resolve(reference),
        ) {
            (
                ResponsesWireProfile::CodexSubscription,
                CredentialResolution::PendingAccountBound(resolution),
            ) => Ok(CredentialForStream::PendingAccountBound(resolution)),
            (ResponsesWireProfile::CodexSubscription, _) => Err(request_encoding_error(
                "Codex subscription Responses requires an account-bound credential",
            )),
            (_, CredentialResolution::PendingAccountBound(_)) => Err(request_encoding_error(
                "account-bound credentials require the explicit Codex subscription Responses profile",
            )),
            (_, CredentialResolution::Ready(result)) => {
                validate_credential(result, reference).map(CredentialForStream::Ready)
            }
            (_, CredentialResolution::Pending(resolution)) => {
                Ok(CredentialForStream::Pending(resolution))
            }
        }
    }
}

fn request_encoding_error(error: impl ToString) -> ModelProviderError {
    ModelProviderError::RequestEncodingFailure {
        message: error.to_string(),
    }
}

fn response_body_failure(
    error: reqwest::Error,
    status: reqwest::StatusCode,
    elapsed: Duration,
) -> ModelProviderError {
    ModelProviderError::ResponseInterrupted {
        status: status.as_u16(),
        elapsed_ms: elapsed.as_millis().try_into().unwrap_or(u64::MAX),
        timeout: error.is_timeout(),
        io_kind: source_io_kind(&error),
    }
}

fn request_send_failure(
    error: &reqwest::Error,
    elapsed: Duration,
    request_body_bytes: usize,
) -> ModelProviderError {
    let reqwest_kind = if error.is_request() {
        "request"
    } else {
        "other"
    };
    let message = format!(
        "request transport failed (phase=send_or_headers; elapsed_ms={}; request_body_bytes={request_body_bytes}; reqwest_kind={reqwest_kind}; io_kind={}; http_cause={})",
        elapsed.as_millis(),
        source_io_kind(error),
        source_http_cause(error),
    );
    // A header EOF can follow an ordinary idle peer close before the pooled
    // connection driver observes it. It is an uncompleted model attempt, not
    // an HTTP/protocol response or a reason to replay a local Tool.
    if error.is_connect()
        || error.is_timeout()
        || source_http_error(error)
            .is_some_and(|error| error.is_incomplete_message() || error.is_closed())
        || matches!(
            source_io_error_kind(error),
            Some(
                std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::ConnectionAborted
                    | std::io::ErrorKind::BrokenPipe
                    | std::io::ErrorKind::UnexpectedEof
            )
        )
    {
        ModelProviderError::ConnectionFailure {
            timeout: error.is_timeout(),
            io_kind: source_io_kind(error),
            message,
        }
    } else {
        ModelProviderError::TransportFailure { message }
    }
}

fn source_http_cause(error: &reqwest::Error) -> &'static str {
    match source_http_error(error) {
        Some(error) if error.is_incomplete_message() => "incomplete_message",
        Some(error) if error.is_closed() => "closed",
        Some(error) if error.is_parse() => "parse",
        Some(_) => "other",
        None => "None",
    }
}

fn source_http_error(error: &reqwest::Error) -> Option<&hyper::Error> {
    let mut source = error.source();
    while let Some(cause) = source {
        if let Some(error) = cause.downcast_ref::<hyper::Error>() {
            return Some(error);
        }
        source = cause.source();
    }
    None
}

fn source_io_kind(error: &reqwest::Error) -> String {
    // Only the finite error-kind label crosses the Port, never a source message.
    format!("{:?}", source_io_error_kind(error))
}

fn source_io_error_kind(error: &reqwest::Error) -> Option<std::io::ErrorKind> {
    let mut io_kind = None;
    let mut source = error.source();
    while let Some(cause) = source {
        if let Some(error) = cause.downcast_ref::<std::io::Error>() {
            io_kind = Some(error.kind());
        }
        source = cause.source();
    }
    io_kind
}

impl ModelProvider for ResponsesHttpAdapter {
    fn capabilities(&self) -> ModelCapabilities {
        self.config.capabilities.clone()
    }

    fn hosted_image_default(&self) -> bool {
        self.config.hosted_image_default
    }

    fn hosted_image_model(&self) -> Option<&str> {
        self.config.hosted_image_model.as_deref()
    }

    fn hosted_image_quality(&self) -> Option<&str> {
        self.config.hosted_image_quality.as_deref()
    }

    fn stream(&self, request: ModelRequest) -> Result<ModelEventStream, ModelProviderError> {
        self.prepare(request)?.stream()
    }

    fn prepare(
        &self,
        request: ModelRequest,
    ) -> Result<Box<dyn PreparedModelRequest + '_>, ModelProviderError> {
        request.validate_capabilities(&self.config.capabilities)?;
        let requirements = &request.input().requirements;
        let selected_hosted = requirements.hosted_image_enabled();
        let configured_hosted =
            self.config.hosted_image_default || self.config.hosted_image_model.is_some();
        if selected_hosted
            && (requirements.hosted_image_default != self.config.hosted_image_default
                || requirements.hosted_image_model != self.config.hosted_image_model
                || requirements.hosted_image_quality != self.config.hosted_image_quality)
            || !selected_hosted
                && configured_hosted
                && request.continuation_retention() != ContinuationRetention::SingleSample
        {
            return Err(request_encoding_error(
                "sample hosted image selection does not match configured Provider",
            ));
        }
        let hosted_image = selected_hosted;

        let credential_reference = self.config.credential_reference.clone();
        let usage_required = request.input().requirements.usage_reporting;
        let continuation_required = self.config.capabilities.incremental_input;
        let continuation_requested = request.is_incremental();
        let opaque_scope = request.opaque_continuation_scope().cloned();
        let presentation = request.presentation();
        let opaque_continuations = match request.continuation_retention() {
            ContinuationRetention::Session => self.opaque_continuations.clone(),
            ContinuationRetention::SingleSample => Arc::new(OpaqueContinuationStore::default()),
        };
        let retained_opaque = opaque_continuations.references_in(
            request.input(),
            opaque_scope.as_ref(),
            continuation_requested,
        )?;
        let profile = self.config.wire_profile;
        let mut expected_image_bindings = Vec::new();
        let mut compaction = compaction::Delivery::default();
        request::validate_schema(request.input())?;
        let value = match self.config.wire_api {
            WireApi::Responses => serde_json::to_value(request::encode_request(
                request,
                self,
                &mut compaction,
                &mut expected_image_bindings,
                &|reference, scope| opaque_continuations.resolve(reference, scope),
            )?)
            .map_err(request_encoding_error)?,
            WireApi::ChatCompletions => {
                chat::encode(request, &self.config, self.image_resolver.as_deref())?
            }
        };
        let request_body = serde_json::to_vec(&value).map_err(request_encoding_error)?;
        let credential = self.resolve_credential()?;
        Ok(Box::new(PreparedResponsesRequest {
            client: self.client.clone(),
            endpoint: self.config.endpoint(),
            model: self.config.model.clone(),
            compaction,

            request_body,
            credential: Arc::new(Mutex::new(Some(credential))),
            credential_reference,
            usage_required,
            continuation_required,
            continuation_requested,
            opaque_scope,
            retained_opaque,
            opaque_continuations,
            wire_api: self.config.wire_api,
            profile,
            observer: self.observer.clone(),
            presentation,
            failure_capture: self.failure_capture.clone(),
            partial_text: Arc::new(AtomicBool::new(false)),

            full_debug: self.debug,
            hosted_image,
            expected_image_bindings,
        }))
    }
}

struct PreparedResponsesRequest {
    client: reqwest::Client,
    endpoint: String,
    model: String,
    compaction: compaction::Delivery,

    request_body: Vec<u8>,
    credential: Arc<Mutex<Option<CredentialForStream>>>,
    credential_reference: String,
    usage_required: bool,
    continuation_required: bool,
    continuation_requested: bool,
    opaque_scope: Option<OpaqueContinuationScope>,
    retained_opaque: BTreeSet<OpaqueContinuationReference>,
    opaque_continuations: Arc<OpaqueContinuationStore>,
    wire_api: WireApi,
    profile: ResponsesWireProfile,
    observer: Option<Arc<dyn presentation::ResponsesObserver>>,
    presentation: crate::ports::model::ModelRequestPresentation,
    failure_capture: Option<PathBuf>,
    partial_text: Arc<AtomicBool>,

    full_debug: bool,
    hosted_image: bool,
    expected_image_bindings: Vec<String>,
}

impl PreparedModelRequest for PreparedResponsesRequest {
    fn retryable_after_dispatch(&self) -> bool {
        !self.hosted_image
    }
    fn stream(&self) -> Result<ModelEventStream, ModelProviderError> {
        let client = self.client.clone();
        let endpoint = self.endpoint.clone();
        let model = self.model.clone();
        let compaction = self.compaction.clone();

        let request_body = self.request_body.clone();
        let credential = Arc::clone(&self.credential);
        let credential_reference = self.credential_reference.clone();
        let usage_required = self.usage_required;
        let continuation_required = self.continuation_required;
        let continuation_requested = self.continuation_requested;
        let opaque_scope = self.opaque_scope.clone();
        let retained_opaque = self.retained_opaque.clone();
        let opaque_continuations = Arc::clone(&self.opaque_continuations);
        let profile = self.profile;
        let wire_api = self.wire_api;
        let observer = self.observer.clone();
        let presentation = self.presentation;
        let failure_capture = self.failure_capture.clone();
        let partial_text = Arc::clone(&self.partial_text);
        let hosted_image = self.hosted_image;
        let expected_image_bindings = self.expected_image_bindings.clone();

        let full_debug = self.full_debug;

        let stream = try_stream! {
            let credential = prepared_credential(&credential, &credential_reference).await?;
            let receiver = compaction.bind(&endpoint, &model, &credential)?;
            let StreamCredential {
                authorization,
                account_id,
            } = credential;
            let mut binding_hasher = blake3::Hasher::new();
            binding_hasher.update(endpoint.as_bytes());
            binding_hasher.update(&[0]);
            binding_hasher.update(authorization.as_bytes());
            if let Some(account) = &account_id {
                binding_hasher.update(&[0]);
                binding_hasher.update(account.as_bytes());
            }
            let provider_binding = binding_hasher.finalize().to_hex().to_string();
            if expected_image_bindings.iter().any(|expected| expected != &provider_binding) {
                Err(request_encoding_error("hosted image belongs to a different endpoint or authentication binding"))?;
            }
            let capture = failure_capture.map(|directory| failure_capture::FailedRequestCapture::new(
                directory,
                observer.as_ref().map(|observer| match presentation {
                    crate::ports::model::ModelRequestPresentation::Standard => observer.role(),
                    crate::ports::model::ModelRequestPresentation::TaskSelection => "task selection",
                }),
                endpoint.clone(),
                request_body.clone(),
            ));
            let request_observer = observer.clone();
            let attempt = try_stream! {
            let mut decoder = match wire_api {
                WireApi::Responses => StreamDecoder::Responses(response::ResponseDecoder::new(profile, opaque_scope, provider_binding, hosted_image, receiver)),
                WireApi::ChatCompletions => StreamDecoder::Chat(chat::Decoder::default()),
            };
            let mut diagnostics = request_observer.as_ref().map(|observer| presentation::RequestOutput::new(observer, presentation));

            if let Some(diagnostics) = &mut diagnostics {
                diagnostics.request(&request_body);
            }
            let request_started = Instant::now();
            let request_body_bytes = request_body.len();
            let request_builder = client
                .post(endpoint)
                .header(ACCEPT, "text/event-stream")
                .header(AUTHORIZATION, authorization)
                .header(CONTENT_TYPE, "application/json")
                .body(request_body);
            let request_builder = match account_id {
                Some(account_id) => request_builder.header(CHATGPT_ACCOUNT_ID, account_id),
                None => request_builder,
            };
            let response = request_builder
                .send()
                .await
                .map_err(|error| request_send_failure(&error, request_started.elapsed(), request_body_bytes))
                .inspect_err(|error| {
                    if let Some(diagnostics) = &mut diagnostics { diagnostics.transport_error(error); }
                })?;

            let status = response.status();

            if let Some(diagnostics) = &mut diagnostics {
                diagnostics.status(status.as_u16(), response.headers());
            }
            let mut response_events = if status.is_success() {
                response.bytes_stream().eventsource()
            } else {
                let limit = if continuation_requested && !profile.is_subscription() {
                    MAX_CONTINUATION_HTTP_ERROR_BODY_BYTES
                } else {
                    MAX_HTTP_ERROR_BODY_BYTES
                };
                let body = read_bounded_http_error_body(response, limit).await;
                let error = response::http_failure(profile, status.as_u16(), continuation_requested, &body);
                if matches!(error, ModelProviderError::ContextCapacityExceeded { .. } | ModelProviderError::ContinuationRejected { .. })
                    && let Some(diagnostics) = &mut diagnostics
                    && let HttpErrorBody::Complete(body) = &body
                {
                    diagnostics.rejected(&error, body);
                } else if full_debug
                    && let Some(diagnostics) = &mut diagnostics
                {
                    match &body {
                        HttpErrorBody::Complete(body) => diagnostics.http_error_body(body),
                        HttpErrorBody::Unreadable(_) => diagnostics.response_omitted("HTTP error body unavailable"),
                        HttpErrorBody::Oversized => diagnostics.response_omitted("HTTP error body exceeds the configured read limit"),
                    }
                }
                Err(error)?;
                unreachable!("an HTTP failure is returned through the stream")
            };
            let mut staged_opaque = BTreeMap::new();
            loop {
                let event = match response_events.next().await {
                    Some(Ok(event)) => Ok(event),
                    None => Err(ModelProviderError::ResponseInterrupted {
                        status: status.as_u16(),
                        elapsed_ms: request_started.elapsed().as_millis().try_into().unwrap_or(u64::MAX),
                        timeout: false,
                        io_kind: "None".to_owned(),
                    }),
                    Some(Err(EventStreamError::Transport(error))) =>
                        Err(response_body_failure(error, status, request_started.elapsed())),
                    Some(Err(error)) => Err(ModelProviderError::ProtocolFailure {
                        message: format!("invalid SSE stream: {error}"),
                    }),
                }.inspect_err(|error| {
                    if let Some(diagnostics) = &mut diagnostics { diagnostics.transport_error(error); }
                })?;

                if event.data.trim().is_empty() {
                    continue;
                }

                let decoded = match &mut decoder {
                    StreamDecoder::Responses(decoder) => decoder.decode_stream_event(
                        &event.data, usage_required, continuation_required, continuation_requested,
                    ),
                    StreamDecoder::Chat(decoder) => decoder.decode(&event.data, usage_required),
                }.inspect_err(|error| {
                    if let Some(diagnostics) = &mut diagnostics {
                        diagnostics.rejected_event(error, &event.data, profile.is_subscription());
                    }
                })?;
                let response::DecodedResponsesEvent {
                    events,
                    reasoning_summaries,
                    completion,
                    opaque_continuations: decoded_opaque,
                } = decoded;
                for opaque in decoded_opaque {
                    opaque_continuations.stage(
                        &retained_opaque,
                        &mut staged_opaque,
                        opaque.reference,
                        opaque.item,
                    )?;
                }
                for summary in reasoning_summaries {
                    if (full_debug || profile == ResponsesWireProfile::CodexSubscription)
                        && let Some(diagnostics) = &mut diagnostics
                    {
                        diagnostics.reasoning_summary(&summary.text, summary.starts_part);
                    }
                }
                for model_event in events {
                    if let Some(diagnostics) = &mut diagnostics {
                        diagnostics.model_event(&model_event);
                    }
                    if matches!(model_event, crate::domain::model::ModelEvent::TextDelta { .. }) {
                        partial_text.store(true, Ordering::Relaxed);
                    }
                    yield ModelStreamEvent::Event(model_event);
                }
                if let Some(completion) = completion {
                    opaque_continuations.commit(&retained_opaque, staged_opaque)?;
                    if let Some(diagnostics) = &mut diagnostics {
                        diagnostics.completed();
                    }
                    yield ModelStreamEvent::Completed(completion);
                    break;
                }
            }
            };
            futures_util::pin_mut!(attempt);
            while let Some(result) = attempt.next().await {
                match result {
                    Ok(event) => yield event,
                    Err(error) => {
                        if let Some(capture) = &capture {
                            capture.record(&error, observer.as_deref());
                        }
                        Err(error)?;
                    }
                }
            }
        };

        Ok(Box::pin(stream))
    }

    fn retrying(&self, retry: usize) {
        if self.partial_text.swap(false, Ordering::Relaxed)
            && let Some(observer) = &self.observer
        {
            observer.notify(presentation::ResponseNotice::RetryDiscarded {
                retry,
                presentation: self.presentation,
            });
        }
    }
}

enum StreamDecoder {
    Responses(response::ResponseDecoder),
    Chat(chat::Decoder),
}

enum CredentialForStream {
    Ready(StreamCredential),
    Pending(
        futures_util::future::BoxFuture<'static, Result<Option<String>, CredentialSourceError>>,
    ),
    PendingAccountBound(
        futures_util::future::BoxFuture<
            'static,
            Result<AccountBoundCredential, CredentialSourceError>,
        >,
    ),
}

#[derive(Clone)]
struct StreamCredential {
    authorization: HeaderValue,
    account_id: Option<HeaderValue>,
}

async fn prepared_credential(
    credential: &Arc<Mutex<Option<CredentialForStream>>>,
    credential_reference: &str,
) -> Result<StreamCredential, ModelProviderError> {
    let unresolved_credential = credential
        .lock()
        .map_err(|_| ModelProviderError::CredentialSourceFailure {
            credential_ref: credential_reference.to_owned(),
            message: "prepared credential state is unavailable".to_owned(),
        })?
        .take()
        .ok_or_else(|| ModelProviderError::CredentialSourceFailure {
            credential_ref: credential_reference.to_owned(),
            message: "prepared credential is already in use".to_owned(),
        })?;
    let resolved_credential =
        resolve_pending_credential(unresolved_credential, credential_reference).await?;
    *credential
        .lock()
        .map_err(|_| ModelProviderError::CredentialSourceFailure {
            credential_ref: credential_reference.to_owned(),
            message: "prepared credential state is unavailable".to_owned(),
        })? = Some(CredentialForStream::Ready(resolved_credential.clone()));
    Ok(resolved_credential)
}

async fn resolve_pending_credential(
    credential: CredentialForStream,
    credential_reference: &str,
) -> Result<StreamCredential, ModelProviderError> {
    match credential {
        CredentialForStream::Ready(credential) => Ok(credential),
        CredentialForStream::Pending(resolution) => {
            validate_credential(resolution.await, credential_reference)
        }
        CredentialForStream::PendingAccountBound(resolution) => {
            validate_account_bound_credential(resolution.await, credential_reference)
        }
    }
}

fn validate_credential(
    result: Result<Option<String>, CredentialSourceError>,
    credential_reference: &str,
) -> Result<StreamCredential, ModelProviderError> {
    let credential = result
        .map_err(|error| ModelProviderError::CredentialSourceFailure {
            credential_ref: credential_reference.to_owned(),
            message: error.to_string(),
        })?
        .ok_or_else(|| ModelProviderError::CredentialUnavailable {
            credential_ref: credential_reference.to_owned(),
        })?;
    let authorization = bearer_header(&credential, credential_reference)?;
    Ok(StreamCredential {
        authorization,
        account_id: None,
    })
}

fn validate_account_bound_credential(
    result: Result<AccountBoundCredential, CredentialSourceError>,
    credential_reference: &str,
) -> Result<StreamCredential, ModelProviderError> {
    let (authorization, account_id) = result
        .map_err(|error| ModelProviderError::CredentialSourceFailure {
            credential_ref: credential_reference.to_owned(),
            message: error.to_string(),
        })?
        .into_headers(credential_reference)?;
    Ok(StreamCredential {
        authorization,
        account_id: Some(account_id),
    })
}

#[derive(Default)]
struct OpaqueContinuationStore {
    items: Mutex<BTreeMap<OpaqueContinuationReference, request::OpaqueReasoning>>,
}

impl OpaqueContinuationStore {
    fn references_in(
        &self,
        input: &crate::domain::model::ModelInputIR,
        scope: Option<&OpaqueContinuationScope>,
        incremental: bool,
    ) -> Result<BTreeSet<OpaqueContinuationReference>, ModelProviderError> {
        let mut retained = input
            .content_items
            .iter()
            .filter_map(|item| match item {
                ContentItem::OpaqueContinuation { reference } => Some(reference.clone()),
                _ => None,
            })
            .collect::<BTreeSet<_>>();
        // Incremental input contains only the delta. Earlier output remains in
        // the committed delivery baseline and may be needed for a Full retry.
        if incremental && let Some(scope) = scope {
            retained.extend(
                self.lock_items()?
                    .keys()
                    .filter(|reference| reference.scope() == scope)
                    .cloned(),
            );
        }
        Ok(retained)
    }

    fn resolve(
        &self,
        reference: &OpaqueContinuationReference,
        scope: &OpaqueContinuationScope,
    ) -> Result<request::OpaqueReasoning, ModelProviderError> {
        if reference.scope() != scope {
            return Err(request_encoding_error(
                "opaque provider continuation belongs to another delivery session",
            ));
        }
        let items = self.lock_items()?;
        let item = items.get(reference).ok_or_else(|| {
            request_encoding_error("opaque provider continuation is unavailable in this Adapter")
        })?;
        if !item.validates_reference(reference)? {
            return Err(request_encoding_error(
                "opaque provider continuation identity does not match retained content",
            ));
        }
        Ok(item.clone())
    }

    fn stage(
        &self,
        retained: &BTreeSet<OpaqueContinuationReference>,
        staged: &mut BTreeMap<OpaqueContinuationReference, request::OpaqueReasoning>,
        reference: OpaqueContinuationReference,
        item: request::OpaqueReasoning,
    ) -> Result<(), ModelProviderError> {
        if let Some(prior) = staged.get(&reference) {
            if prior != &item {
                return Err(ModelProviderError::ProtocolFailure {
                    message: "reasoning reference changed within one response".to_owned(),
                });
            }
            return Ok(());
        }
        let mut candidate = staged.clone();
        candidate.insert(reference, item);
        let items = self.lock_items()?;
        Self::next_items(&items, retained, candidate.clone())?;
        *staged = candidate;
        Ok(())
    }

    fn commit(
        &self,
        retained: &BTreeSet<OpaqueContinuationReference>,
        staged: BTreeMap<OpaqueContinuationReference, request::OpaqueReasoning>,
    ) -> Result<(), ModelProviderError> {
        let mut items = self.lock_items()?;
        let next = Self::next_items(&items, retained, staged)?;
        *items = next;
        Ok(())
    }

    fn lock_items(
        &self,
    ) -> Result<
        MutexGuard<'_, BTreeMap<OpaqueContinuationReference, request::OpaqueReasoning>>,
        ModelProviderError,
    > {
        self.items
            .lock()
            .map_err(|_| ModelProviderError::ProtocolFailure {
                message: "opaque continuation store lock is poisoned".to_owned(),
            })
    }

    fn next_items(
        items: &BTreeMap<OpaqueContinuationReference, request::OpaqueReasoning>,
        retained: &BTreeSet<OpaqueContinuationReference>,
        staged: BTreeMap<OpaqueContinuationReference, request::OpaqueReasoning>,
    ) -> Result<BTreeMap<OpaqueContinuationReference, request::OpaqueReasoning>, ModelProviderError>
    {
        let mut next = items
            .iter()
            .filter(|(reference, _)| retained.contains(*reference))
            .map(|(reference, item)| (reference.clone(), item.clone()))
            .collect::<BTreeMap<_, _>>();
        for (reference, item) in staged {
            if !item.validates_reference(&reference)? {
                return Err(request_encoding_error(
                    "opaque provider continuation identity does not match completed content",
                ));
            }
            next.insert(reference, item);
        }
        if next.len() > MAX_OPAQUE_CONTINUATION_ITEMS {
            return Err(ModelProviderError::ProtocolFailure {
                message: "opaque continuation store reached its bounded item limit".to_owned(),
            });
        }
        let encoded_bytes = next.values().try_fold(0usize, |total, item| {
            item.encoded_byte_length()
                .map(|item_bytes| total.saturating_add(item_bytes))
        })?;
        if encoded_bytes > MAX_OPAQUE_CONTINUATION_STORE_BYTES {
            return Err(ModelProviderError::ProtocolFailure {
                message: "opaque continuation store reached its bounded byte limit".to_owned(),
            });
        }
        Ok(next)
    }
}
